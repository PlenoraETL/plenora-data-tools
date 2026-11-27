//! Analisi e arricchimento: `table.lookup`, `table.bin`,
//! `table.flatten_json`, `table.statistics`, `table.sample`.
//!
//! Semantica, schema, ordine ed errori per operazione: le schede
//! `docs/schede/<id>.md`, raccolte in `docs/operazioni.md`.

use std::cell::Cell;
use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use num_traits::ToPrimitive;
use plenora_core::arrow::array::{
    builder::StringBuilder, Array, ArrayRef, Float64Array, Int64Array, RecordBatch, StringArray,
};
use plenora_core::arrow::schema::DataType;
use rayon::prelude::{IntoParallelRefIterator, ParallelIterator};
use serde::de::{self, DeserializeSeed, MapAccess, SeqAccess, Visitor};
use serde::Deserialize;
use serde_json::Value;

use crate::hashing::FastHasher;
use crate::Limits;
use crate::{
    column_index, compare_bounds, replace_or_append, scalar_as_f64_rounded, scalar_as_numero,
    scalar_as_string, select_rows, validate_output_name, NumericBound, NumeroConfig,
};
use plenora_core::diagnostics::{
    RowDiagnosticExample, RowDiagnosticScope, RowDiagnostics, RowDiagnosticsCompleteness,
    ROW_DIAGNOSTICS_CONTRACT, ROW_DIAGNOSTICS_INDEX_BASIS,
};
use plenora_core::{PlenoraError, Result};

/// Config di `table.lookup`: traduzione dei valori di una colonna con una
/// tabella di corrispondenza.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Lookup {
    /// Colonna da tradurre, letta come testo (`scalar_as_string`).
    pub column: String,
    /// Corrispondenze testo della cella -> valore. Il valore si scrive come
    /// testo: una stringa com'e', un numero o un booleano con il suo testo
    /// JSON; `null` da' la cella nulla, mai il testo vuoto.
    pub mapping: BTreeMap<String, Value>,
    /// Valore delle celle non nulle senza voce in `mapping`; assente le
    /// lascia invariate. Nel tipo l'assenza e' `Value::Null`; un `null`
    /// scritto si rifiuta ([`crate::valore_mai_null`]): letto come assente
    /// lascerebbe invariate le celle a chi chiedeva un valore nullo.
    #[serde(default, deserialize_with = "crate::valore_mai_null")]
    pub default: Value,
    /// Colonna d'uscita (`Utf8`); assente, sovrascrive `column`.
    #[serde(default, deserialize_with = "crate::mai_null")]
    pub output_column: Option<String>,
}

fn value_text(value: &Value) -> String {
    match value {
        Value::String(v) => v.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// Il testo d'uscita di un valore di `mapping` o del `default` di
/// `table.lookup`: `None` per `null` (la cella nulla), altrimenti come
/// [`value_text`].
fn testo_voce(value: &Value) -> Option<String> {
    (!value.is_null()).then(|| value_text(value))
}

/// Esito del lookup di una riga, deciso senza copiare testo.
#[derive(Clone, Copy)]
enum Traduzione {
    /// Riga nulla: resta nulla.
    Nulla,
    /// Chiave assente e `default` null: resta il valore d'ingresso.
    Invariata,
    /// Il testo in posizione data di `Traduttore::testi` (una voce della
    /// mappa, o il `default`); una voce `null` da' la cella nulla.
    Testo(usize),
}

/// Mappa del lookup risolta una volta per batch: chiave -> posizione del suo
/// testo, e i testi di voci e `default` gia' convertiti con `testo_voce`.
struct Traduttore<'a> {
    posizioni: HashMap<&'a str, usize, FastHasher>,
    /// `None` per una voce `null`: la cella nulla.
    testi: Vec<Option<String>>,
    /// Posizione in `testi` del `default`, se non null.
    predefinito: Option<usize>,
}

impl<'a> Traduttore<'a> {
    fn nuovo(config: &'a Lookup) -> Self {
        let mut posizioni =
            HashMap::with_capacity_and_hasher(config.mapping.len(), FastHasher::default());
        let mut testi = Vec::with_capacity(config.mapping.len().saturating_add(1));
        for (posizione, (chiave, valore)) in config.mapping.iter().enumerate() {
            posizioni.insert(chiave.as_str(), posizione);
            testi.push(testo_voce(valore));
        }
        let predefinito = (!config.default.is_null()).then(|| {
            testi.push(testo_voce(&config.default));
            testi.len() - 1
        });
        Self {
            posizioni,
            testi,
            predefinito,
        }
    }

    /// Voce della mappa, altrimenti `default` se non null, altrimenti il
    /// valore invariato: l'ordine di `mapping.get(..).map_or_else(..)`.
    fn traduci(&self, valore: &str) -> Traduzione {
        self.posizioni
            .get(valore)
            .copied()
            .or(self.predefinito)
            .map_or(Traduzione::Invariata, Traduzione::Testo)
    }

    /// Testo d'uscita di una riga non nulla (`None`: una voce `null`).
    fn testo<'t>(&'t self, traduzione: Traduzione, originale: &'t str) -> Result<Option<&'t str>> {
        match traduzione {
            Traduzione::Invariata => Ok(Some(originale)),
            Traduzione::Testo(posizione) => self
                .testi
                .get(posizione)
                .map(Option::as_deref)
                .ok_or_else(lookup_incoerente),
            Traduzione::Nulla => Err(lookup_incoerente()),
        }
    }
}

fn lookup_incoerente() -> PlenoraError {
    PlenoraError::Internal("traduzione del lookup incoerente".into())
}

/// Righe per chunk della traduzione parallela di una colonna Utf8. Nei test
/// un valore piccolo, perche' anche i batch degli oracoli attraversino piu'
/// chunk; l'uscita non dipende dal valore.
const RIGHE_PER_CHUNK_LOOKUP: usize = if cfg!(test) { 16 } else { 65_536 };

/// Colonna di lookup: ogni valore di `column` e' tradotto via `mapping`
/// (o sostituito da `default`, se non null; altrimenti resta invariato).
///
/// Il risultato e' una colonna `Utf8` nullable, `output_column` o `column`;
/// una cella nulla resta nulla, e una voce di `mapping` `null` da' la cella
/// nulla (mai il testo vuoto).
///
/// Su una colonna Utf8 le chiavi si cercano in prestito, per chunk contigui
/// di righe in parallelo (rayon), e l'uscita si scrive in ordine di riga;
/// gli altri tipi passano da `scalar_as_string`, riga per riga.
///
/// # Errors
///
/// - `InvalidPlan`: nome di output non valido (come `validate_output_name`);
/// - `Schema`: colonna `column` assente dallo schema; cella non
///   convertibile in testo (gli errori di `scalar_as_string`); gli errori
///   di `replace_or_append`.
pub fn lookup(batch: &RecordBatch, config: &Lookup) -> Result<RecordBatch> {
    plenora_core::valida_arrow::batch(batch)?;
    crate::require_geometry_support(&batch.schema())?;
    let index = crate::text_column_index(batch, &config.column)?;
    let source = batch.column(index);
    let output = config.output_column.as_deref().unwrap_or(&config.column);
    validate_output_name(output)?;
    let traduttore = Traduttore::nuovo(config);
    let righe = batch.num_rows();
    let values = if let Some(valori) = source.as_any().downcast_ref::<StringArray>() {
        let intervalli: Vec<std::ops::Range<usize>> = plenora_core::avanzamento::con_iter(
            0..righe.div_ceil(RIGHE_PER_CHUNK_LOOKUP),
            |visite_controllate| {
                visite_controllate
                    .map(|indice| {
                        let inizio = indice * RIGHE_PER_CHUNK_LOOKUP;
                        inizio..inizio.saturating_add(RIGHE_PER_CHUNK_LOOKUP).min(righe)
                    })
                    .collect()
            },
        )?;
        let traduci = |intervallo: &std::ops::Range<usize>| {
            plenora_core::avanzamento::con_iter(intervallo.clone(), |iter| {
                iter.map(|row| {
                    if valori.is_null(row) {
                        Traduzione::Nulla
                    } else {
                        traduttore.traduci(valori.value(row))
                    }
                })
                .collect::<Vec<_>>()
            })
        };
        let chunk: Vec<Vec<Traduzione>> =
            if intervalli.len() > 1 && !plenora_core::avanzamento::attivo() {
                intervalli
                    .par_iter()
                    .map(traduci)
                    .collect::<std::result::Result<_, _>>()?
            } else {
                plenora_core::avanzamento::con_iter(intervalli.iter(), |visite_controllate| {
                    visite_controllate
                        .map(traduci)
                        .collect::<std::result::Result<_, _>>()
                })??
            };
        // Capacita' dai byte della fetta, non dell'intero buffer condiviso.
        let offsets = valori.value_offsets();
        let byte = offsets
            .first()
            .zip(offsets.last())
            .and_then(|(inizio, fine)| usize::try_from(fine - inizio).ok())
            .unwrap_or_default();
        let mut builder = StringBuilder::with_capacity(righe, byte);
        for (row, traduzione) in chunk.into_iter().flatten().enumerate() {
            plenora_core::avanzamento::checkpoint(1)?;
            if matches!(traduzione, Traduzione::Nulla) {
                builder.append_null();
            } else {
                builder.append_option(traduttore.testo(traduzione, valori.value(row))?);
            }
        }
        builder.finish()
    } else {
        let mut builder = StringBuilder::with_capacity(righe, 0);
        for row in 0..righe {
            plenora_core::avanzamento::checkpoint(1)?;
            match scalar_as_string(source.as_ref(), row)? {
                Some(valore) => {
                    builder.append_option(traduttore.testo(traduttore.traduci(&valore), &valore)?);
                }
                None => builder.append_null(),
            }
        }
        builder.finish()
    };
    replace_or_append(batch, output, DataType::Utf8, true, Arc::new(values))
}

/// Classi di `table.bin`: un numero di classi o i bordi espliciti (JSON:
/// un intero o una lista di numeri).
#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum Bins {
    /// Classi di uguale ampiezza fra minimo e massimo dei valori finiti,
    /// da 2 a 100.
    Count(usize),
    /// Bordi espliciti, da 3 a 101, strettamente crescenti, letti esatti
    /// ([`NumeroConfig`]): un bordo intero oltre 2^53 resta quello scritto.
    Edges(Vec<NumeroConfig>),
}

const fn default_bins() -> Bins {
    Bins::Count(5)
}

/// Config di `table.bin`: classi `(a, b]` dei valori di una colonna
/// numerica.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Bin {
    /// Colonna numerica da classificare.
    pub column: String,
    /// Classi: numero (default 5) o bordi espliciti.
    #[serde(default = "default_bins")]
    pub bins: Bins,
    /// Etichette delle classi, una per classe; assenti, `(a, b]` con la resa
    /// `Display` dei bordi.
    #[serde(default, deserialize_with = "crate::mai_null")]
    pub labels: Option<Vec<String>>,
    /// Colonna d'uscita (`Utf8`); assente, `<column>_bin`.
    #[serde(default, deserialize_with = "crate::mai_null")]
    pub output_column: Option<String>,
}

fn equal_width_edges(numeric: &[Option<f64>], count: usize) -> Result<Vec<f64>> {
    if !(2..=100).contains(&count) {
        return Err(PlenoraError::InvalidPlan(
            "bins deve essere tra 2 e 100".into(),
        ));
    }
    let values = plenora_core::avanzamento::con_iter(numeric.iter(), |visite_controllate| {
        visite_controllate
            .flatten()
            .copied()
            .filter(|value| value.is_finite())
            .collect::<Vec<_>>()
    })?;
    let min = plenora_core::avanzamento::con_iter(values.iter(), |visite_controllate| {
        visite_controllate.copied().reduce(f64::min)
    })?
    .ok_or_else(|| PlenoraError::Schema("bin senza valori numerici".into()))?;
    let max = plenora_core::avanzamento::con_iter(values.iter(), |visite_controllate| {
        visite_controllate.copied().reduce(f64::max)
    })?
    .unwrap_or(min);
    let count_f64 = count
        .to_f64()
        .ok_or_else(|| PlenoraError::InvalidPlan("numero bin non rappresentabile".into()))?;
    if max.total_cmp(&min) == std::cmp::Ordering::Equal {
        // Come `pandas.cut`: un intervallo costante si allarga dello 0,1%
        // per lato (di 0,001 attorno allo zero) prima delle classi.
        let adjustment = if min == 0.0 { 0.001 } else { min.abs() * 0.001 };
        let lower = min - adjustment;
        // Niente mul_add/FMA: la fusione cambia l'arrotondamento IEEE, e il
        // risultato dipenderebbe dalla piattaforma; la forma non fusa e' il
        // contratto numerico.
        #[allow(clippy::suboptimal_flops)]
        let width = (adjustment * 2.0 + 0.0) / count_f64;
        return plenora_core::avanzamento::con_iter(0..=count, |visite_controllate| {
            visite_controllate
                .map(|index| {
                    index
                        .to_f64()
                        .map(|position| {
                            // Come sopra: forma non fusa (niente mul_add/FMA).
                            #[allow(clippy::suboptimal_flops)]
                            let edge = width * position + lower;
                            edge
                        })
                        .ok_or_else(|| {
                            PlenoraError::InvalidPlan("indice bin non rappresentabile".into())
                        })
                })
                .collect()
        })?;
    }
    let width = (max - min) / count_f64;
    let mut edges = plenora_core::avanzamento::con_iter(0..=count, |visite_controllate| {
        visite_controllate
            .map(|index| {
                index
                    .to_f64()
                    .map(|position| {
                        if index == count {
                            max
                        } else {
                            // Come sopra: forma non fusa (niente mul_add/FMA).
                            #[allow(clippy::suboptimal_flops)]
                            let edge = width * position + min;
                            edge
                        }
                    })
                    .ok_or_else(|| {
                        PlenoraError::InvalidPlan("indice bin non rappresentabile".into())
                    })
            })
            .collect::<Result<Vec<_>>>()
    })??;
    // Come `pandas.cut`: classi chiuse a destra, si allarga solo il lato
    // aperto (il bordo sinistro della prima).
    // Come sopra: forma non fusa (niente mul_add/FMA).
    #[allow(clippy::suboptimal_flops)]
    {
        edges[0] -= (max - min) * 0.001;
    }
    Ok(edges)
}

/// Discretizza `column` in bin equal-width (`Bins::Count`) o su bordi
/// espliciti (`Bins::Edges`), con etichette opzionali.
///
/// Le classi sono chiuse a destra e la prima comprende il bordo sinistro.
/// Con `Count` i bordi sono calcolati in `f64` come in `pandas.cut` e un
/// valore oltre i bordi esterni cade nella classe esterna; con `Edges` un
/// valore fuori dai bordi, come un `NaN` o una cella nulla, da' null. La
/// classe la decide il confronto esatto del valore d'origine con il bordo.
///
/// # Errors
///
/// - `InvalidPlan`: numero di bin fuori da 2..=100 o non rappresentabile;
///   bordi non strettamente crescenti (o in numero fuori da 3..=101);
///   numero di `labels` diverso dal numero di bin;
/// - `Schema`: colonna `column` assente dallo schema; con `Count`, nessun
///   valore finito su cui calcolare i bordi (anche un batch vuoto o tutto
///   null); valore non convertibile in numero (gli errori di
///   `scalar_as_numero`); gli errori di `replace_or_append`.
pub fn bin(batch: &RecordBatch, config: &Bin) -> Result<RecordBatch> {
    plenora_core::valida_arrow::batch(batch)?;
    crate::require_geometry_support(&batch.schema())?;
    bin_con_limiti(batch, config, &Limits::default())
}

/// [`bin`] con i limiti del chiamante (il runner passa i suoi).
///
/// Le etichette automatiche (`(bordo, bordo]`) scrivono due `f64` interi, fino
/// a qualche centinaio di byte ciascuno con bordi calcolati dai dati: ogni
/// etichetta si confronta con `limits.max_string_bytes` prima di scriverla.
///
/// # Errors
///
/// Come [`bin`], piu' `ResourceLimit` per un'etichetta oltre
/// `limits.max_string_bytes`.
pub fn bin_con_limiti(batch: &RecordBatch, config: &Bin, limits: &Limits) -> Result<RecordBatch> {
    plenora_core::valida_arrow::batch(batch)?;
    crate::require_geometry_support(&batch.schema())?;
    let index = column_index(batch, &config.column)?;
    let source = batch.column(index);
    // Il double calcola i bordi a larghezza uguale; la classe la decide il
    // valore esatto, o un Int64 oltre 2^53 cadrebbe nella classe accanto.
    let celle = celle_numeriche(source)?;
    let numeric = plenora_core::avanzamento::con_iter(celle.iter(), |visite_controllate| {
        visite_controllate
            .map(|numero| numero.map(|(valore, _)| valore))
            .collect::<Vec<_>>()
    })?;
    // Bordi come valori esatti (per decidere la classe) e come testi (per le
    // etichette): con `Count` sono i double calcolati, con `Edges` i
    // letterali del piano, che un double arrotonderebbe oltre 2^53.
    let (edges, testi_bordi): (Vec<NumericBound>, Vec<String>) = match &config.bins {
        Bins::Count(count) => equal_width_edges(&numeric, *count)?
            .into_iter()
            .map(|bordo| (NumericBound::F64(bordo), bordo.to_string()))
            .unzip(),
        Bins::Edges(edges) => {
            if edges.len() < 3
                || edges.len() > 101
                || edges.windows(2).any(|v| {
                    !matches!(
                        compare_bounds(v[0].esatto(), v[1].esatto()),
                        Some(Ordering::Less)
                    )
                })
            {
                return Err(PlenoraError::InvalidPlan(
                    "bordi bin non strettamente crescenti".into(),
                ));
            }
            edges
                .iter()
                .map(|bordo| (bordo.esatto(), bordo.testo()))
                .unzip()
        }
    };
    let count = edges.len() - 1;
    if config
        .labels
        .as_ref()
        .is_some_and(|labels| labels.len() != count)
    {
        return Err(PlenoraError::InvalidPlan(
            "numero labels diverso dai bin".into(),
        ));
    }
    // Con `Count` i bordi esterni sono il minimo e il massimo dei dati, presi
    // sul double: un valore esatto che vi arrotonda (2^53 + 1 sul bordo 2^53)
    // e' il minimo o il massimo, e resta nella classe esterna. Con `Edges` i
    // bordi sono del piano e valgono come scritti.
    let esterni_aperti = matches!(config.bins, Bins::Count(_));
    // Etichette una volta per classe, non una `format!` per riga: stesso
    // testo (`Display` dei due bordi) di quando si formattava per riga.
    let etichette = config.labels.clone().unwrap_or_else(|| {
        testi_bordi
            .windows(2)
            .map(|bordi| format!("({}, {}]", bordi[0], bordi[1]))
            .collect()
    });
    for etichetta in &etichette {
        plenora_core::avanzamento::checkpoint(1)?;
        crate::verifica_testo_prodotto("bin", etichetta.len(), limits)?;
    }
    // La ricerca binaria vale solo su bordi strettamente crescenti (niente
    // NaN, niente bordi ripetuti): con `Edges` e' gia' verificato, con
    // `Count` i bordi calcolati possono coincidere per arrotondamento, e
    // allora resta la scansione di ogni classe.
    let crescenti = edges
        .windows(2)
        .all(|bordi| matches!(compare_bounds(bordi[0], bordi[1]), Some(Ordering::Less)));
    let mut values = StringBuilder::with_capacity(celle.len(), 0);
    for numero in celle {
        plenora_core::avanzamento::checkpoint(1)?;
        let classe = numero.and_then(|(_, esatto)| {
            let bisezione = if crescenti {
                classe_per_bisezione(esatto, &edges, esterni_aperti)
            } else {
                Bisezione::Indefinita
            };
            match bisezione {
                Bisezione::Classe(classe) => classe,
                Bisezione::Indefinita => classe_per_scansione(esatto, &edges, esterni_aperti),
            }
        });
        match classe.and_then(|indice| etichette.get(indice)) {
            Some(testo) => values.append_value(testo),
            None => values.append_null(),
        }
    }
    let output = config
        .output_column
        .clone()
        .unwrap_or_else(|| format!("{}_bin", config.column));
    replace_or_append(
        batch,
        &output,
        DataType::Utf8,
        true,
        Arc::new(values.finish()),
    )
}

/// `scalar_as_numero` su ogni riga di `source`.
///
/// `Float64` e `Int64` si leggono dal tipo gia' risolto, con gli stessi
/// valori della conversione riga per riga (il double arrotondato con `as`
/// per gli interi, il valore esatto nativo); gli altri tipi passano da
/// `scalar_as_numero`, con i suoi errori.
fn celle_numeriche(source: &ArrayRef) -> Result<Vec<Option<(f64, NumericBound)>>> {
    if let Some(values) = source.as_any().downcast_ref::<Float64Array>() {
        return Ok(plenora_core::avanzamento::con_iter(
            values.iter(),
            |visite_controllate| {
                visite_controllate
                    .map(|valore| valore.map(|valore| (valore, NumericBound::F64(valore))))
                    .collect()
            },
        )?);
    }
    if let Some(values) = source.as_any().downcast_ref::<Int64Array>() {
        return Ok(plenora_core::avanzamento::con_iter(
            values.iter(),
            |visite_controllate| {
                visite_controllate
                    .map(|valore| {
                        valore.map(|valore| {
                            // Lo stesso arrotondamento dichiarato di
                            // `scalar_as_f64_rounded`: il double serve ai bordi, la
                            // classe la decide il valore esatto.
                            #[allow(clippy::cast_precision_loss)]
                            let arrotondato = valore as f64;
                            (arrotondato, NumericBound::I64(valore))
                        })
                    })
                    .collect()
            },
        )?);
    }
    plenora_core::avanzamento::con_iter(0..source.len(), |visite_controllate| {
        visite_controllate
            .map(|row| scalar_as_numero(source.as_ref(), row))
            .collect()
    })?
}

/// Classe di `esatto` provando i bordi uno a uno: la prima classe `i` con
/// `esatto` sopra `edges[i]` (o uguale, per la prima; o sotto, per la prima
/// con estremi aperti) e non sopra `edges[i + 1]` (o sopra, per l'ultima con
/// estremi aperti). E' la definizione, valida su bordi qualsiasi.
fn classe_per_scansione(
    esatto: NumericBound,
    edges: &[NumericBound],
    esterni_aperti: bool,
) -> Option<usize> {
    let count = edges.len().saturating_sub(1);
    let rispetto = |bordo: NumericBound| compare_bounds(esatto, bordo);
    (0..count).find(|index| {
        let primo = *index == 0;
        let ultimo = *index + 1 == count;
        let sopra = match rispetto(edges[*index]) {
            Some(Ordering::Greater) => true,
            Some(Ordering::Equal) => primo,
            Some(Ordering::Less) => primo && esterni_aperti,
            None => false,
        };
        let sotto = match rispetto(edges[*index + 1]) {
            Some(Ordering::Less | Ordering::Equal) => true,
            Some(Ordering::Greater) => ultimo && esterni_aperti,
            None => false,
        };
        sopra && sotto
    })
}

/// [`classe_per_scansione`] su bordi strettamente crescenti, in
/// `log(bordi)` confronti.
///
/// `sopra` e' il numero di bordi strettamente sotto `esatto` (il confronto
/// esatto e' monotono sui bordi crescenti). Con `sopra` fra 1 e il numero
/// di classi la classe e' `sopra - 1`: e' sopra il suo bordo sinistro e non
/// sopra il destro, e nessuna classe precedente ha il bordo destro sopra
/// `esatto`. Con `sopra` nullo `esatto` e' al primo bordo o sotto: prima
/// classe se uguale o se gli estremi sono aperti. Con `esatto` sopra
/// l'ultimo bordo, ultima classe solo con estremi aperti.
///
/// `Indefinita` se un confronto non e' definito (`esatto` NaN) o se non ci
/// sono bordi: allora decide la scansione.
fn classe_per_bisezione(
    esatto: NumericBound,
    edges: &[NumericBound],
    esterni_aperti: bool,
) -> Bisezione {
    let rispetto = |bordo: NumericBound| compare_bounds(esatto, bordo);
    let (Some(count), Some(primo), Some(ultimo)) = (
        edges.len().checked_sub(1),
        edges.first().and_then(|bordo| rispetto(*bordo)),
        edges.last().and_then(|bordo| rispetto(*bordo)),
    ) else {
        return Bisezione::Indefinita;
    };
    let sopra = if primo != Ordering::Greater {
        0
    } else if ultimo == Ordering::Greater {
        edges.len()
    } else {
        // `edges[0] < esatto <= edges[count]`: il punto di separazione e'
        // interno, e ogni confronto su un bordo finito e' definito.
        let mut indefinito = false;
        let punto = edges.partition_point(|bordo| {
            rispetto(*bordo).map_or_else(
                || {
                    indefinito = true;
                    false
                },
                |ordine| ordine == Ordering::Greater,
            )
        });
        if indefinito {
            return Bisezione::Indefinita;
        }
        punto
    };
    Bisezione::Classe(match sopra {
        0 => (primo == Ordering::Equal || esterni_aperti).then_some(0),
        _ if sopra > count => esterni_aperti.then(|| count - 1),
        _ => Some(sopra - 1),
    })
}

/// Esito di [`classe_per_bisezione`].
enum Bisezione {
    /// Classe decisa (`None`: nessuna classe).
    Classe(Option<usize>),
    /// Confronto non definito: decide [`classe_per_scansione`].
    Indefinita,
}

/// Config di `table.flatten_json`: estrazione di valori da documenti JSON
/// in colonne `prefix + percorso`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FlattenJson {
    /// Colonna con i documenti JSON, letta come testo.
    pub column: String,
    /// Prefisso dei nomi d'uscita; vuoto (default) vale `<column>_`.
    #[serde(default)]
    pub prefix: String,
    /// Livelli di annidamento attraversati, da 0 a 5 (default 1): un
    /// percorso con k punti si estrae solo se `k <= max_level`.
    #[serde(default = "default_level")]
    pub max_level: usize,
    /// Colonne da estrarre, ciascuna `prefix + percorso`. Vuota (default),
    /// una colonna per ogni percorso trovato nei dati: l'analisi dei
    /// contratti la rifiuta (`Unsupported`), perche' lo schema dipenderebbe
    /// dai dati.
    #[serde(default)]
    pub output_columns: Vec<String>,
}
const fn default_level() -> usize {
    1
}

fn flatten(
    value: &Value,
    path: &str,
    depth: usize,
    max: usize,
    out: &mut BTreeMap<String, String>,
) {
    if let Value::Object(object) = value {
        for (key, value) in object {
            let key = if path.is_empty() {
                key.clone()
            } else {
                format!("{path}.{key}")
            };
            if value.is_object() && depth < max {
                flatten(value, &key, depth + 1, max, out);
            } else if !value.is_object() {
                out.insert(key, value_text(value));
            }
        }
    }
}

/// Insiemi di path per il parsing selettivo (`output_columns` esplicite).
///
/// `capture` sono i path esatti da emettere, `ancestors` tutti i prefissi
/// propri a passi di punto (un sotto-albero fuori da entrambi gli insiemi
/// non puo' contenere alcun path richiesto e viene saltato con
/// `IgnoredAny`, senza allocazioni).
#[derive(Default)]
struct JsonTargets {
    capture: HashSet<String>,
    ancestors: HashSet<String>,
}

impl JsonTargets {
    fn from_outputs(outputs: &[String], prefix: &str) -> Self {
        let mut targets = Self::default();
        for output in outputs {
            // Come il codice a valle: gli output senza prefix producono un
            // errore dopo il parsing delle righe; qui bastano path mai
            // presenti nei documenti per non alterare quel comportamento.
            let path = output.strip_prefix(prefix).unwrap_or(output);
            targets.capture.insert(path.to_owned());
            for (index, _) in path.match_indices('.') {
                targets.ancestors.insert(path[..index].to_owned());
            }
        }
        targets
    }
}

/// Colonne path -> valori dense per riga (null dove il path manca).
///
/// Costruite direttamente durante la scansione, senza `BTreeMap` per riga.
#[derive(Default)]
struct PathColumns {
    paths: Vec<String>,
    index: HashMap<String, usize>,
    columns: Vec<Vec<Option<String>>>,
}

impl PathColumns {
    fn insert(&mut self, row: usize, path: &str, text: String) {
        let id = if let Some(&id) = self.index.get(path) {
            id
        } else {
            let id = self.columns.len();
            self.index.insert(path.to_owned(), id);
            self.paths.push(path.to_owned());
            self.columns.push(Vec::new());
            id
        };
        let column = &mut self.columns[id];
        if column.len() > row {
            // Chiave duplicata nello stesso oggetto: come serde_json,
            // vince l'ultima occorrenza.
            column[row] = Some(text);
        } else {
            column.resize(row, None);
            column.push(Some(text));
        }
    }
}

/// Stato della scansione JSON di una riga (fast path).
///
/// Le celle si riversano nelle colonne solo a riga valida: JSON invalido o
/// radice non oggetto scartano il buffer (riga vuota, come nel parsing
/// completo). Le chiavi "ambigue" (vuote o con '.') possono produrre lo
/// stesso path per due derivazioni, e il parsing completo risolve il
/// conflitto in ordine lessicografico: il driver ricade su di esso per
/// quella riga. Lo stesso per una chiave ripetuta nello stesso oggetto, di
/// cui `Value` tiene solo l'ultima occorrenza con tutto il suo sotto-albero.
struct RowFlatten<'a> {
    cells: &'a mut Vec<(String, String)>,
    path: String,
    max: usize,
    targets: Option<&'a JsonTargets>,
    weird_key: bool,
    /// La radice e' un oggetto (vale solo se il documento e' valido).
    radice_oggetto: bool,
    /// Un oggetto ha come prima chiave [`CHIAVE_RAW_VALUE`]: la riga passa
    /// tutta dall'albero `Value` (vedi [`Valida`]).
    magica: Cell<bool>,
}

impl RowFlatten<'_> {
    fn emit(&mut self, text: String) {
        // Una chiave ripetuta nello stesso oggetto fa ricadere la riga
        // sull'albero (`walk_map`): qui ogni path arriva una volta sola.
        self.cells.push((self.path.clone(), text));
    }

    fn walk_map<'de, A: MapAccess<'de>>(
        &mut self,
        mut map: A,
        depth: usize,
    ) -> std::result::Result<(), A::Error> {
        if depth > self.max {
            // Oggetto oltre max_level: si scarta senza emettere nulla, ma
            // validandone il contenuto come `Value` (`Valida`).
            return Valida {
                magica: &self.magica,
            }
            .visit_map(map);
        }
        let base = self.path.len();
        let empty = self.path.is_empty();
        let mut viste = ChiaviViste::default();
        let mut prima = true;
        while let Some(key) = map.next_key::<String>()? {
            if std::mem::take(&mut prima) && key == CHIAVE_RAW_VALUE {
                self.magica.set(true);
            }
            if key.is_empty() || key.contains('.') {
                self.weird_key = true;
            }
            // Stessa regola di join del parsing completo: niente punto se il
            // path corrente e' vuoto.
            if !empty {
                self.path.push('.');
            }
            self.path.push_str(&key);
            let capture = self
                .targets
                .is_none_or(|targets| targets.capture.contains(&self.path[..]));
            let descend = capture
                || self
                    .targets
                    .is_none_or(|targets| targets.ancestors.contains(&self.path[..]));
            if descend {
                map.next_value_seed(LeafSeed {
                    row: &mut *self,
                    depth: depth + 1,
                    capture,
                })?;
            } else {
                map.next_value_seed(Valida {
                    magica: &self.magica,
                })?;
            }
            self.path.truncate(base);
            // Chiave ripetuta nello stesso oggetto: in `Value` l'ultima
            // occorrenza sostituisce l'intero sotto-albero della prima, e
            // le celle gia' emesse dalla prima (una foglia sotto un oggetto
            // che poi diventa scalare, o viceversa) resterebbero. Ricaduta
            // sull'albero per la riga, come per le chiavi ambigue.
            if viste.ripetuta(key) {
                self.weird_key = true;
            }
        }
        Ok(())
    }
}

/// Chiavi gia' viste in un oggetto: scansione lineare fino a
/// `ChiaviViste::SOGLIA` chiavi, poi un insieme hash.
#[derive(Default)]
struct ChiaviViste {
    poche: Vec<String>,
    molte: Option<HashSet<String>>,
}

impl ChiaviViste {
    const SOGLIA: usize = 32;

    /// Registra `key`; `true` se c'era gia'.
    fn ripetuta(&mut self, key: String) -> bool {
        if let Some(molte) = &mut self.molte {
            return !molte.insert(key);
        }
        if self.poche.contains(&key) {
            return true;
        }
        if self.poche.len() < Self::SOGLIA {
            self.poche.push(key);
        } else {
            let mut molte = self.poche.drain(..).collect::<HashSet<_>>();
            molte.insert(key);
            self.molte = Some(molte);
        }
        false
    }
}

/// Seed per il valore associato a una chiave: scalari e array sono emessi
/// (se richiesti) con la stessa resa testuale di `value_text`, gli oggetti
/// sono attraversati da `walk_map`.
struct LeafSeed<'a, 'b> {
    row: &'a mut RowFlatten<'b>,
    depth: usize,
    capture: bool,
}

impl<'de> DeserializeSeed<'de> for LeafSeed<'_, '_> {
    type Value = ();

    fn deserialize<D>(self, deserializer: D) -> std::result::Result<(), D::Error>
    where
        D: de::Deserializer<'de>,
    {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for LeafSeed<'_, '_> {
    type Value = ();

    fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
        formatter.write_str("un valore JSON")
    }

    fn visit_map<A: MapAccess<'de>>(self, map: A) -> std::result::Result<Self::Value, A::Error> {
        // Un oggetto non e' mai emesso direttamente: si attraversa (il
        // limite di livello e' applicato da walk_map).
        self.row.walk_map(map, self.depth)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> std::result::Result<Self::Value, A::Error> {
        if self.capture {
            // Stesso Value del parsing completo: la serializzazione compatta
            // e' identica per costruzione.
            let value = Value::deserialize(de::value::SeqAccessDeserializer::new(seq))?;
            self.row.emit(value_text(&value));
        } else {
            Valida {
                magica: &self.row.magica,
            }
            .visit_seq(seq)?;
        }
        Ok(())
    }

    fn visit_str<E: de::Error>(self, value: &str) -> std::result::Result<Self::Value, E> {
        if self.capture {
            self.row.emit(value.to_owned());
        }
        Ok(())
    }

    fn visit_bool<E: de::Error>(self, value: bool) -> std::result::Result<Self::Value, E> {
        if self.capture {
            self.row.emit(value.to_string());
        }
        Ok(())
    }

    fn visit_i64<E: de::Error>(self, value: i64) -> std::result::Result<Self::Value, E> {
        if self.capture {
            self.row.emit(value.to_string());
        }
        Ok(())
    }

    fn visit_u64<E: de::Error>(self, value: u64) -> std::result::Result<Self::Value, E> {
        if self.capture {
            self.row.emit(value.to_string());
        }
        Ok(())
    }

    fn visit_f64<E: de::Error>(self, value: f64) -> std::result::Result<Self::Value, E> {
        if self.capture {
            // Stessa formattazione di serde_json::Number (ryu), usata da
            // value_text sull'albero Value.
            self.row.emit(Value::from(value).to_string());
        }
        Ok(())
    }

    fn visit_unit<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
        if self.capture {
            self.row.emit(String::new());
        }
        Ok(())
    }
}

/// Seed di radice: solo un oggetto produce path; qualsiasi altra radice
/// (scalare, array, null) non emette nulla, e `flatten_row` rifiuta la riga
/// come `json.root_not_object`.
struct RootSeed<'a, 'b> {
    row: &'a mut RowFlatten<'b>,
}

impl<'de> DeserializeSeed<'de> for RootSeed<'_, '_> {
    type Value = ();

    fn deserialize<D>(self, deserializer: D) -> std::result::Result<(), D::Error>
    where
        D: de::Deserializer<'de>,
    {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for RootSeed<'_, '_> {
    type Value = ();

    fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
        formatter.write_str("un valore JSON")
    }

    fn visit_map<A: MapAccess<'de>>(self, map: A) -> std::result::Result<Self::Value, A::Error> {
        self.row.radice_oggetto = true;
        self.row.walk_map(map, 0)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> std::result::Result<Self::Value, A::Error> {
        Valida {
            magica: &self.row.magica,
        }
        .visit_seq(seq)
    }

    fn visit_bool<E: de::Error>(self, _value: bool) -> std::result::Result<Self::Value, E> {
        Ok(())
    }

    fn visit_i64<E: de::Error>(self, _value: i64) -> std::result::Result<Self::Value, E> {
        Ok(())
    }

    fn visit_u64<E: de::Error>(self, _value: u64) -> std::result::Result<Self::Value, E> {
        Ok(())
    }

    fn visit_f64<E: de::Error>(self, _value: f64) -> std::result::Result<Self::Value, E> {
        Ok(())
    }

    fn visit_str<E: de::Error>(self, _value: &str) -> std::result::Result<Self::Value, E> {
        Ok(())
    }

    fn visit_unit<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
        Ok(())
    }
}

/// Consuma un valore JSON validandolo esattamente come
/// `Value::deserialize`, senza costruire l'albero.
///
/// `Value` chiama `deserialize_any` su ogni valore e ogni chiave, e il suo
/// visitor non rifiuta nulla: gli errori vengono tutti dal parser. `Valida`
/// fa le stesse chiamate (`deserialize_any` a ogni livello, anche per le
/// chiavi), quindi il parser vede la stessa sequenza e rende lo stesso
/// esito: numeri fuori intervallo (`1e400`), surrogati isolati
/// (`"\ud800"`), escape invalidi, limite di ricorsione a 128.
///
/// Non `IgnoredAny`: `serde_json` lo serve con `ignore_value`, che salta i
/// numeri senza convertirli e gli escape `\u` senza controllare i
/// surrogati, quindi accetterebbe documenti che `from_str::<Value>`
/// rifiuta.
///
/// L'unico caso in cui il visitor di `Value` fa altro e' un oggetto la cui
/// **prima** chiave e' [`CHIAVE_RAW_VALUE`] (feature `raw_value` di
/// `serde_json`, attiva nel workspace): il valore deve essere una stringa,
/// che `Value` riparsa come JSON e mette al posto dell'oggetto. `Valida` non
/// lo imita: segna `magica`, e chi lo usa rifa' la riga intera con
/// `from_str::<Value>`, che e' esatto per definizione. Prima di quella
/// chiave i due percorsi fanno le stesse chiamate, quindi un errore che la
/// precede e' lo stesso nei due.
#[derive(Clone, Copy)]
struct Valida<'a> {
    magica: &'a Cell<bool>,
}

/// La chiave speciale di `serde_json::value::RawValue` (`raw::TOKEN`, non
/// pubblica), riconosciuta da `Value::deserialize` come prima chiave di un
/// oggetto con la feature `raw_value`.
const CHIAVE_RAW_VALUE: &str = "$serde_json::private::RawValue";

/// Prima chiave di un oggetto in [`Valida`]: segna [`CHIAVE_RAW_VALUE`].
struct PrimaChiave<'a> {
    magica: &'a Cell<bool>,
}

impl<'de> DeserializeSeed<'de> for PrimaChiave<'_> {
    type Value = ();

    fn deserialize<D>(self, deserializer: D) -> std::result::Result<(), D::Error>
    where
        D: de::Deserializer<'de>,
    {
        deserializer.deserialize_any(self)
    }
}

impl Visitor<'_> for PrimaChiave<'_> {
    type Value = ();

    fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
        formatter.write_str("una chiave JSON")
    }

    fn visit_str<E: de::Error>(self, value: &str) -> std::result::Result<(), E> {
        if value == CHIAVE_RAW_VALUE {
            self.magica.set(true);
        }
        Ok(())
    }
}

impl<'de> DeserializeSeed<'de> for Valida<'_> {
    type Value = ();

    fn deserialize<D>(self, deserializer: D) -> std::result::Result<(), D::Error>
    where
        D: de::Deserializer<'de>,
    {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Valida<'_> {
    type Value = ();

    fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
        formatter.write_str("un valore JSON")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> std::result::Result<(), A::Error> {
        let prima = PrimaChiave {
            magica: self.magica,
        };
        if map.next_key_seed(prima)?.is_none() {
            return Ok(());
        }
        map.next_value_seed(self)?;
        while map.next_key_seed(self)?.is_some() {
            map.next_value_seed(self)?;
        }
        Ok(())
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> std::result::Result<(), A::Error> {
        while seq.next_element_seed(self)?.is_some() {}
        Ok(())
    }

    fn visit_bool<E: de::Error>(self, _value: bool) -> std::result::Result<(), E> {
        Ok(())
    }

    fn visit_i64<E: de::Error>(self, _value: i64) -> std::result::Result<(), E> {
        Ok(())
    }

    fn visit_u64<E: de::Error>(self, _value: u64) -> std::result::Result<(), E> {
        Ok(())
    }

    fn visit_f64<E: de::Error>(self, _value: f64) -> std::result::Result<(), E> {
        Ok(())
    }

    fn visit_str<E: de::Error>(self, _value: &str) -> std::result::Result<(), E> {
        Ok(())
    }

    fn visit_unit<E: de::Error>(self) -> std::result::Result<(), E> {
        Ok(())
    }
}

/// Esito di un documento: quello che `from_str::<Value>` avrebbe dato.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum EsitoDocumento {
    Oggetto,
    RadiceNonOggetto,
    Invalido,
}

/// Radice di [`classifica_documento`]: `true` se e' un oggetto.
struct RadiceClassificata<'a> {
    magica: &'a Cell<bool>,
}

impl<'de> DeserializeSeed<'de> for RadiceClassificata<'_> {
    type Value = bool;

    fn deserialize<D>(self, deserializer: D) -> std::result::Result<bool, D::Error>
    where
        D: de::Deserializer<'de>,
    {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for RadiceClassificata<'_> {
    type Value = bool;

    fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
        formatter.write_str("un valore JSON")
    }

    fn visit_map<A: MapAccess<'de>>(self, map: A) -> std::result::Result<bool, A::Error> {
        Valida {
            magica: self.magica,
        }
        .visit_map(map)
        .map(|()| true)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> std::result::Result<bool, A::Error> {
        Valida {
            magica: self.magica,
        }
        .visit_seq(seq)
        .map(|()| false)
    }

    fn visit_bool<E: de::Error>(self, _value: bool) -> std::result::Result<bool, E> {
        Ok(false)
    }

    fn visit_i64<E: de::Error>(self, _value: i64) -> std::result::Result<bool, E> {
        Ok(false)
    }

    fn visit_u64<E: de::Error>(self, _value: u64) -> std::result::Result<bool, E> {
        Ok(false)
    }

    fn visit_f64<E: de::Error>(self, _value: f64) -> std::result::Result<bool, E> {
        Ok(false)
    }

    fn visit_str<E: de::Error>(self, _value: &str) -> std::result::Result<bool, E> {
        Ok(false)
    }

    fn visit_unit<E: de::Error>(self) -> std::result::Result<bool, E> {
        Ok(false)
    }
}

/// Esito di `text` senza appiattirlo: dopo il primo rifiuto l'output non
/// serve piu', resta da contare i rifiuti.
fn classifica_documento(text: &str) -> EsitoDocumento {
    let magica = Cell::new(false);
    let mut deserializer = serde_json::Deserializer::from_str(text);
    let esito = RadiceClassificata { magica: &magica }.deserialize(&mut deserializer);
    if magica.get() {
        return classifica_valore(serde_json::from_str::<Value>(text).as_ref().ok());
    }
    match esito {
        Ok(oggetto) if deserializer.end().is_ok() => {
            if oggetto {
                EsitoDocumento::Oggetto
            } else {
                EsitoDocumento::RadiceNonOggetto
            }
        }
        _ => EsitoDocumento::Invalido,
    }
}

/// Esito di un documento gia' letto come `Value` (`None`: JSON invalido).
const fn classifica_valore(valore: Option<&Value>) -> EsitoDocumento {
    match valore {
        Some(Value::Object(_)) => EsitoDocumento::Oggetto,
        Some(_) => EsitoDocumento::RadiceNonOggetto,
        None => EsitoDocumento::Invalido,
    }
}

/// Appiattisce una riga JSON nelle colonne path -> testo e ne rende
/// l'esito.
///
/// Una sola passata: parsing streaming con serde (stessa validazione di
/// `from_str::<Value>`, vedi [`Valida`]), senza costruire l'albero `Value`.
/// JSON invalido o radice non-oggetto => nessuna emissione e l'esito del
/// rifiuto; chiavi vuote o con '.' => fallback al parsing completo della
/// riga.
fn flatten_row(
    text: &str,
    max: usize,
    targets: Option<&JsonTargets>,
    row_index: usize,
    cells: &mut Vec<(String, String)>,
    out: &mut PathColumns,
) -> EsitoDocumento {
    cells.clear();
    let mut row = RowFlatten {
        cells,
        path: String::new(),
        max,
        targets,
        weird_key: false,
        radice_oggetto: false,
        magica: Cell::new(false),
    };
    let valid = {
        let mut deserializer = serde_json::Deserializer::from_str(text);
        let parsed = RootSeed { row: &mut row }.deserialize(&mut deserializer);
        parsed.is_ok() && deserializer.end().is_ok()
    };
    if row.magica.get() {
        // Prima chiave `CHIAVE_RAW_VALUE` in qualche oggetto: esito e celle
        // dall'albero `Value`, come nel parsing completo.
        let parsed = serde_json::from_str::<Value>(text).ok();
        let esito = classifica_valore(parsed.as_ref());
        if let Some(parsed) = parsed.filter(|_| esito == EsitoDocumento::Oggetto) {
            let mut map = BTreeMap::new();
            flatten(&parsed, "", 0, max, &mut map);
            for (path, text) in map {
                out.insert(row_index, &path, text);
            }
        }
        return esito;
    }
    let esito = match (valid, row.radice_oggetto) {
        (false, _) => EsitoDocumento::Invalido,
        (true, false) => EsitoDocumento::RadiceNonOggetto,
        (true, true) => EsitoDocumento::Oggetto,
    };
    if esito != EsitoDocumento::Oggetto {
        return esito;
    }
    if row.weird_key {
        // Fallback: parsing completo (emissione sulle chiavi ordinate,
        // risoluzione dei conflitti inclusa); sostituisce le emissioni del
        // fast path per questa riga.
        let mut map = BTreeMap::new();
        let parsed = serde_json::from_str::<Value>(text)
            .ok()
            .unwrap_or_else(|| Value::Object(serde_json::Map::new()));
        flatten(&parsed, "", 0, max, &mut map);
        for (path, text) in map {
            out.insert(row_index, &path, text);
        }
    } else {
        for (path, text) in row.cells.drain(..) {
            out.insert(row_index, &path, text);
        }
    }
    esito
}

/// Rifiuta prima del parsing ogni numero che cambierebbe valore decimale.
fn verifica_numeri_json(text: &str) -> Result<()> {
    // RawValue interpreta il contenuto di una stringa come un secondo JSON:
    // rifiutiamo la chiave riservata anche negli array e nei percorsi ignorati.
    let bytes = text.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        plenora_core::avanzamento::checkpoint(1)?;
        if bytes[index] != b'"' {
            index += 1;
            continue;
        }
        let start = index;
        index += 1;
        while index < bytes.len() {
            plenora_core::avanzamento::checkpoint(1)?;
            match bytes[index] {
                b'\\' => index = (index + 2).min(bytes.len()),
                b'"' => {
                    index += 1;
                    break;
                }
                _ => index += 1,
            }
        }
        if bytes[index..]
            .iter()
            .find(|byte| !byte.is_ascii_whitespace())
            == Some(&b':')
            && serde_json::from_str::<String>(&text[start..index])
                .is_ok_and(|key| key == CHIAVE_RAW_VALUE)
        {
            return Err(PlenoraError::DataMapping(
                "flatten_json: chiave JSON riservata non supportata".into(),
            ));
        }
    }
    plenora_core::json::ensure_numbers_exact(text).map_err(|_| {
        PlenoraError::DataMapping(
            "flatten_json: numero JSON non rappresentabile esattamente".into(),
        )
    })
}

/// Righe rifiutate di `flatten_json`: conteggi per causa ed esempi, in
/// ordine di riga.
struct RifiutiJson {
    counts: BTreeMap<String, u64>,
    examples: Vec<RowDiagnosticExample>,
    observed_total: u64,
}

impl RifiutiJson {
    const EXAMPLES_LIMIT: u64 = 10;

    const fn new() -> Self {
        Self {
            counts: BTreeMap::new(),
            examples: Vec::new(),
            observed_total: 0,
        }
    }

    fn aggiungi(&mut self, row: usize, cause: &str, column: &str) -> Result<()> {
        self.observed_total = self.observed_total.checked_add(1).ok_or_else(|| {
            PlenoraError::Internal("overflow del conteggio diagnostico JSON".into())
        })?;
        let count = self.counts.entry(cause.to_owned()).or_insert(0_u64);
        *count = count
            .checked_add(1)
            .ok_or_else(|| PlenoraError::Internal("overflow del conteggio causa JSON".into()))?;
        let source_index = u64::try_from(row)
            .map_err(|_| PlenoraError::Internal("indice sorgente non rappresentabile".into()))?;
        if u64::try_from(self.examples.len())
            .map_err(|_| PlenoraError::Internal("troppi esempi JSON".into()))?
            < Self::EXAMPLES_LIMIT
        {
            self.examples.push(RowDiagnosticExample {
                source_index,
                cause: cause.to_owned(),
                column: Some(column.to_owned()),
                key: None,
                write_state: None,
            });
        }
        Ok(())
    }

    /// `Err` con la diagnostica se almeno una riga e' stata rifiutata.
    fn verifica(self) -> Result<()> {
        if self.observed_total == 0 {
            return Ok(());
        }
        let report = RowDiagnostics {
            contract: ROW_DIAGNOSTICS_CONTRACT.to_owned(),
            scope: RowDiagnosticScope::Read,
            index_basis: ROW_DIAGNOSTICS_INDEX_BASIS.to_owned(),
            completeness: RowDiagnosticsCompleteness::Complete,
            knowledge_limits: None,
            observed_total: self.observed_total,
            total: Some(self.observed_total),
            input_total: None,
            counts: self.counts,
            examples_limit: Self::EXAMPLES_LIMIT,
            examples_truncated: self.observed_total > Self::EXAMPLES_LIMIT,
            examples: self.examples,
            diagnostic_state_counts: None,
            write_outcome: None,
        };
        Err(PlenoraError::DataMapping(
            "documenti JSON rifiutati; consultare row_diagnostics".into(),
        )
        .with_row_diagnostics(report))
    }
}

/// Appiattisce i documenti JSON di `column` in colonne `prefix + path`
/// (profondita' massima `max_level`).
///
/// Ogni colonna d'uscita e' `Utf8` nullable: una stringa JSON vale se
/// stessa, numeri e booleani il loro testo JSON, un array il testo JSON
/// compatto, un `null` la stringa vuota; un percorso assente, o una cella
/// nulla, da' null. Gli oggetti si attraversano, non si emettono.
///
/// # Errors
///
/// - `InvalidPlan`: `max_level` oltre 5; nome di output non valido o privo
///   del `prefix` atteso;
/// - `ResourceLimit`: colonne dell'ingresso piu' colonne prodotte oltre
///   `limits.max_columns`;
/// - `DataMapping`: numero non rappresentabile esattamente o chiave JSON riservata;
/// - `DataMapping` con diagnostica per riga: celle non nulle che non sono
///   JSON valido (`json.invalid_syntax`) o con radice non oggetto
///   (`json.root_not_object`), tutte contate;
/// - `Schema`: colonna `column` assente dallo schema; cella non
///   convertibile in testo (gli errori di `scalar_as_string`); gli errori
///   di `replace_or_append`.
// La raccolta completa dei rifiuti per riga rende la funzione una sequenza
// lineare sopra il limite di linee: nessuna complessita' logica aggiunta.
#[allow(clippy::too_many_lines)]
pub fn flatten_json(
    batch: &RecordBatch,
    config: &FlattenJson,
    limits: &Limits,
) -> Result<RecordBatch> {
    plenora_core::valida_arrow::batch(batch)?;
    crate::require_geometry_support(&batch.schema())?;
    if config.max_level > 5 {
        return Err(PlenoraError::InvalidPlan("max_level oltre 5".into()));
    }
    let index = crate::text_column_index(batch, &config.column)?;
    let source = batch.column(index);
    let prefix = if config.prefix.is_empty() {
        format!("{}_", config.column)
    } else {
        config.prefix.clone()
    };
    let targets = if config.output_columns.is_empty() {
        None
    } else {
        Some(JsonTargets::from_outputs(&config.output_columns, &prefix))
    };
    // Dopo il controllo lessicale esatto, il parsing valida e appiattisce.
    // Al primo rifiuto l'output non serve piu' (l'esito e' l'errore con la
    // diagnostica di tutte le righe rifiutate): le righe seguenti si
    // classificano soltanto. Un errore di `scalar_as_string` esce alla prima
    // riga che lo ha, anche dopo un rifiuto, perche' la conversione precede
    // il parsing della riga.
    let mut columns = PathColumns::default();
    let mut cells: Vec<(String, String)> = Vec::new();
    let mut rifiuti = RifiutiJson::new();
    let mut elabora = |row: usize, text: &str| -> Result<()> {
        verifica_numeri_json(text)?;
        let esito = if rifiuti.observed_total == 0 {
            flatten_row(
                text,
                config.max_level,
                targets.as_ref(),
                row,
                &mut cells,
                &mut columns,
            )
        } else {
            classifica_documento(text)
        };
        match esito {
            EsitoDocumento::Oggetto => Ok(()),
            EsitoDocumento::RadiceNonOggetto => {
                rifiuti.aggiungi(row, "json.root_not_object", &config.column)
            }
            EsitoDocumento::Invalido => {
                rifiuti.aggiungi(row, "json.invalid_syntax", &config.column)
            }
        }
    };
    if let Some(values) = source.as_any().downcast_ref::<StringArray>() {
        // Caso comune: documenti utf8 prestati senza copia (identico al
        // to_owned di scalar_as_string, compresa la gestione dei null).
        for (row, text) in values.iter().enumerate() {
            plenora_core::avanzamento::checkpoint(1)?;
            if let Some(text) = text {
                elabora(row, text)?;
            }
        }
    } else {
        for row in 0..batch.num_rows() {
            plenora_core::avanzamento::checkpoint(1)?;
            if let Some(text) = scalar_as_string(source.as_ref(), row)? {
                elabora(row, &text)?;
            }
        }
    }
    rifiuti.verifica()?;
    // Un valore annidato o un numero si riscrivono come testo JSON (un
    // `1e15` diventa `1000000000000000.0`): testo prodotto, entro
    // `max_string_bytes`.
    for valore in columns.columns.iter().flatten().flatten() {
        plenora_core::avanzamento::checkpoint(1)?;
        crate::verifica_testo_prodotto("flatten_json", valore.len(), limits)?;
    }
    // Colonne dense: null dove il path manca nella riga.
    for column in &mut columns.columns {
        plenora_core::avanzamento::checkpoint(1)?;
        column.resize(batch.num_rows(), None);
    }
    let keys: Vec<String> = if config.output_columns.is_empty() {
        let mut paths = columns.paths.clone();
        plenora_core::avanzamento::ordina_stabile(&mut paths, |a, b| Ok(a.cmp(b)))?;
        plenora_core::avanzamento::con_iter(paths, |visite_controllate| {
            visite_controllate
                .map(|key| format!("{prefix}{key}"))
                .collect()
        })?
    } else {
        config.output_columns.clone()
    };
    if batch.num_columns().saturating_add(keys.len()) > limits.max_columns {
        return Err(PlenoraError::ResourceLimit(
            "flatten_json supera max_columns".into(),
        ));
    }
    let mut result = batch.clone();
    for output in keys {
        plenora_core::avanzamento::checkpoint(1)?;
        validate_output_name(&output)?;
        let path = output.strip_prefix(&prefix).ok_or_else(|| {
            PlenoraError::InvalidPlan(format!("output {output} non inizia con prefix"))
        })?;
        let values: Vec<Option<&str>> = match columns.index.get(path) {
            Some(&id) => columns.columns[id]
                .iter()
                .map(|value| value.as_deref())
                .collect(),
            None => vec![None; batch.num_rows()],
        };
        result = replace_or_append(
            &result,
            &output,
            DataType::Utf8,
            true,
            Arc::new(StringArray::from(values)),
        )?;
    }
    Ok(result)
}

/// Statistica di `table.statistics`, calcolata sui valori non nulli del
/// gruppo; la colonna prodotta e' `<prefisso><nome>` (`count`, `min`, ...).
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stat {
    /// Numero di valori non nulli.
    Count,
    /// Minimo: su interi e `Decimal128` la cella minima nel tipo
    /// d'ingresso, altrimenti il primo in ordinamento `total_cmp`.
    Min,
    /// Massimo, come [`Stat::Min`].
    Max,
    /// Somma: esatta ed `Int64` sul dominio intero (errore oltre `i64`),
    /// altrimenti in `f64` nell'ordine delle righe.
    Sum,
    /// Somma diviso numero di valori (dalla somma esatta sul dominio
    /// intero).
    Mean,
    /// Quantile 0,5 con interpolazione lineare.
    Median,
    /// Deviazione standard campionaria (divisore `n - 1`); null con meno di
    /// due valori.
    Std,
    /// Varianza campionaria (divisore `n - 1`); null con meno di due valori.
    Var,
    /// Quantile 0,25 con interpolazione lineare.
    Q25,
    /// Quantile 0,75 con interpolazione lineare.
    Q75,
}

impl Stat {
    /// Il suffisso del nome d'uscita (`<prefisso><suffisso>`).
    #[must_use]
    pub const fn suffisso(&self) -> &'static str {
        match self {
            Self::Count => "count",
            Self::Min => "min",
            Self::Max => "max",
            Self::Sum => "sum",
            Self::Mean => "mean",
            Self::Median => "median",
            Self::Std => "std",
            Self::Var => "var",
            Self::Q25 => "q25",
            Self::Q75 => "q75",
        }
    }

    /// Tipo della colonna d'uscita sulla colonna di tipo `data_type`:
    /// autorita' di kernel e analisi. `sum` e' `Int64` sul dominio intero,
    /// `min`/`max` tengono il tipo d'ingresso su interi e decimali, il resto
    /// e' `Float64`.
    #[must_use]
    pub fn tipo_uscita(&self, data_type: &DataType) -> DataType {
        match self {
            Self::Sum => crate::float64_source::tipo_somma(data_type),
            Self::Min | Self::Max => crate::float64_source::tipo_estremo(data_type),
            Self::Count
            | Self::Mean
            | Self::Median
            | Self::Std
            | Self::Var
            | Self::Q25
            | Self::Q75 => DataType::Float64,
        }
    }
}

impl Statistics {
    /// I nomi d'uscita, uno per statistica: `<prefisso><suffisso>`, con
    /// prefisso `<column>_` se `output_prefix` e' vuoto. Validi e distinti
    /// (una statistica ripetuta si rifiuta, come ogni coppia di colonne
    /// prodotte insieme). La chiamano il kernel e l'analisi.
    ///
    /// # Errors
    ///
    /// `InvalidPlan` per un nome non valido o ripetuto.
    pub fn nomi_uscita(&self) -> Result<Vec<String>> {
        let prefisso = if self.output_prefix.is_empty() {
            format!("{}_", self.column)
        } else {
            self.output_prefix.clone()
        };
        let nomi = plenora_core::avanzamento::con_iter(self.stats.iter(), |visite_controllate| {
            visite_controllate
                .map(|stat| format!("{prefisso}{}", stat.suffisso()))
                .collect::<Vec<_>>()
        })?;
        for nome in &nomi {
            plenora_core::avanzamento::checkpoint(1)?;
            validate_output_name(nome)?;
        }
        crate::verifica_nomi_distinti("statistics", nomi.iter().map(String::as_str))?;
        Ok(nomi)
    }
}

fn default_stats() -> Vec<Stat> {
    vec![
        Stat::Count,
        Stat::Min,
        Stat::Max,
        Stat::Mean,
        Stat::Median,
        Stat::Std,
    ]
}

/// Config di `table.statistics`: statistiche per gruppo ripetute su ogni
/// riga.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Statistics {
    /// Colonna numerica dei valori.
    pub column: String,
    /// Colonna dei gruppi, letta come testo (le celle nulle formano un
    /// gruppo); assente, un gruppo solo.
    #[serde(default, deserialize_with = "crate::mai_null")]
    pub group_by: Option<String>,
    /// Statistiche, una colonna `Float64` ciascuna nell'ordine scritto;
    /// default `count`, `min`, `max`, `mean`, `median`, `std`.
    #[serde(default = "default_stats")]
    pub stats: Vec<Stat>,
    /// Prefisso dei nomi d'uscita; vuoto (default) vale `<column>_`.
    #[serde(default)]
    pub output_prefix: String,
}

impl Statistics {
    /// Una statistica ripetuta in `stats` scriverebbe due volte la stessa
    /// colonna, e la prima non avrebbe effetto; `stats` vuoto non produce
    /// nulla. Entrambi si rifiutano. La chiamano il kernel e l'analisi dei
    /// contratti.
    ///
    /// # Errors
    ///
    /// `InvalidPlan` per `stats` vuoto o con una statistica ripetuta.
    pub fn verifica_parametri(&self) -> Result<()> {
        if self.stats.is_empty() {
            return Err(PlenoraError::InvalidPlan(
                "stats vuoto: nessuna colonna prodotta".into(),
            ));
        }
        for (posizione, stat) in self.stats.iter().enumerate() {
            plenora_core::avanzamento::checkpoint(1)?;
            let discriminante = std::mem::discriminant(stat);
            if self.stats[..posizione]
                .iter()
                .any(|prima| std::mem::discriminant(prima) == discriminante)
            {
                return Err(PlenoraError::InvalidPlan(
                    "statistica ripetuta in stats: la prima non avrebbe effetto".into(),
                ));
            }
        }
        Ok(())
    }
}

fn quantile(sorted: &[f64], q: f64) -> Option<f64> {
    if sorted.is_empty() {
        return None;
    }
    let position = q * (sorted.len() - 1).to_f64()?;
    let low = position.floor().to_usize()?;
    let high = position.ceil().to_usize()?;
    Some(if low == high {
        sorted[low]
    } else {
        // Niente mul_add/FMA: la fusione cambia l'arrotondamento IEEE, e il
        // risultato dipenderebbe dalla piattaforma; la forma non fusa e' il
        // contratto numerico.
        #[allow(clippy::suboptimal_flops)]
        let interpolated = (sorted[high] - sorted[low]) * (position - low.to_f64()?) + sorted[low];
        interpolated
    })
}

/// Statistiche di un gruppo calcolate una sola volta: un sort unico (se
/// richiesto da min/max/quantili) e momenti (somma, media, varianza) in
/// singola passata.
///
/// Replica bit per bit il percorso generico: stesse operazioni f64 nello
/// stesso ordine.
fn group_statistics(
    values: &[f64],
    stats: &[Stat],
    media_esatta: Option<f64>,
) -> Result<Vec<Option<f64>>> {
    let count = values.len().to_f64();
    if values.is_empty() {
        return Ok(stats
            .iter()
            .map(|stat| {
                if matches!(stat, Stat::Count) {
                    count
                } else {
                    None
                }
            })
            .collect());
    }
    // Il percorso generico valuta `values.len().to_f64()?` prima di ogni
    // statistica diversa da Count: se fallisce, tutte (tranne Count) sono null.
    let Some(len) = count else {
        return Ok(stats.iter().map(|_| None).collect());
    };
    let sum: f64 = plenora_core::avanzamento::con_iter(values, |it| it.sum())?;
    // Sul dominio intero la media viene dalla somma esatta: la somma in f64
    // arrotonda a ogni passo oltre 2^53.
    let mean = media_esatta.unwrap_or(sum / len);
    let sorted = stats
        .iter()
        .any(|stat| {
            matches!(
                stat,
                Stat::Min | Stat::Max | Stat::Median | Stat::Q25 | Stat::Q75
            )
        })
        .then(|| {
            let mut sorted = plenora_core::avanzamento::raccogli(values.iter().copied())?;
            plenora_core::avanzamento::ordina_stabile(&mut sorted, |a, b| Ok(a.total_cmp(b)))?;
            Ok::<_, PlenoraError>(sorted)
        })
        .transpose()?;
    let variance = if values.len() >= 2
        && stats
            .iter()
            .any(|stat| matches!(stat, Stat::Var | Stat::Std))
    {
        (values.len() - 1)
            .to_f64()
            .map(|denominator| {
                plenora_core::avanzamento::con_iter(values, |it| {
                    it.map(|v| (v - mean).powi(2)).sum::<f64>() / denominator
                })
            })
            .transpose()?
    } else {
        None
    };
    Ok(stats
        .iter()
        .map(|stat| match stat {
            Stat::Count => Some(len),
            Stat::Min => sorted.as_ref().and_then(|sorted| sorted.first().copied()),
            Stat::Max => sorted.as_ref().and_then(|sorted| sorted.last().copied()),
            Stat::Sum => Some(sum),
            Stat::Mean => Some(mean),
            Stat::Median => sorted.as_ref().and_then(|sorted| quantile(sorted, 0.5)),
            Stat::Q25 => sorted.as_ref().and_then(|sorted| quantile(sorted, 0.25)),
            Stat::Q75 => sorted.as_ref().and_then(|sorted| quantile(sorted, 0.75)),
            Stat::Var => variance,
            Stat::Std => variance.map(f64::sqrt),
        })
        .collect())
}

/// Aggiunge le colonne di statistiche `prefix + nome` (count, min, max,
/// ...) sui valori di `column`, opzionalmente per gruppi di `group_by`.
///
/// Ogni riga riceve le statistiche del proprio gruppo; un gruppo senza
/// valori non nulli ha tutte le statistiche nulle, `count` compreso. Tipi
/// d'uscita: [`Stat::tipo_uscita`]. Sul dominio intero `sum` e' esatta
/// (`Int64`), la media parte dalla somma esatta, varianza e deviazione dagli
/// scarti esatti;
/// `min`/`max` su interi e decimali tengono la cella esatta. Il resto passa
/// da `scalar_as_f64_rounded` (arrotondamento dichiarato: l'uscita e'
/// `Float64` per contratto). Le statistiche sono distinte
/// ([`Statistics::nomi_uscita`]).
///
/// # Errors
///
/// - `Schema`: colonna `column` o `group_by` assente dallo schema; valore
///   non convertibile in numero o gruppo non convertibile in testo (gli
///   errori di `scalar_as_f64_rounded` e `scalar_as_string`); gli errori di
///   `replace_or_append`;
/// - `InvalidPlan`: statistica ripetuta o nome d'uscita non valido;
/// - `DataMapping`: una somma intera oltre la gamma di `Int64`.
// Letture, statistiche per gruppo e colonne d'uscita per tipo: una passata
// lineare, lunga per costruzione.
#[allow(clippy::too_many_lines)]
pub fn statistics(batch: &RecordBatch, config: &Statistics) -> Result<RecordBatch> {
    plenora_core::valida_arrow::batch(batch)?;
    crate::require_geometry_support(&batch.schema())?;
    config.verifica_parametri()?;
    let nomi = config.nomi_uscita()?;
    let value_index = column_index(batch, &config.column)?;
    let group_index = config
        .group_by
        .as_deref()
        .map(|name| column_index(batch, name))
        .transpose()?;
    // Passata unica con interning delle chiavi: ogni gruppo e' aggregato una
    // sola volta.
    let mut groups: Vec<Vec<f64>> = Vec::new();
    let mut row_group: Vec<usize> = Vec::with_capacity(batch.num_rows());
    if let Some(group_index) = group_index {
        let mut intern: HashMap<Option<String>, usize> = HashMap::new();
        let group_column = batch.column(group_index);
        let value_column = batch.column(value_index);
        for row in 0..batch.num_rows() {
            plenora_core::avanzamento::checkpoint(1)?;
            let key = crate::scalar_partition_key(group_column.as_ref(), row)?;
            let value = scalar_as_f64_rounded(value_column.as_ref(), row)?;
            let id = *intern.entry(key).or_insert_with(|| {
                groups.push(Vec::new());
                groups.len() - 1
            });
            row_group.push(id);
            if let Some(value) = value {
                groups[id].push(value);
            }
        }
    } else {
        groups.push(Vec::new());
        let value_column = batch.column(value_index);
        for row in 0..batch.num_rows() {
            plenora_core::avanzamento::checkpoint(1)?;
            if let Some(value) = scalar_as_f64_rounded(value_column.as_ref(), row)? {
                groups[0].push(value);
            }
            row_group.push(0);
        }
    }
    // Gruppi con tutti i valori null: il percorso generico non li inserisce
    // nella mappa, quindi ogni statistica (Count incluso) e' null.
    // Letture esatte per gruppo: somma sul dominio intero, riga degli
    // estremi su interi e decimali.
    let value_column = batch.column(value_index);
    if plenora_core::avanzamento::con_iter(config.stats.iter(), |visite_controllate| {
        visite_controllate.any(|stat| matches!(stat, Stat::Sum))
    })? {
        crate::float64_source::verifica_somma(value_column.data_type())?;
    }
    let esatta = crate::float64_source::ColonnaEsatta::new(value_column);
    let intera = matches!(
        esatta,
        Some(crate::float64_source::ColonnaEsatta::Intera(_))
    );
    let mut somme = vec![crate::float64_source::SommaEsatta::default(); groups.len()];
    let mut interi_del_gruppo: Vec<Vec<i128>> = vec![Vec::new(); groups.len()];
    let mut minimi: Vec<Option<(usize, i128)>> = vec![None; groups.len()];
    let mut massimi: Vec<Option<(usize, i128)>> = vec![None; groups.len()];
    if let Some(esatta) = &esatta {
        for (row, gruppo) in row_group.iter().enumerate() {
            plenora_core::avanzamento::checkpoint(1)?;
            let Some(valore) = esatta.value(row) else {
                continue;
            };
            if intera {
                somme[*gruppo].aggiungi(valore)?;
                interi_del_gruppo[*gruppo].push(valore);
            }
            minimi[*gruppo] =
                crate::float64_source::ColonnaEsatta::aggiorna(minimi[*gruppo], row, valore, false);
            massimi[*gruppo] =
                crate::float64_source::ColonnaEsatta::aggiorna(massimi[*gruppo], row, valore, true);
        }
    }
    let group_stats: Vec<Vec<Option<f64>>> =
        plenora_core::avanzamento::con_iter(groups.iter(), |visite_controllate| {
            visite_controllate
                .zip(&somme)
                .map(|(values, somma)| {
                    if values.is_empty() {
                        Ok(vec![None; config.stats.len()])
                    } else {
                        group_statistics(values, &config.stats, somma.media().filter(|_| intera))
                    }
                })
                .collect::<Result<Vec<_>>>()
        })??;
    let mut result = batch.clone();
    for ((position, stat), name) in config.stats.iter().enumerate().zip(&nomi) {
        plenora_core::avanzamento::checkpoint(1)?;
        let tipo = stat.tipo_uscita(value_column.data_type());
        let values: ArrayRef = match stat {
            Stat::Sum if intera => Arc::new(Int64Array::from(
                plenora_core::avanzamento::con_iter(row_group.iter(), |visite_controllate| {
                    visite_controllate
                        .map(|&id| {
                            let del_gruppo = &somme[id];
                            (del_gruppo.valori() > 0)
                                .then(|| del_gruppo.in_int64())
                                .transpose()
                        })
                        .collect::<Result<Vec<_>>>()
                })??,
            )),
            Stat::Min | Stat::Max if esatta.is_some() => {
                let estremi = if matches!(stat, Stat::Min) {
                    &minimi
                } else {
                    &massimi
                };
                let righe =
                    plenora_core::avanzamento::con_iter(row_group.iter(), |visite_controllate| {
                        visite_controllate
                            .map(|&id| estremi[id].map(|(riga, _)| riga))
                            .collect::<Vec<_>>()
                    })?;
                crate::float64_source::prendi_righe(value_column, &righe)?
            }
            // Varianza campionaria degli interi dagli scarti esatti.
            Stat::Var | Stat::Std if intera => {
                let per_gruppo = plenora_core::avanzamento::con_iter(
                    interi_del_gruppo.iter(),
                    |visite_controllate| {
                        visite_controllate
                            .map(|valori| {
                                crate::float64_source::varianza_intera(valori, 1).map(|varianza| {
                                    varianza.map(|varianza| {
                                        if matches!(stat, Stat::Std) {
                                            varianza.sqrt()
                                        } else {
                                            varianza
                                        }
                                    })
                                })
                            })
                            .collect::<Result<Vec<_>>>()
                    },
                )??;
                Arc::new(Float64Array::from(plenora_core::avanzamento::con_iter(
                    row_group.iter(),
                    |visite_controllate| {
                        visite_controllate
                            .map(|&id| per_gruppo[id])
                            .collect::<Vec<_>>()
                    },
                )?))
            }
            _ => Arc::new(Float64Array::from(plenora_core::avanzamento::con_iter(
                row_group.iter(),
                |visite_controllate| {
                    visite_controllate
                        .map(|&id| group_stats[id][position])
                        .collect::<Vec<_>>()
                },
            )?)),
        };
        result = replace_or_append(&result, name, tipo, true, values)?;
    }
    Ok(result)
}

/// Config di `table.sample`: campione pseudocasuale deterministico.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Sample {
    /// Righe del campione (default 100, [`Sample::righe`]); non ammesso
    /// insieme a `fraction`, che lo renderebbe senza effetto.
    #[serde(default, deserialize_with = "crate::mai_null")]
    pub n: Option<usize>,
    /// Frazione delle righe, da 0 a 1 compresi; esclude `n`.
    #[serde(default, deserialize_with = "crate::mai_null")]
    pub fraction: Option<f64>,
    /// Seme del generatore; assente, `0x9e37_79b9_7f4a_7c15`. `0` e `1`
    /// danno lo stesso campione.
    #[serde(default, deserialize_with = "crate::mai_null")]
    pub random_state: Option<u64>,
    /// Colonna degli strati, letta come testo; ogni strato contribuisce
    /// almeno una riga.
    #[serde(default, deserialize_with = "crate::mai_null")]
    pub stratify_column: Option<String>,
}

const DEFAULT_SAMPLE_N: usize = 100;

impl Sample {
    /// Righe chieste senza `fraction`: `n`, o 100 se assente.
    #[must_use]
    pub fn righe(&self) -> usize {
        self.n.unwrap_or(DEFAULT_SAMPLE_N)
    }

    /// Regole sulla sola config, condivise da kernel e analisi dei
    /// contratti: `fraction` in `0..=1`; `n` e `fraction` insieme si
    /// rifiutano (`fraction` renderebbe `n` senza effetto); `random_state`
    /// senza strati con un campione sempre vuoto (`n = 0` o `fraction = 0`)
    /// non ha effetto e si rifiuta. Con gli strati ogni strato da' almeno una
    /// riga, quindi il seme conta anche li'.
    ///
    /// # Errors
    ///
    /// `InvalidPlan` per ciascuna delle regole.
    pub fn verifica_parametri(&self) -> Result<()> {
        if self
            .fraction
            .is_some_and(|fraction| !(0.0..=1.0).contains(&fraction))
        {
            return Err(PlenoraError::InvalidPlan("fraction fuori 0..=1".into()));
        }
        if self.n.is_some() && self.fraction.is_some() {
            return Err(PlenoraError::InvalidPlan(
                "n e fraction insieme: con fraction n non ha effetto".into(),
            ));
        }
        let sempre_vuoto = self
            .fraction
            .map_or_else(|| self.righe() == 0, |fraction| fraction == 0.0);
        if self.random_state.is_some() && self.stratify_column.is_none() && sempre_vuoto {
            return Err(PlenoraError::InvalidPlan(
                "random_state non ha effetto su un campione sempre vuoto".into(),
            ));
        }
        Ok(())
    }
}

fn shuffle(rows: &mut [usize], seed: u64) -> Result<()> {
    let mut state = seed.max(1);
    for index in (1..rows.len()).rev() {
        plenora_core::avanzamento::checkpoint(1)?;
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        let bound = u64::try_from(index + 1).unwrap_or(u64::MAX);
        let target = usize::try_from(state % bound).unwrap_or(0);
        rows.swap(index, target);
    }
    Ok(())
}

/// Quota intera esatta: il prodotto di due usize entra in u128 sui target supportati.
fn stratified_count(requested: usize, group: usize, total: usize) -> Result<usize> {
    let count = (requested as u128) * (group as u128) / (total.max(1) as u128);
    usize::try_from(count)
        .map_err(|_| PlenoraError::ResourceLimit("campione non rappresentabile".into()))
}

/// Campione casuale deterministico delle righe (dimensione `n` o
/// `fraction`, mai entrambi; opzionalmente stratificato su
/// `stratify_column`).
///
/// Senza strati: `min(n, righe)` righe o `round(righe * fraction)`,
/// nell'ordine di un rimescolamento Fisher-Yates con xorshift64 dal seme.
/// Con strati: per ogni strato, nell'ordine dei testi (il null per primo),
/// `floor(n * s / righe)` o `floor(s * fraction)` righe del suo
/// rimescolamento, almeno una e al piu' `s`.
///
/// # Errors
///
/// - `InvalidPlan`: le regole di [`Sample::verifica_parametri`] (`fraction`
///   fuori da 0..=1, `n` con `fraction`, `random_state` senza effetto);
/// - `ResourceLimit`: dimensioni di gruppo, dataset o campione non
///   rappresentabili; indice di riga oltre `u32` (`select_rows`);
/// - `Schema`: colonna `stratify_column` assente dallo schema; gli errori
///   di `scalar_as_string`;
/// - `DataMapping` (`arrow error: …`): errore Arrow della `take` in `select_rows`.
pub fn sample(batch: &RecordBatch, config: &Sample) -> Result<RecordBatch> {
    plenora_core::valida_arrow::batch(batch)?;
    crate::require_geometry_support(&batch.schema())?;
    config.verifica_parametri()?;
    if config.fraction.is_some() && (batch.num_rows() as u128) > (1_u128 << 53) {
        return Err(PlenoraError::ResourceLimit(
            "sample: conteggio oltre il dominio esatto della frazione".into(),
        ));
    }
    let seed = config.random_state.unwrap_or(0x9e37_79b9_7f4a_7c15);
    let mut selected = Vec::new();
    if let Some(column) = &config.stratify_column {
        let index = column_index(batch, column)?;
        let mut groups: BTreeMap<Option<String>, Vec<usize>> = BTreeMap::new();
        for row in 0..batch.num_rows() {
            plenora_core::avanzamento::checkpoint(1)?;
            groups
                .entry(crate::scalar_partition_key(
                    batch.column(index).as_ref(),
                    row,
                )?)
                .or_default()
                .push(row);
        }
        for (offset, rows) in groups.values_mut().enumerate() {
            plenora_core::avanzamento::checkpoint(1)?;
            shuffle(
                rows,
                seed.wrapping_add(u64::try_from(offset).unwrap_or(u64::MAX)),
            )?;
            let count =
                match config.fraction {
                    None => stratified_count(config.righe(), rows.len(), batch.num_rows())?,
                    Some(fraction) => (rows.len().to_f64().ok_or_else(|| {
                        PlenoraError::ResourceLimit("gruppo troppo grande".into())
                    })? * fraction)
                        .floor()
                        .to_usize()
                        .ok_or_else(|| {
                            PlenoraError::ResourceLimit("campione non rappresentabile".into())
                        })?,
                }
                .max(1)
                .min(rows.len());
            selected.extend_from_slice(&rows[..count]);
        }
    } else {
        selected = plenora_core::avanzamento::raccogli(0..batch.num_rows())?;
        shuffle(&mut selected, seed)?;
        let count = match config.fraction {
            None => config.righe(),
            Some(fraction) => (batch
                .num_rows()
                .to_f64()
                .ok_or_else(|| PlenoraError::ResourceLimit("dataset troppo grande".into()))?
                * fraction)
                .round()
                .to_usize()
                .ok_or_else(|| {
                    PlenoraError::ResourceLimit("campione non rappresentabile".into())
                })?,
        }
        .min(batch.num_rows());
        selected.truncate(count);
    }
    select_rows(batch, &selected)
}

#[deny(clippy::disallowed_methods)]
#[cfg(test)]
mod tests {
    use plenora_core::arrow::array::{Array, Int64Array};
    use plenora_core::arrow::schema::{Field, Schema};

    use super::*;

    #[test]
    fn quota_stratificata_esatta_contro_oracolo() {
        for total in 1_usize..80 {
            for group in 0..=total {
                for requested in 0..100 {
                    assert_eq!(
                        stratified_count(requested, group, total).unwrap(),
                        requested * group / total
                    );
                }
            }
        }
        if let Ok(n) = usize::try_from(1_u64 << 32) {
            assert_eq!(stratified_count(n, n, n).unwrap(), n);
        }
        assert_eq!(
            stratified_count(usize::MAX, usize::MAX, usize::MAX).unwrap(),
            usize::MAX
        );
    }

    use crate::test_support::single_column_batch;

    // ------------------------------------------------------------------
    // Oracoli: implementazioni di riferimento indipendenti per i
    // test di equivalenza byte-identica (schema, valori, null, bit f64,
    // ordine righe, errori).
    // ------------------------------------------------------------------

    fn oracle_statistic(values: &[f64], stat: &Stat) -> Option<f64> {
        oracle_statistic_con_media(values, stat, None)
    }

    /// Come `oracle_statistic`, con la media data (dalla somma esatta sul
    /// dominio intero) invece di quella della somma in f64.
    fn oracle_statistic_con_media(values: &[f64], stat: &Stat, media: Option<f64>) -> Option<f64> {
        if matches!(stat, Stat::Count) {
            return values.len().to_f64();
        }
        if values.is_empty() {
            return None;
        }
        let sum: f64 = values.iter().sum();
        let mean = media.unwrap_or(sum / values.len().to_f64()?);
        let mut sorted = values.to_vec();
        sorted.sort_by(f64::total_cmp);
        Some(match stat {
            Stat::Min => sorted[0],
            Stat::Max => *sorted.last()?,
            Stat::Sum => sum,
            Stat::Mean => mean,
            Stat::Median => quantile(&sorted, 0.5)?,
            Stat::Q25 => quantile(&sorted, 0.25)?,
            Stat::Q75 => quantile(&sorted, 0.75)?,
            Stat::Var | Stat::Std => {
                if values.len() < 2 {
                    return None;
                }
                let variance = values.iter().map(|v| (v - mean).powi(2)).sum::<f64>()
                    / (values.len() - 1).to_f64()?;
                if matches!(stat, Stat::Std) {
                    variance.sqrt()
                } else {
                    variance
                }
            }
            Stat::Count => unreachable!(),
        })
    }

    // Oracolo: un ramo per famiglia di tipo d'uscita, lungo per costruzione.
    #[allow(clippy::too_many_lines)]
    fn oracle_statistics(batch: &RecordBatch, config: &Statistics) -> Result<RecordBatch> {
        // Regola condivisa sulla config (`stats` vuoto o ripetuto), non
        // oracolata.
        config.verifica_parametri()?;
        let value_index = column_index(batch, &config.column)?;
        let group_index = config
            .group_by
            .as_deref()
            .map(|name| column_index(batch, name))
            .transpose()?;
        let mut groups: HashMap<Option<String>, Vec<f64>> = HashMap::new();
        // Sul dominio intero: gli interi esatti (i128) e le righe di ogni
        // gruppo; sui tipi a estremo esatto, le righe per scegliere gli
        // estremi con il comparatore del sort.
        let colonna = batch.column(value_index);
        if config.stats.iter().any(|stat| matches!(stat, Stat::Sum)) {
            crate::float64_source::verifica_somma(colonna.data_type())?;
        }
        let su_interi = crate::float64_source::dominio_intero(colonna.data_type());
        let esatta = crate::float64_source::estremo_esatto(colonna.data_type());
        let mut esatti_del_gruppo: HashMap<Option<String>, Vec<i128>> = HashMap::new();
        let mut righe: HashMap<Option<String>, Vec<usize>> = HashMap::new();
        for row in 0..batch.num_rows() {
            let key = group_index
                .map(|index| crate::scalar_partition_key(batch.column(index).as_ref(), row))
                .transpose()?
                .flatten();
            if let Some(value) = scalar_as_f64_rounded(batch.column(value_index).as_ref(), row)? {
                groups.entry(key.clone()).or_default().push(value);
                righe.entry(key.clone()).or_default().push(row);
                if su_interi {
                    let valore_esatto = match crate::scalar_as_numero(colonna.as_ref(), row)? {
                        Some((_, NumericBound::I64(intero))) => i128::from(intero),
                        Some((_, NumericBound::U64(intero))) => i128::from(intero),
                        _ => panic!("valore non intero nel dominio intero"),
                    };
                    esatti_del_gruppo
                        .entry(key)
                        .or_default()
                        .push(valore_esatto);
                }
            }
        }
        let prefix = if config.output_prefix.is_empty() {
            format!("{}_", config.column)
        } else {
            config.output_prefix.clone()
        };
        let mut result = batch.clone();
        for stat in &config.stats {
            let suffix = match stat {
                Stat::Count => "count",
                Stat::Min => "min",
                Stat::Max => "max",
                Stat::Sum => "sum",
                Stat::Mean => "mean",
                Stat::Median => "median",
                Stat::Std => "std",
                Stat::Var => "var",
                Stat::Q25 => "q25",
                Stat::Q75 => "q75",
            };
            let name = format!("{prefix}{suffix}");
            let chiavi = (0..batch.num_rows())
                .map(|row| {
                    group_index
                        .map(|index| crate::scalar_partition_key(batch.column(index).as_ref(), row))
                        .transpose()
                        .map(Option::flatten)
                })
                .collect::<Result<Vec<_>>>()?;
            if matches!(stat, Stat::Sum) && su_interi {
                let values = chiavi
                    .iter()
                    .map(|key| {
                        esatti_del_gruppo
                            .get(key)
                            .map(|valori| {
                                i64::try_from(valori.iter().sum::<i128>()).map_err(|_| {
                                    PlenoraError::DataMapping(
                                        "somma intera oltre la gamma di Int64".into(),
                                    )
                                })
                            })
                            .transpose()
                    })
                    .collect::<Result<Vec<_>>>()?;
                result = replace_or_append(
                    &result,
                    &name,
                    DataType::Int64,
                    true,
                    Arc::new(Int64Array::from(values)),
                )?;
                continue;
            }
            if matches!(stat, Stat::Min | Stat::Max) && esatta {
                let mut indici = Vec::new();
                for key in &chiavi {
                    let mut scelta: Option<usize> = None;
                    for riga in righe.get(key).into_iter().flatten() {
                        let meglio = match scelta {
                            None => true,
                            Some(corrente) => {
                                let ordine = crate::aggregation::compare_cells_typed(
                                    colonna, *riga, colonna, corrente,
                                )?;
                                if matches!(stat, Stat::Max) {
                                    ordine == Ordering::Greater
                                } else {
                                    ordine == Ordering::Less
                                }
                            }
                        };
                        if meglio {
                            scelta = Some(*riga);
                        }
                    }
                    indici.push(scelta.map(|riga| u32::try_from(riga).expect("u32")));
                }
                let values = plenora_core::arrow::select::take::take(
                    colonna.as_ref(),
                    &plenora_core::arrow::array::UInt32Array::from(indici),
                    None,
                )?;
                result =
                    replace_or_append(&result, &name, colonna.data_type().clone(), true, values)?;
                continue;
            }
            let values = chiavi
                .iter()
                .map(|key| {
                    #[allow(clippy::cast_precision_loss)]
                    let media = esatti_del_gruppo
                        .get(key)
                        .filter(|_| su_interi)
                        .map(|valori| valori.iter().sum::<i128>() as f64 / valori.len() as f64);
                    if su_interi && matches!(stat, Stat::Var | Stat::Std) {
                        // Scarti esatti (n x - S) / n, divisore n - 1.
                        let valori = esatti_del_gruppo.get(key)?;
                        if valori.len() < 2 {
                            return None;
                        }
                        let n = valori.len() as i128;
                        let totale = valori.iter().sum::<i128>();
                        #[allow(clippy::cast_precision_loss)]
                        let varianza = valori
                            .iter()
                            .map(|valore| {
                                let scarto = (*valore * n - totale) as f64 / valori.len() as f64;
                                scarto * scarto
                            })
                            .sum::<f64>()
                            / (valori.len() - 1) as f64;
                        return Some(if matches!(stat, Stat::Std) {
                            varianza.sqrt()
                        } else {
                            varianza
                        });
                    }
                    groups
                        .get(key)
                        .and_then(|values| oracle_statistic_con_media(values, stat, media))
                })
                .collect::<Vec<_>>();
            result = replace_or_append(
                &result,
                &name,
                DataType::Float64,
                true,
                Arc::new(Float64Array::from(values)),
            )?;
        }
        Ok(result)
    }

    pub(super) fn oracle_flatten_json(
        batch: &RecordBatch,
        config: &FlattenJson,
        limits: &Limits,
    ) -> Result<RecordBatch> {
        if config.max_level > 5 {
            return Err(PlenoraError::InvalidPlan("max_level oltre 5".into()));
        }
        let index = column_index(batch, &config.column)?;
        let source = batch.column(index);
        let prefix = if config.prefix.is_empty() {
            format!("{}_", config.column)
        } else {
            config.prefix.clone()
        };
        let rows = (0..batch.num_rows())
            .map(|row| {
                let text = scalar_as_string(source.as_ref(), row)?;
                if let Some(text) = &text {
                    verifica_numeri_json(text)?;
                }
                let parsed = text
                    .and_then(|text| serde_json::from_str::<Value>(&text).ok())
                    .unwrap_or_else(|| Value::Object(serde_json::Map::new()));
                let mut values = BTreeMap::new();
                flatten(&parsed, "", 0, config.max_level, &mut values);
                Ok(values)
            })
            .collect::<Result<Vec<BTreeMap<String, String>>>>()?;
        let keys: Vec<String> = if config.output_columns.is_empty() {
            let mut keys = rows
                .iter()
                .flat_map(|row| row.keys().cloned())
                .collect::<Vec<_>>();
            plenora_core::avanzamento::ordina_stabile(&mut keys, |a, b| Ok(a.cmp(b)))?;
            keys.dedup();
            keys.into_iter()
                .map(|key| format!("{prefix}{key}"))
                .collect()
        } else {
            config.output_columns.clone()
        };
        if batch.num_columns().saturating_add(keys.len()) > limits.max_columns {
            return Err(PlenoraError::ResourceLimit(
                "flatten_json supera max_columns".into(),
            ));
        }
        let mut result = batch.clone();
        for output in keys {
            validate_output_name(&output)?;
            let path = output.strip_prefix(&prefix).ok_or_else(|| {
                PlenoraError::InvalidPlan(format!("output {output} non inizia con prefix"))
            })?;
            let values = rows
                .iter()
                .map(|row| row.get(path).cloned())
                .collect::<Vec<_>>();
            result = replace_or_append(
                &result,
                &output,
                DataType::Utf8,
                true,
                Arc::new(StringArray::from(values)),
            )?;
        }
        Ok(result)
    }

    // ------------------------------------------------------------------
    // Helper di equivalenza rigorosa: schema, null mask, bit f64, ordine.
    // ------------------------------------------------------------------

    fn assert_batch_identical(fast: &RecordBatch, oracle: &RecordBatch) {
        assert_eq!(fast.schema(), oracle.schema(), "schema diverso");
        assert_eq!(fast.num_rows(), oracle.num_rows(), "righe diverse");
        for (index, field) in fast.schema().fields().iter().enumerate() {
            let left = fast.column(index);
            let right = oracle.column(index);
            if field.data_type() == &DataType::Float64 {
                let left = left
                    .as_any()
                    .downcast_ref::<Float64Array>()
                    .expect("colonna f64");
                let right = right
                    .as_any()
                    .downcast_ref::<Float64Array>()
                    .expect("colonna f64");
                assert_eq!(
                    left.len(),
                    right.len(),
                    "lunghezza colonna {}",
                    field.name()
                );
                for row in 0..left.len() {
                    assert_eq!(
                        left.is_null(row),
                        right.is_null(row),
                        "null diverso: colonna {} riga {row}",
                        field.name()
                    );
                    if !left.is_null(row) {
                        assert_eq!(
                            left.value(row).to_bits(),
                            right.value(row).to_bits(),
                            "bit f64 diversi: colonna {} riga {row}",
                            field.name()
                        );
                    }
                }
            } else {
                assert_eq!(left, right, "colonna {} diversa", field.name());
            }
        }
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "Solo diagnostica nel ramo panic della comparazione differenziale completa."
    )]
    fn assert_statistics_equiv(batch: &RecordBatch, config: &Statistics) {
        let fast = statistics(batch, config).map_err(|err| format!("{err:?}"));
        let oracle = oracle_statistics(batch, config).map_err(|err| format!("{err:?}"));
        match (fast, oracle) {
            (Ok(fast), Ok(oracle)) => assert_batch_identical(&fast, &oracle),
            (Err(fast), Err(oracle)) => assert_eq!(fast, oracle),
            (fast, oracle) => panic!(
                "statistics: fast/oracolo divergono (fast ok={}, oracolo ok={})",
                fast.is_ok(),
                oracle.is_ok()
            ),
        }
    }

    /// Confronta due rappresentazioni decimali come segno, cifre e potenza
    /// di dieci; non passa dalle conversioni numeriche del kernel.
    fn decimale_del_corpus(testo: &str) -> (bool, String, i64) {
        let negativo = testo.starts_with('-');
        let testo = testo.trim_start_matches('-');
        let (mantissa, esponente) = testo.split_once(['e', 'E']).map_or((testo, 0), |(m, e)| {
            (m, e.parse::<i64>().expect("esponente fixture"))
        });
        let frazione = mantissa.split_once('.').map_or(0, |(_, f)| f.len());
        let cifre = mantissa.replace('.', "");
        let senza_zeri = cifre.trim_start_matches('0');
        if senza_zeri.is_empty() {
            return (false, "0".into(), 0);
        }
        let significative = senza_zeri.trim_end_matches('0');
        let scala = esponente - i64::try_from(frazione).unwrap()
            + i64::try_from(senza_zeri.len() - significative.len()).unwrap();
        (negativo, significative.to_owned(), scala)
    }

    /// Legge tutti i token numerici, anche nei campi duplicati che il DOM
    /// JSON perderebbe. Le stringhe e i loro escape non sono numeri.
    fn numeri_del_corpus_esatti(testo: &str) -> bool {
        let mut in_stringa = false;
        let mut escape = false;
        let mut inizio = None;
        let mut token = Vec::new();
        for (i, carattere) in testo
            .char_indices()
            .chain(std::iter::once((testo.len(), ' ')))
        {
            if in_stringa {
                if escape {
                    escape = false;
                } else if carattere == '\\' {
                    escape = true;
                } else if carattere == '"' {
                    in_stringa = false;
                }
            } else if carattere == '"' {
                if let Some(a) = inizio.take() {
                    token.push(&testo[a..i]);
                }
                in_stringa = true;
            } else if carattere.is_ascii_digit()
                || (inizio.is_some() && matches!(carattere, '.' | 'e' | 'E' | '+' | '-'))
                || carattere == '-'
            {
                inizio.get_or_insert(i);
            } else if let Some(a) = inizio.take() {
                token.push(&testo[a..i]);
            }
        }
        token.into_iter().all(|t| {
            let Ok(n) = serde_json::from_str::<serde_json::Number>(t) else {
                return true;
            };
            let riscritto = n.to_string();
            if t.contains(['e', 'E']) && riscritto.contains(['e', 'E']) {
                // Il corpus usa solo potenze di dieci nella forma breve.
                // Altre mantisse esponenziali richiedono un atteso dedicato.
                assert_eq!(t.split(['e', 'E']).next(), Some("1"));
            }
            decimale_del_corpus(t) == decimale_del_corpus(&riscritto)
        })
    }

    // La matrice verifica in ordine configurazione, lessico e diagnostica.
    #[allow(clippy::too_many_lines)]
    fn assert_flatten_equiv(batch: &RecordBatch, config: &FlattenJson, limits: &Limits) {
        use plenora_core::{ErrorCategory, ErrorPhase};
        let fast = flatten_json(batch, config, limits);
        if config.max_level > 5 {
            assert_rifiuto!(fast, ErrorCategory::InvalidPlan, ErrorPhase::Validate);
            return;
        }
        let Some(source) = batch.column_by_name(&config.column) else {
            assert_rifiuto!(fast, ErrorCategory::Schema, ErrorPhase::Validate);
            return;
        };
        let testi: Vec<Option<String>> = source.as_any().downcast_ref::<StringArray>().map_or_else(
            || {
                // L'unico caso non testuale di questa matrice e' 1.5, null.
                assert_eq!(
                    source.as_ref(),
                    &Float64Array::from(vec![Some(1.5), None]) as &dyn Array
                );
                vec![Some("1.5".into()), None]
            },
            |testi| testi.iter().map(|t| t.map(str::to_owned)).collect(),
        );
        if testi.iter().flatten().any(|t| !numeri_del_corpus_esatti(t)) {
            let errore = assert_rifiuto!(fast, ErrorCategory::DataMapping, ErrorPhase::Write);
            assert!(
                errore.row_diagnostics().is_none(),
                "il lessico precede la diagnostica JSON"
            );
            return;
        }
        let rifiuti: Vec<_> = testi
            .iter()
            .enumerate()
            .filter_map(|(i, t)| {
                let t = t.as_ref()?;
                let causa = match serde_json::from_str::<Value>(t) {
                    Ok(Value::Object(_)) => return None,
                    Ok(_) => "json.root_not_object",
                    Err(_) => "json.invalid_syntax",
                };
                Some((u64::try_from(i).unwrap(), causa))
            })
            .collect();
        if !rifiuti.is_empty() {
            let errore = assert_rifiuto!(fast, ErrorCategory::DataMapping, ErrorPhase::Write);
            let report = errore.row_diagnostics().expect("diagnostica JSON");
            let totale = u64::try_from(rifiuti.len()).unwrap();
            let mut counts = BTreeMap::new();
            for (_, causa) in &rifiuti {
                *counts.entry((*causa).to_owned()).or_insert(0_u64) += 1;
            }
            assert_eq!(report.counts, counts);
            assert_eq!(report.observed_total, totale);
            assert_eq!(report.total, Some(totale));
            assert_eq!(report.examples_limit, 10);
            assert_eq!(report.examples_truncated, rifiuti.len() > 10);
            assert_eq!(
                report
                    .examples
                    .iter()
                    .map(|e| (e.source_index, e.cause.as_str()))
                    .collect::<Vec<_>>(),
                rifiuti.into_iter().take(10).collect::<Vec<_>>()
            );
            assert!(report
                .examples
                .iter()
                .all(|e| e.column.as_deref() == Some(config.column.as_str())));
            return;
        }
        let prefix = if config.prefix.is_empty() {
            format!("{}_", config.column)
        } else {
            config.prefix.clone()
        };
        if config
            .output_columns
            .iter()
            .any(|c| !c.starts_with(&prefix))
        {
            assert_rifiuto!(fast, ErrorCategory::InvalidPlan, ErrorPhase::Validate);
            return;
        }
        if limits.max_columns == 1 {
            // Questa fixture contiene {"a":1}: ingresso doc piu' doc_a.
            assert_eq!(testi, vec![Some(r#"{"a":1}"#.into())]);
            assert_rifiuto!(fast, ErrorCategory::ResourceLimit, ErrorPhase::Write);
            return;
        }
        let oracle = oracle_flatten_json(batch, config, limits).expect("fixture JSON valida");
        assert_successo!(fast, oracle);
    }

    fn stats_batch(values: Vec<Option<f64>>, groups: Vec<Option<&str>>) -> RecordBatch {
        RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new("num", DataType::Float64, true),
                Field::new("grp", DataType::Utf8, true),
            ])),
            vec![
                Arc::new(Float64Array::from(values)),
                Arc::new(StringArray::from(groups)),
            ],
        )
        .expect("batch statistics")
    }

    fn all_stats() -> Vec<Stat> {
        vec![
            Stat::Count,
            Stat::Min,
            Stat::Max,
            Stat::Sum,
            Stat::Mean,
            Stat::Median,
            Stat::Std,
            Stat::Var,
            Stat::Q25,
            Stat::Q75,
        ]
    }

    /// Oracolo di `statistics` sul dominio intero e sui decimali: `sum`
    /// esatta in `Int64` (oltre 2^53 il double sbaglierebbe), media, varianza
    /// e deviazione dalla somma esatta, `min`/`max` nel tipo d'ingresso; e
    /// valori scritti a mano per la somma oltre 2^53 e oltre `i64::MAX`.
    #[test]
    fn statistics_oracle_sul_dominio_intero() {
        let interi = vec![
            Some(9_007_199_254_740_993_i64),
            Some(1),
            None,
            Some(-9_007_199_254_740_993),
            Some(9_007_199_254_740_993),
            Some(3),
            Some(-2),
        ];
        let gruppi = vec![
            Some("a"),
            Some("a"),
            Some("a"),
            None,
            Some("b"),
            Some("b"),
            None,
        ];
        let colonne: Vec<ArrayRef> = vec![
            Arc::new(Int64Array::from(interi.clone())),
            Arc::new(plenora_core::arrow::array::UInt64Array::from(
                interi
                    .iter()
                    .map(|valore| valore.map(i64::unsigned_abs))
                    .collect::<Vec<_>>(),
            )),
            Arc::new(
                plenora_core::arrow::array::TimestampMillisecondArray::from(interi.clone())
                    .with_timezone("Europe/Rome"),
            ),
            Arc::new(
                plenora_core::arrow::array::Decimal128Array::from(
                    interi
                        .iter()
                        .map(|valore| valore.map(|valore| i128::from(valore) * 100 + 5))
                        .collect::<Vec<_>>(),
                )
                .with_precision_and_scale(38, 2)
                .expect("decimal"),
            ),
        ];
        for colonna in colonne {
            let batch = RecordBatch::try_new(
                Arc::new(Schema::new(vec![
                    Field::new("num", colonna.data_type().clone(), true),
                    Field::new("grp", DataType::Utf8, true),
                ])),
                vec![colonna, Arc::new(StringArray::from(gruppi.clone()))],
            )
            .expect("batch");
            for group_by in [Some("grp".to_owned()), None] {
                assert_statistics_equiv(
                    &batch,
                    &Statistics {
                        column: "num".into(),
                        group_by,
                        stats: all_stats(),
                        output_prefix: String::new(),
                    },
                );
            }
        }
        let somma = |valori: Vec<Option<i64>>| {
            let batch = RecordBatch::try_new(
                Arc::new(Schema::new(vec![Field::new("num", DataType::Int64, true)])),
                vec![Arc::new(Int64Array::from(valori))],
            )
            .expect("batch");
            statistics(
                &batch,
                &Statistics {
                    column: "num".into(),
                    group_by: None,
                    stats: vec![Stat::Sum, Stat::Min],
                    output_prefix: String::new(),
                },
            )
        };
        let uscita = somma(vec![Some(9_007_199_254_740_993), Some(1)]).expect("somma");
        let colonna_somma = uscita
            .column_by_name("num_sum")
            .expect("num_sum")
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("Int64")
            .clone();
        assert_eq!(colonna_somma.value(0), 9_007_199_254_740_994);
        assert_eq!(
            uscita
                .column_by_name("num_min")
                .expect("num_min")
                .data_type(),
            &DataType::Int64
        );
        assert!(matches!(
            somma(vec![Some(i64::MAX), Some(1)]),
            Err(PlenoraError::DataMapping(_))
        ));
    }

    /// Un Int64 oltre 2^53 cade nella classe del suo valore, non in quella del
    /// double vicino: 2^53 + 1 sta in (2^53, 2^53 + 2], non in (0, 2^53].
    #[test]
    fn bin_assegna_la_classe_sul_valore_esatto() {
        let base = 1_i64 << 53;
        let batch = RecordBatch::try_new(
            Arc::new(plenora_core::arrow::schema::Schema::new(vec![
                plenora_core::arrow::schema::Field::new("n", DataType::Int64, true),
            ])),
            vec![Arc::new(plenora_core::arrow::array::Int64Array::from(
                vec![Some(base), Some(base + 1)],
            ))],
        )
        .expect("fixture");
        #[allow(clippy::cast_precision_loss)]
        let bordi = vec![0.0, base as f64, (base + 2) as f64];
        let config = Bin {
            column: "n".into(),
            bins: Bins::Edges(bordi.into_iter().map(NumeroConfig::from).collect()),
            labels: Some(vec!["bassa".into(), "alta".into()]),
            output_column: Some("classe".into()),
        };
        let risultato = bin(&batch, &config).expect("bin");
        let classi = risultato
            .column_by_name("classe")
            .expect("classe")
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("utf8")
            .clone();
        assert_eq!(
            classi.value(0),
            "bassa",
            "2^53 e' il bordo superiore della prima"
        );
        assert_eq!(classi.value(1), "alta", "2^53 + 1 supera il bordo 2^53");
    }

    /// Regressione: i bordi espliciti si leggono esatti dal JSON. Come `f64`,
    /// `9007199254740993` diventava 2^53 e i bordi non erano piu' crescenti
    /// (piano rifiutato), o una classe si spostava; ora il bordo e' quello
    /// scritto, anche nell'etichetta.
    #[test]
    fn bin_legge_i_bordi_interi_esatti_dal_json() {
        let base = 1_i64 << 53;
        let batch = RecordBatch::try_new(
            Arc::new(plenora_core::arrow::schema::Schema::new(vec![
                plenora_core::arrow::schema::Field::new("n", DataType::Int64, true),
            ])),
            vec![Arc::new(plenora_core::arrow::array::Int64Array::from(
                vec![Some(base), Some(base + 1), Some(base + 2)],
            ))],
        )
        .expect("fixture");
        let config: Bin = serde_json::from_value(serde_json::json!({
            "column": "n",
            "bins": [0, 9_007_199_254_740_992_i64, 9_007_199_254_740_993_i64, 9_007_199_254_740_994_i64],
            "output_column": "classe"
        }))
        .expect("config");
        let risultato = bin(&batch, &config).expect("bordi crescenti sul valore esatto");
        let classi = risultato
            .column_by_name("classe")
            .expect("classe")
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("utf8")
            .clone();
        assert_eq!(
            classi.iter().collect::<Vec<_>>(),
            vec![
                Some("(0, 9007199254740992]"),
                Some("(9007199254740992, 9007199254740993]"),
                Some("(9007199254740993, 9007199254740994]"),
            ]
        );
    }

    /// Con `Count` il massimo esatto resta nell'ultima classe anche se il suo
    /// double e' il bordo: 2^53 + 1 arrotonda a 2^53, che e' il massimo preso.
    #[test]
    fn bin_a_numero_di_classi_non_perde_gli_estremi() {
        let base = 1_i64 << 53;
        let batch = RecordBatch::try_new(
            Arc::new(plenora_core::arrow::schema::Schema::new(vec![
                plenora_core::arrow::schema::Field::new("n", DataType::Int64, true),
            ])),
            vec![Arc::new(plenora_core::arrow::array::Int64Array::from(
                vec![Some(-(base + 1)), Some(0), Some(base + 1)],
            ))],
        )
        .expect("fixture");
        let config = Bin {
            column: "n".into(),
            bins: Bins::Count(2),
            labels: Some(vec!["bassa".into(), "alta".into()]),
            output_column: Some("classe".into()),
        };
        let risultato = bin(&batch, &config).expect("bin");
        let classi = risultato
            .column_by_name("classe")
            .expect("classe")
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("utf8")
            .clone();
        assert_eq!(classi.null_count(), 0, "nessun estremo senza classe");
        assert_eq!(classi.value(0), "bassa");
        assert_eq!(classi.value(2), "alta");
    }

    #[test]
    fn statistics_oracle_grouped_edge_values() {
        // NaN, -0.0/+0.0 (bit della somma), gruppi di un solo elemento
        // (var/std null, quantili banali), valori null, chiave null,
        // gruppo con tutti i valori null.
        let batch = stats_batch(
            vec![
                Some(1.0),
                None,
                Some(2.5),
                Some(f64::NAN),
                Some(-0.0),
                Some(0.0),
                Some(7.5),
                Some(-0.0),
                Some(42.0),
                None,
                Some(f64::INFINITY),
                Some(f64::NEG_INFINITY),
            ],
            vec![
                Some("a"),
                Some("a"),
                Some("a"),
                Some("b"),
                Some("b"),
                Some("b"),
                None,
                Some("solo"),
                Some("solo"),
                Some("vuoto"),
                Some("inf"),
                Some("inf"),
            ],
        );
        for stats in [
            all_stats(),
            vec![Stat::Sum, Stat::Q25],
            vec![Stat::Var, Stat::Std],
            vec![],
            vec![Stat::Count],
        ] {
            for (group_by, prefix) in [(Some("grp"), ""), (None, "s_")] {
                assert_statistics_equiv(
                    &batch,
                    &Statistics {
                        column: "num".into(),
                        group_by: group_by.map(str::to_owned),
                        stats: stats.clone(),
                        output_prefix: prefix.into(),
                    },
                );
            }
        }
        // Una statistica ripetuta darebbe due colonne con lo stesso nome:
        // si rifiuta (prima la seconda sostituiva la prima).
        assert!(matches!(
            statistics(
                &batch,
                &Statistics {
                    column: "num".into(),
                    group_by: None,
                    stats: vec![Stat::Mean, Stat::Mean],
                    output_prefix: String::new(),
                },
            ),
            Err(PlenoraError::InvalidPlan(_))
        ));
    }

    #[test]
    fn statistics_oracle_types_and_errors() {
        // Colonna valori int64 e chiave int64 (chiave via to_string).
        let integers = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new("n", DataType::Int64, true),
                Field::new("k", DataType::Int64, true),
            ])),
            vec![
                Arc::new(Int64Array::from(vec![Some(1), None, Some(3), Some(-2)])),
                Arc::new(Int64Array::from(vec![Some(7), Some(7), None, Some(8)])),
            ],
        )
        .expect("batch int");
        assert_statistics_equiv(
            &integers,
            &Statistics {
                column: "n".into(),
                group_by: Some("k".into()),
                stats: all_stats(),
                output_prefix: String::new(),
            },
        );
        // Colonna valori utf8 numerica (parsing con virgola) e errori.
        let strings = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new("s", DataType::Utf8, true),
                Field::new("g", DataType::Utf8, true),
            ])),
            vec![
                Arc::new(StringArray::from(vec![Some("1,5"), Some("x"), None])),
                Arc::new(StringArray::from(vec![Some("a"), Some("a"), Some("a")])),
            ],
        )
        .expect("batch utf8");
        assert_statistics_equiv(
            &strings,
            &Statistics {
                column: "s".into(),
                group_by: Some("g".into()),
                stats: all_stats(),
                output_prefix: String::new(),
            },
        );
        // Batch vuoto e colonna mancante.
        let empty = stats_batch(vec![], vec![]);
        assert_statistics_equiv(
            &empty,
            &Statistics {
                column: "num".into(),
                group_by: Some("grp".into()),
                stats: all_stats(),
                output_prefix: String::new(),
            },
        );
        assert_statistics_equiv(
            &empty,
            &Statistics {
                column: "manca".into(),
                group_by: Some("grp".into()),
                stats: all_stats(),
                output_prefix: String::new(),
            },
        );
    }

    #[test]
    fn statistics_group_statistics_matches_oracle_directly() {
        // Confronto diretto per gruppo: stesse sequenze f64, stessi bit.
        let groups: Vec<Vec<f64>> = vec![
            vec![],
            vec![-0.0],
            vec![0.0],
            vec![-0.0, -0.0],
            vec![1.0],
            vec![f64::NAN, 1.0],
            vec![1.0, 2.0, 3.0, 4.0],
            vec![f64::INFINITY, f64::NEG_INFINITY, 5.0],
            vec![1e308, 1e308, -1e308],
        ];
        for values in groups {
            let fast = group_statistics(&values, &all_stats(), None).expect("statistiche");
            let oracle = all_stats()
                .iter()
                .map(|stat| oracle_statistic(&values, stat))
                .collect::<Vec<_>>();
            assert_eq!(fast.len(), oracle.len());
            for (index, (fast, oracle)) in fast.iter().zip(&oracle).enumerate() {
                match (fast, oracle) {
                    (Some(fast), Some(oracle)) => assert_eq!(
                        fast.to_bits(),
                        oracle.to_bits(),
                        "stat {index} gruppo {values:?}"
                    ),
                    (fast, oracle) => assert_eq!(fast, oracle, "stat {index} gruppo {values:?}"),
                }
            }
        }
    }

    // ------------------------------------------------------------------
    // flatten_json
    // ------------------------------------------------------------------

    fn docs_batch(docs: Vec<Option<&str>>) -> RecordBatch {
        single_column_batch(
            "doc",
            Arc::new(StringArray::from(docs)),
            DataType::Utf8,
            true,
        )
    }

    fn flatten_config(max_level: usize, output_columns: Vec<String>) -> FlattenJson {
        FlattenJson {
            column: "doc".into(),
            prefix: String::new(),
            max_level,
            output_columns,
        }
    }

    fn nested_doc(depth: usize) -> String {
        let mut doc = "1".to_owned();
        for _ in 0..depth {
            doc = format!("{{\"a\":{doc}}}");
        }
        doc
    }

    #[test]
    fn flatten_json_oracle_document_matrix() {
        let limits = Limits::default();
        let docs = docs_batch(vec![
            Some(r#"{"a":1,"b":{"c":2.5,"d":{"e":"x","f":[1,2,3]}},"g":"s"}"#),
            Some(r#"{"a":null}"#),
            None,
            Some(r#"{"a":"#),            // JSON invalido
            Some(r#""radice stringa""#), // radice scalare
            Some("[1,2]"),               // radice array
            Some("42"),
            Some("null"),
            Some(r#"{"a":1} junk"#), // trailing garbage
            Some(r#"{"n":1.0,"m":1e2,"big":18446744073709551615,"neg":-0.0,"f":0.1}"#),
            Some(r#"{"s":"a\nbé","t":"\ud83d\ude00"}"#),
            Some(r#"{"a":1,"a":2}"#), // chiave duplicata: vince l'ultima
            Some(r#"{"a.b":1,"a":{"b":2}}"#), // chiave con punto: fallback
            Some(r#"{"":{"x":1},"y":2}"#), // chiave vuota: fallback
            Some(r#"{"arr":[{"k":1,"z":2},{"k":3}]}"#), // oggetti in array
            Some("{}"),
            Some(r#"  { "a" : 1 }  "#),
            Some(&nested_doc(127)),
            Some(&nested_doc(128)),
            Some(&nested_doc(129)),
            Some(&nested_doc(200)),
        ]);
        for max_level in 0..=5 {
            assert_flatten_equiv(&docs, &flatten_config(max_level, vec![]), &limits);
        }
        for output_columns in [
            vec!["doc_a".to_owned()],
            vec![
                "doc_b.d.e".to_owned(),
                "doc_g".to_owned(),
                "doc_manca".to_owned(),
            ],
            vec!["doc_b".to_owned()],   // path che punta a un oggetto
            vec!["doc_arr".to_owned()], // path che punta a un array
            vec!["doc_a.a".to_owned(), "doc_a.a.a".to_owned()], // path annidati
            vec!["doc_a".to_owned(), "doc_a".to_owned()], // output duplicati
        ] {
            for max_level in 0..=3 {
                assert_flatten_equiv(
                    &docs,
                    &flatten_config(max_level, output_columns.clone()),
                    &limits,
                );
            }
        }
        // batch vuoto, discovery e selettivo
        let empty = docs_batch(vec![]);
        assert_flatten_equiv(&empty, &flatten_config(2, vec![]), &limits);
        assert_flatten_equiv(
            &empty,
            &flatten_config(2, vec!["doc_a".to_owned()]),
            &limits,
        );
    }

    #[test]
    #[allow(clippy::cast_precision_loss)] // valori grezzi del generatore, la precisione non conta
    fn flatten_json_oracle_generated_corpus() {
        // Corpus deterministico (xorshift, seed 42) con forme miste,
        // valori numerici vari, escape e qualche chiave ambigua per
        // esercitare anche il fallback.
        let limits = Limits::default();
        let mut state = 42_u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let docs = (0..2_000)
            .map(|row| {
                let doc = match next() % 8 {
                    0 => format!(
                        "{{\"a\":{},\"b\":{{\"c\":{:.3},\"d\":{{\"e\":\"{:x}\",\"f\":[1,2,3]}}}},\"g\":\"{:x}\"}}",
                        next() % 1000,
                        (next() % 1000) as f64 / 7.0,
                        next(),
                        next()
                    ),
                    1 => format!("{{\"a\":1e{},\"n\":-0.0,\"u\":{}}}", next() % 300, next()),
                    2 => format!("{{\"s\":\"\\t\\u00e8{:x}\",\"v\":null}}", next()),
                    3 => format!("{{\"a.b\":{},\"a\":{{\"b\":{}}}}}", next() % 10, next() % 10),
                    4 => format!("{{\"dup\":1,\"dup\":{},\"arr\":[{{\"y\":1,\"x\":2}}]}}", next() % 10),
                    5 if row % 17 == 0 => "non json".to_owned(),
                    5 => format!("{{\"liv1\":{{\"liv2\":{{\"liv3\":{{\"liv4\":{}}}}}}}}}", next() % 100),
                    6 => format!("\"{}\"" , next()),
                    _ => "{}".to_owned(),
                };
                Some(doc)
            })
            .collect::<Vec<_>>();
        let docs = docs_batch(docs.iter().map(|doc| doc.as_deref()).collect());
        for max_level in 0..=5 {
            assert_flatten_equiv(&docs, &flatten_config(max_level, vec![]), &limits);
        }
        assert_flatten_equiv(
            &docs,
            &flatten_config(
                3,
                vec![
                    "doc_a".into(),
                    "doc_b.c".into(),
                    "doc_b.d.e".into(),
                    "doc_liv1.liv2.liv3".into(),
                    "doc_assente".into(),
                ],
            ),
            &limits,
        );
    }

    #[test]
    fn flatten_json_oracle_errors_and_limits() {
        let docs = docs_batch(vec![Some(r#"{"a":1}"#)]);
        let limits = Limits::default();
        // max_level oltre 5
        assert_flatten_equiv(&docs, &flatten_config(6, vec![]), &limits);
        // output senza prefix
        assert_flatten_equiv(
            &docs,
            &FlattenJson {
                column: "doc".into(),
                prefix: "j_".into(),
                max_level: 1,
                output_columns: vec!["altro".into()],
            },
            &limits,
        );
        // prefix custom
        assert_flatten_equiv(
            &docs,
            &FlattenJson {
                column: "doc".into(),
                prefix: "j_".into(),
                max_level: 1,
                output_columns: vec!["j_a".into()],
            },
            &limits,
        );
        // max_columns superato
        let tight = Limits {
            max_columns: 1,
            ..Limits::default()
        };
        assert_flatten_equiv(&docs, &flatten_config(1, vec![]), &tight);
        // colonna mancante
        assert_flatten_equiv(
            &docs,
            &FlattenJson {
                column: "manca".into(),
                prefix: String::new(),
                max_level: 1,
                output_columns: vec![],
            },
            &limits,
        );
        // colonna non utf8 (f64): scalar_as_string la rende testo,
        // il parsing fallisce e la riga e' vuota in entrambe le versioni
        let floats = single_column_batch(
            "doc",
            Arc::new(Float64Array::from(vec![Some(1.5), None])),
            DataType::Float64,
            true,
        );
        assert_flatten_equiv(&floats, &flatten_config(1, vec![]), &limits);
    }

    #[test]
    fn flatten_json_rejects_every_invalid_document_with_row_diagnostics() {
        let docs = docs_batch(vec![
            Some(r#"{"ok":1}"#),
            Some(r#"{"broken":"#),
            Some("[1,2]"),
            None,
            Some("42"),
        ]);

        let error = flatten_json(&docs, &flatten_config(1, vec![]), &Limits::default())
            .expect_err("documenti JSON invalidi pubblicati come righe accettate");
        let report = error
            .row_diagnostics()
            .expect("diagnostica row-scoped mancante");
        assert_eq!(report.observed_total, 3);
        assert_eq!(report.total, Some(3));
        assert_eq!(report.counts["json.invalid_syntax"], 1);
        assert_eq!(report.counts["json.root_not_object"], 2);
        assert_eq!(
            report
                .examples
                .iter()
                .map(|example| example.source_index)
                .collect::<Vec<_>>(),
            vec![1, 2, 4]
        );
        assert!(report
            .examples
            .iter()
            .all(|example| example.column.as_deref() == Some("doc")));
        assert!(!error.to_string().contains("broken"));
    }
}

#[deny(clippy::disallowed_methods)]
#[cfg(test)]
#[path = "bin_oracolo.rs"]
mod bin_oracolo;

#[deny(clippy::disallowed_methods)]
#[cfg(test)]
#[path = "flatten_json_oracolo.rs"]
mod flatten_json_oracolo;

#[deny(clippy::disallowed_methods)]
#[cfg(test)]
#[path = "lookup_oracolo.rs"]
mod lookup_oracolo;
