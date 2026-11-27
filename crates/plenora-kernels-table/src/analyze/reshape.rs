//! Analyzer a secco delle op di reshape (kernel `reshape.rs`).

use std::collections::HashSet;

use plenora_core::arrow::schema::{DataType, Field, Schema};
use plenora_core::contract::{ContractProperties, DataContract, FieldAllocator};
use plenora_core::{PlenoraError, Result};
use serde_json::Value;

use super::helpers::{
    analyze_append, check_name_list, check_output_name, check_text_len, clone_fields, con_op,
    contract_error, field_of, finish, map_row_count, merge_schema_metadata, produce,
    propagate_geometry, require_key, require_key_field, require_keys, require_numeric,
    require_text_value, require_text_value_field, typed, unsupported,
};
use super::joins::check_key_pairs;
use crate::{reshape, Limits};

// ---------------------------------------------------------------------------
// reshape.rs
// ---------------------------------------------------------------------------

/// Nomi di `melt`: variabile e valore distinti (a nomi uguali il risolutore
/// darebbe al secondo un suffisso, e la colonna non si chiamerebbe come
/// scritto); colonne id e valore senza ripetizioni (una colonna valore
/// ripetuta ripeterebbe le sue righe nell'output).
fn check_melt_names(op: &str, config: &reshape::Melt, limits: &Limits) -> Result<()> {
    if config.var_name == config.value_name {
        return contract_error(op, "melt richiede nomi distinti per variabile e valore");
    }
    check_name_list(
        op,
        &config.id_columns,
        limits.max_columns,
        "id_columns",
        true,
    )?;
    check_name_list(
        op,
        &config.value_columns,
        limits.max_columns,
        "value_columns",
        true,
    )
}

fn melt_input_indices(
    op: &str,
    input: &DataContract,
    config: &reshape::Melt,
) -> Result<(Vec<usize>, Vec<usize>)> {
    let index_of = |name: &String| {
        input
            .schema
            .index_of(name)
            .map_err(|_| PlenoraError::InvalidPlan(format!("{op}: colonna non trovata: {name}")))
    };
    let id_indices: Vec<usize> = config
        .id_columns
        .iter()
        .map(index_of)
        .collect::<Result<_>>()?;
    let value_indices: Vec<usize> = if config.value_columns.is_empty() {
        (0..input.schema.fields().len())
            .filter(|index| !id_indices.contains(index))
            .collect()
    } else {
        config
            .value_columns
            .iter()
            .map(index_of)
            .collect::<Result<_>>()?
    };
    Ok((id_indices, value_indices))
}

// Inferenza di schema, cardinalita' e geometria della stessa trasformazione.
#[allow(clippy::too_many_lines)]
pub(in crate::analyze) fn analyze_melt(
    op: &str,
    inputs: &[DataContract],
    config: &Value,
    fields: &mut FieldAllocator,
    limits: &Limits,
) -> Result<DataContract> {
    let config: reshape::Melt = typed(op, config)?;
    let input = &inputs[0];
    let _ = fields;
    check_melt_names(op, &config, limits)?;
    let (id_indices, value_indices) = melt_input_indices(op, input, &config)?;
    if value_indices.is_empty() {
        return contract_error(op, "melt senza value_columns");
    }
    let source_fields = clone_fields(input);
    let geometry_metadata = plenora_core::contract::arrow_metadata::merged_geometry_metadata(
        &value_indices
            .iter()
            .map(|index| &source_fields[*index])
            .collect::<Vec<_>>(),
        &input.geometries,
    )?;
    let value_type = source_fields[value_indices[0]].data_type().clone();
    let homogeneous = value_indices
        .iter()
        .all(|index| source_fields[*index].data_type() == &value_type);
    let value_data_type = if homogeneous {
        value_type
    } else if matches!(
        reshape::politica_tipi(config.type_policy),
        reshape::HeterogeneousTypePolicy::String
    ) {
        // STESSA prevalidazione del kernel, che rifiuta dallo schema i tipi
        // non convertibili e le timezone non risolvibili: senza, il contratto
        // prometterebbe un output che non verra' mai prodotto. La categoria
        // resta `Schema`: e' il tipo della colonna a non essere convertibile.
        for index in &value_indices {
            plenora_core::avanzamento::checkpoint(1)?;
            let campo = &source_fields[*index];
            crate::require_non_geometry(campo)?;
            crate::validate_text_convertible(campo.data_type(), campo.name())
                .map_err(|errore| PlenoraError::Schema(format!("{op}: {errore}")))?;
        }
        DataType::Utf8
    } else {
        return contract_error(
            op,
            "value_columns eterogenee; impostare type_policy='string' per la conversione esplicita",
        );
    };
    // Stesso risolutore del kernel, e SEQUENZIALE: risolvere i due nomi in
    // modo indipendente lascia passare `var_name = "v"` e
    // `value_name = "v_1"` su un input che contiene `v`, producendo due
    // colonne omonime. Qui `DataContract::new` lo rifiuterebbe piu' avanti,
    // ma rifiutare non e' risolvere: l'analisi deve calcolare lo stesso
    // schema che il kernel produce, altrimenti il contratto e l'esecuzione
    // divergono.
    let occupati: Vec<&str> = input
        .schema
        .fields()
        .iter()
        .map(|campo| campo.name().as_str())
        .collect();
    let risolti = reshape::resolve_melt_names(occupati, &config)
        .map_err(|errore| PlenoraError::InvalidPlan(format!("{op}: {errore}")))?;
    let [var_name, value_name] = risolti;
    let mut fields_out: Vec<Field> = id_indices
        .iter()
        .map(|index| source_fields[*index].clone())
        .collect();

    fields_out.push(Field::new(&var_name, DataType::Utf8, false));
    fields_out.push(
        Field::new(&value_name, value_data_type, true).with_metadata(geometry_metadata.clone()),
    );
    // I metadata dello schema di input si conservano (le colonne id
    // passano invariate, con i loro metadata di campo); `variable`/`value`
    // sono derivate; value eredita solo i metadati geometrici compatibili.
    let schema = Schema::new_with_metadata(fields_out, input.schema.metadata().clone());
    // Prima si propaga la geometria id; quella derivata si aggiunge sotto.
    let preserved = |geometry: &plenora_core::contract::GeometryColumnContract| {
        (config.id_columns.contains(&geometry.name)).then(|| geometry.name.clone())
    };
    let geometry = propagate_geometry(input, &schema, preserved);
    let active = input
        .active_geometry
        .filter(|id| geometry.iter().any(|g| &g.field_id == id));
    let value_count = u64::try_from(value_indices.len()).map_err(|_| {
        PlenoraError::ResourceLimit("melt: numero colonne non rappresentabile".into())
    })?;
    if input
        .properties
        .row_count
        .as_ref()
        .and_then(|property| property.confidence.value())
        .is_some_and(|rows| rows.checked_mul(value_count).is_none())
    {
        return Err(PlenoraError::ResourceLimit(
            "melt: conteggio righe non rappresentabile".into(),
        ));
    }
    let mut origins =
        super::helpers::preserved_origins(input, config.id_columns.iter().map(String::as_str))?;
    origins.extend([plenora_core::contract::FieldOrigin::New; 2]);
    let (geometry, active) = if geometry_metadata.is_empty() {
        (geometry, active)
    } else {
        let source = input
            .geometries
            .iter()
            .find(|g| g.name == *source_fields[value_indices[0]].name())
            .ok_or_else(|| PlenoraError::Schema("sorgente geometrica senza contratto".into()))?;
        let output_field = schema.field_with_name(&value_name)?;
        let keys =
            plenora_core::contract::arrow_metadata::read_geometry_contract_keys(output_field)?;
        let mut derived = plenora_core::contract::arrow_schema::geometry_contract_from_field(
            output_field,
            source.crs.clone(),
            &keys,
        );
        derived.field_id = fields.alloc()?;
        let mut geometry = geometry;
        geometry.push(derived);
        (geometry, active)
    };
    finish(
        origins,
        schema,
        geometry,
        active,
        ContractProperties {
            sorted_by: None,
            row_count: map_row_count(input, |rows| rows * value_count),
        },
        fields,
    )
}

/// Schema di `pivot` a secco: solo con `mapping`, che fissa le colonne
/// pivot (una per voce, nell'ordine delle chiavi, anche per i valori assenti
/// dai dati: contratto del kernel). Senza `mapping` le colonne sono i valori
/// distinti dei dati: `Unsupported`.
///
/// Stesse regole del kernel: `Pivot::verifica_mapping` per nomi, colonne e
/// chiavi (testo canonico dei valori della `pivot_col`); le colonne indice e
/// la `pivot_col` si leggono come testo (chiavi e nomi);
/// il valore come numero per `sum`/`mean`/`min`/`max`, come testo per
/// `concat`, di qualunque tipo per `first`/`last` (`take`) e `count`.
pub(in crate::analyze) fn analyze_pivot(
    op: &str,
    inputs: &[DataContract],
    config: &Value,
    fields: &mut FieldAllocator,
    limits: &Limits,
) -> Result<DataContract> {
    let config: reshape::Pivot = typed(op, config)?;
    let input = &inputs[0];
    let indice = config.nomi_indice();
    for name in &indice {
        plenora_core::avanzamento::checkpoint(1)?;
        field_of(op, input, name)?;
    }
    let tipo_pivot = field_of(op, input, &config.column)?.data_type().clone();
    let valore = field_of(op, input, &config.value_col)?;
    if config.mapping.is_empty() {
        return unsupported(
            op,
            "senza mapping le colonne di output dipendono dai valori distinti della pivot_col: schema non inferibile a secco",
        );
    }
    let nomi_indice: Vec<String> = indice.iter().map(|name| (*name).to_owned()).collect();
    check_name_list(op, &nomi_indice, limits.max_columns, "index_col", false)?;
    let mut fields_out: Vec<Field> = indice
        .iter()
        .map(|name| {
            let field = field_of(op, input, name)?;
            require_key_field(op, field)?;
            Ok(field.clone())
        })
        .collect::<Result<_>>()?;
    require_text_value(op, input, &config.column)?;
    con_op(op, config.verifica_mapping(&tipo_pivot, limits.max_columns))?;
    let data_type = match config.aggr_func {
        reshape::PivotAgg::First | reshape::PivotAgg::Last => valore.data_type().clone(),
        reshape::PivotAgg::Count => DataType::Int64,
        reshape::PivotAgg::Concat => {
            require_text_value_field(op, valore)?;
            DataType::Utf8
        }
        reshape::PivotAgg::Sum
        | reshape::PivotAgg::Mean
        | reshape::PivotAgg::Min
        | reshape::PivotAgg::Max => {
            require_numeric(op, input, &config.value_col)?;
            if matches!(config.aggr_func, reshape::PivotAgg::Sum) {
                con_op(
                    op,
                    crate::float64_source::verifica_somma(valore.data_type()),
                )?;
            }
            // Il tipo del kernel (`tipo_pivot`): somma intera `Int64`,
            // estremi esatti nel tipo d'ingresso.
            reshape::tipo_pivot(&config.aggr_func, valore.data_type())
        }
    };
    for output in config.mapping.values() {
        plenora_core::avanzamento::checkpoint(1)?;
        produce(&mut fields_out, output, data_type.clone(), true);
    }
    // I metadati di schema si conservano (il kernel li copia); le
    // colonne pivot first/last geometriche si completano sotto.
    let schema = Schema::new_with_metadata(fields_out, input.schema.metadata().clone());
    let preserved = |geometry: &plenora_core::contract::GeometryColumnContract| {
        (indice.contains(&geometry.name.as_str())).then(|| geometry.name.clone())
    };
    let geometry = propagate_geometry(input, &schema, preserved);
    let active = input
        .active_geometry
        .filter(|id| geometry.iter().any(|g| &g.field_id == id));
    let mut origins = super::helpers::preserved_origins(input, indice.iter().copied())?;
    origins.resize(
        schema.fields().len(),
        plenora_core::contract::FieldOrigin::New,
    );
    let mut output = finish(
        origins,
        schema,
        geometry,
        active,
        ContractProperties::default(),
        fields,
    )?;
    if matches!(
        config.aggr_func,
        reshape::PivotAgg::First | reshape::PivotAgg::Last
    ) {
        let metadata = plenora_core::contract::arrow_metadata::merged_geometry_metadata(
            &[valore],
            &input.geometries,
        )?;
        for name in config.mapping.values() {
            plenora_core::avanzamento::checkpoint(1)?;
            output = super::helpers::derive_geometry(
                output,
                input,
                &config.value_col,
                name,
                false,
                metadata.clone(),
                fields,
            )?;
        }
    }
    Ok(output)
}

pub(in crate::analyze) fn analyze_transpose(
    op: &str,
    inputs: &[DataContract],
    config: &Value,
    fields: &mut FieldAllocator,
    limits: &Limits,
) -> Result<DataContract> {
    let config: reshape::Transpose = typed(op, config)?;
    let input = &inputs[0];
    let _ = fields;
    // La regola del kernel su `output_columns`, poi il limite di colonne.
    con_op(op, config.verifica_nomi())?;
    check_name_list(
        op,
        &config.output_columns,
        limits.max_columns,
        "output_columns",
        true,
    )?;
    if let Some(id_column) = &config.id_column {
        require_text_value(op, input, id_column)?;
    }
    plenora_core::contract::arrow_metadata::merged_geometry_metadata(
        &input
            .schema
            .fields()
            .iter()
            .filter(|field| config.id_column.as_ref() != Some(field.name()))
            .map(std::convert::AsRef::as_ref)
            .collect::<Vec<_>>(),
        &input.geometries,
    )?;
    unsupported(
        op,
        "il numero di colonne di output dipende dal numero di righe dell'input: schema non inferibile a secco",
    )
}

pub(in crate::analyze) fn analyze_explode(
    op: &str,
    inputs: &[DataContract],
    config: &Value,
    fields: &mut FieldAllocator,
    limits: &Limits,
) -> Result<DataContract> {
    let config: reshape::Explode = typed(op, config)?;
    let input = &inputs[0];
    let _ = limits;
    // Le righe con lista vuota o nulla sparirebbero dentro l'espansione:
    // una selezione di righe si scrive come passo esplicito.
    if matches!(config.empty_policy, reshape::EmptyListPolicy::Drop) {
        return contract_error(
            op,
            "empty_policy=drop non ammessa: usare un passo esplicito di selezione",
        );
    }
    let field = field_of(op, input, &config.column)?;
    crate::require_non_geometry(field)?;
    let DataType::List(child) = field.data_type() else {
        return contract_error(op, "explode richiede una colonna List");
    };
    let element_type = child.data_type().clone();
    let output_name = config
        .output_column
        .unwrap_or_else(|| config.column.clone());
    check_output_name(op, &output_name)?;
    let mut output = analyze_append(input, fields, &[(output_name, element_type, true)])?;
    // Le righe cambiano (una per elemento); l'espansione puo' rompere
    // l'ordinamento se la colonna esplosa e' una chiave: conservativo.
    output.properties = ContractProperties::default();
    Ok(output)
}

pub(in crate::analyze) fn analyze_unnest(
    op: &str,
    inputs: &[DataContract],
    config: &Value,
    fields: &mut FieldAllocator,
    limits: &Limits,
) -> Result<DataContract> {
    let config: reshape::Unnest = typed(op, config)?;
    let input = &inputs[0];
    let _ = fields;
    check_text_len(op, &config.prefix, limits.max_string_bytes, "prefix")?;
    let index = input.schema.index_of(&config.column).map_err(|_| {
        PlenoraError::InvalidPlan(format!("{op}: colonna non trovata: {}", config.column))
    })?;
    let field = input.schema.field(index);
    crate::require_non_geometry(field)?;
    let DataType::Struct(children) = field.data_type() else {
        return contract_error(op, "unnest richiede una colonna Struct");
    };
    let projected = input
        .schema
        .fields()
        .len()
        .saturating_sub(usize::from(config.drop_source))
        .saturating_add(children.len());
    if projected > limits.max_columns {
        return contract_error(op, "unnest supera max_columns");
    }
    let mut fields_out: Vec<Field> = Vec::with_capacity(projected);
    let mut names: HashSet<String> = HashSet::new();
    for (position, field) in clone_fields(input).into_iter().enumerate() {
        plenora_core::avanzamento::checkpoint(1)?;
        if position == index && config.drop_source {
            continue;
        }
        names.insert(field.name().clone());
        fields_out.push(field);
    }
    for child in children {
        plenora_core::avanzamento::checkpoint(1)?;
        let name = format!("{}{}", config.prefix, child.name());
        check_output_name(op, &name)?;
        if !names.insert(name.clone()) {
            return contract_error(op, format!("unnest: collisione colonna {name}"));
        }

        fields_out.push(child.as_ref().clone().with_name(name).with_nullable(true));
    }
    let schema = Schema::new_with_metadata(fields_out, input.schema.metadata().clone());
    let geometry = propagate_geometry(input, &schema, |g| Some(g.name.clone()));
    let active = input
        .active_geometry
        .filter(|id| geometry.iter().any(|g| &g.field_id == id));
    let mut origins = input.field_origins();
    if config.drop_source {
        origins.remove(index);
    }
    origins.resize(
        schema.fields().len(),
        plenora_core::contract::FieldOrigin::New,
    );
    finish(
        origins,
        schema,
        geometry,
        active,
        ContractProperties {
            // Con drop_source la colonna struct (possibile chiave) e' rimossa.
            sorted_by: if config.drop_source {
                None
            } else {
                input.properties.sorted_by.clone()
            },
            row_count: input.properties.row_count.clone(),
        },
        fields,
    )
}

// La costruzione segue in ordine campi, provenienza e primaria.
#[allow(clippy::too_many_lines)]
pub(in crate::analyze) fn analyze_table_diff(
    op: &str,
    inputs: &[DataContract],
    config: &Value,
    fields: &mut FieldAllocator,
    limits: &Limits,
) -> Result<DataContract> {
    let config: reshape::TableDiff = typed(op, config)?;
    let (left, right) = (&inputs[0], &inputs[1]);
    if config.left_keys.is_empty() || config.left_keys.len() != config.right_keys.len() {
        return contract_error(op, "chiavi table_diff non valide");
    }
    check_name_list(
        op,
        &config.left_keys,
        limits.max_columns,
        "left_keys",
        false,
    )?;
    check_name_list(
        op,
        &config.right_keys,
        limits.max_columns,
        "right_keys",
        false,
    )?;
    check_name_list(
        op,
        &config.compare_columns,
        limits.max_columns,
        "compare_columns",
        true,
    )?;
    check_key_pairs(op, left, right, &config.left_keys, &config.right_keys)?;
    // Chiavi e valori confrontati si leggono come testo (chiave composta,
    // `_diff_old_values`).
    require_keys(op, left, &config.left_keys)?;
    require_keys(op, right, &config.right_keys)?;
    let compare: Vec<String> = if config.compare_columns.is_empty() {
        // Default: colonne di left non chiave presenti anche in right.
        left.schema
            .fields()
            .iter()
            .map(|field| field.name().clone())
            .filter(|name| !config.left_keys.contains(name) && right.schema.index_of(name).is_ok())
            .collect()
    } else {
        config.compare_columns.clone()
    };
    con_op(op, config.verifica_separatore())?;
    check_text_len(
        op,
        config.separatore(),
        limits.max_string_bytes,
        "separator",
    )?;
    let mut fields_out: Vec<Field> = Vec::new();
    for name in &config.left_keys {
        plenora_core::avanzamento::checkpoint(1)?;
        let field = field_of(op, left, name)?;
        fields_out.push(Field::new(name, field.data_type().clone(), true));
    }
    for name in &compare {
        plenora_core::avanzamento::checkpoint(1)?;
        plenora_core::contract::arrow_metadata::require_geometry_compatibility(
            field_of(op, left, name)?,
            &left.geometries,
            field_of(op, right, name)?,
            &right.geometries,
            plenora_core::contract::arrow_metadata::GeometryComparison::Declaration,
        )?;
        require_key(op, left, name)?;
        require_key(op, right, name)?;
        let right_field = field_of(op, right, name)?;
        if field_of(op, left, name)?.data_type() != right_field.data_type() {
            return contract_error(
                op,
                format!("colonna {name} con tipi Arrow diversi tra left e right"),
            );
        }
        fields_out.push(Field::new(name, right_field.data_type().clone(), true));
    }
    fields_out.push(Field::new("_diff_status", DataType::Utf8, false));
    fields_out.push(Field::new("_diff_columns", DataType::Utf8, true));
    fields_out.push(Field::new("_diff_old_values", DataType::Utf8, true));
    // Chiavi e colonne di confronto sono ricostruite (nullability forzata,
    // valori da entrambe le sorgenti), quindi derivate: nessun metadata di
    // campo ereditato. I metadata di SCHEMA delle due sorgenti si fondono
    // invece come nei join: una chiave con valori diversi e' un errore.
    let metadata = merge_schema_metadata(op, &left.schema, &right.schema)?;
    let schema = Schema::new_with_metadata(fields_out, metadata);
    let mut output = finish(
        vec![plenora_core::contract::FieldOrigin::New; schema.fields().len()],
        schema,
        None,
        None,
        ContractProperties::default(),
        fields,
    )?;
    for (source, right_name) in config
        .left_keys
        .iter()
        .zip(&config.right_keys)
        .chain(compare.iter().map(|name| (name, name)))
    {
        plenora_core::avanzamento::checkpoint(1)?;
        plenora_core::contract::arrow_metadata::require_geometry_compatibility(
            field_of(op, left, source)?,
            &left.geometries,
            field_of(op, right, right_name)?,
            &right.geometries,
            plenora_core::contract::arrow_metadata::GeometryComparison::Declaration,
        )?;
        let canonical = |input: &DataContract, name: &str| -> Result<Field> {
            let field = field_of(op, input, name)?;
            let metadata = plenora_core::contract::arrow_metadata::merged_geometry_metadata(
                &[field],
                &input.geometries,
            )?;
            Ok(field.clone().with_metadata(metadata))
        };
        let left_field = canonical(left, source)?;
        let right_field = canonical(right, right_name)?;
        let metadata = plenora_core::contract::arrow_metadata::merged_geometry_metadata(
            &[&left_field, &right_field],
            &[],
        )?;
        output =
            super::helpers::derive_geometry(output, left, source, source, false, metadata, fields)?;
    }
    let right_primary = right.active_geometry_column().map(|g| {
        config
            .right_keys
            .iter()
            .position(|name| name == &g.name)
            .map_or(g.name.as_str(), |i| config.left_keys[i].as_str())
    });
    output.active_geometry = left
        .active_geometry_column()
        .filter(|g| Some(g.name.as_str()) == right_primary)
        .and_then(|g| {
            output
                .geometries
                .iter()
                .find(|out| out.name == g.name)
                .map(|out| out.field_id)
        });
    finish(
        output.field_origins(),
        output.schema.as_ref().clone(),
        output.geometries,
        output.active_geometry,
        output.properties,
        fields,
    )
}
