//! Join e concatenazioni: `table.join`, `table.concat`,
//! `table.concat_by_name`, `table.cross_join`, `table.semi_join`,
//! `table.anti_join`, `table.asof_join`.
//!
//! Semantica, schema, ordine ed errori per operazione: le schede
//! `docs/schede/<id>.md`, raccolte in `docs/operazioni.md`.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::Arc;

use plenora_core::arrow::array::{
    Array, ArrayRef, BinaryArray, BooleanArray, Date32Array, Date64Array, Float64Array, Int64Array,
    RecordBatch, StringArray, TimestampMicrosecondArray, TimestampMillisecondArray,
    TimestampNanosecondArray, TimestampSecondArray, UInt32Array, UInt64Array,
};
#[cfg(test)]
use plenora_core::arrow::schema::Schema;
use plenora_core::arrow::schema::{DataType, Field, TimeUnit};
use rayon::prelude::{IntoParallelIterator, IntoParallelRefIterator, ParallelIterator};
use serde::Deserialize;

use crate::hashing::FastHasher;
use crate::Limits;
use std::cmp::Ordering;

use crate::{
    column_index, exact_f64_from_i64, scalar_as_f64, scalar_key_string, select_rows,
    validate_output_name, NumericBound, NumeroConfig,
};
use plenora_core::{PlenoraError, Result};

/// Chiave del percorso generico: per colonna `{len}:{testo}\u{1f}` in byte,
/// `None` se una colonna e' nulla.
///
/// Una colonna `Binary` scrive i byte grezzi: per un binario UTF-8 valido
/// sono i byte del testo di `scalar_as_string`, e uno non valido (WKB) ha
/// comunque una chiave invece di un errore. I tipi dei due lati sono
/// identici per contratto, quindi un Binary incontra solo Binary.
fn key(batch: &RecordBatch, indices: &[usize], row: usize) -> Result<Option<Vec<u8>>> {
    let mut out = Vec::new();
    for index in indices {
        plenora_core::avanzamento::checkpoint(1)?;
        let column = batch.column(*index);
        if let Some(values) = column.as_any().downcast_ref::<BinaryArray>() {
            if values.is_null(row) {
                return Ok(None);
            }
            push_key_fragment(&mut out, values.value(row));
            continue;
        }
        let Some(value) = scalar_key_string(column.as_ref(), row)? else {
            return Ok(None);
        };
        push_key_fragment(&mut out, value.as_bytes());
    }
    Ok(Some(out))
}

/// Frammento `{len}:{value}\u{1f}` di [`key`].
fn push_key_fragment(out: &mut Vec<u8>, value: &[u8]) {
    out.extend_from_slice(value.len().to_string().as_bytes());
    out.push(b':');
    out.extend_from_slice(value);
    out.push(0x1f);
}

// ---------------------------------------------------------------------------
// Fast path di `join`/`semi_join`/`anti_join`: chiavi tipizzate sui valori
// nativi Arrow al posto delle chiavi in byte di `key`, hash `FastHasher`
// (stile FxHash, docs/limiti.md «Hash delle chiavi non keyed») al posto di SipHash. Semantica byte-identica al percorso generico: ogni NaN
// matcha ogni NaN ("NaN" per tutti), -0.0 distinto da 0.0 ("-0" vs "0"),
// null nella chiave mai in match, stesso ordine di output (sinistre in
// ordine, match destri per riga, destri non matchati in coda), stessi
// errori. Gli altri tipi di chiave ricadono sul percorso generico.
// ---------------------------------------------------------------------------

/// Chiave nativa di una colonna di join: uguaglianza identica alla chiave
/// stringa prodotta da `key` per lo stesso tipo Arrow.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum KeyVal<'a> {
    Int64(i64),
    UInt64(u64),
    /// Bit canonici del valore: tutti i NaN collassano su un unico bit pattern
    /// (la chiave stringa e' "NaN" per ogni NaN); -0.0 resta distinto da 0.0.
    Float64(u64),
    Boolean(bool),
    Utf8(&'a str),
}

const fn f64_key_bits(value: f64) -> u64 {
    if value.is_nan() {
        0x7ff8_0000_0000_0000
    } else {
        value.to_bits()
    }
}

/// Colonna di chiave join tipizzata; `None` da `new` indica un tipo fuori dal
/// fast path (fallback al percorso generico).
enum KeyCol<'a> {
    Int64(&'a Int64Array),
    UInt64(&'a UInt64Array),
    Float64(&'a Float64Array),
    Boolean(&'a BooleanArray),
    Utf8(&'a StringArray),
}

impl<'a> KeyCol<'a> {
    fn new(array: &'a dyn Array) -> Option<Self> {
        match array.data_type() {
            DataType::Int64 => array.as_any().downcast_ref::<Int64Array>().map(Self::Int64),
            DataType::UInt64 => array
                .as_any()
                .downcast_ref::<UInt64Array>()
                .map(Self::UInt64),
            DataType::Float64 => array
                .as_any()
                .downcast_ref::<Float64Array>()
                .map(Self::Float64),
            DataType::Boolean => array
                .as_any()
                .downcast_ref::<BooleanArray>()
                .map(Self::Boolean),
            DataType::Utf8 => array.as_any().downcast_ref::<StringArray>().map(Self::Utf8),
            _ => None,
        }
    }

    fn value(&self, row: usize) -> Option<KeyVal<'a>> {
        match self {
            Self::Int64(values) => values
                .is_valid(row)
                .then(|| KeyVal::Int64(values.value(row))),
            Self::UInt64(values) => values
                .is_valid(row)
                .then(|| KeyVal::UInt64(values.value(row))),
            Self::Float64(values) => values
                .is_valid(row)
                .then(|| KeyVal::Float64(f64_key_bits(values.value(row)))),
            Self::Boolean(values) => values
                .is_valid(row)
                .then(|| KeyVal::Boolean(values.value(row))),
            Self::Utf8(values) => values
                .is_valid(row)
                .then(|| KeyVal::Utf8(values.value(row))),
        }
    }
}

/// Colonne chiave di un lato del join, gia' risolte e tipizzate.
struct FastKeys<'a> {
    columns: Vec<KeyCol<'a>>,
    rows: usize,
}

impl<'a> FastKeys<'a> {
    fn new(batch: &'a RecordBatch, indices: &[usize]) -> Option<Self> {
        let columns = indices
            .iter()
            .map(|index| KeyCol::new(batch.column(*index).as_ref()))
            .collect::<Option<Vec<_>>>()?;
        Some(Self {
            columns,
            rows: batch.num_rows(),
        })
    }

    /// Chiave composta della riga, scritta in `buffer` (riusato tra le righe);
    /// `None` se almeno una colonna e' null, come nella chiave stringa.
    fn get<'b>(&self, row: usize, buffer: &'b mut Vec<KeyVal<'a>>) -> Option<&'b [KeyVal<'a>]> {
        buffer.clear();
        for column in &self.columns {
            buffer.push(column.value(row)?);
        }
        Some(buffer.as_slice())
    }
}

fn take_optional(
    array: &dyn plenora_core::arrow::array::Array,
    rows: &[Option<usize>],
) -> Result<ArrayRef> {
    let indices: UInt32Array =
        plenora_core::avanzamento::con_iter(rows.iter(), |visite_controllate| {
            visite_controllate
                .map(|row| {
                    row.map(|row| {
                        u32::try_from(row)
                            .map_err(|_| PlenoraError::ResourceLimit("indice oltre u32".into()))
                    })
                    .transpose()
                })
                .collect::<Result<Vec<_>>>()
        })??
        .into();
    Ok(plenora_core::arrow::select::take::take(
        array, &indices, None,
    )?)
}

fn coalesce(left: &dyn Array, right: &dyn Array) -> Result<ArrayRef> {
    if left.data_type() != right.data_type() || left.len() != right.len() {
        return Err(PlenoraError::Schema(
            "chiavi join con tipi o lunghezze incompatibili".into(),
        ));
    }
    macro_rules! typed {
        ($kind:ty) => {{
            let left = left
                .as_any()
                .downcast_ref::<$kind>()
                .ok_or_else(|| PlenoraError::Schema("downcast chiave join fallito".into()))?;
            let right = right
                .as_any()
                .downcast_ref::<$kind>()
                .ok_or_else(|| PlenoraError::Schema("downcast chiave join fallito".into()))?;
            Arc::new(<$kind>::from(plenora_core::avanzamento::con_iter(
                0..left.len(),
                |visite_controllate| {
                    visite_controllate
                        .map(|row| {
                            if left.is_null(row) {
                                right.is_valid(row).then(|| right.value(row))
                            } else {
                                Some(left.value(row))
                            }
                        })
                        .collect::<Vec<_>>()
                },
            )?)) as ArrayRef
        }};
    }
    Ok(match left.data_type() {
        plenora_core::arrow::schema::DataType::Utf8 => {
            let left = left
                .as_any()
                .downcast_ref::<StringArray>()
                .ok_or_else(|| PlenoraError::Schema("downcast chiave join fallito".into()))?;
            let right = right
                .as_any()
                .downcast_ref::<StringArray>()
                .ok_or_else(|| PlenoraError::Schema("downcast chiave join fallito".into()))?;
            Arc::new(StringArray::from(plenora_core::avanzamento::con_iter(
                0..left.len(),
                |visite_controllate| {
                    visite_controllate
                        .map(|row| {
                            if left.is_null(row) {
                                right.is_valid(row).then(|| right.value(row).to_owned())
                            } else {
                                Some(left.value(row).to_owned())
                            }
                        })
                        .collect::<Vec<_>>()
                },
            )?))
        }
        plenora_core::arrow::schema::DataType::Int64 => typed!(Int64Array),
        plenora_core::arrow::schema::DataType::UInt64 => typed!(UInt64Array),
        plenora_core::arrow::schema::DataType::Float64 => typed!(Float64Array),
        plenora_core::arrow::schema::DataType::Boolean => typed!(BooleanArray),
        plenora_core::arrow::schema::DataType::Date32 => typed!(Date32Array),
        plenora_core::arrow::schema::DataType::Date64 => typed!(Date64Array),
        // Il fuso sta nel tipo: si rimette sull'array fuso, o la chiave
        // d'uscita cambierebbe tipo rispetto all'analisi.
        plenora_core::arrow::schema::DataType::Timestamp(unita, fuso) => {
            macro_rules! con_fuso {
                ($kind:ty) => {{
                    let fusa = typed!($kind);
                    Arc::new(
                        fusa.as_any()
                            .downcast_ref::<$kind>()
                            .ok_or_else(|| {
                                PlenoraError::Internal("chiave join fusa incoerente".into())
                            })?
                            .clone()
                            .with_timezone_opt(fuso.clone()),
                    ) as ArrayRef
                }};
            }
            match unita {
                TimeUnit::Second => con_fuso!(TimestampSecondArray),
                TimeUnit::Millisecond => con_fuso!(TimestampMillisecondArray),
                TimeUnit::Microsecond => con_fuso!(TimestampMicrosecondArray),
                TimeUnit::Nanosecond => con_fuso!(TimestampNanosecondArray),
            }
        }
        other => {
            return Err(PlenoraError::Schema(format!(
                "tipo chiave join non supportato: {}",
                plenora_core::tipo_arrow::descrivi_tipo(other)
            )))
        }
    })
}

/// `true` se `coalesce` sa fondere questo tipo di chiave: `Utf8`, `Int64`,
/// `UInt64`, `Float64`, `Boolean`, `Date32`, `Date64`, `Timestamp` di ogni
/// unita' (il fuso resta quello del tipo).
///
/// `coalesce` serve solo a `right`/`outer`, dove la chiave di output e' la
/// fusione dei due lati. Verificando la sola UGUAGLIANZA dei tipi delle
/// chiavi, un `right join` su una chiave `Decimal128` passerebbe la
/// validazione e fallirebbe a meta' esecuzione. Questo predicato e' la
/// stessa lista che `coalesce` implementa, letta dallo schema, e l'analisi
/// del contratto lo usa per rifiutare il piano prima dei dati.
#[must_use]
pub const fn coalesce_supported(data_type: &DataType) -> bool {
    matches!(
        data_type,
        DataType::Utf8
            | DataType::Int64
            | DataType::UInt64
            | DataType::Float64
            | DataType::Boolean
            | DataType::Date32
            | DataType::Date64
            | DataType::Timestamp(_, _)
    )
}

/// Quali righe senza corrispondenza tiene `table.join` (`how`, default
/// `inner`).
#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JoinHow {
    /// `inner`: solo le coppie abbinate.
    Inner,
    /// `left`: anche le righe sinistre senza corrispondenza, con la destra
    /// nulla.
    Left,
    /// `right`: anche le righe destre senza corrispondenza, in coda, con la
    /// sinistra nulla.
    Right,
    /// `outer`: le righe senza corrispondenza di entrambi i lati.
    Outer,
}
const fn default_join() -> JoinHow {
    JoinHow::Inner
}

/// Config di `table.join`; campi sconosciuti rifiutati.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Join {
    /// Colonne chiave della sinistra (obbligatorio, non vuoto).
    pub left_keys: Vec<String>,
    /// Colonne chiave della destra, tante quante `left_keys` e con lo stesso
    /// tipo Arrow coppia per coppia (obbligatorio).
    pub right_keys: Vec<String>,
    /// Righe senza corrispondenza da tenere; default `inner`.
    #[serde(default = "default_join")]
    pub how: JoinHow,
}

crate::kernel_verificato! {
/// Join relazionale tra due batch sulle chiavi configurate (`how`: inner,
/// left, right, outer).
///
/// Le colonne chiave della sinistra tengono il nome, le altre sinistre
/// prendono il suffisso `_L`, le destre non chiave `_R`; le chiavi destre
/// non compaiono e ogni colonna d'uscita e' nullable. Righe nell'ordine
/// della sinistra (corrispondenze nell'ordine della destra); con
/// `right`/`outer` le destre senza corrispondenza vengono in coda e le
/// colonne chiave d'uscita sono il coalesce dei due lati. Una chiave con
/// una colonna nulla non si abbina mai.
///
/// # Errors
///
/// - `InvalidPlan`: chiavi vuote o cardinalita' diversa tra i due lati; nome
///   d'uscita vuoto o oltre 1024 byte;
/// - `ResourceLimit`: righe d'uscita oltre `max_rows` (contate prima di
///   materializzarle) o colonne oltre `max_columns`;
/// - `Schema`: colonna chiave assente, tipi Arrow delle chiavi non identici
///   tra i due lati, collisione di nomi in output, metadati di schema in
///   conflitto, cella chiave senza testo (date32/timestamp fuori
///   intervallo, dizionario malformato) o, per `right`/`outer`, tipo chiave
///   non supportato dal coalesce.
pub fn join, join_verificato(
    left: &RecordBatch,
    right: &RecordBatch,
    config: &Join,
    limits: &Limits,
) -> Result<RecordBatch>; [left, right] guardie {
    crate::require_geometry_support(&left.schema())?;
    crate::require_geometry_support(&right.schema())?;
    crate::require_join_geometry_support(&left.schema(), &right.schema())?;
} {
    join_impl(left, right, config, limits, true)

}
}

fn join_impl(
    left: &RecordBatch,
    right: &RecordBatch,
    config: &Join,
    limits: &Limits,
    fast: bool,
) -> Result<RecordBatch> {
    if config.left_keys.is_empty() || config.left_keys.len() != config.right_keys.len() {
        return Err(PlenoraError::InvalidPlan("chiavi join non valide".into()));
    }
    let left_keys =
        plenora_core::avanzamento::con_iter(config.left_keys.iter(), |visite_controllate| {
            visite_controllate
                .map(|name| column_index(left, name))
                .collect::<Result<Vec<_>>>()
        })??;
    let right_keys =
        plenora_core::avanzamento::con_iter(config.right_keys.iter(), |visite_controllate| {
            visite_controllate
                .map(|name| column_index(right, name))
                .collect::<Result<Vec<_>>>()
        })??;
    for (left_index, right_index) in left_keys.iter().zip(&right_keys) {
        plenora_core::avanzamento::checkpoint(1)?;
        plenora_core::contract::arrow_metadata::require_geometry_compatibility(
            left.schema().field(*left_index),
            &[],
            right.schema().field(*right_index),
            &[],
            plenora_core::contract::arrow_metadata::GeometryComparison::Reference,
        )?;
        if left.column(*left_index).data_type() != right.column(*right_index).data_type() {
            return Err(PlenoraError::Schema(
                "join safe profile richiede chiavi con tipi Arrow identici".into(),
            ));
        }
    }
    if matches!(config.how, JoinHow::Right | JoinHow::Outer) {
        for (l, r) in left_keys.iter().zip(&right_keys) {
            plenora_core::avanzamento::checkpoint(1)?;
            plenora_core::contract::arrow_metadata::require_geometry_compatibility(
                left.schema().field(*l),
                &[],
                right.schema().field(*r),
                &[],
                plenora_core::contract::arrow_metadata::GeometryComparison::Declaration,
            )?;
        }
    }
    let (left_rows, right_rows) = if fast {
        join_rows_fast(left, right, config, limits, &left_keys, &right_keys).unwrap_or_else(
            || join_rows_generic(left, right, config, limits, &left_keys, &right_keys),
        )?
    } else {
        join_rows_generic(left, right, config, limits, &left_keys, &right_keys)?
    };
    let mut output = combine_horizontal(
        left,
        right,
        &left_rows,
        &right_rows,
        &right_keys,
        HorizontalNames::ManipolaJoin {
            left_keys: &left_keys,
        },
        limits,
    )?;
    if matches!(config.how, JoinHow::Right | JoinHow::Outer) {
        let mut columns = output.columns().to_vec();
        for (left_index, right_index) in left_keys.iter().zip(&right_keys) {
            plenora_core::avanzamento::checkpoint(1)?;
            let fallback = take_optional(right.column(*right_index).as_ref(), &right_rows)?;
            columns[*left_index] = coalesce(columns[*left_index].as_ref(), fallback.as_ref())?;
        }
        let cardinalita = output.num_rows();
        output = crate::batch_with_rows(output.schema(), columns, cardinalita)?;
    }
    Ok(output)
}

/// Coppie di indici di riga (sinistri, destri) prodotte dai percorsi join.
type JoinRowPairs = (Vec<Option<usize>>, Vec<Option<usize>>);

/// Coppie di righe del percorso generico (chiavi stringa di `key`), in DUE
/// FASI come il fast path.
///
/// Inserendo tutte le corrispondenze di una riga nei vettori e controllando
/// `max_rows` solo dopo, una sola chiave ad alta molteplicita'
/// materializzerebbe milioni di coppie anche con un limite bassissimo — e
/// le righe destre non abbinate si aggiungerebbero dopo ancora.
fn join_rows_generic(
    left: &RecordBatch,
    right: &RecordBatch,
    config: &Join,
    limits: &Limits,
    left_keys: &[usize],
    right_keys: &[usize],
) -> Result<JoinRowPairs> {
    let supera = || PlenoraError::ResourceLimit("join supera max_rows".into());
    let mut right_map: HashMap<Vec<u8>, Vec<usize>> = HashMap::new();
    for row in 0..right.num_rows() {
        plenora_core::avanzamento::checkpoint(1)?;
        if let Some(key) = key(right, right_keys, row)? {
            right_map.entry(key).or_default().push(row);
        }
    }
    let serve_destra = matches!(config.how, JoinHow::Right | JoinHow::Outer);

    // Primo passo: conteggio, nessuna coppia materializzata. Le chiavi
    // sinistre si calcolano una volta sola e si riusano nel secondo.
    let left_keys_by_row: Vec<Option<Vec<u8>>> =
        plenora_core::avanzamento::con_iter(0..left.num_rows(), |visite_controllate| {
            visite_controllate
                .map(|row| key(left, left_keys, row))
                .collect::<Result<_>>()
        })??;
    let mut matched_right = vec![false; right.num_rows()];
    let mut probe_total = 0_usize;
    for key_value in &left_keys_by_row {
        plenora_core::avanzamento::checkpoint(1)?;
        match key_value.as_ref().and_then(|key| right_map.get(key)) {
            Some(matches) => {
                probe_total = probe_total.checked_add(matches.len()).ok_or_else(supera)?;
                if serve_destra {
                    for &right_row in matches {
                        plenora_core::avanzamento::checkpoint(1)?;
                        if let Some(flag) = matched_right.get_mut(right_row) {
                            *flag = true;
                        }
                    }
                }
            }
            None if matches!(config.how, JoinHow::Left | JoinHow::Outer) => {
                probe_total = probe_total.checked_add(1).ok_or_else(supera)?;
            }
            None => {}
        }
        if probe_total > limits.max_rows {
            return Err(supera());
        }
    }
    let unmatched_right = if serve_destra {
        plenora_core::avanzamento::con_iter(matched_right.iter(), |visite_controllate| {
            visite_controllate.filter(|matched| !**matched).count()
        })?
    } else {
        0
    };
    let total = probe_total
        .checked_add(unmatched_right)
        .ok_or_else(supera)?;
    if total > limits.max_rows {
        return Err(supera());
    }

    // Secondo passo: allocazione unica ed esatta.
    let mut left_rows: Vec<Option<usize>> = Vec::with_capacity(total);
    let mut right_rows: Vec<Option<usize>> = Vec::with_capacity(total);
    for (left_row, key_value) in left_keys_by_row.iter().enumerate() {
        plenora_core::avanzamento::checkpoint(1)?;
        match key_value.as_ref().and_then(|key| right_map.get(key)) {
            Some(matches) => {
                for &right_row in matches {
                    plenora_core::avanzamento::checkpoint(1)?;
                    left_rows.push(Some(left_row));
                    right_rows.push(Some(right_row));
                }
            }
            None if matches!(config.how, JoinHow::Left | JoinHow::Outer) => {
                left_rows.push(Some(left_row));
                right_rows.push(None);
            }
            None => {}
        }
    }
    if serve_destra {
        for (right_row, matched) in matched_right.iter().enumerate() {
            plenora_core::avanzamento::checkpoint(1)?;
            if !matched {
                left_rows.push(None);
                right_rows.push(Some(right_row));
            }
        }
    }
    if left_rows.len() != total {
        return Err(PlenoraError::Internal(
            "join generico: conteggio e riempimento non coincidono".to_owned(),
        ));
    }
    Ok((left_rows, right_rows))
}

/// Coppie di righe del fast path: `None` se un tipo chiave non e' supportato
/// (il chiamante ricade sul generico).
///
/// Il lato di build resta il destro: costruire sul lato piccolo cambierebbe
/// l'ordine di output.
fn join_rows_fast(
    left: &RecordBatch,
    right: &RecordBatch,
    config: &Join,
    limits: &Limits,
    left_keys: &[usize],
    right_keys: &[usize],
) -> Option<Result<JoinRowPairs>> {
    let right_keys_typed = FastKeys::new(right, right_keys)?;
    let left_keys_typed = FastKeys::new(left, left_keys)?;
    Some(join_rows_fast_inner(
        config,
        limits,
        &left_keys_typed,
        &right_keys_typed,
    ))
}

/// Probe del fast path in DUE FASI: prima si conta, poi si riempie.
///
/// Il conteggio non materializza niente: il totale si somma in aritmetica
/// controllata e `max_rows` si applica PRIMA di allocare. In un solo passo
/// ogni chunk verificherebbe solo il PROPRIO conteggio, e il totale globale
/// arriverebbe a coppie gia' materializzate. Il riempimento scrive in
/// un'unica allocazione esatta per offset di prefisso; i chunk coprono
/// intervalli contigui di righe sinistre, quindi l'ordine resta sequenziale.
fn join_rows_fast_inner<'a>(
    config: &Join,
    limits: &Limits,
    left_keys: &FastKeys<'a>,
    right_keys: &FastKeys<'a>,
) -> Result<JoinRowPairs> {
    let right_map = RightMap::build(right_keys)?;
    let parallelo = left_keys.rows >= MIN_RIGHE_PROBE_PARALLELO;
    let chunk_size = if parallelo && !plenora_core::avanzamento::attivo() {
        CHUNK_PROBE
    } else {
        left_keys.rows.max(1)
    };
    let ranges: Vec<std::ops::Range<usize>> = plenora_core::avanzamento::con_iter(
        0..left_keys.rows.div_ceil(chunk_size),
        |visite_controllate| {
            visite_controllate
                .map(|chunk| {
                    let start = chunk * chunk_size;
                    start..start.saturating_add(chunk_size).min(left_keys.rows)
                })
                .collect()
        },
    )?;

    // Con `right`/`outer` servono anche le righe destre SENZA match, e vanno
    // contate nel primo passo: aggiungerle dopo l'allocazione rimetterebbe il
    // controllo del limite a valle di cio' che deve limitare. La mappa dei match si riempie durante il conteggio,
    // in scritture idempotenti (solo `true`), quindi l'ordine fra i thread e'
    // irrilevante.
    let serve_destra = matches!(config.how, JoinHow::Right | JoinHow::Outer);
    let matched_right: Vec<AtomicBool> = if serve_destra {
        plenora_core::avanzamento::con_iter(0..right_keys.rows, |visite_controllate| {
            visite_controllate.map(|_| AtomicBool::new(false)).collect()
        })?
    } else {
        Vec::new()
    };
    let matched = serve_destra.then_some(matched_right.as_slice());

    // Primo passo: conteggio, nessuna coppia materializzata.
    let counts: Vec<Result<usize>> = if parallelo && !plenora_core::avanzamento::attivo() {
        ranges
            .par_iter()
            .map(|range| count_range(config, left_keys, &right_map, range.clone(), matched))
            .collect()
    } else {
        plenora_core::avanzamento::con_iter(ranges.iter(), |visite_controllate| {
            visite_controllate
                .map(|range| count_range(config, left_keys, &right_map, range.clone(), matched))
                .collect()
        })?
    };
    let counts: Vec<usize> = plenora_core::avanzamento::con_iter(counts, |visite_controllate| {
        visite_controllate.collect::<Result<_>>()
    })??;
    let supera = || PlenoraError::ResourceLimit("join supera max_rows".into());
    let probe_total = counts
        .iter()
        .try_fold(0_usize, |acc, count| acc.checked_add(*count))
        .ok_or_else(supera)?;
    let unmatched_right =
        plenora_core::avanzamento::con_iter(matched_right.iter(), |visite_controllate| {
            visite_controllate
                .filter(|flag| !flag.load(AtomicOrdering::Relaxed))
                .count()
        })?;
    let total = probe_total
        .checked_add(unmatched_right)
        .ok_or_else(supera)?;
    if total > limits.max_rows {
        return Err(supera());
    }

    // Secondo passo: una sola allocazione, esatta, riempita per offset.
    let mut left_rows: Vec<Option<usize>> = vec![None; total];
    let mut right_rows: Vec<Option<usize>> = vec![None; total];
    let (probe_left, tail_left) = left_rows.split_at_mut(probe_total);
    let (probe_right, tail_right) = right_rows.split_at_mut(probe_total);
    fill_ranges(
        config,
        left_keys,
        &right_map,
        &ranges,
        &counts,
        probe_left,
        probe_right,
        parallelo,
    )?;
    // Coda: le righe destre non abbinate, in ordine di indice.
    let mut position = 0_usize;
    for (right_row, flag) in matched_right.iter().enumerate() {
        plenora_core::avanzamento::checkpoint(1)?;
        if flag.load(AtomicOrdering::Relaxed) {
            continue;
        }
        let (Some(left_slot), Some(right_slot)) =
            (tail_left.get_mut(position), tail_right.get_mut(position))
        else {
            return Err(PlenoraError::Internal(
                "probe del join: coda delle righe destre incoerente col conteggio".to_owned(),
            ));
        };
        *left_slot = None;
        *right_slot = Some(right_row);
        position += 1;
    }
    if position != tail_left.len() {
        return Err(PlenoraError::Internal(
            "probe del join: coda delle righe destre incoerente col conteggio".to_owned(),
        ));
    }
    Ok((left_rows, right_rows))
}

/// Soglia/dimensione dei chunk del probe parallelo: sotto soglia il probe
/// resta sequenziale (il costo di avvio di rayon non si ripaga).
const MIN_RIGHE_PROBE_PARALLELO: usize = 1 << 16;
const CHUNK_PROBE: usize = 1 << 16;

/// Mappa del lato destro: chiave nativa diretta per chiave a colonna singola
/// (nessuna allocazione per riga), slice boxed per chiavi multi-colonna.
enum RightMap<'a> {
    One(HashMap<KeyVal<'a>, Vec<usize>, FastHasher>),
    Many(HashMap<Box<[KeyVal<'a>]>, Vec<usize>, FastHasher>),
}

impl<'a> RightMap<'a> {
    fn build(right_keys: &FastKeys<'a>) -> Result<Self> {
        if right_keys.columns.len() == 1 {
            let mut map: HashMap<KeyVal<'a>, Vec<usize>, FastHasher> = HashMap::default();
            let column = &right_keys.columns[0];
            for row in 0..right_keys.rows {
                plenora_core::avanzamento::checkpoint(1)?;
                if let Some(key) = column.value(row) {
                    map.entry(key).or_default().push(row);
                }
            }
            return Ok(Self::One(map));
        }
        let mut buffer: Vec<KeyVal<'a>> = Vec::with_capacity(right_keys.columns.len());
        let mut map: HashMap<Box<[KeyVal<'a>]>, Vec<usize>, FastHasher> = HashMap::default();
        for row in 0..right_keys.rows {
            plenora_core::avanzamento::checkpoint(1)?;
            if let Some(key) = right_keys.get(row, &mut buffer) {
                map.entry(key.into()).or_default().push(row);
            }
        }
        Ok(Self::Many(map))
    }

    fn get(
        &self,
        left_keys: &FastKeys<'a>,
        row: usize,
        buffer: &mut Vec<KeyVal<'a>>,
    ) -> Option<&Vec<usize>> {
        match self {
            Self::One(map) => left_keys.columns[0]
                .value(row)
                .and_then(|key| map.get(&key)),
            Self::Many(map) => left_keys.get(row, buffer).and_then(|key| map.get(key)),
        }
    }
}

/// Primo passo del probe: quante coppie produce un intervallo di righe
/// sinistre, senza materializzarne nessuna.
///
/// Deve restare l'esatto specchio di [`fill_range`]: stessa condizione di
/// match, stesso ramo per le righe sinistre senza match. Se le due divergono
/// il riempimento se ne accorge (segmento non saturato) e produce `Internal`.
/// `matched` e' presente solo con `right`/`outer`: registra quali righe
/// destre hanno trovato un match, cosi' le non abbinate entrano nel conteggio
/// PRIMA dell'allocazione. Le scritture sono idempotenti (solo `true`),
/// quindi l'esito non dipende dall'ordine fra i thread.
///
/// # Errors
///
/// `ResourceLimit` se la somma delle coppie esce da `usize`: un `saturating_add`
/// trasformerebbe l'overflow in un conteggio apparentemente valido, e il
/// riempimento allocherebbe meno di quanto poi scrive.
fn count_range(
    config: &Join,
    left_keys: &FastKeys<'_>,
    right_map: &RightMap<'_>,
    range: std::ops::Range<usize>,
    matched: Option<&[AtomicBool]>,
) -> Result<usize> {
    let supera = || PlenoraError::ResourceLimit("join supera max_rows".into());
    let mut buffer = Vec::with_capacity(left_keys.columns.len());
    let mut count = 0_usize;
    for left_row in range {
        plenora_core::avanzamento::checkpoint(1)?;
        match right_map.get(left_keys, left_row, &mut buffer) {
            Some(candidate_rows) => {
                count = count.checked_add(candidate_rows.len()).ok_or_else(supera)?;
                if let Some(flags) = matched {
                    for &right_row in candidate_rows {
                        plenora_core::avanzamento::checkpoint(1)?;
                        if let Some(flag) = flags.get(right_row) {
                            flag.store(true, AtomicOrdering::Relaxed);
                        }
                    }
                }
            }
            None if matches!(config.how, JoinHow::Left | JoinHow::Outer) => {
                count = count.checked_add(1).ok_or_else(supera)?;
            }
            None => {}
        }
    }
    Ok(count)
}

/// Secondo passo del probe: scrive le coppie di un intervallo nel proprio
/// segmento
/// dei buffer finali, nello stesso ordine del percorso generico.
fn fill_range(
    config: &Join,
    left_keys: &FastKeys<'_>,
    right_map: &RightMap<'_>,
    range: std::ops::Range<usize>,
    left_out: &mut [Option<usize>],
    right_out: &mut [Option<usize>],
) -> Result<()> {
    let incoerente = || {
        PlenoraError::Internal("probe del join: conteggio e riempimento non coincidono".to_owned())
    };
    let mut buffer = Vec::with_capacity(left_keys.columns.len());
    let mut position = 0_usize;
    let mut write = |left: Option<usize>, right: Option<usize>, position: &mut usize| {
        // Scrittura guardata invece di indicizzata: un segmento troppo corto
        // e' un difetto nostro da segnalare, non un panico.
        let (Some(left_slot), Some(right_slot)) =
            (left_out.get_mut(*position), right_out.get_mut(*position))
        else {
            return Err(incoerente());
        };
        *left_slot = left;
        *right_slot = right;
        *position += 1;
        Ok(())
    };
    for left_row in range {
        plenora_core::avanzamento::checkpoint(1)?;
        match right_map.get(left_keys, left_row, &mut buffer) {
            Some(matches) => {
                for &right_row in matches {
                    plenora_core::avanzamento::checkpoint(1)?;
                    write(Some(left_row), Some(right_row), &mut position)?;
                }
            }
            None if matches!(config.how, JoinHow::Left | JoinHow::Outer) => {
                write(Some(left_row), None, &mut position)?;
            }
            None => {}
        }
    }
    if position == left_out.len() {
        Ok(())
    } else {
        Err(incoerente())
    }
}

/// Segmento dei buffer finali assegnato a un chunk: la fetta sinistra e la
/// fetta destra, della stessa lunghezza.
type RowPairSegment<'a> = (&'a mut [Option<usize>], &'a mut [Option<usize>]);

/// Ripartisce i buffer finali nei segmenti dei chunk (offset di prefisso) e
/// li riempie, in parallelo o in sequenza.
#[allow(clippy::too_many_arguments)] // Parametri gia' risolti dal chiamante: nessun ricalcolo.
fn fill_ranges(
    config: &Join,
    left_keys: &FastKeys<'_>,
    right_map: &RightMap<'_>,
    ranges: &[std::ops::Range<usize>],
    counts: &[usize],
    left_rows: &mut [Option<usize>],
    right_rows: &mut [Option<usize>],
    parallelo: bool,
) -> Result<()> {
    let incoerente =
        || PlenoraError::Internal("probe del join: offset di prefisso incoerenti".to_owned());
    let mut segments: Vec<RowPairSegment<'_>> = Vec::with_capacity(counts.len());
    let mut left_rest: &mut [Option<usize>] = left_rows;
    let mut right_rest: &mut [Option<usize>] = right_rows;
    for count in counts {
        plenora_core::avanzamento::checkpoint(1)?;
        if *count > left_rest.len() || *count > right_rest.len() {
            return Err(incoerente());
        }
        let (left_head, left_tail) = left_rest.split_at_mut(*count);
        let (right_head, right_tail) = right_rest.split_at_mut(*count);
        segments.push((left_head, right_head));
        left_rest = left_tail;
        right_rest = right_tail;
    }
    if !left_rest.is_empty() || !right_rest.is_empty() {
        return Err(incoerente());
    }
    let jobs: Vec<_> = plenora_core::avanzamento::con_iter(ranges.iter(), |visite_controllate| {
        visite_controllate.cloned().zip(segments).collect()
    })?;
    if parallelo && !plenora_core::avanzamento::attivo() {
        jobs.into_par_iter()
            .try_for_each(|(range, (left_out, right_out))| {
                fill_range(config, left_keys, right_map, range, left_out, right_out)
            })
    } else {
        jobs.into_iter()
            .try_for_each(|(range, (left_out, right_out))| {
                fill_range(config, left_keys, right_map, range, left_out, right_out)
            })
    }
}

/// Convenzione dei nomi di `combine_horizontal`, per operazione.
#[derive(Clone, Copy)]
pub(crate) enum HorizontalNames<'a> {
    /// `join` e `fuzzy_join`: le colonne sinistre in `left_keys` tengono il
    /// nome, le altre sinistre prendono `_L`, tutte le destre `_R`.
    ManipolaJoin { left_keys: &'a [usize] },
    /// `cross_join`: `_x`/`_y` solo sui nomi presenti in entrambi i lati.
    PandasCross,
    /// `asof_join`: `_R` solo sulle destre omonime di una sinistra.
    AsOf,
}

/// `take_optional` su piu' colonne: in parallelo (rayon) oltre una soglia di
/// righe. L'output e' identico al sequenziale: ogni colonna e' indipendente e
/// `collect` preserva l'ordine delle colonne.
fn take_columns(columns: &[ArrayRef], rows: &[Option<usize>]) -> Result<Vec<ArrayRef>> {
    const MIN_RIGHE_PARALLELO: usize = 1 << 20;
    if rows.len() >= MIN_RIGHE_PARALLELO
        && columns.len() > 1
        && !plenora_core::avanzamento::attivo()
    {
        columns
            .par_iter()
            .map(|column| take_optional(column.as_ref(), rows))
            .collect()
    } else {
        plenora_core::avanzamento::con_iter(columns.iter(), |visite_controllate| {
            visite_controllate
                .map(|column| take_optional(column.as_ref(), rows))
                .collect()
        })?
    }
}

// Campi e array seguono la stessa corrispondenza dei due ingressi.
#[allow(clippy::too_many_lines)]
pub(crate) fn combine_horizontal(
    left: &RecordBatch,
    right: &RecordBatch,
    left_rows: &[Option<usize>],
    right_rows: &[Option<usize>],
    omitted_right: &[usize],
    naming: HorizontalNames<'_>,
    limits: &Limits,
) -> Result<RecordBatch> {
    let left_schema = left.schema();
    let right_schema = right.schema();
    // `max_columns` PRIMA di qualunque allocazione proporzionale alle righe.
    // Il numero di colonne di output si conosce dagli schemi e da
    // `omitted_right`: non serve aver fatto un solo `take` per saperlo. Il
    // controllo stava in fondo, dopo i take di ENTRAMBI i lati — cioe' dopo
    // aver materializzato esattamente le colonne che si stava per rifiutare.
    let colonne_destre =
        plenora_core::avanzamento::con_iter(0..right.num_columns(), |visite_controllate| {
            visite_controllate
                .filter(|index| !omitted_right.contains(index))
                .count()
        })?;
    let colonne_uscita = left
        .num_columns()
        .checked_add(colonne_destre)
        .ok_or_else(|| PlenoraError::ResourceLimit("overflow conteggio colonne join".into()))?;
    if colonne_uscita > limits.max_columns {
        return Err(PlenoraError::ResourceLimit(format!(
            "join supera max_columns: {colonne_uscita} colonne di output > {}",
            limits.max_columns
        )));
    }
    let left_source_names =
        plenora_core::avanzamento::con_iter(left_schema.fields().iter(), |visite_controllate| {
            visite_controllate
                .map(|field| field.name().clone())
                .collect::<HashSet<_>>()
        })?;
    let right_source_names =
        plenora_core::avanzamento::con_iter(right_schema.fields().iter(), |visite_controllate| {
            visite_controllate
                .enumerate()
                .filter(|(index, _)| !omitted_right.contains(index))
                .map(|(_, field)| field.name().clone())
                .collect::<HashSet<_>>()
        })?;
    let mut fields =
        plenora_core::avanzamento::con_iter(left_schema.fields().iter(), |visite_controllate| {
            visite_controllate
                .enumerate()
                .map(|(index, field)| {
                    let original = field.name();
                    let name = match naming {
                        HorizontalNames::ManipolaJoin { left_keys }
                            if !left_keys.contains(&index) =>
                        {
                            format!("{original}_L")
                        }
                        HorizontalNames::PandasCross if right_source_names.contains(original) => {
                            format!("{original}_x")
                        }
                        _ => original.clone(),
                    };
                    validate_output_name(&name)?;
                    Ok(field.as_ref().clone().with_name(name).with_nullable(true))
                })
                .collect::<Result<Vec<_>>>()
        })??;
    let mut columns = take_columns(left.columns(), left_rows)?;
    let mut names: HashSet<String> =
        plenora_core::avanzamento::con_iter(fields.iter(), |visite_controllate| {
            visite_controllate
                .map(|field| field.name().clone())
                .collect()
        })?;
    if names.len() != fields.len() {
        return Err(PlenoraError::Schema(
            "collisione nomi nelle colonne sinistre del join".into(),
        ));
    }
    // Take delle colonne destre incluso una sola volta, prima del giro dei
    // nomi: l'unico errore possibile (indice oltre u32) e' irraggiungibile con
    // input reali, quindi l'anticipo non cambia il comportamento osservabile.
    let included_right =
        plenora_core::avanzamento::con_iter(0..right.num_columns(), |visite_controllate| {
            visite_controllate
                .filter(|index| !omitted_right.contains(index))
                .collect::<Vec<_>>()
        })?;
    let taken_right = take_columns(
        &plenora_core::avanzamento::con_iter(included_right.iter(), |visite_controllate| {
            visite_controllate
                .map(|index| right.column(*index).clone())
                .collect::<Vec<_>>()
        })?,
        right_rows,
    )?;
    for (position, index) in included_right.iter().enumerate() {
        plenora_core::avanzamento::checkpoint(1)?;
        let original = right_schema.field(*index).name();
        let name = match naming {
            HorizontalNames::ManipolaJoin { .. } => format!("{original}_R"),
            HorizontalNames::PandasCross if left_source_names.contains(original) => {
                format!("{original}_y")
            }
            HorizontalNames::AsOf if left_source_names.contains(original) => {
                format!("{original}_R")
            }
            HorizontalNames::PandasCross | HorizontalNames::AsOf => original.clone(),
        };
        validate_output_name(&name)?;
        if !names.insert(name.clone()) {
            return Err(PlenoraError::Schema(format!("collisione join: {name}")));
        }
        fields.push(
            right_schema
                .field(*index)
                .as_ref()
                .clone()
                .with_name(name)
                .with_nullable(true),
        );
        columns.push(taken_right[position].clone());
    }
    // Il tetto sulle colonne e' gia' stato applicato in testa, prima dei
    // take: qui `fields.len()` vale per costruzione `colonne_uscita`.
    //
    // Righe DICHIARATE: con due input a zero colonne l'output ha zero colonne
    // e arrow non saprebbe da dove dedurre la cardinalita'. Il numero giusto
    // e' quello degli indici di riga costruiti sopra.
    // I metadati di schema delle due sorgenti si fondono (valori diversi
    // sulla stessa chiave -> errore), come dichiara l'analisi dei join.
    let metadata = crate::metadata_schema_input("join", &[&left_schema, &right_schema])?;
    let mapping =
        plenora_core::avanzamento::con_iter(0..left_schema.fields().len(), |visite_controllate| {
            visite_controllate
                .map(|i| (0, i, i))
                .chain(
                    included_right
                        .iter()
                        .enumerate()
                        .map(|(out, source)| (1, *source, left_schema.fields().len() + out)),
                )
                .collect::<Vec<_>>()
        })?;
    let schema = crate::geometry_provenance::compose(
        &[&left_schema, &right_schema],
        fields,
        &mapping,
        false,
        metadata,
    )?;
    crate::batch_with_rows(Arc::new(schema), columns, left_rows.len())
}

/// Config di `table.concat`; campi sconosciuti rifiutati.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Concat {
    /// Non ammesso: un batch Arrow non ha indice di riga, quindi qualunque
    /// valore sarebbe senza effetto. Scritto si rifiuta
    /// ([`Concat::verifica_parametri`]); il campo resta per dare un errore
    /// che nomina il motivo invece di un campo sconosciuto.
    #[serde(default, deserialize_with = "crate::mai_null")]
    pub ignore_index: Option<bool>,
}

impl Concat {
    /// `ignore_index` non ha effetto con nessun valore: scritto si rifiuta.
    /// La chiamano il kernel e l'analisi dei contratti.
    ///
    /// # Errors
    ///
    /// `InvalidPlan` se `ignore_index` e' scritto.
    pub fn verifica_parametri(&self) -> Result<()> {
        if self.ignore_index.is_some() {
            return Err(PlenoraError::InvalidPlan(
                "ignore_index non ha effetto: una tabella Arrow non ha indice di riga".into(),
            ));
        }
        Ok(())
    }
}

crate::kernel_verificato! {
/// Concatenazione verticale di due batch con schema identico: le righe di
/// `left`, poi quelle di `right`.
///
/// Nomi e tipi delle colonne devono coincidere posizione per posizione; la
/// nullabilita' risultante e' l'OR dei due input, i metadati di campo sono
/// quelli di `left`, i metadati di schema la fusione dei due.
///
/// # Errors
///
/// - `InvalidPlan`: `ignore_index` scritto ([`Concat::verifica_parametri`]);
/// - `Schema`: numero di colonne, nomi o tipi non identici tra i due batch,
///   metadati di schema in conflitto;
/// - `ResourceLimit`: overflow nel conteggio delle righe, righe totali oltre
///   `max_rows` o uscita stimata oltre `max_governed_memory_bytes`;
/// - `DataMapping` (`arrow error: …`): errori Arrow di concatenazione.
pub fn concat, concat_verificato(
    left: &RecordBatch,
    right: &RecordBatch,
    config: &Concat,
    limits: &Limits,
) -> Result<RecordBatch>; [left, right] guardie {
    crate::require_geometry_support(&left.schema())?;
    crate::require_geometry_support(&right.schema())?;
    config.verifica_parametri()?;
} {
    if left.num_columns() != right.num_columns()
        || left
            .schema()
            .fields()
            .iter()
            .zip(right.schema().fields())
            .any(|(left, right)| {
                left.name() != right.name() || left.data_type() != right.data_type()
            })
    {
        return Err(PlenoraError::Schema(
            "concat safe profile richiede nomi e tipi colonna identici".into(),
        ));
    }
    for (a, b) in left.schema().fields().iter().zip(right.schema().fields()) {
        plenora_core::avanzamento::checkpoint(1)?;
        plenora_core::contract::arrow_metadata::require_geometry_compatibility(
            a,
            &[],
            b,
            &[],
            plenora_core::contract::arrow_metadata::GeometryComparison::Declaration,
        )?;
    }
    let rows = left
        .num_rows()
        .checked_add(right.num_rows())
        .ok_or_else(|| PlenoraError::ResourceLimit("overflow concat".into()))?;
    if rows > limits.max_rows {
        return Err(PlenoraError::ResourceLimit("concat supera max_rows".into()));
    }
    // MODELLO: `concat` IMPILA le righe — schemi identici, nessuna colonna
    // nuova — quindi la larghezza della riga di output e' quella di una riga
    // di input. Si prende il massimo fra i due lati perche' i tipi a
    // lunghezza variabile possono avere larghezze medie diverse.
    let byte_per_riga = crate::batch_bytes_per_row(left)?.max(crate::batch_bytes_per_row(right)?);
    crate::preflight_output_bytes("concat", rows, byte_per_riga, limits)?;
    let columns =
        plenora_core::avanzamento::con_iter(left.columns().iter(), |visite_controllate| {
            visite_controllate
                .zip(right.columns())
                .map(|(left, right)| {
                    plenora_core::arrow::select::concat::concat(&[left.as_ref(), right.as_ref()])
                        .map_err(PlenoraError::from)
                })
                .collect::<Result<Vec<_>>>()
        })??;
    let fields =
        plenora_core::avanzamento::con_iter(left.schema().fields().iter(), |visite_controllate| {
            visite_controllate
                .zip(right.schema().fields())
                .map(|(left, right)| {
                    left.as_ref()
                        .clone()
                        .with_nullable(left.is_nullable() || right.is_nullable())
                })
                .collect::<Vec<_>>()
        })?;
    let metadata = crate::metadata_schema_input("concat", &[&left.schema(), &right.schema()])?;
    let schema =
        crate::geometry_provenance::vertical(&[&left.schema(), &right.schema()], fields, metadata)?;
    let schema = plenora_core::contract::geometry_metadata_policy::schema_effect(
        &schema,
        &[&left.schema(), &right.schema()],
        plenora_core::contract::geometry_metadata_policy::Effect::Merge,
    )?;
    // `rows` e' la somma gia' calcolata sopra: e' la cardinalita' corretta
    // anche quando non c'e' alcuna colonna da cui dedurla.
    crate::batch_with_rows(Arc::new(schema), columns, rows)

}
}

// ---------------------------------------------------------------------------
// table.concat_by_name
// ---------------------------------------------------------------------------

/// Config di `table.concat_by_name`; campi sconosciuti rifiutati.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConcatByName {
    /// Default `false`. Con `true` tutti gli schemi devono essere identici
    /// (stesse colonne, stessi tipi, stesso ordine): lo stesso vincolo di
    /// `concat`.
    #[serde(default)]
    pub strict: bool,
}

/// Schema unione per `concat_by_name`: colonne nell'ordine di prima
/// apparizione sugli input, in ordine di input.
///
/// Per nome: stesso `DataType` ovunque (altrimenti errore, nessun cast);
/// nullable se almeno un input non ha la colonna o ce l'ha nullable. In
/// strict mode gli schemi devono essere identici per sequenza (nome + tipo).
fn union_schema_by_name(inputs: &[&RecordBatch], strict: bool) -> Result<Vec<Field>> {
    for input in inputs {
        plenora_core::avanzamento::checkpoint(1)?;
        crate::require_unique_names(&input.schema())?;
    }
    let first = inputs[0];
    if strict {
        for other in &inputs[1..] {
            plenora_core::avanzamento::checkpoint(1)?;
            for (a, b) in first.schema().fields().iter().zip(other.schema().fields()) {
                plenora_core::avanzamento::checkpoint(1)?;
                plenora_core::contract::arrow_metadata::require_geometry_compatibility(
                    a,
                    &[],
                    b,
                    &[],
                    plenora_core::contract::arrow_metadata::GeometryComparison::Declaration,
                )?;
            }

            if first.num_columns() != other.num_columns()
                || first
                    .schema()
                    .fields()
                    .iter()
                    .zip(other.schema().fields())
                    .any(|(left, right)| {
                        left.name() != right.name() || left.data_type() != right.data_type()
                    })
            {
                return Err(PlenoraError::Schema(
                    "concat_by_name strict richiede schemi identici".into(),
                ));
            }
        }
        return Ok(plenora_core::avanzamento::con_iter(
            first.schema().fields().iter(),
            |visite_controllate| {
                visite_controllate
                    .enumerate()
                    .map(|(index, field)| {
                        let nullable = inputs
                            .iter()
                            .any(|input| input.schema().field(index).is_nullable());
                        field.as_ref().clone().with_nullable(nullable)
                    })
                    .collect()
            },
        )?);
    }
    let mut fields: Vec<Field> = Vec::new();
    for input in inputs {
        plenora_core::avanzamento::checkpoint(1)?;
        for field in input.schema().fields() {
            plenora_core::avanzamento::checkpoint(1)?;
            if let Some(existing) = fields.iter_mut().find(|f| f.name() == field.name()) {
                plenora_core::contract::arrow_metadata::require_geometry_compatibility(
                    existing,
                    &[],
                    field,
                    &[],
                    plenora_core::contract::arrow_metadata::GeometryComparison::Declaration,
                )?;
                if existing.data_type() != field.data_type() {
                    return Err(PlenoraError::Schema(format!(
                        "concat_by_name: tipi incompatibili per la colonna {} ({} vs {})",
                        field.name(),
                        plenora_core::tipo_arrow::descrivi_tipo(existing.data_type()),
                        plenora_core::tipo_arrow::descrivi_tipo(field.data_type())
                    )));
                }
                if field.is_nullable() && !existing.is_nullable() {
                    *existing = existing.clone().with_nullable(true);
                }
            } else {
                fields.push(field.as_ref().clone());
            }
        }
    }
    // Colonna assente in almeno un input -> nullable (le righe di quell'input
    // sono null su quella colonna).
    for field in &mut fields {
        plenora_core::avanzamento::checkpoint(1)?;
        if !field.is_nullable()
            && plenora_core::avanzamento::con_iter(inputs.iter(), |visite_controllate| {
                visite_controllate.any(|input| input.schema().index_of(field.name()).is_err())
            })?
        {
            *field = field.clone().with_nullable(true);
        }
    }
    Ok(fields)
}

/// Concatenazione N-aria per NOME colonna, non per posizione.
///
/// Per ogni colonna dello schema unione tutte le righe di tutti gli input,
/// nell'ordine degli input; gli input senza quella colonna contribuiscono
/// con null. Con `strict` gli schemi devono essere identici.
///
/// # Errors
///
/// - `InvalidPlan`: nessun input.
/// - `ResourceLimit`: overflow nel conteggio delle righe, righe totali oltre
///   `max_rows`, colonne dell'unione oltre `max_columns` o uscita stimata
///   oltre `max_governed_memory_bytes`;
/// - `Schema`: nomi duplicati, con `strict` schemi non identici, tipi incompatibili per
///   una stessa colonna (nessun cast), metadati di schema in conflitto;
/// - `DataMapping` (`arrow error: …`): errori Arrow di concatenazione.
#[allow(clippy::too_many_lines)] // Guardie cooperative nei rami del dispatch.
pub fn concat_by_name(
    inputs: &[&RecordBatch],
    config: &ConcatByName,
    limits: &Limits,
) -> Result<RecordBatch> {
    for batch_arrow in inputs {
        plenora_core::avanzamento::checkpoint(1)?;
        plenora_core::valida_arrow::batch(batch_arrow)?;
    }
    for input in inputs {
        plenora_core::avanzamento::checkpoint(1)?;
        crate::require_geometry_support(&input.schema())?;
    }
    if inputs.is_empty() {
        return Err(PlenoraError::InvalidPlan(
            "concat_by_name richiede almeno un input".into(),
        ));
    }
    concat_by_name_verificato(inputs, config, limits)
}

/// [`concat_by_name`] su batch gia' validati dal chiamante (il runner valida
/// ogni tabella una volta).
///
/// # Errors
///
/// Come [`concat_by_name`], senza il rifiuto dei buffer.
#[allow(clippy::too_many_lines)] // Guardie cooperative nei rami del dispatch.
pub fn concat_by_name_verificato(
    inputs: &[&RecordBatch],
    config: &ConcatByName,
    limits: &Limits,
) -> Result<RecordBatch> {
    let mut rows = 0_usize;
    for input in inputs {
        plenora_core::avanzamento::checkpoint(1)?;
        rows = rows
            .checked_add(input.num_rows())
            .ok_or_else(|| PlenoraError::ResourceLimit("overflow concat_by_name".into()))?;
    }
    if rows > limits.max_rows {
        return Err(PlenoraError::ResourceLimit(
            "concat_by_name supera max_rows".into(),
        ));
    }
    // Lo schema unione si calcola sui soli SCHEMI: nessuna allocazione
    // proporzionale alle righe. Va quindi prima del tetto sulle colonne e
    // prima della stima dei byte, che senza il conteggio reale delle colonne
    // ignorerebbe proprio quelle aggiunte dagli input con schemi disgiunti.
    let fields = union_schema_by_name(inputs, config.strict)?;
    if fields.len() > limits.max_columns {
        return Err(PlenoraError::ResourceLimit(format!(
            "concat_by_name supera max_columns: {} colonne di output > {}",
            fields.len(),
            limits.max_columns
        )));
    }

    // MODELLO per campo dello schema UNIONE: gli input privi di una colonna
    // contribuiscono una colonna di null che occupa memoria. Per ogni campo,
    // la larghezza massima osservata fra gli input che lo hanno, altrimenti
    // il pavimento del tipo. Il massimo delle larghezze totali degli input
    // darebbe zero a un input vuoto con molte colonne: il caso peggiore.
    let byte_per_riga = fields
        .iter()
        .map(|field| {
            inputs
                .iter()
                .filter_map(|input| {
                    input
                        .schema()
                        .index_of(field.name())
                        .ok()
                        .map(|index| crate::column_bytes_per_row(input.column(index).as_ref()))
                })
                .max()
                .unwrap_or_else(|| crate::type_bytes_floor(field.data_type()))
                .max(crate::type_bytes_floor(field.data_type()))
        })
        .try_fold(0_usize, |totale, larghezza| {
            totale.checked_add(larghezza).ok_or_else(|| {
                PlenoraError::ResourceLimit(
                    "concat_by_name: larghezza di riga non rappresentabile: stima non affidabile"
                        .into(),
                )
            })
        })?;
    crate::preflight_output_bytes("concat_by_name", rows, byte_per_riga, limits)?;
    let columns = plenora_core::avanzamento::con_iter(fields.iter(), |visite_controllate| {
        visite_controllate
            .map(|field| {
                let parts: Vec<ArrayRef> = inputs
                    .iter()
                    .map(|input| {
                        input.schema().index_of(field.name()).map_or_else(
                            |_| plenora_core::array_null(field.data_type(), input.num_rows()),
                            |index| Ok(Arc::clone(input.column(index))),
                        )
                    })
                    .collect::<Result<_>>()?;
                let refs: Vec<&dyn Array> = parts.iter().map(AsRef::as_ref).collect();
                plenora_core::arrow::select::concat::concat(&refs).map_err(PlenoraError::from)
            })
            .collect::<Result<Vec<_>>>()
    })??;
    let sorgenti = plenora_core::avanzamento::con_iter(inputs.iter(), |visite_controllate| {
        visite_controllate
            .map(|input| input.schema())
            .collect::<Vec<_>>()
    })?;
    let metadata = crate::metadata_schema_input(
        "concat_by_name",
        &plenora_core::avanzamento::con_iter(sorgenti.iter(), |visite_controllate| {
            visite_controllate.map(AsRef::as_ref).collect::<Vec<_>>()
        })?,
    )?;
    let schemas = plenora_core::avanzamento::con_iter(inputs.iter(), |visite_controllate| {
        visite_controllate.map(|b| b.schema()).collect::<Vec<_>>()
    })?;
    let schema = crate::geometry_provenance::vertical(
        &plenora_core::avanzamento::con_iter(schemas.iter(), |visite_controllate| {
            visite_controllate
                .map(std::convert::AsRef::as_ref)
                .collect::<Vec<_>>()
        })?,
        fields,
        metadata,
    )?;
    let schema = plenora_core::contract::geometry_metadata_policy::schema_effect(
        &schema,
        &plenora_core::avanzamento::con_iter(sorgenti.iter(), |visite_controllate| {
            visite_controllate.map(AsRef::as_ref).collect::<Vec<_>>()
        })?,
        plenora_core::contract::geometry_metadata_policy::Effect::Merge,
    )?;
    crate::batch_with_rows(Arc::new(schema), columns, rows)
}

/// Config di `table.cross_join`: nessun parametro (`{}`), campi sconosciuti
/// rifiutati.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CrossJoin {}

crate::kernel_verificato! {
/// Prodotto cartesiano tra due batch (ogni riga sinistra x ogni destra),
/// nell'ordine della sinistra e, per riga, della destra.
///
/// Nomi in output secondo la convenzione pandas: suffissi `_x`/`_y` sulle
/// colonne omonime.
///
/// # Errors
///
/// - `ResourceLimit`: overflow nel prodotto delle righe, righe oltre
///   `max_rows`, uscita stimata oltre `max_governed_memory_bytes` o colonne
///   oltre `max_columns`;
/// - `InvalidPlan`: nome d'uscita vuoto o oltre 1024 byte;
/// - `Schema`: collisione di nomi nelle colonne di output, metadati di
///   schema in conflitto.
pub fn cross_join, cross_join_verificato(
    left: &RecordBatch,
    right: &RecordBatch,
    _config: &CrossJoin,
    limits: &Limits,
) -> Result<RecordBatch>; [left, right] guardie {
    crate::require_geometry_support(&left.schema())?;
    crate::require_geometry_support(&right.schema())?;
    crate::require_join_geometry_support(&left.schema(), &right.schema())?;
} {
    let rows = left
        .num_rows()
        .checked_mul(right.num_rows())
        .ok_or_else(|| PlenoraError::ResourceLimit("overflow cross_join".into()))?;
    if rows > limits.max_rows {
        return Err(PlenoraError::ResourceLimit(
            "cross_join supera max_rows".into(),
        ));
    }
    // Preventivo: `rows` e' esatto e non e' stato allocato nulla, quindi
    // `max_governed_memory_bytes` puo' ancora impedire l'allocazione.
    //
    // Ogni riga di output affianca una riga sinistra E una destra: i byte si
    // SOMMANO (il massimo modellerebbe un impilamento). Si aggiungono i due
    // vettori di indici costruiti prima di `combine_horizontal`, lunghi
    // quanto l'output e invisibili a ogni misura su `left`/`right`.
    let indici_per_riga = 2 * std::mem::size_of::<Option<usize>>();
    // Somma CONTROLLATA: una stima saturata a `usize::MAX` passerebbe il
    // confronto con un budget anch'esso a fondo scala, cioe' autorizzerebbe
    // l'allocazione proprio quando il conto e' andato perduto.
    let byte_per_riga = crate::batch_bytes_per_row(left)?
        .checked_add(crate::batch_bytes_per_row(right)?)
        .and_then(|somma| somma.checked_add(indici_per_riga))
        .ok_or_else(|| {
            PlenoraError::ResourceLimit(
                "cross_join: larghezza di riga non rappresentabile: stima non affidabile".into(),
            )
        })?;
    crate::preflight_output_bytes("cross_join", rows, byte_per_riga, limits)?;
    let left_rows =
        plenora_core::avanzamento::con_iter(0..left.num_rows(), |visite_controllate| {
            visite_controllate
                .flat_map(|left| std::iter::repeat_n(Some(left), right.num_rows()))
                .collect::<Vec<_>>()
        })?;
    let right_rows =
        plenora_core::avanzamento::con_iter(0..left.num_rows(), |visite_controllate| {
            visite_controllate
                .flat_map(|_| (0..right.num_rows()).map(Some))
                .collect::<Vec<_>>()
        })?;
    combine_horizontal(
        left,
        right,
        &left_rows,
        &right_rows,
        &[],
        HorizontalNames::PandasCross,
        limits,
    )

}
}

/// Config di `table.semi_join` e `table.anti_join`; campi sconosciuti
/// rifiutati.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MembershipJoin {
    /// Colonne chiave della sinistra (obbligatorio, non vuoto).
    pub left_keys: Vec<String>,
    /// Colonne chiave della destra, tante quante `left_keys` e con lo stesso
    /// tipo Arrow coppia per coppia (obbligatorio).
    pub right_keys: Vec<String>,
}

fn membership_join(
    left: &RecordBatch,
    right: &RecordBatch,
    config: &MembershipJoin,
    keep_matches: bool,
) -> Result<RecordBatch> {
    membership_impl(left, right, config, keep_matches, true)
}

fn membership_impl(
    left: &RecordBatch,
    right: &RecordBatch,
    config: &MembershipJoin,
    keep_matches: bool,
    fast: bool,
) -> Result<RecordBatch> {
    if config.left_keys.is_empty() || config.left_keys.len() != config.right_keys.len() {
        return Err(PlenoraError::InvalidPlan(
            "chiavi membership join non valide".into(),
        ));
    }
    let left_keys =
        plenora_core::avanzamento::con_iter(config.left_keys.iter(), |visite_controllate| {
            visite_controllate
                .map(|name| column_index(left, name))
                .collect::<Result<Vec<_>>>()
        })??;
    let right_keys =
        plenora_core::avanzamento::con_iter(config.right_keys.iter(), |visite_controllate| {
            visite_controllate
                .map(|name| column_index(right, name))
                .collect::<Result<Vec<_>>>()
        })??;
    for (left_index, right_index) in left_keys.iter().zip(&right_keys) {
        plenora_core::avanzamento::checkpoint(1)?;
        plenora_core::contract::arrow_metadata::require_geometry_compatibility(
            left.schema().field(*left_index),
            &[],
            right.schema().field(*right_index),
            &[],
            plenora_core::contract::arrow_metadata::GeometryComparison::Reference,
        )?;
        if left.column(*left_index).data_type() != right.column(*right_index).data_type() {
            return Err(PlenoraError::Schema(
                "membership join richiede chiavi con tipi Arrow identici".into(),
            ));
        }
    }
    if fast {
        if let (Some(left_typed), Some(right_typed)) = (
            FastKeys::new(left, &left_keys),
            FastKeys::new(right, &right_keys),
        ) {
            return membership_fast(left, &left_typed, &right_typed, keep_matches);
        }
    }
    let right_keys =
        plenora_core::avanzamento::con_iter(0..right.num_rows(), |visite_controllate| {
            visite_controllate
                .filter_map(|row| key(right, &right_keys, row).transpose())
                .collect::<Result<HashSet<_>>>()
        })??;
    let rows = plenora_core::avanzamento::con_iter(0..left.num_rows(), |visite_controllate| {
        visite_controllate
            .filter_map(|row| {
                key(left, &left_keys, row)
                    .map(|value| {
                        (value.is_some_and(|value| right_keys.contains(&value)) == keep_matches)
                            .then_some(row)
                    })
                    .transpose()
            })
            .collect::<Result<Vec<_>>>()
    })??;
    select_rows(left, &rows)
}

/// Fast path di `semi_join`/`anti_join`: `HashSet` su chiavi native, stesse
/// righe (e stesso ordine) del percorso generico.
fn membership_fast<'a>(
    left: &'a RecordBatch,
    left_keys: &FastKeys<'a>,
    right_keys: &FastKeys<'a>,
    keep_matches: bool,
) -> Result<RecordBatch> {
    let right_set = RightSet::build(right_keys)?;
    let rows =
        if left_keys.rows >= MIN_RIGHE_PROBE_PARALLELO && !plenora_core::avanzamento::attivo() {
            // Probe in parallelo per chunk: gli indici restano in ordine crescente
            // perche' i chunk sono concatenati in ordine.
            let chunks = left_keys.rows.div_ceil(CHUNK_PROBE);
            (0..chunks)
                .into_par_iter()
                .map(|chunk| {
                    let start = chunk * CHUNK_PROBE;
                    let end = (start + CHUNK_PROBE).min(left_keys.rows);
                    membership_range(&right_set, left_keys, start..end, keep_matches)
                })
                .collect::<Result<Vec<_>>>()?
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
        } else {
            membership_range(&right_set, left_keys, 0..left_keys.rows, keep_matches)?
        };
    select_rows(left, &rows)
}

/// Insieme delle chiavi destre di semi/anti join: come `RightMap`, ma senza
/// le liste di righe (basta l'appartenenza).
enum RightSet<'a> {
    One(HashSet<KeyVal<'a>, FastHasher>),
    Many(HashSet<Box<[KeyVal<'a>]>, FastHasher>),
}

impl<'a> RightSet<'a> {
    fn build(right_keys: &FastKeys<'a>) -> Result<Self> {
        if right_keys.columns.len() == 1 {
            let mut set: HashSet<KeyVal<'a>, FastHasher> = HashSet::default();
            let column = &right_keys.columns[0];
            for row in 0..right_keys.rows {
                plenora_core::avanzamento::checkpoint(1)?;
                if let Some(key) = column.value(row) {
                    set.insert(key);
                }
            }
            return Ok(Self::One(set));
        }
        let mut buffer: Vec<KeyVal<'a>> = Vec::with_capacity(right_keys.columns.len());
        let mut set: HashSet<Box<[KeyVal<'a>]>, FastHasher> = HashSet::default();
        for row in 0..right_keys.rows {
            plenora_core::avanzamento::checkpoint(1)?;
            if let Some(key) = right_keys.get(row, &mut buffer) {
                set.insert(key.into());
            }
        }
        Ok(Self::Many(set))
    }

    fn contains(&self, left_keys: &FastKeys<'a>, row: usize, buffer: &mut Vec<KeyVal<'a>>) -> bool {
        match self {
            Self::One(set) => left_keys.columns[0]
                .value(row)
                .is_some_and(|key| set.contains(&key)),
            Self::Many(set) => left_keys
                .get(row, buffer)
                .is_some_and(|key| set.contains(key)),
        }
    }
}

/// Righe sinistre di un intervallo che soddisfano la membership, in ordine.
fn membership_range(
    right_set: &RightSet<'_>,
    left_keys: &FastKeys<'_>,
    range: std::ops::Range<usize>,
    keep_matches: bool,
) -> Result<Vec<usize>> {
    let mut buffer = Vec::with_capacity(left_keys.columns.len());
    Ok(plenora_core::avanzamento::con_iter(range, |iter| {
        iter.filter(|row| right_set.contains(left_keys, *row, &mut buffer) == keep_matches)
            .collect()
    })?)
}

crate::kernel_verificato! {
/// Righe di `left` la cui chiave ha almeno un match in `right` (ordine
/// sinistro conservato, ogni riga al piu' una volta). Una chiave con una
/// colonna nulla non ha match.
///
/// # Errors
///
/// - `InvalidPlan`: chiavi vuote o cardinalita' diversa tra i due lati;
/// - `Schema`: colonna chiave assente, tipi Arrow delle chiavi non
///   identici, cella chiave senza testo (date32/timestamp fuori intervallo,
///   dizionario malformato);
/// - `ResourceLimit`, `DataMapping` (`arrow error: …`): gli errori di `select_rows`
///   sull'output (indice oltre `u32::MAX`, errore Arrow della `take`).
pub fn semi_join, semi_join_verificato(
    left: &RecordBatch,
    right: &RecordBatch,
    config: &MembershipJoin,
) -> Result<RecordBatch>; [left, right] guardie {
    crate::require_geometry_support(&left.schema())?;
    crate::require_geometry_support(&right.schema())?;
} {
    membership_join(left, right, config, true)

}
}

crate::kernel_verificato! {
/// Righe di `left` la cui chiave NON ha match in `right` (ordine sinistro
/// conservato). Una riga con una colonna chiave nulla non ha match, quindi
/// resta.
///
/// # Errors
///
/// Come `semi_join`.
pub fn anti_join, anti_join_verificato(
    left: &RecordBatch,
    right: &RecordBatch,
    config: &MembershipJoin,
) -> Result<RecordBatch>; [left, right] guardie {
    crate::require_geometry_support(&left.schema())?;
    crate::require_geometry_support(&right.schema())?;
} {
    membership_join(left, right, config, false)

}
}

/// Direzione della ricerca di `table.asof_join` (`direction`, default
/// `backward`).
#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AsOfDirection {
    /// `backward`: il valore destro piu' grande `<=` di quello sinistro
    /// (`<` senza `allow_exact`); a parita' la riga destra di indice piu'
    /// alto.
    Backward,
    /// `forward`: il valore destro piu' piccolo `>=` (`>` senza
    /// `allow_exact`); a parita' la riga destra di indice piu' basso.
    Forward,
    /// `nearest`: il piu' vicino fra il candidato `backward` e quello
    /// `forward`; a pari distanza quello `backward`.
    Nearest,
}

const fn default_asof_direction() -> AsOfDirection {
    AsOfDirection::Backward
}

/// Config di `table.asof_join`; campi sconosciuti rifiutati.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AsOfJoin {
    /// Colonna ordinata della sinistra, `Int64` o `Float64` (obbligatorio).
    pub left_on: String,
    /// Colonna ordinata della destra, dello stesso tipo di `left_on`
    /// (obbligatorio); non compare nell'uscita.
    pub right_on: String,
    /// Colonne di gruppo della sinistra; default nessuna (un solo gruppo).
    #[serde(default)]
    pub left_by: Vec<String>,
    /// Colonne di gruppo della destra, tante quante `left_by` e con lo
    /// stesso tipo coppia per coppia; default nessuna. Non compaiono
    /// nell'uscita.
    #[serde(default)]
    pub right_by: Vec<String>,
    /// Direzione della ricerca; default `backward`.
    #[serde(default = "default_asof_direction")]
    pub direction: AsOfDirection,
    /// Distanza massima `|destra - sinistra|`, finita e `>= 0`; assente:
    /// nessun limite (`null` si rifiuta: si omette). Letta esatta ([`NumeroConfig`]): un intero
    /// che il double non rappresenta si rifiuta ([`AsOfJoin::tolleranza`]).
    #[serde(default, deserialize_with = "crate::mai_null")]
    pub tolerance: Option<NumeroConfig>,
    /// Default `true`; con `false` un candidato con valore uguale non si
    /// abbina.
    #[serde(default = "default_true")]
    pub allow_exact: bool,
}

const fn default_true() -> bool {
    true
}

impl AsOfJoin {
    /// Regole sulla sola config, condivise da kernel e analisi dei
    /// contratti: `left_by` e `right_by` della stessa lunghezza; `tolerance`
    /// finita, `>= 0` e, se intera, esatta in f64 ([`AsOfJoin::tolleranza`]);
    /// `tolerance = 0` con `allow_exact = false` non abbina mai (resterebbe
    /// solo il candidato a distanza zero, che `allow_exact` esclude), quindi il lato destro sarebbe tutto null: si rifiuta.
    ///
    /// # Errors
    ///
    /// `InvalidPlan` per ciascuna delle regole.
    pub fn verifica_parametri(&self) -> Result<()> {
        if self.left_by.len() != self.right_by.len() {
            return Err(PlenoraError::InvalidPlan(
                "left_by/right_by di cardinalita' diversa".into(),
            ));
        }
        match self.tolleranza()? {
            Some(tolerance) if tolerance == 0.0 && !self.allow_exact => {
                Err(PlenoraError::InvalidPlan(
                    "tolerance 0 con allow_exact=false non abbina mai".into(),
                ))
            }
            _ => Ok(()),
        }
    }

    /// La tolleranza come double, se c'e'.
    ///
    /// Un intero scritto che il double non rappresenta (oltre 2^53) si
    /// rifiuta: diventando il double piu' vicino sarebbe un'altra soglia,
    /// senza errore. Un decimale vale il double piu' vicino, come le chiavi.
    /// La chiama [`AsOfJoin::verifica_parametri`], condivisa da kernel e
    /// analisi dei contratti.
    ///
    /// # Errors
    ///
    /// `InvalidPlan` se la tolleranza e' negativa, non finita o un intero
    /// non rappresentabile esattamente.
    pub fn tolleranza(&self) -> Result<Option<f64>> {
        let Some(tolleranza) = self.tolerance else {
            return Ok(None);
        };
        let double = tolleranza.double();
        let intero_inesatto = match tolleranza.esatto() {
            NumericBound::I64(intero) => exact_f64_from_i64(intero).is_none(),
            NumericBound::U64(intero) => crate::exact_f64_from_u64(intero).is_none(),
            NumericBound::Decimal { .. } | NumericBound::F64(_) => false,
        };
        if !double.is_finite() || double < 0.0 || intero_inesatto {
            return Err(PlenoraError::InvalidPlan(
                "asof_join: tolerance non valida (finita, >= 0, un intero esatto in f64)".into(),
            ));
        }
        Ok(Some(double))
    }
}

/// `a - b` come somma esatta `s + e` (`TwoSum` di Knuth): `s` e' la
/// differenza arrotondata, `e` il resto, e `s + e` vale esattamente `a - b`
/// finche' `s` e' finito.
fn differenza_esatta(a: f64, b: f64) -> (f64, f64) {
    let meno_b = -b;
    let s = a + meno_b;
    let b_virtuale = s - a;
    let a_virtuale = s - b_virtuale;
    let e = (a - a_virtuale) + (meno_b - b_virtuale);
    (s, e)
}

/// Ordine esatto fra due differenze `a1 - b1` e `a2 - b2` di double finiti.
///
/// L'arrotondamento e' monotono: se le differenze arrotondate sono diverse
/// decidono loro, se sono uguali decide il resto esatto. Se una trabocca
/// (entrambi gli operandi oltre `2^969` in modulo) si confrontano le meta',
/// esatte per operandi normali.
fn confronta_differenze(a1: f64, b1: f64, a2: f64, b2: f64) -> Ordering {
    let (s1, e1) = differenza_esatta(a1, b1);
    let (s2, e2) = differenza_esatta(a2, b2);
    if !s1.is_finite() || !s2.is_finite() {
        if s1.is_finite() || s2.is_finite() {
            return s1.partial_cmp(&s2).unwrap_or(Ordering::Equal);
        }
        return confronta_differenze(a1 * 0.5, b1 * 0.5, a2 * 0.5, b2 * 0.5);
    }
    // `partial_cmp`, non `total_cmp`: uno zero negativo (resto nullo, o
    // `-0.0 - 0.0`) vale lo zero. Finiti, nessun NaN.
    let ordine = |x: f64, y: f64| x.partial_cmp(&y).unwrap_or(Ordering::Equal);
    ordine(s1, s2).then(ordine(e1, e2))
}

/// `|candidato - chiave| <= limite`, deciso sulla distanza **esatta**: la
/// differenza arrotondata puo' cadere sul limite quando la distanza vera e'
/// appena sopra.
fn entro_tolleranza(candidato: f64, chiave: f64, limite: f64) -> bool {
    let (alto, basso) = if candidato >= chiave {
        (candidato, chiave)
    } else {
        (chiave, candidato)
    };
    confronta_differenze(alto, basso, limite, 0.0) != Ordering::Greater
}

/// Valore `on` della riga da array tipizzato (fast path di `asof_join`).
///
/// Stessa conversione di `scalar_as_f64`: un Int64 senza `f64` esatto e' un
/// errore `Schema` (mai arrotondato), null in ingresso -> null in uscita.
///
/// La verifica e' `exact_f64_from_i64`, non `to_f64()`, che arrotonda in
/// silenzio: due istanti distinti diventerebbero uguali e la ricerca del
/// candidato piu' vicino sceglierebbe la riga sbagliata.
fn asof_on_value(array: &dyn Array, row: usize) -> Result<Option<f64>> {
    if let Some(values) = array.as_any().downcast_ref::<Int64Array>() {
        return values
            .is_valid(row)
            .then(|| {
                exact_f64_from_i64(values.value(row)).ok_or_else(|| {
                    PlenoraError::Schema("intero non rappresentabile come f64".into())
                })
            })
            .transpose();
    }
    let values = array
        .as_any()
        .downcast_ref::<Float64Array>()
        .ok_or_else(|| PlenoraError::Schema("asof_join richiede chiavi Int64 o Float64".into()))?;
    Ok(values.is_valid(row).then(|| values.value(row)))
}

/// Righe destre del fast path di `asof_join`: build con chiavi native
/// (`FastKeys`, nessuna stringa per riga) e probe con buffer riusato.
#[allow(clippy::too_many_arguments)] // Parametri gia' risolti dal chiamante (hot path minimale): nessun ricalcolo.
fn asof_right_rows_fast(
    left: &RecordBatch,
    right: &RecordBatch,
    config: &AsOfJoin,
    left_on: usize,
    right_on: usize,
    left_keys: &FastKeys,
    right_keys: &FastKeys,
) -> Result<Vec<Option<usize>>> {
    // Build sul lato destro: la chiave e' clonata solo al primo inserimento
    // del gruppo (pattern gia' usato nei contatori dei limiti).
    let tolleranza = config.tolleranza()?;
    let mut groups: HashMap<Vec<KeyVal>, Vec<(f64, usize)>, FastHasher> = HashMap::default();
    let mut buffer: Vec<KeyVal> = Vec::new();
    for row in 0..right.num_rows() {
        plenora_core::avanzamento::checkpoint(1)?;
        let Some(group) = right_keys.get(row, &mut buffer) else {
            continue;
        };
        let Some(value) = asof_on_value(right.column(right_on).as_ref(), row)? else {
            continue;
        };
        if value.is_finite() {
            if let Some(rows) = groups.get_mut(group) {
                rows.push((value, row));
            } else {
                groups.insert(group.to_vec(), vec![(value, row)]);
            }
        }
    }
    for rows in groups.values_mut() {
        plenora_core::avanzamento::checkpoint(1)?;
        plenora_core::avanzamento::ordina(rows, |left, right| {
            left.0.total_cmp(&right.0).then(left.1.cmp(&right.1))
        })?;
    }
    let mut right_rows = Vec::with_capacity(left.num_rows());
    for row in 0..left.num_rows() {
        plenora_core::avanzamento::checkpoint(1)?;
        let matched = match (
            left_keys.get(row, &mut buffer),
            asof_on_value(left.column(left_on).as_ref(), row)?,
        ) {
            (Some(group), Some(value)) if value.is_finite() => groups
                .get(group)
                .and_then(|rows| choose_asof(rows, value, &config.direction, config.allow_exact))
                .filter(|(candidate, _)| {
                    tolleranza.is_none_or(|limite| entro_tolleranza(*candidate, value, limite))
                })
                .map(|(_, row)| row),
            _ => None,
        };
        right_rows.push(matched);
    }
    Ok(right_rows)
}

/// Righe destre del percorso generico di `asof_join` (chiave testuale
/// `group_key` + `scalar_as_f64`): riferimento di parita' del fast path
/// tipizzato — stesso risultato per costruzione, usato come fallback per i
/// tipi `by` fuori dal set nativo.
#[allow(clippy::too_many_arguments)] // Parametri gia' risolti dal chiamante: nessun ricalcolo.
fn asof_right_rows_generic(
    left: &RecordBatch,
    right: &RecordBatch,
    config: &AsOfJoin,
    left_by: &[usize],
    right_by: &[usize],
    left_on: usize,
    right_on: usize,
) -> Result<Vec<Option<usize>>> {
    let tolleranza = config.tolleranza()?;
    let mut groups: HashMap<Vec<u8>, Vec<(f64, usize)>> = HashMap::new();
    for row in 0..right.num_rows() {
        plenora_core::avanzamento::checkpoint(1)?;
        let Some(group) = group_key(right, right_by, row)? else {
            continue;
        };
        let Some(value) = scalar_as_f64(right.column(right_on).as_ref(), row)? else {
            continue;
        };
        if value.is_finite() {
            groups.entry(group).or_default().push((value, row));
        }
    }
    for rows in groups.values_mut() {
        plenora_core::avanzamento::checkpoint(1)?;
        plenora_core::avanzamento::ordina(rows, |left, right| {
            left.0.total_cmp(&right.0).then(left.1.cmp(&right.1))
        })?;
    }
    let mut right_rows = Vec::with_capacity(left.num_rows());
    for row in 0..left.num_rows() {
        plenora_core::avanzamento::checkpoint(1)?;
        let matched = match (
            group_key(left, left_by, row)?,
            scalar_as_f64(left.column(left_on).as_ref(), row)?,
        ) {
            (Some(group), Some(value)) if value.is_finite() => groups
                .get(&group)
                .and_then(|rows| choose_asof(rows, value, &config.direction, config.allow_exact))
                .filter(|(candidate, _)| {
                    tolleranza.is_none_or(|limite| entro_tolleranza(*candidate, value, limite))
                })
                .map(|(_, row)| row),
            _ => None,
        };
        right_rows.push(matched);
    }
    Ok(right_rows)
}

fn group_key(batch: &RecordBatch, indices: &[usize], row: usize) -> Result<Option<Vec<u8>>> {
    if indices.is_empty() {
        Ok(Some(Vec::new()))
    } else {
        key(batch, indices, row)
    }
}

fn choose_asof(
    candidates: &[(f64, usize)],
    needle: f64,
    direction: &AsOfDirection,
    allow_exact: bool,
) -> Option<(f64, usize)> {
    let backward_split = candidates.partition_point(|(value, _)| {
        if allow_exact {
            *value <= needle
        } else {
            *value < needle
        }
    });
    let forward_split = candidates.partition_point(|(value, _)| {
        if allow_exact {
            *value < needle
        } else {
            *value <= needle
        }
    });
    let forward = candidates.get(forward_split).copied();
    let backward = backward_split
        .checked_sub(1)
        .and_then(|index| candidates.get(index))
        .copied();
    match direction {
        AsOfDirection::Backward => backward,
        AsOfDirection::Forward => forward,
        AsOfDirection::Nearest => match (backward, forward) {
            (Some(before), Some(after)) => {
                // Distanze confrontate esatte: arrotondate, due distanze
                // diverse possono risultare pari e scegliere il lato sbagliato.
                if confronta_differenze(needle, before.0, after.0, needle) == Ordering::Greater {
                    Some(after)
                } else {
                    Some(before)
                }
            }
            (before, after) => before.or(after),
        },
    }
}

crate::kernel_verificato! {
/// Join asof: ogni riga sinistra e' associata alla riga destra piu' vicina
/// sulla chiave ordinata, per gruppo `by`.
///
/// Chiavi `on` numeriche (Int64/Float64) con lo stesso tipo Arrow sui due
/// lati; il match rispetta `direction`, `tolerance` e `allow_exact`. Una
/// riga per riga sinistra, nel suo ordine; valori `on` nulli o non finiti e
/// gruppi con una colonna nulla non si abbinano. Le colonne destre
/// `on`/`by` sono omesse dall'output, le altre omonime di una sinistra
/// prendono suffisso `_R`.
///
/// # Errors
///
/// - `InvalidPlan`: le regole di [`AsOfJoin::verifica_parametri`]
///   (cardinalita' diversa tra `left_by` e `right_by`, `tolerance` non
///   finita o negativa, `tolerance = 0` con `allow_exact = false`); nome
///   d'uscita vuoto o oltre 1024 byte;
/// - `Schema`: colonna assente, chiavi `on` non numeriche o di tipo diverso
///   tra i lati, tipi `by` incompatibili, collisione di nomi in output,
///   metadati di schema in conflitto, valore `on` Int64 senza un `f64`
///   esatto, cella `by` senza testo;
/// - `ResourceLimit`: colonne d'uscita oltre `max_columns`.
pub fn asof_join, asof_join_verificato(
    left: &RecordBatch,
    right: &RecordBatch,
    config: &AsOfJoin,
    limits: &Limits,
) -> Result<RecordBatch>; [left, right] guardie {
    crate::require_geometry_support(&left.schema())?;
    crate::require_geometry_support(&right.schema())?;
    crate::require_join_geometry_support(&left.schema(), &right.schema())?;
    config.verifica_parametri()?;
} {
    let left_on = column_index(left, &config.left_on)?;
    let right_on = column_index(right, &config.right_on)?;
    if left.column(left_on).data_type() != right.column(right_on).data_type()
        || !matches!(
            left.column(left_on).data_type(),
            plenora_core::arrow::schema::DataType::Int64
                | plenora_core::arrow::schema::DataType::Float64
        )
    {
        return Err(PlenoraError::Schema(
            "asof_join richiede chiavi numeriche con tipi Arrow identici".into(),
        ));
    }
    let left_by =
        plenora_core::avanzamento::con_iter(config.left_by.iter(), |visite_controllate| {
            visite_controllate
                .map(|name| column_index(left, name))
                .collect::<Result<Vec<_>>>()
        })??;
    let right_by =
        plenora_core::avanzamento::con_iter(config.right_by.iter(), |visite_controllate| {
            visite_controllate
                .map(|name| column_index(right, name))
                .collect::<Result<Vec<_>>>()
        })??;
    for (left_index, right_index) in left_by.iter().zip(&right_by) {
        plenora_core::avanzamento::checkpoint(1)?;
        plenora_core::contract::arrow_metadata::require_geometry_compatibility(
            left.schema().field(*left_index),
            &[],
            right.schema().field(*right_index),
            &[],
            plenora_core::contract::arrow_metadata::GeometryComparison::Reference,
        )?;
        if left.column(*left_index).data_type() != right.column(*right_index).data_type() {
            return Err(PlenoraError::Schema(
                "asof_join: tipi by incompatibili".into(),
            ));
        }
    }
    // Fast path tipizzato (hot path minimale): chiavi `by` native (uguaglianza identica
    // alla chiave stringa — invariante documentata di `KeyVal`) e `on` da
    // array tipizzati; se un tipo `by` non e' coperto, il percorso
    // generico per chiave testuale (stesso risultato, per costruzione).
    if let (Some(left_keys), Some(right_keys)) = (
        FastKeys::new(left, &left_by),
        FastKeys::new(right, &right_by),
    ) {
        let right_rows = asof_right_rows_fast(
            left,
            right,
            config,
            left_on,
            right_on,
            &left_keys,
            &right_keys,
        )?;
        let left_rows =
            plenora_core::avanzamento::con_iter(0..left.num_rows(), |visite_controllate| {
                visite_controllate.map(Some).collect::<Vec<_>>()
            })?;
        let mut omitted = vec![right_on];
        omitted.extend(right_by);
        return combine_horizontal(
            left,
            right,
            &left_rows,
            &right_rows,
            &omitted,
            HorizontalNames::AsOf,
            limits,
        );
    }
    let right_rows =
        asof_right_rows_generic(left, right, config, &left_by, &right_by, left_on, right_on)?;
    let left_rows =
        plenora_core::avanzamento::con_iter(0..left.num_rows(), |visite_controllate| {
            visite_controllate.map(Some).collect::<Vec<_>>()
        })?;
    let mut omitted = vec![right_on];
    omitted.extend(right_by);
    combine_horizontal(
        left,
        right,
        &left_rows,
        &right_rows,
        &omitted,
        HorizontalNames::AsOf,
        limits,
    )

}
}

// ---------------------------------------------------------------------------
// Test-oracolo del fast path di join/semi_join/anti_join: l'output del fast
// path (`join_impl`/`membership_impl` con `fast = true`) dev'essere
// byte-identico a quello del percorso generico
// (`fast = false`): stesse righe nello stesso ordine, stessi tipi e nomi,
// stesse null mask, stessi valori (Float64 confrontato sui bit).
// ---------------------------------------------------------------------------
#[deny(clippy::disallowed_methods)]
#[cfg(test)]
mod tests {
    use super::*;

    /// Hash distinti di un insieme di chiavi di join, con l'hasher delle
    /// mappe dei join.
    fn hash_distinti<K: std::hash::Hash>(chiavi: impl Iterator<Item = K>) -> usize {
        use std::hash::BuildHasher;
        chiavi
            .map(|chiave| FastHasher::default().hash_one(&chiave))
            .collect::<HashSet<_>>()
            .len()
    }

    /// Le chiavi di testo e composte delle mappe dei join non collidono sui
    /// 64 bit: senza il ripiegamento di `KeyHasher` un milione di codici
    /// `CUST-%08d` davano 960 000 hash anche senza avversario.
    #[test]
    fn le_mappe_dei_join_separano_testi_e_chiavi_composte() {
        let testi = (0..1_000_000_u32)
            .map(|indice| format!("CUST-{indice:08}"))
            .collect::<Vec<_>>();
        assert_eq!(
            hash_distinti(testi.iter().map(|testo| KeyVal::Utf8(testo))),
            1_000_000
        );
        let composte = (0..1_000_000_u32)
            .map(|indice| format!("k{}", indice / 1000))
            .collect::<Vec<_>>();
        assert_eq!(
            hash_distinti(composte.iter().zip(0_i64..).map(
                |(testo, indice)| -> Box<[KeyVal<'_>]> {
                    vec![KeyVal::Int64(indice % 1000), KeyVal::Utf8(testo)].into_boxed_slice()
                },
            )),
            1_000_000
        );
        assert_eq!(
            hash_distinti((0_i64..1_000_000).map(|indice| {
                vec![KeyVal::Int64(indice), KeyVal::Int64(indice * 7)].into_boxed_slice()
            })),
            1_000_000
        );
    }
    use crate::test_support::{assert_batches_identical, nullable_batch as batch};
    use plenora_core::arrow::array::Date32Array;

    fn i64_column(values: &[Option<i64>]) -> ArrayRef {
        Arc::new(Int64Array::from(values.to_vec()))
    }

    fn utf8_column(values: &[Option<&str>]) -> ArrayRef {
        Arc::new(StringArray::from(values.to_vec()))
    }

    fn f64_column(values: &[Option<f64>]) -> ArrayRef {
        Arc::new(Float64Array::from(values.to_vec()))
    }

    /// Parita' fast/generico di `asof_join`: stesse righe destre, stessi
    /// indici, su tutte le direzioni, `allow_exact` e tolleranze.
    fn assert_asof_parity(on_is_float: bool) {
        let right = batch(vec![
            (
                "on",
                if on_is_float {
                    f64_column(&[
                        Some(10.0),
                        Some(4.0),
                        Some(7.0),
                        Some(f64::NAN),
                        Some(-0.0),
                        Some(3.0),
                        None,
                    ])
                } else {
                    i64_column(&[Some(10), Some(4), Some(7), Some(0), Some(0), Some(3), None])
                },
            ),
            (
                "by",
                utf8_column(&[
                    Some("a"),
                    Some("a"),
                    Some("b"),
                    Some("b"),
                    Some("b"),
                    None,
                    Some("a"),
                ]),
            ),
            (
                "by2",
                i64_column(&[
                    Some(1),
                    Some(1),
                    Some(2),
                    Some(2),
                    Some(2),
                    Some(9),
                    Some(1),
                ]),
            ),
        ]);
        let left = batch(vec![
            (
                "on",
                if on_is_float {
                    f64_column(&[Some(5.0), Some(8.0), Some(-0.0), Some(1.0), Some(6.0)])
                } else {
                    i64_column(&[Some(5), Some(8), Some(0), Some(1), Some(6)])
                },
            ),
            (
                "by",
                utf8_column(&[Some("a"), Some("b"), Some("b"), None, Some("a")]),
            ),
            (
                "by2",
                i64_column(&[Some(1), Some(2), Some(2), Some(9), Some(1)]),
            ),
        ]);
        let left_by = [1, 2];
        let right_by = [1, 2];
        let left_keys = FastKeys::new(&left, &left_by).expect("fast keys left");
        let right_keys = FastKeys::new(&right, &right_by).expect("fast keys right");
        for (direction, allow_exact, tolerance) in [
            (AsOfDirection::Backward, true, None),
            (AsOfDirection::Backward, false, None),
            (AsOfDirection::Forward, true, None),
            (AsOfDirection::Forward, false, Some(1.5.into())),
            (AsOfDirection::Nearest, true, Some(1.5.into())),
            (AsOfDirection::Nearest, false, None),
        ] {
            let config = AsOfJoin {
                left_on: "on".into(),
                right_on: "on".into(),
                left_by: vec!["by".into(), "by2".into()],
                right_by: vec!["by".into(), "by2".into()],
                direction,
                tolerance,
                allow_exact,
            };
            let fast = asof_right_rows_fast(&left, &right, &config, 0, 0, &left_keys, &right_keys)
                .expect("fast");
            let reference =
                asof_right_rows_generic(&left, &right, &config, &left_by, &right_by, 0, 0)
                    .expect("generic");
            assert_eq!(
                fast, reference,
                "parita' fast/generico (on_is_float={on_is_float}): {config:?}"
            );
        }
    }

    #[test]
    fn asof_fast_matches_generic_on_composite_keys_float_and_int() {
        assert_asof_parity(true);
        assert_asof_parity(false);
    }

    #[test]
    fn asof_falls_back_to_generic_for_unsupported_by_types() {
        // Una colonna `by` Date32 non e' nel set nativo di `FastKeys`: il
        // join usa il percorso generico (fallback), senza errori.
        let right = batch(vec![
            ("on", f64_column(&[Some(1.0), Some(5.0), Some(9.0)])),
            (
                "by",
                Arc::new(Date32Array::from(vec![Some(10), Some(10), Some(20)])) as ArrayRef,
            ),
        ]);
        let left = batch(vec![
            ("on", f64_column(&[Some(4.0), Some(8.0)])),
            (
                "by",
                Arc::new(Date32Array::from(vec![Some(10), Some(20)])) as ArrayRef,
            ),
        ]);
        let config = AsOfJoin {
            left_on: "on".into(),
            right_on: "on".into(),
            left_by: vec!["by".into()],
            right_by: vec!["by".into()],
            direction: AsOfDirection::Backward,
            tolerance: None,
            allow_exact: true,
        };
        let output = asof_join(&left, &right, &config, &Limits::default()).expect("fallback");
        assert_eq!(output.num_rows(), 2);
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "Solo diagnostica nel ramo panic dopo il confronto completo dei risultati."
    )]
    fn assert_join_identical(
        left: &RecordBatch,
        right: &RecordBatch,
        left_keys: &[&str],
        right_keys: &[&str],
        hows: &[JoinHow],
    ) {
        for how in hows {
            let config = Join {
                left_keys: left_keys.iter().map(|key| (*key).to_owned()).collect(),
                right_keys: right_keys.iter().map(|key| (*key).to_owned()).collect(),
                how: match how {
                    JoinHow::Inner => JoinHow::Inner,
                    JoinHow::Left => JoinHow::Left,
                    JoinHow::Right => JoinHow::Right,
                    JoinHow::Outer => JoinHow::Outer,
                },
            };
            let fast = join_impl(left, right, &config, &Limits::default(), true);
            let reference = join_impl(left, right, &config, &Limits::default(), false);
            match (fast, reference) {
                (Ok(fast), Ok(reference)) => assert_batches_identical(&fast, &reference),
                (Err(fast), Err(reference)) => {
                    assert_eq!(fast.to_string(), reference.to_string(), "errore join");
                }
                (fast, reference) => panic!(
                    "esiti diversi: fast {}, reference {}",
                    fast.is_ok(),
                    reference.is_ok()
                ),
            }
        }
    }

    fn assert_membership_identical(
        left: &RecordBatch,
        right: &RecordBatch,
        left_keys: &[&str],
        right_keys: &[&str],
    ) {
        let config = MembershipJoin {
            left_keys: left_keys.iter().map(|key| (*key).to_owned()).collect(),
            right_keys: right_keys.iter().map(|key| (*key).to_owned()).collect(),
        };
        for keep_matches in [true, false] {
            let fast =
                membership_impl(left, right, &config, keep_matches, true).expect("membership fast");
            let reference = membership_impl(left, right, &config, keep_matches, false)
                .expect("membership reference");
            assert_batches_identical(&fast, &reference);
        }
    }

    const ALL_HOWS: [JoinHow; 4] = [
        JoinHow::Inner,
        JoinHow::Left,
        JoinHow::Right,
        JoinHow::Outer,
    ];

    /// Chiavi Int64 con duplicati su entrambi i lati (molti-a-molti) e null.
    fn left_i64() -> RecordBatch {
        batch(vec![
            (
                "k",
                i64_column(&[Some(1), Some(2), Some(2), None, Some(3), Some(2), Some(7)]),
            ),
            (
                "lv",
                i64_column(&[
                    Some(10),
                    Some(11),
                    Some(12),
                    Some(13),
                    Some(14),
                    Some(15),
                    Some(16),
                ]),
            ),
        ])
    }

    fn right_i64() -> RecordBatch {
        batch(vec![
            (
                "k",
                i64_column(&[Some(2), Some(2), Some(3), Some(5), None, Some(7)]),
            ),
            (
                "rv",
                i64_column(&[Some(20), Some(21), Some(22), Some(23), Some(24), Some(25)]),
            ),
        ])
    }

    #[test]
    fn fast_join_int64_matches_generic() {
        assert_join_identical(&left_i64(), &right_i64(), &["k"], &["k"], &ALL_HOWS);
    }

    #[test]
    fn fast_join_uint64_matches_generic() {
        let left = batch(vec![(
            "k",
            Arc::new(UInt64Array::from(vec![
                Some(1),
                Some(2),
                Some(2),
                None,
                Some(9),
            ])) as ArrayRef,
        )]);
        let right = batch(vec![(
            "k",
            Arc::new(UInt64Array::from(vec![Some(2), Some(2), Some(9), None])) as ArrayRef,
        )]);
        // UInt64 e' fra i tipi che `coalesce` fonde: tutti e quattro i
        // `how`, in due chiamate.
        assert_join_identical(
            &left,
            &right,
            &["k"],
            &["k"],
            &[JoinHow::Inner, JoinHow::Left],
        );
        assert_join_identical(
            &left,
            &right,
            &["k"],
            &["k"],
            &[JoinHow::Right, JoinHow::Outer],
        );
    }

    #[test]
    fn fast_join_utf8_matches_generic() {
        let left = batch(vec![
            (
                "k",
                utf8_column(&[Some("a"), Some("b"), Some("b"), None, Some("c"), Some("b")]),
            ),
            (
                "lt",
                utf8_column(&[
                    Some("x"),
                    Some("y"),
                    Some("z"),
                    Some("w"),
                    Some("v"),
                    Some("u"),
                ]),
            ),
        ]);
        let right = batch(vec![
            ("k", utf8_column(&[Some("b"), Some("b"), None, Some("c")])),
            ("rv", i64_column(&[Some(1), Some(2), Some(3), Some(4)])),
        ]);
        assert_join_identical(&left, &right, &["k"], &["k"], &ALL_HOWS);
    }

    #[test]
    fn fast_join_float64_special_values() {
        let nan_a = f64::from_bits(0x7ff8_0000_0000_0000);
        let nan_b = f64::from_bits(0x7ff8_0000_0000_0001);
        let nan_c = f64::from_bits(0xfff8_0000_0000_0000);
        let left = batch(vec![(
            "k",
            Arc::new(Float64Array::from(vec![
                Some(0.0),
                Some(-0.0),
                Some(nan_a),
                Some(1.5),
                Some(f64::INFINITY),
                None,
                Some(nan_c),
                Some(f64::NEG_INFINITY),
            ])) as ArrayRef,
        )]);
        let right = batch(vec![
            (
                "k",
                Arc::new(Float64Array::from(vec![
                    Some(-0.0),
                    Some(0.0),
                    Some(nan_b),
                    Some(nan_b),
                    Some(1.5),
                    Some(f64::NEG_INFINITY),
                    Some(f64::INFINITY),
                    None,
                ])) as ArrayRef,
            ),
            (
                "rv",
                i64_column(&[
                    Some(0),
                    Some(1),
                    Some(2),
                    Some(3),
                    Some(4),
                    Some(5),
                    Some(6),
                    Some(7),
                ]),
            ),
        ]);
        // NaN matcha NaN (stringa "NaN" per ogni bit pattern), -0.0 non matcha
        // 0.0 ("-0" vs "0"), infiniti distinti per segno.
        assert_join_identical(&left, &right, &["k"], &["k"], &ALL_HOWS);
    }

    #[test]
    fn fast_join_boolean_matches_generic() {
        let left = batch(vec![(
            "k",
            Arc::new(BooleanArray::from(vec![
                Some(true),
                Some(false),
                Some(true),
                None,
            ])) as ArrayRef,
        )]);
        let right = batch(vec![
            (
                "k",
                Arc::new(BooleanArray::from(vec![
                    Some(true),
                    Some(true),
                    None,
                    Some(false),
                ])) as ArrayRef,
            ),
            ("rv", i64_column(&[Some(1), Some(2), Some(3), Some(4)])),
        ]);
        assert_join_identical(&left, &right, &["k"], &["k"], &ALL_HOWS);
    }

    #[test]
    fn fast_join_multi_column_mixed_matches_generic() {
        let left = batch(vec![
            (
                "ka",
                i64_column(&[Some(1), Some(1), Some(2), None, Some(3), Some(1)]),
            ),
            (
                "kb",
                utf8_column(&[Some("a"), Some("a"), None, Some("b"), Some("c"), Some("b")]),
            ),
            (
                "kf",
                Arc::new(Float64Array::from(vec![
                    Some(0.5),
                    Some(0.5),
                    Some(1.5),
                    Some(2.5),
                    Some(f64::NAN),
                    Some(0.5),
                ])) as ArrayRef,
            ),
        ]);
        let right = batch(vec![
            (
                "ka",
                i64_column(&[Some(1), Some(1), Some(2), Some(3), None, Some(1)]),
            ),
            (
                "kb",
                utf8_column(&[Some("a"), Some("a"), None, Some("c"), Some("b"), Some("b")]),
            ),
            (
                "kf",
                Arc::new(Float64Array::from(vec![
                    Some(0.5),
                    Some(0.5),
                    Some(1.5),
                    Some(f64::NAN),
                    Some(2.5),
                    Some(0.5),
                ])) as ArrayRef,
            ),
            (
                "rv",
                i64_column(&[Some(0), Some(1), Some(2), Some(3), Some(4), Some(5)]),
            ),
        ]);
        assert_join_identical(
            &left,
            &right,
            &["ka", "kb", "kf"],
            &["ka", "kb", "kf"],
            &ALL_HOWS,
        );
    }

    #[test]
    fn fast_join_empty_sides_match_generic() {
        let empty_left = batch(vec![("k", i64_column(&[])), ("lv", i64_column(&[]))]);
        let empty_right = batch(vec![("k", i64_column(&[])), ("rv", i64_column(&[]))]);
        assert_join_identical(&left_i64(), &empty_right, &["k"], &["k"], &ALL_HOWS);
        assert_join_identical(&empty_left, &right_i64(), &["k"], &["k"], &ALL_HOWS);
        assert_join_identical(&empty_left, &empty_right, &["k"], &["k"], &ALL_HOWS);
    }

    #[test]
    fn fast_join_fallback_date32_matches_generic() {
        let left = batch(vec![(
            "k",
            Arc::new(Date32Array::from(vec![
                Some(19_000),
                Some(19_000),
                None,
                Some(1),
            ])) as ArrayRef,
        )]);
        let right = batch(vec![
            (
                "k",
                Arc::new(Date32Array::from(vec![Some(19_000), None, Some(2)])) as ArrayRef,
            ),
            ("rv", i64_column(&[Some(1), Some(2), Some(3)])),
        ]);
        // Tipo fuori dal fast path: entrambi i percorsi usano il generico.
        assert_join_identical(
            &left,
            &right,
            &["k"],
            &["k"],
            &[JoinHow::Inner, JoinHow::Left],
        );
        assert_membership_identical(&left, &right, &["k"], &["k"]);
    }

    #[test]
    fn fast_membership_matches_generic() {
        assert_membership_identical(&left_i64(), &right_i64(), &["k"], &["k"]);
        let left = batch(vec![(
            "k",
            utf8_column(&[Some("a"), Some("b"), None, Some("b"), Some("z")]),
        )]);
        let right = batch(vec![("k", utf8_column(&[Some("b"), Some("b"), None]))]);
        assert_membership_identical(&left, &right, &["k"], &["k"]);
        // Chiavi multi-colonna miste con null.
        let left_multi = batch(vec![
            ("ka", i64_column(&[Some(1), Some(1), None, Some(2)])),
            ("kb", utf8_column(&[Some("a"), None, Some("b"), Some("c")])),
        ]);
        let right_multi = batch(vec![
            ("ka", i64_column(&[Some(1), Some(2), None])),
            ("kb", utf8_column(&[Some("a"), Some("c"), Some("b")])),
        ]);
        assert_membership_identical(&left_multi, &right_multi, &["ka", "kb"], &["ka", "kb"]);
        // Lati vuoti.
        let empty = batch(vec![("k", i64_column(&[]))]);
        assert_membership_identical(&left_i64(), &empty, &["k"], &["k"]);
        assert_membership_identical(&empty, &right_i64(), &["k"], &["k"]);
    }

    #[test]
    fn fast_join_molti_a_molti_ordine_stabile() {
        // Ogni chiave ripetuta m x n volte: l'ordine di output deve seguire
        // (riga sinistra, riga destra) in modo lessicografico, come il generico.
        let left = batch(vec![
            ("k", i64_column(&[Some(5); 12])),
            ("lv", i64_column(&(0..12_i64).map(Some).collect::<Vec<_>>())),
        ]);
        let right = batch(vec![
            ("k", i64_column(&[Some(5); 9])),
            ("rv", i64_column(&(0..9_i64).map(Some).collect::<Vec<_>>())),
        ]);
        assert_join_identical(&left, &right, &["k"], &["k"], &ALL_HOWS);
    }

    #[test]
    fn fast_join_parallel_probe_matches_generic() {
        // Oltre MIN_RIGHE_PROBE_PARALLELO: copre il probe rayon a chunk (join e
        // membership), con duplicati (3 per chiave) e null (una riga su 17).
        let left_keys = (0..200_000_i64)
            .map(|row| (row % 17 != 0).then_some(row % 5_000))
            .collect::<Vec<_>>();
        let left_values = (0..200_000_i64).map(Some).collect::<Vec<_>>();
        let left = batch(vec![
            ("k", i64_column(&left_keys)),
            ("lv", i64_column(&left_values)),
        ]);
        let mut right_keys = Vec::new();
        let mut right_values = Vec::new();
        for key in 0..5_000_i64 {
            for dup in 0..3_i64 {
                right_keys.push(Some(key));
                right_values.push(Some(key * 10 + dup));
            }
        }
        let right = batch(vec![
            ("k", i64_column(&right_keys)),
            ("rv", i64_column(&right_values)),
        ]);
        assert_join_identical(&left, &right, &["k"], &["k"], &ALL_HOWS);
        assert_membership_identical(&left, &right, &["k"], &["k"]);
    }

    // -------------------------------------------------------------------
    // table.concat_by_name
    // -------------------------------------------------------------------

    fn concat_config(strict: bool) -> ConcatByName {
        ConcatByName { strict }
    }

    #[test]
    fn concat_by_name_permuted_schemas_and_missing_columns() {
        // Schemi permutati e colonne disgiunte: unione per nome, null dove
        // la colonna manca, ordine degli input conservato.
        let first = batch(vec![
            ("a", i64_column(&[Some(1), Some(2)])),
            ("b", utf8_column(&[Some("x"), Some("y")])),
        ]);
        let second = batch(vec![
            ("b", utf8_column(&[Some("z")])),
            ("a", i64_column(&[Some(3)])),
            ("c", utf8_column(&[Some("only-second")])),
        ]);
        let output = concat_by_name(
            &[&first, &second],
            &concat_config(false),
            &Limits::default(),
        )
        .expect("concat_by_name");
        let schema = output.schema();
        let names: Vec<_> = schema
            .fields()
            .iter()
            .map(|field| field.name().as_str())
            .collect();
        assert_eq!(names, ["a", "b", "c"], "ordine di prima apparizione");
        assert_eq!(output.num_rows(), 3);
        let a = output
            .column_by_name("a")
            .and_then(|c| c.as_any().downcast_ref::<Int64Array>())
            .expect("a");
        assert_eq!(
            (0..3)
                .map(|row| (!a.is_null(row)).then(|| a.value(row)))
                .collect::<Vec<_>>(),
            vec![Some(1), Some(2), Some(3)]
        );
        let b = output
            .column_by_name("b")
            .and_then(|c| c.as_any().downcast_ref::<StringArray>())
            .expect("b");
        assert_eq!(b.value(2), "z");
        let c = output
            .column_by_name("c")
            .and_then(|c| c.as_any().downcast_ref::<StringArray>())
            .expect("c");
        assert!(
            c.is_null(0) && c.is_null(1),
            "input senza la colonna -> null"
        );
        assert_eq!(c.value(2), "only-second");
        assert!(output
            .schema()
            .field_with_name("c")
            .expect("c")
            .is_nullable());
        // Input singolo: passthrough (schema e valori identici).
        let single = concat_by_name(&[&first], &concat_config(false), &Limits::default())
            .expect("input singolo");
        assert_eq!(single.num_rows(), first.num_rows());
        assert_eq!(single.num_columns(), first.num_columns());
        // Tre input: ancora per nome.
        let third = batch(vec![("a", i64_column(&[Some(4)]))]);
        let output = concat_by_name(
            &[&first, &second, &third],
            &concat_config(false),
            &Limits::default(),
        )
        .expect("tre input");
        assert_eq!(output.num_rows(), 4);
        let a = output
            .column_by_name("a")
            .and_then(|c| c.as_any().downcast_ref::<Int64Array>())
            .expect("a");
        assert_eq!(a.value(3), 4);
    }

    #[test]
    fn concat_by_name_rejects_incompatible_types_and_strict_mismatch() {
        let left = batch(vec![("a", i64_column(&[Some(1)]))]);
        let right = batch(vec![("a", utf8_column(&[Some("x")]))]);
        let error = concat_by_name(&[&left, &right], &concat_config(false), &Limits::default())
            .expect_err("tipi incompatibili");
        assert_eq!(error.category(), plenora_core::ErrorCategory::Schema);
        assert_eq!(error.phase(), plenora_core::ErrorPhase::Validate);
        assert!(error.to_string().contains("tipi incompatibili"));
        // Strict: stessa unione di colonne ma ordine permutato -> errore.
        let permuted = batch(vec![
            ("b", utf8_column(&[Some("x")])),
            ("a", i64_column(&[Some(1)])),
        ]);
        let wide = batch(vec![
            ("a", i64_column(&[Some(1)])),
            ("b", utf8_column(&[Some("x")])),
        ]);
        assert_rifiuto!(
            concat_by_name(
                &[&wide, &permuted],
                &concat_config(true),
                &Limits::default()
            ),
            plenora_core::ErrorCategory::Schema,
            plenora_core::ErrorPhase::Validate
        );
        // Strict con schemi identici: ok.
        let other = batch(vec![
            ("a", i64_column(&[Some(2)])),
            ("b", utf8_column(&[Some("y")])),
        ]);
        let output = concat_by_name(&[&wide, &other], &concat_config(true), &Limits::default())
            .expect("strict ok");
        assert_eq!(
            output,
            batch(vec![
                ("a", i64_column(&[Some(1), Some(2)])),
                ("b", utf8_column(&[Some("x"), Some("y")])),
            ])
        );
        // Zero input: errore di contratto.
        assert_rifiuto!(
            concat_by_name(&[], &concat_config(false), &Limits::default()),
            plenora_core::ErrorCategory::InvalidPlan,
            plenora_core::ErrorPhase::Validate
        );
        // Config strict: campo sconosciuto rifiutato.
        assert_eq!(
            (serde_json::from_value::<ConcatByName>(
                serde_json::json!({"strict": false, "surprise": 1})
            ))
            .expect_err("configurazione non valida")
            .classify(),
            serde_json::error::Category::Data
        );
    }

    /// `asof_join` confronta distanze esatte anche oltre 2^53; una tolleranza
    /// intera non rappresentabile in f64 si rifiuta senza arrotondarla.
    #[test]
    fn asof_decide_distanze_e_tolleranza_sul_valore_esatto() {
        let base = 1_i64 << 53;
        let left = batch(vec![("on", i64_column(&[Some(base)]))]);
        let right = batch(vec![
            ("on", i64_column(&[Some(-5), Some(2 * base + 4)])),
            ("r", i64_column(&[Some(0), Some(1)])),
        ]);
        let config = |direction: AsOfDirection, tolerance: Option<NumeroConfig>| AsOfJoin {
            left_on: "on".into(),
            right_on: "on".into(),
            left_by: Vec::new(),
            right_by: Vec::new(),
            direction,
            tolerance,
            allow_exact: true,
        };
        let scelta = |config: &AsOfJoin| -> Option<i64> {
            let uscita = asof_join(&left, &right, config, &Limits::default()).expect("asof");
            let colonna = uscita
                .column_by_name("r")
                .expect("r")
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("Int64")
                .clone();
            colonna.is_valid(0).then(|| colonna.value(0))
        };
        assert_eq!(scelta(&config(AsOfDirection::Nearest, None)), Some(1));
        let soglia = NumeroConfig::from(base + 4);
        assert_eq!(scelta(&config(AsOfDirection::Backward, Some(soglia))), None);
        assert_eq!(
            scelta(&config(AsOfDirection::Forward, Some(soglia))),
            Some(1)
        );
        let inesatta = NumeroConfig::from(base + 1);
        assert!(matches!(
            asof_join(
                &left,
                &right,
                &config(AsOfDirection::Backward, Some(inesatta)),
                &Limits::default()
            ),
            Err(PlenoraError::InvalidPlan(_))
        ));
        // Oracolo della distanza esatta: sugli interi esatti in f64 coincide
        // con l'aritmetica i128.
        let valori = [
            -5_i64,
            0,
            3,
            base - 1,
            base,
            base + 2,
            2 * base + 4,
            -(2 * base),
        ];
        for a in valori {
            for b in valori {
                for c in valori {
                    for d in valori {
                        #[allow(clippy::cast_precision_loss)] // Valori esatti in f64.
                        let veloce = confronta_differenze(a as f64, b as f64, c as f64, d as f64);
                        let esatto =
                            (i128::from(a) - i128::from(b)).cmp(&(i128::from(c) - i128::from(d)));
                        assert_eq!(veloce, esatto, "{a} {b} {c} {d}");
                    }
                }
            }
        }
    }
}

#[deny(clippy::disallowed_methods)]
#[cfg(test)]
mod geometry_reference_tests {
    use super::*;
    use plenora_core::arrow::array::BinaryArray;
    use plenora_core::contract::arrow_metadata::{
        geometry_output_field, PLENORA_GEOMETRY_AXIS_ORDER_KEY,
    };
    use plenora_core::contract::FieldAllocator;
    use serde_json::json;

    fn complete_contract(
        schema: plenora_core::arrow::SchemaRef,
    ) -> plenora_core::contract::DataContract {
        let mut metadata = schema.metadata().clone();
        metadata.insert("plenora.contract.version", "1");
        let schema =
            std::sync::Arc::new(std::sync::Arc::unwrap_or_clone(schema).with_metadata(metadata));
        plenora_core::contract::arrow_schema::contract_from_arrow_schema(
            schema,
            plenora_core::crs::resolve_crs,
        )
        .expect("contratto completo")
    }

    fn geometry(crs: &str, order: Option<&str>, x: f64, y: f64) -> RecordBatch {
        let field = geometry_output_field("g", crs).unwrap();
        let mut md = field.metadata().clone();
        if let Some(order) = order {
            md.insert(PLENORA_GEOMETRY_AXIS_ORDER_KEY, order);
        }
        let mut wkb = vec![1, 1, 0, 0, 0];
        wkb.extend(x.to_le_bytes());
        wkb.extend(y.to_le_bytes());
        RecordBatch::try_new(
            Arc::new(Schema::new(vec![field.with_metadata(md)])),
            vec![Arc::new(BinaryArray::from(vec![wkb.as_slice()]))],
        )
        .unwrap()
    }

    #[test]
    fn riferimenti_geometrici_identici_per_tutte_le_fusioni() {
        let left = geometry("EPSG:4326", Some("lon_lat"), 12.0, 45.0);
        let limits = Limits::default();
        for right in [
            geometry("EPSG:4326", Some("lat_lon"), 45.0, 12.0),
            geometry("EPSG:4326", Some("unknown"), 12.0, 45.0),
            geometry("EPSG:4326", None, 12.0, 45.0),
            geometry("EPSG:3857", Some("lon_lat"), 12.0, 45.0),
            left.clone(),
        ] {
            let compatible = left.schema() == right.schema();
            for empty in [false, true] {
                let a = if empty {
                    left.slice(0, 0)
                } else {
                    left.clone()
                };
                let b = if empty {
                    right.slice(0, 0)
                } else {
                    right.clone()
                };
                let results = [
                    concat(&a, &b, &Concat { ignore_index: None }, &limits),
                    concat_by_name(&[&a, &b], &ConcatByName { strict: false }, &limits),
                    concat_by_name(&[&a, &b], &ConcatByName { strict: true }, &limits),
                    crate::setops::union_distinct(&a, &b, &crate::setops::SetOperation {}, &limits),
                    crate::setops::intersect(&a, &b, &crate::setops::SetOperation {}),
                    crate::setops::except(&a, &b, &crate::setops::SetOperation {}),
                ];
                for (index, result) in results.into_iter().enumerate() {
                    if compatible {
                        let output = result.expect("riferimenti compatibili");
                        let expected = if index < 3 {
                            plenora_core::arrow::select::concat::concat_batches(
                                &a.schema(),
                                [&a, &b],
                            )
                            .unwrap()
                        } else if index == 5 {
                            a.slice(0, 0)
                        } else {
                            a.clone()
                        };
                        assert_eq!(output.columns(), expected.columns());
                        assert_eq!(output.num_rows(), expected.num_rows());
                    } else {
                        assert!(matches!(result, Err(PlenoraError::Crs(_))), "{result:?}");
                    }
                }
                let inputs = [&a, &b].map(|batch| complete_contract(batch.schema()));
                for (op, config) in [
                    ("table.concat", json!({})),
                    ("table.concat_by_name", json!({"strict":false})),
                    ("table.concat_by_name", json!({"strict":true})),
                    ("table.union_distinct", json!({})),
                    ("table.intersect", json!({})),
                    ("table.except", json!({})),
                ] {
                    let result = crate::analyze::analyze_table_contract(
                        op,
                        &inputs,
                        &config,
                        &mut FieldAllocator::new(10),
                        &limits,
                    );
                    if compatible {
                        let output = result.expect("analisi riferimenti compatibili");
                        assert_eq!(output.geometries.len(), 1);
                        assert_eq!(
                            format!("{:?}", output.geometries[0].crs),
                            format!("{:?}", inputs[0].geometries[0].crs)
                        );
                        assert_eq!(output.schema.fields().len(), 1);
                        assert_eq!(output.schema.field(0).data_type(), &DataType::Binary);
                    } else {
                        assert!(
                            matches!(result, Err(PlenoraError::Crs(_))),
                            "{op}: {result:?}"
                        );
                    }
                }
            }
        }
    }
    #[test]
    fn derivazioni_multigeometria_verificano_ogni_sorgente() {
        let a = geometry("EPSG:4326", Some("lon_lat"), 12.0, 45.0);
        for order in ["lon_lat", "lat_lon", "unknown"] {
            let b = geometry("EPSG:4326", Some(order), 45.0, 12.0);
            let input = RecordBatch::try_new(
                Arc::new(Schema::new(vec![
                    a.schema().field(0).clone(),
                    b.schema().field(0).clone().with_name("h"),
                ])),
                vec![a.column(0).clone(), b.column(0).clone()],
            )
            .unwrap();
            let cases = [
                (
                    "table.coalesce",
                    json!({"columns":["g","h"],"output_column":"g"}),
                ),
                (
                    "table.melt",
                    json!({"id_columns":[],"value_columns":["g","h"]}),
                ),
                ("table.transpose", json!({})),
            ];
            for empty in [false, true] {
                let input = if empty {
                    input.slice(0, 0)
                } else {
                    input.clone()
                };
                let contract = complete_contract(input.schema());
                for (op, config) in &cases {
                    let result = match *op {
                        "table.coalesce" => crate::quality::coalesce(
                            &input,
                            &serde_json::from_value(config.clone()).unwrap(),
                        ),
                        "table.melt" => crate::reshape::melt(
                            &input,
                            &serde_json::from_value(config.clone()).unwrap(),
                            &Limits::default(),
                        ),
                        _ => crate::reshape::transpose(
                            &input,
                            &serde_json::from_value(config.clone()).unwrap(),
                            &Limits::default(),
                        ),
                    };
                    let analyzed = crate::analyze::analyze_table_contract(
                        op,
                        std::slice::from_ref(&contract),
                        config,
                        &mut FieldAllocator::new(20),
                        &Limits::default(),
                    );
                    if order == "lon_lat" {
                        let output = result.expect("derivazione compatibile");
                        if *op == "table.coalesce" || (*op == "table.transpose" && empty) {
                            assert_eq!(output.columns(), input.columns());
                        } else {
                            let values = plenora_core::arrow::select::concat::concat(&[
                                input.column(0).as_ref(),
                                input.column(1).as_ref(),
                            ])
                            .unwrap();
                            let names = if empty { vec![] } else { vec!["g", "h"] };
                            assert_eq!(output.column(0).as_ref(), &StringArray::from(names));
                            assert_eq!(output.column(1), &values);
                        }
                        if *op == "table.transpose" {
                            assert!(matches!(analyzed, Err(PlenoraError::Unsupported(_))));
                        } else {
                            let analyzed = analyzed.expect("analisi derivazione");
                            assert_eq!(
                                analyzed
                                    .schema
                                    .fields()
                                    .iter()
                                    .map(|f| (f.name(), f.data_type(), f.is_nullable()))
                                    .collect::<Vec<_>>(),
                                output
                                    .schema()
                                    .fields()
                                    .iter()
                                    .map(|f| (f.name(), f.data_type(), f.is_nullable()))
                                    .collect::<Vec<_>>()
                            );
                        }
                    } else {
                        assert!(
                            matches!(result, Err(PlenoraError::Crs(_))),
                            "{op}: {result:?}"
                        );
                        assert!(
                            matches!(analyzed, Err(PlenoraError::Crs(_))),
                            "{op}: {analyzed:?}"
                        );
                    }
                }
            }
        }
    }
    #[test]
    fn pivot_geometrico_e_concatenazione_null_conservano_il_riferimento() {
        let g = geometry("EPSG:4326", Some("lon_lat"), 12.0, 45.0);
        let input = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new("k", DataType::Int64, false),
                Field::new("p", DataType::Utf8, false),
                g.schema().field(0).clone(),
            ])),
            vec![
                Arc::new(Int64Array::from(vec![1])),
                Arc::new(StringArray::from(vec!["x"])),
                g.column(0).clone(),
            ],
        )
        .unwrap();
        for function in ["first", "last"] {
            let config = json!({"index_col":"k", "pivot_col":"p", "value_col":"g", "aggr_func":function, "mapping":{"x":"result"}});
            let output = crate::reshape::pivot(
                &input,
                &serde_json::from_value(config.clone()).unwrap(),
                &Limits::default(),
            )
            .unwrap();
            let contract = plenora_core::contract::arrow_schema::contract_from_arrow_schema(
                Arc::new(input.schema().as_ref().clone().with_metadata(
                    std::collections::HashMap::from([(
                        "plenora.contract.version".to_owned(),
                        "1".to_owned(),
                    )]),
                )),
                plenora_core::crs::resolve_crs,
            )
            .unwrap();
            let analyzed = crate::analyze::analyze_table_contract(
                "table.pivot",
                &[contract],
                &config,
                &mut FieldAllocator::new(30),
                &Limits::default(),
            )
            .unwrap();
            assert_eq!(output.schema().fields(), analyzed.schema.fields());
            assert_eq!(analyzed.geometries[0].name, "result");
            assert_eq!(output.column(1).as_ref(), g.column(0).as_ref());
        }
        let nulls = Arc::new(BinaryArray::from(vec![None::<&[u8]>]));
        let a = RecordBatch::try_new(g.schema(), vec![nulls.clone()]).unwrap();
        let other = geometry("EPSG:4326", Some("lat_lon"), 45.0, 12.0);
        let b = RecordBatch::try_new(other.schema(), vec![nulls]).unwrap();
        assert!(matches!(
            concat(&a, &b, &Concat { ignore_index: None }, &Limits::default()),
            Err(PlenoraError::Crs(_))
        ));
    }
}
