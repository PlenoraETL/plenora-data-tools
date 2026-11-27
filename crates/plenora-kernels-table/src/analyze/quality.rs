//! Analisi a secco delle operazioni di qualita' e governance (kernel
//! `quality.rs` e `governance.rs`).
//!
//! Le asserzioni restituiscono il contratto d'ingresso invariato. Quelle che
//! guardano solo lo schema (`assert_schema`, `assert_metadata`) e
//! `assert_cardinality` su un `row_count` dimostrato decidono qui, in
//! validazione: il runner le rifiuta prima di eseguire qualunque passo.

use std::collections::HashSet;
use std::sync::Arc;

use plenora_core::arrow::schema::{DataType, Field, Schema, TimeUnit};
use plenora_core::contract::{
    ContractProperties, ContractProperty, DataContract, FieldAllocator, PropertyConfidence,
    PropertyScope,
};
use plenora_core::{PlenoraError, Result};
use serde_json::Value;

use super::filter::json_text;
use super::helpers::{
    analyze_append, check_name_list, check_output_name, check_text_len, con_op, contract_error,
    field_of, finish, require_key, require_numeric, require_utf8, typed,
};
use super::joins::check_text_key_pairs;
use crate::{governance, quality, Limits};

// ---------------------------------------------------------------------------
// quality.rs
// ---------------------------------------------------------------------------

pub(in crate::analyze) fn analyze_assert_schema(
    op: &str,
    inputs: &[DataContract],
    config: &Value,
    fields: &mut FieldAllocator,
    limits: &Limits,
) -> Result<DataContract> {
    let config: quality::AssertSchema = typed(op, config)?;
    let input = &inputs[0];
    let _ = fields;
    // Nessun campo atteso: l'asserzione non asserisce niente.
    let names: Vec<String> = config.fields.iter().map(|f| f.name.clone()).collect();
    check_name_list(op, &names, limits.max_columns, "fields", false)?;
    if !config.allow_extra && input.schema.fields().len() != config.fields.len() {
        return contract_error(
            op,
            format!(
                "attese {} colonne, trovate {}",
                config.fields.len(),
                input.schema.fields().len()
            ),
        );
    }
    for (position, expectation) in config.fields.iter().enumerate() {
        plenora_core::avanzamento::checkpoint(1)?;
        let field = if config.ordered {
            input.schema.fields().get(position).ok_or_else(|| {
                PlenoraError::InvalidPlan(format!("{op}: colonna mancante in posizione {position}"))
            })?
        } else {
            input
                .schema
                .field_with_name(&expectation.name)
                .map_err(|_| {
                    PlenoraError::InvalidPlan(format!(
                        "{op}: colonna mancante {}",
                        expectation.name
                    ))
                })?
        };
        if field.name() != &expectation.name {
            return contract_error(
                op,
                format!(
                    "attesa {} in posizione {position}, trovata {}",
                    expectation.name,
                    field.name()
                ),
            );
        }
        let expected = expected_type(op, &expectation.data_type)?;
        if !type_matches(field.data_type(), &expected) {
            return contract_error(
                op,
                format!(
                    "tipo errato per {}: atteso {}, trovato {}",
                    expectation.name,
                    crate::quality::nome_canonico_tipo(&expectation.data_type).unwrap_or("?"),
                    plenora_core::tipo_arrow::descrivi_tipo(field.data_type())
                ),
            );
        }
        if expectation
            .nullable
            .is_some_and(|nullable| nullable != field.is_nullable())
        {
            return contract_error(op, format!("nullability errata per {}", expectation.name));
        }
    }
    Ok(input.clone())
}

/// Replica `expected_type` del kernel quality.
fn expected_type(op: &str, value: &str) -> Result<DataType> {
    match value.trim().to_ascii_lowercase().as_str() {
        "utf8" | "string" => Ok(DataType::Utf8),
        "int64" | "integer" => Ok(DataType::Int64),
        "float64" | "float" | "double" => Ok(DataType::Float64),
        "boolean" | "bool" => Ok(DataType::Boolean),
        "uint64" | "unsigned" => Ok(DataType::UInt64),
        "date32" => Ok(DataType::Date32),
        "timestamp_seconds" => Ok(DataType::Timestamp(TimeUnit::Second, None)),
        "timestamp_millis" => Ok(DataType::Timestamp(TimeUnit::Millisecond, None)),
        "timestamp_micros" => Ok(DataType::Timestamp(TimeUnit::Microsecond, None)),
        "timestamp_nanos" => Ok(DataType::Timestamp(TimeUnit::Nanosecond, None)),
        "decimal128" => Ok(DataType::Decimal128(38, 0)),
        "binary" => Ok(DataType::Binary),
        "dictionary_utf8" => Ok(DataType::Dictionary(
            Box::new(DataType::Int32),
            Box::new(DataType::Utf8),
        )),
        "list" => Ok(DataType::List(Arc::new(Field::new(
            "item",
            DataType::Null,
            true,
        )))),
        "struct" => Ok(DataType::Struct(
            plenora_core::arrow::schema::Fields::empty(),
        )),
        _ => contract_error(op, crate::quality::MESSAGGIO_TIPO_ATTESO_NON_SUPPORTATO),
    }
}

/// Replica `type_matches` del kernel quality (famiglie per tipi parametrici).
fn type_matches(actual: &DataType, expected: &DataType) -> bool {
    match expected {
        DataType::List(_) => matches!(actual, DataType::List(_)),
        DataType::Struct(_) => matches!(actual, DataType::Struct(_)),
        DataType::Timestamp(unita, None) => {
            matches!(actual, DataType::Timestamp(effettiva, _) if effettiva == unita)
        }
        DataType::Decimal128(_, _) => matches!(actual, DataType::Decimal128(_, _)),
        _ => actual == expected,
    }
}

pub(in crate::analyze) fn analyze_assert_not_null(
    op: &str,
    inputs: &[DataContract],
    config: &Value,
    fields: &mut FieldAllocator,
    limits: &Limits,
) -> Result<DataContract> {
    let config: quality::AssertNotNull = typed(op, config)?;
    let input = &inputs[0];
    let _ = fields;
    check_name_list(op, &config.columns, limits.max_columns, "columns", false)?;
    for name in &config.columns {
        plenora_core::avanzamento::checkpoint(1)?;
        field_of(op, input, name)?;
    }
    Ok(input.clone())
}

pub(in crate::analyze) fn analyze_assert_unique(
    op: &str,
    inputs: &[DataContract],
    config: &Value,
    fields: &mut FieldAllocator,
    limits: &Limits,
) -> Result<DataContract> {
    let config: quality::AssertUnique = typed(op, config)?;
    let input = &inputs[0];
    let _ = fields;
    check_name_list(op, &config.columns, limits.max_columns, "columns", false)?;
    for name in &config.columns {
        plenora_core::avanzamento::checkpoint(1)?;
        require_key(op, input, name)?;
    }
    Ok(input.clone())
}

pub(in crate::analyze) fn analyze_assert_range(
    op: &str,
    inputs: &[DataContract],
    config: &Value,
    fields: &mut FieldAllocator,
    limits: &Limits,
) -> Result<DataContract> {
    let config: quality::AssertRange = typed(op, config)?;
    let input = &inputs[0];
    let _ = (fields, limits);
    con_op(op, config.verifica_parametri())?;
    require_numeric(op, input, &config.column)?;
    Ok(input.clone())
}

pub(in crate::analyze) fn analyze_assert_regex(
    op: &str,
    inputs: &[DataContract],
    config: &Value,
    fields: &mut FieldAllocator,
    limits: &Limits,
) -> Result<DataContract> {
    let config: quality::AssertRegex = typed(op, config)?;
    let input = &inputs[0];
    let _ = fields;
    if config.pattern.is_empty() {
        return contract_error(op, "pattern vuoto");
    }
    check_text_len(op, &config.pattern, limits.max_regex_bytes, "pattern")?;
    require_utf8(op, input, &config.column)?;
    regex::Regex::new(&config.pattern).map_err(|error| {
        PlenoraError::InvalidPlan(format!("{op}: {}", crate::motivo_regex_non_valida(&error)))
    })?;
    Ok(input.clone())
}

pub(in crate::analyze) fn analyze_coalesce(
    op: &str,
    inputs: &[DataContract],
    config: &Value,
    fields: &mut FieldAllocator,
    limits: &Limits,
) -> Result<DataContract> {
    let config: quality::Coalesce = typed(op, config)?;
    let input = &inputs[0];
    check_output_name(op, &config.output_column)?;
    if config.columns.is_empty() {
        return contract_error(op, "coalesce richiede almeno una colonna");
    }
    check_name_list(op, &config.columns, limits.max_columns, "columns", false)?;
    let data_type = field_of(op, input, &config.columns[0])?.data_type().clone();
    for name in &config.columns[1..] {
        plenora_core::avanzamento::checkpoint(1)?;
        let field = field_of(op, input, name)?;
        if field.data_type() != &data_type {
            return contract_error(op, "coalesce richiede colonne con tipi Arrow identici");
        }
    }
    let metadata = plenora_core::contract::arrow_metadata::merged_geometry_metadata(
        &config
            .columns
            .iter()
            .map(|name| field_of(op, input, name))
            .collect::<Result<Vec<_>>>()?,
        &input.geometries,
    )?;
    let output = super::helpers::analyze_append_inner(
        input,
        fields,
        &[(config.output_column.clone(), data_type, true)],
        None,
    )?;
    super::helpers::derive_geometry(
        output,
        input,
        &config.columns[0],
        &config.output_column,
        true,
        metadata,
        fields,
    )
}

// ---------------------------------------------------------------------------
// governance.rs
// ---------------------------------------------------------------------------

pub(in crate::analyze) fn analyze_assert_cardinality(
    op: &str,
    inputs: &[DataContract],
    config: &Value,
    fields: &mut FieldAllocator,
    limits: &Limits,
) -> Result<DataContract> {
    let config: governance::AssertCardinality = typed(op, config)?;
    let input = &inputs[0];
    let _ = fields;
    con_op(op, config.verifica_parametri())?;
    if [config.exact_rows, config.min_rows, config.max_rows]
        .into_iter()
        .flatten()
        .any(|rows| rows > limits.max_rows)
    {
        return contract_error(op, "limiti di assert_cardinality non validi");
    }
    // Con row_count Proven in input la cardinalita' e' verificabile a secco.
    if let Some(proven) = input
        .properties
        .row_count
        .as_ref()
        .and_then(|property| property.confidence.proven_value())
    {
        let rows = usize::try_from(*proven).unwrap_or(usize::MAX);
        let violated = config.exact_rows.map_or_else(
            || {
                config.min_rows.is_some_and(|min| min > rows)
                    || config.max_rows.is_some_and(|max| max < rows)
            },
            |exact| exact != rows,
        );
        if violated {
            return contract_error(
                op,
                format!("cardinalita' attestata incompatibile con row_count Proven({proven})"),
            );
        }
    }
    Ok(input.clone())
}

pub(in crate::analyze) fn analyze_assert_metadata(
    op: &str,
    inputs: &[DataContract],
    config: &Value,
    fields: &mut FieldAllocator,
    limits: &Limits,
) -> Result<DataContract> {
    let config: governance::AssertMetadata = typed(op, config)?;
    let input = &inputs[0];
    let _ = fields;
    if config.expected.is_empty() || config.expected.len() > limits.max_columns {
        return contract_error(op, "numero di metadati attesi non valido");
    }
    if config.expected.iter().any(|(key, value)| {
        key.is_empty()
            || key.len() > limits.max_string_bytes
            || value.len() > limits.max_string_bytes
    }) {
        return contract_error(op, "chiave o valore dei metadati attesi oltre i limiti");
    }
    let metadata = input.schema.metadata();
    for (key, value) in &config.expected {
        plenora_core::avanzamento::checkpoint(1)?;
        if metadata.get(key) != Some(value) {
            return contract_error(op, format!("metadata {key:?} non conforme"));
        }
    }
    if !config.allow_extra && metadata.len() != config.expected.len() {
        return contract_error(op, "metadata extra non ammessi");
    }
    Ok(input.clone())
}

/// Chiavi di un'operazione binaria: esistenza nei due schemi e tipi delle
/// coppie identici (per posizione, come i kernel di governance; la pari
/// lunghezza delle liste la controlla `check_key_pairs`).
pub(in crate::analyze) fn check_foreign_keys(
    op: &str,
    left: &DataContract,
    right: &DataContract,
    left_keys: &[String],
    right_keys: &[String],
) -> Result<()> {
    for (left_key, right_key) in left_keys.iter().zip(right_keys) {
        plenora_core::avanzamento::checkpoint(1)?;
        let left_field = field_of(op, left, left_key)?;
        let right_field = field_of(op, right, right_key)?;
        plenora_core::contract::arrow_metadata::require_geometry_compatibility(
            left_field,
            &left.geometries,
            right_field,
            &right.geometries,
            plenora_core::contract::arrow_metadata::GeometryComparison::Reference,
        )?;
        if left_field.data_type() != right_field.data_type() {
            return contract_error(
                op,
                format!("chiavi {left_key}/{right_key} con tipi Arrow diversi"),
            );
        }
    }
    Ok(())
}

pub(in crate::analyze) fn analyze_assert_foreign_key(
    op: &str,
    inputs: &[DataContract],
    config: &Value,
    fields: &mut FieldAllocator,
    limits: &Limits,
) -> Result<DataContract> {
    let config: governance::ForeignKey = typed(op, config)?;
    let _ = fields;
    check_text_key_pairs(
        op,
        &inputs[0],
        &inputs[1],
        &config.left_keys,
        &config.right_keys,
        limits,
    )?;
    // Right non contribuisce allo schema: output = left invariato.
    Ok(inputs[0].clone())
}

pub(in crate::analyze) fn analyze_reconcile(
    op: &str,
    inputs: &[DataContract],
    config: &Value,
    fields: &mut FieldAllocator,
    limits: &Limits,
) -> Result<DataContract> {
    let config: governance::Reconcile = typed(op, config)?;
    let _ = fields;
    check_text_key_pairs(
        op,
        &inputs[0],
        &inputs[1],
        &config.left_keys,
        &config.right_keys,
        limits,
    )?;
    // Schema fisso: 5 righe di metriche, indipendente dagli input. Dataset
    // derivato: nessuna colonna degli input sopravvive e i metadati di
    // schema degli input NON si ereditano (descriverebbero il risultato con
    // le proprieta' dell'ingresso).

    let schema = Schema::new(vec![
        Field::new("metric", DataType::Utf8, false),
        Field::new("value", DataType::UInt64, false),
    ]);
    finish(
        vec![plenora_core::contract::FieldOrigin::New; schema.fields().len()],
        schema,
        None,
        None,
        ContractProperties {
            sorted_by: None,
            row_count: Some(ContractProperty::new(
                PropertyConfidence::Proven(5),
                PropertyScope::Dataset,
            )),
        },
        fields,
    )
}

// Controlli fail-closed in sequenza lineare: lunghezza intrinseca, non complessita'.
#[allow(clippy::too_many_lines)]
pub(in crate::analyze) fn analyze_validate_rules(
    op: &str,
    inputs: &[DataContract],
    config: &Value,
    fields: &mut FieldAllocator,
    limits: &Limits,
) -> Result<DataContract> {
    let config: governance::ValidateRules = typed(op, config)?;
    let input = &inputs[0];
    if config.rules.is_empty() {
        return contract_error(op, "rules vuoto");
    }
    if config.rules.len() > limits.max_columns {
        return contract_error(op, "rules oltre il limite");
    }
    let mut seen: HashSet<&str> = HashSet::new();
    for rule in &config.rules {
        plenora_core::avanzamento::checkpoint(1)?;
        if rule.name.trim().is_empty() {
            return contract_error(op, "nome regola vuoto");
        }
        // Stesso limite dei nomi di colonna: il nome della regola finisce
        // nell'output (`name` del sommario, `_errors`/`_warnings`).
        if rule.name.len() > 1_024 {
            return contract_error(op, "nome regola oltre 1024 byte");
        }
        if !seen.insert(rule.name.as_str()) {
            return contract_error(op, format!("regola ripetuta: {}", rule.name));
        }
        let Some(column) = rule.column.as_deref() else {
            return contract_error(op, format!("regola {} senza column", rule.name));
        };
        let field = field_of(op, input, column)?;
        let needs_value = !matches!(
            rule.operator,
            governance::RuleOperator::Isnull | governance::RuleOperator::Notnull
        );
        let value = con_op(op, rule.valore())?;
        if needs_value != value.is_some() {
            return contract_error(
                op,
                format!(
                    "regola {}: value {} per l'operatore",
                    rule.name,
                    if needs_value {
                        "obbligatorio"
                    } else {
                        "non ammesso"
                    }
                ),
            );
        }
        let expected = value.map_or_else(String::new, json_text);
        match rule.operator {
            governance::RuleOperator::Isnull | governance::RuleOperator::Notnull => {}
            governance::RuleOperator::Eq | governance::RuleOperator::Ne => {
                crate::require_non_geometry(field)?;
                if !governance::is_rule_comparable(field.data_type()) {
                    return contract_error(
                        op,
                        format!(
                            "regola {}: tipo {} non confrontabile",
                            rule.name,
                            plenora_core::tipo_arrow::descrivi_tipo(field.data_type())
                        ),
                    );
                }
                // Lo stesso parse esatto del kernel (`valore_regola`).
                if governance::is_rule_numeric(field.data_type())
                    && governance::valore_regola(&expected).is_none()
                {
                    return contract_error(
                        op,
                        format!(
                            "regola {}: confronto numerico con valore non numerico",
                            rule.name
                        ),
                    );
                }
            }
            governance::RuleOperator::Gt
            | governance::RuleOperator::Ge
            | governance::RuleOperator::Lt
            | governance::RuleOperator::Le => {
                if !governance::is_rule_numeric(field.data_type()) {
                    return contract_error(
                        op,
                        format!(
                            "regola {}: confronto ordinato richiede colonna numerica (tipo {})",
                            rule.name,
                            plenora_core::tipo_arrow::descrivi_tipo(field.data_type())
                        ),
                    );
                }
                if governance::valore_regola(&expected).is_none() {
                    return contract_error(
                        op,
                        format!(
                            "regola {}: confronto ordinato richiede un valore numerico",
                            rule.name
                        ),
                    );
                }
            }
            governance::RuleOperator::Range => {
                if !governance::is_rule_numeric(field.data_type()) {
                    return contract_error(
                        op,
                        format!(
                            "regola {}: range richiede colonna numerica (tipo {})",
                            rule.name,
                            plenora_core::tipo_arrow::descrivi_tipo(field.data_type())
                        ),
                    );
                }
                let Some(estremi) = governance::estremi_regola(&expected) else {
                    return contract_error(
                        op,
                        format!("regola {}: range richiede min,max", rule.name),
                    );
                };
                if estremi.is_none() {
                    return contract_error(
                        op,
                        format!("regola {}: estremi range non numerici", rule.name),
                    );
                }
            }
            governance::RuleOperator::Regex => {
                if field.data_type() != &DataType::Utf8 {
                    return contract_error(
                        op,
                        format!(
                            "regola {}: regex richiede colonna Utf8 (tipo {})",
                            rule.name,
                            plenora_core::tipo_arrow::descrivi_tipo(field.data_type())
                        ),
                    );
                }
                if expected.len() > limits.max_regex_bytes {
                    return contract_error(
                        op,
                        format!("regola {}: pattern oltre max_regex_bytes", rule.name),
                    );
                }
                regex::Regex::new(&expected).map_err(|error| {
                    PlenoraError::InvalidPlan(format!(
                        "{op}: regola {}: {}",
                        rule.name,
                        crate::motivo_regex_non_valida(&error)
                    ))
                })?;
            }
        }
    }
    match config.output_mode {
        governance::ValidateOutputMode::Annotate => analyze_append(
            input,
            fields,
            &[
                ("_valid".to_owned(), DataType::Boolean, false),
                ("_errors".to_owned(), DataType::Utf8, false),
                ("_warnings".to_owned(), DataType::Utf8, false),
            ],
        ),
        governance::ValidateOutputMode::Summary => {
            // Dataset nuovo: una riga per regola, nessuna colonna d'input.
            // Come per `reconcile`, i metadati di schema dell'input NON si
            // ereditano.
            let schema = Schema::new(vec![
                Field::new("name", DataType::Utf8, false),
                Field::new("errors", DataType::Int64, false),
                Field::new("warnings", DataType::Int64, false),
            ]);
            finish(
                vec![plenora_core::contract::FieldOrigin::New; schema.fields().len()],
                schema,
                None,
                None,
                ContractProperties::default(),
                fields,
            )
        }
    }
}
