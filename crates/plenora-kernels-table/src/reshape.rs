//! Rimodellamento delle tabelle: `table.melt`, `table.pivot`,
//! `table.transpose`, `table.explode`, `table.unnest`, `table.table_diff`.
//!
//! Semantica, schema, ordine ed errori per operazione: le schede
//! `docs/schede/<id>.md`, raccolte in `docs/operazioni.md`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;
use std::sync::Arc;

use num_traits::ToPrimitive;
use plenora_core::arrow::array::{
    builder::StringBuilder, Array, ArrayRef, BooleanArray, Float64Array, Int64Array, ListArray,
    RecordBatch, StringArray, StructArray, UInt32Array, UInt64Array,
};
use plenora_core::arrow::schema::{DataType, Field, Schema};
use serde::Deserialize;

use crate::aggregation::{canonical_key_order, visit_key_ids, BinaryKeyEncoder};
use crate::float64_source::{
    prendi_righe, tipo_estremo, tipo_somma, ColonnaEsatta, Float64Source, SommaEsatta,
};
use crate::hashing::FastHasher;
use crate::interning::KeyInterner;
use crate::Limits;
use crate::{
    batch_with_rows, column_index, replace_or_append, scalar_as_string, select_rows,
    validate_output_name,
};
use plenora_core::{PlenoraError, Result};

/// Config di `table.melt`. Campi sconosciuti rifiutati.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Melt {
    /// Colonne ripetute su ogni riga d'uscita (obbligatorio, anche vuoto).
    pub id_columns: Vec<String>,
    /// Colonne portate in righe; vuoto (default) vale tutte le colonne non
    /// id.
    #[serde(default)]
    pub value_columns: Vec<String>,
    /// Colonna con il nome della colonna valore (default `"variable"`).
    #[serde(default = "default_variable")]
    pub var_name: String,
    /// Colonna con la cella (default `"value"`).
    #[serde(default = "default_value")]
    pub value_name: String,
    /// Colonne valore di tipi diversi (default
    /// [`HeterogeneousTypePolicy::Reject`]). Con colonne valore dello stesso
    /// tipo non cambia niente, e si accetta: dipende dall'ingresso.
    #[serde(default, deserialize_with = "crate::mai_null")]
    pub type_policy: Option<HeterogeneousTypePolicy>,
}

/// Che cosa fanno `table.melt` e `table.transpose` con colonne di tipi Arrow
/// diversi (in JSON `"reject"`, `"string"`).
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HeterogeneousTypePolicy {
    /// Rifiuto (`InvalidPlan`); default.
    Reject,
    /// Conversione esplicita di ogni cella nel suo testo
    /// (`scalar_as_string`), in una colonna `Utf8`.
    String,
}

/// La politica sui tipi diversi: quella scritta, o `reject` se assente.
#[must_use]
pub fn politica_tipi(type_policy: Option<HeterogeneousTypePolicy>) -> HeterogeneousTypePolicy {
    type_policy.unwrap_or(HeterogeneousTypePolicy::Reject)
}

fn default_variable() -> String {
    "variable".into()
}
fn default_value() -> String {
    "value".into()
}

// ---------------------------------------------------------------------------
// Fast path di `melt`/`pivot`.
//
// `TextColumn` e `Float64Source` preparano una sola volta il downcast Arrow
// per colonna e producono gli STESSI byte dei percorsi scalari
// (`scalar_as_string` / `scalar_as_f64_rounded`): stesso Display (NaN ->
// "NaN", -0.0 -> "-0" distinto da "0"), stessi null, stessi errori. Gli altri
// tipi ricadono sul percorso generico.
// ---------------------------------------------------------------------------

/// Sorgente testuale tipizzata per `melt` (policy string) e `pivot`
/// (chiavi composte, valori pivot, concat).
enum TextColumn<'a> {
    Utf8(&'a StringArray),
    Int64(&'a Int64Array),
    Float64(&'a Float64Array),
    Boolean(&'a BooleanArray),
    UInt64(&'a UInt64Array),
    Generic(&'a ArrayRef),
}

impl<'a> TextColumn<'a> {
    fn new(array: &'a ArrayRef) -> Self {
        if let Some(values) = array.as_any().downcast_ref::<StringArray>() {
            return Self::Utf8(values);
        }
        if let Some(values) = array.as_any().downcast_ref::<Int64Array>() {
            return Self::Int64(values);
        }
        if let Some(values) = array.as_any().downcast_ref::<Float64Array>() {
            return Self::Float64(values);
        }
        if let Some(values) = array.as_any().downcast_ref::<BooleanArray>() {
            return Self::Boolean(values);
        }
        if let Some(values) = array.as_any().downcast_ref::<UInt64Array>() {
            return Self::UInt64(values);
        }
        Self::Generic(array)
    }

    /// Scrive in `out` gli stessi byte di `scalar_as_string` per `row`;
    /// restituisce `false` (senza scrivere) se il valore e' null.
    fn write_value(&self, row: usize, out: &mut String) -> Result<bool> {
        match self {
            Self::Utf8(values) => {
                if values.is_null(row) {
                    return Ok(false);
                }
                out.push_str(values.value(row));
            }
            Self::Int64(values) => {
                if values.is_null(row) {
                    return Ok(false);
                }
                // `fmt::Write` su `String` e' infallibile; l'errore e'
                // comunque propagato come Internal, mai ignorato.
                write!(out, "{}", values.value(row))
                    .map_err(|_| PlenoraError::Internal("fmt su String".into()))?;
            }
            Self::Float64(values) => {
                if values.is_null(row) {
                    return Ok(false);
                }
                // `fmt::Write` su `String` e' infallibile; l'errore e'
                // comunque propagato come Internal, mai ignorato.
                write!(out, "{}", values.value(row))
                    .map_err(|_| PlenoraError::Internal("fmt su String".into()))?;
            }
            Self::Boolean(values) => {
                if values.is_null(row) {
                    return Ok(false);
                }
                // `fmt::Write` su `String` e' infallibile; l'errore e'
                // comunque propagato come Internal, mai ignorato.
                write!(out, "{}", values.value(row))
                    .map_err(|_| PlenoraError::Internal("fmt su String".into()))?;
            }
            Self::UInt64(values) => {
                if values.is_null(row) {
                    return Ok(false);
                }
                // `fmt::Write` su `String` e' infallibile; l'errore e'
                // comunque propagato come Internal, mai ignorato.
                write!(out, "{}", values.value(row))
                    .map_err(|_| PlenoraError::Internal("fmt su String".into()))?;
            }
            Self::Generic(array) => {
                let Some(value) = scalar_as_string(array.as_ref(), row)? else {
                    return Ok(false);
                };
                out.push_str(&value);
            }
        }
        Ok(true)
    }
}

/// Risolve i due nomi di output di `melt` (`variable` e `value`) evitando le
/// collisioni con lo schema di input **e fra loro**.
///
/// Punto d'ingresso unico per il kernel e per l'analisi del contratto: se le
/// due parti risolvessero i nomi con algoritmi separati, il contratto
/// dichiarato e lo schema prodotto potrebbero divergere.
///
/// # Errors
///
/// Come [`crate::resolve_output_names`]: nome richiesto non valido, oppure
/// nessuno dei suffissi ammessi produce un nome insieme libero e valido.
pub fn resolve_melt_names<'a>(
    occupati: impl IntoIterator<Item = &'a str>,
    config: &Melt,
) -> Result<[String; 2]> {
    let risolti = crate::resolve_output_names(
        occupati,
        &[config.var_name.as_str(), config.value_name.as_str()],
    )?;
    <[String; 2]>::try_from(risolti)
        .map_err(|_| PlenoraError::Internal("melt: il risolutore deve restituire due nomi".into()))
}

impl Melt {
    /// Colonne valore contro `schema`: `value_columns`, o tutte le colonne
    /// non id se e' vuoto. Le righe d'uscita sono le righe d'ingresso per
    /// questo numero, esattamente: il runner lo usa come espansione fissata
    /// dalla config, fuori dal fattore di espansione.
    #[must_use]
    pub fn numero_colonne_valore(&self, schema: &Schema) -> usize {
        if self.value_columns.is_empty() {
            schema
                .fields()
                .iter()
                .filter(|field| !self.id_columns.iter().any(|id| id == field.name()))
                .count()
        } else {
            self.value_columns.len()
        }
    }
}

crate::kernel_verificato! {
/// `table.melt`: porta le `value_columns` da larghe a lunghe.
///
/// L'uscita ha le colonne id, `var_name` (nome della colonna valore) e
/// `value_name` (la cella), con righe × colonne valore righe, a blocchi:
/// tutte le righe per la prima colonna valore, in ordine d'ingresso, poi
/// per la seconda, e cosi' via. Una cella nulla da' una riga con valore
/// nullo.
///
/// Con `value_columns` vuoto si usano tutte le colonne non id. Tipi omogenei:
/// concatenazione nativa; tipi eterogenei solo con `type_policy='string'`.
/// I due nomi d'uscita si risolvono con [`resolve_melt_names`].
///
/// # Errors
///
/// - `InvalidPlan`: nessuna colonna valore; colonne valore eterogenee senza
///   `type_policy='string'`; nome di output non valido o collisione di
///   naming non risolvibile. Tutti decisi in PREPARAZIONE, prima di
///   qualunque controllo di risorsa: un piano invalido resta tale
///   qualunque sia il budget.
/// - `Schema`: colonna id/value assente; sul percorso testuale, tipo non
///   convertibile o timezone Arrow non valida.
/// - `ResourceLimit`: overflow o righe di output oltre `max_rows`, stima
///   dell'output oltre `max_governed_memory_bytes`, valore testuale oltre
///   `max_string_bytes`.
// Pipeline lineare wide->long: lunga per costruzione, spezzarla peggiora la
// leggibilita'.
#[allow(clippy::too_many_lines)]
pub fn melt, melt_verificato(batch: &RecordBatch, config: &Melt, limits: &Limits) -> Result<RecordBatch>; [batch] guardie {
    crate::require_geometry_support(&batch.schema())?;
} {
    let id_indices =
        plenora_core::avanzamento::con_iter(config.id_columns.iter(), |visite_controllate| {
            visite_controllate
                .map(|name| column_index(batch, name))
                .collect::<Result<Vec<_>>>()
        })??;
    let value_indices = if config.value_columns.is_empty() {
        plenora_core::avanzamento::con_iter(0..batch.num_columns(), |visite_controllate| {
            visite_controllate
                .filter(|index| !id_indices.contains(index))
                .collect::<Vec<_>>()
        })?
    } else {
        plenora_core::avanzamento::con_iter(config.value_columns.iter(), |visite_controllate| {
            visite_controllate
                .map(|name| column_index(batch, name))
                .collect::<Result<Vec<_>>>()
        })??
    };
    if value_indices.is_empty() {
        return Err(PlenoraError::InvalidPlan("melt senza value_columns".into()));
    }

    // ---------------------------------------------------------------------
    // PREPARAZIONE. Cio' che dipende SOLO da configurazione e schema si
    // decide qui, prima dei controlli di risorsa e delle allocazioni
    // proporzionali alle righe o all'output (indici di ripetizione, `take`,
    // colonna dei nomi); quanto gia' allocato e' proporzionale allo schema.
    //
    // Due ragioni: un piano invalido resta `invalid_plan` qualunque sia il
    // budget, invece di uscire come `resource_limit` e far alzare un budget
    // per un piano comunque non eseguibile; e rifiutare dopo aver allocato
    // costa la memoria che il rifiuto deve risparmiare.
    let input_schema = batch.schema();
    let geometry_metadata = plenora_core::contract::arrow_metadata::merged_geometry_metadata(
        &plenora_core::avanzamento::con_iter(value_indices.iter(), |visite_controllate| {
            visite_controllate
                .map(|index| input_schema.field(*index))
                .collect::<Vec<_>>()
        })?,
        &[],
    )?;
    let tipo_valore = batch.column(value_indices[0]).data_type().clone();
    let omogeneo =
        plenora_core::avanzamento::con_iter(value_indices.iter(), |visite_controllate| {
            visite_controllate.all(|index| batch.column(*index).data_type() == &tipo_valore)
        })?;
    if !omogeneo {
        match politica_tipi(config.type_policy) {
            HeterogeneousTypePolicy::Reject => {
                return Err(PlenoraError::InvalidPlan(
                    "melt: value_columns eterogenee; impostare type_policy='string' per la conversione esplicita".into(),
                ));
            }
            HeterogeneousTypePolicy::String => {
                // Tipo E timezone: entrambi stanno nello schema. Risolvere la
                // timezone a ogni riga durante la scansione fa fallire
                // l'operazione dopo le allocazioni, quando la timezone non e'
                // valida, pur essendo nota fin da qui.
                for index in &value_indices {
                    plenora_core::avanzamento::checkpoint(1)?;
                    crate::require_non_geometry(batch.schema().field(*index))?;
                    crate::validate_text_convertible(
                        batch.column(*index).data_type(),
                        batch.schema().field(*index).name(),
                    )
                    .map_err(|errore| PlenoraError::Schema(format!("melt: {errore}")))?;
                }
            }
        }
    }
    // I due nomi di output si risolvono INSIEME e in sequenza: risolverli
    // indipendentemente lascia passare `var_name = "v"` e
    // `value_name = "v_1"` su un input che contiene `v`, perche' il primo
    // diventa `v_1` e il secondo non collide con nulla. I nomi RICHIESTI sono
    // distinti — il controllo di contratto non se ne accorge — e l'output
    // esce con due colonne omonime.
    let schema_ingresso = batch.schema();
    let [var_name, value_name] = resolve_melt_names(
        schema_ingresso
            .fields()
            .iter()
            .map(|campo| campo.name().as_str()),
        config,
    )?;

    let output_rows = batch
        .num_rows()
        .checked_mul(value_indices.len())
        .ok_or_else(|| PlenoraError::ResourceLimit("overflow righe melt".into()))?;
    if output_rows > limits.max_rows {
        return Err(PlenoraError::ResourceLimit("melt supera max_rows".into()));
    }
    // MODELLO: l'output ha le colonne id RIPETUTE una volta per colonna
    // valore, piu' due colonne nuove — `variable`, che ripete il NOME della
    // colonna di provenienza, e `value`, larga quanto la piu' larga delle
    // colonne valore. Misurare la larghezza media dell'intero batch
    // d'ingresso ignorerebbe entrambe: con nomi di colonna lunghi la sola
    // `variable` puo' superare tutto il resto.
    let byte_id: usize = id_indices
        .iter()
        .map(|index| crate::column_bytes_per_row(batch.column(*index).as_ref()))
        .try_fold(0_usize, |totale, larghezza| {
            totale.checked_add(larghezza).ok_or_else(|| {
                PlenoraError::ResourceLimit(
                    "melt: larghezza di riga non rappresentabile: stima non affidabile".into(),
                )
            })
        })?;
    // La larghezza di `value` dipende dal percorso: con colonne omogenee e'
    // quella misurata; con `type_policy = "string"` i valori diventano testo,
    // che puo' essere molto piu' largo (un `Int64` da otto byte fino a venti
    // caratteri). E' memoria del risultato: ignorarla sottostima proprio il
    // caso peggiore. `tipo_valore` e `omogeneo` vengono dalla preparazione,
    // cosi' percorso e stima non possono divergere.
    let byte_valore =
        plenora_core::avanzamento::con_iter(value_indices.iter(), |visite_controllate| {
            visite_controllate
                .map(|index| {
                    let colonna = batch.column(*index);
                    let misurato = crate::column_bytes_per_row(colonna.as_ref());
                    if omogeneo {
                        misurato
                    } else {
                        // Larghezza testuale MISURATA sull'array, non dedotta dal
                        // tipo: per una `Dictionary` il valore vive una volta sola
                        // nel dizionario e l'output `Utf8` lo materializza per ogni
                        // riga. Guardare il `DataType` non basta.
                        crate::text_bytes_per_row(colonna.as_ref())
                    }
                })
                .max()
        })?
        .unwrap_or(0);
    let byte_nome =
        plenora_core::avanzamento::con_iter(value_indices.iter(), |visite_controllate| {
            visite_controllate
                .map(|index| batch.schema().field(*index).name().len())
                .max()
        })?
        .unwrap_or(0)
        // Offset piu' validita' della colonna Utf8 che li contiene.
        .saturating_add(crate::type_bytes_floor(&DataType::Utf8));
    let byte_per_riga = byte_id
        .checked_add(byte_valore)
        .and_then(|somma| somma.checked_add(byte_nome))
        .ok_or_else(|| {
            PlenoraError::ResourceLimit(
                "melt: larghezza di riga non rappresentabile: stima non affidabile".into(),
            )
        })?;
    crate::preflight_output_bytes("melt", output_rows, byte_per_riga, limits)?;
    // Fast path: indici di ripetizione materializzati una sola volta come
    // UInt32 e `take` SOLO sulle colonne id: replicare via `select_rows`
    // l'intero batch includerebbe le value_columns, poi scartate. Stesso controllo di overflow di `select_rows`.
    let row_count = u32::try_from(batch.num_rows())
        .map_err(|_| PlenoraError::ResourceLimit("indice riga oltre u32".into()))?;
    let mut repeated_indices = Vec::with_capacity(output_rows);
    for _ in 0..value_indices.len() {
        plenora_core::avanzamento::checkpoint(1)?;
        repeated_indices.extend(0..row_count);
    }
    let repeated_indices = UInt32Array::from(repeated_indices);
    let mut fields =
        plenora_core::avanzamento::con_iter(id_indices.iter(), |visite_controllate| {
            visite_controllate
                .map(|index| batch.schema().field(*index).as_ref().clone())
                .collect::<Vec<_>>()
        })?;
    let mut columns =
        plenora_core::avanzamento::con_iter(id_indices.iter(), |visite_controllate| {
            visite_controllate
                .map(|index| {
                    plenora_core::arrow::select::take::take(
                        batch.column(*index).as_ref(),
                        &repeated_indices,
                        None,
                    )
                    .map_err(PlenoraError::from)
                })
                .collect::<Result<Vec<_>>>()
        })??;
    fields.push(Field::new(&var_name, DataType::Utf8, false));
    // Fast path: nomi di colonna presi in prestito dallo schema, senza un
    // clone di String per riga.
    let schema = batch.schema();
    let mut variables: Vec<&str> = Vec::with_capacity(output_rows);
    for index in &value_indices {
        plenora_core::avanzamento::checkpoint(1)?;
        variables.extend(std::iter::repeat_n(
            schema.field(*index).name().as_str(),
            batch.num_rows(),
        ));
    }
    columns.push(Arc::new(StringArray::from(variables)));
    // Gia' calcolati sopra per il modello della stima: qui si riusano, cosi'
    // la decisione del percorso e quella della stima non possono divergere.
    let value_type = tipo_valore;
    if omogeneo {
        let arrays =
            plenora_core::avanzamento::con_iter(value_indices.iter(), |visite_controllate| {
                visite_controllate
                    .map(|index| batch.column(*index).as_ref())
                    .collect::<Vec<_>>()
            })?;
        fields.push(Field::new(&value_name, value_type, true).with_metadata(geometry_metadata));
        columns.push(plenora_core::arrow::select::concat::concat(&arrays)?);
    } else if matches!(
        politica_tipi(config.type_policy),
        HeterogeneousTypePolicy::String
    ) {
        // Fast path: downcast una volta per colonna e loop tipizzato sulle
        // righe; stessi byte, stessi null, stesso ordine di scansione e
        // stesso controllo max_string_bytes del percorso scalare.
        let mut builder = StringBuilder::with_capacity(
            output_rows,
            output_rows.saturating_mul(8).min(64 * 1024 * 1024),
        );
        let mut text = String::new();
        for index in &value_indices {
            plenora_core::avanzamento::checkpoint(1)?;
            let source = TextColumn::new(batch.column(*index));
            for row in 0..batch.num_rows() {
                plenora_core::avanzamento::checkpoint(1)?;
                text.clear();
                if source.write_value(row, &mut text)? {
                    if text.len() > limits.max_string_bytes {
                        return Err(PlenoraError::ResourceLimit(
                            "melt: valore testuale oltre max_string_bytes".into(),
                        ));
                    }
                    builder.append_value(&text);
                } else {
                    builder.append_null();
                }
            }
        }
        fields.push(Field::new(&value_name, DataType::Utf8, true));
        columns.push(Arc::new(builder.finish()));
    } else {
        // Irraggiungibile: la preparazione rifiuta le colonne eterogenee con
        // `type_policy = "reject"` prima delle allocazioni proporzionali
        // ai dati. Resta come difesa esplicita (`unreachable!` e' un panico,
        // e il clippy anti-panico lo vieta) e come invariante nostra, non
        // come piano sbagliato del chiamante.
        return Err(PlenoraError::Internal(
            "melt: percorso eterogeneo raggiunto dopo la preparazione".into(),
        ));
    }
    Ok(RecordBatch::try_new(
        Arc::new(crate::geometry_provenance::unary(&batch.schema(), fields)?),
        columns,
    )?)

}
}

/// Aggregazione di una cella di `table.pivot` (in JSON in minuscolo). Le
/// righe di una cella si riducono in ordine d'ingresso.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PivotAgg {
    /// La cella di `value_col` nella prima riga, null compreso; tipo di
    /// `value_col` (default).
    First,
    /// La cella di `value_col` nell'ultima riga, null compreso.
    Last,
    /// Massimo dei valori non nulli: su interi e `Decimal128` la cella
    /// massima nel tipo d'ingresso, altrimenti `Float64` (NaN ignorati salvo
    /// che siano tutti NaN).
    Max,
    /// Minimo dei valori non nulli, come [`PivotAgg::Max`].
    Min,
    /// Somma dei valori non nulli: esatta ed `Int64` sul dominio intero
    /// (errore oltre `i64`), altrimenti `Float64`.
    Sum,
    /// Media `Float64` dei valori non nulli (dalla somma esatta sul dominio
    /// intero).
    Mean,
    /// Numero `Int64` di valori non nulli.
    Count,
    /// Testi dei valori non nulli uniti da `,` (`Utf8`); solo null da' il
    /// testo vuoto.
    Concat,
}
const fn default_pivot_agg() -> PivotAgg {
    PivotAgg::First
}

/// Config di `table.pivot`. Campi sconosciuti rifiutati.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Pivot {
    /// Colonne della chiave delle righe, separate da virgola (spazi ai lati
    /// tolti, voci vuote ignorate).
    pub index_col: String,
    /// Colonna i cui valori, in testo, diventano colonne (in JSON
    /// `pivot_col`).
    #[serde(rename = "pivot_col")]
    pub column: String,
    /// Colonna dei valori aggregati nelle celle.
    pub value_col: String,
    /// Aggregazione di una cella (default [`PivotAgg::First`]).
    #[serde(default = "default_pivot_agg")]
    pub aggr_func: PivotAgg,
    /// Valore pivot (come testo) -> nome della colonna di output. Non vuoto,
    /// fissa lo schema: una colonna per voce, nell'ordine delle chiavi,
    /// anche per i valori che i dati non contengono (tutta null); i valori
    /// fuori dal mapping non producono colonne.
    #[serde(default)]
    pub mapping: BTreeMap<String, String>,
}

/// Tipo delle colonne pivot per l'aggregazione `funzione` su una
/// `value_col` di tipo `data_type`: autorita' di kernel e analisi.
#[must_use]
pub fn tipo_pivot(funzione: &PivotAgg, data_type: &DataType) -> DataType {
    match funzione {
        PivotAgg::First | PivotAgg::Last => data_type.clone(),
        PivotAgg::Count => DataType::Int64,
        PivotAgg::Concat => DataType::Utf8,
        PivotAgg::Sum => tipo_somma(data_type),
        PivotAgg::Min | PivotAgg::Max => tipo_estremo(data_type),
        PivotAgg::Mean => DataType::Float64,
    }
}

impl Pivot {
    /// Le colonne indice di `index_col` (separate da virgola, senza spazi ai
    /// bordi). Una voce vuota (`"a,,b"`) non nomina niente: la rifiuta
    /// [`Pivot::verifica_mapping`] invece di scartarla in silenzio.
    #[must_use]
    pub fn nomi_indice(&self) -> Vec<&str> {
        self.index_col
            .split(',')
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .collect()
    }

    /// Le regole sui nomi, uguali per l'analisi e per il kernel.
    ///
    /// Sempre: almeno una colonna indice (senza, tutte le righe finirebbero
    /// in un solo gruppo), senza ripetizioni (lo schema avrebbe due colonne
    /// omonime). Con il `mapping`: ogni nome di output valido,
    /// nessun nome ripetuto ne' uguale a una colonna indice, colonne indice
    /// piu' voci entro `max_columns`, e chiavi confrontabili con i valori
    /// della `pivot_col` di tipo `tipo_pivot`. I valori si confrontano con le
    /// chiavi come testo (`scalar_as_string`): per `Utf8` e per il dizionario
    /// di `Utf8` ogni chiave e' un testo possibile; per `Int64` e `UInt64` la
    /// chiave deve essere la forma canonica di un intero (`"1"`, non `"01"`
    /// ne' `"1.0"`), altrimenti nessun valore la incontrerebbe e la sua
    /// colonna uscirebbe tutta null senza errore; gli altri tipi (float,
    /// date, timestamp, decimali, booleani) hanno un testo che il mapping non
    /// puo' prevedere con certezza e si rifiutano.
    ///
    /// # Errors
    ///
    /// - `InvalidPlan`: `index_col` senza colonne o con una voce vuota;
    ///   colonna indice ripetuta; nome di output non valido,
    ///   ripetuto o uguale a una colonna indice; chiave non canonica o
    ///   `pivot_col` di un tipo senza chiavi certe;
    /// - `ResourceLimit`: colonne di output oltre `max_columns`.
    pub fn verifica_mapping(&self, tipo_pivot: &DataType, max_columns: usize) -> Result<()> {
        let indice = self.nomi_indice();
        if indice.is_empty() {
            return Err(PlenoraError::InvalidPlan("pivot: index_col vuoto".into()));
        }
        if self.index_col.split(',').any(|voce| voce.trim().is_empty()) {
            return Err(PlenoraError::InvalidPlan(
                "pivot: voce vuota in index_col".into(),
            ));
        }
        let mut presi: HashSet<&str> = HashSet::with_capacity(indice.len());
        if !plenora_core::avanzamento::con_iter(indice.iter(), |visite_controllate| {
            visite_controllate.all(|nome| presi.insert(nome))
        })? {
            return Err(PlenoraError::InvalidPlan(
                "pivot: colonna indice ripetuta".into(),
            ));
        }
        if self.mapping.is_empty() {
            return Ok(());
        }
        let chiave_certa: fn(&str) -> bool = match tipo_pivot {
            DataType::Utf8 => |_| true,
            DataType::Dictionary(chiave, valore)
                if **chiave == DataType::Int32 && **valore == DataType::Utf8 =>
            {
                |_| true
            }
            DataType::Int64 => |testo| {
                testo
                    .parse::<i64>()
                    .is_ok_and(|numero| numero.to_string() == testo)
            },
            DataType::UInt64 => |testo| {
                testo
                    .parse::<u64>()
                    .is_ok_and(|numero| numero.to_string() == testo)
            },
            _ => {
                return Err(PlenoraError::InvalidPlan(format!(
                    "pivot: mapping su una pivot_col di tipo {}: il testo dei valori non e' \
                     prevedibile dalle chiavi",
                    plenora_core::tipo_arrow::descrivi_tipo(tipo_pivot)
                )));
            }
        };
        if !self.mapping.keys().all(|chiave| chiave_certa(chiave)) {
            return Err(PlenoraError::InvalidPlan(
                "pivot: chiave del mapping che non e' il testo canonico di un valore della pivot_col"
                    .into(),
            ));
        }
        for output in self.mapping.values() {
            plenora_core::avanzamento::checkpoint(1)?;
            validate_output_name(output)?;
            if !presi.insert(output.as_str()) {
                return Err(PlenoraError::InvalidPlan(
                    "pivot: mapping con un nome di output ripetuto o uguale a una colonna indice"
                        .into(),
                ));
            }
        }
        if indice.len().saturating_add(self.mapping.len()) > max_columns {
            return Err(PlenoraError::ResourceLimit(
                "pivot supera i limiti di output".into(),
            ));
        }
        Ok(())
    }
}

/// Stato di aggregazione delle celle di `pivot`, uno per cella (chiave,
/// valore pivot), ridotto riga per riga in ordine crescente di riga.
///
/// Sostituisce il `Vec<usize>` di righe per cella: le righe di una cella
/// arrivano nello stesso ordine in cui il vettore le avrebbe elencate, e
/// ogni riduzione fa le stesse operazioni nello stesso ordine della
/// riduzione sul vettore, quindi lo stesso risultato bit per bit.
enum StatoCelle {
    /// `first`: la prima riga; `last`: l'ultima.
    Riga(Vec<usize>),
    /// `count`: le righe con valore non nullo logicamente.
    Conta(Vec<usize>),
    /// `concat`: il testo unito e se un valore e' gia' stato scritto (un
    /// testo vuoto non basta a dirlo: il valore puo' essere `""`).
    Testo(Vec<(String, bool)>),
    /// `sum`/`mean`/`min`/`max` in `f64`: somma (seme `-0.0`), estremo,
    /// conteggio.
    Numero(Vec<(f64, f64, usize)>),
    /// `sum`/`mean` sul dominio intero: somma esatta.
    Somma(Vec<SommaEsatta>),
    /// `min`/`max` su interi e decimali: riga e valore esatto dell'estremo.
    Estremo(Vec<Option<(usize, i128)>>),
}

/// Un valore distinto della colonna pivot.
struct ValorePivot {
    /// Il testo (`scalar_as_string`): ordine e nome della colonna.
    testo: String,
    /// Ammesso da `mapping` (sempre, se `mapping` e' vuoto).
    ammesso: bool,
    /// Le celle del valore, come (chiave, cella), in ordine di creazione.
    celle: Vec<(usize, usize)>,
}

/// Una cella con la sua prima riga: stato iniziale.
///
/// Per `concat` e le numeriche il valore della riga si aggiunge poi con
/// [`aggiungi_valore`], come per le righe seguenti.
fn nuova_cella(stato: &mut StatoCelle, row: usize) {
    match stato {
        StatoCelle::Riga(righe) => righe.push(row),
        StatoCelle::Conta(conti) => conti.push(0),
        StatoCelle::Testo(testi) => testi.push((String::new(), false)),
        StatoCelle::Numero(numeri) => numeri.push((-0.0, 0.0, 0)),
        StatoCelle::Somma(somme) => somme.push(SommaEsatta::default()),
        StatoCelle::Estremo(estremi) => estremi.push(None),
    }
}

/// Aggiunge la riga `row` alla cella `cella`.
///
/// # Errors
///
/// Gli errori di conversione del valore (`TextColumn`, `Float64Source`) e il
/// testo di `concat` oltre `max_string_bytes` (`ResourceLimit`): il
/// chiamante li tiene per la cella invece di interrompere la scansione.
#[allow(clippy::too_many_arguments)] // Stato, sorgenti e scratch di una sola riduzione.
fn aggiungi_valore(
    stato: &mut StatoCelle,
    cella: usize,
    row: usize,
    function: &PivotAgg,
    source: &ArrayRef,
    text: &TextColumn<'_>,
    numeric: &Float64Source<'_>,
    esatta: Option<&ColonnaEsatta<'_>>,
    value: &mut String,
    limits: &Limits,
) -> Result<()> {
    match stato {
        StatoCelle::Riga(righe) => {
            if matches!(function, PivotAgg::Last) {
                righe[cella] = row;
            }
        }
        StatoCelle::Conta(conti) => {
            if !crate::is_logically_null(source.as_ref(), row) {
                conti[cella] += 1;
            }
        }
        StatoCelle::Testo(testi) => {
            value.clear();
            if text.write_value(row, value)? {
                let (joined, scritto) = &mut testi[cella];
                // Il testo della cella cresce con le righe del gruppo: si
                // controlla prima di allungarlo.
                let byte = joined
                    .len()
                    .saturating_add(usize::from(*scritto))
                    .saturating_add(value.len());
                crate::verifica_testo_prodotto("pivot", byte, limits)?;
                if *scritto {
                    joined.push(',');
                } else {
                    *scritto = true;
                }
                joined.push_str(value);
            }
        }
        StatoCelle::Numero(numeri) => {
            // Stessa sequenza del ciclo sul vettore di righe: estremo dal
            // primo valore, poi `f64::min`/`f64::max` passo passo; somma dal
            // seme `-0.0` (quello di `Iterator::sum` per f64).
            if let Some(value) = numeric.value(row)? {
                let (sum, extremum, count) = &mut numeri[cella];
                if *count == 0 {
                    *extremum = value;
                } else if matches!(function, PivotAgg::Min) {
                    *extremum = f64::min(*extremum, value);
                } else {
                    *extremum = f64::max(*extremum, value);
                }
                *sum += value;
                *count += 1;
            }
        }
        StatoCelle::Somma(somme) => {
            if let Some(valore) = esatta.and_then(|esatta| esatta.value(row)) {
                somme[cella].aggiungi(valore)?;
            }
        }
        StatoCelle::Estremo(estremi) => {
            if let Some(valore) = esatta.and_then(|esatta| esatta.value(row)) {
                estremi[cella] = ColonnaEsatta::aggiorna(
                    estremi[cella],
                    row,
                    valore,
                    matches!(function, PivotAgg::Max),
                );
            }
        }
    }
    Ok(())
}

/// Colonna di output di un valore pivot: `per_chiave[k]` e' la cella della
/// chiave `k` (in ordine canonico), `None` se la combinazione non c'e'.
#[allow(clippy::too_many_lines)] // Guardie cooperative nei rami del dispatch.
fn colonna_pivot(
    stato: &StatoCelle,
    per_chiave: &[Option<usize>],
    function: &PivotAgg,
    source: &ArrayRef,
) -> Result<(DataType, ArrayRef)> {
    Ok(match stato {
        StatoCelle::Riga(righe) => {
            let indices =
                plenora_core::avanzamento::con_iter(per_chiave.iter(), |visite_controllate| {
                    visite_controllate
                        .map(|cella| {
                            cella
                                .map(|cella| u32::try_from(righe[cella]))
                                .transpose()
                                .map_err(|_| {
                                    PlenoraError::ResourceLimit("indice pivot oltre u32".into())
                                })
                        })
                        .collect::<Result<Vec<_>>>()
                })??;
            (
                source.data_type().clone(),
                plenora_core::arrow::select::take::take(
                    source.as_ref(),
                    &UInt32Array::from(indices),
                    None,
                )?,
            )
        }
        StatoCelle::Conta(conti) => {
            let values =
                plenora_core::avanzamento::con_iter(per_chiave.iter(), |visite_controllate| {
                    visite_controllate
                        .map(|cella| {
                            cella
                                .map(|cella| {
                                    i64::try_from(conti[cella]).map_err(|_| {
                                        PlenoraError::ResourceLimit(
                                            "conteggio pivot oltre i64".into(),
                                        )
                                    })
                                })
                                .transpose()
                        })
                        .collect::<Result<Vec<_>>>()
                })??;
            (DataType::Int64, Arc::new(Int64Array::from(values)))
        }
        StatoCelle::Testo(testi) => {
            let values =
                plenora_core::avanzamento::con_iter(per_chiave.iter(), |visite_controllate| {
                    visite_controllate
                        .map(|cella| cella.map(|cella| testi[cella].0.as_str()))
                        .collect::<Vec<_>>()
                })?;
            (DataType::Utf8, Arc::new(StringArray::from(values)))
        }
        StatoCelle::Numero(numeri) => {
            let values =
                plenora_core::avanzamento::con_iter(per_chiave.iter(), |visite_controllate| {
                    visite_controllate
                        .map(|cella| {
                            let Some(cella) = cella else { return Ok(None) };
                            let (sum, extremum, count) = numeri[*cella];
                            if count == 0 {
                                return Ok(None);
                            }
                            Ok(Some(match function {
                                PivotAgg::Sum => sum,
                                PivotAgg::Mean => {
                                    sum / count.to_f64().ok_or_else(|| {
                                        PlenoraError::ResourceLimit(
                                            "gruppo pivot non rappresentabile".into(),
                                        )
                                    })?
                                }
                                PivotAgg::Min | PivotAgg::Max => extremum,
                                _ => {
                                    return Err(PlenoraError::Internal(
                                        "funzione pivot non numerica nel ramo numerico".into(),
                                    ));
                                }
                            }))
                        })
                        .collect::<Result<Vec<_>>>()
                })??;
            (DataType::Float64, Arc::new(Float64Array::from(values)))
        }
        StatoCelle::Somma(somme) => {
            if matches!(function, PivotAgg::Sum) {
                let values = plenora_core::avanzamento::con_iter(
                    per_chiave.iter(),
                    |visite_controllate| {
                        visite_controllate
                            .map(|cella| {
                                cella
                                    .map(|cella| &somme[cella])
                                    .filter(|somma| somma.valori() > 0)
                                    .map(SommaEsatta::in_int64)
                                    .transpose()
                            })
                            .collect::<Result<Vec<_>>>()
                    },
                )??;
                (DataType::Int64, Arc::new(Int64Array::from(values)))
            } else {
                let values =
                    plenora_core::avanzamento::con_iter(per_chiave.iter(), |visite_controllate| {
                        visite_controllate
                            .map(|cella| cella.and_then(|cella| somme[cella].media()))
                            .collect::<Vec<_>>()
                    })?;
                (DataType::Float64, Arc::new(Float64Array::from(values)))
            }
        }
        StatoCelle::Estremo(estremi) => {
            let righe =
                plenora_core::avanzamento::con_iter(per_chiave.iter(), |visite_controllate| {
                    visite_controllate
                        .map(|cella| cella.and_then(|cella| estremi[cella]).map(|(riga, _)| riga))
                        .collect::<Vec<_>>()
                })?;
            (source.data_type().clone(), prendi_righe(source, &righe)?)
        }
    })
}

crate::kernel_verificato! {
/// `table.pivot`: una riga per chiave di `index_col`, una colonna per valore
/// distinto di `pivot_col` (nel suo testo), celle aggregate con `aggr_func`.
///
/// `index_col` accetta piu' colonne separate da virgola. Righe nell'ordine
/// canonico delle chiavi di `aggregate` (`canonical_key_order`). Senza
/// `mapping` le colonne pivot sono i valori distinti dei dati, nell'ordine
/// dei byte del testo del valore; con `mapping` sono esattamente le sue
/// voci, nell'ordine delle chiavi e con i nomi del mapping: un valore
/// mappato assente dai dati da' una colonna tutta null, un valore fuori dal
/// mapping non da' colonne (le sue righe contano solo per le chiavi indice,
/// che restano). Una riga con valore pivot nullo non riempie celle ma la sua
/// chiave da' una riga; una combinazione assente e' null, anche con
/// `count`. I metadati di schema si conservano. Con `mapping` lo schema
/// d'uscita e' fissato dalla config, ed e' quello che l'analisi dichiara;
/// senza, dipende dai dati e l'analisi rifiuta l'operazione (`Unsupported`).
///
/// Tipi delle colonne pivot: [`tipo_pivot`]. Sul dominio intero `sum` e'
/// esatta (`Int64`) e `mean` parte dalla somma esatta; `min`/`max` su interi
/// e decimali tengono il tipo d'ingresso. Negli altri casi le aggregazioni
/// numeriche producono un `Float64` per contratto, e un valore oltre la
/// precisione del double arrotonda.
///
/// # Errors
///
/// - `Schema`: colonna indice/pivot/valore assente; testo non numerico o
///   tipo non numerico sotto `sum`/`mean`/`min`/`max`; una cella che non si
///   converte in testo (chiave, valore pivot, valore di `concat`);
/// - `InvalidPlan`: le regole di [`Pivot::verifica_mapping`]; un nome di
///   colonna d'uscita non valido (vuoto o di soli spazi) o uguale a una
///   colonna indice (senza `mapping` il nome viene dai dati);
/// - `ResourceLimit`: righe oltre `max_rows` o colonne oltre `max_columns`,
///   indici o conteggi non rappresentabili;
/// - `DataMapping`: una somma intera oltre la gamma di `Int64`.
// Pipeline lineare: lunga per costruzione, spezzarla peggiora la
// leggibilita'.
#[allow(clippy::too_many_lines)]
pub fn pivot, pivot_verificato(batch: &RecordBatch, config: &Pivot, limits: &Limits) -> Result<RecordBatch>; [batch] guardie {
    crate::require_geometry_support(&batch.schema())?;
} {
    let index_names = config.nomi_indice();
    let index_indices =
        plenora_core::avanzamento::con_iter(index_names.iter(), |visite_controllate| {
            visite_controllate
                .map(|name| column_index(batch, name))
                .collect::<Result<Vec<_>>>()
        })??;
    let pivot_index = crate::text_column_index(batch, &config.column)?;
    let value_index = column_index(batch, &config.value_col)?;
    if matches!(config.aggr_func, PivotAgg::Concat) {
        crate::require_non_geometry(batch.schema().field(value_index))?;
    }
    config.verifica_mapping(batch.column(pivot_index).data_type(), limits.max_columns)?;
    // Una passata sulle righe, in ordine crescente:
    // - chiave indice con l'identita' di `row_key` (`visit_key_ids`: valore
    //   nativo su colonna singola, chiave binaria altrimenti), la stessa dei
    //   byte di `composite_key`; rappresentante = prima riga della chiave;
    // - valore pivot come testo (`TextColumn`, gli stessi byte di
    //   `scalar_as_string`), in una mappa FastHasher, filtrato da `mapping`
    //   una volta per valore distinto;
    // - cella (chiave, pivot) ridotta subito (`StatoCelle`), senza vettore
    //   di righe.
    // Errori nello stesso ordine di prima: per riga la chiave, poi il valore
    // pivot; gli errori di conversione del valore da aggregare restano alla
    // cella e si rendono nell'ordine in cui la costruzione delle colonne li
    // incontrava (pivot ordinati, nome di output validato prima, poi chiavi
    // ordinate; nella cella la prima riga in errore).
    let pivot_source = TextColumn::new(batch.column(pivot_index));
    let value_source = batch.column(value_index);
    let value_text = TextColumn::new(value_source);
    let value_numeric = Float64Source::new(value_source);
    if matches!(config.aggr_func, PivotAgg::Sum) {
        crate::float64_source::verifica_somma(value_source.data_type())?;
    }
    // Letture esatte: somme sul dominio intero, estremi su interi e decimali.
    let value_esatta = ColonnaEsatta::new(value_source);
    let intera = matches!(value_esatta, Some(ColonnaEsatta::Intera(_)));
    let mut stato = match config.aggr_func {
        PivotAgg::First | PivotAgg::Last => StatoCelle::Riga(Vec::new()),
        PivotAgg::Count => StatoCelle::Conta(Vec::new()),
        PivotAgg::Concat => StatoCelle::Testo(Vec::new()),
        PivotAgg::Sum | PivotAgg::Mean if intera => StatoCelle::Somma(Vec::new()),
        PivotAgg::Min | PivotAgg::Max if value_esatta.is_some() => StatoCelle::Estremo(Vec::new()),
        PivotAgg::Sum | PivotAgg::Mean | PivotAgg::Min | PivotAgg::Max => {
            StatoCelle::Numero(Vec::new())
        }
    };
    let mut representatives: Vec<usize> = Vec::new();
    // Testo -> indice del valore pivot in `pivots`.
    let mut pivot_ids: HashMap<String, usize, FastHasher> = HashMap::default();
    let mut pivots: Vec<ValorePivot> = Vec::new();
    let mut indice_celle: HashMap<(usize, usize), usize, FastHasher> = HashMap::default();
    let mut errori: HashMap<usize, PlenoraError, FastHasher> = HashMap::default();
    let mut scratch = String::new();
    let mut value = String::new();
    visit_key_ids(batch, &index_indices, |row, key_id, nuova| {
        if nuova {
            representatives.push(row);
        }
        scratch.clear();
        if !pivot_source.write_value(row, &mut scratch)? {
            return Ok(());
        }
        let pivot_id = if let Some(&id) = pivot_ids.get(scratch.as_str()) {
            id
        } else {
            let id = pivots.len();
            let ammesso =
                config.mapping.is_empty() || config.mapping.contains_key(scratch.as_str());
            pivot_ids.insert(scratch.clone(), id);
            pivots.push(ValorePivot {
                testo: scratch.clone(),
                ammesso,
                celle: Vec::new(),
            });
            id
        };
        let valore_pivot = &mut pivots[pivot_id];
        if !valore_pivot.ammesso {
            return Ok(());
        }
        let cella = if let Some(&cella) = indice_celle.get(&(key_id, pivot_id)) {
            cella
        } else {
            let cella = indice_celle.len();
            indice_celle.insert((key_id, pivot_id), cella);
            valore_pivot.celle.push((key_id, cella));
            nuova_cella(&mut stato, row);
            cella
        };
        if errori.is_empty() || !errori.contains_key(&cella) {
            if let Err(errore) = aggiungi_valore(
                &mut stato,
                cella,
                row,
                &config.aggr_func,
                value_source,
                &value_text,
                &value_numeric,
                value_esatta.as_ref(),
                &mut value,
                limits,
            ) {
                errori.insert(cella, errore);
            }
        }
        Ok(())
    })?;
    drop(indice_celle);
    let ordine = canonical_key_order(batch, &index_indices, &representatives)?;
    // Le colonne pivot: con il mapping le sue voci (l'ordine di `BTreeMap`
    // e' quello di `str::cmp`, lo stesso dell'ordinamento qui sotto), con
    // `None` per un valore che i dati non contengono; senza, i valori
    // distinti dei dati in ordine di testo.
    let sorted_pivots: Vec<(&str, Option<usize>)> = if config.mapping.is_empty() {
        let mut distinti =
            plenora_core::avanzamento::con_iter(pivots.iter(), |visite_controllate| {
                visite_controllate
                    .enumerate()
                    .map(|(id, valore)| (valore.testo.as_str(), Some(id)))
                    .collect::<Vec<_>>()
            })?;
        plenora_core::avanzamento::ordina_stabile(&mut distinti, |left, right| {
            Ok(left.0.cmp(right.0))
        })?;
        distinti
    } else {
        config
            .mapping
            .keys()
            .map(|chiave| (chiave.as_str(), pivot_ids.get(chiave.as_str()).copied()))
            .collect()
    };
    if ordine.len() > limits.max_rows
        || index_indices.len().saturating_add(sorted_pivots.len()) > limits.max_columns
    {
        return Err(PlenoraError::ResourceLimit(
            "pivot supera i limiti di output".into(),
        ));
    }
    // `take` SOLO sulle colonne indice. Stesso controllo di overflow di
    // `select_rows`.
    let representative_indices =
        plenora_core::avanzamento::con_iter(ordine.iter(), |visite_controllate| {
            visite_controllate
                .map(|id| {
                    u32::try_from(representatives[*id])
                        .map_err(|_| PlenoraError::ResourceLimit("indice riga oltre u32".into()))
                })
                .collect::<Result<Vec<_>>>()
        })??;
    let representative_indices = UInt32Array::from(representative_indices);
    let mut fields =
        plenora_core::avanzamento::con_iter(index_indices.iter(), |visite_controllate| {
            visite_controllate
                .map(|index| batch.schema().field(*index).as_ref().clone())
                .collect::<Vec<_>>()
        })?;
    let mut columns =
        plenora_core::avanzamento::con_iter(index_indices.iter(), |visite_controllate| {
            visite_controllate
                .map(|index| {
                    plenora_core::arrow::select::take::take(
                        batch.column(*index).as_ref(),
                        &representative_indices,
                        None,
                    )
                    .map_err(PlenoraError::from)
                })
                .collect::<Result<Vec<_>>>()
        })??;
    // Posizione canonica di ogni chiave, e le celle di un valore pivot
    // disposte per posizione (riusate fra i valori).
    let mut posizione = vec![0_usize; ordine.len()];
    for (rank, id) in ordine.iter().enumerate() {
        plenora_core::avanzamento::checkpoint(1)?;
        posizione[*id] = rank;
    }
    let mut per_chiave: Vec<Option<usize>> = vec![None; ordine.len()];
    for (pivot_value, pivot_id) in &sorted_pivots {
        plenora_core::avanzamento::checkpoint(1)?;
        let output = config
            .mapping
            .get(*pivot_value)
            .cloned()
            .unwrap_or_else(|| (*pivot_value).to_owned());
        validate_output_name(&output)?;
        if index_names.contains(&output.as_str()) {
            return Err(PlenoraError::InvalidPlan(
                "pivot: colonna pivot con il nome di una colonna indice".into(),
            ));
        }
        let celle_pivot: &[(usize, usize)] =
            pivot_id.map_or(&[], |pivot_id| pivots[pivot_id].celle.as_slice());
        for (key_id, cella) in celle_pivot {
            plenora_core::avanzamento::checkpoint(1)?;
            per_chiave[posizione[*key_id]] = Some(*cella);
        }
        if !errori.is_empty() {
            if let Some(cella) =
                plenora_core::avanzamento::con_iter(per_chiave.iter(), |visite_controllate| {
                    visite_controllate
                        .flatten()
                        .find(|cella| errori.contains_key(cella))
                })?
            {
                return Err(errori.remove(cella).unwrap_or_else(|| {
                    PlenoraError::Internal("errore di cella pivot scomparso".into())
                }));
            }
        }
        let (data_type, values) =
            colonna_pivot(&stato, &per_chiave, &config.aggr_func, value_source)?;
        for (key_id, _) in celle_pivot {
            plenora_core::avanzamento::checkpoint(1)?;
            per_chiave[posizione[*key_id]] = None;
        }
        let metadata = if matches!(config.aggr_func, PivotAgg::First | PivotAgg::Last) {
            plenora_core::contract::arrow_metadata::merged_geometry_metadata(
                &[batch.schema().field(value_index)],
                &[],
            )?
        } else {
            plenora_core::arrow::Metadata::default()
        };
        fields.push(Field::new(&output, data_type, true).with_metadata(metadata));
        columns.push(values);
    }
    // Nomi tutti distinti, la regola di `aggregate` e `transpose`: il
    // controllo per colonna qui sopra copre le chiavi, questo l'intero schema.
    crate::verifica_nomi_distinti("pivot", fields.iter().map(|field| field.name().as_str()))?;
    // I metadati dello schema d'ingresso si conservano, come in `melt`
    // e `aggregate`.
    crate::batch_with_rows(
        Arc::new(crate::geometry_provenance::compose(
            &[&batch.schema()],
            fields,
            &plenora_core::avanzamento::con_iter(
                config.nomi_indice().iter(),
                |visite_controllate| {
                    visite_controllate
                        .enumerate()
                        .map(|(out, name)| {
                            batch.schema().index_of(name).map(|source| (0, source, out))
                        })
                        .collect::<std::result::Result<Vec<_>, _>>()
                },
            )??,
            false,
            plenora_core::avanzamento::con_iter(
                batch.schema().metadata().clone(),
                |visite_controllate| visite_controllate.collect(),
            )?,
        )?),
        columns,
        ordine.len(),
    )

}
}

/// Config di `table.transpose`. Campi sconosciuti rifiutati.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Transpose {
    /// Colonna che non si traspone: i suoi valori danno i nomi delle
    /// colonne d'uscita, e il suo nome la prima colonna (senza: `col_0`).
    #[serde(default, deserialize_with = "crate::mai_null")]
    pub id_column: Option<String>,
    /// Nomi delle colonne d'uscita per posizione di riga; una voce mancante
    /// (lista piu' corta delle righe) lascia il nome da `id_column` o
    /// `col_<riga + 1>`. Ogni voce e' un nome valido: una voce vuota si
    /// rifiuta ([`Transpose::verifica_nomi`]), non vale «assente».
    #[serde(default)]
    pub output_columns: Vec<String>,
    /// Colonne dati di tipi diversi (default
    /// [`HeterogeneousTypePolicy::Reject`]); con colonne dati dello stesso
    /// tipo non cambia niente, e si accetta.
    #[serde(default, deserialize_with = "crate::mai_null")]
    pub type_policy: Option<HeterogeneousTypePolicy>,
}

impl Transpose {
    /// Le regole su `output_columns`, uguali per l'analisi e per il kernel:
    /// ogni voce e' un nome valido (`validate_output_name`: una voce vuota
    /// si rifiuta, non vale «assente») e le voci sono distinte.
    ///
    /// # Errors
    ///
    /// `InvalidPlan`: una voce non valida o ripetuta.
    pub fn verifica_nomi(&self) -> Result<()> {
        for nome in &self.output_columns {
            plenora_core::avanzamento::checkpoint(1)?;
            validate_output_name(nome)?;
        }
        crate::verifica_nomi_distinti("transpose", self.output_columns.iter().map(String::as_str))
    }
}

crate::kernel_verificato! {
/// `table.transpose`: le colonne dati diventano righe, le righe colonne.
///
/// La prima colonna elenca i nomi delle colonne dati; con `id_column` i nomi
/// delle colonne di output arrivano dai suoi valori. Tipi eterogenei solo
/// con `type_policy='string'`; batch senza righe restituito invariato. I
/// nomi d'uscita sono tutti distinti (`crate::verifica_nomi_distinti`): due
/// righe con lo stesso nome, da `id_column` o da `output_columns`, si
/// rifiutano. I metadati non si conservano. Lo schema d'uscita dipende dai
/// dati: l'analisi rifiuta l'operazione (`Unsupported`).
///
/// # Errors
///
/// - `Schema`: colonna `id_column` assente; una cella che non si converte
///   in testo (`id_column`, o le colonne dati con la conversione);
/// - `InvalidPlan`: colonne dati eterogenee senza `type_policy='string'`,
///   nome di colonna d'uscita non valido o ripetuto, voce di
///   `output_columns` vuota ([`Transpose::verifica_nomi`]);
/// - `ResourceLimit`: colonne dati oltre `max_rows` o righe piu' una oltre
///   `max_columns`, valore testuale oltre `max_string_bytes`, indice oltre
///   `u64`.
// Pipeline lineare: lunga per costruzione, spezzarla peggiora la
// leggibilita'.
#[allow(clippy::too_many_lines)]
pub fn transpose, transpose_verificato(batch: &RecordBatch, config: &Transpose, limits: &Limits) -> Result<RecordBatch>; [batch] guardie {
    crate::require_geometry_support(&batch.schema())?;
    config.verifica_nomi()?;
} {
    let id_index = config
        .id_column
        .as_deref()
        .map(|name| column_index(batch, name))
        .transpose()?;
    if let Some(index) = id_index {
        crate::require_non_geometry(batch.schema().field(index))?;
    }
    let data_indices =
        plenora_core::avanzamento::con_iter(0..batch.num_columns(), |visite_controllate| {
            visite_controllate
                .filter(|index| Some(*index) != id_index)
                .collect::<Vec<_>>()
        })?;
    let input_schema = batch.schema();
    let geometry_metadata = plenora_core::contract::arrow_metadata::merged_geometry_metadata(
        &plenora_core::avanzamento::con_iter(data_indices.iter(), |visite_controllate| {
            visite_controllate
                .map(|index| input_schema.field(*index))
                .collect::<Vec<_>>()
        })?,
        &[],
    )?;
    if batch.num_rows() == 0 {
        return Ok(batch.clone());
    }
    let output_columns = batch.num_rows().checked_add(1).ok_or_else(|| {
        PlenoraError::ResourceLimit("transpose: numero colonne non rappresentabile".into())
    })?;
    if data_indices.len() > limits.max_rows || output_columns > limits.max_columns {
        return Err(PlenoraError::ResourceLimit(
            "transpose supera i limiti".into(),
        ));
    }
    let first_name = config.id_column.clone().unwrap_or_else(|| "col_0".into());
    let mut fields = vec![Field::new(&first_name, DataType::Utf8, false)];
    let mut columns: Vec<Arc<dyn plenora_core::arrow::array::Array>> =
        vec![Arc::new(StringArray::from(
            plenora_core::avanzamento::con_iter(data_indices.iter(), |visite_controllate| {
                visite_controllate
                    .map(|index| batch.schema().field(*index).name().clone())
                    .collect::<Vec<_>>()
            })?,
        ))];
    let data_type = data_indices.first().map_or(DataType::Utf8, |index| {
        batch.column(*index).data_type().clone()
    });
    let homogeneous =
        plenora_core::avanzamento::con_iter(data_indices.iter(), |visite_controllate| {
            visite_controllate.all(|index| batch.column(*index).data_type() == &data_type)
        })?;
    if !homogeneous
        && matches!(
            politica_tipi(config.type_policy),
            HeterogeneousTypePolicy::Reject
        )
    {
        return Err(PlenoraError::InvalidPlan(
            "transpose: colonne eterogenee; impostare type_policy='string' per la conversione esplicita".into(),
        ));
    }
    let combined = if homogeneous && !data_indices.is_empty() {
        let arrays =
            plenora_core::avanzamento::con_iter(data_indices.iter(), |visite_controllate| {
                visite_controllate
                    .map(|index| batch.column(*index).as_ref())
                    .collect::<Vec<_>>()
            })?;
        Some(plenora_core::arrow::select::concat::concat(&arrays)?)
    } else {
        None
    };
    for row in 0..batch.num_rows() {
        plenora_core::avanzamento::checkpoint(1)?;
        let default_name = id_index
            .map(|index| scalar_as_string(batch.column(index).as_ref(), row))
            .transpose()?
            .flatten()
            .unwrap_or_else(|| format!("col_{}", row + 1));
        let name = config
            .output_columns
            .get(row)
            .cloned()
            .unwrap_or(default_name);
        validate_output_name(&name)?;
        if let Some(combined) = &combined {
            fields.push(
                Field::new(&name, data_type.clone(), true).with_metadata(geometry_metadata.clone()),
            );
            let indices =
                plenora_core::avanzamento::con_iter(data_indices.iter(), |visite_controllate| {
                    visite_controllate
                        .enumerate()
                        .map(|(position, _)| {
                            position
                                .checked_mul(batch.num_rows())
                                .and_then(|base| base.checked_add(row))
                                .and_then(|index| u64::try_from(index).ok())
                                .map(Some)
                                .ok_or_else(|| {
                                    PlenoraError::ResourceLimit("indice transpose oltre u64".into())
                                })
                        })
                        .collect::<Result<Vec<_>>>()
                })??;
            columns.push(plenora_core::arrow::select::take::take(
                combined.as_ref(),
                &UInt64Array::from(indices),
                None,
            )?);
        } else {
            fields.push(Field::new(&name, DataType::Utf8, true));
            let values =
                plenora_core::avanzamento::con_iter(data_indices.iter(), |visite_controllate| {
                    visite_controllate
                        .map(|index| scalar_as_string(batch.column(*index).as_ref(), row))
                        .collect::<Result<Vec<_>>>()
                })??;
            if plenora_core::avanzamento::con_iter(values.iter(), |visite_controllate| {
                visite_controllate
                    .flatten()
                    .any(|value| value.len() > limits.max_string_bytes)
            })? {
                return Err(PlenoraError::ResourceLimit(
                    "transpose: valore testuale oltre max_string_bytes".into(),
                ));
            }
            columns.push(Arc::new(StringArray::from(values)));
        }
    }
    crate::verifica_nomi_distinti(
        "transpose",
        fields.iter().map(|field| field.name().as_str()),
    )?;
    crate::batch_with_rows(
        Arc::new(crate::geometry_provenance::compose(
            &[&batch.schema()],
            fields,
            &[],
            false,
            HashMap::new(),
        )?),
        columns,
        data_indices.len(),
    )

}
}

/// Che cosa fa `table.explode` con una lista vuota o nulla (in JSON
/// `"drop"`, `"null"`).
#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EmptyListPolicy {
    /// Toglierebbe la riga: si rifiuta (`InvalidPlan`), perche' una
    /// selezione si scrive come passo esplicito.
    Drop,
    /// Una riga con elemento nullo (default).
    Null,
}

const fn default_empty_list_policy() -> EmptyListPolicy {
    EmptyListPolicy::Null
}

/// Config di `table.explode`. Campi sconosciuti rifiutati.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Explode {
    /// Colonna `List` da espandere.
    pub column: String,
    /// Colonna degli elementi (assente: `column`, sostituita al suo posto);
    /// un nome diverso lascia la lista e aggiunge la colonna in coda, o
    /// sostituisce una colonna esistente con quel nome.
    #[serde(default, deserialize_with = "crate::mai_null")]
    pub output_column: Option<String>,
    /// Liste vuote e nulle (default [`EmptyListPolicy::Null`]).
    #[serde(default = "default_empty_list_policy")]
    pub empty_policy: EmptyListPolicy,
}

/// Come [`select_rows`], ma la colonna a `skip_index` non viene presa.
///
/// Al suo posto va un placeholder nullo di pari lunghezza e tipo, con il
/// campo reso nullable: una sorgente non nullable con un placeholder di null
/// non sarebbe un `RecordBatch` valido. Serve a [`explode`] quando
/// `replace_or_append` sta per sostituire la colonna sorgente (campo
/// compreso): un `take` con gli indici ripetuti di `explode` (poche righe,
/// liste lunghe) copierebbe l'intera lista per OGNI riga di output, O(N^2)
/// elementi scartati subito dopo.
fn select_rows_except(
    batch: &RecordBatch,
    rows: &[usize],
    skip_index: usize,
) -> Result<RecordBatch> {
    let indices: UInt32Array =
        plenora_core::avanzamento::con_iter(rows.iter(), |visite_controllate| {
            visite_controllate
                .map(|row| {
                    u32::try_from(*row)
                        .map_err(|_| PlenoraError::ResourceLimit("indice riga oltre u32".into()))
                })
                .collect::<Result<Vec<_>>>()
        })??
        .into();
    let columns =
        plenora_core::avanzamento::con_iter(batch.columns().iter(), |visite_controllate| {
            visite_controllate
                .enumerate()
                .map(|(position, column)| {
                    if position == skip_index {
                        plenora_core::array_null(column.data_type(), rows.len())
                    } else {
                        plenora_core::arrow::select::take::take(column.as_ref(), &indices, None)
                            .map_err(PlenoraError::from)
                    }
                })
                .collect::<Result<Vec<_>>>()
        })??;
    let schema = batch.schema();
    let fields =
        plenora_core::avanzamento::con_iter(schema.fields().iter(), |visite_controllate| {
            visite_controllate
                .enumerate()
                .map(|(position, field)| {
                    let field = field.as_ref().clone();
                    if position == skip_index {
                        field.with_nullable(true)
                    } else {
                        field
                    }
                })
                .collect::<Vec<_>>()
        })?;
    let schema = Arc::new(crate::geometry_provenance::unary(&schema, fields)?);
    batch_with_rows(schema, columns, rows.len())
}

crate::kernel_verificato! {
/// `table.explode`: una riga per elemento di una colonna `List` (come
/// `explode` di pandas), le altre colonne ripetute; righe in ordine
/// d'ingresso, elementi in ordine di lista.
///
/// Liste null o vuote producono una riga con valore null (`empty_policy`
/// `Null`). `Drop` si rifiuta: togliere righe e' una selezione, da scrivere
/// come passo esplicito. Il nome di output e' `output_column` o la colonna
/// stessa; la colonna degli elementi e' nullabile e senza metadati di
/// campo.
///
/// # Errors
///
/// - `Schema`: colonna assente o non di tipo List, offset List negativo;
/// - `DataMapping` (`arrow error: …`): errori Arrow di `select_rows` e `replace_or_append`;
/// - `ResourceLimit`: righe di output oltre `max_rows`, indice elemento o
///   riga oltre `u32`;
/// - `InvalidPlan`: nome di output non valido, `empty_policy=drop`.
pub fn explode, explode_verificato(batch: &RecordBatch, config: &Explode, limits: &Limits) -> Result<RecordBatch>; [batch] guardie {
    crate::require_geometry_support(&batch.schema())?;
    if matches!(config.empty_policy, EmptyListPolicy::Drop) {
        return Err(PlenoraError::InvalidPlan(
            "explode.empty_policy=drop e' remediation implicita; usare un nodo esplicito di selezione o partizione accepted/rejected".into(),
        ));
    }
} {
    let index = column_index(batch, &config.column)?;
    crate::require_non_geometry(batch.schema().field(index))?;
    let list = plenora_core::colonna_tipizzata::<ListArray>(batch, index)
        .ok_or_else(|| PlenoraError::Schema("explode richiede una colonna List".into()))?;
    let output_name = config.output_column.as_deref().unwrap_or(&config.column);
    validate_output_name(output_name)?;
    let offsets = list.value_offsets();
    let mut rows = Vec::new();
    let mut values = Vec::new();
    for row in 0..batch.num_rows() {
        plenora_core::avanzamento::checkpoint(1)?;
        let start = usize::try_from(offsets[row])
            .map_err(|_| PlenoraError::Schema("offset List negativo".into()))?;
        let end = usize::try_from(offsets[row + 1])
            .map_err(|_| PlenoraError::Schema("offset List negativo".into()))?;
        if list.is_null(row) || start == end {
            if matches!(config.empty_policy, EmptyListPolicy::Null) {
                rows.push(row);
                values.push(None);
            }
        } else {
            for value in start..end {
                plenora_core::avanzamento::checkpoint(1)?;
                rows.push(row);
                values.push(Some(u32::try_from(value).map_err(|_| {
                    PlenoraError::ResourceLimit("indice explode oltre u32".into())
                })?));
            }
        }
        if rows.len() > limits.max_rows {
            return Err(PlenoraError::ResourceLimit(
                "explode supera max_rows".into(),
            ));
        }
    }
    // Se l'output sostituisce la colonna sorgente, prenderla sarebbe un
    // `take` sprecato e O(N^2): vedi `select_rows_except`. Con un
    // `output_column` NUOVO la sorgente resta nell'output (vedi
    // `analyze_explode`) e passa dal percorso normale.
    let repeated = if output_name == config.column {
        select_rows_except(batch, &rows, index)?
    } else {
        select_rows(batch, &rows)?
    };
    let output = plenora_core::arrow::select::take::take(
        list.values().as_ref(),
        &UInt32Array::from(values),
        None,
    )?;
    replace_or_append(&repeated, output_name, list.value_type(), true, output)

}
}

/// Config di `table.unnest`. Campi sconosciuti rifiutati.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Unnest {
    /// Colonna `Struct` da aprire.
    pub column: String,
    /// Prefisso dei nomi delle colonne nuove (default vuoto).
    #[serde(default)]
    pub prefix: String,
    /// Toglie la colonna struct (default `true`).
    #[serde(default = "default_true")]
    pub drop_source: bool,
}

const fn default_true() -> bool {
    true
}

crate::kernel_verificato! {
/// `table.unnest`: una colonna per campo di una colonna `Struct`, in coda,
/// con nome `prefix` + nome del campo.
///
/// Con `drop_source` la colonna sorgente e' rimossa; le colonne figlie sono
/// nullable, con i metadati del campo, e valgono null dove lo struct e'
/// nullo.
///
/// # Errors
///
/// - `Schema`: colonna assente o non di tipo Struct, collisione tra il nome
///   di una colonna figlia e una colonna che resta (o un'altra figlia);
/// - `ResourceLimit`: colonne di output oltre `max_columns`, righe oltre
///   `u32::MAX`;
/// - `InvalidPlan`: nome di colonna figlia non valido.
pub fn unnest, unnest_verificato(batch: &RecordBatch, config: &Unnest, limits: &Limits) -> Result<RecordBatch>; [batch] guardie {
    crate::require_geometry_support(&batch.schema())?;
} {
    let index = column_index(batch, &config.column)?;
    crate::require_non_geometry(batch.schema().field(index))?;
    let structure = plenora_core::colonna_tipizzata::<StructArray>(batch, index)
        .ok_or_else(|| PlenoraError::Schema("unnest richiede una colonna Struct".into()))?;
    let projected_columns = batch
        .num_columns()
        .saturating_sub(usize::from(config.drop_source))
        .saturating_add(structure.num_columns());
    if projected_columns > limits.max_columns {
        return Err(PlenoraError::ResourceLimit(
            "unnest supera max_columns".into(),
        ));
    }
    let mut fields = Vec::with_capacity(projected_columns);
    let mut columns = Vec::with_capacity(projected_columns);
    let mut names = std::collections::HashSet::new();
    for (position, field) in batch.schema().fields().iter().enumerate() {
        plenora_core::avanzamento::checkpoint(1)?;
        if position == index && config.drop_source {
            continue;
        }
        names.insert(field.name().clone());
        fields.push(field.as_ref().clone());
        columns.push(batch.column(position).clone());
    }
    // L'indice di riga si converte in modo FALLIBILE: `u32::try_from(row).ok()`
    // darebbe `None` oltre `u32::MAX`, cioe' un indice NULLO, e i figli di una
    // struct non nulla diventerebbero null in silenzio. Niente vincola un
    // batch a `u32::MAX` righe.
    let mut parent_indices = Vec::with_capacity(batch.num_rows());
    for row in 0..batch.num_rows() {
        plenora_core::avanzamento::checkpoint(1)?;
        if structure.is_null(row) {
            parent_indices.push(None);
            continue;
        }
        let indice = u32::try_from(row).map_err(|_| {
            PlenoraError::ResourceLimit(format!(
                "unnest: il batch supera {} righe, oltre il dominio degli indici \
                 di riga a 32 bit",
                u32::MAX
            ))
        })?;
        parent_indices.push(Some(indice));
    }
    let parent_indices = UInt32Array::from(parent_indices);
    for (child, field) in structure.columns().iter().zip(structure.fields()) {
        plenora_core::avanzamento::checkpoint(1)?;
        let name = format!("{}{}", config.prefix, field.name());
        validate_output_name(&name)?;
        if !names.insert(name.clone()) {
            return Err(PlenoraError::Schema(format!(
                "unnest: collisione colonna {name}"
            )));
        }
        fields.push(field.as_ref().clone().with_name(name).with_nullable(true));
        columns.push(plenora_core::arrow::select::take::take(
            child.as_ref(),
            &parent_indices,
            None,
        )?);
    }
    crate::batch_with_rows(
        Arc::new(crate::geometry_provenance::unary(&batch.schema(), fields)?),
        columns,
        batch.num_rows(),
    )

}
}

/// Config di `table.table_diff`. Campi sconosciuti rifiutati.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TableDiff {
    /// Chiave a sinistra (versione vecchia), almeno una colonna.
    pub left_keys: Vec<String>,
    /// Chiave a destra (versione nuova), tante colonne quante `left_keys`.
    pub right_keys: Vec<String>,
    /// Colonne confrontate, presenti in entrambi i lati; vuoto (default)
    /// vale le colonne non chiave della sinistra presenti anche a destra.
    #[serde(default)]
    pub compare_columns: Vec<String>,
    /// Emette anche le righe `UNCHANGED` (default [`IncludeUnchanged::No`]).
    #[serde(default = "default_no")]
    pub include_unchanged: IncludeUnchanged,
    /// Separatore di `_diff_columns` e `_diff_old_values` (default `"#"`,
    /// [`TableDiff::separatore`]). Con una sola colonna confrontata non
    /// separa mai niente: scritto si rifiuta
    /// ([`TableDiff::verifica_separatore`]).
    #[serde(default, deserialize_with = "crate::mai_null")]
    pub separator: Option<String>,
}

impl TableDiff {
    /// Il separatore: `separator`, o `"#"` se assente.
    #[must_use]
    pub fn separatore(&self) -> &str {
        self.separator.as_deref().unwrap_or(DEFAULT_DIFF_SEPARATOR)
    }

    /// `separator` scritto con una sola colonna in `compare_columns` non
    /// separa mai due nomi o due valori: si rifiuta. Con `compare_columns`
    /// vuoto le colonne confrontate le ricava lo schema, e il separatore si
    /// accetta anche se l'ingresso ne da' una sola. La chiamano il kernel e
    /// l'analisi dei contratti.
    ///
    /// # Errors
    ///
    /// `InvalidPlan` se `separator` e' scritto con una sola colonna in
    /// `compare_columns`.
    pub fn verifica_separatore(&self) -> Result<()> {
        if self.separator.is_some() && self.compare_columns.len() == 1 {
            return Err(PlenoraError::InvalidPlan(
                "separator senza effetto con una sola colonna confrontata".into(),
            ));
        }
        Ok(())
    }
}

/// Sorgenti di una riga di output di `table_diff`.
struct DiffRow {
    old_row: Option<usize>,
    new_row: Option<usize>,
}
/// Se `table_diff` emette anche le righe `UNCHANGED`.
///
/// Forma testuale `"yes"`/`"no"` come nel piano; un enum chiuso e non una
/// stringa, cosi' un valore diverso e' un errore di config invece di valere
/// `"no"` in silenzio. Si deserializza da una stringa e solo da quella: la
/// forma a oggetto di serde (`{"yes": null}`) non e' accettata.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(try_from = "String")]
pub enum IncludeUnchanged {
    /// Emette anche le righe invariate.
    Yes,
    /// Solo righe aggiunte, rimosse o modificate.
    No,
}

impl TryFrom<String> for IncludeUnchanged {
    type Error = &'static str;

    fn try_from(testo: String) -> std::result::Result<Self, Self::Error> {
        match testo.as_str() {
            "yes" => Ok(Self::Yes),
            "no" => Ok(Self::No),
            _ => Err(plenora_core::json::MESSAGGIO_INCLUDE_UNCHANGED),
        }
    }
}

const fn default_no() -> IncludeUnchanged {
    IncludeUnchanged::No
}
const DEFAULT_DIFF_SEPARATOR: &str = "#";

/// Abbinamento delle righe di `table_diff` per chiave: per ogni riga
/// sinistra la riga destra con la stessa chiave, e le righe destre senza
/// riga sinistra, in ordine.
///
/// Un'arena sola: le chiavi sinistre entrano per prime (l'indice di chiave
/// e' la riga, perche' una chiave ripetuta e' un errore prima di diventare
/// un indice), poi ogni chiave destra si inserisce nella stessa arena, con
/// un solo hash per riga: un indice sotto le righe sinistre e' l'abbinamento
/// (o, se gia' preso, una chiave destra ripetuta), uno nuovo e' una riga solo
/// a destra. Se le chiavi dei due lati non sono confrontabili le destre
/// stanno in un'arena propria e nessuna si abbina.
///
/// Codifica binaria di [`BinaryKeyEncoder`]: stessa identita' dei byte di
/// `composite_key` sulle colonne di un lato; errori di conversione e di
/// chiave ripetuta alla stessa riga, prima tutto il lato sinistro, poi il
/// destro.
///
/// # Errors
///
/// - `InvalidPlan` alla prima chiave ripetuta di un lato;
/// - gli errori di conversione dell'encoder;
/// - `Internal` se l'indice di una chiave sinistra non coincide con la riga.
fn diff_abbinamenti(
    left: &RecordBatch,
    left_keys: &[usize],
    right: &RecordBatch,
    right_keys: &[usize],
    confrontabili: bool,
) -> Result<(Vec<Option<usize>>, Vec<usize>)> {
    let mut key = Vec::new();
    let mut chiavi = KeyInterner::with_capacity(left.num_rows().saturating_add(right.num_rows()));
    let encoder = BinaryKeyEncoder::new(left, left_keys);
    for row in 0..left.num_rows() {
        plenora_core::avanzamento::checkpoint(1)?;
        encoder.encode_into(row, &mut key)?;
        let (indice, nuova) = chiavi.inserisci(&key);
        if !nuova {
            return Err(PlenoraError::InvalidPlan(
                "chiavi duplicate nella tabella sinistra".into(),
            ));
        }
        if indice != row {
            return Err(PlenoraError::Internal(
                "table_diff: indice di chiave diverso dalla riga".into(),
            ));
        }
    }
    let duplicata = || PlenoraError::InvalidPlan("chiavi duplicate nella tabella destra".into());
    let mut abbinate = vec![None; left.num_rows()];
    let mut solo_destra = Vec::new();
    let mut destre = (!confrontabili).then(|| KeyInterner::with_capacity(right.num_rows()));
    let encoder = BinaryKeyEncoder::new(right, right_keys);
    for row in 0..right.num_rows() {
        plenora_core::avanzamento::checkpoint(1)?;
        encoder.encode_into(row, &mut key)?;
        let (indice, nuova) = destre.as_mut().unwrap_or(&mut chiavi).inserisci(&key);
        match abbinate.get_mut(indice).filter(|_| confrontabili) {
            Some(posto) => {
                if posto.replace(row).is_some() {
                    return Err(duplicata());
                }
            }
            None if nuova => solo_destra.push(row),
            None => return Err(duplicata()),
        }
    }
    Ok((abbinate, solo_destra))
}

/// I valori geometrici del resoconto sono WKB esadecimale, senza interpretare le ordinate.
fn diff_text_values(batch: &RecordBatch, index: usize, limits: &Limits) -> Result<ArrayRef> {
    use plenora_core::arrow::array::{BinaryArray, FixedSizeBinaryArray, LargeBinaryArray};
    if !plenora_core::contract::arrow_metadata::field_declares_wkb_geometry(
        batch.schema().field(index),
    ) {
        return Ok(batch.column(index).clone());
    }
    let array = batch.column(index);
    let mut values = Vec::with_capacity(array.len());
    for row in 0..array.len() {
        plenora_core::avanzamento::checkpoint(1)?;
        if array.is_null(row) {
            values.push(None);
            continue;
        }
        let bytes = if let Some(a) = array.as_any().downcast_ref::<BinaryArray>() {
            a.value(row)
        } else if let Some(a) = array.as_any().downcast_ref::<LargeBinaryArray>() {
            a.value(row)
        } else if let Some(a) = array.as_any().downcast_ref::<FixedSizeBinaryArray>() {
            a.value(row)
        } else {
            return Err(PlenoraError::Schema("tipo geometrico non binario".into()));
        };
        let size = bytes.len().checked_mul(2).ok_or_else(|| {
            PlenoraError::ResourceLimit("testo geometrico non rappresentabile".into())
        })?;
        crate::verifica_testo_prodotto("table_diff", size, limits)?;
        values.push(Some(plenora_core::esadecimale::esadecimale(bytes)));
    }
    Ok(Arc::new(StringArray::from(values)))
}

/// Due colonne confrontate dello stesso tipo nativo: uguaglianza sui
/// valori invece che sul testo. Equivale al confronto dei testi di
/// `TextColumn` (null uguale solo a null; `Display` iniettivo sui valori
/// di ogni tipo, per i double sui bit con ogni NaN ricondotto al NaN
/// canonico: `-0` e `0` restano diversi, ogni NaN si scrive `NaN`).
/// `Testo` per ogni altra coppia, anche di tipi diversi.
enum ConfrontoDiff<'a> {
    Float64(&'a Float64Array, &'a Float64Array),
    Int64(&'a Int64Array, &'a Int64Array),
    UInt64(&'a UInt64Array, &'a UInt64Array),
    Utf8(&'a StringArray, &'a StringArray),
    Boolean(&'a BooleanArray, &'a BooleanArray),
    Testo,
}

/// Bit di un double con ogni NaN ricondotto a uno solo, come il testo.
const fn bit_canonici(valore: f64) -> u64 {
    if valore.is_nan() {
        f64::NAN.to_bits()
    } else {
        valore.to_bits()
    }
}

impl<'a> ConfrontoDiff<'a> {
    fn new(left: &'a ArrayRef, right: &'a ArrayRef) -> Self {
        if left.data_type() != right.data_type() {
            return Self::Testo;
        }
        let (sinistra, destra) = (left.as_any(), right.as_any());
        if let (Some(a), Some(b)) = (
            sinistra.downcast_ref::<Float64Array>(),
            destra.downcast_ref::<Float64Array>(),
        ) {
            return Self::Float64(a, b);
        }
        if let (Some(a), Some(b)) = (
            sinistra.downcast_ref::<Int64Array>(),
            destra.downcast_ref::<Int64Array>(),
        ) {
            return Self::Int64(a, b);
        }
        if let (Some(a), Some(b)) = (
            sinistra.downcast_ref::<UInt64Array>(),
            destra.downcast_ref::<UInt64Array>(),
        ) {
            return Self::UInt64(a, b);
        }
        if let (Some(a), Some(b)) = (
            sinistra.downcast_ref::<StringArray>(),
            destra.downcast_ref::<StringArray>(),
        ) {
            return Self::Utf8(a, b);
        }
        if let (Some(a), Some(b)) = (
            sinistra.downcast_ref::<BooleanArray>(),
            destra.downcast_ref::<BooleanArray>(),
        ) {
            return Self::Boolean(a, b);
        }
        Self::Testo
    }

    /// `Some(true)` se le celle sono diverse, `None` per le coppie da
    /// confrontare sul testo.
    fn diverse(&self, old_row: usize, new_row: usize) -> Option<bool> {
        let (o, n) = (old_row, new_row);
        Some(match self {
            Self::Float64(a, b) => celle_diverse(a.is_null(o), b.is_null(n), || {
                bit_canonici(a.value(o)) != bit_canonici(b.value(n))
            }),
            Self::Int64(a, b) => {
                celle_diverse(a.is_null(o), b.is_null(n), || a.value(o) != b.value(n))
            }
            Self::UInt64(a, b) => {
                celle_diverse(a.is_null(o), b.is_null(n), || a.value(o) != b.value(n))
            }
            Self::Utf8(a, b) => {
                celle_diverse(a.is_null(o), b.is_null(n), || a.value(o) != b.value(n))
            }
            Self::Boolean(a, b) => {
                celle_diverse(a.is_null(o), b.is_null(n), || a.value(o) != b.value(n))
            }
            Self::Testo => return None,
        })
    }
}

/// Null uguale solo a null; fra due valori decide `valori_diversi`.
fn celle_diverse(
    nulla_prima: bool,
    nulla_dopo: bool,
    valori_diversi: impl FnOnce() -> bool,
) -> bool {
    match (nulla_prima, nulla_dopo) {
        (true, true) => false,
        (false, false) => valori_diversi(),
        _ => true,
    }
}

/// Chiave composta in forma testuale: e' l'oracolo dei test di equivalenza
/// di `table_diff` e `pivot`, e non e' il percorso che quei due usano.
#[deny(clippy::disallowed_methods)]
#[cfg(test)]
fn composite_key(batch: &RecordBatch, indices: &[usize], row: usize) -> Result<String> {
    let mut key = String::new();
    for index in indices {
        plenora_core::avanzamento::checkpoint(1)?;
        key.push_str(batch.column(*index).data_type().to_string().as_str());
        key.push('\u{1e}');
        match crate::scalar_key_string(batch.column(*index).as_ref(), row)? {
            Some(value) => {
                key.push('1');
                key.push_str(&value.len().to_string());
                key.push(':');
                key.push_str(&value);
            }
            None => key.push('0'),
        }
        key.push('\u{1f}');
    }
    Ok(key)
}

fn diff_values(left: &ArrayRef, right: &ArrayRef, rows: &[DiffRow]) -> Result<ArrayRef> {
    if left.data_type() != right.data_type() {
        return Err(PlenoraError::Schema(format!(
            "table_diff richiede tipi Arrow identici, trovati {} e {}",
            plenora_core::tipo_arrow::descrivi_tipo(left.data_type()),
            plenora_core::tipo_arrow::descrivi_tipo(right.data_type())
        )));
    }
    let combined = plenora_core::arrow::select::concat::concat(&[left.as_ref(), right.as_ref()])?;
    let indices = plenora_core::avanzamento::con_iter(rows.iter(), |visite_controllate| {
        visite_controllate
            .map(|row| {
                let index = if let Some(new_row) = row.new_row {
                    left.len().saturating_add(new_row)
                } else {
                    row.old_row.ok_or_else(|| {
                        PlenoraError::InvalidPlan("riga table_diff senza sorgente".into())
                    })?
                };
                u32::try_from(index)
                    .map(Some)
                    .map_err(|_| PlenoraError::ResourceLimit("indice table_diff oltre u32".into()))
            })
            .collect::<Result<Vec<_>>>()
    })??;
    Ok(plenora_core::arrow::select::take::take(
        combined.as_ref(),
        &UInt32Array::from(indices),
        None,
    )?)
}

crate::kernel_verificato! {
/// `table.table_diff`: confronto tra una versione vecchia (`left`) e una
/// nuova (`right`) allineate sulle chiavi: stati
/// ADDED/DELETED/MODIFIED/UNCHANGED.
///
/// Le colonne confrontate sono `compare_columns` o, se vuota, le colonne
/// sinistre non chiave presenti anche a destra. Output: colonne chiave e
/// confrontate (valori della destra, della sinistra per `DELETED`), piu'
/// `_diff_status`, `_diff_columns`, `_diff_old_values`. Righe: prima le
/// chiavi della sinistra nel suo ordine, poi quelle solo a destra. Un null
/// di chiave e' uguale a un null.
///
/// # Errors
///
/// - `InvalidPlan`: chiavi vuote o cardinalita' diversa tra i due lati,
///   chiavi duplicate in uno dei due input;
/// - `ResourceLimit`: righe o colonne di output oltre `max_rows` o
///   `max_columns`, indice oltre `u32`;
/// - `Schema`: colonna chiave o di confronto assente, tipi Arrow non
///   identici tra i due lati su una stessa colonna, una cella che non si
///   converte in testo, metadati di schema in conflitto fra i due lati.
#[allow(clippy::too_many_lines)] // Le fasi del diff restano vicine per essere verificabili.
pub fn table_diff, table_diff_verificato(
    left: &RecordBatch,
    right: &RecordBatch,
    config: &TableDiff,
    limits: &Limits,
) -> Result<RecordBatch>; [left, right] guardie {
    crate::require_geometry_support(&left.schema())?;
    crate::require_geometry_support(&right.schema())?;
    if config.left_keys.is_empty() || config.left_keys.len() != config.right_keys.len() {
        return Err(PlenoraError::InvalidPlan(
            "chiavi table_diff non valide".into(),
        ));
    }
} {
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
    let compare = if config.compare_columns.is_empty() {
        plenora_core::avanzamento::con_iter(left.schema().fields().iter(), |visite_controllate| {
            visite_controllate
                .map(|field| field.name().clone())
                .filter(|name| {
                    !config.left_keys.contains(name) && right.schema().index_of(name).is_ok()
                })
                .collect::<Vec<_>>()
        })?
    } else {
        config.compare_columns.clone()
    };
    config.verifica_separatore()?;
    let left_compare =
        plenora_core::avanzamento::con_iter(compare.iter(), |visite_controllate| {
            visite_controllate
                .map(|name| column_index(left, name))
                .collect::<Result<Vec<_>>>()
        })??;
    let right_compare =
        plenora_core::avanzamento::con_iter(compare.iter(), |visite_controllate| {
            visite_controllate
                .map(|name| column_index(right, name))
                .collect::<Result<Vec<_>>>()
        })??;
    for (a, b) in left_keys
        .iter()
        .zip(&right_keys)
        .chain(left_compare.iter().zip(&right_compare))
    {
        plenora_core::avanzamento::checkpoint(1)?;
        let left_schema = left.schema();
        let right_schema = right.schema();
        let a = left_schema.field(*a);
        let b = right_schema.field(*b);
        plenora_core::contract::arrow_metadata::require_geometry_compatibility(
            a,
            &[],
            b,
            &[],
            plenora_core::contract::arrow_metadata::GeometryComparison::Declaration,
        )?;
        crate::validate_text_convertible(a.data_type(), a.name())?;
        crate::validate_text_convertible(b.data_type(), b.name())?;
    }
    // Chiavi binarie (`BinaryKeyEncoder`, stessa identita' dei byte di
    // `composite_key`) codificate una volta per riga in un'arena sola
    // (`diff_abbinamenti`); valori confrontati sul tipo nativo quando i due
    // lati lo condividono (`ConfrontoDiff`), altrimenti sul testo di
    // `TextColumn`, senza `scalar_as_string` per cella.
    // Stesso ordine righe in output (sorgente sinistra, poi righe solo a
    // destra), stessi errori.
    //
    // La chiave testuale porta il tipo Arrow di ogni colonna: chiavi di
    // colonne con tipi di nome diverso non coincidono mai, anche a parita'
    // di valore. La codifica binaria non porta il tipo (un Int64 e un UInt64
    // di pari valore hanno gli stessi byte), quindi il confronto fra i lati
    // e' ammesso solo se i nomi dei tipi coincidono colonna per colonna;
    // altrimenti nessuna chiave combacia, come nel percorso testuale (e
    // l'uscita fallisce poi in `diff_values`, che vuole tipi identici;
    // l'analisi rifiuta prima le coppie di chiavi di tipi diversi).
    let confrontabili =
        plenora_core::avanzamento::con_iter(left_keys.iter(), |visite_controllate| {
            visite_controllate
                .zip(&right_keys)
                .all(|(left_index, right_index)| {
                    left.column(*left_index).data_type().to_string()
                        == right.column(*right_index).data_type().to_string()
                })
        })?;
    let left_text_values =
        plenora_core::avanzamento::con_iter(left_compare.iter(), |visite_controllate| {
            visite_controllate
                .map(|index| diff_text_values(left, *index, limits))
                .collect::<Result<Vec<_>>>()
        })??;
    let right_text_values =
        plenora_core::avanzamento::con_iter(right_compare.iter(), |visite_controllate| {
            visite_controllate
                .map(|index| diff_text_values(right, *index, limits))
                .collect::<Result<Vec<_>>>()
        })??;
    let left_text_columns =
        plenora_core::avanzamento::con_iter(left_text_values.iter(), |visite_controllate| {
            visite_controllate.map(TextColumn::new).collect::<Vec<_>>()
        })?;
    let right_text_columns =
        plenora_core::avanzamento::con_iter(right_text_values.iter(), |visite_controllate| {
            visite_controllate.map(TextColumn::new).collect::<Vec<_>>()
        })?;
    let confronti =
        plenora_core::avanzamento::con_iter(left_compare.iter(), |visite_controllate| {
            visite_controllate
                .zip(&right_compare)
                .map(|(left_index, right_index)| {
                    ConfrontoDiff::new(left.column(*left_index), right.column(*right_index))
                })
                .collect::<Vec<_>>()
        })?;
    let (abbinate, solo_destra) =
        diff_abbinamenti(left, &left_keys, right, &right_keys, confrontabili)?;
    // Ordine delle sorgenti: prima le righe vecchie, poi quelle solo nuove.
    // Ordinare la chiave codificata metterebbe i null in testa e
    // riordinerebbe dati altrimenti stabili.
    let matched = abbinate
        .into_iter()
        .enumerate()
        .map(|(row, new_row)| (Some(row), new_row))
        .chain(solo_destra.into_iter().map(|row| (None, Some(row))));
    // Stato, colonne cambiate e valori precedenti vanno direttamente nei
    // buffer di output: nessuna `String` per riga cambiata.
    let mut rows = Vec::new();
    let mut stati = StringBuilder::new();
    let mut colonne_cambiate = StringBuilder::new();
    let mut valori_precedenti = StringBuilder::new();
    let mut nomi = String::new();
    let mut vecchi = String::new();
    let mut before = String::new();
    let mut after = String::new();
    for (old_row, new_row) in matched {
        plenora_core::avanzamento::checkpoint(1)?;
        let (status, cambiata) = match (old_row, new_row) {
            (None, Some(_)) => ("ADDED", false),
            (Some(_), None) => ("DELETED", false),
            (Some(old_row), Some(new_row)) => {
                nomi.clear();
                vecchi.clear();
                let mut cambiate = 0_usize;
                for (((name, left_column), right_column), confronto) in compare
                    .iter()
                    .zip(&left_text_columns)
                    .zip(&right_text_columns)
                    .zip(&confronti)
                {
                    plenora_core::avanzamento::checkpoint(1)?;
                    before.clear();
                    let diversa = if let Some(diversa) = confronto.diverse(old_row, new_row) {
                        if diversa {
                            left_column.write_value(old_row, &mut before)?;
                        }
                        diversa
                    } else {
                        after.clear();
                        let has_before = left_column.write_value(old_row, &mut before)?;
                        let has_after = right_column.write_value(new_row, &mut after)?;
                        has_before != has_after || (has_before && before != after)
                    };
                    if diversa {
                        if cambiate > 0 {
                            nomi.push_str(config.separatore());
                            vecchi.push_str(config.separatore());
                        }
                        nomi.push_str(name);
                        vecchi.push_str(&before);
                        cambiate += 1;
                    }
                }
                // Le due celle uniscono una voce per colonna cambiata.
                crate::verifica_testo_prodotto("table_diff", nomi.len(), limits)?;
                crate::verifica_testo_prodotto("table_diff", vecchi.len(), limits)?;
                if cambiate == 0 {
                    ("UNCHANGED", false)
                } else {
                    ("MODIFIED", true)
                }
            }
            (None, None) => {
                // `matched` e' costruito solo con una sorgente `Some` a
                // sinistra o a destra: la coppia (None, None) non e'
                // producibile; invariante interna, errore esplicito invece
                // di un panico.
                return Err(PlenoraError::Internal(
                    "table_diff: riga senza sorgente in nessuno dei due batch".into(),
                ));
            }
        };
        if status != "UNCHANGED" || config.include_unchanged == IncludeUnchanged::Yes {
            rows.push(DiffRow { old_row, new_row });
            stati.append_value(status);
            if cambiata {
                colonne_cambiate.append_value(&nomi);
                valori_precedenti.append_value(&vecchi);
            } else {
                colonne_cambiate.append_null();
                valori_precedenti.append_null();
            }
        }
    }
    if rows.len() > limits.max_rows {
        return Err(PlenoraError::ResourceLimit(
            "table_diff supera max_rows".into(),
        ));
    }
    let output_count = config
        .right_keys
        .len()
        .saturating_add(compare.len())
        .saturating_add(3);
    if output_count > limits.max_columns {
        return Err(PlenoraError::ResourceLimit(
            "table_diff supera max_columns".into(),
        ));
    }
    let mut fields = Vec::new();
    let mut columns: Vec<Arc<dyn plenora_core::arrow::array::Array>> = Vec::new();
    for (position, name) in config.left_keys.iter().enumerate() {
        plenora_core::avanzamento::checkpoint(1)?;
        let left_column = left.column(left_keys[position]);
        let right_column = right.column(right_keys[position]);
        // Colonne derivate (valori dei due lati): nessun metadato di campo
        // ereditato, come dichiara l'analisi.
        fields.push(Field::new(
            name,
            left.schema().field(left_keys[position]).data_type().clone(),
            true,
        ));
        columns.push(diff_values(left_column, right_column, &rows)?);
    }
    for (position, name) in compare.iter().enumerate() {
        plenora_core::avanzamento::checkpoint(1)?;
        let left_column = left.column(left_compare[position]);
        let right_column = right.column(right_compare[position]);
        fields.push(Field::new(
            name,
            right
                .schema()
                .field(right_compare[position])
                .data_type()
                .clone(),
            true,
        ));
        columns.push(diff_values(left_column, right_column, &rows)?);
    }
    for (name, nullable, mut builder) in [
        ("_diff_status", false, stati),
        ("_diff_columns", true, colonne_cambiate),
        ("_diff_old_values", true, valori_precedenti),
    ] {
        plenora_core::avanzamento::checkpoint(1)?;
        fields.push(Field::new(name, DataType::Utf8, nullable));
        columns.push(Arc::new(builder.finish()));
    }
    let mut mapping = Vec::new();
    for (out, (l, r)) in left_keys
        .iter()
        .zip(&right_keys)
        .chain(left_compare.iter().zip(&right_compare))
        .enumerate()
    {
        plenora_core::avanzamento::checkpoint(1)?;
        let md = plenora_core::contract::arrow_metadata::merged_geometry_metadata(
            &[left.schema().field(*l), right.schema().field(*r)],
            &[],
        )?;
        fields[out] = fields[out].clone().with_metadata(md);
        mapping.extend([(0, *l, out), (1, *r, out)]);
    }
    let metadata = crate::metadata_schema_input("table_diff", &[&left.schema(), &right.schema()])?;
    let schema = crate::geometry_provenance::compose(
        &[&left.schema(), &right.schema()],
        fields,
        &mapping,
        true,
        metadata,
    )?;
    Ok(RecordBatch::try_new(Arc::new(schema), columns)?)

}
}

#[deny(clippy::disallowed_methods)]
#[cfg(test)]
mod tests {
    // -------------------------------------------------------------------
    // Test-oracolo del fast path di `melt`/`pivot`: l'output dev'essere
    // byte-identico a quello delle implementazioni di riferimento qui
    // sotto, che non passano dal percorso ottimizzato.
    // -------------------------------------------------------------------

    use super::*;
    use crate::test_support::{assert_batches_identical, batch_from_fields as batch_of};
    // L'oracolo qui sotto usa `scalar_as_f64_rounded` direttamente; la
    // produzione ci arriva tramite `Float64Source`.
    use crate::scalar_as_f64_rounded;
    use std::collections::BTreeSet;

    use plenora_core::arrow::array::Date32Array;

    /// Oracolo indipendente di `melt`: stesso contratto, percorso diverso.
    fn melt_reference(batch: &RecordBatch, config: &Melt, limits: &Limits) -> Result<RecordBatch> {
        let id_indices = config
            .id_columns
            .iter()
            .map(|name| column_index(batch, name))
            .collect::<Result<Vec<_>>>()?;
        let value_indices = if config.value_columns.is_empty() {
            (0..batch.num_columns())
                .filter(|index| !id_indices.contains(index))
                .collect::<Vec<_>>()
        } else {
            config
                .value_columns
                .iter()
                .map(|name| column_index(batch, name))
                .collect::<Result<Vec<_>>>()?
        };
        if value_indices.is_empty() {
            return Err(PlenoraError::InvalidPlan("melt senza value_columns".into()));
        }
        let output_rows = batch
            .num_rows()
            .checked_mul(value_indices.len())
            .ok_or_else(|| PlenoraError::ResourceLimit("overflow righe melt".into()))?;
        if output_rows > limits.max_rows {
            return Err(PlenoraError::ResourceLimit("melt supera max_rows".into()));
        }
        let row_indices = value_indices
            .iter()
            .flat_map(|_| 0..batch.num_rows())
            .collect::<Vec<_>>();
        let repeated = select_rows(batch, &row_indices)?;
        let mut fields = id_indices
            .iter()
            .map(|index| repeated.schema().field(*index).as_ref().clone())
            .collect::<Vec<_>>();
        let mut columns = id_indices
            .iter()
            .map(|index| repeated.column(*index).clone())
            .collect::<Vec<_>>();
        // Stessa funzione del kernel, non una copia: quando l'oracolo replica
        // l'algoritmo, replica anche i suoi difetti — e la parita' concorda
        // su un risultato sbagliato. La correttezza dei nomi la verificano
        // asserzioni MANUALI, non questa parita'.
        let schema_ingresso = batch.schema();
        let [var_name, value_name] = super::resolve_melt_names(
            schema_ingresso
                .fields()
                .iter()
                .map(|campo| campo.name().as_str()),
            config,
        )?;
        fields.push(Field::new(&var_name, DataType::Utf8, false));
        let variables = value_indices
            .iter()
            .flat_map(|index| {
                std::iter::repeat_n(
                    batch.schema().field(*index).name().clone(),
                    batch.num_rows(),
                )
            })
            .collect::<Vec<_>>();
        columns.push(Arc::new(StringArray::from(variables)));
        let value_type = batch.column(value_indices[0]).data_type().clone();
        let homogeneous = value_indices
            .iter()
            .all(|index| batch.column(*index).data_type() == &value_type);
        if homogeneous {
            let arrays = value_indices
                .iter()
                .map(|index| batch.column(*index).as_ref())
                .collect::<Vec<_>>();
            fields.push(Field::new(&value_name, value_type, true));
            columns.push(plenora_core::arrow::select::concat::concat(&arrays)?);
        } else if matches!(
            super::politica_tipi(config.type_policy),
            HeterogeneousTypePolicy::String
        ) {
            let mut values = Vec::with_capacity(output_rows);
            for index in value_indices {
                for row in 0..batch.num_rows() {
                    let value = scalar_as_string(batch.column(index).as_ref(), row)?;
                    if value
                        .as_ref()
                        .is_some_and(|value| value.len() > limits.max_string_bytes)
                    {
                        return Err(PlenoraError::ResourceLimit(
                            "melt: valore testuale oltre max_string_bytes".into(),
                        ));
                    }
                    values.push(value);
                }
            }
            fields.push(Field::new(&value_name, DataType::Utf8, true));
            columns.push(Arc::new(StringArray::from(values)));
        } else {
            return Err(PlenoraError::InvalidPlan(
                "melt: value_columns eterogenee; impostare type_policy='string' per la conversione esplicita".into(),
            ));
        }
        Ok(RecordBatch::try_new(
            Arc::new(Schema::new(fields)),
            columns,
        )?)
    }

    /// Oracolo indipendente di `pivot_column`.
    // Oracolo: dispatcher esaustivo per funzione di aggregazione, specchio del
    // percorso veloce; la lunghezza e' nei casi, non nella logica.
    #[allow(clippy::too_many_lines)]
    fn pivot_column_reference(
        batch: &RecordBatch,
        index: usize,
        groups: &[Option<&Vec<usize>>],
        function: &PivotAgg,
    ) -> Result<(DataType, ArrayRef)> {
        let source = batch.column(index);
        Ok(match function {
            PivotAgg::First | PivotAgg::Last => {
                let indices = groups
                    .iter()
                    .map(|rows| {
                        rows.and_then(|rows| {
                            if matches!(function, PivotAgg::First) {
                                rows.first()
                            } else {
                                rows.last()
                            }
                        })
                        .copied()
                        .map(u32::try_from)
                        .transpose()
                        .map_err(|_| PlenoraError::ResourceLimit("indice pivot oltre u32".into()))
                    })
                    .collect::<Result<Vec<_>>>()?;
                (
                    source.data_type().clone(),
                    plenora_core::arrow::select::take::take(
                        source.as_ref(),
                        &UInt32Array::from(indices),
                        None,
                    )?,
                )
            }
            PivotAgg::Count => {
                // Null logici da Arrow (`logical_nulls`), non dal helper del
                // kernel: il riferimento non condivide la regola che verifica.
                let nulli = source.logical_nulls();
                let e_nullo = |row: usize| nulli.as_ref().is_some_and(|nulli| nulli.is_null(row));
                let values = groups
                    .iter()
                    .map(|rows| {
                        rows.map(|rows| {
                            i64::try_from(rows.iter().filter(|row| !e_nullo(**row)).count())
                                .map_err(|_| {
                                    PlenoraError::ResourceLimit("conteggio pivot oltre i64".into())
                                })
                        })
                        .transpose()
                    })
                    .collect::<Result<Vec<_>>>()?;
                (DataType::Int64, Arc::new(Int64Array::from(values)))
            }
            PivotAgg::Concat => {
                let values = groups
                    .iter()
                    .map(|rows| {
                        rows.map(|rows| {
                            rows.iter()
                                .filter_map(|row| {
                                    scalar_as_string(source.as_ref(), *row).transpose()
                                })
                                .collect::<Result<Vec<_>>>()
                                .map(|values| values.join(","))
                        })
                        .transpose()
                    })
                    .collect::<Result<Vec<_>>>()?;
                (DataType::Utf8, Arc::new(StringArray::from(values)))
            }
            PivotAgg::Min | PivotAgg::Max
                if crate::float64_source::estremo_esatto(source.data_type()) =>
            {
                // Estremo esatto con il comparatore del sort, a pari valore
                // la prima riga, nel tipo d'ingresso.
                let indices = groups
                    .iter()
                    .map(|rows| {
                        let Some(rows) = rows else { return Ok(None) };
                        let mut scelta: Option<usize> = None;
                        for row in rows.iter().filter(|row| !source.is_null(**row)) {
                            let meglio = match scelta {
                                None => true,
                                Some(corrente) => {
                                    let ordine = crate::aggregation::compare_cells_typed(
                                        source, *row, source, corrente,
                                    )?;
                                    if matches!(function, PivotAgg::Max) {
                                        ordine == std::cmp::Ordering::Greater
                                    } else {
                                        ordine == std::cmp::Ordering::Less
                                    }
                                }
                            };
                            if meglio {
                                scelta = Some(*row);
                            }
                        }
                        Ok(scelta.map(|row| u32::try_from(row).expect("indice in u32")))
                    })
                    .collect::<Result<Vec<_>>>()?;
                (
                    source.data_type().clone(),
                    plenora_core::arrow::select::take::take(
                        source.as_ref(),
                        &UInt32Array::from(indices),
                        None,
                    )?,
                )
            }
            PivotAgg::Sum | PivotAgg::Mean
                if crate::float64_source::dominio_intero(source.data_type()) =>
            {
                // Somma esatta in i128 dei valori esatti di
                // `scalar_as_numero`; la media dalla somma esatta.
                let somme = groups
                    .iter()
                    .map(|rows| {
                        let Some(rows) = rows else { return Ok(None) };
                        let mut valori = Vec::new();
                        for row in *rows {
                            match crate::scalar_as_numero(source.as_ref(), *row)? {
                                Some((_, crate::NumericBound::I64(intero))) => {
                                    valori.push(i128::from(intero));
                                }
                                Some((_, crate::NumericBound::U64(intero))) => {
                                    valori.push(i128::from(intero));
                                }
                                Some(_) => panic!("valore non intero nel dominio intero"),
                                None => {}
                            }
                        }
                        Ok((!valori.is_empty())
                            .then(|| (valori.iter().sum::<i128>(), valori.len())))
                    })
                    .collect::<Result<Vec<_>>>()?;
                if matches!(function, PivotAgg::Sum) {
                    let values = somme
                        .iter()
                        .map(|somma| {
                            somma
                                .map(|(somma, _)| {
                                    i64::try_from(somma).map_err(|_| {
                                        PlenoraError::DataMapping(
                                            "somma intera oltre la gamma di Int64".into(),
                                        )
                                    })
                                })
                                .transpose()
                        })
                        .collect::<Result<Vec<_>>>()?;
                    (DataType::Int64, Arc::new(Int64Array::from(values)))
                } else {
                    #[allow(clippy::cast_precision_loss)]
                    let values = somme
                        .iter()
                        .map(|somma| somma.map(|(somma, valori)| somma as f64 / valori as f64))
                        .collect::<Vec<_>>();
                    (DataType::Float64, Arc::new(Float64Array::from(values)))
                }
            }
            PivotAgg::Sum | PivotAgg::Mean | PivotAgg::Min | PivotAgg::Max => {
                let values = groups
                    .iter()
                    .map(|rows| {
                        let Some(rows) = rows else { return Ok(None) };
                        let values = rows
                            .iter()
                            .filter_map(|row| {
                                scalar_as_f64_rounded(source.as_ref(), *row).transpose()
                            })
                            .collect::<Result<Vec<_>>>()?;
                        if values.is_empty() {
                            return Ok(None);
                        }
                        Ok(Some(match function {
                            PivotAgg::Sum => values.iter().sum(),
                            PivotAgg::Mean => {
                                values.iter().sum::<f64>()
                                    / values.len().to_f64().ok_or_else(|| {
                                        PlenoraError::ResourceLimit(
                                            "gruppo pivot non rappresentabile".into(),
                                        )
                                    })?
                            }
                            PivotAgg::Min => {
                                values.into_iter().reduce(f64::min).unwrap_or_default()
                            }
                            PivotAgg::Max => {
                                values.into_iter().reduce(f64::max).unwrap_or_default()
                            }
                            _ => unreachable!(),
                        }))
                    })
                    .collect::<Result<Vec<_>>>()?;
                (DataType::Float64, Arc::new(Float64Array::from(values)))
            }
        })
    }

    /// Oracolo indipendente di `pivot`: stesso contratto, percorso diverso.
    pub(super) fn pivot_reference(
        batch: &RecordBatch,
        config: &Pivot,
        limits: &Limits,
    ) -> Result<RecordBatch> {
        let index_names = config
            .index_col
            .split(',')
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .collect::<Vec<_>>();
        let index_indices = index_names
            .iter()
            .map(|name| column_index(batch, name))
            .collect::<Result<Vec<_>>>()?;
        let pivot_index = column_index(batch, &config.column)?;
        let value_index = column_index(batch, &config.value_col)?;
        config.verifica_mapping(batch.column(pivot_index).data_type(), limits.max_columns)?;
        let mut groups: BTreeMap<String, Vec<usize>> = BTreeMap::new();
        // Con il mapping, le sue chiavi tutte, presenti o no nei dati.
        let mut pivot_values: BTreeSet<String> = config.mapping.keys().cloned().collect();
        for row in 0..batch.num_rows() {
            let key = composite_key(batch, &index_indices, row)?;
            let Some(pivot) = scalar_as_string(batch.column(pivot_index).as_ref(), row)? else {
                continue;
            };
            if config.mapping.is_empty() || config.mapping.contains_key(&pivot) {
                pivot_values.insert(pivot.clone());
                groups
                    .entry(format!("{key}{}:{pivot}", pivot.len()))
                    .or_default()
                    .push(row);
            }
        }
        let mut index_rows: BTreeMap<String, usize> = BTreeMap::new();
        for row in 0..batch.num_rows() {
            let key = composite_key(batch, &index_indices, row)?;
            index_rows.entry(key).or_insert(row);
        }
        if index_rows.len() > limits.max_rows
            || index_indices.len().saturating_add(pivot_values.len()) > limits.max_columns
        {
            return Err(PlenoraError::ResourceLimit(
                "pivot supera i limiti di output".into(),
            ));
        }
        let representatives = index_rows.values().copied().collect::<Vec<_>>();
        let selected = select_rows(batch, &representatives)?;
        let mut fields = index_indices
            .iter()
            .map(|index| selected.schema().field(*index).as_ref().clone())
            .collect::<Vec<_>>();
        let mut columns = index_indices
            .iter()
            .map(|index| selected.column(*index).clone())
            .collect::<Vec<_>>();
        for pivot_value in pivot_values {
            let output = config
                .mapping
                .get(&pivot_value)
                .cloned()
                .unwrap_or_else(|| pivot_value.clone());
            validate_output_name(&output)?;
            if index_names.contains(&output.as_str()) {
                return Err(PlenoraError::InvalidPlan(
                    "pivot: colonna pivot con il nome di una colonna indice".into(),
                ));
            }
            let grouped_rows = index_rows
                .keys()
                .map(|key| groups.get(&format!("{key}{}:{pivot_value}", pivot_value.len())))
                .collect::<Vec<_>>();
            let (data_type, values) =
                pivot_column_reference(batch, value_index, &grouped_rows, &config.aggr_func)?;
            fields.push(Field::new(&output, data_type, true));
            columns.push(values);
        }
        Ok(RecordBatch::try_new(
            Arc::new(crate::geometry_provenance::unary(&batch.schema(), fields)?),
            columns,
        )?)
    }

    fn melt_config(
        id_columns: &[&str],
        value_columns: &[&str],
        type_policy: HeterogeneousTypePolicy,
    ) -> Melt {
        Melt {
            id_columns: id_columns.iter().map(|name| (*name).into()).collect(),
            value_columns: value_columns.iter().map(|name| (*name).into()).collect(),
            var_name: "variable".into(),
            value_name: "value".into(),
            // `reject` e' il default: assente, cosi' la regola su
            // `type_policy` scritta con colonne omogenee non tocca i casi.
            type_policy: match type_policy {
                HeterogeneousTypePolicy::Reject => None,
                HeterogeneousTypePolicy::String => Some(HeterogeneousTypePolicy::String),
            },
        }
    }

    fn pivot_config(index: &str, column: &str, value: &str, aggr_func: PivotAgg) -> Pivot {
        Pivot {
            index_col: index.into(),
            column: column.into(),
            value_col: value.into(),
            aggr_func,
            mapping: BTreeMap::new(),
        }
    }

    fn schema_names(batch: &RecordBatch) -> Vec<String> {
        batch
            .schema()
            .fields()
            .iter()
            .map(|field| field.name().clone())
            .collect()
    }

    #[test]
    fn melt_homogeneous_float64_oracle() {
        let batch = batch_of(
            vec![
                Field::new("id", DataType::Int64, false),
                Field::new("a", DataType::Float64, true),
                Field::new("b", DataType::Float64, true),
            ],
            vec![
                Arc::new(Int64Array::from(vec![1, 2, 3, 4])),
                Arc::new(Float64Array::from(vec![
                    Some(1.5),
                    None,
                    Some(f64::NAN),
                    Some(-0.0),
                ])),
                Arc::new(Float64Array::from(vec![
                    Some(-2.25),
                    Some(0.0),
                    None,
                    Some(f64::INFINITY),
                ])),
            ],
        );
        let config = melt_config(&["id"], &["a", "b"], HeterogeneousTypePolicy::Reject);
        let fast = melt(&batch, &config, &Limits::default()).expect("melt fast");
        let reference = melt_reference(&batch, &config, &Limits::default()).expect("melt ref");
        assert_batches_identical(&fast, &reference);
    }

    #[test]
    fn melt_default_value_columns_e_naming_collision_oracle() {
        // Quirk di naming: la colonna id si chiama gia' "value", quindi la
        // colonna valore di output diventa "value_1"; "variable" resta libero.
        let batch = batch_of(
            vec![
                Field::new("value", DataType::Int64, false),
                Field::new("x", DataType::Int64, true),
                Field::new("y", DataType::Int64, true),
            ],
            vec![
                Arc::new(Int64Array::from(vec![10, 20])),
                Arc::new(Int64Array::from(vec![Some(1), None])),
                Arc::new(Int64Array::from(vec![None, Some(2)])),
            ],
        );
        let config = melt_config(&["value"], &[], HeterogeneousTypePolicy::Reject);
        let fast = melt(&batch, &config, &Limits::default()).expect("melt fast");
        assert_eq!(
            schema_names(&fast),
            vec!["value", "variable", "value_1"],
            "quirk value->value_1"
        );
        let reference = melt_reference(&batch, &config, &Limits::default()).expect("melt ref");
        assert_batches_identical(&fast, &reference);

        // Collisione doppia: anche "variable" occupata -> "variable_1".
        let batch = batch_of(
            vec![
                Field::new("variable", DataType::Int64, false),
                Field::new("value", DataType::Int64, false),
                Field::new("x", DataType::Int64, true),
            ],
            vec![
                Arc::new(Int64Array::from(vec![1, 2])),
                Arc::new(Int64Array::from(vec![3, 4])),
                Arc::new(Int64Array::from(vec![Some(5), None])),
            ],
        );
        let config = melt_config(
            &["variable", "value"],
            &["x"],
            HeterogeneousTypePolicy::Reject,
        );
        let fast = melt(&batch, &config, &Limits::default()).expect("melt fast");
        assert_eq!(
            schema_names(&fast),
            vec!["variable", "value", "variable_1", "value_1"],
            "doppia collisione"
        );
        let reference = melt_reference(&batch, &config, &Limits::default()).expect("melt ref");
        assert_batches_identical(&fast, &reference);
    }

    #[test]
    fn melt_heterogeneous_string_policy_oracle() {
        let batch = batch_of(
            vec![
                Field::new("id", DataType::Int64, false),
                Field::new("n", DataType::Int64, true),
                Field::new("t", DataType::Utf8, true),
                Field::new("f", DataType::Float64, true),
                Field::new("b", DataType::Boolean, true),
            ],
            vec![
                Arc::new(Int64Array::from(vec![1, 2, 3])),
                Arc::new(Int64Array::from(vec![Some(-7), None, Some(42)])),
                Arc::new(StringArray::from(vec![Some("alfa"), Some(""), None])),
                Arc::new(Float64Array::from(vec![
                    Some(-0.0),
                    Some(f64::NAN),
                    Some(2.5e300),
                ])),
                Arc::new(BooleanArray::from(vec![Some(true), None, Some(false)])),
            ],
        );
        let config = melt_config(
            &["id"],
            &["n", "t", "f", "b"],
            HeterogeneousTypePolicy::String,
        );
        let fast = melt(&batch, &config, &Limits::default()).expect("melt fast");
        let reference = melt_reference(&batch, &config, &Limits::default()).expect("melt ref");
        assert_batches_identical(&fast, &reference);
    }

    #[test]
    fn melt_heterogeneous_generic_fallback_oracle() {
        // Date32 non ha fast path: ricade sul percorso scalare generico.
        let batch = batch_of(
            vec![
                Field::new("id", DataType::Int64, false),
                Field::new("d", DataType::Date32, true),
                Field::new("n", DataType::Int64, true),
            ],
            vec![
                Arc::new(Int64Array::from(vec![1, 2, 3])),
                Arc::new(Date32Array::from(vec![Some(0), None, Some(19_700)])),
                Arc::new(Int64Array::from(vec![Some(9), Some(-1), None])),
            ],
        );
        let config = melt_config(&["id"], &["d", "n"], HeterogeneousTypePolicy::String);
        let fast = melt(&batch, &config, &Limits::default()).expect("melt fast");
        let reference = melt_reference(&batch, &config, &Limits::default()).expect("melt ref");
        assert_batches_identical(&fast, &reference);
    }

    #[test]
    fn melt_errori_identici() {
        let batch = batch_of(
            vec![
                Field::new("id", DataType::Int64, false),
                Field::new("n", DataType::Int64, true),
                Field::new("t", DataType::Utf8, true),
            ],
            vec![
                Arc::new(Int64Array::from(vec![1])),
                Arc::new(Int64Array::from(vec![Some(7)])),
                Arc::new(StringArray::from(vec![Some("x")])),
            ],
        );
        // Eterogenee senza policy string: stesso errore.
        let config = melt_config(&["id"], &["n", "t"], HeterogeneousTypePolicy::Reject);
        let fast = melt(&batch, &config, &Limits::default());
        let reference = melt_reference(&batch, &config, &Limits::default());
        assert_eq!(
            format!("{:?}", fast.expect_err("fast deve fallire")),
            format!("{:?}", reference.expect_err("ref deve fallire"))
        );
        // max_string_bytes: stesso errore.
        let limits = Limits {
            max_string_bytes: 0,
            ..Limits::default()
        };
        let config = melt_config(&["id"], &["n", "t"], HeterogeneousTypePolicy::String);
        let fast = melt(&batch, &config, &limits);
        let reference = melt_reference(&batch, &config, &limits);
        assert_eq!(
            format!("{:?}", fast.expect_err("fast deve fallire")),
            format!("{:?}", reference.expect_err("ref deve fallire"))
        );
        // Batch senza colonne valore: stesso errore.
        let only_ids = batch_of(
            vec![Field::new("id", DataType::Int64, false)],
            vec![Arc::new(Int64Array::from(vec![1]))],
        );
        let config = melt_config(&["id"], &[], HeterogeneousTypePolicy::Reject);
        let fast = melt(&only_ids, &config, &Limits::default());
        let reference = melt_reference(&only_ids, &config, &Limits::default());
        assert_eq!(
            format!("{:?}", fast.expect_err("fast deve fallire")),
            format!("{:?}", reference.expect_err("ref deve fallire"))
        );
    }

    #[test]
    fn melt_input_vuoto_oracle() {
        let batch = batch_of(
            vec![
                Field::new("id", DataType::Int64, false),
                Field::new("a", DataType::Float64, true),
            ],
            vec![
                Arc::new(Int64Array::from(Vec::<i64>::new())),
                Arc::new(Float64Array::from(Vec::<Option<f64>>::new())),
            ],
        );
        let config = melt_config(&["id"], &["a"], HeterogeneousTypePolicy::Reject);
        let fast = melt(&batch, &config, &Limits::default()).expect("melt fast");
        let reference = melt_reference(&batch, &config, &Limits::default()).expect("melt ref");
        assert_batches_identical(&fast, &reference);
    }

    /// Fixture pivot: chiavi utf8 (con null), pivot utf8 (con null),
    /// valori float64 (con null, NaN, -0.0). Copre first/last/count/concat
    /// e tutte le riduzioni numeriche.
    fn pivot_fixture_utf8() -> RecordBatch {
        let keys: Vec<Option<&str>> = vec![
            Some("b"),
            Some("a"),
            None,
            Some("a"),
            Some("b"),
            None,
            Some("a"),
            Some("b"),
        ];
        let pivots: Vec<Option<&str>> = vec![
            Some("y"),
            Some("x"),
            Some("x"),
            Some("y"),
            Some("x"),
            None,
            Some("x"),
            Some("y"),
        ];
        let values: Vec<Option<f64>> = vec![
            Some(1.0),
            Some(-0.0),
            Some(10.0),
            Some(f64::NAN),
            Some(3.5),
            Some(20.0),
            None,
            Some(-7.25),
        ];
        batch_of(
            vec![
                Field::new("k", DataType::Utf8, true),
                Field::new("p", DataType::Utf8, true),
                Field::new("v", DataType::Float64, true),
            ],
            vec![
                Arc::new(StringArray::from(keys)),
                Arc::new(StringArray::from(pivots)),
                Arc::new(Float64Array::from(values)),
            ],
        )
    }

    #[test]
    fn pivot_tutte_le_aggr_oracle() {
        let batch = pivot_fixture_utf8();
        for function in [
            PivotAgg::First,
            PivotAgg::Last,
            PivotAgg::Min,
            PivotAgg::Max,
            PivotAgg::Sum,
            PivotAgg::Mean,
            PivotAgg::Count,
            PivotAgg::Concat,
        ] {
            let config = pivot_config("k", "p", "v", function.clone());
            let fast = pivot(&batch, &config, &Limits::default()).expect("pivot fast");
            let reference =
                pivot_reference(&batch, &config, &Limits::default()).expect("pivot ref");
            assert_batches_identical(&fast, &reference);
        }
    }

    #[test]
    fn pivot_valori_int64_e_testo_oracle() {
        let batch = batch_of(
            vec![
                Field::new("k", DataType::Int64, true),
                Field::new("p", DataType::Utf8, true),
                Field::new("n", DataType::Int64, true),
                Field::new("t", DataType::Utf8, true),
            ],
            vec![
                Arc::new(Int64Array::from(vec![
                    Some(2),
                    Some(1),
                    Some(2),
                    None,
                    Some(1),
                    Some(2),
                ])),
                Arc::new(StringArray::from(vec![
                    Some("u"),
                    Some("u"),
                    Some("v"),
                    Some("u"),
                    Some("v"),
                    Some("u"),
                ])),
                Arc::new(Int64Array::from(vec![
                    Some(5),
                    None,
                    Some(-3),
                    Some(100),
                    Some(8),
                    Some(2),
                ])),
                Arc::new(StringArray::from(vec![
                    Some("a"),
                    Some("b"),
                    None,
                    Some("z"),
                    Some("c"),
                    Some("d"),
                ])),
            ],
        );
        for (value, function) in [
            ("n", PivotAgg::Sum),
            ("n", PivotAgg::Mean),
            ("n", PivotAgg::Min),
            ("n", PivotAgg::Max),
            ("n", PivotAgg::Count),
            ("n", PivotAgg::First),
            ("n", PivotAgg::Last),
            ("n", PivotAgg::Concat),
            ("t", PivotAgg::Concat),
            ("t", PivotAgg::First),
            ("t", PivotAgg::Last),
        ] {
            let config = pivot_config("k", "p", value, function.clone());
            let fast = pivot(&batch, &config, &Limits::default()).expect("pivot fast");
            let reference =
                pivot_reference(&batch, &config, &Limits::default()).expect("pivot ref");
            assert_batches_identical(&fast, &reference);
        }
    }

    #[test]
    fn pivot_mapping_rinomina_e_filtra_oracle() {
        let batch = pivot_fixture_utf8();
        let mut mapping = BTreeMap::new();
        mapping.insert("x".to_owned(), "col_x".to_owned());
        // "y" escluso dal mapping -> non produce colonne.
        let config = Pivot {
            mapping,
            ..pivot_config("k", "p", "v", PivotAgg::Sum)
        };
        let fast = pivot(&batch, &config, &Limits::default()).expect("pivot fast");
        assert_eq!(
            schema_names(&fast),
            vec!["k", "col_x"],
            "mapping rinomina e filtra"
        );
        let reference = pivot_reference(&batch, &config, &Limits::default()).expect("pivot ref");
        assert_batches_identical(&fast, &reference);
    }

    /// Con il mapping lo schema e' il mapping: un valore mappato che i dati
    /// non contengono da' una colonna tutta null del tipo dell'aggregazione,
    /// al suo posto nell'ordine delle chiavi; le chiavi indice restano
    /// tutte, anche quelle con soli valori fuori dal mapping.
    #[test]
    fn pivot_mapping_valore_assente_colonna_nulla_oracle() {
        let batch = pivot_fixture_utf8();
        let mapping: BTreeMap<String, String> = [("z", "col_z"), ("x", "col_x"), ("w", "col_w")]
            .iter()
            .map(|(chiave, nome)| ((*chiave).to_owned(), (*nome).to_owned()))
            .collect();
        for (function, tipo) in [
            (PivotAgg::First, DataType::Float64),
            (PivotAgg::Last, DataType::Float64),
            (PivotAgg::Min, DataType::Float64),
            (PivotAgg::Max, DataType::Float64),
            (PivotAgg::Sum, DataType::Float64),
            (PivotAgg::Mean, DataType::Float64),
            (PivotAgg::Count, DataType::Int64),
            (PivotAgg::Concat, DataType::Utf8),
        ] {
            let config = Pivot {
                mapping: mapping.clone(),
                ..pivot_config("k", "p", "v", function)
            };
            let fast = pivot(&batch, &config, &Limits::default()).expect("pivot fast");
            assert_eq!(schema_names(&fast), vec!["k", "col_w", "col_x", "col_z"]);
            assert_eq!(fast.num_rows(), 3, "chiavi a, b e null");
            for assente in ["col_w", "col_z"] {
                let colonna = fast.column_by_name(assente).expect("colonna del mapping");
                assert_eq!(colonna.data_type(), &tipo);
                assert_eq!(colonna.null_count(), 3, "{assente} tutta null");
            }
            let reference =
                pivot_reference(&batch, &config, &Limits::default()).expect("pivot ref");
            assert_batches_identical(&fast, &reference);
        }
        // Solo "y" mappato: la chiave null ha solo "x" e un pivot null, e
        // resta con la cella null.
        let config = Pivot {
            mapping: std::iter::once(("y".to_owned(), "col_y".to_owned())).collect(),
            ..pivot_config("k", "p", "v", PivotAgg::Sum)
        };
        let fast = pivot(&batch, &config, &Limits::default()).expect("pivot fast");
        assert_eq!(fast.num_rows(), 3);
        assert_eq!(fast.column(1).null_count(), 1);
        let reference = pivot_reference(&batch, &config, &Limits::default()).expect("pivot ref");
        assert_batches_identical(&fast, &reference);
    }

    #[test]
    fn pivot_mapping_rifiuta_nomi_ripetuti_e_troppe_colonne() {
        let batch = pivot_fixture_utf8();
        let con = |voci: &[(&str, &str)]| Pivot {
            mapping: voci
                .iter()
                .map(|(chiave, nome)| ((*chiave).to_owned(), (*nome).to_owned()))
                .collect(),
            ..pivot_config("k", "p", "v", PivotAgg::Sum)
        };
        for config in [
            con(&[("x", "stesso"), ("y", "stesso")]),
            con(&[("x", "k")]),
            // Anche per un valore che i dati non contengono.
            con(&[("assente", "")]),
        ] {
            let errore = pivot(&batch, &config, &Limits::default()).expect_err("rifiuto");
            assert!(matches!(errore, PlenoraError::InvalidPlan(_)), "{errore}");
            assert_eq!(
                format!("{errore:?}"),
                format!(
                    "{:?}",
                    pivot_reference(&batch, &config, &Limits::default()).expect_err("rifiuto")
                )
            );
        }
        let limits = Limits {
            max_columns: 2,
            ..Limits::default()
        };
        let errore =
            pivot(&batch, &con(&[("x", "a"), ("assente", "b")]), &limits).expect_err("rifiuto");
        assert!(matches!(errore, PlenoraError::ResourceLimit(_)), "{errore}");
    }

    /// I metadati di schema dell'ingresso arrivano all'uscita.
    #[test]
    fn pivot_conserva_i_metadati_di_schema() {
        let batch = pivot_fixture_utf8();
        let metadati: HashMap<String, String> =
            std::iter::once(("chiave".to_owned(), "valore".to_owned())).collect();
        let batch = RecordBatch::try_new(
            Arc::new(Schema::new_with_metadata(
                batch.schema().fields().clone(),
                metadati.clone(),
            )),
            batch.columns().to_vec(),
        )
        .expect("batch con metadati");
        let config = pivot_config("k", "p", "v", PivotAgg::Sum);
        let fast = pivot(&batch, &config, &Limits::default()).expect("pivot fast");
        assert_eq!(fast.schema().metadata(), &metadati);
        let reference = pivot_reference(&batch, &config, &Limits::default()).expect("pivot ref");
        assert_batches_identical(&fast, &reference);
    }

    /// Una chiave del mapping che nessun valore puo' incontrare darebbe una
    /// colonna tutta null senza errore: si rifiuta. E nessuno schema esce
    /// con due colonne omonime (indice ripetuto, o valore pivot che si
    /// chiama come una colonna indice).
    #[test]
    fn pivot_rifiuta_chiavi_incerte_e_colonne_omonime() {
        let batch = batch_of(
            vec![
                Field::new("k", DataType::Utf8, true),
                Field::new("i", DataType::Int64, true),
                Field::new("f", DataType::Float64, true),
                Field::new("v", DataType::Float64, true),
            ],
            vec![
                Arc::new(StringArray::from(vec![Some("a"), Some("b")])),
                Arc::new(Int64Array::from(vec![Some(1), Some(-2)])),
                Arc::new(Float64Array::from(vec![Some(1.0), Some(2.5)])),
                Arc::new(Float64Array::from(vec![Some(3.0), Some(4.0)])),
            ],
        );
        let con = |pivot_col: &str, voci: &[(&str, &str)]| Pivot {
            mapping: voci
                .iter()
                .map(|(chiave, nome)| ((*chiave).to_owned(), (*nome).to_owned()))
                .collect(),
            ..pivot_config("k", pivot_col, "v", PivotAgg::Sum)
        };
        let rifiuto = |config: &Pivot, frammento: &str| {
            let errore = pivot(&batch, config, &Limits::default()).expect_err(frammento);
            assert!(
                matches!(&errore, PlenoraError::InvalidPlan(messaggio) if messaggio.contains(frammento)),
                "{errore}"
            );
            assert_eq!(
                format!("{errore:?}"),
                format!(
                    "{:?}",
                    pivot_reference(&batch, config, &Limits::default()).expect_err(frammento)
                )
            );
        };
        // Intero: "1" e "-2" sono canonici, "01", "+1" e "1.0" no.
        let intero = pivot(
            &batch,
            &con("i", &[("1", "uno"), ("-2", "meno_due")]),
            &Limits::default(),
        )
        .expect("chiavi canoniche");
        assert_eq!(intero.column(1).null_count(), 1);
        assert_eq!(intero.column(2).null_count(), 1);
        for chiave in ["01", "+1", "1.0", " 1", ""] {
            rifiuto(&con("i", &[(chiave, "x")]), "testo canonico");
        }
        // Float64: il testo di 1.0 e' "1", non prevedibile dalla chiave.
        rifiuto(&con("f", &[("1.0", "x")]), "non e' prevedibile");
        // Indice ripetuto, con e senza mapping.
        for config in [
            Pivot {
                index_col: "k,k".into(),
                ..pivot_config("k", "k", "v", PivotAgg::Sum)
            },
            Pivot {
                index_col: "k, k".into(),
                ..con("k", &[("a", "x")])
            },
        ] {
            rifiuto(&config, "colonna indice ripetuta");
        }
        // index_col senza colonne, con e senza mapping.
        for index_col in ["", " , "] {
            for config in [
                Pivot {
                    index_col: index_col.into(),
                    ..pivot_config("k", "k", "v", PivotAgg::Sum)
                },
                Pivot {
                    index_col: index_col.into(),
                    ..con("k", &[("a", "x")])
                },
            ] {
                rifiuto(&config, "index_col vuoto");
            }
        }
        // Senza mapping: il valore pivot "k" si chiamerebbe come l'indice.
        let omonimo = batch_of(
            vec![
                Field::new("k", DataType::Utf8, true),
                Field::new("p", DataType::Utf8, true),
                Field::new("v", DataType::Float64, true),
            ],
            vec![
                Arc::new(StringArray::from(vec![Some("a")])),
                Arc::new(StringArray::from(vec![Some("k")])),
                Arc::new(Float64Array::from(vec![Some(1.0)])),
            ],
        );
        let config = pivot_config("k", "p", "v", PivotAgg::Sum);
        let errore = pivot(&omonimo, &config, &Limits::default()).expect_err("omonimo");
        assert!(matches!(errore, PlenoraError::InvalidPlan(_)), "{errore}");
        assert_eq!(
            format!("{errore:?}"),
            format!(
                "{:?}",
                pivot_reference(&omonimo, &config, &Limits::default()).expect_err("omonimo")
            )
        );
    }

    #[test]
    fn pivot_multi_indice_e_float_keys_oracle() {
        // Indice composto + pivot float64: -0.0 e 0.0 restano chiavi
        // distinte ("-0" vs "0"), NaN e' una chiave ("NaN").
        let batch = batch_of(
            vec![
                Field::new("a", DataType::Int64, true),
                Field::new("b", DataType::Utf8, true),
                Field::new("p", DataType::Float64, true),
                Field::new("v", DataType::Float64, true),
            ],
            vec![
                Arc::new(Int64Array::from(vec![
                    Some(1),
                    Some(1),
                    None,
                    Some(1),
                    None,
                    Some(2),
                ])),
                Arc::new(StringArray::from(vec![
                    Some("s"),
                    Some("s"),
                    None,
                    Some("t"),
                    None,
                    Some("s"),
                ])),
                Arc::new(Float64Array::from(vec![
                    Some(-0.0),
                    Some(0.0),
                    Some(f64::NAN),
                    Some(-0.0),
                    Some(1.5),
                    Some(0.0),
                ])),
                Arc::new(Float64Array::from(vec![
                    Some(1.0),
                    Some(2.0),
                    Some(3.0),
                    Some(4.0),
                    Some(5.0),
                    None,
                ])),
            ],
        );
        for function in [
            PivotAgg::Sum,
            PivotAgg::First,
            PivotAgg::Count,
            PivotAgg::Concat,
        ] {
            let config = pivot_config("a, b", "p", "v", function.clone());
            let fast = pivot(&batch, &config, &Limits::default()).expect("pivot fast");
            let reference =
                pivot_reference(&batch, &config, &Limits::default()).expect("pivot ref");
            assert_batches_identical(&fast, &reference);
        }
    }

    #[test]
    fn pivot_tipici_generici_oracle() {
        // Date32 (indice e valore) e Boolean (pivot): fuori dai fast path
        // chiave/numerico, ricadono sul percorso scalare generico.
        let batch = batch_of(
            vec![
                Field::new("d", DataType::Date32, true),
                Field::new("p", DataType::Boolean, true),
                Field::new("v", DataType::Date32, true),
            ],
            vec![
                Arc::new(Date32Array::from(vec![
                    Some(0),
                    Some(1),
                    Some(0),
                    None,
                    Some(1),
                ])),
                Arc::new(BooleanArray::from(vec![
                    Some(true),
                    Some(false),
                    Some(true),
                    Some(true),
                    Some(true),
                ])),
                Arc::new(Date32Array::from(vec![
                    Some(10),
                    Some(20),
                    Some(30),
                    Some(40),
                    None,
                ])),
            ],
        );
        // La somma di date si rifiuta (`verifica_somma`), prima dei dati.
        assert!(matches!(
            pivot(
                &batch,
                &pivot_config("d", "p", "v", PivotAgg::Sum),
                &Limits::default()
            ),
            Err(PlenoraError::InvalidPlan(_))
        ));
        for function in [PivotAgg::Mean, PivotAgg::Count, PivotAgg::First] {
            let config = pivot_config("d", "p", "v", function.clone());
            let fast = pivot(&batch, &config, &Limits::default()).expect("pivot fast");
            let reference =
                pivot_reference(&batch, &config, &Limits::default()).expect("pivot ref");
            assert_batches_identical(&fast, &reference);
        }
    }

    #[test]
    fn pivot_molti_distinti_oracle() {
        // 500 chiavi x 30 pivot distinti, valori con null sparsi.
        let rows = 15_000;
        let keys = (0..rows)
            .map(|row| format!("k{:04}", row % 500))
            .collect::<Vec<_>>();
        let pivots = (0..rows)
            .map(|row| format!("p{:02}", (row / 500) % 30))
            .collect::<Vec<_>>();
        let values = (0..rows)
            .map(|row| {
                if row % 7 == 0 {
                    None
                } else {
                    #[allow(clippy::cast_precision_loss)]
                    Some(f64::from(row % 997) / 3.0)
                }
            })
            .collect::<Vec<_>>();
        let batch = batch_of(
            vec![
                Field::new("k", DataType::Utf8, false),
                Field::new("p", DataType::Utf8, false),
                Field::new("v", DataType::Float64, true),
            ],
            vec![
                Arc::new(StringArray::from(keys)),
                Arc::new(StringArray::from(pivots)),
                Arc::new(Float64Array::from(values)),
            ],
        );
        for function in [PivotAgg::Sum, PivotAgg::First, PivotAgg::Count] {
            let config = pivot_config("k", "p", "v", function.clone());
            let fast = pivot(&batch, &config, &Limits::default()).expect("pivot fast");
            let reference =
                pivot_reference(&batch, &config, &Limits::default()).expect("pivot ref");
            assert_batches_identical(&fast, &reference);
        }
    }

    #[test]
    fn pivot_un_pivot_solo_oracle() {
        // Estremo opposto: un solo valore pivot distinto su molte chiavi.
        let rows = 1_000;
        let keys = (0..rows).map(i64::from).collect::<Vec<_>>();
        let pivots = (0..rows).map(|_| "solo").collect::<Vec<_>>();
        let values = (0..rows)
            .map(|row| Some(i64::from(row % 50)))
            .collect::<Vec<_>>();
        let batch = batch_of(
            vec![
                Field::new("k", DataType::Int64, false),
                Field::new("p", DataType::Utf8, false),
                Field::new("v", DataType::Int64, true),
            ],
            vec![
                Arc::new(Int64Array::from(keys)),
                Arc::new(StringArray::from(pivots)),
                Arc::new(Int64Array::from(values)),
            ],
        );
        for function in [PivotAgg::Sum, PivotAgg::Last, PivotAgg::Concat] {
            let config = pivot_config("k", "p", "v", function.clone());
            let fast = pivot(&batch, &config, &Limits::default()).expect("pivot fast");
            let reference =
                pivot_reference(&batch, &config, &Limits::default()).expect("pivot ref");
            assert_batches_identical(&fast, &reference);
        }
    }

    #[test]
    fn pivot_input_vuoto_oracle() {
        let batch = batch_of(
            vec![
                Field::new("k", DataType::Utf8, true),
                Field::new("p", DataType::Utf8, true),
                Field::new("v", DataType::Float64, true),
            ],
            vec![
                Arc::new(StringArray::from(Vec::<Option<&str>>::new())),
                Arc::new(StringArray::from(Vec::<Option<&str>>::new())),
                Arc::new(Float64Array::from(Vec::<Option<f64>>::new())),
            ],
        );
        let config = pivot_config("k", "p", "v", PivotAgg::Sum);
        let fast = pivot(&batch, &config, &Limits::default()).expect("pivot fast");
        let reference = pivot_reference(&batch, &config, &Limits::default()).expect("pivot ref");
        assert_batches_identical(&fast, &reference);
    }

    #[test]
    fn pivot_errori_identici() {
        let batch = pivot_fixture_utf8();
        // Colonna inesistente: stesso errore.
        let config = pivot_config("k", "p", "manca", PivotAgg::Sum);
        let fast = pivot(&batch, &config, &Limits::default());
        let reference = pivot_reference(&batch, &config, &Limits::default());
        assert_eq!(
            format!("{:?}", fast.expect_err("fast deve fallire")),
            format!("{:?}", reference.expect_err("ref deve fallire"))
        );
        // Limiti di output: stesso errore.
        let limits = Limits {
            max_columns: 2,
            ..Limits::default()
        };
        let config = pivot_config("k", "p", "v", PivotAgg::Sum);
        let fast = pivot(&batch, &config, &limits);
        let reference = pivot_reference(&batch, &config, &limits);
        assert_eq!(
            format!("{:?}", fast.expect_err("fast deve fallire")),
            format!("{:?}", reference.expect_err("ref deve fallire"))
        );
    }

    // -------------------------------------------------------------------
    // Test-oracolo di `table_diff`: qui sotto un'implementazione di
    // riferimento indipendente, che non passa dal percorso ottimizzato e
    // costruisce le chiavi con `composite_key`.
    // -------------------------------------------------------------------

    /// La forma di riga dell'oracolo (`status: String`), usata da
    /// `diff_values_reference` e `table_diff_reference`.
    struct DiffRowRef {
        old_row: Option<usize>,
        new_row: Option<usize>,
        status: String,
        changed: Option<String>,
        old_values: Option<String>,
    }

    /// Implementazione indipendente di riferimento dello stesso contratto di
    /// `diff_values`. Non condivide il percorso ottimizzato, cosi' una
    /// deviazione del prodotto resta osservabile.
    fn diff_values_reference(
        left: &ArrayRef,
        right: &ArrayRef,
        rows: &[DiffRowRef],
    ) -> Result<ArrayRef> {
        if left.data_type() != right.data_type() {
            return Err(PlenoraError::Schema(format!(
                "table_diff richiede tipi Arrow identici, trovati {} e {}",
                left.data_type(),
                right.data_type()
            )));
        }
        let combined =
            plenora_core::arrow::select::concat::concat(&[left.as_ref(), right.as_ref()])?;
        let indices = rows
            .iter()
            .map(|row| {
                let index = if let Some(new_row) = row.new_row {
                    left.len().saturating_add(new_row)
                } else {
                    row.old_row.ok_or_else(|| {
                        PlenoraError::InvalidPlan("riga table_diff senza sorgente".into())
                    })?
                };
                u32::try_from(index)
                    .map(Some)
                    .map_err(|_| PlenoraError::ResourceLimit("indice table_diff oltre u32".into()))
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(plenora_core::arrow::select::take::take(
            combined.as_ref(),
            &UInt32Array::from(indices),
            None,
        )?)
    }

    /// Oracolo indipendente di `table_diff`: stesso contratto, percorso
    /// diverso.
    #[allow(clippy::too_many_lines)]
    #[expect(
        clippy::disallowed_methods,
        reason = "Oracolo nelle prove: selezione delle colonne confrontabili, non asserzione sul risultato del kernel."
    )]
    fn table_diff_reference(
        left: &RecordBatch,
        right: &RecordBatch,
        config: &TableDiff,
        limits: &Limits,
    ) -> Result<RecordBatch> {
        if config.left_keys.is_empty() || config.left_keys.len() != config.right_keys.len() {
            return Err(PlenoraError::InvalidPlan(
                "chiavi table_diff non valide".into(),
            ));
        }
        let left_keys = config
            .left_keys
            .iter()
            .map(|name| column_index(left, name))
            .collect::<Result<Vec<_>>>()?;
        let right_keys = config
            .right_keys
            .iter()
            .map(|name| column_index(right, name))
            .collect::<Result<Vec<_>>>()?;
        let compare = if config.compare_columns.is_empty() {
            left.schema()
                .fields()
                .iter()
                .map(|field| field.name().clone())
                .filter(|name| {
                    !config.left_keys.contains(name) && right.schema().index_of(name).is_ok()
                })
                .collect::<Vec<_>>()
        } else {
            config.compare_columns.clone()
        };
        config.verifica_separatore()?;
        let left_compare = compare
            .iter()
            .map(|name| column_index(left, name))
            .collect::<Result<Vec<_>>>()?;
        let right_compare = compare
            .iter()
            .map(|name| column_index(right, name))
            .collect::<Result<Vec<_>>>()?;
        let mut old = BTreeMap::new();
        let mut new = BTreeMap::new();
        for row in 0..left.num_rows() {
            let key = composite_key(left, &left_keys, row)?;
            if old.insert(key, row).is_some() {
                return Err(PlenoraError::InvalidPlan(
                    "chiavi duplicate nella tabella sinistra".into(),
                ));
            }
        }
        for row in 0..right.num_rows() {
            let key = composite_key(right, &right_keys, row)?;
            if new.insert(key, row).is_some() {
                return Err(PlenoraError::InvalidPlan(
                    "chiavi duplicate nella tabella destra".into(),
                ));
            }
        }
        // Ordine delle sorgenti: prima le righe vecchie, poi quelle solo
        // nuove. Ordinare la chiave codificata metterebbe i null in testa e
        // riordinerebbe dati altrimenti stabili.
        let mut all_keys = Vec::with_capacity(old.len().saturating_add(new.len()));
        for row in 0..left.num_rows() {
            all_keys.push(composite_key(left, &left_keys, row)?);
        }
        for row in 0..right.num_rows() {
            let key = composite_key(right, &right_keys, row)?;
            if !old.contains_key(&key) {
                all_keys.push(key);
            }
        }
        let mut rows = Vec::new();
        for key in all_keys {
            let old_row = old.get(&key).copied();
            let new_row = new.get(&key).copied();
            let (status, changed, old_values) = match (old_row, new_row) {
                (None, Some(_)) => ("ADDED".to_owned(), None, None),
                (Some(_), None) => ("DELETED".to_owned(), None, None),
                (Some(old_row), Some(new_row)) => {
                    let mut changed = Vec::new();
                    let mut old_values = Vec::new();
                    for ((name, left_index), right_index) in
                        compare.iter().zip(&left_compare).zip(&right_compare)
                    {
                        let before = scalar_as_string(left.column(*left_index).as_ref(), old_row)?;
                        let after = scalar_as_string(right.column(*right_index).as_ref(), new_row)?;
                        if before != after {
                            changed.push(name.clone());
                            old_values.push(before.unwrap_or_default());
                        }
                    }
                    if changed.is_empty() {
                        ("UNCHANGED".to_owned(), None, None)
                    } else {
                        (
                            "MODIFIED".to_owned(),
                            Some(changed.join(config.separatore())),
                            Some(old_values.join(config.separatore())),
                        )
                    }
                }
                (None, None) => unreachable!(),
            };
            if status != "UNCHANGED" || config.include_unchanged == IncludeUnchanged::Yes {
                rows.push(DiffRowRef {
                    old_row,
                    new_row,
                    status,
                    changed,
                    old_values,
                });
            }
        }
        if rows.len() > limits.max_rows {
            return Err(PlenoraError::ResourceLimit(
                "table_diff supera max_rows".into(),
            ));
        }
        let output_count = config
            .right_keys
            .len()
            .saturating_add(compare.len())
            .saturating_add(3);
        if output_count > limits.max_columns {
            return Err(PlenoraError::ResourceLimit(
                "table_diff supera max_columns".into(),
            ));
        }
        let mut fields = Vec::new();
        let mut columns: Vec<Arc<dyn plenora_core::arrow::array::Array>> = Vec::new();
        for (position, name) in config.left_keys.iter().enumerate() {
            let left_column = left.column(left_keys[position]);
            let right_column = right.column(right_keys[position]);
            fields.push(
                left.schema()
                    .field(left_keys[position])
                    .as_ref()
                    .clone()
                    .with_name(name)
                    .with_nullable(true),
            );
            columns.push(diff_values_reference(left_column, right_column, &rows)?);
        }
        for (position, name) in compare.iter().enumerate() {
            let left_column = left.column(left_compare[position]);
            let right_column = right.column(right_compare[position]);
            fields.push(
                right
                    .schema()
                    .field(right_compare[position])
                    .as_ref()
                    .clone()
                    .with_name(name)
                    .with_nullable(true),
            );
            columns.push(diff_values_reference(left_column, right_column, &rows)?);
        }
        for (name, selector) in [
            ("_diff_status", 0_usize),
            ("_diff_columns", 1),
            ("_diff_old_values", 2),
        ] {
            fields.push(Field::new(
                name,
                DataType::Utf8,
                selector == 1 || selector == 2,
            ));
            columns.push(Arc::new(StringArray::from(
                rows.iter()
                    .map(|row| match selector {
                        0 => Some(row.status.clone()),
                        1 => row.changed.clone(),
                        _ => row.old_values.clone(),
                    })
                    .collect::<Vec<_>>(),
            )));
        }
        Ok(RecordBatch::try_new(
            Arc::new(Schema::new(fields)),
            columns,
        )?)
    }

    /// Fixture diff: chiavi composite `id` int64 + `grp` utf8 nullable,
    /// colonne confrontate `num` float64 (con NaN, -0.0 e null) e `txt`.
    /// Stati coperti: UNCHANGED (anche NaN==NaN), MODIFIED (valore, null e
    /// -0.0 vs 0.0), DELETED, ADDED.
    // Fixture con molti stati espliciti riga per riga su due batch: lunga per
    // costruzione (dati di test, niente logica).
    #[allow(clippy::too_many_lines)]
    fn diff_fixtures() -> (RecordBatch, RecordBatch) {
        let left = batch_of(
            vec![
                Field::new("id", DataType::Int64, true),
                Field::new("grp", DataType::Utf8, true),
                Field::new("num", DataType::Float64, true),
                Field::new("txt", DataType::Utf8, true),
                Field::new("solo_sinistra", DataType::Int64, true),
            ],
            vec![
                Arc::new(Int64Array::from(vec![
                    Some(1),
                    Some(2),
                    Some(3),
                    Some(4),
                    Some(5),
                    Some(6),
                ])),
                Arc::new(StringArray::from(vec![
                    Some("a"),
                    Some("b"),
                    None,
                    Some("d"),
                    Some("e"),
                    Some("f"),
                ])),
                Arc::new(Float64Array::from(vec![
                    Some(1.5),
                    Some(f64::NAN),
                    Some(-0.0),
                    None,
                    Some(5.0),
                    Some(6.0),
                ])),
                Arc::new(StringArray::from(vec![
                    Some("uno"),
                    Some("due"),
                    Some("tre"),
                    Some("quattro"),
                    Some("cinque"),
                    Some("sei"),
                ])),
                Arc::new(Int64Array::from(vec![
                    Some(10),
                    Some(20),
                    Some(30),
                    Some(40),
                    Some(50),
                    Some(60),
                ])),
            ],
        );
        let right = batch_of(
            vec![
                Field::new("id", DataType::Int64, true),
                Field::new("grp", DataType::Utf8, true),
                Field::new("num", DataType::Float64, true),
                Field::new("txt", DataType::Utf8, true),
                Field::new("solo_destra", DataType::Utf8, true),
            ],
            vec![
                Arc::new(Int64Array::from(vec![
                    Some(1),
                    Some(2),
                    Some(3),
                    Some(4),
                    Some(7),
                    None,
                ])),
                Arc::new(StringArray::from(vec![
                    Some("a"),
                    Some("b"),
                    None,
                    Some("d"),
                    Some("g"),
                    None,
                ])),
                Arc::new(Float64Array::from(vec![
                    Some(1.5),
                    Some(f64::NAN),
                    Some(0.0),
                    Some(4.0),
                    Some(7.0),
                    None,
                ])),
                Arc::new(StringArray::from(vec![
                    Some("uno"),
                    Some("due"),
                    Some("tre"),
                    None,
                    Some("sette"),
                    Some("null-key"),
                ])),
                Arc::new(StringArray::from(vec![
                    Some("r1"),
                    Some("r2"),
                    Some("r3"),
                    Some("r4"),
                    Some("r7"),
                    Some("rn"),
                ])),
            ],
        );
        (left, right)
    }

    fn diff_config(include_unchanged: IncludeUnchanged) -> TableDiff {
        TableDiff {
            left_keys: vec!["id".into(), "grp".into()],
            right_keys: vec!["id".into(), "grp".into()],
            compare_columns: vec!["num".into(), "txt".into()],
            include_unchanged,
            separator: Some(", ".into()),
        }
    }

    #[test]
    fn table_diff_rifiuta_un_include_unchanged_sconosciuto() {
        // Un valore diverso da "yes"/"no" non deve ricadere in silenzio su
        // "no" (righe UNCHANGED tolte dall'output).
        for valore in ["si", "Yes", "true", "YES", ""] {
            let config = serde_json::json!({
                "left_keys": ["id"],
                "right_keys": ["id"],
                "include_unchanged": valore,
            });
            assert_eq!(
                (serde_json::from_value::<TableDiff>(config))
                    .expect_err("configurazione non valida")
                    .classify(),
                serde_json::error::Category::Data
            );
        }
        // Solo le due stringhe: niente forma a oggetto di serde, null,
        // numeri, booleani, liste.
        for valore in [
            serde_json::json!({"yes": null}),
            serde_json::json!({"no": null}),
            serde_json::json!(null),
            serde_json::json!(1),
            serde_json::json!(true),
            serde_json::json!(["yes"]),
        ] {
            let config = serde_json::json!({
                "left_keys": ["id"],
                "right_keys": ["id"],
                "include_unchanged": valore,
            });
            assert_eq!(
                (serde_json::from_value::<TableDiff>(config))
                    .expect_err("configurazione non valida")
                    .classify(),
                serde_json::error::Category::Data
            );
        }
        for (valore, atteso) in [("yes", IncludeUnchanged::Yes), ("no", IncludeUnchanged::No)] {
            let config = serde_json::json!({
                "left_keys": ["id"],
                "right_keys": ["id"],
                "include_unchanged": valore,
            });
            let decodificato = serde_json::from_value::<TableDiff>(config).expect(valore);
            assert_eq!(decodificato.include_unchanged, atteso);
        }
        // Assente: "no".
        let config = serde_json::json!({"left_keys": ["id"], "right_keys": ["id"]});
        assert_eq!(
            serde_json::from_value::<TableDiff>(config)
                .expect("default")
                .include_unchanged,
            IncludeUnchanged::No
        );
    }

    #[test]
    fn table_diff_stati_misti_oracle() {
        let (left, right) = diff_fixtures();
        for include_unchanged in [IncludeUnchanged::No, IncludeUnchanged::Yes] {
            let config = diff_config(include_unchanged);
            let fast = table_diff(&left, &right, &config, &Limits::default()).expect("fast");
            let reference =
                table_diff_reference(&left, &right, &config, &Limits::default()).expect("ref");
            assert_batches_identical(&fast, &reference);
        }
        // Verifica puntuale degli stati attesi (ordine: sinistra, poi
        // solo-destra): id 1 UNCHANGED, id 2 UNCHANGED (NaN==NaN),
        // id 3 MODIFIED (-0.0 vs 0.0), id 4 MODIFIED (null vs valore),
        // id 5 DELETED, id 6 DELETED, id 7 ADDED, chiave null ADDED.
        let config = diff_config(IncludeUnchanged::No);
        let fast = table_diff(&left, &right, &config, &Limits::default()).expect("fast");
        let status_column = fast
            .column(fast.schema().index_of("_diff_status").expect("status"))
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("status utf8");
        let states: Vec<&str> = (0..status_column.len())
            .map(|row| status_column.value(row))
            .collect();
        assert_eq!(
            states,
            vec!["MODIFIED", "MODIFIED", "DELETED", "DELETED", "ADDED", "ADDED"]
        );
    }

    #[test]
    fn table_diff_compare_default_oracle() {
        let (left, right) = diff_fixtures();
        // compare_columns vuoto: confronta tutte le colonne condivise non
        // chiave (num, txt); le colonne non condivise restano fuori.
        let config = TableDiff {
            compare_columns: Vec::new(),
            separator: Some(" | ".into()),
            ..diff_config(IncludeUnchanged::Yes)
        };
        let fast = table_diff(&left, &right, &config, &Limits::default()).expect("fast");
        let reference =
            table_diff_reference(&left, &right, &config, &Limits::default()).expect("ref");
        assert_batches_identical(&fast, &reference);
    }

    #[test]
    fn table_diff_input_vuoti_oracle() {
        let (left, right) = diff_fixtures();
        let empty_left = left.slice(0, 0);
        let empty_right = right.slice(0, 0);
        let config = diff_config(IncludeUnchanged::Yes);
        for (l, r) in [
            (&empty_left, &right),
            (&left, &empty_right),
            (&empty_left, &empty_right),
        ] {
            let fast = table_diff(l, r, &config, &Limits::default()).expect("fast");
            let reference = table_diff_reference(l, r, &config, &Limits::default()).expect("ref");
            assert_batches_identical(&fast, &reference);
        }
    }

    #[test]
    fn table_diff_errori_identici() {
        let (left, right) = diff_fixtures();
        // Chiavi duplicate a sinistra e a destra: stesso messaggio.
        let dup_left = batch_of(
            vec![
                Field::new("id", DataType::Int64, true),
                Field::new("grp", DataType::Utf8, true),
                Field::new("num", DataType::Float64, true),
                Field::new("txt", DataType::Utf8, true),
            ],
            vec![
                Arc::new(Int64Array::from(vec![Some(1), Some(1)])),
                Arc::new(StringArray::from(vec![Some("a"), Some("a")])),
                Arc::new(Float64Array::from(vec![Some(1.0), Some(2.0)])),
                Arc::new(StringArray::from(vec![Some("x"), Some("y")])),
            ],
        );
        let config = diff_config(IncludeUnchanged::No);
        let fast = table_diff(&dup_left, &right, &config, &Limits::default());
        let reference = table_diff_reference(&dup_left, &right, &config, &Limits::default());
        assert_eq!(
            format!("{:?}", fast.expect_err("fast deve fallire")),
            format!("{:?}", reference.expect_err("ref deve fallire"))
        );
        let fast = table_diff(&left, &dup_left, &config, &Limits::default());
        let reference = table_diff_reference(&left, &dup_left, &config, &Limits::default());
        assert_eq!(
            format!("{:?}", fast.expect_err("fast deve fallire")),
            format!("{:?}", reference.expect_err("ref deve fallire"))
        );
        // Configurazioni non valide: stesso errore.
        for config in [
            TableDiff {
                left_keys: Vec::new(),
                ..diff_config(IncludeUnchanged::No)
            },
            TableDiff {
                left_keys: vec!["id".into()],
                right_keys: vec!["id".into(), "grp".into()],
                ..diff_config(IncludeUnchanged::No)
            },
            TableDiff {
                left_keys: vec!["manca".into(), "grp".into()],
                ..diff_config(IncludeUnchanged::No)
            },
            TableDiff {
                compare_columns: vec!["manca".into()],
                ..diff_config(IncludeUnchanged::No)
            },
        ] {
            let fast = table_diff(&left, &right, &config, &Limits::default());
            let reference = table_diff_reference(&left, &right, &config, &Limits::default());
            assert_eq!(
                format!("{:?}", fast.expect_err("fast deve fallire")),
                format!("{:?}", reference.expect_err("ref deve fallire"))
            );
        }
        // Tipi diversi sulle colonne confrontate: stesso errore di
        // diff_values.
        let typed_right = batch_of(
            vec![
                Field::new("id", DataType::Int64, true),
                Field::new("grp", DataType::Utf8, true),
                Field::new("num", DataType::Utf8, true),
                Field::new("txt", DataType::Utf8, true),
            ],
            vec![
                Arc::new(Int64Array::from(vec![Some(1)])),
                Arc::new(StringArray::from(vec![Some("a")])),
                Arc::new(StringArray::from(vec![Some("1.5")])),
                Arc::new(StringArray::from(vec![Some("uno")])),
            ],
        );
        let config = diff_config(IncludeUnchanged::No);
        let fast = table_diff(&left, &typed_right, &config, &Limits::default());
        let reference = table_diff_reference(&left, &typed_right, &config, &Limits::default());
        assert_eq!(
            format!("{:?}", fast.expect_err("fast deve fallire")),
            format!("{:?}", reference.expect_err("ref deve fallire"))
        );
        // Limiti: stesso errore.
        let limits = Limits {
            max_rows: 1,
            ..Limits::default()
        };
        let fast = table_diff(&left, &right, &config, &limits);
        let reference = table_diff_reference(&left, &right, &config, &limits);
        assert_eq!(
            format!("{:?}", fast.expect_err("fast deve fallire")),
            format!("{:?}", reference.expect_err("ref deve fallire"))
        );
        let limits = Limits {
            max_columns: 2,
            ..Limits::default()
        };
        let fast = table_diff(&left, &right, &config, &limits);
        let reference = table_diff_reference(&left, &right, &config, &limits);
        assert_eq!(
            format!("{:?}", fast.expect_err("fast deve fallire")),
            format!("{:?}", reference.expect_err("ref deve fallire"))
        );
    }

    // -------------------------------------------------------------------
    // `explode` su un batch a riga singola con una lista lunga non
    // materializza la colonna sorgente (vedi `select_rows_except`): il
    // percorso O(N^2) sarebbe impraticabile alla N del test, che invece
    // completa subito con l'output corretto.
    // -------------------------------------------------------------------

    #[test]
    fn explode_su_riga_singola_con_lista_lunga_non_e_quadratico() {
        use plenora_core::arrow::array::types::Int64Type;

        const N: i64 = 50_000;
        let valori: Vec<Option<i64>> = (0..N).map(Some).collect();
        let list = ListArray::from_iter_primitive::<Int64Type, _, _>(vec![Some(valori)]);
        let batch = RecordBatch::try_new(
            Arc::new(Schema::new(vec![Field::new(
                "items",
                list.data_type().clone(),
                true,
            )])),
            vec![Arc::new(list)],
        )
        .expect("batch una riga");

        let config = Explode {
            column: "items".into(),
            output_column: None,
            empty_policy: EmptyListPolicy::Null,
        };
        let output = explode(&batch, &config, &Limits::default()).expect("explode");

        // Correttezza, non solo completamento: N righe, valori 0..N in
        // ordine, nessun null (la lista sorgente non ne aveva).
        let righe_attese = usize::try_from(N)
            .expect("N e' la costante 50_000 dichiarata sopra: sempre non negativa e rappresentabile in usize");
        assert_eq!(output.num_rows(), righe_attese);
        assert_eq!(output.num_columns(), 1);
        let colonna = output
            .column(0)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("colonna items Int64");
        assert_eq!(colonna.null_count(), 0);
        assert_eq!(colonna.value(0), 0);
        let ultimo_indice = usize::try_from(N - 1)
            .expect("N - 1 = 49_999: sempre non negativo e rappresentabile in usize");
        assert_eq!(colonna.value(ultimo_indice), N - 1);
    }

    /// Quando `output_column` e' un nome DIVERSO da quello sorgente, la
    /// colonna sorgente resta nell'output (ripetuta per riga) — percorso che
    /// deve continuare a usare `select_rows` normale, non l'ottimizzazione:
    /// verifica che il fix non abbia cambiato questo caso.
    /// Batch `k` (Int64 non nullable) + `items` (List<Int64>) con liste
    /// `[1, 2]`, `[]`, `[3]` e, se la colonna e' nullable, una lista null.
    fn explode_fixture(lista_nullable: bool, elemento_nullable: bool) -> RecordBatch {
        use plenora_core::arrow::array::types::Int64Type;

        let (per_riga, chiavi) = if lista_nullable {
            (
                vec![
                    Some(vec![Some(1_i64), Some(2)]),
                    Some(vec![]),
                    Some(vec![Some(3)]),
                    None,
                ],
                vec![1_i64, 2, 3, 4],
            )
        } else {
            (
                vec![
                    Some(vec![Some(1_i64), Some(2)]),
                    Some(vec![]),
                    Some(vec![Some(3)]),
                ],
                vec![1_i64, 2, 3],
            )
        };
        let base = ListArray::from_iter_primitive::<Int64Type, _, _>(per_riga);
        // Stessi dati, con la nullability dell'elemento richiesta.
        let lista = ListArray::new(
            Arc::new(Field::new("item", DataType::Int64, elemento_nullable)),
            base.offsets().clone(),
            base.values().clone(),
            base.nulls().cloned(),
        );
        RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new("k", DataType::Int64, false),
                Field::new("items", lista.data_type().clone(), lista_nullable),
            ])),
            vec![Arc::new(Int64Array::from(chiavi)), Arc::new(lista)],
        )
        .expect("fixture explode")
    }

    #[test]
    fn explode_sul_posto_e_su_colonna_nuova_concorda_con_l_analisi() {
        use plenora_core::contract::{ContractProperties, DataContract, FieldAllocator};

        for lista_nullable in [false, true] {
            for elemento_nullable in [false, true] {
                for output_column in [None, Some("item")] {
                    let caso = format!(
                        "lista nullable {lista_nullable}, elemento nullable \
                         {elemento_nullable}, output {output_column:?}"
                    );
                    let batch = explode_fixture(lista_nullable, elemento_nullable);
                    let config = Explode {
                        column: "items".into(),
                        output_column: output_column.map(str::to_owned),
                        empty_policy: EmptyListPolicy::Null,
                    };
                    let output = explode(&batch, &config, &Limits::default())
                        .unwrap_or_else(|error| panic!("{caso}: {error}"));

                    // Lo schema del kernel e' quello dichiarato dall'analisi.
                    let contratto = DataContract::from_source(
                        batch.schema(),
                        vec![],
                        None,
                        ContractProperties::default(),
                    )
                    .expect("contratto");
                    let mut json = serde_json::json!({"column": "items"});
                    if let Some(nome) = output_column {
                        json["output_column"] = serde_json::json!(nome);
                    }
                    let analizzato = crate::analyze::analyze_table_contract(
                        "table.explode",
                        &[contratto],
                        &json,
                        &mut FieldAllocator::default(),
                        &crate::Limits::default(),
                    )
                    .unwrap_or_else(|error| panic!("{caso}: {error}"));
                    assert_eq!(
                        output.schema().fields(),
                        analizzato.schema.fields(),
                        "{caso}"
                    );

                    // Un elemento per riga; lista vuota e lista null danno
                    // una riga con valore null.
                    let (chiavi, valori): (Vec<i64>, Vec<Option<i64>>) = if lista_nullable {
                        (
                            vec![1, 1, 2, 3, 4],
                            vec![Some(1), Some(2), None, Some(3), None],
                        )
                    } else {
                        (vec![1, 1, 2, 3], vec![Some(1), Some(2), None, Some(3)])
                    };
                    let k = output
                        .column_by_name("k")
                        .and_then(|c| c.as_any().downcast_ref::<Int64Array>())
                        .expect("k");
                    assert_eq!(k.values().to_vec(), chiavi, "{caso}");
                    let esplosa = output
                        .column_by_name(output_column.unwrap_or("items"))
                        .and_then(|c| c.as_any().downcast_ref::<Int64Array>())
                        .expect("colonna esplosa Int64");
                    assert_eq!(esplosa.iter().collect::<Vec<_>>(), valori, "{caso}");
                    let colonne = if output_column.is_some() { 3 } else { 2 };
                    assert_eq!(output.num_columns(), colonne, "{caso}");
                }
            }
        }
    }

    #[test]
    fn explode_con_output_column_distinto_mantiene_la_colonna_sorgente() {
        use plenora_core::arrow::array::types::Int64Type;

        let list = ListArray::from_iter_primitive::<Int64Type, _, _>(vec![Some(vec![
            Some(1_i64),
            Some(2),
            Some(3),
        ])]);
        let batch = RecordBatch::try_new(
            Arc::new(Schema::new(vec![Field::new(
                "items",
                list.data_type().clone(),
                true,
            )])),
            vec![Arc::new(list)],
        )
        .expect("batch una riga");

        let config = Explode {
            column: "items".into(),
            output_column: Some("item".into()),
            empty_policy: EmptyListPolicy::Null,
        };
        let output = explode(&batch, &config, &Limits::default()).expect("explode");

        assert_eq!(output.num_rows(), 3);
        assert_eq!(output.num_columns(), 2);
        let sorgente = output
            .column(0)
            .as_any()
            .downcast_ref::<ListArray>()
            .expect("colonna items ancora List, ripetuta");
        for row in 0..3 {
            let valori = sorgente
                .value(row)
                .as_any()
                .downcast_ref::<Int64Array>()
                .expect("valori della lista sorgente Int64")
                .values()
                .to_vec();
            assert_eq!(valori, vec![1, 2, 3]);
        }
        let nuova = output
            .column(1)
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("colonna item Int64");
        assert_eq!(nuova.values(), &[1, 2, 3]);
    }

    /// Chiavi di tipi diversi con gli stessi byte binari (Int64 e `UInt64`
    /// di pari valore, Utf8 e Binary dello stesso testo): nella chiave
    /// testuale il tipo le separa, e nessuna riga combacia. Con `max_rows`
    /// stretto l'esito dipende dal numero di righe abbinate, quindi un
    /// abbinamento indebito cambierebbe l'errore.
    #[test]
    fn table_diff_non_abbina_chiavi_di_tipi_diversi_con_gli_stessi_byte() {
        let config = TableDiff {
            left_keys: vec!["k".into()],
            right_keys: vec!["k".into()],
            compare_columns: vec!["v".into()],
            include_unchanged: IncludeUnchanged::Yes,
            separator: None,
        };
        let valori = || -> ArrayRef { Arc::new(StringArray::from(vec![Some("a"), Some("b")])) };
        let coppie: Vec<(ArrayRef, ArrayRef)> = vec![
            (
                Arc::new(Int64Array::from(vec![Some(1), Some(2)])),
                Arc::new(UInt64Array::from(vec![Some(1), Some(2)])),
            ),
            (
                Arc::new(StringArray::from(vec![Some("x"), None])),
                Arc::new(plenora_core::arrow::array::BinaryArray::from(vec![
                    Some(&b"x"[..]),
                    None,
                ])),
            ),
        ];
        for (sinistra, destra) in coppie {
            let batch = |chiavi: ArrayRef| {
                batch_of(
                    vec![
                        Field::new("k", chiavi.data_type().clone(), true),
                        Field::new("v", DataType::Utf8, true),
                    ],
                    vec![chiavi, valori()],
                )
            };
            let left = batch(sinistra);
            let right = batch(destra);
            for max_rows in [2, 4, 100] {
                let limits = Limits {
                    max_rows,
                    ..Limits::default()
                };
                let fast = table_diff(&left, &right, &config, &limits);
                let reference = table_diff_reference(&left, &right, &config, &limits);
                assert_eq!(
                    format!("{fast:?}"),
                    format!("{reference:?}"),
                    "max_rows {max_rows}"
                );
            }
        }
    }
}

#[deny(clippy::disallowed_methods)]
#[cfg(test)]
#[path = "table_diff_oracolo.rs"]
mod table_diff_oracolo;

#[deny(clippy::disallowed_methods)]
#[cfg(test)]
#[path = "pivot_oracolo.rs"]
mod pivot_oracolo;
