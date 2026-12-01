//! Dissolve poligonale per campi. Ordine naturale delle chiavi, righe stabili.

#![allow(clippy::similar_names)] // Singolare e plurale per gruppi, nomi e colonne.

use crate::analyze::config::DissolveConfig;
use crate::rust_backend::precision::Precision;
use geo::Geometry;
use plenora_core::arrow::array::{Array, ArrayRef, BinaryArray, RecordBatch, UInt64Array};
use plenora_core::arrow::select::take::take;
use plenora_core::arrow::{DataType, Field, Schema};
use plenora_core::{PlenoraError, Result};
use plenora_kernels_table::aggregation::{Aggregate, Aggregation};
use std::sync::Arc;

/// Nome interno disgiunto dai campi e dagli alias richiesti.
pub(crate) fn nome_gruppo(schema: &Schema, aggregations: &[Aggregation]) -> String {
    let mut name = "__plenora_dissolve_group".to_owned();
    while schema.index_of(&name).is_ok() || aggregations.iter().any(|a| a.alias == name) {
        name.push('_');
    }
    name
}

/// Restituisce geometria, chiavi e aggregati, in quest'ordine, e numero di righe.
///
/// Senza chiavi si forma un solo gruppo, anche vuoto: geometria null,
/// conteggi zero, concatenazione vuota e altri aggregati null.
///
/// # Errors
/// Rifiuti delle chiavi, degli aggregati e dell'unione alla precisione del CRS;
/// indici e conteggi non rappresentabili, annullamento e scadenza ai checkpoint.
#[allow(clippy::too_many_lines)] // Unione e attributi condividono la stessa partizione delle righe.
pub fn dissolve_by_fields(
    batch: &RecordBatch,
    geometry_index: usize,
    config: &DissolveConfig,
    precision: Precision,
    limits: &plenora_kernels_table::Limits,
) -> Result<(Vec<ArrayRef>, usize)> {
    plenora_core::valida_arrow::batch(batch)?;
    let keys = prepara_chiavi(&batch.schema(), geometry_index, config, limits)?;
    let cells = batch
        .columns()
        .get(geometry_index)
        .and_then(|column| column.as_any().downcast_ref::<BinaryArray>())
        .ok_or_else(|| PlenoraError::Schema("dissolve: geometria WKB assente".into()))?;
    let decoded = crate::arrow_adapter::map_nullable(cells, |cell| {
        crate::arrow_adapter::decode_geometry_cell(cell).map(Some)
    })?;
    dissolve_geometrie(batch, &keys, config, precision, limits, decoded)
}

/// La preparazione di `geo.dissolve`, una volta per passo: config validata
/// contro lo schema e indici delle chiavi risolti; la geometria non e' una
/// chiave ne' un aggregato.
///
/// # Errors
/// Quelli di [`valida_config`]; `InvalidPlan` se la geometria e' fra le
/// chiavi o gli aggregati.
pub fn prepara_chiavi(
    schema: &Schema,
    geometry_index: usize,
    config: &DissolveConfig,
    limits: &plenora_kernels_table::Limits,
) -> Result<Vec<usize>> {
    valida_config(schema, config, limits)?;
    let keys = config
        .group_by
        .iter()
        .map(|name| schema.index_of(name).map_err(PlenoraError::from))
        .collect::<Result<Vec<_>>>()?;
    if keys.contains(&geometry_index)
        || config
            .aggregations
            .iter()
            .any(|aggregation| schema.index_of(&aggregation.column).ok() == Some(geometry_index))
    {
        return Err(PlenoraError::InvalidPlan(
            "dissolve: la geometria non e' un attributo aggregabile".into(),
        ));
    }
    Ok(keys)
}

/// [`dissolve_by_fields`] su dati gia' verificati dal runner.
///
/// Chiavi gia' preparate ([`prepara_chiavi`]) e geometrie gia' decodificate
/// e verificate OGC dalla fase di verifica; `decoded` ha una voce per riga
/// di `batch`.
///
/// # Errors
/// Come [`dissolve_by_fields`], senza i rifiuti di config e delle celle.
#[allow(clippy::too_many_lines)] // Unione e attributi condividono la stessa partizione delle righe.
pub fn dissolve_geometrie(
    batch: &RecordBatch,
    keys: &[usize],
    config: &DissolveConfig,
    precision: Precision,
    limits: &plenora_kernels_table::Limits,
    mut decoded: Vec<Option<Geometry<f64>>>,
) -> Result<(Vec<ArrayRef>, usize)> {
    let groups = if keys.is_empty() {
        vec![(0..batch.num_rows()).collect()]
    } else {
        gruppi_in_ordine_verificato("geo.dissolve", batch, keys)?
    };
    let mut output = Vec::with_capacity(groups.len());
    let mut representatives = Vec::with_capacity(groups.len());
    for rows in &groups {
        plenora_core::avanzamento::checkpoint(0)?;
        let mut geometries: Vec<Geometry<f64>> = Vec::new();
        for &row in rows {
            plenora_core::avanzamento::checkpoint(1)?;
            if let Some(geometry) = decoded[row].take() {
                geometries.push(geometry);
            }
        }
        let dissolved = if geometries.is_empty() {
            None
        } else {
            Some(
                crate::topology::dissolve_validated(&geometries, precision)
                    .map_err(|error| errore_topologico(&error))?,
            )
        };
        output.push(
            dissolved
                .as_ref()
                .map(crate::arrow_adapter::encode_geometry)
                .transpose()?,
        );
        representatives.push(
            rows.first()
                .map(|&row| u64::try_from(row))
                .transpose()
                .map_err(|_| {
                    PlenoraError::ResourceLimit("indice dissolve non rappresentabile".into())
                })?,
        );
        plenora_core::avanzamento::checkpoint(0)?;
    }
    let indices = UInt64Array::from(representatives);
    let mut columns: Vec<ArrayRef> = vec![Arc::new(
        output.iter().map(Option::as_deref).collect::<BinaryArray>(),
    )];
    for &key in keys {
        columns.push(take(batch.column(key).as_ref(), &indices, None)?);
    }
    if !config.aggregations.is_empty() {
        let name = nome_gruppo(&batch.schema(), &config.aggregations);
        let mut fields = batch.schema().fields().to_vec();
        fields.push(Arc::new(Field::new(&name, DataType::UInt64, false)));
        let mut values = batch.columns().to_vec();
        let mut ids = vec![0_u64; batch.num_rows()];
        for (index, rows) in groups.iter().enumerate() {
            let id = u64::try_from(index)
                .map_err(|_| PlenoraError::ResourceLimit("gruppi non rappresentabili".into()))?;
            for &row in rows {
                plenora_core::avanzamento::checkpoint(1)?;
                ids[row] = id;
            }
        }
        values.push(Arc::new(UInt64Array::from(ids)));
        let source = plenora_core::batch_with_rows(
            Arc::new(Schema::new_with_metadata(
                fields,
                batch.schema().metadata().clone(),
            )),
            values,
            batch.num_rows(),
        )?;
        let attributes = plenora_kernels_table::aggregation::aggregate_con_limiti(
            &source,
            &Aggregate {
                group_by: vec![name.clone()],
                aggregations: config.aggregations.clone(),
            },
            limits,
        )?;
        let attributes = plenora_kernels_table::aggregation::sort(
            &attributes,
            &plenora_kernels_table::aggregation::Sort {
                columns: vec![name],
                ascending: true,
            },
        )?;
        if batch.num_rows() == 0 && keys.is_empty() {
            for (aggregation, field) in config
                .aggregations
                .iter()
                .zip(attributes.schema().fields().iter().skip(1))
            {
                use plenora_kernels_table::aggregation::AggFunction;
                columns.push(match aggregation.function {
                    AggFunction::Count | AggFunction::Nunique => {
                        Arc::new(plenora_core::arrow::array::Int64Array::from(vec![0]))
                    }
                    AggFunction::Concat => {
                        Arc::new(plenora_core::arrow::array::StringArray::from(vec![""]))
                    }
                    _ => plenora_core::arrow::array::new_null_array(field.data_type(), 1),
                });
            }
            return Ok((columns, 1));
        }
        if attributes.num_rows() != groups.len() {
            return Err(PlenoraError::Internal(
                "dissolve: gruppi tabellari discordanti".into(),
            ));
        }
        columns.extend(attributes.columns().iter().skip(1).cloned());
    }
    Ok((columns, groups.len()))
}

/// Gruppi in ordine naturale delle chiavi, righe stabili.
///
/// # Errors
/// Rifiuti di schema, chiavi non ordinabili o indici non rappresentabili.
pub fn gruppi_in_ordine(
    op: &str,
    batch: &RecordBatch,
    chiavi: &[usize],
) -> Result<Vec<Vec<usize>>> {
    plenora_core::valida_arrow::batch(batch)?;
    gruppi_in_ordine_verificato(op, batch, chiavi)
}

/// [`gruppi_in_ordine`] su una tabella gia' validata dal chiamante.
///
/// # Errors
/// Come [`gruppi_in_ordine`], senza il rifiuto dei buffer.
pub fn gruppi_in_ordine_verificato(
    op: &str,
    batch: &RecordBatch,
    chiavi: &[usize],
) -> Result<Vec<Vec<usize>>> {
    const INDICE: &str = "__plenora_riga";
    let mut campi = Vec::with_capacity(chiavi.len() + 1);
    let mut colonne: Vec<ArrayRef> = Vec::with_capacity(chiavi.len() + 1);
    let mut nomi = Vec::with_capacity(chiavi.len());
    for (posizione, &indice) in chiavi.iter().enumerate() {
        let colonna = batch.columns().get(indice).ok_or_else(|| {
            PlenoraError::Internal(format!("{op}: colonna chiave oltre lo schema"))
        })?;
        // Nomi posizionali: nessuna collisione con l'indice ne' fra chiavi.
        let nome = format!("k{posizione}");
        campi.push(Field::new(&nome, colonna.data_type().clone(), true));
        colonne.push(Arc::clone(colonna));
        nomi.push(nome);
    }
    let righe = u64::try_from(batch.num_rows())
        .map_err(|_| PlenoraError::Internal(format!("{op}: righe non rappresentabili")))?;
    campi.push(Field::new(INDICE, DataType::UInt64, false));
    colonne.push(Arc::new(UInt64Array::from_iter_values(0..righe)));
    let chiavi_e_indice =
        plenora_core::batch_with_rows(Arc::new(Schema::new(campi)), colonne, batch.num_rows())?;
    let ordinata = plenora_kernels_table::aggregation::sort(
        &chiavi_e_indice,
        &plenora_kernels_table::aggregation::Sort {
            columns: nomi,
            ascending: true,
        },
    )?;
    let indici = ordinata
        .column(chiavi.len())
        .as_any()
        .downcast_ref::<UInt64Array>()
        .ok_or_else(|| PlenoraError::Internal(format!("{op}: indice di riga non UInt64")))?;
    let mut gruppi: Vec<Vec<usize>> = Vec::new();
    for posizione in 0..ordinata.num_rows() {
        plenora_core::avanzamento::checkpoint(1)?;
        let riga = usize::try_from(indici.value(posizione))
            .map_err(|_| PlenoraError::Internal(format!("{op}: riga non rappresentabile")))?;
        let stesso_gruppo = match posizione.checked_sub(1) {
            None => false,
            Some(precedente) => {
                let mut uguali = true;
                for colonna in &ordinata.columns()[..chiavi.len()] {
                    if plenora_kernels_table::aggregation::compare_cells_typed(
                        colonna, precedente, colonna, posizione,
                    )? != std::cmp::Ordering::Equal
                    {
                        uguali = false;
                        break;
                    }
                }
                uguali
            }
        };
        match gruppi.last_mut() {
            Some(gruppo) if stesso_gruppo => gruppo.push(riga),
            _ => gruppi.push(vec![riga]),
        }
    }
    Ok(gruppi)
}

fn errore_topologico(error: &crate::topology::TopologyError) -> PlenoraError {
    use crate::topology::TopologyError as E;
    let message = format!("geo.dissolve: {error}");
    match error {
        E::Avanzamento(error) => (*error).into(),
        E::ValidazioneNonConclusa(_) | E::CalcoloNonConcluso(_) => PlenoraError::Internal(message),
        E::PrecisionInsufficient => PlenoraError::Unsupported(message),
        E::ResourceLimit { .. } => PlenoraError::ResourceLimit(message),
        E::UnsupportedGeometry(_)
        | E::InvalidGeometry(_)
        | E::InvalidParameter { .. }
        | E::IndexOverflow => PlenoraError::InvalidPlan(message),
    }
}

/// Validazione comune del kernel e del manifesto.
///
/// # Errors
/// `InvalidPlan` per chiavi ripetute, geometriche, non ordinabili o aggregati non ammessi.
pub fn valida_config(
    schema: &Schema,
    config: &DissolveConfig,
    limits: &plenora_kernels_table::Limits,
) -> Result<()> {
    use plenora_core::contract::arrow_metadata::field_declares_wkb_geometry;
    let invalid = || PlenoraError::InvalidPlan("dissolve: campi o aggregazioni non validi".into());
    if config.group_by.len() + config.aggregations.len() + 1 > limits.max_columns {
        return Err(invalid());
    }
    let mut seen = std::collections::BTreeSet::new();
    for name in &config.group_by {
        let field = schema.field_with_name(name).map_err(|_| invalid())?;
        if !seen.insert(name)
            || field_declares_wkb_geometry(field)
            || !plenora_kernels_table::aggregation::is_sortable(field.data_type())
        {
            return Err(invalid());
        }
    }
    for aggregation in &config.aggregations {
        let field = schema
            .field_with_name(&aggregation.column)
            .map_err(|_| invalid())?;
        if field_declares_wkb_geometry(field)
            || (matches!(
                aggregation.function,
                plenora_kernels_table::aggregation::AggFunction::Concat
            ) && aggregation.separator().len() > limits.max_string_bytes)
        {
            return Err(invalid());
        }
        aggregation.verifica_parametri()?;
    }
    if !config.aggregations.is_empty() {
        let aggregate = Aggregate {
            group_by: config.group_by.clone(),
            aggregations: config.aggregations.clone(),
        };
        for name in aggregate.nomi_uscita()? {
            if schema
                .field_with_name(&name)
                .is_ok_and(field_declares_wkb_geometry)
            {
                return Err(invalid());
            }
        }
    }
    Ok(())
}
