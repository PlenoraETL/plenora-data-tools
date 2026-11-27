//! Analyzer a secco di join e set operation
//! (kernel `joins.rs` / `setops.rs` / `fuzzy.rs`).

use std::collections::HashSet;

use plenora_core::arrow::schema::{DataType, Field, Schema};
use plenora_core::contract::{
    ContractProperties, ContractProperty, DataContract, FieldAllocator, PropertyConfidence,
};
use plenora_core::{PlenoraError, Result};
use serde_json::Value;

use super::helpers::{
    check_name_list, check_output_name, clone_fields, con_op, contract_error, field_of, finish,
    merge_schema_metadata, merge_schema_metadata_many, propagate_geometry, require_keys,
    require_utf8, sorted_only, typed, vertical_primary,
};
use super::quality::check_foreign_keys;
use crate::{fuzzy, joins, setops, Limits};

// ---------------------------------------------------------------------------
// joins.rs / setops.rs
// ---------------------------------------------------------------------------

/// Chiavi di join con pari cardinalita' obbligatoria e tipi identici.
pub(in crate::analyze) fn check_key_pairs(
    op: &str,
    left: &DataContract,
    right: &DataContract,
    left_keys: &[String],
    right_keys: &[String],
) -> Result<()> {
    if left_keys.is_empty() || left_keys.len() != right_keys.len() {
        return contract_error(op, "chiavi non valide (vuote o cardinalita' diversa)");
    }
    check_foreign_keys(op, left, right, left_keys, right_keys)
}

/// Chiavi di un'op binaria che il kernel legge come testo (chiave
/// composta): liste senza ripetizioni entro `max_columns`, stessa
/// cardinalita', tipi identici per coppia, colonne leggibili come scalare
/// testuale.
pub(in crate::analyze) fn check_text_key_pairs(
    op: &str,
    left: &DataContract,
    right: &DataContract,
    left_keys: &[String],
    right_keys: &[String],
    limits: &Limits,
) -> Result<()> {
    check_key_pairs(op, left, right, left_keys, right_keys)?;
    check_name_list(op, left_keys, limits.max_columns, "left_keys", false)?;
    check_name_list(op, right_keys, limits.max_columns, "right_keys", false)?;
    require_keys(op, left, left_keys)?;
    require_keys(op, right, right_keys)
}

type HorizontalFields = (
    Vec<Field>,
    Vec<plenora_core::contract::GeometryColumnContract>,
    Option<plenora_core::contract::FieldId>,
    Vec<plenora_core::contract::FieldOrigin>,
);

/// Replica `combine_horizontal`: tutte le colonne left (con naming per
/// variante), poi le colonne right non omesse; nullability forzata a true;
/// collisioni -> errore. Restituisce (campi, nome left, nome right) della
/// colonna geometrica propagata per ciascun ramo.
#[allow(clippy::too_many_arguments)]
// La costruzione segue in ordine campi, provenienza e primaria.
#[allow(clippy::too_many_lines)]
fn combine_horizontal_fields(
    op: &str,
    left: &DataContract,
    right: &DataContract,
    omitted_right: &HashSet<usize>,
    naming: HorizontalNaming<'_>,
    limits: &Limits,
    allocator: &mut FieldAllocator,
) -> Result<HorizontalFields> {
    let right_names: HashSet<&str> = right
        .schema
        .fields()
        .iter()
        .enumerate()
        .filter(|(index, _)| !omitted_right.contains(index))
        .map(|(_, field)| field.name().as_str())
        .collect();
    let left_key_indices: HashSet<usize> = match naming {
        HorizontalNaming::ManipolaJoin(indices) => indices.iter().copied().collect(),
        _ => HashSet::new(),
    };
    let mut origins = Vec::new();
    let mut fields_out: Vec<Field> = Vec::new();
    let mut geometries = Vec::new();
    let mut active = None;
    let mut left_has_geometry = false;
    let mut right_has_geometry = false;
    for (index, field) in clone_fields(left).into_iter().enumerate() {
        plenora_core::avanzamento::checkpoint(1)?;
        let original = field.name().clone();
        let name = match naming {
            HorizontalNaming::ManipolaJoin(_) if !left_key_indices.contains(&index) => {
                format!("{original}_L")
            }
            HorizontalNaming::PandasCross if right_names.contains(original.as_str()) => {
                format!("{original}_x")
            }
            _ => original.clone(),
        };
        check_output_name(op, &name)?;
        if let Some(g) = left.geometries.iter().find(|g| g.name == original) {
            let mut g = g.clone();
            g.name.clone_from(&name);
            g.nullable = true;
            if left.active_geometry == Some(g.field_id) {
                active = Some(g.field_id);
            }
            geometries.push(g);
            left_has_geometry = true;
        }
        origins.push(plenora_core::contract::FieldOrigin::Preserved(
            left.field_ids[&original],
        ));
        fields_out.push(field.with_name(name).with_nullable(true));
    }
    let mut names: HashSet<String> = fields_out
        .iter()
        .map(|field| field.name().clone())
        .collect();
    if names.len() != fields_out.len() {
        return contract_error(op, "collisione nomi nelle colonne sinistre del join");
    }
    let left_source_names: HashSet<&str> = left
        .schema
        .fields()
        .iter()
        .map(|field| field.name().as_str())
        .collect();

    for (index, field) in clone_fields(right).into_iter().enumerate() {
        plenora_core::avanzamento::checkpoint(1)?;
        if omitted_right.contains(&index) {
            continue;
        }
        let original = field.name().clone();
        let name = match naming {
            HorizontalNaming::ManipolaJoin(_) => format!("{original}_R"),
            HorizontalNaming::PandasCross if left_source_names.contains(original.as_str()) => {
                format!("{original}_y")
            }
            HorizontalNaming::AsOf if left_source_names.contains(original.as_str()) => {
                format!("{original}_R")
            }
            _ => original.clone(),
        };
        check_output_name(op, &name)?;
        if !names.insert(name.clone()) {
            return contract_error(op, format!("collisione join: {name}"));
        }
        let source_id = right.field_ids[&original];
        let output_id = if origins.iter().any(|origin| matches!(origin, plenora_core::contract::FieldOrigin::Preserved(id) if *id == source_id)) {
            allocator.alloc()?
        } else { source_id };
        allocator.inherit_public_identity(source_id, output_id);
        if let Some(g) = right.geometries.iter().find(|g| g.name == original) {
            let mut g = g.clone();
            g.name.clone_from(&name);
            g.nullable = true;
            g.field_id = output_id;
            if right.active_geometry == Some(source_id) {
                active = Some(output_id);
            }
            geometries.push(g);
            right_has_geometry = true;
        }
        origins.push(plenora_core::contract::FieldOrigin::Preserved(output_id));
        fields_out.push(field.with_name(name).with_nullable(true));
    }
    if fields_out.len() > limits.max_columns {
        return contract_error(op, "join supera max_columns");
    }
    if left_has_geometry && right_has_geometry {
        active = None;
    }
    Ok((fields_out, geometries, active, origins))
}

#[derive(Clone, Copy)]
enum HorizontalNaming<'a> {
    ManipolaJoin(&'a [usize]),
    PandasCross,
    AsOf,
}

pub(in crate::analyze) fn analyze_join(
    op: &str,
    inputs: &[DataContract],
    config: &Value,
    fields: &mut FieldAllocator,
    limits: &Limits,
) -> Result<DataContract> {
    let config: joins::Join = typed(op, config)?;
    let (left, right) = (&inputs[0], &inputs[1]);
    let _ = fields;
    check_text_key_pairs(
        op,
        left,
        right,
        &config.left_keys,
        &config.right_keys,
        limits,
    )?;
    // Con `right`/`outer` la chiave di output e' la fusione dei due lati, e
    // `coalesce` non copre tutti i tipi: il controllo va fatto QUI, non a
    // meta' esecuzione dopo aver aperto gli input.
    if matches!(config.how, joins::JoinHow::Right | joins::JoinHow::Outer) {
        for (l, r) in config.left_keys.iter().zip(&config.right_keys) {
            plenora_core::avanzamento::checkpoint(1)?;
            plenora_core::contract::arrow_metadata::require_geometry_compatibility(
                field_of(op, left, l)?,
                &left.geometries,
                field_of(op, right, r)?,
                &right.geometries,
                plenora_core::contract::arrow_metadata::GeometryComparison::Declaration,
            )?;
        }
        for name in &config.left_keys {
            plenora_core::avanzamento::checkpoint(1)?;
            let field = field_of(op, left, name)?;
            if !joins::coalesce_supported(field.data_type()) {
                return contract_error(
                    op,
                    format!(
                        "chiave {name} di tipo {} non fondibile con how={:?}: il coalesce \
                         delle chiavi non copre questo tipo",
                        plenora_core::tipo_arrow::descrivi_tipo(field.data_type()),
                        config.how
                    ),
                );
            }
        }
    }
    let left_indices: Vec<usize> = config
        .left_keys
        .iter()
        .map(|name| {
            left.schema.index_of(name).map_err(|_| {
                PlenoraError::Internal(format!("{op}: chiave verificata assente nello schema"))
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let right_indices: HashSet<usize> = config
        .right_keys
        .iter()
        .map(|name| {
            right.schema.index_of(name).map_err(|_| {
                PlenoraError::Internal(format!("{op}: chiave verificata assente nello schema"))
            })
        })
        .collect::<Result<HashSet<_>>>()?;
    let (fields_out, geometry, active, origins) = combine_horizontal_fields(
        op,
        left,
        right,
        &right_indices,
        HorizontalNaming::ManipolaJoin(&left_indices),
        limits,
        fields,
    )?;
    // I metadata di schema delle due sorgenti si fondono; stessa chiave con
    // valori diversi -> errore, mai precedenza implicita.
    let metadata = merge_schema_metadata(op, &left.schema, &right.schema)?;
    let schema = Schema::new_with_metadata(fields_out, metadata);
    finish(
        origins,
        schema,
        geometry,
        active,
        ContractProperties::default(),
        fields,
    )
}

/// `table.fuzzy_join`: replica le validazioni statiche del
/// kernel (`fuzzy::validate_config`, chiavi Utf8 esistenti) e inferisce lo
/// schema con la convenzione di nomi di `table.join`, ma con la chiave
/// destra INCLUSA (suffisso `_R`: nel fuzzy le due chiavi differiscono),
/// piu' la colonna score Float64 in coda (nullable solo con `how = left`).
/// Proprieta' declassate: il numero di righe dipende dai dati e l'ordine
/// non e' quello di nessun input.
pub(in crate::analyze) fn analyze_fuzzy_join(
    op: &str,
    inputs: &[DataContract],
    config: &Value,
    fields: &mut FieldAllocator,
    limits: &Limits,
) -> Result<DataContract> {
    let config: fuzzy::FuzzyJoin = typed(op, config)?;
    let (left, right) = (&inputs[0], &inputs[1]);
    let _ = fields;
    fuzzy::validate_config(&config)
        .map_err(|error| PlenoraError::InvalidPlan(format!("{op}: {error}")))?;
    require_utf8(op, left, &config.left_key)?;
    require_utf8(op, right, &config.right_key)?;
    let left_index = left.schema.index_of(&config.left_key).map_err(|_| {
        PlenoraError::Internal(format!("{op}: chiave verificata assente nello schema"))
    })?;
    let (mut fields_out, geometry, active, mut origins) = combine_horizontal_fields(
        op,
        left,
        right,
        &HashSet::new(),
        HorizontalNaming::ManipolaJoin(&[left_index]),
        limits,
        fields,
    )?;
    let score_name = config.score_name();
    check_output_name(op, score_name)?;
    if fields_out.iter().any(|field| field.name() == score_name) {
        return contract_error(op, format!("collisione fuzzy_join: {score_name}"));
    }
    origins.push(plenora_core::contract::FieldOrigin::New);

    fields_out.push(Field::new(
        score_name,
        DataType::Float64,
        config.how == fuzzy::FuzzyHow::Left,
    ));
    if fields_out.len() > limits.max_columns {
        return contract_error(op, "fuzzy_join supera max_columns");
    }
    // Merge dei metadata di schema delle due sorgenti (come `table.join`).
    let metadata = merge_schema_metadata(op, &left.schema, &right.schema)?;
    let schema = Schema::new_with_metadata(fields_out, metadata);
    finish(
        origins,
        schema,
        geometry,
        active,
        ContractProperties::default(),
        fields,
    )
}

pub(in crate::analyze) fn analyze_cross_join(
    op: &str,
    inputs: &[DataContract],
    config: &Value,
    fields: &mut FieldAllocator,
    limits: &Limits,
) -> Result<DataContract> {
    let _config: joins::CrossJoin = typed(op, config)?;
    let (left, right) = (&inputs[0], &inputs[1]);
    let _ = fields;
    let (fields_out, geometry, active, origins) = combine_horizontal_fields(
        op,
        left,
        right,
        &HashSet::new(),
        HorizontalNaming::PandasCross,
        limits,
        fields,
    )?;
    // Merge dei metadata di schema delle due sorgenti (come `table.join`).
    let metadata = merge_schema_metadata(op, &left.schema, &right.schema)?;
    let schema = Schema::new_with_metadata(fields_out, metadata);
    // Righe = prodotto esatto delle cardinalita' (se note e stesso scope).
    let row_count = product_row_count(left, right);
    finish(
        origins,
        schema,
        geometry,
        active,
        ContractProperties {
            sorted_by: None,
            row_count,
        },
        fields,
    )
}

fn product_row_count(left: &DataContract, right: &DataContract) -> Option<ContractProperty<u64>> {
    let left_property = left.properties.row_count.as_ref()?;
    let right_property = right.properties.row_count.as_ref()?;
    if left_property.scope != right_property.scope {
        return None;
    }
    let combine = |a: &u64, b: &u64| a.checked_mul(*b);
    let confidence = match (&left_property.confidence, &right_property.confidence) {
        (PropertyConfidence::Proven(a), PropertyConfidence::Proven(b)) => {
            PropertyConfidence::Proven(combine(a, b)?)
        }
        (PropertyConfidence::Estimated(a), PropertyConfidence::Estimated(b)) => {
            PropertyConfidence::Estimated(combine(a, b)?)
        }
        _ => return None,
    };
    Some(ContractProperty::new(confidence, left_property.scope))
}

pub(in crate::analyze) fn analyze_membership_join(
    op: &str,
    inputs: &[DataContract],
    config: &Value,
    fields: &mut FieldAllocator,
    limits: &Limits,
) -> Result<DataContract> {
    let config: joins::MembershipJoin = typed(op, config)?;
    let (left, right) = (&inputs[0], &inputs[1]);
    let _ = fields;
    check_text_key_pairs(
        op,
        left,
        right,
        &config.left_keys,
        &config.right_keys,
        limits,
    )?;
    // Output = left via select_rows: schema invariato, ordine preservato.
    let mut output = left.clone();
    output.properties = sorted_only(left);
    Ok(output)
}

pub(in crate::analyze) fn analyze_asof_join(
    op: &str,
    inputs: &[DataContract],
    config: &Value,
    fields: &mut FieldAllocator,
    limits: &Limits,
) -> Result<DataContract> {
    let config: joins::AsOfJoin = typed(op, config)?;
    let (left, right) = (&inputs[0], &inputs[1]);
    let _ = fields;
    con_op(op, config.verifica_parametri())?;
    check_name_list(op, &config.left_by, limits.max_columns, "left_by", true)?;
    check_name_list(op, &config.right_by, limits.max_columns, "right_by", true)?;
    let left_on = field_of(op, left, &config.left_on)?;
    let right_on = field_of(op, right, &config.right_on)?;
    if left_on.data_type() != right_on.data_type()
        || !matches!(left_on.data_type(), DataType::Int64 | DataType::Float64)
    {
        return contract_error(
            op,
            "left_on/right_on devono avere tipo identico Int64 o Float64",
        );
    }
    check_foreign_keys(op, left, right, &config.left_by, &config.right_by)?;
    // Le partizioni `by` si leggono come testo.
    require_keys(op, left, &config.left_by)?;
    require_keys(op, right, &config.right_by)?;
    let omitted: HashSet<usize> = config
        .right_by
        .iter()
        .chain(std::iter::once(&config.right_on))
        .map(|name| {
            right.schema.index_of(name).map_err(|_| {
                PlenoraError::Internal(format!("{op}: chiave verificata assente nello schema"))
            })
        })
        .collect::<Result<HashSet<_>>>()?;
    let (fields_out, geometry, active, origins) = combine_horizontal_fields(
        op,
        left,
        right,
        &omitted,
        HorizontalNaming::AsOf,
        limits,
        fields,
    )?;
    // Merge dei metadata di schema delle due sorgenti (come `table.join`).
    let metadata = merge_schema_metadata(op, &left.schema, &right.schema)?;
    let schema = Schema::new_with_metadata(fields_out, metadata);
    // Una riga di output per riga left, nell'ordine di left.
    finish(
        origins,
        schema,
        geometry,
        active,
        left.properties.clone(),
        fields,
    )
}

pub(in crate::analyze) fn analyze_concat(
    op: &str,
    inputs: &[DataContract],
    config: &Value,
    fields: &mut FieldAllocator,
) -> Result<DataContract> {
    let config: joins::Concat = typed(op, config)?;
    con_op(op, config.verifica_parametri())?;
    let _ = fields;
    let first = &inputs[0];
    for other in &inputs[1..] {
        plenora_core::avanzamento::checkpoint(1)?;
        check_same_schema(op, first, other)?;
    }
    let fields_out: Vec<Field> = first
        .schema
        .fields()
        .iter()
        .enumerate()
        .map(|(index, field)| {
            let nullable = inputs
                .iter()
                .any(|input| input.schema.field(index).is_nullable());
            field.as_ref().clone().with_nullable(nullable)
        })
        .collect();
    // Merge dei metadata di schema di tutti gli input (conflitto su valori
    // diversi -> errore, mai "vince il primo").
    let schema = Schema::new_with_metadata(fields_out, merge_schema_metadata_many(op, inputs)?);
    // Geometria del primo input (gli schemi sono identici per nome/tipo).
    let geometry = propagate_geometry(first, &schema, |g| Some(g.name.clone()));
    let row_count = sum_row_count(inputs);
    let active = vertical_primary(inputs, &geometry);
    finish(
        first.field_origins(),
        schema,
        geometry,
        active,
        ContractProperties {
            sorted_by: None,
            row_count,
        },
        fields,
    )
}

fn sum_row_count(inputs: &[DataContract]) -> Option<ContractProperty<u64>> {
    let first = inputs.first()?.properties.row_count.as_ref()?;
    if inputs.iter().any(|input| {
        input
            .properties
            .row_count
            .as_ref()
            .is_none_or(|property| property.scope != first.scope)
    }) {
        return None;
    }
    let confidence = match &first.confidence {
        PropertyConfidence::Proven(_) => {
            let mut total = 0_u64;
            for input in inputs {
                let value = input
                    .properties
                    .row_count
                    .as_ref()?
                    .confidence
                    .proven_value()?;
                total = total.checked_add(*value)?;
            }
            PropertyConfidence::Proven(total)
        }
        PropertyConfidence::Estimated(_) => {
            let mut total = 0_u64;
            for input in inputs {
                let value = input
                    .properties
                    .row_count
                    .as_ref()?
                    .confidence
                    .value()
                    .copied()?;
                if !matches!(
                    input.properties.row_count.as_ref()?.confidence,
                    PropertyConfidence::Estimated(_)
                ) {
                    return None;
                }
                total = total.checked_add(value)?;
            }
            PropertyConfidence::Estimated(total)
        }
        _ => return None,
    };
    Some(ContractProperty::new(confidence, first.scope))
}

/// Replica `validate_schema`/`concat_compatible` del kernel: stesso numero di
/// colonne, nomi e `DataType` identici campo per campo (nullability ignorata).
fn check_same_schema(op: &str, left: &DataContract, right: &DataContract) -> Result<()> {
    if left.schema.fields().len() != right.schema.fields().len() {
        return contract_error(op, "schemi con numero di colonne diverso");
    }
    for (left_field, right_field) in left
        .schema
        .fields()
        .iter()
        .zip(right.schema.fields().iter())
    {
        plenora_core::avanzamento::checkpoint(1)?;
        if matches!(op, "table.intersect" | "table.except") {
            plenora_core::contract::arrow_metadata::require_geometry_compatibility(
                left_field,
                &left.geometries,
                right_field,
                &right.geometries,
                plenora_core::contract::arrow_metadata::GeometryComparison::Reference,
            )?;
        } else {
            plenora_core::contract::arrow_metadata::require_geometry_compatibility(
                left_field,
                &left.geometries,
                right_field,
                &right.geometries,
                plenora_core::contract::arrow_metadata::GeometryComparison::Declaration,
            )?;
        }
        if left_field.name() != right_field.name()
            || left_field.data_type() != right_field.data_type()
        {
            return contract_error(
                op,
                format!(
                    "schemi incompatibili: {} ({}) vs {} ({})",
                    left_field.name(),
                    plenora_core::tipo_arrow::descrivi_tipo(left_field.data_type()),
                    right_field.name(),
                    plenora_core::tipo_arrow::descrivi_tipo(right_field.data_type())
                ),
            );
        }
    }
    Ok(())
}

pub(in crate::analyze) fn analyze_concat_by_name(
    op: &str,
    inputs: &[DataContract],
    config: &Value,
    fields: &mut FieldAllocator,
) -> Result<DataContract> {
    let config: joins::ConcatByName = typed(op, config)?;
    let _ = fields;
    let first = &inputs[0];
    // Schema unione: stesse regole del kernel (ordine di prima apparizione,
    // tipi identici per nome, nullable se assente in almeno un input).
    let fields_out: Vec<Field> = if config.strict {
        for other in &inputs[1..] {
            plenora_core::avanzamento::checkpoint(1)?;
            check_same_schema(op, first, other)?;
        }
        first
            .schema
            .fields()
            .iter()
            .enumerate()
            .map(|(index, field)| {
                let nullable = inputs
                    .iter()
                    .any(|input| input.schema.field(index).is_nullable());
                field.as_ref().clone().with_nullable(nullable)
            })
            .collect()
    } else {
        let mut union: Vec<Field> = Vec::new();
        for input in inputs {
            plenora_core::avanzamento::checkpoint(1)?;
            for field in input.schema.fields() {
                plenora_core::avanzamento::checkpoint(1)?;
                if let Some(existing) = union.iter_mut().find(|f| f.name() == field.name()) {
                    plenora_core::contract::arrow_metadata::require_geometry_compatibility(
                        existing,
                        &first_field_source(inputs, existing.name())?.geometries,
                        field,
                        &input.geometries,
                        plenora_core::contract::arrow_metadata::GeometryComparison::Declaration,
                    )?;
                    if existing.data_type() != field.data_type() {
                        return contract_error(
                            op,
                            format!(
                                "tipi incompatibili per la colonna {} ({} vs {})",
                                field.name(),
                                plenora_core::tipo_arrow::descrivi_tipo(existing.data_type()),
                                plenora_core::tipo_arrow::descrivi_tipo(field.data_type())
                            ),
                        );
                    }
                    if field.is_nullable() && !existing.is_nullable() {
                        *existing = existing.clone().with_nullable(true);
                    }
                } else {
                    union.push(field.as_ref().clone());
                }
            }
        }
        for field in &mut union {
            plenora_core::avanzamento::checkpoint(1)?;
            if !field.is_nullable()
                && inputs
                    .iter()
                    .any(|input| input.schema.field_with_name(field.name()).is_err())
            {
                *field = field.clone().with_nullable(true);
            }
        }
        union
    };
    // I campi presenti su un solo ramo conservano la sua provenienza.
    let origins = vertical_origins(inputs, &fields_out, fields)?;
    // Merge dei metadata di schema di tutti gli input (conflitto su valori
    // diversi -> errore, mai "vince il primo").
    let schema = Schema::new_with_metadata(fields_out, merge_schema_metadata_many(op, inputs)?);
    // Come campo e identita', la dichiarazione viene dalla prima sorgente
    // effettiva. Gli ingressi senza il campo aggiungono null, non cancellano
    // la geometria; quelli che lo portano sono gia' confrontati sopra.
    let mut geometry = Vec::new();
    for (index, field) in schema.fields().iter().enumerate() {
        plenora_core::avanzamento::checkpoint(1)?;
        let source = first_field_source(inputs, field.name())?;
        if let Some(declaration) = source.geometries.iter().find(|g| &g.name == field.name()) {
            let mut propagated = declaration.clone();
            if let plenora_core::contract::FieldOrigin::Preserved(id) = origins[index] {
                propagated.field_id = id;
            }
            propagated.nullable = field.is_nullable();
            geometry.push(propagated);
        }
    }
    let active = vertical_primary(inputs, &geometry);
    finish(
        origins,
        schema,
        geometry,
        active,
        ContractProperties {
            sorted_by: None,
            row_count: sum_row_count(inputs),
        },
        fields,
    )
}

/// L'analisi usa lo stesso enum chiuso dei kernel.
pub(in crate::analyze) use crate::setops::SetOperationKind as SetOp;

pub(in crate::analyze) fn analyze_set_operation(
    op: &str,
    inputs: &[DataContract],
    config: &Value,
    fields: &mut FieldAllocator,
    set_op: SetOp,
) -> Result<DataContract> {
    let _config: setops::SetOperation = typed(op, config)?;
    let (left, right) = (&inputs[0], &inputs[1]);
    let _ = fields;
    check_same_schema(op, left, right)?;
    // L'encoder delle chiavi di riga scatta prima dei dati: fail-closed.
    for field in left.schema.fields() {
        plenora_core::avanzamento::checkpoint(1)?;
        if !crate::setops::key_encodable(field.data_type()) {
            return contract_error(
                op,
                format!(
                    "tipo {} non supportato dalle set operation",
                    plenora_core::tipo_arrow::descrivi_tipo(field.data_type())
                ),
            );
        }
    }
    if set_op == SetOp::UnionDistinct {
        let fields_out: Vec<Field> =
            left.schema
                .fields()
                .iter()
                .enumerate()
                .map(|(index, field)| {
                    field.as_ref().clone().with_nullable(
                        field.is_nullable() || right.schema.field(index).is_nullable(),
                    )
                })
                .collect();
        // Due sorgenti: merge dei metadata di schema; stessa chiave con
        // valori diversi -> errore (come i join, mai precedenza implicita).
        let metadata = merge_schema_metadata(op, &left.schema, &right.schema)?;
        let schema = Schema::new_with_metadata(fields_out, metadata);
        let geometry = propagate_geometry(left, &schema, |g| Some(g.name.clone()));
        let active = vertical_primary(inputs, &geometry);
        finish(
            left.field_origins(),
            schema,
            geometry,
            active,
            ContractProperties::default(),
            fields,
        )
    } else {
        // intersect/except: output = left via select_rows, nell'ordine della
        // sinistra; il contratto non dichiara proprieta'.
        let mut output = left.clone();
        output.properties = ContractProperties::default();
        Ok(output)
    }
}

/// Nelle fusioni verticali la prima sorgente che contiene il campo ne conserva l'ID.
fn vertical_origins(
    inputs: &[DataContract],
    fields_out: &[Field],
    allocator: &mut FieldAllocator,
) -> Result<Vec<plenora_core::contract::FieldOrigin>> {
    let mut seen = HashSet::new();
    fields_out
        .iter()
        .map(|field| {
            inputs
                .iter()
                .find_map(|input| input.field_ids.get(field.name()))
                .copied()
                .ok_or_else(|| PlenoraError::Schema("identita' sorgente assente".into()))
                .and_then(|id| {
                    let id = if seen.insert(id) {
                        id
                    } else {
                        let fresh = allocator.alloc()?;
                        allocator.inherit_public_identity(id, fresh);
                        seen.insert(fresh);
                        fresh
                    };
                    Ok(plenora_core::contract::FieldOrigin::Preserved(id))
                })
        })
        .collect()
}

/// La dichiarazione appartiene alla prima sorgente effettiva del campo.
fn first_field_source<'a>(inputs: &'a [DataContract], name: &str) -> Result<&'a DataContract> {
    inputs
        .iter()
        .find(|source| source.schema.field_with_name(name).is_ok())
        .ok_or_else(|| PlenoraError::Schema("sorgente geometrica assente".into()))
}
