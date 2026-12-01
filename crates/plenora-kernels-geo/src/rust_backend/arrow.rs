//! Esecuzione Arrow di `geo.make_valid`, `geo.polygonize` e `geo.split`
//! sopra il backend Rust, con schema, limiti e nullabilità del contratto.
//!
//! Gli errori tornano come [`PlenoraError`], il primo in ordine di riga.

use std::sync::Arc;

use geo::{CoordsIter, Geometry, LineString};
use plenora_core::arrow::array::builder::BinaryBuilder;
use plenora_core::arrow::array::{Array, ArrayRef, BinaryArray, StringArray, UInt64Array};
use plenora_core::arrow::select::{concat::concat, take::take};
use plenora_core::arrow::{DataType, Field, RecordBatch, Schema, SchemaRef};
use plenora_core::contract::arrow_metadata::{
    strip_rewritten_types_declarations, MAX_CELL_COORDINATES,
};
use plenora_core::PlenoraError;

use super::precision::Precision;
use super::{
    make_valid_wkb, polygonize_linework, residual_classes, split_polygon_by_linework, RepairMethod,
    MAX_CLEAN_VERTICES, MAX_NODING_WORK, MAX_SPLIT_WORK,
};
use crate::arrow_adapter::{
    batch_geometry_cells, decode_geometry_cell, encode_geometry, map_cells, map_nullable,
};
use crate::extended_algorithms::{split_line, ExtendedAlgorithmError};

/// Colonna di classificazione dei pezzi di `polygonize`.
pub use crate::analyze::CLASS_COLUMN;
/// Colonna di lineage dei pezzi di `split`.
pub use crate::analyze::PARENT_INDEX_COLUMN;

/// Parametri di `geo.polygonize` (config del piano, entrambi facoltativi).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PolygonizeParams {
    /// Nodare l'input prima del grafo; assente vale `true`.
    pub node_input: Option<bool>,
    /// Fallire se restano residui; assente vale `false`.
    pub require_complete: Option<bool>,
}

/// `geo.make_valid` su una tabella.
///
/// Ogni cella non-null e' riparata con `LINEWORK` e `keep_collapsed = true`,
/// come nel trasporto GEOS; i null restano null, le celle gia' valide restano
/// byte per byte. Lo schema e' quello dell'ingresso salvo la dichiarazione
/// dei tipi geometrici del campo, che la riparazione riscrive (l'analisi
/// dichiara `mixed`; [`output_geometry_field`], oracolo
/// `analyze::tests::kernel_crosscheck`).
///
/// Le differenze di contenuto dal backend GEOS sono quelle di
/// [`make_valid_wkb`].
///
/// # Errors
///
/// `PlenoraError::Crs` se il CRS non e' risolto o gli assi non sono
/// dichiarati nella sua convenzione (`AXIS_ORDER_REQUIRED`), prima delle celle;
/// `PlenoraError::Schema` se un batch ha schema diverso da quello dichiarato
/// o la colonna geometria manca o non e' WKB;
/// `PlenoraError::ResourceLimit` per una cella oltre il limite; l'errore
/// della prima cella che fallisce in ordine di riga, tradotto con
/// `From<RustBackendError>`.
pub fn make_valid_batches(
    schema: &SchemaRef,
    batches: &[RecordBatch],
    geometry_column: &str,
    precision: Precision,
) -> Result<Vec<RecordBatch>, PlenoraError> {
    for batch_arrow in batches {
        plenora_core::valida_arrow::batch(batch_arrow)?;
    }
    crate::arrow_adapter::verifica_schemi_batch(schema, batches)?;
    let geometry_index =
        crate::analyze::richiedi_ordine_assi_schema("geo.make_valid", schema, geometry_column)?;
    let mut fields: Vec<Field> = schema
        .fields()
        .iter()
        .map(|field| field.as_ref().clone())
        .collect();
    let input_geometry = schema.field(geometry_index);
    fields[geometry_index] = output_geometry_field(input_geometry, input_geometry.is_nullable());
    let output_schema = Arc::new(Schema::new_with_metadata(
        fields,
        crate::arrow_adapter::transformed_geometry_schema_metadata(schema.metadata()),
    ));
    let mut output = Vec::with_capacity(batches.len());
    for batch in batches {
        let cells = batch_geometry_cells(batch, geometry_index, geometry_column)?;
        let repaired = map_nullable(cells, |payload| {
            make_valid_wkb(payload, RepairMethod::Linework, true, precision)
                .map(Some)
                .map_err(PlenoraError::from)
        })?;
        output.push(plenora_core::batch_con_colonna(
            batch,
            output_schema.clone(),
            geometry_index,
            Arc::new(
                repaired
                    .iter()
                    .map(Option::as_deref)
                    .collect::<BinaryArray>(),
            ),
        )?);
    }
    Ok(output)
}

/// Le celle riparate da `geo.make_valid` e le parti scartate dal filtro.
pub type CelleRiparate = (Vec<Option<Vec<u8>>>, super::mantieni::PartiScartate);

/// `geo.make_valid` su una colonna gia' verificata dal runner, senza schema.
///
/// La fase di verifica ha controllato struttura WKB e contratto del campo;
/// qui le celle riparate, con il filtro `mantieni` e i conteggi delle parti
/// scartate. I null restano null.
///
/// # Errors
/// Come [`make_valid_batches_con_mantieni`], senza i rifiuti di schema e
/// buffer.
pub fn make_valid_celle(
    cells: &BinaryArray,
    precision: Precision,
    mantieni: super::mantieni::Mantieni,
) -> Result<CelleRiparate, PlenoraError> {
    let riparate = map_cells(cells, |payload| {
        make_valid_wkb(payload, RepairMethod::Linework, true, precision)
            .map(Some)
            .map_err(PlenoraError::from)
    })?;
    let mut perse = super::mantieni::PartiScartate::default();
    if mantieni == super::mantieni::Mantieni::Tutte {
        return Ok((riparate, perse));
    }
    let mut filtrate = Vec::with_capacity(riparate.len());
    for (riga, cella_riparata) in riparate.into_iter().enumerate() {
        plenora_core::avanzamento::checkpoint(0)?;
        let originale = (!cells.is_null(riga)).then(|| cells.value(riga));
        match (originale, cella_riparata) {
            (Some(originale), Some(cella_riparata)) => {
                let ingresso = crate::wkb_decoder::decode_validated(originale)?;
                let esito = crate::wkb_decoder::decode_validated(&cella_riparata)?;
                let (geometria, scarti) = super::mantieni::filtra(&ingresso, esito)?;
                crate::valida_ogc(&geometria)?;
                perse.aggiungi(scarti)?;
                filtrate.push(Some(encode_geometry(&geometria)?));
            }
            (None, None) => filtrate.push(None),
            _ => {
                return Err(PlenoraError::Internal(
                    "make_valid: null incoerenti dopo riparazione".into(),
                ))
            }
        }
    }
    plenora_core::avanzamento::checkpoint(cells.len())?;
    Ok((filtrate, perse))
}

/// Riparazione con filtro dimensionale e conteggi per il resoconto esistente.
/// I null restano null; il default conserva i byte delle celle valide.
///
/// # Errors
/// Come [`make_valid_batches`], piu' overflow dei conteggi delle parti.
pub fn make_valid_batches_con_mantieni(
    schema: &SchemaRef,
    batches: &[RecordBatch],
    geometry_column: &str,
    precision: Precision,
    mantieni: super::mantieni::Mantieni,
) -> Result<(Vec<RecordBatch>, super::mantieni::PartiScartate), PlenoraError> {
    let mut output = make_valid_batches(schema, batches, geometry_column, precision)?;
    let mut perse = super::mantieni::PartiScartate::default();
    if mantieni == super::mantieni::Mantieni::Tutte {
        return Ok((output, perse));
    }
    let index = schema
        .index_of(geometry_column)
        .map_err(|_| PlenoraError::Schema("make_valid: colonna geometria assente".into()))?;
    for (input, repaired) in batches.iter().zip(&mut output) {
        let originali = batch_geometry_cells(input, index, geometry_column)?;
        let celle = batch_geometry_cells(repaired, index, geometry_column)?;
        let mut filtrate = BinaryBuilder::new();
        for (originale, riparata) in originali.iter().zip(celle.iter()) {
            plenora_core::avanzamento::checkpoint(0)?;
            if let (Some(originale), Some(riparata)) = (originale, riparata) {
                let ingresso = crate::wkb_decoder::decode_validated(originale)?;
                let esito = crate::wkb_decoder::decode_validated(riparata)?;
                let (geometria, scarti) = super::mantieni::filtra(&ingresso, esito)?;
                crate::valida_ogc(&geometria)?;
                perse.aggiungi(scarti)?;
                filtrate.append_value(encode_geometry(&geometria)?);
            } else if originale.is_none() && riparata.is_none() {
                filtrate.append_null();
            } else {
                return Err(PlenoraError::Internal(
                    "make_valid: null incoerenti dopo riparazione".into(),
                ));
            }
        }
        plenora_core::avanzamento::checkpoint(celle.len())?;
        *repaired = plenora_core::batch_con_colonna(
            repaired,
            repaired.schema(),
            index,
            Arc::new(filtrate.finish()),
        )?;
    }
    Ok((output, perse))
}

/// `geo.polygonize` su una tabella.
///
/// Tutte le linee non-null di tutti i batch sono raccolte in una `GeometryCollection`, nodate (salvo
/// `node_input = false`) e poligonizzate. L'output ha una riga per poligono
/// e per residuo, nessun attributo propagato: la colonna geometria (il campo
/// dell'ingresso, [`output_geometry_field`]) e `__class` (`polygon`,
/// `cut_edge`, `dangle`, `invalid_ring`), in quest'ordine di classe.
///
/// Limiti come nel trasporto GEOS: [`MAX_CLEAN_VERTICES`] coordinate in
/// ingresso e in uscita, [`MAX_NODING_WORK`], `max_output_rows` geometrie.
/// Dentro ogni classe l'ordine e' quello del kernel Rust, non quello di
/// GEOS (vedi [`polygonize_linework`]). `precision` e' la precisione
/// dichiarata del noding (1 cm a terra, [`Precision::from_crs`]); il CRS
/// è quello dell'ingresso, portato dal campo geometria.
///
/// # Errors
///
/// `PlenoraError::Crs` se il CRS non e' risolto o gli assi non sono
/// dichiarati nella sua convenzione (`AXIS_ORDER_REQUIRED`), prima delle celle;
/// `PlenoraError::Schema` se un batch ha schema diverso da quello dichiarato
/// o la colonna geometria manca o non e' WKB;
/// `PlenoraError::ResourceLimit` per una cella oltre il limite; gli errori
/// di decode delle celle e del backend, tradotti.
pub fn polygonize_batches(
    schema: &SchemaRef,
    batches: &[RecordBatch],
    geometry_column: &str,
    params: PolygonizeParams,
    max_output_rows: u64,
    precision: Precision,
) -> Result<(SchemaRef, Vec<RecordBatch>), PlenoraError> {
    for batch_arrow in batches {
        plenora_core::valida_arrow::batch(batch_arrow)?;
    }
    crate::arrow_adapter::verifica_schemi_batch(schema, batches)?;
    let geometry_index =
        crate::analyze::richiedi_ordine_assi_schema("geo.polygonize", schema, geometry_column)?;
    let mut lines = Vec::new();
    for batch in batches {
        let cells = batch_geometry_cells(batch, geometry_index, geometry_column)?;
        for row in 0..cells.len() {
            if cells.is_null(row) {
                continue;
            }
            lines.push(decode_geometry_cell(cells.value(row))?);
        }
    }
    let (geometries, classes) = polygonize_geometrie(lines, params, max_output_rows, precision)?;
    // Lo schema ridotto conserva la primaria solo se era l'operando.
    let mut metadata = schema.metadata().clone();
    let primary = plenora_core::contract::arrow_schema::primary_geometry_position(schema)?;
    metadata.remove(plenora_core::contract::arrow_schema::PRIMARY_GEOMETRY_KEY);
    if primary != Some(geometry_index) {
        metadata.insert(
            plenora_core::contract::arrow_schema::PRIMARY_GEOMETRY_KEY,
            "none",
        );
    }
    let output_schema = Arc::new(Schema::new_with_metadata(
        vec![
            output_geometry_field(schema.field(geometry_index), false),
            Field::new(CLASS_COLUMN, DataType::Utf8, false),
        ],
        crate::arrow_adapter::transformed_geometry_schema_metadata(&metadata),
    ));
    let columns: Vec<ArrayRef> = vec![
        Arc::new(
            geometries
                .iter()
                .map(|cell| Some(cell.as_slice()))
                .collect::<BinaryArray>(),
        ),
        Arc::new(StringArray::from(classes)),
    ];
    let batch = RecordBatch::try_new(output_schema.clone(), columns)?;
    Ok((output_schema, vec![batch]))
}

/// `geo.polygonize` sulle linee gia' decodificate e verificate dal runner.
///
/// Rende le geometrie WKB prodotte e la classe di ciascuna (`polygon`,
/// `cut_edge`, `dangle`, `invalid_ring`), nell'ordine di
/// [`polygonize_batches`].
///
/// # Errors
/// Come [`polygonize_batches`], senza i rifiuti di schema e delle celle.
pub fn polygonize_geometrie(
    lines: Vec<Geometry<f64>>,
    params: PolygonizeParams,
    max_output_rows: u64,
    precision: Precision,
) -> Result<(Vec<Vec<u8>>, Vec<&'static str>), PlenoraError> {
    let linework = Geometry::GeometryCollection(lines.into());
    let result = polygonize_linework(
        &linework,
        params.node_input.unwrap_or(true),
        params.require_complete.unwrap_or(false),
        MAX_CLEAN_VERTICES,
        MAX_NODING_WORK,
        max_output_rows,
        MAX_CLEAN_VERTICES,
        precision,
    )?;
    let mut geometries: Vec<Vec<u8>> = Vec::new();
    let mut classes: Vec<&'static str> = Vec::new();
    for polygon in &result.polygons {
        geometries.push(encode_geometry(&Geometry::Polygon(polygon.clone()))?);
        classes.push("polygon");
    }
    for (class, lines) in residual_classes(&result) {
        for line in lines {
            geometries.push(encode_geometry(&Geometry::LineString(line.clone()))?);
            classes.push(class);
        }
    }
    Ok((geometries, classes))
}

/// `geo.split` sulle sorgenti gia' decodificate e verificate dal runner.
///
/// La lama della config e' verificata una volta in preparazione. Rende la
/// colonna `Binary` delle parti e la riga sorgente di ciascuna; le righe
/// null non producono parti.
///
/// # Errors
/// Come [`split_batches`], senza i rifiuti di schema e delle celle.
pub fn split_geometrie(
    sources: &[Option<Geometry<f64>>],
    splitter: &Geometry<f64>,
    tolerance: Option<f64>,
    max_output_rows: u64,
    precision: Precision,
) -> Result<(ArrayRef, Vec<u64>), PlenoraError> {
    let tolerance = tolerance.unwrap_or(0.0);
    let mut pieces = SplitPieces::default();
    for (index, source) in sources.iter().enumerate() {
        let Some(source) = source else {
            continue;
        };
        let parts = split_row(source, splitter, tolerance, max_output_rows, precision)?;
        pieces.push(index, &parts, max_output_rows)?;
    }
    let SplitPieces {
        mut encoded,
        parents,
    } = pieces;
    Ok((Arc::new(encoded.finish()), parents))
}

/// Il campo geometria dell'uscita di `make_valid`, `polygonize` e `split`: quello
/// dell'ingresso, con CRS, dimensioni, encoding e annotazioni utente,
/// precisione `float64`, senza riepiloghi derivati e dichiarazione dei tipi
/// geometrici, che l'operazione riscrive (l'analisi la ridichiara nel
/// contratto, `analyze::tipi`), e con la nullability del contratto: non
/// nullable per `polygonize` e `split` (una riga per geometria prodotta; una
/// sorgente null non produce righe), quella dell'ingresso per `make_valid`.
///
/// E' lo schema che l'analisi dichiara (oracolo
/// `analyze::tests::kernel_crosscheck`).
fn output_geometry_field(input: &Field, nullable: bool) -> Field {
    let mut metadata = input.metadata().clone();
    strip_rewritten_types_declarations(&mut metadata);
    metadata.insert(
        crate::arrow_adapter::PLENORA_GEOMETRY_PRECISION_KEY.to_owned(),
        "float64".to_owned(),
    );
    Field::new(input.name(), DataType::Binary, nullable).with_metadata(metadata)
}

/// L'errore dello split lineare nella lingua del passo: interno cio' che
/// non ha concluso, `ResourceLimit` un limite superato (come
/// `From<RustBackendError>` e il runner), `InvalidPlan` il resto.
fn errore_dello_split_lineare(error: ExtendedAlgorithmError) -> PlenoraError {
    match error {
        ExtendedAlgorithmError::ValidazioneNonConclusa(_)
        | ExtendedAlgorithmError::Internal(_)
        | ExtendedAlgorithmError::CalcoloNonConcluso(_) => {
            PlenoraError::Internal(error.to_string())
        }
        ExtendedAlgorithmError::CoordinateLimit { .. }
        | ExtendedAlgorithmError::OutputLimit { .. }
        | ExtendedAlgorithmError::WorkLimit { .. } => {
            PlenoraError::ResourceLimit(error.to_string())
        }
        other => PlenoraError::InvalidPlan(other.to_string()),
    }
}

/// `geo.split` su una tabella.
///
/// La riga `i` della sorgente (colonna
/// `geometry_column` di `left_batches`, concatenati) e' divisa dalla riga `i`
/// di `splitters`. Righe con uno dei due null sono saltate. Una sorgente
/// `LineString` passa da `split_line` (Rust puro gia' in GEOS-era, con
/// `tolerance`); una `Polygon`/`MultiPolygon` da
/// [`split_polygon_by_linework`] con [`MAX_CELL_COORDINATES`],
/// [`MAX_NODING_WORK`] e `max_output_rows`. Ogni parte diventa una riga con
/// gli attributi della sorgente, la geometria riscritta (nel campo
/// dell'ingresso, [`output_geometry_field`]) e `__parent_index` (`UInt64`,
/// indice della riga sorgente).
///
/// L'ordine delle righe e' quello delle sorgenti; dentro una sorgente
/// poligonale e' quello delle facce del kernel Rust, non quello di GEOS.
///
/// # Errors
///
/// `PlenoraError::Crs` se il CRS non e' risolto o gli assi non sono
/// dichiarati nella sua convenzione (`AXIS_ORDER_REQUIRED`), prima delle celle;
/// `PlenoraError::Schema` se un batch ha schema diverso da quello dichiarato;
/// `PlenoraError::InvalidPlan` se le righe dei due lati non coincidono, se
/// una sorgente non e' `LineString`/`Polygon`/`MultiPolygon`, o se le parti
/// superano `max_output_rows`; gli errori di decode e dei kernel, tradotti.
// Gli argomenti sono quelli del trasporto di 190c493 piu' la precisione
// dichiarata e meno `output_crs`: raggrupparli cambierebbe la forma del
// contratto.
#[allow(clippy::too_many_arguments)]
pub fn split_batches(
    left_schema: &SchemaRef,
    left_batches: &[RecordBatch],
    geometry_column: &str,
    splitters: &BinaryArray,
    tolerance: Option<f64>,
    max_output_rows: u64,
    precision: Precision,
) -> Result<(SchemaRef, Vec<RecordBatch>), PlenoraError> {
    for batch_arrow in left_batches {
        plenora_core::valida_arrow::batch(batch_arrow)?;
    }
    plenora_core::valida_arrow::array(splitters)?;
    crate::arrow_adapter::verifica_schemi_batch(left_schema, left_batches)?;
    let geometry_index =
        crate::analyze::richiedi_ordine_assi_schema("geo.split", left_schema, geometry_column)?;
    let left_rows = left_batches
        .iter()
        .map(RecordBatch::num_rows)
        .sum::<usize>();
    if left_rows != splitters.len() {
        return Err(PlenoraError::InvalidPlan(
            "split: righe della sorgente e dello splitter non allineate".to_owned(),
        ));
    }
    let tolerance = tolerance.unwrap_or(0.0);
    let mut pieces = SplitPieces::default();
    let mut row = 0_usize;
    for batch in left_batches {
        let cells = batch_geometry_cells(batch, geometry_index, geometry_column)?;
        for local in 0..cells.len() {
            let index = row;
            row += 1;
            // Ogni cella non-null dei due lati si valida, anche se l'altro
            // lato e' null e la coppia non produce righe (come
            // `decode_geometry_side` a 190c493): prima la sorgente, poi lo
            // splitter, in ordine di riga.
            let source = (!cells.is_null(local))
                .then(|| decode_geometry_cell(cells.value(local)))
                .transpose()?;
            let splitter = (!splitters.is_null(index))
                .then(|| decode_geometry_cell(splitters.value(index)))
                .transpose()?;
            let (Some(source), Some(splitter)) = (source, splitter) else {
                continue;
            };
            let parts = split_row(&source, &splitter, tolerance, max_output_rows, precision)?;
            pieces.push(index, &parts, max_output_rows)?;
        }
    }
    split_output(left_schema, left_batches, geometry_index, pieces)
}

/// Le parti gia' codificate e la riga sorgente di ciascuna. Le parti vanno
/// subito nel buffer della colonna d'uscita, contiguo: niente `Vec` per
/// parte e niente seconda copia alla fine (su milioni di parti il conto
/// separato costava centinaia di MB in piu').
struct SplitPieces {
    encoded: BinaryBuilder,
    parents: Vec<u64>,
}

impl Default for SplitPieces {
    fn default() -> Self {
        Self {
            encoded: BinaryBuilder::new(),
            parents: Vec::new(),
        }
    }
}

impl SplitPieces {
    /// Aggiunge le parti di una riga, con il limite `max_output_rows` sul
    /// totale gia' prodotto.
    fn push(
        &mut self,
        index: usize,
        parts: &[Geometry<f64>],
        max_output_rows: u64,
    ) -> Result<(), PlenoraError> {
        let non_rappresentabile =
            || PlenoraError::Internal("split: conteggio parti non rappresentabile".to_owned());
        let count = u64::try_from(parts.len()).map_err(|_| non_rappresentabile())?;
        let total = u64::try_from(self.parents.len()).map_err(|_| non_rappresentabile())?;
        let next = total.checked_add(count).ok_or_else(non_rappresentabile)?;
        if next > max_output_rows {
            return Err(PlenoraError::InvalidPlan(format!(
                "righe di output {next} oltre il limite max_output_rows {max_output_rows}"
            )));
        }
        let parent = u64::try_from(index).map_err(|_| {
            PlenoraError::Internal("split: indice di riga non rappresentabile".to_owned())
        })?;
        for part in parts {
            let wkb = encode_geometry(part)?;
            // Gli offset della colonna `Binary` sono `i32`: oltre, un errore
            // esplicito invece del panico del builder.
            if self.encoded.values_slice().len().saturating_add(wkb.len())
                > usize::try_from(i32::MAX).unwrap_or(usize::MAX)
            {
                return Err(PlenoraError::ResourceLimit(
                    "split: parti codificate oltre i 2 GiB di una colonna Binary".to_owned(),
                ));
            }
            self.encoded.append_value(&wkb);
            self.parents.push(parent);
        }
        Ok(())
    }
}

/// Lo split lineare di una sorgente `LineString`.
fn split_linestring(
    line: &LineString<f64>,
    splitter: &Geometry<f64>,
    tolerance: f64,
    max_output_rows: u64,
) -> Result<Vec<Geometry<f64>>, PlenoraError> {
    Ok(split_line(
        line,
        splitter,
        tolerance,
        MAX_CELL_COORDINATES,
        MAX_SPLIT_WORK,
        max_output_rows,
        MAX_CELL_COORDINATES,
    )
    .map_err(errore_dello_split_lineare)?
    .into_iter()
    .map(Geometry::LineString)
    .collect())
}

/// Le parti di una riga: split lineare per `LineString`, backend Rust per le
/// sorgenti poligonali, rifiuto per ogni altro tipo.
fn split_row(
    source: &Geometry<f64>,
    splitter: &Geometry<f64>,
    tolerance: f64,
    max_output_rows: u64,
    precision: Precision,
) -> Result<Vec<Geometry<f64>>, PlenoraError> {
    match source {
        Geometry::LineString(line) => {
            // `split_line` (codice precedente al porting) ammette un punto
            // di taglio entro `tolerance` piu' un margine numerico di `16 *
            // EPSILON` per il modulo delle coordinate: a `2^48` circa 1 m.
            // Con la spaziatura dei `f64` entro `p / 64` il margine resta
            // sotto `p / 2`, e un punto a piu' di `p` dalla linea (con
            // tolleranza nulla) non taglia; oltre, nessun calcolo.
            let magnitude = super::precision::modulo_massimo(
                line.0.iter().copied().chain(splitter.coords_iter()),
            );
            if !super::precision::coordinate_abbastanza_fitte(magnitude, precision.value()) {
                return Err(super::RustBackendError::PrecisionInsufficient.into());
            }
            split_linestring(line, splitter, tolerance, max_output_rows)
        }
        Geometry::Polygon(_) | Geometry::MultiPolygon(_) => Ok(split_polygon_by_linework(
            source,
            splitter,
            MAX_CELL_COORDINATES,
            MAX_NODING_WORK,
            max_output_rows,
            MAX_CELL_COORDINATES,
            precision,
        )?
        .into_iter()
        .map(Geometry::Polygon)
        .collect()),
        // Il tipo della cella non entra nel messaggio («errori senza dati»).
        _ => Err(PlenoraError::InvalidPlan(
            "split: attesa geometria LineString o Polygon/MultiPolygon, la cella ne ha un altro tipo"
                .to_owned(),
        )),
    }
}

/// Il batch di output di `split`: attributi della sorgente ripetuti per
/// parte, geometria riscritta, `__parent_index` in coda.
fn split_output(
    left_schema: &SchemaRef,
    left_batches: &[RecordBatch],
    geometry_index: usize,
    pieces: SplitPieces,
) -> Result<(SchemaRef, Vec<RecordBatch>), PlenoraError> {
    let SplitPieces {
        mut encoded,
        parents,
    } = pieces;
    let geometrie: ArrayRef = Arc::new(encoded.finish());
    let mut output_fields: Vec<Field> = left_schema
        .fields()
        .iter()
        .map(|field| field.as_ref().clone())
        .collect();
    let input_geometry = left_schema.field(geometry_index);
    output_fields[geometry_index] = output_geometry_field(input_geometry, false);
    output_fields.push(Field::new(PARENT_INDEX_COLUMN, DataType::UInt64, false));
    let output_schema = Arc::new(Schema::new_with_metadata(
        output_fields,
        crate::arrow_adapter::transformed_geometry_schema_metadata(left_schema.metadata()),
    ));
    let take_indices = UInt64Array::from(parents.clone());
    let mut columns: Vec<ArrayRef> = Vec::with_capacity(left_schema.fields().len() + 1);
    for index in 0..left_schema.fields().len() {
        if index == geometry_index {
            columns.push(geometrie.clone());
        } else {
            let parts = left_batches
                .iter()
                .map(|batch| batch.column(index).as_ref())
                .collect::<Vec<_>>();
            let column = if parts.is_empty() {
                plenora_core::array_vuoto(left_schema.field(index).data_type())?
            } else {
                concat(&parts)?
            };
            columns.push(take(&column, &take_indices, None)?);
        }
    }
    let parents_len = parents.len();
    columns.push(Arc::new(UInt64Array::from(parents)));
    let batch = plenora_core::batch_with_rows(output_schema.clone(), columns, parents_len)?;
    Ok((output_schema, vec![batch]))
}

// I test del trasporto Arrow di `plenora-data-tools@190c493`
// (`plenora-engine/src/geo_transport/transport.rs`) per le tre operazioni,
// senza envelope: stesse fixture, stesse attese.
#[deny(clippy::disallowed_methods)]
#[cfg(test)]
mod tests {
    use super::*;
    use geo::Relate as _;

    #[test]
    // Gli scenari avversari restano insieme con tutti gli attesi espliciti.
    #[allow(clippy::too_many_lines)]
    fn adapter_verificano_assi_prima_delle_celle() {
        let linea = linestring_wkb_le(&[(12.0, 45.0), (22.0, 45.0)]);
        let lama = point_wkb_le(17.0, 45.0);
        let malformato = vec![1_u8, 2, 3];
        for ordine in [
            None,
            Some("unknown"),
            Some("northing_easting"),
            Some("easting_northing"),
        ] {
            let mut campo = geometry_output_field("geometry", CRS).unwrap();
            let mut md = campo.metadata().clone();
            md.remove("plenora.geometry.axis_order");
            if let Some(ordine) = ordine {
                md.insert("plenora.geometry.axis_order".to_owned(), ordine.to_owned());
            }
            campo = campo.with_metadata(md);
            let schema = Arc::new(Schema::new(vec![campo]));
            for payload in [&linea, &malformato] {
                let batch = RecordBatch::try_new(
                    schema.clone(),
                    vec![Arc::new(BinaryArray::from(vec![payload.as_slice()]))],
                )
                .unwrap();
                for batches in [vec![], vec![batch.slice(0, 0)], vec![batch.clone()]] {
                    let righe = batches.iter().map(RecordBatch::num_rows).sum();
                    let splitters = BinaryArray::from(vec![lama.as_slice(); righe]);
                    let split = split_batches(
                        &schema,
                        &batches,
                        "geometry",
                        &splitters,
                        None,
                        100,
                        precisione(),
                    );
                    let riparata = make_valid_batches(&schema, &batches, "geometry", precisione());
                    let poligoni = polygonize_batches(
                        &schema,
                        &batches,
                        "geometry",
                        PolygonizeParams::default(),
                        100,
                        precisione(),
                    );
                    let risultati = [
                        riparata.as_ref().map(|_| ()),
                        poligoni.as_ref().map(|_| ()),
                        split.as_ref().map(|_| ()),
                    ];
                    for risultato in risultati {
                        if ordine != Some("easting_northing") {
                            let errore = risultato
                                .expect_err("rifiuto atteso: categoria verificata dalla prova");
                            assert!(
                                matches!(errore, PlenoraError::Crs(_)),
                                "{ordine:?}: {errore:?}"
                            );
                            assert_eq!(errore.category(), plenora_core::ErrorCategory::Crs);
                            assert_eq!(errore.phase(), plenora_core::ErrorPhase::Validate);
                            assert!(errore.to_string().contains("AXIS_ORDER_REQUIRED"));
                        } else if payload == &linea || righe == 0 {
                            risultato.unwrap();
                        } else {
                            let errore = risultato.expect_err("WKB troncato");
                            assert_eq!(errore.category(), plenora_core::ErrorCategory::InvalidPlan);
                            assert_eq!(errore.phase(), plenora_core::ErrorPhase::Validate);
                        }
                    }
                    if ordine == Some("easting_northing") && (payload == &linea || righe == 0) {
                        let riparata = riparata.as_ref().expect("assi e celle valide");
                        assert_eq!(riparata.len(), batches.len());
                        assert_eq!(
                            riparata.iter().map(RecordBatch::num_rows).sum::<usize>(),
                            righe
                        );
                        let mut metadata = schema.field(0).metadata().clone();
                        metadata.insert(
                            "plenora.geometry.precision".to_owned(),
                            "float64".to_owned(),
                        );
                        let campo = schema.field(0).clone().with_metadata(metadata);
                        for batch in riparata {
                            assert_eq!(batch.schema().fields().len(), 1);
                            assert_eq!(batch.schema().field(0), &campo);
                            let cells = batch
                                .column(0)
                                .as_any()
                                .downcast_ref::<BinaryArray>()
                                .expect("WKB");
                            for row in 0..cells.len() {
                                assert_eq!(cells.value(row), linea);
                            }
                        }
                        let (polygon_schema, polygons) = poligoni.as_ref().expect("linea valida");
                        assert_eq!(polygons.len(), 1);
                        assert_eq!(polygons[0].num_rows(), righe);
                        assert_eq!(polygon_schema.field(0), &campo.clone().with_nullable(false));
                        assert_eq!(
                            polygon_schema.field(1),
                            &Field::new(CLASS_COLUMN, DataType::Utf8, false)
                        );
                        if righe == 1 {
                            let cells = polygons[0]
                                .column(0)
                                .as_any()
                                .downcast_ref::<BinaryArray>()
                                .expect("WKB");
                            assert!(geometry_from_wkb(cells.value(0))
                                .unwrap()
                                .relate(&geometry_from_wkb(&linea).unwrap())
                                .is_equal_topo());
                            let classes = polygons[0]
                                .column(1)
                                .as_any()
                                .downcast_ref::<StringArray>()
                                .expect("classe");
                            assert_eq!(classes.value(0), "dangle");
                        }
                        let (split_schema, pieces) = split.as_ref().expect("split valido");
                        assert_eq!(pieces.len(), 1);
                        assert_eq!(pieces[0].num_rows(), 2 * righe);
                        assert_eq!(split_schema.field(0), &campo.with_nullable(false));
                        assert_eq!(
                            split_schema.field(1),
                            &Field::new(PARENT_INDEX_COLUMN, DataType::UInt64, false)
                        );
                    }
                    if ordine == Some("easting_northing") && payload == &linea && righe == 1 {
                        let (_, pezzi) = split.unwrap();
                        let celle = pezzi[0]
                            .column(0)
                            .as_any()
                            .downcast_ref::<BinaryArray>()
                            .unwrap();
                        let attesi = [
                            linestring_wkb_le(&[(12.0, 45.0), (17.0, 45.0)]),
                            linestring_wkb_le(&[(17.0, 45.0), (22.0, 45.0)]),
                        ];
                        assert_eq!(celle.len(), 2);
                        for (i, atteso) in attesi.iter().enumerate() {
                            assert_eq!(
                                geometry_from_wkb(celle.value(i)).unwrap(),
                                geometry_from_wkb(atteso).unwrap()
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn adapter_rifiutano_schemi_divergenti() {
        let campo = crate::arrow_adapter::geometry_output_field("geometry", "EPSG:32632").unwrap();
        let schema = Arc::new(Schema::new(vec![campo.clone()]));
        let payload = linestring_wkb_le(&[(12.0, 45.0), (13.0, 46.0)]);
        let buono = RecordBatch::try_new(
            schema.clone(),
            vec![Arc::new(BinaryArray::from(vec![payload.as_slice()]))],
        )
        .unwrap();
        for ordine in ["unknown", "lat_lon", "northing_easting"] {
            let mut md = campo.metadata().clone();
            md.insert("plenora.geometry.axis_order".to_owned(), ordine.to_owned());
            let diverso = Arc::new(Schema::new(vec![campo.clone().with_metadata(md)]));
            let errato = RecordBatch::try_new(diverso, buono.columns().to_vec()).unwrap();
            for batches in [
                vec![errato.clone()],
                vec![buono.clone(), errato.clone()],
                vec![errato.slice(0, 0)],
            ] {
                assert!(matches!(
                    make_valid_batches(&schema, &batches, "geometry", precisione()),
                    Err(PlenoraError::Schema(_))
                ));
                assert!(matches!(
                    polygonize_batches(
                        &schema,
                        &batches,
                        "geometry",
                        PolygonizeParams::default(),
                        100,
                        precisione()
                    ),
                    Err(PlenoraError::Schema(_))
                ));
                let splitters =
                    BinaryArray::from(vec![
                        payload.as_slice();
                        batches.iter().map(RecordBatch::num_rows).sum()
                    ]);
                assert!(matches!(
                    split_batches(
                        &schema,
                        &batches,
                        "geometry",
                        &splitters,
                        None,
                        100,
                        precisione()
                    ),
                    Err(PlenoraError::Schema(_))
                ));
            }
        }
    }

    /// A `2^48` il margine numerico di `split_line` vale circa 1 m: un punto
    /// a 25 cm dalla linea taglierebbe con tolleranza nulla. La spaziatura
    /// delle coordinate si confronta con la precisione: errore esplicito.
    /// Vicino all'origine il punto a 25 cm non taglia, quello sulla linea
    /// si'.
    #[test]
    fn split_lineare_rispetta_la_precisione() {
        let centimetro = Precision::new(0.01).unwrap();
        let caso = |base: f64, scarto: f64| {
            split_row(
                &Geometry::LineString(LineString::from(vec![(base, 0.0), (base + 10.0, 0.0)])),
                &Geometry::Point(geo::Point::new(base + 5.0, scarto)),
                0.0,
                16,
                centimetro,
            )
        };
        assert!(matches!(
            caso(2_f64.powi(48), 0.25),
            Err(PlenoraError::Unsupported(_))
        ));
        assert_eq!(caso(0.0, 0.25).unwrap().len(), 1);
        assert_eq!(caso(0.0, 0.0).unwrap().len(), 2);
        assert_eq!(caso(2_f64.powi(30), 0.25).unwrap().len(), 1);
    }

    /// Precisione dei test: coordinate astratte fino a qualche decina di
    /// unita', un milionesimo di unita' (la griglia degli overlay resta sotto).
    fn precisione() -> Precision {
        Precision::new(1e-6).unwrap()
    }
    use crate::arrow_adapter::geometry_output_field;
    use crate::geometry_from_wkb;
    use crate::test_support::{linestring_wkb_le, point_wkb_le, polygon_wkb_le};
    use geo::Area;
    use plenora_core::arrow::array::Int64Array;
    use plenora_core::contract::arrow_metadata::DEFAULT_GEOMETRY_COLUMN;

    const CRS: &str = "EPSG:3857";

    fn square_wkb(size: f64) -> Vec<u8> {
        polygon_wkb_le(&[
            (0.0, 0.0),
            (size, 0.0),
            (size, size),
            (0.0, size),
            (0.0, 0.0),
        ])
    }

    fn fixture_batch(cells: &[Option<&Vec<u8>>]) -> (SchemaRef, RecordBatch) {
        let campo = geometry_output_field(DEFAULT_GEOMETRY_COLUMN, CRS).expect("campo geometria");
        let mut metadata = campo.metadata().clone();
        metadata.insert(
            "plenora.geometry.axis_order".to_owned(),
            "easting_northing".to_owned(),
        );
        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            campo.with_metadata(metadata),
        ]));
        let ids = (0..cells.len())
            .map(|row| i64::try_from(row).unwrap())
            .collect::<Vec<_>>();
        let batch = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(Int64Array::from(ids)),
                Arc::new(
                    cells
                        .iter()
                        .map(|cell| cell.map(Vec::as_slice))
                        .collect::<BinaryArray>(),
                ),
            ],
        )
        .expect("batch");
        (schema, batch)
    }

    fn column<'a, T: 'static>(batch: &'a RecordBatch, schema: &SchemaRef, name: &str) -> &'a T {
        batch
            .column(schema.index_of(name).unwrap())
            .as_any()
            .downcast_ref::<T>()
            .unwrap()
    }

    #[test]
    fn make_valid_repairs_bowtie_and_preserves_valid_geometries() {
        let bowtie = polygon_wkb_le(&[(0.0, 0.0), (2.0, 2.0), (0.0, 2.0), (2.0, 0.0), (0.0, 0.0)]);
        let errore = geometry_from_wkb(&bowtie).expect_err("farfalla invalida");
        assert_eq!(errore.category(), plenora_core::ErrorCategory::InvalidPlan);
        assert_eq!(errore.phase(), plenora_core::ErrorPhase::Validate);
        let square = square_wkb(2.0);
        let (schema, batch) = fixture_batch(&[Some(&bowtie), None, Some(&square)]);
        let output = make_valid_batches(&schema, &[batch], DEFAULT_GEOMETRY_COLUMN, precisione())
            .expect("make_valid");
        let cells = column::<BinaryArray>(&output[0], &schema, DEFAULT_GEOMETRY_COLUMN);
        let repaired = geometry_from_wkb(cells.value(0)).expect("riparata");
        crate::rust_backend::assert_bowtie_repaired(&repaired);
        assert!((repaired.unsigned_area() - 2.0).abs() < 1e-12);
        assert!(cells.is_null(1));
        assert_eq!(cells.value(2), square.as_slice());
        let mut expected_field = schema.field(1).clone();
        let mut metadata = expected_field.metadata().clone();
        metadata.insert("plenora.geometry.precision", "float64");
        expected_field = expected_field.with_metadata(metadata);
        assert_eq!(output[0].schema().field(0), schema.field(0));
        assert_eq!(output[0].schema().field(1), &expected_field);
        assert_eq!(output[0].schema().metadata(), schema.metadata());
    }

    #[test]
    fn make_valid_mantieni_collasso_null_default_e_batch() {
        use super::super::mantieni::{Mantieni, PartiScartate};
        let collassato = polygon_wkb_le(&[(0.0, 0.0), (2.0, 0.0), (4.0, 0.0), (0.0, 0.0)]);
        let (schema, batch) = fixture_batch(&[Some(&collassato), None]);
        let batches = [batch.clone(), batch];
        let storico = make_valid_batches(&schema, &batches, DEFAULT_GEOMETRY_COLUMN, precisione())
            .expect("storico");
        let (tutte, perse) = make_valid_batches_con_mantieni(
            &schema,
            &batches,
            DEFAULT_GEOMETRY_COLUMN,
            precisione(),
            Mantieni::Tutte,
        )
        .expect("tutte");
        assert_eq!(tutte, storico);
        assert_eq!(perse, PartiScartate::default());
        let (filtrate, perse) = make_valid_batches_con_mantieni(
            &schema,
            &batches,
            DEFAULT_GEOMETRY_COLUMN,
            precisione(),
            Mantieni::TipoIngresso,
        )
        .expect("filtrate");
        assert!(perse.lines > 0);
        assert_eq!((perse.points, perse.areas), (0, 0));
        let (_, singole) = make_valid_batches_con_mantieni(
            &schema,
            &batches[..1],
            DEFAULT_GEOMETRY_COLUMN,
            precisione(),
            Mantieni::TipoIngresso,
        )
        .expect("un batch");
        assert_eq!(perse.lines, singole.lines * 2);
        for batch in filtrate {
            let cells = column::<BinaryArray>(&batch, &schema, DEFAULT_GEOMETRY_COLUMN);
            assert_eq!(
                geometry_from_wkb(cells.value(0)).expect("multi vuota"),
                Geometry::MultiPolygon(geo::MultiPolygon(vec![]))
            );
            assert!(cells.is_null(1));
        }
    }

    #[test]
    fn make_valid_mantieni_rifiuta_promozione_multipoligono_invalido() {
        let square = square_wkb(2.0);
        let mut collection = vec![1_u8, 7, 0, 0, 0, 2, 0, 0, 0];
        collection.extend_from_slice(&square);
        collection.extend_from_slice(&square);
        let (schema, batch) = fixture_batch(&[Some(&collection)]);
        make_valid_batches(
            &schema,
            std::slice::from_ref(&batch),
            DEFAULT_GEOMETRY_COLUMN,
            precisione(),
        )
        .expect("collezione valida");
        let error = make_valid_batches_con_mantieni(
            &schema,
            &[batch],
            DEFAULT_GEOMETRY_COLUMN,
            precisione(),
            super::super::mantieni::Mantieni::TipoIngresso,
        )
        .expect_err("promozione invalida");
        assert_eq!(error.category(), plenora_core::ErrorCategory::InvalidPlan);
    }

    #[test]
    fn polygonize_classifies_faces_and_residuals() {
        // quadrato chiuso + dangle: attesi un poligono e un dangle.
        let ring = linestring_wkb_le(&[(0.0, 0.0), (1.0, 0.0), (1.0, 1.0), (0.0, 1.0), (0.0, 0.0)]);
        let tail = linestring_wkb_le(&[(1.0, 1.0), (3.0, 3.0)]);
        let mut collection = vec![1_u8, 7, 0, 0, 0, 2, 0, 0, 0];
        collection.extend_from_slice(&ring);
        collection.extend_from_slice(&tail);
        let (schema, batch) = fixture_batch(&[Some(&collection)]);
        let (out_schema, batches) = polygonize_batches(
            &schema,
            &[batch],
            DEFAULT_GEOMETRY_COLUMN,
            PolygonizeParams::default(),
            16,
            precisione(),
        )
        .expect("polygonize");
        let classes = column::<StringArray>(&batches[0], &out_schema, CLASS_COLUMN);
        let classes: Vec<&str> = (0..batches[0].num_rows())
            .map(|row| classes.value(row))
            .collect();
        assert_eq!(classes, ["polygon", "dangle"]);
        assert_eq!(out_schema.fields().len(), 2, "nessun attributo propagato");
    }

    #[test]
    fn adapter_multigeometria_preservano_passanti_e_primaria() {
        use plenora_core::contract::arrow_schema::{
            primary_geometry_position, PRIMARY_GEOMETRY_KEY,
        };
        let ring = linestring_wkb_le(&[(0.0, 0.0), (1.0, 0.0), (1.0, 1.0), (0.0, 1.0), (0.0, 0.0)]);
        let (base_schema, base) = fixture_batch(&[Some(&ring), None]);
        let baseline = polygonize_batches(
            &base_schema,
            std::slice::from_ref(&base),
            "geometry",
            PolygonizeParams::default(),
            16,
            precisione(),
        )
        .unwrap();
        for primary in [None, Some("none"), Some("10"), Some("20")] {
            let mut fields: Vec<_> = base_schema
                .fields()
                .iter()
                .map(|f| f.as_ref().clone())
                .collect();
            let mut metadata = fields[1].metadata().clone();
            metadata.insert(
                plenora_core::contract::arrow_metadata::PLENORA_FIELD_ID_KEY,
                "10",
            );
            fields[1] = fields[1].clone().with_metadata(metadata);
            let mut other = geometry_output_field("other", "EPSG:4326").unwrap();
            let mut metadata = other.metadata().clone();
            metadata.insert(
                plenora_core::contract::arrow_metadata::PLENORA_FIELD_ID_KEY,
                "20",
            );
            metadata.insert("plenora.geometry.axis_order", "lat_lon");
            metadata.insert("plenora.geometry.precision", "float32");
            other = other.with_metadata(metadata).with_nullable(true);
            fields.push(other.clone());
            let mut metadata = base_schema.metadata().clone();
            if let Some(primary) = primary {
                metadata.insert(PRIMARY_GEOMETRY_KEY, primary);
            }
            let schema = Arc::new(Schema::new_with_metadata(fields, metadata));
            let point = point_wkb_le(45.0, 12.0);
            let passante: ArrayRef =
                Arc::new(BinaryArray::from(vec![None, Some(point.as_slice())]));
            let mut columns = base.columns().to_vec();
            columns.push(passante.clone());
            let batch = RecordBatch::try_new(schema.clone(), columns).unwrap();
            let repaired = make_valid_batches(
                &schema,
                std::slice::from_ref(&batch),
                "geometry",
                precisione(),
            )
            .unwrap();
            assert_eq!(repaired[0].column(2).to_data(), passante.to_data());
            assert_eq!(repaired[0].schema().field(2), &other);
            assert_eq!(
                primary_geometry_position(&repaired[0].schema()).unwrap(),
                primary_geometry_position(&schema).unwrap()
            );
            let (output_schema, output) = polygonize_batches(
                &schema,
                &[batch],
                "geometry",
                PolygonizeParams::default(),
                16,
                precisione(),
            )
            .unwrap();
            assert_eq!(
                primary_geometry_position(&output_schema).unwrap(),
                if primary == Some("10") { Some(0) } else { None }
            );
            assert_eq!(output[0].columns(), baseline.1[0].columns());
        }
    }

    #[test]
    fn polygonize_honours_require_complete_and_the_row_limit() {
        let ring = linestring_wkb_le(&[(0.0, 0.0), (1.0, 0.0), (1.0, 1.0), (0.0, 1.0), (0.0, 0.0)]);
        let tail = linestring_wkb_le(&[(1.0, 1.0), (3.0, 3.0)]);
        let (schema, batch) = fixture_batch(&[Some(&ring), None, Some(&tail)]);
        let complete = PolygonizeParams {
            node_input: None,
            require_complete: Some(true),
        };
        assert!(matches!(
            polygonize_batches(
                &schema,
                std::slice::from_ref(&batch),
                DEFAULT_GEOMETRY_COLUMN,
                complete,
                16,
                precisione()
            ),
            Err(PlenoraError::InvalidPlan(_))
        ));
        assert!(matches!(
            polygonize_batches(
                &schema,
                &[batch],
                DEFAULT_GEOMETRY_COLUMN,
                PolygonizeParams::default(),
                1,
                precisione()
            ),
            Err(PlenoraError::ResourceLimit(_))
        ));
    }

    #[test]
    fn split_produces_pieces_with_lineage_and_conserves_measures() {
        let line = linestring_wkb_le(&[(0.0, 0.0), (10.0, 0.0)]);
        let cutter = point_wkb_le(5.0, 0.0);
        let (schema, batch) = fixture_batch(&[Some(&line), None]);
        let splitters = [Some(cutter.as_slice()), Some(cutter.as_slice())]
            .into_iter()
            .collect::<BinaryArray>();
        let (out_schema, batches) = split_batches(
            &schema,
            &[batch],
            DEFAULT_GEOMETRY_COLUMN,
            &splitters,
            None,
            16,
            precisione(),
        )
        .expect("split lineare");
        assert_eq!(batches[0].num_rows(), 2);
        let parents = column::<UInt64Array>(&batches[0], &out_schema, PARENT_INDEX_COLUMN);
        assert_eq!(parents.values(), &[0, 0]);
        let ids = column::<Int64Array>(&batches[0], &out_schema, "id");
        assert_eq!(ids.values(), &[0, 0]);
        let cells = column::<BinaryArray>(&batches[0], &out_schema, DEFAULT_GEOMETRY_COLUMN);
        let total: f64 = (0..2)
            .map(|row| match geometry_from_wkb(cells.value(row)).unwrap() {
                Geometry::LineString(piece) => geo::algorithm::line_measures::Length::length(
                    &geo::algorithm::line_measures::Euclidean,
                    &piece,
                ),
                other => panic!("atteso LineString: {other:?}"),
            })
            .sum();
        assert!((total - 10.0).abs() < 1e-9);

        // split poligonale: quadrato tagliato da una retta verticale.
        let square = square_wkb(2.0);
        let blade = linestring_wkb_le(&[(1.0, -1.0), (1.0, 3.0)]);
        let (schema, batch) = fixture_batch(&[Some(&square)]);
        let splitters = std::iter::once(Some(blade.as_slice())).collect::<BinaryArray>();
        let (out_schema, batches) = split_batches(
            &schema,
            std::slice::from_ref(&batch),
            DEFAULT_GEOMETRY_COLUMN,
            &splitters,
            None,
            16,
            precisione(),
        )
        .expect("split poligonale");
        assert_eq!(batches[0].num_rows(), 2);
        let cells = column::<BinaryArray>(&batches[0], &out_schema, DEFAULT_GEOMETRY_COLUMN);
        let total: f64 = (0..2)
            .map(|row| geometry_from_wkb(cells.value(row)).unwrap().unsigned_area())
            .sum();
        assert!((total - 4.0).abs() < 1e-9);

        // tipo sorgente non supportato.
        let point = point_wkb_le(0.0, 0.0);
        let (schema, bad) = fixture_batch(&[Some(&point)]);
        assert!(matches!(
            split_batches(
                &schema,
                &[bad],
                DEFAULT_GEOMETRY_COLUMN,
                &splitters,
                None,
                16,
                precisione()
            ),
            Err(PlenoraError::InvalidPlan(_))
        ));

        // righe non allineate.
        let (schema, batch) = fixture_batch(&[Some(&square), Some(&square)]);
        assert!(matches!(
            split_batches(
                &schema,
                &[batch],
                DEFAULT_GEOMETRY_COLUMN,
                &splitters,
                None,
                16,
                precisione()
            ),
            Err(PlenoraError::InvalidPlan(_))
        ));
    }

    /// Ogni cella non-null dei due
    /// lati e' validata anche quando la coppia non produce righe perche'
    /// l'altro lato e' null.
    #[test]
    fn split_validates_both_sides_even_when_the_pair_is_skipped() {
        let square = square_wkb(2.0);
        let malformed = vec![1_u8, 2, 3];
        let bowtie = polygon_wkb_le(&[(0.0, 0.0), (2.0, 2.0), (0.0, 2.0), (2.0, 0.0), (0.0, 0.0)]);
        let blade = linestring_wkb_le(&[(1.0, -1.0), (1.0, 3.0)]);
        // Sorgente null, splitter malformato o invalido.
        for bad in [&malformed, &bowtie] {
            let (schema, batch) = fixture_batch(&[None]);
            let splitters = std::iter::once(Some(bad.as_slice())).collect::<BinaryArray>();
            let errore = split_batches(
                &schema,
                &[batch],
                DEFAULT_GEOMETRY_COLUMN,
                &splitters,
                None,
                16,
                precisione(),
            )
            .expect_err("splitter non valido accettato accanto a una sorgente null");
            assert_eq!(errore.category(), plenora_core::ErrorCategory::InvalidPlan);
            assert_eq!(errore.phase(), plenora_core::ErrorPhase::Validate);
        }
        // Splitter null, sorgente malformata o invalida.
        for bad in [&malformed, &bowtie] {
            let (schema, batch) = fixture_batch(&[Some(bad)]);
            let splitters = std::iter::once(None::<&[u8]>).collect::<BinaryArray>();
            let errore = split_batches(
                &schema,
                &[batch],
                DEFAULT_GEOMETRY_COLUMN,
                &splitters,
                None,
                16,
                precisione(),
            )
            .expect_err("sorgente non valida accettata accanto a uno splitter null");
            assert_eq!(errore.category(), plenora_core::ErrorCategory::InvalidPlan);
            assert_eq!(errore.phase(), plenora_core::ErrorPhase::Validate);
        }
        // Coppie valide con un lato null: nessuna riga, nessun errore.
        let (schema, batch) = fixture_batch(&[Some(&square), None]);
        let splitters = [None, Some(blade.as_slice())]
            .into_iter()
            .collect::<BinaryArray>();
        let (_, batches) = split_batches(
            &schema,
            &[batch],
            DEFAULT_GEOMETRY_COLUMN,
            &splitters,
            None,
            16,
            precisione(),
        )
        .expect("lati validi");
        assert_eq!(batches[0].num_rows(), 0);
    }

    #[test]
    fn split_enforces_max_output_rows_across_rows() {
        // La lama va da bordo a bordo: nessun dangle, due facce, nessun
        // residuo. Ogni sorgente da sola sta nel limite 3 (anche nel budget
        // del polygonize, che conta pure i residui scartati); solo il totale
        // cumulato, 4, lo supera.
        let square = square_wkb(2.0);
        let blade = linestring_wkb_le(&[(1.0, 0.0), (1.0, 2.0)]);
        let one = |rows: usize| {
            let cells = vec![Some(&square); rows];
            let (schema, batch) = fixture_batch(&cells);
            let splitters =
                std::iter::repeat_n(Some(blade.as_slice()), rows).collect::<BinaryArray>();
            split_batches(
                &schema,
                &[batch],
                DEFAULT_GEOMETRY_COLUMN,
                &splitters,
                None,
                3,
                precisione(),
            )
        };
        let single = one(1).expect("una sorgente sta nel limite");
        assert_eq!(single.1[0].num_rows(), 2);
        let message = match one(2) {
            Err(PlenoraError::InvalidPlan(message)) => message,
            other => panic!("atteso il limite cumulato: {other:?}"),
        };
        assert!(
            message.contains("max_output_rows"),
            "errore del limite cumulato di split_batches: {message}"
        );
    }
}
