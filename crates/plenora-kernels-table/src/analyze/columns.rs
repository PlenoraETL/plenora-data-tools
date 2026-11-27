//! Analyzer a secco delle op sulle colonne (kernel `columns.rs`).

use std::collections::{HashMap, HashSet};

use plenora_core::arrow::schema::{DataType, Field, Schema};
use plenora_core::contract::{ContractProperties, DataContract, FieldAllocator};
use plenora_core::Result;
use serde_json::Value;

use super::helpers::{
    analyze_append, check_json_text, check_name_list, check_output_name, check_text_len,
    clone_fields, con_op, contract_error, field_of, finish, propagate_geometry, require_utf8,
    scrub_dropped_geometry, typed,
};
use crate::{columns, Limits};

// ---------------------------------------------------------------------------
// columns.rs
// ---------------------------------------------------------------------------

pub(in crate::analyze) fn analyze_drop_columns(
    op: &str,
    inputs: &[DataContract],
    config: &Value,
    fields: &mut FieldAllocator,
    limits: &Limits,
) -> Result<DataContract> {
    let config: columns::DropColumns = typed(op, config)?;
    let input = &inputs[0];
    let _ = fields;
    check_name_list(op, &config.columns, limits.max_columns, "columns", true)?;
    con_op(op, config.verifica_parametri())?;
    let to_drop: HashSet<&str> = config.columns.iter().map(String::as_str).collect();
    let kept: Vec<Field> = clone_fields(input)
        .into_iter()
        .filter(|field| !to_drop.contains(field.name().as_str()))
        .collect();
    let removed_any = kept.len() != input.schema.fields().len();
    let schema = Schema::new_with_metadata(kept, input.schema.metadata().clone());
    let geometry = propagate_geometry(input, &schema, |g| Some(g.name.clone()));
    let dropped_geometry = if geometry.is_empty() {
        input.geometries.first().map(|g| g.field_id)
    } else {
        None
    };
    let active = input
        .active_geometry
        .filter(|id| geometry.iter().any(|g| &g.field_id == id));
    // Conservativo: una colonna rimossa puo' essere una chiave di ordinamento.
    let properties = scrub_dropped_geometry(
        ContractProperties {
            sorted_by: if removed_any {
                None
            } else {
                input.properties.sorted_by.clone()
            },
            row_count: input.properties.row_count.clone(),
        },
        dropped_geometry,
    );
    finish(
        super::helpers::preserved_origins(
            input,
            schema.fields().iter().map(|field| field.name().as_str()),
        )?,
        schema,
        geometry,
        active,
        properties,
        fields,
    )
}

pub(in crate::analyze) fn analyze_rename(
    op: &str,
    inputs: &[DataContract],
    config: &Value,
    fields: &mut FieldAllocator,
    limits: &Limits,
) -> Result<DataContract> {
    let config: columns::Rename = typed(op, config)?;
    let input = &inputs[0];
    // Due rinomine della stessa sorgente o verso la stessa destinazione, un
    // `old_name` uguale al `new_name`: rifiutati, qui e nel
    // kernel (`Rename::verifica_parametri`).
    let old: Vec<String> = config.renames.iter().map(|p| p.old_name.clone()).collect();
    let new: Vec<String> = config.renames.iter().map(|p| p.new_name.clone()).collect();
    check_name_list(op, &old, limits.max_columns, "rename origine", true)?;
    check_name_list(op, &new, limits.max_columns, "rename destinazione", true)?;
    con_op(op, config.verifica_parametri())?;
    let renames: HashMap<&str, &str> = config
        .renames
        .iter()
        .map(|pair| (pair.old_name.as_str(), pair.new_name.as_str()))
        .collect();
    let mut fields_out = Vec::with_capacity(input.schema.fields().len());
    let mut names: HashSet<String> = HashSet::new();
    for field in clone_fields(input) {
        plenora_core::avanzamento::checkpoint(1)?;
        let name = renames
            .get(field.name().as_str())
            .copied()
            .unwrap_or_else(|| field.name().as_str())
            .to_owned();
        check_output_name(op, &name)?;
        if !names.insert(name.clone()) {
            return contract_error(op, format!("rename produce il nome duplicato: {name}"));
        }
        fields_out.push(field.with_name(name));
    }
    let pairs: Vec<_> = config
        .renames
        .iter()
        .filter(|pair| input.schema.field_with_name(&pair.old_name).is_ok())
        .map(|pair| (pair.old_name.as_str(), pair.new_name.as_str()))
        .collect();
    fields.rename_many(&pairs)?;
    let schema = Schema::new_with_metadata(fields_out, input.schema.metadata().clone());
    let renamed_geometry = |geometry: &plenora_core::contract::GeometryColumnContract| {
        Some(
            renames
                .get(geometry.name.as_str())
                .copied()
                .unwrap_or(geometry.name.as_str())
                .to_owned(),
        )
    };
    let geometry = propagate_geometry(input, &schema, renamed_geometry);
    let properties = input.properties.clone();
    finish(
        input.field_origins(),
        schema,
        geometry,
        input.active_geometry,
        properties,
        fields,
    )
}

pub(in crate::analyze) fn analyze_reorder_columns(
    op: &str,
    inputs: &[DataContract],
    config: &Value,
    fields: &mut FieldAllocator,
) -> Result<DataContract> {
    let config: columns::ReorderColumns = typed(op, config)?;
    let input = &inputs[0];
    let _ = fields;
    let mut seen: HashSet<&str> = HashSet::new();
    for name in &config.columns {
        plenora_core::avanzamento::checkpoint(1)?;
        if !seen.insert(name.as_str()) {
            return contract_error(op, format!("colonna ripetuta in columns: {name}"));
        }
        field_of(op, input, name)?;
    }
    con_op(op, config.verifica_parametri())?;
    let mut ordered: Vec<Field> = config
        .columns
        .iter()
        .map(|name| field_of(op, input, name).cloned())
        .collect::<Result<_>>()?;
    let mut rest: Vec<Field> = clone_fields(input)
        .into_iter()
        .filter(|field| !seen.contains(field.name().as_str()))
        .collect();
    if config.alfabetico() {
        rest.sort_by_key(|field| field.name().to_lowercase());
    }
    ordered.extend(rest);
    let schema = Schema::new_with_metadata(ordered, input.schema.metadata().clone());
    let geometry = propagate_geometry(input, &schema, |g| Some(g.name.clone()));
    finish(
        super::helpers::preserved_origins(
            input,
            schema.fields().iter().map(|field| field.name().as_str()),
        )?,
        schema,
        geometry,
        input.active_geometry,
        input.properties.clone(),
        fields,
    )
}

pub(in crate::analyze) fn analyze_concat_columns(
    op: &str,
    inputs: &[DataContract],
    config: &Value,
    fields: &mut FieldAllocator,
    limits: &Limits,
) -> Result<DataContract> {
    let config: columns::ConcatColumns = typed(op, config)?;
    let input = &inputs[0];
    check_name_list(op, &config.columns, limits.max_columns, "columns", false)?;
    check_text_len(
        op,
        config.separatore(),
        limits.max_string_bytes,
        "separator",
    )?;
    con_op(op, config.verifica_parametri())?;
    check_output_name(op, &config.output_column)?;
    for name in &config.columns {
        plenora_core::avanzamento::checkpoint(1)?;
        require_utf8(op, input, name)?;
    }
    analyze_append(
        input,
        fields,
        &[(config.output_column, DataType::Utf8, true)],
    )
}

pub(in crate::analyze) fn analyze_split_column(
    op: &str,
    inputs: &[DataContract],
    config: &Value,
    fields: &mut FieldAllocator,
    limits: &Limits,
) -> Result<DataContract> {
    let config: columns::SplitColumn = typed(op, config)?;
    let input = &inputs[0];
    if config.delimitatore().is_empty() {
        return contract_error(op, "delimiter vuoto");
    }
    check_text_len(
        op,
        config.delimitatore(),
        limits.max_string_bytes,
        "delimiter",
    )?;
    check_name_list(
        op,
        &config.new_columns,
        limits.max_split_columns,
        "new_columns",
        false,
    )?;
    con_op(op, config.verifica_parametri())?;
    require_utf8(op, input, &config.column)?;
    let produced: Vec<(String, DataType, bool)> = config
        .new_columns
        .iter()
        .map(|name| (name.clone(), DataType::Utf8, true))
        .collect();
    analyze_append(input, fields, &produced)
}

pub(in crate::analyze) fn analyze_select_columns(
    op: &str,
    inputs: &[DataContract],
    config: &Value,
    fields: &mut FieldAllocator,
) -> Result<DataContract> {
    let config: columns::SelectColumns = typed(op, config)?;
    let input = &inputs[0];
    let _ = fields;
    if config.columns.is_empty() {
        return contract_error(op, "columns vuoto");
    }
    let mut seen: HashSet<&str> = HashSet::new();
    let mut fields_out = Vec::with_capacity(config.columns.len());
    for name in &config.columns {
        plenora_core::avanzamento::checkpoint(1)?;
        if !seen.insert(name.as_str()) {
            return contract_error(op, format!("colonna ripetuta in columns: {name}"));
        }
        fields_out.push(field_of(op, input, name)?.clone());
    }
    let removed_any = fields_out.len() != input.schema.fields().len();
    let schema = Schema::new_with_metadata(fields_out, input.schema.metadata().clone());
    let geometry = propagate_geometry(input, &schema, |g| Some(g.name.clone()));
    let dropped_geometry = if geometry.is_empty() {
        input.geometries.first().map(|g| g.field_id)
    } else {
        None
    };
    let active = input
        .active_geometry
        .filter(|id| geometry.iter().any(|g| &g.field_id == id));
    // Come drop_columns: una colonna rimossa puo' essere chiave di ordinamento.
    let properties = scrub_dropped_geometry(
        ContractProperties {
            sorted_by: if removed_any {
                None
            } else {
                input.properties.sorted_by.clone()
            },
            row_count: input.properties.row_count.clone(),
        },
        dropped_geometry,
    );
    finish(
        super::helpers::preserved_origins(
            input,
            schema.fields().iter().map(|field| field.name().as_str()),
        )?,
        schema,
        geometry,
        active,
        properties,
        fields,
    )
}

pub(in crate::analyze) fn analyze_align_schema(
    op: &str,
    inputs: &[DataContract],
    config: &Value,
    fields: &mut FieldAllocator,
    limits: &Limits,
) -> Result<DataContract> {
    let config: columns::AlignSchema = typed(op, config)?;
    let input = &inputs[0];
    if config.columns.is_empty() {
        return contract_error(op, "columns vuoto");
    }
    if config.columns.len() > limits.max_columns {
        return contract_error(op, "columns: numero di colonne oltre il limite");
    }
    let mut seen: HashSet<&str> = HashSet::new();
    let mut fields_out = Vec::with_capacity(config.columns.len());
    let mut origins = Vec::new();
    let mut added_any = false;
    for declared in &config.columns {
        plenora_core::avanzamento::checkpoint(1)?;
        check_output_name(op, &declared.name)?;
        if !seen.insert(declared.name.as_str()) {
            return contract_error(
                op,
                format!("colonna ripetuta in columns: {}", declared.name),
            );
        }
        let data_type = declared.align_type.data_type();
        if let Ok(field) = input.schema.field_with_name(&declared.name) {
            // Mai cast implicito: il tipo dichiarato deve essere identico.
            if field.data_type() != &data_type {
                return contract_error(
                    op,
                    format!(
                        "colonna {} di tipo {}, atteso {} (nessun cast implicito)",
                        declared.name,
                        plenora_core::tipo_arrow::descrivi_tipo(field.data_type()),
                        plenora_core::tipo_arrow::descrivi_tipo(&data_type)
                    ),
                );
            }
            origins.push(plenora_core::contract::FieldOrigin::Preserved(
                input.field_ids[&declared.name],
            ));
            fields_out.push(field.clone());
        } else {
            origins.push(plenora_core::contract::FieldOrigin::New);
            added_any = true;
            // Il default e' validato a secco con la stessa conversione del
            // kernel: mai un errore a meta' dei dati.
            if let Some(default) = &declared.default {
                columns::check_align_default(default, declared.align_type)?;
                // Il default riempie ogni cella della colonna aggiunta.
                check_json_text(op, default, limits.max_string_bytes, "default")?;
            }

            fields_out.push(Field::new(
                &declared.name,
                data_type,
                declared.default.is_none(),
            ));
        }
    }
    let removed_any = !config.tiene_extra()
        && input
            .schema
            .fields()
            .iter()
            .any(|field| !seen.contains(field.name().as_str()));
    if config.tiene_extra() {
        for field in input.schema.fields() {
            plenora_core::avanzamento::checkpoint(1)?;
            if !seen.contains(field.name().as_str()) {
                origins.push(plenora_core::contract::FieldOrigin::Preserved(
                    input.field_ids[field.name()],
                ));
                fields_out.push(field.as_ref().clone());
            }
        }
    }
    let schema = Schema::new_with_metadata(fields_out, input.schema.metadata().clone());
    let geometry = propagate_geometry(input, &schema, |g| Some(g.name.clone()));
    let dropped_geometry = if geometry.is_empty() {
        input.geometries.first().map(|g| g.field_id)
    } else {
        None
    };
    let active = input
        .active_geometry
        .filter(|id| geometry.iter().any(|g| &g.field_id == id));
    // 1:1 sulle righe: row_count invariato. sorted_by solo se l'insieme delle
    // colonne e' invariato (permutazione pura, nessuna chiave rimossa).
    let properties = scrub_dropped_geometry(
        ContractProperties {
            sorted_by: if added_any || removed_any {
                None
            } else {
                input.properties.sorted_by.clone()
            },
            row_count: input.properties.row_count.clone(),
        },
        dropped_geometry,
    );
    finish(origins, schema, geometry, active, properties, fields)
}
