//! Adapter Arrow per il canone GeoArrow-WKB: le celle.
//!
//! Decode e encode delle celle WKB con il limite per cella
//! ([`MAX_CELL_BYTES`], controllato prima di toccare i dati), applicazione
//! di una funzione alle celle di una colonna preservando i null, colonna
//! geometria di un `RecordBatch` e stima dei byte nativi delle geometrie
//! decodificate. Le celle decodificate passano dal validatore WKB
//! strutturale e dalla validazione OGC del kernel ([`geometry_from_wkb`]).
//!
//! Il codec dei metadati (estensione `geoarrow.wkb`, metadato `geo` con
//! `crs`, `dimensions` ed `encoding`, chiavi canoniche `plenora.geometry.*` e
//! `plenora.contract.version`) sta in `plenora_core::contract::arrow_metadata`
//! ed e' ri-esportato da qui. Le sue regole, provate dai test di questo
//! modulo: emissione da
//! [`GeometryColumnContract`](plenora_core::contract::GeometryColumnContract),
//! compresi i CRS `missing` e `declared_unresolved`; `plenora.field_id`
//! solo letta, mai emessa;
//! lettura fail-closed per chiave (un valore non canonico e' un errore, mai
//! «assente»); divergenza fra chiavi canoniche e metadato `geo` → errore;
//! completamento di cio' che manca con precedenza chiavi canoniche > `geo` >
//! standard esterno.
//!
//! Errori: [`PlenoraError`], con i messaggi del validatore WKB.

use geo::Geometry;
use plenora_core::arrow::array::{Array, BinaryArray};
use plenora_core::arrow::RecordBatch;
use plenora_core::PlenoraError;
use rayon::prelude::*;

use crate::geometry_from_wkb;
use crate::memory_estimate::{estimate_geometry_native_bytes, DecodedNativeBytesEstimate};

// Il codec dei metadati contrattuali sta in `plenora-core`, sotto kernel e
// `plenora-io`, che devono leggere e scrivere uno schema allo stesso modo.
// Qui resta cio' che tocca le celle WKB; il re-export tiene invariati i
// percorsi dei chiamanti.
pub use plenora_core::contract::arrow_metadata::*;

/// Verifica tutti gli schemi prima di leggere celle o attribuire metadati d'uscita.
pub(crate) fn verifica_schemi_batch(
    schema: &plenora_core::arrow::SchemaRef,
    batches: &[RecordBatch],
) -> Result<(), PlenoraError> {
    plenora_core::contract::arrow_schema::primary_geometry_position(schema)?;
    if batches
        .iter()
        .any(|batch| batch.schema().as_ref() != schema.as_ref())
    {
        return Err(PlenoraError::Schema(
            "schema del batch diverso dallo schema dichiarato".to_owned(),
        ));
    }
    Ok(())
}

// Errori delle CELLE WKB: restano qui, con il codice che le legge.

fn cell_too_large(bytes: u64) -> PlenoraError {
    PlenoraError::ResourceLimit(format!(
        "cella WKB da {bytes} byte oltre il limite {MAX_CELL_BYTES}"
    ))
}
/// Colonna geometria di un batch, gia' indicizzata da
/// [`geometry_column_index`]: deve essere un `BinaryArray`.
///
/// # Errors
///
/// `PlenoraError::Schema` se la colonna all'indice `geometry_index` non e'
/// un `BinaryArray` (schema incoerente con l'indice calcolato).
pub fn batch_geometry_cells<'a>(
    batch: &'a RecordBatch,
    geometry_index: usize,
    geometry_column: &str,
) -> Result<&'a BinaryArray, PlenoraError> {
    plenora_core::valida_arrow::batch(batch)?;
    plenora_core::colonna_tipizzata::<BinaryArray>(batch, geometry_index).ok_or_else(|| {
        geometry_column_not_binary(geometry_column, batch.column(geometry_index).data_type())
    })
}

/// Decodifica una cella WKB non-null: il limite per cella e' applicato prima
/// di toccare i dati, poi vale il contratto WKB strutturale del kernel.
///
/// # Errors
///
/// `PlenoraError::ResourceLimit` se il payload supera [`MAX_CELL_BYTES`]; in piu'
/// gli errori di [`geometry_from_wkb`] (contratto WKB strutturale e
/// validazione OGC).
pub fn decode_geometry_cell(payload: &[u8]) -> Result<Geometry<f64>, PlenoraError> {
    if payload.len() as u64 > MAX_CELL_BYTES {
        return Err(cell_too_large(payload.len() as u64));
    }
    geometry_from_wkb(payload)
}

/// Codifica una geometria gia' validata dal kernel in WKB 2D entro il limite
/// per cella.
///
/// L'encoder e' quello di `rust_backend::wkb`: i byte dell'encoder canonico
/// (`geozero`), tranne il poligono vuoto, scritto a zero anelli
/// (`POLYGON EMPTY`) perche' [`geometry_from_wkb`] lo rilegga. Con
/// l'encoder canonico la cella avrebbe un anello esterno senza coordinate,
/// che il decoder rifiuta: un `POLYGON EMPTY` letto da WKT non sarebbe
/// arrivato al passo dopo.
///
/// # Errors
///
/// `PlenoraError::ResourceLimit` se il payload prodotto supera
/// [`MAX_CELL_BYTES`] (o un conteggio WKB supera `u32`, che lo implica).
pub fn encode_geometry(geometry: &Geometry<f64>) -> Result<Vec<u8>, PlenoraError> {
    let payload = crate::rust_backend::wkb::wkb_xy(geometry).map_err(|_| {
        PlenoraError::ResourceLimit(format!(
            "cella WKB con un conteggio oltre u32, oltre il limite {MAX_CELL_BYTES}"
        ))
    })?;
    if payload.len() as u64 > MAX_CELL_BYTES {
        return Err(cell_too_large(payload.len() as u64));
    }
    Ok(payload)
}

/// Applica `f` a ogni cella non-null preservando i null; il limite per cella
/// e' applicato prima di toccare i dati.
///
/// Le righe sono indipendenti: l'iterazione e' parallela (rayon) con collect
/// indicizzato, quindi l'ordine dell'output resta deterministico.
///
/// # Errors
///
/// `PlenoraError::ResourceLimit` se una cella non-null supera [`MAX_CELL_BYTES`];
/// in piu' l'errore restituito da `f` sulla prima cella IN ORDINE DI RIGA
/// che fallisce (deterministico).
pub fn map_nullable<T: Send>(
    cells: &BinaryArray,
    f: impl Fn(&[u8]) -> Result<Option<T>, PlenoraError> + Sync,
) -> Result<Vec<Option<T>>, PlenoraError> {
    plenora_core::valida_arrow::array(cells)?;
    map_cells(cells, f)
}

/// Come [`map_nullable`], su una colonna che il chiamante ha gia' validato
/// (il runner valida ogni tabella una volta, all'ingresso: i kernel non
/// ripetono il controllo dei buffer).
///
/// # Errors
///
/// Come [`map_nullable`], senza il rifiuto dei buffer Arrow malformati.
pub fn map_cells<T: Send>(
    cells: &BinaryArray,
    f: impl Fn(&[u8]) -> Result<Option<T>, PlenoraError> + Sync,
) -> Result<Vec<Option<T>>, PlenoraError> {
    // Determinismo: il collect parallelo di `Result` sceglie
    // l'errore in modo non deterministico. Qui i `Result` sono raccolti per
    // riga e il collect sequenziale seleziona il primo errore in ordine di
    // riga: l'identita' dell'errore e' output. Si parallelizza sugli indici
    // per non materializzare un `Vec` di tutte le celle.
    let mut output = Vec::with_capacity(cells.len());
    for start in (0..cells.len()).step_by(plenora_core::avanzamento::GRANULARITA) {
        plenora_core::avanzamento::checkpoint(0)?;
        let end = (start + plenora_core::avanzamento::GRANULARITA).min(cells.len());
        let results: Vec<Result<Option<T>, PlenoraError>> = (start..end)
            .into_par_iter()
            .map(|row| {
                if cells.is_null(row) {
                    return Ok(None);
                }
                let payload = cells.value(row);
                if payload.len() as u64 > MAX_CELL_BYTES {
                    return Err(cell_too_large(payload.len() as u64));
                }
                f(payload)
            })
            .collect();
        for result in results {
            output.push(result?);
        }
        plenora_core::avanzamento::checkpoint(end - start)?;
    }
    Ok(output)
}

/// Mappa indicizzata: quando c'e' un controllo, il coordinatore esegue
/// ogni visita e i checkpoint annidati vedono lo stesso contesto.
pub(crate) fn map_indexed<T: Sync, U: Send>(
    rows: &[T],
    f: impl Fn(usize, &T) -> U + Sync,
) -> Result<Vec<U>, plenora_core::avanzamento::Interruzione> {
    if plenora_core::avanzamento::attivo() {
        plenora_core::avanzamento::con_iter(rows.iter().enumerate(), |iter| {
            iter.map(|(i, row)| f(i, row)).collect()
        })
    } else {
        Ok(rows
            .par_iter()
            .enumerate()
            .map(|(i, row)| f(i, row))
            .collect())
    }
}

#[cfg(test)]
#[deny(clippy::disallowed_methods)]
mod avanzamento_tests {
    use super::*;
    use std::sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex,
    };

    #[test]
    fn checkpoint_annulla_a_confini_misurabili() {
        use plenora_core::avanzamento::{nel_passo, GRANULARITA};
        for stop in [0, 1, GRANULARITA, GRANULARITA + 1, 2 * GRANULARITA] {
            let token = Arc::new(AtomicBool::new(stop == 0));
            let token_callback = token.clone();
            let eventi = Arc::new(Mutex::new(Vec::new()));
            let ricevuti = eventi.clone();
            let chiamate = AtomicUsize::new(0);
            let celle = BinaryArray::from_iter_values((0..3 * GRANULARITA).map(|_| b"x"));
            let risultato = nel_passo(
                7,
                None,
                Some(token),
                Some(Arc::new(move |evento| {
                    ricevuti.lock().expect("eventi").push(evento);
                    if evento.righe_elaborate >= stop as u64 {
                        token_callback.store(true, Ordering::Release);
                    }
                })),
                || {
                    map_nullable(&celle, |_| {
                        chiamate.fetch_add(1, Ordering::Relaxed);
                        Ok(Some(1))
                    })
                },
            );
            assert_eq!(
                risultato.expect_err("annullata").category(),
                plenora_core::ErrorCategory::Cancelled
            );
            let eseguite = chiamate.load(Ordering::Relaxed);
            assert!(eseguite >= stop && eseguite < stop + GRANULARITA);
            let eventi = eventi.lock().expect("eventi");
            assert!(eventi.iter().all(|evento| evento.passo == 7));
            assert!(eventi
                .windows(2)
                .all(|coppia| coppia[0].righe_elaborate < coppia[1].righe_elaborate));
            drop(eventi);
            // Il contesto cancellato non sopravvive all'esecuzione.
            assert_eq!(
                map_nullable(&celle.slice(0, 1), |_| Ok(Some(1))).expect("contesto ripristinato"),
                vec![Some(1)]
            );
        }
    }

    #[test]
    fn sottoblocchi_equivalenti_alla_mappa_sequenziale() {
        let celle: BinaryArray = (0..8_211)
            .map(|i| (i % 3 != 0).then_some(b"xy".as_slice()))
            .collect();
        let attesi: Vec<_> = celle.iter().map(|cella| cella.map(<[u8]>::len)).collect();
        assert_eq!(
            map_nullable(&celle, |cella| Ok(Some(cella.len()))).expect("mappa"),
            attesi
        );
    }

    #[test]
    fn annullamento_durante_un_sottoblocco_parallelo() {
        use plenora_core::avanzamento::{nel_passo, GRANULARITA};
        for stop in [1, 17, GRANULARITA, GRANULARITA + 17] {
            let token = Arc::new(AtomicBool::new(false));
            let worker_token = token.clone();
            let completed = AtomicUsize::new(0);
            let cells = BinaryArray::from_iter_values((0..3 * GRANULARITA).map(|_| b"x"));
            let result = nel_passo(0, None, Some(token), None, || {
                map_nullable(&cells, |_| {
                    if completed.fetch_add(1, Ordering::Relaxed) + 1 == stop {
                        worker_token.store(true, Ordering::Release);
                    }
                    Ok(Some(1))
                })
            });
            assert_eq!(
                result.expect_err("annullamento dal lavoratore").category(),
                plenora_core::ErrorCategory::Cancelled
            );
            let actual = completed.load(Ordering::Relaxed);
            assert!(actual >= stop && actual - stop < GRANULARITA);
        }
    }
}

/// STIMA dei byte nativi delle geometrie decodificate di una colonna
/// geometria.
///
/// Decodifica ogni cella non-null e somma le stime per cella. Il valore e'
/// una STIMA dichiarata (formula in [`crate::memory_estimate`]), da riportare
/// nelle metriche come "memoria nativa stimata", mai come conteggio preciso.
/// I null contribuiscono zero.
///
/// # Errors
///
/// Come [`decode_geometry_cell`], propagato via [`map_nullable`]
/// ([`MAX_CELL_BYTES`] e contratto WKB strutturale del kernel).
pub fn estimate_decoded_cells_native_bytes(cells: &BinaryArray) -> Result<u64, PlenoraError> {
    plenora_core::valida_arrow::array(cells)?;
    let estimates = map_nullable(cells, |payload| {
        decode_geometry_cell(payload)
            .map(|geometry| Some(estimate_geometry_native_bytes(&geometry)))
    })?;
    Ok(estimates
        .iter()
        .flatten()
        .fold(0_u64, |total, estimate| total.saturating_add(*estimate)))
}

/// Come [`estimate_decoded_cells_native_bytes`], ma accumula ogni STIMA di
/// cella decodificata in `accumulator`.
///
/// Restituisce il totale corrente dell'accumulatore, non il solo contributo
/// di questa colonna.
///
/// # Errors
///
/// Come [`decode_geometry_cell`], propagato via [`map_nullable`]
/// ([`MAX_CELL_BYTES`] e contratto WKB strutturale del kernel).
pub fn accumulate_decoded_cells_native_bytes(
    cells: &BinaryArray,
    accumulator: &DecodedNativeBytesEstimate,
) -> Result<u64, PlenoraError> {
    plenora_core::valida_arrow::array(cells)?;
    map_nullable(cells, |payload| {
        decode_geometry_cell(payload).map(|geometry| {
            accumulator.record(&geometry);
            Some(())
        })
    })?;
    Ok(accumulator.total())
}

#[deny(clippy::disallowed_methods)]
#[cfg(test)]
mod tests {
    fn assert_crs<T: std::fmt::Debug>(
        result: std::result::Result<T, PlenoraError>,
        code: Option<&str>,
    ) -> PlenoraError {
        let error = assert_rifiuto!(
            result,
            plenora_core::ErrorCategory::Crs,
            plenora_core::ErrorPhase::Validate
        );
        match (&error, code) {
            (PlenoraError::Crs(_), None) => {}
            (PlenoraError::CrsCoded { code: actual, .. }, Some(expected)) => {
                assert_eq!(actual.as_str(), expected);
            }
            _ => panic!("rappresentazione CRS inattesa: {error:?}"),
        }
        error
    }

    use super::*;
    use crate::test_support::rect;
    use plenora_core::arrow::{DataType, Field, RecordBatch, Schema};
    use plenora_core::contract::{
        AxisOrder, ContractCrs, ContractProperty, CrsDefinitionFormat, CrsResolution, FieldId,
        GeometryColumnContract, GeometryDimensions, GeometryEncoding, GeometryPrecision,
        GeometryType, GeometryTypesProperty, PropertyConfidence, PropertyScope, SpatialSemantics,
        TypesDeclaration,
    };
    use plenora_core::crs::{CrsKind, ResolvedCrs, MAX_CRS_DEFINITION_BYTES};
    use std::collections::HashMap;
    use std::sync::Arc;

    const CRS: &str = "EPSG:3857";

    fn fixture_batch(cells: &[Option<&Vec<u8>>]) -> (Schema, RecordBatch) {
        let schema = Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            geometry_output_field(DEFAULT_GEOMETRY_COLUMN, CRS).expect("geometry field"),
        ]);
        let ids = plenora_core::arrow::array::Int64Array::from_iter_values(
            0..i64::try_from(cells.len()).expect("fixture entro i64"),
        );
        let geometry: BinaryArray = cells.iter().map(|cell| cell.map(Vec::as_slice)).collect();
        let batch = RecordBatch::try_new(
            Arc::new(schema.clone()),
            vec![Arc::new(ids), Arc::new(geometry)],
        )
        .expect("batch");
        (schema, batch)
    }

    fn square_wkb(size: f64) -> Vec<u8> {
        encode_geometry(&rect(0.0, 0.0, size, size)).expect("encode")
    }

    #[test]
    fn geo_metadata_embeds_projjson_objects_and_plain_codes() {
        let code = geo_metadata_json(CRS).expect("code");
        let parsed: serde_json::Value = serde_json::from_str(&code).unwrap();
        assert_eq!(parsed, serde_json::json!({"crs": CRS}));

        let projjson = r#"{"type":"ProjectedCRS","name":"demo"}"#;
        let embedded = geo_metadata_json(projjson).expect("projjson");
        let parsed: serde_json::Value = serde_json::from_str(&embedded).unwrap();
        assert_eq!(
            parsed,
            serde_json::json!({"crs": {"type":"ProjectedCRS", "name":"demo"}})
        );

        assert_crs(geo_metadata_json("  "), None);
        let oversized = "X".repeat(MAX_CRS_DEFINITION_BYTES + 1);
        assert_crs(geo_metadata_json(&oversized), None);
    }

    #[test]
    fn geometry_output_field_carries_extension_and_crs_metadata() {
        let field = geometry_output_field(DEFAULT_GEOMETRY_COLUMN, CRS).expect("field");
        assert_eq!(field.data_type(), &DataType::Binary);
        assert_eq!(
            field
                .metadata()
                .get(GEOARROW_EXTENSION_KEY)
                .map(String::as_str),
            Some(GEOARROW_WKB_EXTENSION)
        );
        let geo: serde_json::Value = serde_json::from_str(
            field
                .metadata()
                .get(GEO_METADATA_KEY)
                .expect("geo metadata"),
        )
        .expect("geo JSON");
        assert_eq!(
            geo.get("crs").and_then(serde_json::Value::as_str),
            Some(CRS)
        );
        // La scrittura dichiara sempre la dimensionalita': `Xy`, perche' e'
        // quello che i costruttori producono — mai la dimensionalita' letta
        // dai dati, che nessun percorso propaga.
        assert_eq!(
            geo.get("dimensions").and_then(serde_json::Value::as_str),
            Some("xy")
        );
    }

    #[test]
    fn geo_metadata_with_dimensions_embeds_icd_string() {
        for (dimensions, text) in [
            (GeometryDimensions::Xy, "xy"),
            (GeometryDimensions::Xyz, "xyz"),
            (GeometryDimensions::Xym, "xym"),
            (GeometryDimensions::Xyzm, "xyzm"),
            (GeometryDimensions::Unknown, "unknown"),
        ] {
            let json = geo_metadata_json_with_dimensions(CRS, dimensions).expect("metadata");
            let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
            assert_eq!(parsed, serde_json::json!({"crs": CRS, "dimensions": text}));
        }
        // Le validazioni CRS restano quelle di `geo_metadata_json`.
        assert_crs(
            geo_metadata_json_with_dimensions("  ", GeometryDimensions::Xy),
            None,
        );
    }

    #[test]
    fn geo_metadata_with_encoding_writes_the_key_only_when_declared() {
        // `Some` -> chiave `encoding` in forma canonica; `None` -> chiave
        // omessa e JSON identico byte-per-byte alla forma senza encoding
        // (metadati identici a quelli senza encoding).
        for encoding in [GeometryEncoding::Wkb, GeometryEncoding::Ewkb] {
            let json = geo_metadata_json_with_encoding(CRS, GeometryDimensions::Xy, Some(encoding))
                .expect("metadata");
            let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
            assert_eq!(
                parsed.get("encoding").and_then(serde_json::Value::as_str),
                Some(encoding.as_str())
            );
            assert_eq!(
                parsed.get("dimensions").and_then(serde_json::Value::as_str),
                Some("xy")
            );
        }
        let without = geo_metadata_json_with_encoding(CRS, GeometryDimensions::Xyz, None)
            .expect("metadata senza encoding");
        assert_eq!(
            without,
            geo_metadata_json_with_dimensions(CRS, GeometryDimensions::Xyz).expect("dimensions"),
            "None: byte-per-byte identico alla forma senza chiave `encoding`"
        );
        let parsed: serde_json::Value = serde_json::from_str(&without).unwrap();
        assert!(parsed.get("encoding").is_none(), "chiave omessa con None");

        // Il campo di output rilegge l'encoding dichiarato (round-trip con
        // il reader della discovery); con None il reader ottiene None.
        let field = geometry_output_field_with_encoding(
            DEFAULT_GEOMETRY_COLUMN,
            CRS,
            GeometryDimensions::Xy,
            Some(GeometryEncoding::Ewkb),
        )
        .expect("field");
        assert_eq!(
            geometry_encoding_from_metadata(&field),
            Some(GeometryEncoding::Ewkb)
        );
        assert_eq!(
            geometry_dimensions_from_metadata(&field),
            GeometryDimensions::Xy
        );
        let field_none =
            geometry_output_field(DEFAULT_GEOMETRY_COLUMN, CRS).expect("field senza encoding");
        assert_eq!(geometry_encoding_from_metadata(&field_none), None);
    }

    #[test]
    fn dimensions_and_encoding_readers_never_default_to_xy() {
        // Campo senza metadato `geo`: Unknown/None, mai default xy (una
        // dimensionalita' non dichiarata non si inventa).
        let bare = Field::new("geom", DataType::Binary, true);
        assert_eq!(
            geometry_dimensions_from_metadata(&bare),
            GeometryDimensions::Unknown
        );
        assert_eq!(geometry_encoding_from_metadata(&bare), None);

        // Metadato `geo` con la sola chiave `crs`, la forma storica:
        // dimensionalita' non risolta -> Unknown.
        let mut metadata = HashMap::new();
        metadata.insert(GEO_METADATA_KEY.to_owned(), geo_metadata_json(CRS).unwrap());
        let crs_only = Field::new("geom", DataType::Binary, true).with_metadata(metadata);
        assert_eq!(
            geometry_dimensions_from_metadata(&crs_only),
            GeometryDimensions::Unknown
        );
        assert_eq!(geometry_encoding_from_metadata(&crs_only), None);

        // Round-trip: scrittura con dimensions + encoding -> lettura.
        let mut metadata = HashMap::new();
        metadata.insert(
            GEO_METADATA_KEY.to_owned(),
            r#"{"crs":"EPSG:3857","dimensions":"xyz","encoding":"ewkb"}"#.to_owned(),
        );
        let declared = Field::new("geom", DataType::Binary, true).with_metadata(metadata);
        assert_eq!(
            geometry_dimensions_from_metadata(&declared),
            GeometryDimensions::Xyz
        );
        assert_eq!(
            geometry_encoding_from_metadata(&declared),
            Some(GeometryEncoding::Ewkb)
        );

        // Valori non riconosciuti o JSON rotto: Unknown/None, mai default.
        for raw in [
            r#"{"crs":"EPSG:3857","dimensions":"2d","encoding":"twkb"}"#,
            "non json",
            r#"{"dimensions":42}"#,
        ] {
            let mut metadata = HashMap::new();
            metadata.insert(GEO_METADATA_KEY.to_owned(), raw.to_owned());
            let field = Field::new("geom", DataType::Binary, true).with_metadata(metadata);
            assert_eq!(
                geometry_dimensions_from_metadata(&field),
                GeometryDimensions::Unknown
            );
            assert_eq!(geometry_encoding_from_metadata(&field), None);
        }
    }

    #[test]
    fn strict_encoding_reader_rejects_unrepresentable_framing() {
        // Discovery: encoding fuori dall'enum chiuso -> errore
        // esplicito, mai mappato o ignorato.
        for raw in [
            r#"{"crs":"EPSG:3857","encoding":"gpkg"}"#,
            r#"{"crs":"EPSG:3857","encoding":"twkb"}"#,
            r#"{"crs":"EPSG:3857","encoding":42}"#,
            r#"{"crs":"EPSG:3857","encoding":"WKB"}"#,
        ] {
            let mut metadata = HashMap::new();
            metadata.insert(GEO_METADATA_KEY.to_owned(), raw.to_owned());
            let field = Field::new("geom", DataType::Binary, true).with_metadata(metadata);
            assert!(matches!(
                geometry_encoding_from_metadata_strict(&field),
                Err(PlenoraError::Unsupported(_))
            ));
        }

        // Encoding rappresentabili -> Ok(Some); assente o metadato rotto ->
        // Ok(None) (come il reader leniente).
        for (raw, expected) in [
            (
                r#"{"crs":"EPSG:3857","encoding":"wkb"}"#,
                Some(GeometryEncoding::Wkb),
            ),
            (
                r#"{"crs":"EPSG:3857","encoding":"ewkb"}"#,
                Some(GeometryEncoding::Ewkb),
            ),
        ] {
            let mut metadata = HashMap::new();
            metadata.insert(GEO_METADATA_KEY.to_owned(), raw.to_owned());
            let field = Field::new("geom", DataType::Binary, true).with_metadata(metadata);
            assert_eq!(
                geometry_encoding_from_metadata_strict(&field).unwrap(),
                expected
            );
        }
        let bare = Field::new("geom", DataType::Binary, true);
        assert_eq!(geometry_encoding_from_metadata_strict(&bare).unwrap(), None);
        // Metadato `geo` illeggibile: ERRORE, non «assente» (fail-closed). Il
        // lettore strict e' quello di contratto: se non riesce a leggere il
        // rango legacy non puo' dichiararlo vuoto e lasciare che le chiavi
        // canoniche completino al suo posto.
        let mut metadata = HashMap::new();
        metadata.insert(GEO_METADATA_KEY.to_owned(), "non json".to_owned());
        let broken = Field::new("geom", DataType::Binary, true).with_metadata(metadata);
        assert_rifiuto!(
            geometry_encoding_from_metadata_strict(&broken),
            plenora_core::ErrorCategory::Schema,
            plenora_core::ErrorPhase::Validate
        );
        // Il lettore opportunistico, che dichiara di non decidere, resta
        // tollerante: la nozione risulta non dichiarata.
        assert_eq!(geometry_encoding_from_metadata(&broken), None);
        let mut metadata = HashMap::new();
        metadata.insert(GEO_METADATA_KEY.to_owned(), geo_metadata_json(CRS).unwrap());
        let crs_only = Field::new("geom", DataType::Binary, true).with_metadata(metadata);
        assert_eq!(
            geometry_encoding_from_metadata_strict(&crs_only).unwrap(),
            None
        );
    }

    #[test]
    fn geometry_column_index_enforces_binary_type_and_extension_metadata() {
        let (schema, _) = fixture_batch(&[]);
        assert_eq!(
            geometry_column_index(&schema, DEFAULT_GEOMETRY_COLUMN).unwrap(),
            1
        );
        assert!(matches!(
            geometry_column_index(&schema, "assente"),
            Err(PlenoraError::Schema(_))
        ));
        assert!(matches!(
            geometry_column_index(&schema, "id"),
            Err(PlenoraError::Schema(_))
        ));

        let no_metadata = Schema::new(vec![Field::new(
            DEFAULT_GEOMETRY_COLUMN,
            DataType::Binary,
            true,
        )]);
        assert!(matches!(
            geometry_column_index(&no_metadata, DEFAULT_GEOMETRY_COLUMN),
            Err(PlenoraError::Schema(_))
        ));
    }

    #[test]
    fn geometry_column_index_accepts_the_canonical_only_form() {
        // La forma a sole chiavi canoniche
        // (`plenora.geometry.encoding` + `plenora.geometry.dimensions`
        // bastano) identifica la colonna — l'estensione `geoarrow.wkb` e'
        // ammessa, non richiesta.
        let canonical_only = Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new(DEFAULT_GEOMETRY_COLUMN, DataType::Binary, true).with_metadata(
                HashMap::from([
                    (PLENORA_GEOMETRY_ENCODING_KEY.to_owned(), "wkb".to_owned()),
                    (PLENORA_GEOMETRY_DIMENSIONS_KEY.to_owned(), "xy".to_owned()),
                ]),
            ),
        ]);
        assert_eq!(
            geometry_column_index(&canonical_only, DEFAULT_GEOMETRY_COLUMN).unwrap(),
            1
        );

        // Un nome di estensione DIVERSO dichiara un altro framing: rifiutato
        // anche in presenza di chiavi canoniche.
        let foreign_extension = Schema::new(vec![Field::new(
            DEFAULT_GEOMETRY_COLUMN,
            DataType::Binary,
            true,
        )
        .with_metadata(HashMap::from([
            (
                GEOARROW_EXTENSION_KEY.to_owned(),
                "geoarrow.point".to_owned(),
            ),
            (PLENORA_GEOMETRY_DIMENSIONS_KEY.to_owned(), "xy".to_owned()),
        ]))]);
        assert!(matches!(
            geometry_column_index(&foreign_extension, DEFAULT_GEOMETRY_COLUMN),
            Err(PlenoraError::Schema(_))
        ));
    }

    #[test]
    fn cell_roundtrip_preserves_nulls_and_enforces_cell_limit() {
        let square = square_wkb(4.0);
        let (schema, batch) = fixture_batch(&[Some(&square), None, Some(&square)]);
        let index = geometry_column_index(&schema, DEFAULT_GEOMETRY_COLUMN).unwrap();
        let cells = batch_geometry_cells(&batch, index, DEFAULT_GEOMETRY_COLUMN).unwrap();

        let decoded = map_nullable(cells, |payload| {
            decode_geometry_cell(payload).and_then(|geometry| encode_geometry(&geometry).map(Some))
        })
        .expect("roundtrip");
        assert_eq!(decoded.len(), 3);
        assert_eq!(decoded[0].as_deref(), Some(square.as_slice()));
        assert!(decoded[1].is_none());
        assert_eq!(decoded[2].as_deref(), Some(square.as_slice()));

        let oversized =
            vec![0_u8; usize::try_from(MAX_CELL_BYTES + 1).expect("64 MiB + 1 entra in usize")];
        let cells = BinaryArray::from_iter([Some(oversized.as_slice())]);
        assert!(matches!(
            map_nullable(&cells, |payload| decode_geometry_cell(payload).map(Some)),
            // Una cella oltre il tetto e' un limite di RISORSA (il volume
            // del dato), non un piano sbagliato.
            Err(PlenoraError::ResourceLimit(_))
        ));
        assert!(matches!(
            decode_geometry_cell(&oversized),
            Err(PlenoraError::ResourceLimit(_))
        ));
    }

    #[test]
    fn map_nullable_reports_the_first_failing_row_deterministically() {
        // Determinismo: con piu' celle fallite, l'errore riportato DEVE essere
        // quello della prima riga in ordine, a qualunque scheduling rayon
        // (il collect parallelo diretto sceglierebbe il primo errore che
        // acquisisce il mutex interno: non deterministico).
        let cells: BinaryArray = (0_u8..64).map(|row| Some(vec![row])).collect();
        for attempt in 0..50 {
            let result = map_nullable(&cells, |payload| {
                let row = payload[0];
                if row == 3 || row == 7 || row == 41 {
                    Err(PlenoraError::InvalidPlan(format!("fallimento riga {row}")))
                } else {
                    Ok(Some(()))
                }
            });
            let Err(PlenoraError::InvalidPlan(message)) = &result else {
                panic!("tentativo {attempt}: atteso errore, ottenuto {result:?}");
            };
            assert_eq!(message, "fallimento riga 3", "tentativo {attempt}");
        }
    }

    #[test]
    fn batch_geometry_cells_rejects_non_binary_columns() {
        let schema = Schema::new(vec![Field::new("id", DataType::Int64, false)]);
        let ids = plenora_core::arrow::array::Int64Array::from_iter_values(0..2_i64);
        let batch = RecordBatch::try_new(Arc::new(schema), vec![Arc::new(ids)]).expect("batch");
        assert!(matches!(
            batch_geometry_cells(&batch, 0, "id"),
            Err(PlenoraError::Schema(_))
        ));
    }

    /// STIMA per colonna geometria: somma delle stime delle celle
    /// non-null; i null contribuiscono zero; l'accumulatore riporta lo
    /// stesso totale come metrica "stimata".
    #[test]
    fn decoded_cells_estimate_sums_non_null_cells_and_feeds_the_accumulator() {
        use crate::memory_estimate::{estimate_geometry_native_bytes, DecodedNativeBytesEstimate};

        let square = rect(0.0, 0.0, 4.0, 4.0);
        let point = Geometry::Point(geo::Point::new(1.0, 2.0));
        let cells_payload = [
            Some(encode_geometry(&square).expect("square")),
            None,
            Some(encode_geometry(&point).expect("point")),
        ];
        let cells: BinaryArray = cells_payload.iter().map(|cell| cell.as_deref()).collect();

        let expected =
            estimate_geometry_native_bytes(&square) + estimate_geometry_native_bytes(&point);
        assert_eq!(
            estimate_decoded_cells_native_bytes(&cells).expect("estimate"),
            expected
        );

        let accumulator = DecodedNativeBytesEstimate::new();
        let total =
            accumulate_decoded_cells_native_bytes(&cells, &accumulator).expect("accumulate");
        assert_eq!(total, expected);
        assert_eq!(accumulator.total(), expected);
        // Secondo passaggio: l'accumulatore continua a crescere (metrica
        // cumulativa), la stima per colonna resta puntuale.
        accumulate_decoded_cells_native_bytes(&cells, &accumulator).expect("accumulate");
        assert_eq!(accumulator.total(), 2 * expected);
    }

    // ------------------------------------------------------------------
    // Protocollo delle chiavi canoniche `plenora.geometry.*`
    // ------------------------------------------------------------------

    fn resolved_crs(definition: &str) -> ResolvedCrs {
        ResolvedCrs::from_resolved_parts(
            definition.to_owned(),
            serde_json::json!({"type": "ProjectedCRS"}),
            CrsKind::Projected,
            Some(1.0),
        )
    }

    fn full_contract() -> GeometryColumnContract {
        GeometryColumnContract {
            field_id: FieldId(7),
            name: "geom".to_owned(),
            crs: ContractCrs::Resolved(resolved_crs("EPSG:3857")),
            dimensions: GeometryDimensions::Xyz,
            encoding: Some(GeometryEncoding::Wkb),
            nullable: true,
            types: ContractProperty::new(
                PropertyConfidence::Declared(
                    // Non in ordine canonico apposta: l'emissione normalizza.
                    GeometryTypesProperty::new(
                        TypesDeclaration::Exact,
                        vec![GeometryType::Polygon, GeometryType::Point],
                    )
                    .expect("coerente"),
                ),
                PropertyScope::Dataset,
            ),
        }
    }

    fn full_details() -> GeometryMetadataDetails {
        GeometryMetadataDetails {
            axis_order: Some(AxisOrder::EastingNorthing),
            srid: Some(3857),
            spatial_semantics: Some(SpatialSemantics::Geometry),
            precision: Some(GeometryPrecision::Float64),
        }
    }

    fn field_with_pairs(pairs: &[(&str, &str)]) -> Field {
        Field::new("geom", DataType::Binary, true).with_metadata(
            pairs
                .iter()
                .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
                .collect::<plenora_core::arrow::Metadata>(),
        )
    }

    #[test]
    fn canonical_metadata_emits_the_full_contract() {
        let metadata = canonical_geometry_metadata(&full_contract(), &full_details());
        let get = |key: &str| metadata.get(key).map(String::as_str);
        assert_eq!(get(PLENORA_GEOMETRY_ENCODING_KEY), Some("wkb"));
        assert_eq!(get(PLENORA_GEOMETRY_DIMENSIONS_KEY), Some("xyz"));
        assert_eq!(get(PLENORA_GEOMETRY_TYPES_DECLARATION_KEY), Some("exact"));
        // Elenco normalizzato: unici, in ordine canonico dei tipi.
        assert_eq!(get(PLENORA_GEOMETRY_TYPES_KEY), Some("point,polygon"));
        assert_eq!(get(PLENORA_GEOMETRY_CRS_RESOLUTION_KEY), Some("resolved"));
        assert_eq!(get(PLENORA_GEOMETRY_CRS_ID_KEY), Some("EPSG:3857"));
        assert_eq!(get(PLENORA_GEOMETRY_CRS_DEFINITION_KEY), None);
        assert_eq!(get(PLENORA_GEOMETRY_CRS_DEFINITION_FORMAT_KEY), None);
        assert_eq!(
            get(PLENORA_GEOMETRY_AXIS_ORDER_KEY),
            Some("easting_northing")
        );
        assert_eq!(get(PLENORA_GEOMETRY_SRID_KEY), Some("3857"));
        assert_eq!(
            get(PLENORA_GEOMETRY_SPATIAL_SEMANTICS_KEY),
            Some("geometry")
        );
        assert_eq!(get(PLENORA_GEOMETRY_PRECISION_KEY), Some("float64"));
        // `field_id` non e' emesso (chiave opzionale: il FieldId di grafo non
        // ha significato fuori dal processo).
        assert_eq!(get(PLENORA_FIELD_ID_KEY), None);
    }

    #[test]
    fn canonical_metadata_minimal_is_complete_and_claims_nothing_unknown() {
        let contract = GeometryColumnContract {
            types: GeometryColumnContract::undeclared_types(),
            encoding: None,
            ..full_contract()
        };
        let metadata = canonical_geometry_metadata(&contract, &GeometryMetadataDetails::default());
        let get = |key: &str| metadata.get(key).map(String::as_str);
        // Obbligatorie e oneste: dimensions, crs_resolution, crs_id,
        // axis_order = `unknown` perche' lo stub non dichiara gli assi.
        assert_eq!(get(PLENORA_GEOMETRY_DIMENSIONS_KEY), Some("xyz"));
        assert_eq!(get(PLENORA_GEOMETRY_CRS_RESOLUTION_KEY), Some("resolved"));
        assert_eq!(get(PLENORA_GEOMETRY_CRS_ID_KEY), Some("EPSG:3857"));
        assert_eq!(get(PLENORA_GEOMETRY_AXIS_ORDER_KEY), Some("unknown"));
        // Il blocco e' sempre completo (vocabolario Arrow 1.0, sezione 4):
        // tipi non dichiarati -> `unresolved` senza elenco, encoding
        // assente -> `wkb` (quello che la lettura completa dal nome
        // d'estensione), semantica `geometry`, precisione `float64`.
        assert_eq!(
            get(PLENORA_GEOMETRY_TYPES_DECLARATION_KEY),
            Some("unresolved")
        );
        assert_eq!(get(PLENORA_GEOMETRY_ENCODING_KEY), Some("wkb"));
        assert_eq!(
            get(PLENORA_GEOMETRY_SPATIAL_SEMANTICS_KEY),
            Some("geometry")
        );
        assert_eq!(get(PLENORA_GEOMETRY_PRECISION_KEY), Some("float64"));
        // `field_id` non e' emesso qui: lo assegna la pubblicazione dello
        // schema al confine (`arrow_schema::pubblica_schema`).
        assert_eq!(get(PLENORA_FIELD_ID_KEY), None);
        // Resta assente cio' che non si sa: elenco dei tipi, SRID senza
        // autorita' numerica, definizione.
        for key in [
            PLENORA_GEOMETRY_TYPES_KEY,
            PLENORA_GEOMETRY_SRID_KEY,
            PLENORA_GEOMETRY_CRS_DEFINITION_KEY,
            PLENORA_GEOMETRY_CRS_DEFINITION_FORMAT_KEY,
        ] {
            assert_eq!(get(key), None, "{key} deve restare assente");
        }
    }

    // --- Ordine fisico normalizzato + SRID d'autorita' -----------------------

    /// Contratto `Resolved` con PROJJSON realistico di EPSG:4326 (assi e
    /// `id` d'autorita' presenti — la forma di un PROJJSON completo).
    fn epsg_4326_realistic_contract() -> GeometryColumnContract {
        GeometryColumnContract {
            crs: ContractCrs::Resolved(ResolvedCrs::from_resolved_parts(
                "EPSG:4326".to_owned(),
                serde_json::json!({
                    "type": "GeographicCRS",
                    "name": "WGS 84",
                    "coordinate_system": {
                        "subtype": "ellipsoidal",
                        "axis": [
                            {"name": "Geodetic latitude", "abbreviation": "Lat",
                             "direction": "north", "unit": "degree"},
                            {"name": "Geodetic longitude", "abbreviation": "Lon",
                             "direction": "east", "unit": "degree"},
                        ],
                    },
                    "id": {"authority": "EPSG", "code": 4326},
                }),
                CrsKind::Geographic,
                None,
            )),
            types: GeometryColumnContract::undeclared_types(),
            encoding: None,
            ..full_contract()
        }
    }

    #[test]
    fn canonical_metadata_requires_axis_evidence_but_deduces_authority_srid() {
        // GEO-001: l identificatore CRS non prova l ordine fisico.
        let metadata = canonical_geometry_metadata(
            &epsg_4326_realistic_contract(),
            &GeometryMetadataDetails::default(),
        );
        let get = |key: &str| metadata.get(key).map(String::as_str);
        assert_eq!(get(PLENORA_GEOMETRY_AXIS_ORDER_KEY), Some("unknown"));
        assert_eq!(get(PLENORA_GEOMETRY_SRID_KEY), Some("4326"));
        assert_eq!(get(PLENORA_GEOMETRY_CRS_ID_KEY), Some("EPSG:4326"));
    }

    #[test]
    fn canonical_metadata_explicit_details_win_over_authority_deduction() {
        // Il completamento tocca solo l'assente: un dettaglio esplicito vince SEMPRE
        // sulla deduzione d'autorita', anche se diverge.
        let details = GeometryMetadataDetails {
            axis_order: Some(AxisOrder::LonLat),
            srid: Some(84),
            ..GeometryMetadataDetails::default()
        };
        let metadata = canonical_geometry_metadata(&epsg_4326_realistic_contract(), &details);
        let get = |key: &str| metadata.get(key).map(String::as_str);
        assert_eq!(get(PLENORA_GEOMETRY_AXIS_ORDER_KEY), Some("lon_lat"));
        assert_eq!(get(PLENORA_GEOMETRY_SRID_KEY), Some("84"));
    }

    #[test]
    fn legacy_resolved_definition_deduces_srid_but_not_axis_order() {
        // Trasporto legacy (nessun `ResolvedCrs`): lo `srid` e' dedotto
        // dalla forma `authority:code` della definizione; `axis_order`
        // resta `unknown` — limite dichiarato (il trasporto non risolve la
        // definizione, dedurre gli assi sarebbe inventarli).
        let metadata = canonical_geometry_metadata_for_resolved_definition(
            "EPSG:4326",
            GeometryDimensions::Xy,
            None,
            &GeometryMetadataDetails::default(),
        );
        let get = |key: &str| metadata.get(key).map(String::as_str);
        assert_eq!(get(PLENORA_GEOMETRY_SRID_KEY), Some("4326"));
        assert_eq!(get(PLENORA_GEOMETRY_AXIS_ORDER_KEY), Some("unknown"));
        // Codice non numerico: nessuno srid; dettaglio esplicito vincente.
        let metadata = canonical_geometry_metadata_for_resolved_definition(
            "OGC:CRS84",
            GeometryDimensions::Xy,
            None,
            &GeometryMetadataDetails::default(),
        );
        assert_eq!(metadata.get(PLENORA_GEOMETRY_SRID_KEY), None);
        let details = GeometryMetadataDetails {
            srid: Some(7),
            ..GeometryMetadataDetails::default()
        };
        let metadata = canonical_geometry_metadata_for_resolved_definition(
            "EPSG:4326",
            GeometryDimensions::Xy,
            None,
            &details,
        );
        assert_eq!(
            metadata.get(PLENORA_GEOMETRY_SRID_KEY).map(String::as_str),
            Some("7"),
            "il dettaglio esplicito vince sulla deduzione"
        );
    }

    // --- Emissione da definizione WKT ---------------------------------------

    /// WKT1 realistico di Monte Mario / Italy zone 1 con `AUTHORITY` e
    /// `TOWGS84` (EPSG:3003): la forma di uno shapefile catastale.
    const MONTE_MARIO_WKT: &str = concat!(
        r#"PROJCS["Monte Mario / Italy zone 1",GEOGCS["Monte Mario","#,
        r#"DATUM["Monte_Mario",SPHEROID["International 1924",6378388,297],"#,
        r#"TOWGS84[-104.1,-49.1,-9.9,0.971,-2.917,0.714,-11.68]],"#,
        r#"PRIMEM["Greenwich",0],UNIT["degree",0.0174532925199433]],"#,
        r#"PROJECTION["Transverse_Mercator"],PARAMETER["latitude_of_origin",0],"#,
        r#"PARAMETER["central_meridian",9],PARAMETER["scale_factor",0.9996],"#,
        r#"PARAMETER["false_easting",1500000],PARAMETER["false_northing",0],"#,
        r#"UNIT["metre",1],AXIS["Easting",EAST],AXIS["Northing",NORTH],"#,
        r#"AUTHORITY["EPSG","3003"]]"#
    );

    /// Contratto `Resolved` la cui definizione e' WKT (risolta dal chiamante:
    /// qui non c'e' backend PROJ; il canonical porta assi e `id`).
    fn monte_mario_wkt_contract() -> GeometryColumnContract {
        GeometryColumnContract {
            crs: ContractCrs::Resolved(ResolvedCrs::from_resolved_parts(
                MONTE_MARIO_WKT.to_owned(),
                serde_json::json!({
                    "type": "ProjectedCRS",
                    "name": "Monte Mario / Italy zone 1",
                    "coordinate_system": {
                        "subtype": "Cartesian",
                        "axis": [
                            {"name": "Easting", "abbreviation": "E",
                             "direction": "east", "unit": "metre"},
                            {"name": "Northing", "abbreviation": "N",
                             "direction": "north", "unit": "metre"},
                        ],
                    },
                    "id": {"authority": "EPSG", "code": 3003},
                }),
                CrsKind::Projected,
                Some(1.0),
            )),
            types: GeometryColumnContract::undeclared_types(),
            encoding: None,
            ..full_contract()
        }
    }

    #[test]
    fn canonical_metadata_from_wkt_definition_emits_definition_and_wkt_format() {
        // Una definizione WKT e' emessa come `crs_definition`
        // (byte originali) + `crs_definition_format = wkt`, MAI in
        // `crs_id` (divergerebbe dalla lineage WKT); deduzione
        // il canonical risolto non prova gli assi del WKT1 originale.
        let metadata = canonical_geometry_metadata(
            &monte_mario_wkt_contract(),
            &GeometryMetadataDetails::default(),
        );
        let get = |key: &str| metadata.get(key).map(String::as_str);
        assert_eq!(
            get(PLENORA_GEOMETRY_CRS_DEFINITION_KEY),
            Some(MONTE_MARIO_WKT)
        );
        assert_eq!(get(PLENORA_GEOMETRY_CRS_DEFINITION_FORMAT_KEY), Some("wkt"));
        assert_eq!(get(PLENORA_GEOMETRY_CRS_ID_KEY), None);
        assert_eq!(get(PLENORA_GEOMETRY_AXIS_ORDER_KEY), Some("unknown"));
        assert_eq!(get(PLENORA_GEOMETRY_SRID_KEY), Some("3003"));
    }

    #[test]
    fn wkt_definition_is_coherent_with_identical_legacy_geo_crs() {
        let mut metadata = canonical_geometry_metadata(
            &monte_mario_wkt_contract(),
            &GeometryMetadataDetails::default(),
        );
        metadata.insert(
            GEO_METADATA_KEY.to_owned(),
            serde_json::json!({"crs": MONTE_MARIO_WKT}).to_string(),
        );
        let field = Field::new("geometry", DataType::Binary, true).with_metadata(metadata);

        let keys = read_geometry_contract_keys(&field)
            .expect("lo stesso WKT canonico e legacy descrive un CRS coerente");
        assert_eq!(keys.crs_definition.as_deref(), Some(MONTE_MARIO_WKT));
        assert_eq!(keys.crs_definition_format, Some(CrsDefinitionFormat::Wkt));
        assert_eq!(keys.crs_id, None);
    }

    #[test]
    fn canonical_metadata_from_wkt2_definition_emits_wkt2_format() {
        let wkt2 = r#"PROJCRS["WGS 84 / UTM zone 32N",BASEGEOGCRS["WGS 84"]]"#;
        let contract = GeometryColumnContract {
            crs: ContractCrs::Resolved(ResolvedCrs::from_resolved_parts(
                wkt2.to_owned(),
                serde_json::json!({"type": "ProjectedCRS"}),
                CrsKind::Projected,
                Some(1.0),
            )),
            types: GeometryColumnContract::undeclared_types(),
            encoding: None,
            ..full_contract()
        };
        let metadata = canonical_geometry_metadata(&contract, &GeometryMetadataDetails::default());
        let get = |key: &str| metadata.get(key).map(String::as_str);
        assert_eq!(get(PLENORA_GEOMETRY_CRS_DEFINITION_KEY), Some(wkt2));
        assert_eq!(
            get(PLENORA_GEOMETRY_CRS_DEFINITION_FORMAT_KEY),
            Some("wkt2")
        );
        assert_eq!(get(PLENORA_GEOMETRY_CRS_ID_KEY), None);
        // Canonical stub senza assi: il valore onesto resta `unknown`.
        assert_eq!(get(PLENORA_GEOMETRY_AXIS_ORDER_KEY), Some("unknown"));
        assert_eq!(get(PLENORA_GEOMETRY_SRID_KEY), None);
    }

    #[test]
    fn wkt_root_aliases_are_accepted_and_emitted_as_definitions() {
        let cases = [
            ("FITTED_CS", CrsDefinitionFormat::Wkt),
            ("GEODETICCRS", CrsDefinitionFormat::Wkt2),
            ("GEOGRAPHICCRS", CrsDefinitionFormat::Wkt2),
            ("PROJECTEDCRS", CrsDefinitionFormat::Wkt2),
            ("VERTICALCRS", CrsDefinitionFormat::Wkt2),
            ("ENGINEERINGCRS", CrsDefinitionFormat::Wkt2),
        ];
        for delimiter in ['[', '('] {
            let closing = if delimiter == '[' { ']' } else { ')' };
            for (root, format) in cases {
                let definition = format!("{root}{delimiter}\"test\"{closing}");
                let field = field_with_pairs(&[
                    (PLENORA_GEOMETRY_CRS_DEFINITION_KEY, definition.as_str()),
                    (PLENORA_GEOMETRY_CRS_DEFINITION_FORMAT_KEY, format.as_str()),
                    (PLENORA_GEOMETRY_AXIS_ORDER_KEY, "unknown"),
                ]);
                assert_eq!(
                    canonical_geometry_crs_definition(&field).expect("definizione valida"),
                    Some((definition.clone(), format)),
                    "{definition}"
                );

                let contract = GeometryColumnContract {
                    crs: ContractCrs::Resolved(ResolvedCrs::from_resolved_parts(
                        definition.clone(),
                        serde_json::json!({"type": "GeographicCRS"}),
                        CrsKind::Geographic,
                        None,
                    )),
                    types: GeometryColumnContract::undeclared_types(),
                    encoding: None,
                    ..full_contract()
                };
                let metadata =
                    canonical_geometry_metadata(&contract, &GeometryMetadataDetails::default());
                assert_eq!(
                    metadata.get(PLENORA_GEOMETRY_CRS_DEFINITION_KEY),
                    Some(&definition),
                    "{definition} non deve finire in crs_id"
                );
                assert_eq!(
                    metadata
                        .get(PLENORA_GEOMETRY_CRS_DEFINITION_FORMAT_KEY)
                        .map(String::as_str),
                    Some(format.as_str())
                );
                assert!(!metadata.contains_key(PLENORA_GEOMETRY_CRS_ID_KEY));
            }
        }
    }

    #[test]
    fn canonical_metadata_declared_unresolved_reemits_the_original_declarations() {
        // CRS dichiarato ma non risolto: arriva al bordo di scrittura con
        // le dichiarazioni ORIGINALI ri-emesse invariate — mai una persa,
        // mai una inventata. `srid` non e' ri-emesso dal blocco (resta alla
        // lineage); `axis_order` segue la stessa regola del risolto
        // (obbligatorio con una rappresentazione presente, `unknown` come
        // assenza dichiarata).
        let contract = GeometryColumnContract {
            crs: ContractCrs::DeclaredUnresolved {
                crs_id: Some("EPSG:99999".to_owned()),
                definition: None,
                definition_format: None,
            },
            types: GeometryColumnContract::undeclared_types(),
            encoding: None,
            ..full_contract()
        };
        let metadata = canonical_geometry_metadata(&contract, &GeometryMetadataDetails::default());
        let get = |key: &str| metadata.get(key).map(String::as_str);
        assert_eq!(
            get(PLENORA_GEOMETRY_CRS_RESOLUTION_KEY),
            Some("declared_unresolved")
        );
        assert_eq!(get(PLENORA_GEOMETRY_CRS_ID_KEY), Some("EPSG:99999"));
        assert_eq!(get(PLENORA_GEOMETRY_AXIS_ORDER_KEY), Some("unknown"));
        for key in [
            PLENORA_GEOMETRY_CRS_DEFINITION_KEY,
            PLENORA_GEOMETRY_CRS_DEFINITION_FORMAT_KEY,
            PLENORA_GEOMETRY_SRID_KEY,
        ] {
            assert_eq!(get(key), None, "{key} non dichiarato -> assente");
        }

        // Definizione con il suo formato: entrambi ri-emessi.
        let contract = GeometryColumnContract {
            crs: ContractCrs::DeclaredUnresolved {
                crs_id: Some("EPSG:4326".to_owned()),
                definition: Some(r#"{"type":"GeographicCRS"}"#.to_owned()),
                definition_format: Some(CrsDefinitionFormat::Projjson),
            },
            types: GeometryColumnContract::undeclared_types(),
            encoding: None,
            ..full_contract()
        };
        let metadata = canonical_geometry_metadata(&contract, &GeometryMetadataDetails::default());
        let get = |key: &str| metadata.get(key).map(String::as_str);
        assert_eq!(
            get(PLENORA_GEOMETRY_CRS_RESOLUTION_KEY),
            Some("declared_unresolved")
        );
        assert_eq!(get(PLENORA_GEOMETRY_CRS_ID_KEY), Some("EPSG:4326"));
        assert_eq!(
            get(PLENORA_GEOMETRY_CRS_DEFINITION_KEY),
            Some(r#"{"type":"GeographicCRS"}"#)
        );
        assert_eq!(
            get(PLENORA_GEOMETRY_CRS_DEFINITION_FORMAT_KEY),
            Some("projjson")
        );
    }

    #[test]
    fn canonical_metadata_types_follow_the_confidence() {
        // Qualunque confidence con valore (Declared/Proven/Estimated) emette
        // la coppia; `unresolved` emette la sola dichiarazione (con `unresolved`
        // l'elenco e' vietato); confidence `Unknown` non emette nulla (mai inventare).
        for confidence in [
            PropertyConfidence::Estimated(
                GeometryTypesProperty::new(TypesDeclaration::Mixed, Vec::new()).expect("coerente"),
            ),
            PropertyConfidence::Proven(
                GeometryTypesProperty::new(TypesDeclaration::Unresolved, Vec::new())
                    .expect("coerente"),
            ),
        ] {
            let contract = GeometryColumnContract {
                types: ContractProperty::new(confidence, PropertyScope::Schema),
                ..full_contract()
            };
            let metadata =
                canonical_geometry_metadata(&contract, &GeometryMetadataDetails::default());
            assert!(metadata.contains_key(PLENORA_GEOMETRY_TYPES_DECLARATION_KEY));
        }
        let unresolved = canonical_geometry_metadata(
            &GeometryColumnContract {
                types: ContractProperty::new(
                    PropertyConfidence::Declared(
                        GeometryTypesProperty::new(TypesDeclaration::Unresolved, Vec::new())
                            .expect("coerente"),
                    ),
                    PropertyScope::Schema,
                ),
                ..full_contract()
            },
            &GeometryMetadataDetails::default(),
        );
        assert_eq!(
            unresolved
                .get(PLENORA_GEOMETRY_TYPES_DECLARATION_KEY)
                .map(String::as_str),
            Some("unresolved")
        );
        assert!(
            !unresolved.contains_key(PLENORA_GEOMETRY_TYPES_KEY),
            "`unresolved` non porta elenco: la chiave `types` non e' emessa"
        );
    }

    #[test]
    fn canonical_metadata_emits_projjson_definitions_as_crs_definition() {
        let projjson = r#"{"type":"ProjectedCRS","name":"demo"}"#;
        let contract = GeometryColumnContract {
            crs: ContractCrs::Resolved(resolved_crs(projjson)),
            ..full_contract()
        };
        let metadata = canonical_geometry_metadata(&contract, &full_details());
        let get = |key: &str| metadata.get(key).map(String::as_str);
        assert_eq!(get(PLENORA_GEOMETRY_CRS_DEFINITION_KEY), Some(projjson));
        assert_eq!(
            get(PLENORA_GEOMETRY_CRS_DEFINITION_FORMAT_KEY),
            Some("projjson")
        );
        assert_eq!(get(PLENORA_GEOMETRY_CRS_ID_KEY), None);
    }

    #[test]
    fn contract_keys_roundtrip_emit_then_read() {
        let field = Field::new("geom", DataType::Binary, true).with_metadata(
            canonical_geometry_metadata(&full_contract(), &full_details()),
        );
        let keys = read_geometry_contract_keys(&field).expect("read");
        assert_eq!(keys.encoding, Some(GeometryEncoding::Wkb));
        assert_eq!(keys.dimensions, Some(GeometryDimensions::Xyz));
        let types = keys.types.as_ref().expect("types");
        assert_eq!(types.declaration(), TypesDeclaration::Exact);
        assert_eq!(types.to_canonical_list(), "point,polygon");
        assert_eq!(keys.srid, Some(3857));
        assert_eq!(keys.crs_id.as_deref(), Some("EPSG:3857"));
        assert_eq!(keys.crs_resolution, Some(CrsResolution::Resolved));
        assert_eq!(keys.crs_definition, None);
        assert_eq!(keys.crs_definition_format, None);
        assert_eq!(keys.axis_order, Some(AxisOrder::EastingNorthing));
        assert_eq!(keys.spatial_semantics, Some(SpatialSemantics::Geometry));
        assert_eq!(keys.precision, Some(GeometryPrecision::Float64));
        // `field_id` non e' emesso dal contratto (chiave opzionale)...
        assert_eq!(keys.field_id, None);
        // ...ma una chiave RICEVUTA e' propagata invariata.
        let mut received = Field::new("geom", DataType::Binary, true)
            .with_metadata(canonical_geometry_metadata(
                &full_contract(),
                &full_details(),
            ))
            .metadata()
            .clone();
        received.insert(PLENORA_FIELD_ID_KEY.to_owned(), "7".to_owned());
        let field = Field::new("geom", DataType::Binary, true).with_metadata(received);
        let keys = read_geometry_contract_keys(&field).expect("read con field_id");
        assert_eq!(keys.field_id, Some(FieldId(7)));

        // Round-trip PROJJSON: la definizione sopravvive byte-per-byte.
        let projjson = r#"{"type":"ProjectedCRS","name":"demo"}"#;
        let field =
            Field::new("geom", DataType::Binary, true).with_metadata(canonical_geometry_metadata(
                &GeometryColumnContract {
                    crs: ContractCrs::Resolved(resolved_crs(projjson)),
                    ..full_contract()
                },
                &full_details(),
            ));
        let keys = read_geometry_contract_keys(&field).expect("read projjson");
        assert_eq!(keys.crs_definition.as_deref(), Some(projjson));
        assert_eq!(
            keys.crs_definition_format,
            Some(CrsDefinitionFormat::Projjson)
        );
        assert_eq!(keys.crs_id, None);
    }

    #[test]
    fn contract_keys_reject_non_canonical_values() {
        use plenora_core::ErrorCategory::{Crs, Schema};
        for (key, value, category) in [
            (PLENORA_GEOMETRY_ENCODING_KEY, "WKB", Schema),
            (PLENORA_GEOMETRY_ENCODING_KEY, "twkb", Schema),
            (PLENORA_GEOMETRY_DIMENSIONS_KEY, "2d", Schema),
            (PLENORA_GEOMETRY_TYPES_DECLARATION_KEY, "Exact", Schema),
            // `srid` e' un intero con segno a 32 bit (vocabolario Arrow
            // 1.0): `-1` e' ammesso, fuori da `i32` no.
            (PLENORA_GEOMETRY_SRID_KEY, "2147483648", Schema),
            (PLENORA_GEOMETRY_SRID_KEY, "+7", Schema),
            (PLENORA_GEOMETRY_SRID_KEY, "4326.0", Schema),
            (PLENORA_GEOMETRY_SRID_KEY, " 4326", Schema),
            (PLENORA_GEOMETRY_SRID_KEY, "99999999999999999999", Schema),
            (PLENORA_GEOMETRY_CRS_RESOLUTION_KEY, "RESOLVED", Crs),
            (PLENORA_GEOMETRY_CRS_ID_KEY, "", Crs),
            (PLENORA_GEOMETRY_CRS_DEFINITION_FORMAT_KEY, "geojson", Crs),
            (PLENORA_GEOMETRY_AXIS_ORDER_KEY, "long_lat", Crs),
            (PLENORA_GEOMETRY_SPATIAL_SEMANTICS_KEY, "geom", Schema),
            (PLENORA_GEOMETRY_PRECISION_KEY, "f64", Schema),
            (PLENORA_FIELD_ID_KEY, "", Schema),
            (PLENORA_FIELD_ID_KEY, "field#7", Schema),
        ] {
            let field = field_with_pairs(&[(key, value)]);
            assert_rifiuto!(
                read_geometry_contract_keys(&field),
                category,
                plenora_core::ErrorPhase::Validate
            );
        }
        // Coppia definizione/formato: una sola delle due -> errore;
        // `projjson` che non e' un oggetto JSON -> errore; formato che non
        // corrisponde alla radice del testo -> errore.
        for pairs in [
            &[(PLENORA_GEOMETRY_CRS_DEFINITION_KEY, "PROJCS[demo]")][..],
            &[(PLENORA_GEOMETRY_CRS_DEFINITION_FORMAT_KEY, "wkt")][..],
            &[
                (PLENORA_GEOMETRY_CRS_DEFINITION_KEY, "EPSG:4326"),
                (PLENORA_GEOMETRY_CRS_DEFINITION_FORMAT_KEY, "projjson"),
            ][..],
            &[
                (PLENORA_GEOMETRY_CRS_DEFINITION_KEY, "EPSG:4326"),
                (PLENORA_GEOMETRY_CRS_DEFINITION_FORMAT_KEY, "wkt"),
                (PLENORA_GEOMETRY_AXIS_ORDER_KEY, "unknown"),
            ][..],
            &[
                (PLENORA_GEOMETRY_CRS_DEFINITION_KEY, "PROJCS[demo]"),
                (PLENORA_GEOMETRY_CRS_DEFINITION_FORMAT_KEY, "wkt2"),
                (PLENORA_GEOMETRY_AXIS_ORDER_KEY, "unknown"),
            ][..],
            &[
                (PLENORA_GEOMETRY_CRS_DEFINITION_KEY, "PROJCRS[demo]"),
                (PLENORA_GEOMETRY_CRS_DEFINITION_FORMAT_KEY, "wkt"),
                (PLENORA_GEOMETRY_AXIS_ORDER_KEY, "unknown"),
            ][..],
        ] {
            let field = field_with_pairs(pairs);
            assert_rifiuto!(
                read_geometry_contract_keys(&field),
                Crs,
                plenora_core::ErrorPhase::Validate
            );
        }
        // DT-ARROW-003 completa gli assi assenti senza dedurli dal CRS;
        // `unknown` esplicito e assente danno la stessa dichiarazione.
        let without_axis = field_with_pairs(&[(PLENORA_GEOMETRY_CRS_ID_KEY, "EPSG:4326")]);
        assert_successo!(
            read_geometry_contract_keys(&without_axis),
            CanonicalGeometryKeys {
                crs_id: Some("EPSG:4326".to_owned()),
                axis_order: Some(AxisOrder::Unknown),
                ..CanonicalGeometryKeys::default()
            }
        );
        let with_unknown_axis = field_with_pairs(&[
            (PLENORA_GEOMETRY_CRS_ID_KEY, "EPSG:4326"),
            (PLENORA_GEOMETRY_AXIS_ORDER_KEY, "unknown"),
        ]);
        assert_successo!(
            read_geometry_contract_keys(&with_unknown_axis),
            CanonicalGeometryKeys {
                crs_id: Some("EPSG:4326".to_owned()),
                axis_order: Some(AxisOrder::Unknown),
                ..CanonicalGeometryKeys::default()
            }
        );
        // `crs_resolution = missing` non ammette identificatore, definizione
        // o assi; lo `srid` si' (vocabolario Arrow 1.0, sezione 4).
        let missing_with_axis = field_with_pairs(&[
            (PLENORA_GEOMETRY_CRS_RESOLUTION_KEY, "missing"),
            (PLENORA_GEOMETRY_AXIS_ORDER_KEY, "lon_lat"),
        ]);
        assert_rifiuto!(
            read_geometry_contract_keys(&missing_with_axis),
            Crs,
            plenora_core::ErrorPhase::Validate
        );
        let missing_with_srid = field_with_pairs(&[
            (PLENORA_GEOMETRY_CRS_RESOLUTION_KEY, "missing"),
            (PLENORA_GEOMETRY_SRID_KEY, "4326"),
        ]);
        assert_successo!(
            read_geometry_contract_keys(&missing_with_srid),
            CanonicalGeometryKeys {
                crs_resolution: Some(CrsResolution::Missing),
                srid: Some(4326),
                ..CanonicalGeometryKeys::default()
            }
        );
    }

    #[test]
    fn contract_keys_enforce_r341_coherences() {
        // `exact` senza elenco -> errore.
        let exact_without = field_with_pairs(&[(PLENORA_GEOMETRY_TYPES_DECLARATION_KEY, "exact")]);
        assert!(matches!(
            read_geometry_contract_keys(&exact_without),
            Err(PlenoraError::Schema(_))
        ));
        // `unresolved` con elenco -> errore.
        let unresolved_with = field_with_pairs(&[
            (PLENORA_GEOMETRY_TYPES_DECLARATION_KEY, "unresolved"),
            (PLENORA_GEOMETRY_TYPES_KEY, "point"),
        ]);
        assert_rifiuto!(
            read_geometry_contract_keys(&unresolved_with),
            plenora_core::ErrorCategory::Schema,
            plenora_core::ErrorPhase::Validate
        );
        // Elenco senza dichiarazione -> errore (il produttore conforme
        // emette sempre `types_declaration`).
        let types_only = field_with_pairs(&[(PLENORA_GEOMETRY_TYPES_KEY, "point")]);
        assert_rifiuto!(
            read_geometry_contract_keys(&types_only),
            plenora_core::ErrorCategory::Schema,
            plenora_core::ErrorPhase::Validate
        );
        // Forma canonica dell'elenco: ordine canonico dei tipi, valori unici,
        // senza spazi.
        for list in ["polygon,point", "point,point", "point, polygon", "POINT"] {
            let field = field_with_pairs(&[
                (PLENORA_GEOMETRY_TYPES_DECLARATION_KEY, "exact"),
                (PLENORA_GEOMETRY_TYPES_KEY, list),
            ]);
            assert_rifiuto!(
                read_geometry_contract_keys(&field),
                plenora_core::ErrorCategory::Schema,
                plenora_core::ErrorPhase::Validate
            );
        }
        // `mixed` con e senza elenco -> ok; entrambe le chiavi assenti ->
        // None («proprieta' non dichiarata», NON `unresolved`).
        for (pairs, types) in [
            (
                &[(PLENORA_GEOMETRY_TYPES_DECLARATION_KEY, "mixed")][..],
                vec![],
            ),
            (
                &[
                    (PLENORA_GEOMETRY_TYPES_DECLARATION_KEY, "mixed"),
                    (PLENORA_GEOMETRY_TYPES_KEY, "point,polygon"),
                ][..],
                vec![GeometryType::Point, GeometryType::Polygon],
            ),
        ] {
            assert_successo!(
                read_geometry_contract_keys(&field_with_pairs(pairs)),
                CanonicalGeometryKeys {
                    types: Some(
                        GeometryTypesProperty::new(TypesDeclaration::Mixed, types)
                            .expect("fixture mixed")
                    ),
                    ..CanonicalGeometryKeys::default()
                }
            );
        }
        let bare = Field::new("geom", DataType::Binary, true);
        assert_successo!(
            read_geometry_contract_keys(&bare),
            CanonicalGeometryKeys::default()
        );
    }

    #[test]
    fn contract_version_gate_enforces_r25() {
        let canonical_field = field_with_pairs(&[(PLENORA_GEOMETRY_DIMENSIONS_KEY, "xy")]);
        // Versione assente + chiavi canoniche presenti -> errore (la
        // versione e' obbligatoria: la versione descrive il protocollo che quelle chiavi
        // seguono, senza di essa non sono interpretabili).
        assert!(matches!(
            read_contract_version(&Schema::new(vec![canonical_field.clone()])),
            Err(PlenoraError::Schema(_))
        ));
        // Versione assente + nessuna chiave canonica -> Ok(None): input
        // legacy o non plenora, nessun protocollo da verificare.
        assert_eq!(
            read_contract_version(&Schema::new(vec![Field::new("id", DataType::Int64, false)]))
                .expect("legacy"),
            None
        );
        // Solo `1` e' ammessa (vocabolario Arrow 1.0, sezione 1): `0` e'
        // una versione sconosciuta e fallisce chiusa.
        let schema = Schema::new_with_metadata(
            vec![canonical_field.clone()],
            HashMap::from([(PLENORA_CONTRACT_VERSION_KEY.to_owned(), "1".to_owned())]),
        );
        assert_eq!(
            read_contract_version(&schema).expect("versione nota"),
            Some(1)
        );
        let zero = Schema::new_with_metadata(
            vec![canonical_field.clone()],
            HashMap::from([(PLENORA_CONTRACT_VERSION_KEY.to_owned(), "0".to_owned())]),
        );
        assert!(matches!(
            read_contract_version(&zero),
            Err(PlenoraError::Schema(_))
        ));
        // Versione successiva -> errore esplicito, mai interpretazione
        // parziale.
        let future = Schema::new_with_metadata(
            vec![canonical_field.clone()],
            HashMap::from([(PLENORA_CONTRACT_VERSION_KEY.to_owned(), "2".to_owned())]),
        );
        assert!(matches!(
            read_contract_version(&future),
            Err(PlenoraError::Unsupported(_))
        ));
        // Valore non numerico -> errore.
        let broken = Schema::new_with_metadata(
            vec![canonical_field],
            HashMap::from([(PLENORA_CONTRACT_VERSION_KEY.to_owned(), "1.0".to_owned())]),
        );
        assert!(matches!(
            read_contract_version(&broken),
            Err(PlenoraError::Schema(_))
        ));
        // Helper di emissione: schema con la versione corrente.
        let emitted =
            Schema::new_with_metadata(Vec::<Field>::new(), canonical_schema_version_metadata());
        assert_eq!(
            read_contract_version(&emitted).expect("emesso"),
            Some(PLENORA_CONTRACT_VERSION)
        );
    }

    #[test]
    fn contract_keys_reject_divergent_legacy_metadata() {
        // Ogni nozione presente in DUE rappresentazioni deve coincidere
        // (il lettore fallisce, non sceglie).
        let divergent_dimensions = field_with_pairs(&[
            (PLENORA_GEOMETRY_DIMENSIONS_KEY, "xy"),
            (
                GEO_METADATA_KEY,
                r#"{"crs":"EPSG:3857","dimensions":"xyz"}"#,
            ),
        ]);
        assert!(matches!(
            read_geometry_contract_keys(&divergent_dimensions),
            Err(PlenoraError::Schema(_))
        ));
        let divergent_encoding = field_with_pairs(&[
            (PLENORA_GEOMETRY_ENCODING_KEY, "wkb"),
            (GEO_METADATA_KEY, r#"{"crs":"EPSG:3857","encoding":"ewkb"}"#),
        ]);
        assert_rifiuto!(
            read_geometry_contract_keys(&divergent_encoding),
            plenora_core::ErrorCategory::Schema,
            plenora_core::ErrorPhase::Validate
        );
        let divergent_crs = field_with_pairs(&[
            (PLENORA_GEOMETRY_CRS_ID_KEY, "EPSG:4326"),
            (PLENORA_GEOMETRY_AXIS_ORDER_KEY, "unknown"),
            (GEO_METADATA_KEY, r#"{"crs":"EPSG:3857"}"#),
        ]);
        assert_rifiuto!(
            read_geometry_contract_keys(&divergent_crs),
            plenora_core::ErrorCategory::Crs,
            plenora_core::ErrorPhase::Validate
        );
        // Canonico `missing` + legacy che dichiara un CRS -> divergenza.
        let missing_with_legacy_crs = field_with_pairs(&[
            (PLENORA_GEOMETRY_CRS_RESOLUTION_KEY, "missing"),
            (GEO_METADATA_KEY, r#"{"crs":"EPSG:3857"}"#),
        ]);
        assert_rifiuto!(
            read_geometry_contract_keys(&missing_with_legacy_crs),
            plenora_core::ErrorCategory::Crs,
            plenora_core::ErrorPhase::Validate
        );
        // Forme non confrontabili (`crs_id` canonico vs oggetto legacy) ->
        // divergenza: mai una scelta arbitraria.
        let incomparable = field_with_pairs(&[
            (PLENORA_GEOMETRY_CRS_ID_KEY, "EPSG:4326"),
            (PLENORA_GEOMETRY_AXIS_ORDER_KEY, "unknown"),
            (
                GEO_METADATA_KEY,
                r#"{"crs":{"type":"GeographicCRS","name":"WGS 84"}}"#,
            ),
        ]);
        assert_rifiuto!(
            read_geometry_contract_keys(&incomparable),
            plenora_core::ErrorCategory::Crs,
            plenora_core::ErrorPhase::Validate
        );
        // PROJJSON canonico vs oggetto legacy diverso -> divergenza.
        let divergent_projjson = field_with_pairs(&[
            (
                PLENORA_GEOMETRY_CRS_DEFINITION_KEY,
                r#"{"type":"ProjectedCRS","name":"a"}"#,
            ),
            (PLENORA_GEOMETRY_CRS_DEFINITION_FORMAT_KEY, "projjson"),
            (PLENORA_GEOMETRY_AXIS_ORDER_KEY, "unknown"),
            (
                GEO_METADATA_KEY,
                r#"{"crs":{"type":"ProjectedCRS","name":"b"}}"#,
            ),
        ]);
        assert_rifiuto!(
            read_geometry_contract_keys(&divergent_projjson),
            plenora_core::ErrorCategory::Crs,
            plenora_core::ErrorPhase::Validate
        );
    }

    #[test]
    // Ogni precedenza dichiara tutti i metadati attesi della propria fixture.
    #[allow(clippy::too_many_lines)]
    fn contract_keys_complete_by_precedence_never_arbitrate() {
        // Solo legacy: adottato (completamento per precedenza).
        let legacy_only = field_with_pairs(&[(
            GEO_METADATA_KEY,
            r#"{"crs":"EPSG:3857","dimensions":"xyz","encoding":"ewkb"}"#,
        )]);
        assert_successo!(
            read_geometry_contract_keys(&legacy_only),
            CanonicalGeometryKeys {
                crs_id: Some("EPSG:3857".to_owned()),
                dimensions: Some(GeometryDimensions::Xyz),
                encoding: Some(GeometryEncoding::Ewkb),
                ..CanonicalGeometryKeys::default()
            }
        );

        // Legacy PROJJSON: adottato come definizione con formato dichiarato.
        let legacy_object = field_with_pairs(&[(
            GEO_METADATA_KEY,
            r#"{"crs":{"type":"GeographicCRS","name":"WGS 84"}}"#,
        )]);
        assert_successo!(
            read_geometry_contract_keys(&legacy_object),
            CanonicalGeometryKeys {
                crs_definition: Some(r#"{"name":"WGS 84","type":"GeographicCRS"}"#.to_owned()),
                crs_definition_format: Some(CrsDefinitionFormat::Projjson),
                ..CanonicalGeometryKeys::default()
            }
        );

        // Entrambe presenti e coerenti: ok; l'ordine delle chiavi PROJJSON
        // diverso non conta (confronto per valore JSON, non per stringa).
        let coherent = field_with_pairs(&[
            (
                PLENORA_GEOMETRY_CRS_DEFINITION_KEY,
                r#"{"name":"a","type":"ProjectedCRS"}"#,
            ),
            (PLENORA_GEOMETRY_CRS_DEFINITION_FORMAT_KEY, "projjson"),
            (PLENORA_GEOMETRY_AXIS_ORDER_KEY, "unknown"),
            (PLENORA_GEOMETRY_DIMENSIONS_KEY, "xy"),
            (
                GEO_METADATA_KEY,
                r#"{"crs":{"type":"ProjectedCRS","name":"a"},"dimensions":"xy"}"#,
            ),
        ]);
        assert_successo!(
            read_geometry_contract_keys(&coherent),
            CanonicalGeometryKeys {
                dimensions: Some(GeometryDimensions::Xy),
                axis_order: Some(AxisOrder::Unknown),
                crs_definition_format: Some(CrsDefinitionFormat::Projjson),
                crs_definition: Some(r#"{"name":"a","type":"ProjectedCRS"}"#.to_owned()),
                ..CanonicalGeometryKeys::default()
            }
        );

        // Solo lo standard esterno: `encoding` completato da `geoarrow.wkb`.
        let extension_only = field_with_pairs(&[(GEOARROW_EXTENSION_KEY, GEOARROW_WKB_EXTENSION)]);
        assert_successo!(
            read_geometry_contract_keys(&extension_only),
            CanonicalGeometryKeys {
                encoding: Some(GeometryEncoding::Wkb),
                ..CanonicalGeometryKeys::default()
            }
        );

        // Canonico presente e legacy coerente: il valore e' quello canonico
        // (coincidono) e la lettura non fallisce.
        let canonical_wins = field_with_pairs(&[
            (PLENORA_GEOMETRY_ENCODING_KEY, "ewkb"),
            (GEO_METADATA_KEY, r#"{"encoding":"ewkb"}"#),
        ]);
        assert_successo!(
            read_geometry_contract_keys(&canonical_wins),
            CanonicalGeometryKeys {
                encoding: Some(GeometryEncoding::Ewkb),
                ..CanonicalGeometryKeys::default()
            }
        );

        // Campo nudo: tutto assente, mai default.
        let bare = Field::new("geom", DataType::Binary, true);
        assert_eq!(
            read_geometry_contract_keys(&bare).expect("bare"),
            CanonicalGeometryKeys::default()
        );

        // Metadato legacy ILLEGGIBILE: errore, non rango legacy assente
        // (fail-closed). Trattandolo come assente, il
        // JSON malformato sarebbe indistinguibile da una chiave che non
        // c'e', e la risoluzione completerebbe per precedenza dalle sole
        // chiavi canoniche, scavalcando in silenzio un legacy che non e'
        // riuscita a leggere.
        let broken = field_with_pairs(&[(GEO_METADATA_KEY, "non json")]);
        assert_rifiuto!(
            read_geometry_contract_keys(&broken),
            plenora_core::ErrorCategory::Schema,
            plenora_core::ErrorPhase::Validate
        );

        // Vale anche in presenza di chiavi canoniche valide: sono proprio i
        // casi in cui un legacy rotto verrebbe altrimenti ignorato.
        let broken_with_canonical = field_with_pairs(&[
            (GEO_METADATA_KEY, "non json"),
            (PLENORA_GEOMETRY_ENCODING_KEY, "wkb"),
            (PLENORA_GEOMETRY_DIMENSIONS_KEY, "xy"),
        ]);
        assert_rifiuto!(
            read_geometry_contract_keys(&broken_with_canonical),
            plenora_core::ErrorCategory::Schema,
            plenora_core::ErrorPhase::Validate
        );

        // Legacy presente ma non canonico -> errore anche nel rango legacy.
        for (raw, category) in [
            (
                r#"{"dimensions":"2d"}"#,
                plenora_core::ErrorCategory::Schema,
            ),
            (r#"{"dimensions":42}"#, plenora_core::ErrorCategory::Schema),
            (
                r#"{"encoding":"twkb"}"#,
                plenora_core::ErrorCategory::Unsupported,
            ),
            (r#"{"crs":""}"#, plenora_core::ErrorCategory::Crs),
            (r#"{"crs":42}"#, plenora_core::ErrorCategory::Crs),
        ] {
            let field = field_with_pairs(&[(GEO_METADATA_KEY, raw)]);
            assert_rifiuto!(
                read_geometry_contract_keys(&field),
                category,
                plenora_core::ErrorPhase::Validate
            );
        }
    }
}
