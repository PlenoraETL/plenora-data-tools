//! Inferenza a secco del `DataContract` di output per le operazioni
//! `table.*` del catalogo: la validazione di un piano senza dati.
//!
//! [`analyze_table_contract`] deserializza la config (fail-closed: config non
//! valida -> `InvalidPlan`), replica le validazioni statiche del kernel e
//! inferisce il contratto di output: schema Arrow, colonna geometrica e
//! proprieta' (`sorted_by`, `row_count`) con provenienza e scope.
//!
//! Identita' delle colonne: una rinomina preserva il `FieldId`, una colonna
//! derivata ne riceve uno nuovo dal [`FieldAllocator`]; la geometria
//! sopravvive solo se la colonna e' propagata inalterata (una sovrascrittura
//! `replace_or_append` la rende tabellare).
//!
//! Proprieta' conservative: `sorted_by` e' `Proven` solo dopo le op che
//! riordinano l'intero stream, si propaga dalle op che preservano l'ordine e
//! si elimina altrove; `row_count` si propaga solo quando e' esatto.
//!
//! Le op con schema dipendente dai dati (`table.pivot` senza `mapping`,
//! `table.transpose`, `table.flatten_json` senza `output_columns`)
//! falliscono con `Unsupported`.
//!
//! Metadati Arrow: quelli di schema attraversano l'output, uniti con la
//! regola di `crate::unisci_metadata_schema` (stessa chiave con valori
//! diversi -> errore) per le op a piu' sorgenti. Quelli di campo seguono la
//! colonna: una colonna propagata inalterata o rinominata li conserva, una
//! sostituita a tipo invariato (`fill_na`, `replace`) pure, una derivata
//! nasce senza. Le chiavi `plenora.*` non le scrive l'analisi ma
//! `plenora_core::contract::arrow_schema::arrow_schema_from_contract`: qui
//! quelle esistenti non si perdono.

// Firma uniforme degli analyzer per-op: il dispatch passa l'allocatore di
// FieldId a ogni operazione, anche a quelle (assert, gate, join) che non
// derivano colonne e quindi non lo usano.
#![allow(clippy::needless_pass_by_ref_mut)]

use plenora_core::catalog::{find_operation, Arity, Family};
use plenora_core::contract::{DataContract, FieldAllocator};
use plenora_core::{PlenoraError, Result};
use serde_json::Value;

use crate::preparazione::PassoPreparato;
use crate::Limits;
use std::borrow::Borrow;

pub(crate) mod analysis;
pub(crate) mod cleansing;
pub(crate) mod columns;
pub(crate) mod dates;
pub(crate) mod filter;
pub(crate) mod formula;
pub(crate) mod generators;
pub(crate) mod helpers;
pub(crate) mod joins;
pub(crate) mod quality;
pub(crate) mod reshape;
pub(crate) mod sort_agg;
pub(crate) mod strings;

use self::analysis::{
    analyze_bin, analyze_flatten_json, analyze_lookup, analyze_sample, analyze_statistics,
};
use self::cleansing::{analyze_fill_na, analyze_replace, analyze_type_cast};
use self::columns::{
    analyze_align_schema, analyze_concat_columns, analyze_drop_columns, analyze_rename,
    analyze_reorder_columns, analyze_select_columns, analyze_split_column,
};
use self::dates::{
    analyze_date_add, analyze_date_diff, analyze_date_format, analyze_timezone_convert,
};
use self::filter::{analyze_conditional, analyze_filter};
use self::formula::{analyze_expression, analyze_formula};
use self::generators::{
    analyze_add_row_number, analyze_date_extract, analyze_limit, analyze_uuid_generator,
};
use self::joins::{
    analyze_asof_join, analyze_concat, analyze_concat_by_name, analyze_cross_join,
    analyze_fuzzy_join, analyze_join, analyze_membership_join, analyze_set_operation, SetOp,
};
use self::quality::{
    analyze_assert_cardinality, analyze_assert_foreign_key, analyze_assert_metadata,
    analyze_assert_not_null, analyze_assert_range, analyze_assert_regex, analyze_assert_schema,
    analyze_assert_unique, analyze_coalesce, analyze_reconcile, analyze_validate_rules,
};
use self::reshape::{
    analyze_explode, analyze_melt, analyze_pivot, analyze_table_diff, analyze_transpose,
    analyze_unnest,
};
use self::sort_agg::{
    analyze_aggregate, analyze_dedup_advanced, analyze_distinct, analyze_rolling_window,
    analyze_sort, analyze_top_n, analyze_window_function,
};
use self::strings::{
    analyze_hmac_sha256, analyze_mask_data, analyze_md5_hash, analyze_sha256_hash,
    analyze_stable_fingerprint, analyze_string_extract, analyze_string_length, analyze_string_pad,
    analyze_text_normalize,
};

/// Inferisce il `DataContract` di output di un'operazione `table.*` a secco,
/// senza dati: e' la validazione di un passo del piano.
///
/// `op` accetta esclusivamente gli id del catalogo corrente;
/// `inputs` deve rispettare l'arieta' dichiarata dal catalogo (unaria,
/// binaria ordinata, N-aria per `table.concat`); `limits` sono quelli con cui
/// il chiamante eseguira' i kernel: le config che li superano (nomi, testi,
/// regex, righe, colonne) si rifiutano qui, non in esecuzione.
///
/// Ogni regola sulla config sta qui, una volta sola, per ogni chiamante dei
/// kernel: una config accettata non si esegue con un significato diverso da
/// quello scritto (parametro ignorato, asserzione vacua) e non fallisce in
/// esecuzione per un motivo che config, schema e limiti rendono prevedibile.
///
/// # Errors
///
/// - `Unsupported`: operazione sconosciuta, non `table.*`, oppure schema di
///   output non inferibile a secco (dipende dai dati);
/// - `InvalidPlan`: config non valida, arieta' errata, colonne mancanti,
///   vincoli di tipo o parametri violati, collisioni di naming, parametri
///   che il kernel ignorerebbe, asserzioni vacue, nomi ripetuti, testi,
///   regex o conteggi oltre `limits`;
/// - `ResourceLimit`: colonne prodotte oltre `limits.max_columns` dove il
///   kernel lo tratta come limite di risorsa (`flatten_json`);
/// - `Schema`: il contratto inferito viola le regole strutturali di
///   `DataContract::new` (per esempio nomi di campo ripetuti o una
///   geometria non coerente con lo schema).
// Un braccio per operazione: la lunghezza e' intrinseca al dispatch.
#[allow(clippy::too_many_lines)]
pub fn analyze_table_contract(
    op: &str,
    inputs: &[DataContract],
    config: &Value,
    fields: &mut FieldAllocator,
    limits: &Limits,
) -> Result<DataContract> {
    analizza_preparato(op, inputs, fields, limits, || {
        PassoPreparato::prepara(op, config).map_err(|errore| match errore {
            PlenoraError::InvalidPlan(testo) => PlenoraError::InvalidPlan(format!("{op}: {testo}")),
            altro => altro,
        })
    })
}

/// Analizza una configurazione gia tipizzata senza rileggerne il JSON.
/// Il chiamante conserva la stessa configurazione per l'esecuzione.
///
/// # Errors
/// Gli stessi errori statici di [`analyze_table_contract`].
pub fn analyze_prepared_contract(
    inputs: &[DataContract],
    preparato: &PassoPreparato,
    fields: &mut FieldAllocator,
    limits: &Limits,
) -> Result<DataContract> {
    analizza_preparato(preparato.operazione(), inputs, fields, limits, || {
        Ok(preparato)
    })
}

#[allow(clippy::too_many_lines)]
fn analizza_preparato<T: Borrow<PassoPreparato>>(
    op: &str,
    inputs: &[DataContract],
    fields: &mut FieldAllocator,
    limits: &Limits,
    prepara: impl FnOnce() -> Result<T>,
) -> Result<DataContract> {
    let descriptor = find_operation(op)
        .ok_or_else(|| PlenoraError::Unsupported(format!("{op}: operazione sconosciuta")))?;
    if descriptor.family != Family::Table {
        return Err(PlenoraError::Unsupported(format!(
            "{op}: non e' un'operazione table.*"
        )));
    }
    let id = descriptor.id;
    match descriptor.arity {
        Arity::Unary if inputs.len() != 1 => {
            return Err(PlenoraError::InvalidPlan(format!(
                "{id}: atteso 1 input, ricevuti {}",
                inputs.len()
            )));
        }
        Arity::BinaryOrdered if inputs.len() != 2 => {
            return Err(PlenoraError::InvalidPlan(format!(
                "{id}: attesi 2 input (left, right), ricevuti {}",
                inputs.len()
            )));
        }
        Arity::NAry if inputs.len() < 2 => {
            return Err(PlenoraError::InvalidPlan(format!(
                "{id}: attesi almeno 2 input, ricevuti {}",
                inputs.len()
            )));
        }
        _ => {}
    }
    // Osserva tutti gli archi prima di assegnare ID ai campi ancora senza identita'.
    for input in inputs {
        plenora_core::avanzamento::checkpoint(1)?;
        crate::require_unique_names(&input.schema)?;
        input.validate()?;
        for id in input.field_ids.values() {
            plenora_core::avanzamento::checkpoint(1)?;
            fields.observe(*id);
        }
    }
    let mut owned_inputs = inputs.to_vec();
    for input in &mut owned_inputs {
        plenora_core::avanzamento::checkpoint(1)?;
        fields.bind_contract(input);
        for field in input.schema.fields() {
            plenora_core::avanzamento::checkpoint(1)?;
            let id = fields.intern(field.name())?;
            input.field_ids.insert(field.name().clone(), id);
        }
    }
    let inputs = owned_inputs.as_slice();
    fields.bind_contract(&inputs[0]);
    let preparato = prepara()?;
    let output = match preparato.borrow() {
        PassoPreparato::AddRowNumber(config) => {
            analyze_add_row_number(id, inputs, config, fields, limits)
        }
        PassoPreparato::Aggregate(config) => analyze_aggregate(id, inputs, config, fields, limits),
        PassoPreparato::Bin(config) => analyze_bin(id, inputs, config, fields, limits),
        PassoPreparato::Concat(config) => analyze_concat(id, inputs, config, fields),
        PassoPreparato::ConcatColumns(config) => {
            analyze_concat_columns(id, inputs, config, fields, limits)
        }
        PassoPreparato::Conditional(config) => {
            analyze_conditional(id, inputs, config, fields, limits)
        }
        PassoPreparato::CrossJoin(config) => analyze_cross_join(id, inputs, config, fields, limits),
        PassoPreparato::DateExtract(config) => {
            analyze_date_extract(id, inputs, config, fields, limits)
        }
        PassoPreparato::DedupAdvanced(config) => {
            analyze_dedup_advanced(id, inputs, config, fields, limits)
        }
        PassoPreparato::Distinct(config) => analyze_distinct(id, inputs, config, fields, limits),
        PassoPreparato::DropColumns(config) => {
            analyze_drop_columns(id, inputs, config, fields, limits)
        }
        PassoPreparato::FillNa(config) => analyze_fill_na(id, inputs, config, fields, limits),
        PassoPreparato::Filter(config) => analyze_filter(id, inputs, config, fields, limits),
        PassoPreparato::FlattenJson(config) => {
            analyze_flatten_json(id, inputs, config, fields, limits)
        }
        PassoPreparato::Formula(config) => analyze_formula(id, inputs, config, fields, limits),
        PassoPreparato::Join(config) => analyze_join(id, inputs, config, fields, limits),
        PassoPreparato::Lookup(config) => analyze_lookup(id, inputs, config, fields, limits),
        PassoPreparato::Melt(config) => analyze_melt(id, inputs, config, fields, limits),
        PassoPreparato::Pivot(config) => analyze_pivot(id, inputs, config, fields, limits),
        PassoPreparato::Rename(config) => analyze_rename(id, inputs, config, fields, limits),
        PassoPreparato::ReorderColumns(config) => {
            analyze_reorder_columns(id, inputs, config, fields)
        }
        PassoPreparato::Replace(config) => analyze_replace(id, inputs, config, fields, limits),
        PassoPreparato::Sample(config) => analyze_sample(id, inputs, config, fields),
        PassoPreparato::Sort(config) => analyze_sort(id, inputs, config, fields, limits),
        PassoPreparato::SplitColumn(config) => {
            analyze_split_column(id, inputs, config, fields, limits)
        }
        PassoPreparato::Statistics(config) => analyze_statistics(id, inputs, config, fields),
        PassoPreparato::StringExtract(config) => {
            analyze_string_extract(id, inputs, config, fields, limits)
        }
        PassoPreparato::StringLength(config) => analyze_string_length(id, inputs, config, fields),
        PassoPreparato::StringPad(config) => analyze_string_pad(id, inputs, config, fields, limits),
        PassoPreparato::TableDiff(config) => analyze_table_diff(id, inputs, config, fields, limits),
        PassoPreparato::TextNormalize(config) => {
            analyze_text_normalize(id, inputs, config, fields, limits)
        }
        PassoPreparato::Transpose(config) => analyze_transpose(id, inputs, config, fields, limits),
        PassoPreparato::TypeCast(config) => analyze_type_cast(id, inputs, config, fields, limits),
        PassoPreparato::UuidGenerator(config) => analyze_uuid_generator(id, inputs, config, fields),
        PassoPreparato::WindowFunction(config) => {
            analyze_window_function(id, inputs, config, fields, limits)
        }
        PassoPreparato::MaskData(config) => analyze_mask_data(id, inputs, config, fields, limits),
        PassoPreparato::Md5Hash(config) => analyze_md5_hash(id, inputs, config, fields, limits),
        PassoPreparato::AntiJoin(config) | PassoPreparato::SemiJoin(config) => {
            analyze_membership_join(id, inputs, config, fields, limits)
        }
        PassoPreparato::AsOfJoin(config) => analyze_asof_join(id, inputs, config, fields, limits),
        PassoPreparato::AssertNotNull(config) => {
            analyze_assert_not_null(id, inputs, config, fields, limits)
        }
        PassoPreparato::AssertRange(config) => {
            analyze_assert_range(id, inputs, config, fields, limits)
        }
        PassoPreparato::AssertRegex(config) => {
            analyze_assert_regex(id, inputs, config, fields, limits)
        }
        PassoPreparato::AssertSchema(config) => {
            analyze_assert_schema(id, inputs, config, fields, limits)
        }
        PassoPreparato::AssertUnique(config) => {
            analyze_assert_unique(id, inputs, config, fields, limits)
        }
        PassoPreparato::Coalesce(config) => analyze_coalesce(id, inputs, config, fields, limits),
        PassoPreparato::DateAdd(config) => analyze_date_add(id, inputs, config, fields, limits),
        PassoPreparato::DateDiff(config) => analyze_date_diff(id, inputs, config, fields, limits),
        PassoPreparato::DateFormat(config) => {
            analyze_date_format(id, inputs, config, fields, limits)
        }
        PassoPreparato::Except(config) => {
            analyze_set_operation(id, inputs, config, fields, SetOp::Except)
        }
        PassoPreparato::Explode(config) => analyze_explode(id, inputs, config, fields, limits),
        PassoPreparato::Intersect(config) => {
            analyze_set_operation(id, inputs, config, fields, SetOp::Intersect)
        }
        PassoPreparato::RollingWindow(config) => {
            analyze_rolling_window(id, inputs, config, fields, limits)
        }
        PassoPreparato::Sha256Hash(config) => {
            analyze_sha256_hash(id, inputs, config, fields, limits)
        }
        PassoPreparato::TimezoneConvert(config) => {
            analyze_timezone_convert(id, inputs, config, fields, limits)
        }
        PassoPreparato::UnionDistinct(config) => {
            analyze_set_operation(id, inputs, config, fields, SetOp::UnionDistinct)
        }
        PassoPreparato::Unnest(config) => analyze_unnest(id, inputs, config, fields, limits),
        PassoPreparato::Expression(config) => {
            analyze_expression(id, inputs, config, fields, limits)
        }
        PassoPreparato::AssertCardinality(config) => {
            analyze_assert_cardinality(id, inputs, config, fields, limits)
        }
        PassoPreparato::AssertMetadata(config) => {
            analyze_assert_metadata(id, inputs, config, fields, limits)
        }
        PassoPreparato::AssertForeignKey(config) => {
            analyze_assert_foreign_key(id, inputs, config, fields, limits)
        }
        PassoPreparato::Reconcile(config) => analyze_reconcile(id, inputs, config, fields, limits),
        PassoPreparato::SelectColumns(config) => analyze_select_columns(id, inputs, config, fields),
        PassoPreparato::Limit(config) => analyze_limit(id, inputs, config, fields, limits),
        PassoPreparato::TopN(config) => analyze_top_n(id, inputs, config, fields, limits),
        PassoPreparato::StableFingerprint(config) => {
            analyze_stable_fingerprint(id, inputs, config, fields, limits)
        }
        PassoPreparato::AlignSchema(config) => {
            analyze_align_schema(id, inputs, config, fields, limits)
        }
        PassoPreparato::ConcatByName(config) => analyze_concat_by_name(id, inputs, config, fields),
        PassoPreparato::ValidateRules(config) => {
            analyze_validate_rules(id, inputs, config, fields, limits)
        }
        PassoPreparato::HmacSha256(config) => {
            analyze_hmac_sha256(id, inputs, config, fields, limits)
        }
        PassoPreparato::FuzzyJoin(config) => analyze_fuzzy_join(id, inputs, config, fields, limits),
    }?;
    let mut output = output;
    let descriptor = plenora_core::catalog::find_operation(id)
        .ok_or_else(|| PlenoraError::Unsupported("operazione senza catalogo".into()))?;
    output.schema = std::sync::Arc::new(
        plenora_core::contract::geometry_metadata_policy::schema_effect(
            &output.schema,
            &inputs
                .iter()
                .map(|input| input.schema.as_ref())
                .collect::<Vec<_>>(),
            plenora_core::contract::geometry_metadata_policy::operation_effect(descriptor),
        )?,
    );
    if plenora_core::contract::geometry_metadata_policy::operation_effect(descriptor)
        == plenora_core::contract::geometry_metadata_policy::Effect::Merge
    {
        plenora_core::contract::geometry_metadata_policy::merge_types(&mut output, inputs);
    }

    output.validate()?;
    fields.bind_contract(&output);
    Ok(output)
}

// ---------------------------------------------------------------------------
// Test
// ---------------------------------------------------------------------------

#[deny(clippy::disallowed_methods)]
#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use plenora_core::crs::{CrsKind, ResolvedCrs};
    use serde_json::json;

    use std::collections::HashMap;

    use plenora_core::arrow::schema::{DataType, Field, Schema, TimeUnit};
    use plenora_core::contract::{
        ContractCrs, ContractProperties, ContractProperty, DataContract, FieldAllocator, FieldId,
        GeometryColumnContract, NullPlacement, PropertyConfidence, PropertyScope, SortDirection,
        SortOrder,
    };
    use plenora_core::{PlenoraError, Result};
    use serde_json::Value;

    use super::analyze_table_contract;
    use crate::{
        aggregation, analysis, cleansing, columns, dates, expressions, filtering, formula,
        governance, joins, quality, reshape, security, setops, strings, utility, Limits,
    };

    fn projected_crs() -> ResolvedCrs {
        ResolvedCrs::from_resolved_parts(
            "EPSG:32632".to_owned(),
            serde_json::json!({"type": "ProjectedCRS", "name": "WGS 84 / UTM zone 32N"}),
            CrsKind::Projected,
            Some(1.0),
        )
    }

    fn base_fields() -> Vec<Field> {
        vec![
            Field::new("id", DataType::Int64, false),
            Field::new("name", DataType::Utf8, true),
            Field::new("value", DataType::Float64, true),
            Field::new("flag", DataType::Boolean, true),
            Field::new("d", DataType::Date32, true),
            Field::new("ts", DataType::Timestamp(TimeUnit::Millisecond, None), true),
            Field::new("dc", DataType::Decimal128(10, 2), true),
            Field::new("u", DataType::UInt64, true),
            Field::new(
                "lst",
                DataType::List(Arc::new(Field::new("item", DataType::Int64, true))),
                true,
            ),
            Field::new(
                "st",
                DataType::Struct(
                    vec![
                        Field::new("a", DataType::Int64, true),
                        Field::new("b", DataType::Utf8, true),
                    ]
                    .into(),
                ),
                true,
            ),
            Field::new("geom", DataType::Binary, true),
        ]
    }

    fn geometry(field_id: u32, name: &str, nullable: bool) -> GeometryColumnContract {
        GeometryColumnContract {
            field_id: FieldId(field_id),
            name: name.to_owned(),
            crs: ContractCrs::Resolved(projected_crs()),
            dimensions: plenora_core::contract::GeometryDimensions::Xy,
            encoding: None,
            nullable,
            types: GeometryColumnContract::undeclared_types(),
        }
    }

    /// Contratto con geometria attiva `geom` (FieldId(7)) e nessuna proprieta'.
    fn geo_contract() -> DataContract {
        DataContract::from_source(
            Arc::new(Schema::new(base_fields())),
            vec![geometry(7, "geom", true)],
            Some(FieldId(7)),
            ContractProperties::default(),
        )
        .unwrap()
    }

    /// Come `geo_contract`, con `sorted_by = Proven([FieldId(0)], Stream)` e
    /// `row_count = Proven(100, Dataset)`.
    fn proven_contract() -> DataContract {
        let mut contract = geo_contract();
        contract.field_ids.insert("id".into(), FieldId(0));
        contract
            .rebuild(
                Arc::new(Schema::new(base_fields())),
                contract.field_origins(),
                vec![geometry(7, "geom", true)],
                Some(FieldId(7)),
                ContractProperties {
                    sorted_by: Some(ContractProperty::new(
                        PropertyConfidence::Proven(SortOrder {
                            keys: vec![FieldId(0)],
                            direction: SortDirection::Ascending,
                            nulls: NullPlacement::Last,
                        }),
                        PropertyScope::Stream,
                    )),
                    row_count: Some(ContractProperty::new(
                        PropertyConfidence::Proven(100),
                        PropertyScope::Dataset,
                    )),
                },
                &mut FieldAllocator::default(),
            )
            .unwrap()
    }

    fn tabular_contract() -> DataContract {
        DataContract::tabular(Arc::new(Schema::new(base_fields())))
    }

    /// Contratto con un `Timestamp` in secondi: un'unita' diversa dai
    /// millisecondi, letta come le altre dal valore nativo.
    fn non_ms_contract() -> DataContract {
        DataContract::tabular(Arc::new(Schema::new(vec![Field::new(
            "tsec",
            DataType::Timestamp(TimeUnit::Second, None),
            true,
        )])))
    }

    /// Contratto right per le op binarie: chiave `rid` Int64, colonne
    /// condivise `name`/`value` e colonna propria `rname`.
    fn right_contract() -> DataContract {
        DataContract::tabular(Arc::new(Schema::new(vec![
            Field::new("rid", DataType::Int64, false),
            Field::new("name", DataType::Utf8, true),
            Field::new("value", DataType::Float64, true),
            Field::new("rname", DataType::Utf8, true),
        ])))
    }

    /// Coppia di contratti semplici per concat/setops (niente List/Struct).
    fn simple_pair() -> (DataContract, DataContract) {
        let make = |nullable: bool, rows: u64| {
            DataContract::from_source(
                Arc::new(Schema::new(vec![
                    Field::new("id", DataType::Int64, false),
                    Field::new("name", DataType::Utf8, nullable),
                ])),
                Vec::new(),
                None,
                ContractProperties {
                    sorted_by: None,
                    row_count: Some(ContractProperty::new(
                        PropertyConfidence::Proven(rows),
                        PropertyScope::Dataset,
                    )),
                },
            )
            .unwrap()
        };
        (make(false, 100), make(true, 50))
    }

    // Config posseduta per ergonomia dei test (json! inline).
    #[allow(clippy::needless_pass_by_value)]
    fn ok(op: &str, inputs: &[DataContract], config: Value) -> DataContract {
        let output = analyze_table_contract(
            op,
            inputs,
            &config,
            &mut FieldAllocator::default(),
            &crate::Limits::default(),
        )
        .unwrap_or_else(|error| panic!("{op} con config valida fallisce: {error}"));
        assert!(output
            .active_geometry
            .is_none_or(|id| output.geometries.iter().any(|g| g.field_id == id)));
        output
    }

    #[allow(clippy::needless_pass_by_value)]
    fn err(op: &str, inputs: &[DataContract], config: Value) -> PlenoraError {
        rifiuto(op, inputs, config, plenora_core::ErrorCategory::InvalidPlan)
    }

    #[allow(clippy::needless_pass_by_value)]
    fn rifiuto(
        op: &str,
        inputs: &[DataContract],
        config: Value,
        categoria: plenora_core::ErrorCategory,
    ) -> PlenoraError {
        assert_rifiuto!(
            analyze_table_contract(
                op,
                inputs,
                &config,
                &mut FieldAllocator::default(),
                &crate::Limits::default(),
            ),
            categoria,
            plenora_core::ErrorPhase::Validate
        )
    }

    /// `InvalidPlan` emesso dalla guardia che contiene `fragment`: una
    /// `InvalidPlan` di un'altra guardia (per esempio `typed` su un campo
    /// sconosciuto) non basta.
    fn assert_invalid_plan(error: &PlenoraError, fragment: &str) {
        assert!(
            matches!(error, PlenoraError::InvalidPlan(message) if message.contains(fragment)),
            "attesa InvalidPlan con {fragment:?}, ottenuto: {error}"
        );
    }

    fn assert_field(contract: &DataContract, name: &str, data_type: &DataType, nullable: bool) {
        let field = contract
            .schema
            .field_with_name(name)
            .unwrap_or_else(|_| panic!("colonna {name} assente dallo schema di output"));
        assert_eq!(field.data_type(), data_type, "tipo della colonna {name}");
        assert_eq!(field.is_nullable(), nullable, "nullability di {name}");
    }

    fn proven_sorted_keys(contract: &DataContract) -> &Vec<FieldId> {
        let property = contract
            .properties
            .sorted_by
            .as_ref()
            .expect("sorted_by assente");
        assert!(property.is_proven(), "sorted_by non Proven");
        assert_eq!(property.scope, PropertyScope::Stream);
        &property.confidence.proven_value().unwrap().keys
    }

    fn proven_rows(contract: &DataContract) -> u64 {
        let property = contract
            .properties
            .row_count
            .as_ref()
            .expect("row_count assente");
        *property
            .confidence
            .proven_value()
            .expect("row_count non Proven")
    }

    // -- Completezza del dispatch -------------------------------------------

    #[test]
    fn join_suffissi_seguono_origine_non_nome_finale() {
        for (op, config, left_names, right_names, expected) in [
            (
                "table.join",
                json!({"left_keys":["k"], "right_keys":["k"]}),
                vec!["k", "x", "x_L"],
                vec!["k", "z"],
                vec![("k", 0), ("x_L", 1), ("x_L_L", 2), ("z_R", 4)],
            ),
            (
                "table.fuzzy_join",
                json!({"left_key":"k", "right_key":"k", "metric":"levenshtein", "threshold":0.7, "blocking":"prefix", "how":"left"}),
                vec!["k", "x", "x_L"],
                vec!["k", "z"],
                vec![("k", 0), ("x_L", 1), ("x_L_L", 2), ("k_R", 3), ("z_R", 4)],
            ),
            (
                "table.cross_join",
                json!({}),
                vec!["x", "x_x"],
                vec!["x", "x_x"],
                vec![("x_x", 0), ("x_x_x", 1), ("x_y", 2), ("x_x_y", 3)],
            ),
        ] {
            let mut allocator = FieldAllocator::default();
            let inputs: Vec<_> = [left_names, right_names]
                .into_iter()
                .map(|names| {
                    let mut input = DataContract::tabular(Arc::new(Schema::new(
                        names
                            .iter()
                            .map(|n| Field::new(*n, DataType::Utf8, true))
                            .collect::<Vec<_>>(),
                    )));
                    for name in names {
                        input
                            .field_ids
                            .insert(name.into(), allocator.alloc().unwrap());
                    }
                    input
                })
                .collect();
            let output =
                analyze_table_contract(op, &inputs, &config, &mut allocator, &Limits::default())
                    .unwrap();
            for (name, id) in expected {
                assert_eq!(output.field_ids[name], FieldId(id), "{op}: {name}");
            }
        }
    }

    #[test]
    fn identita_preassegnate_non_collidono_con_un_altro_ingresso() {
        let mut allocator = FieldAllocator::default();
        assert_eq!(allocator.intern("id").unwrap(), FieldId(0));
        let left = DataContract::tabular(Arc::new(Schema::new(vec![Field::new(
            "id",
            DataType::Int64,
            false,
        )])));
        let right = DataContract::from_source(
            Arc::new(Schema::new(vec![Field::new(
                "geom",
                DataType::Binary,
                true,
            )])),
            vec![geometry(0, "geom", true)],
            Some(FieldId(0)),
            ContractProperties::default(),
        )
        .unwrap();
        let output = analyze_table_contract(
            "table.cross_join",
            &[left, right],
            &json!({}),
            &mut allocator,
            &Limits::default(),
        )
        .unwrap();
        assert_ne!(output.field_ids["id"], output.field_ids["geom"]);
        output.validate().unwrap();
    }

    #[test]
    fn rename_ciclico_con_geometria_preserva_ogni_riferimento() {
        let mut allocator = FieldAllocator::default();
        let sorted = analyze_table_contract(
            "table.sort",
            &[geo_contract()],
            &json!({"columns": ["id"]}),
            &mut allocator,
            &Limits::default(),
        )
        .unwrap();
        let original = sorted.field_ids.clone();
        let properties = sorted.properties.clone();
        let output = analyze_table_contract(
            "table.rename",
            &[sorted],
            &json!({"renames": [
            {"old_name": "id", "new_name": "geom"}, {"old_name": "geom", "new_name": "id"}]}),
            &mut allocator,
            &Limits::default(),
        )
        .unwrap();
        assert_eq!(output.field_ids["id"], original["geom"]);
        assert_eq!(output.field_ids["geom"], original["id"]);
        assert_eq!(output.properties, properties);
        output.validate().unwrap();
    }

    #[test]
    fn rename_verso_un_nome_rimosso_non_riusa_la_vecchia_identita() {
        let mut allocator = FieldAllocator::default();
        let input = DataContract::tabular(Arc::new(Schema::new(vec![
            Field::new("a", DataType::Int64, false),
            Field::new("b", DataType::Int64, false),
        ])));
        let sorted = analyze_table_contract(
            "table.sort",
            &[input],
            &json!({"columns": ["a"]}),
            &mut allocator,
            &Limits::default(),
        )
        .unwrap();
        let old = sorted.field_ids["a"];
        let b = sorted.field_ids["b"];
        let dropped = analyze_table_contract(
            "table.drop_columns",
            &[sorted],
            &json!({"columns": ["a"]}),
            &mut allocator,
            &Limits::default(),
        )
        .unwrap();
        let renamed = analyze_table_contract(
            "table.rename",
            &[dropped],
            &json!({"renames": [{"old_name": "b", "new_name": "a"}]}),
            &mut allocator,
            &Limits::default(),
        )
        .unwrap();
        assert_eq!(renamed.field_ids["a"], b);
        assert_ne!(renamed.field_ids["a"], old);
        assert_eq!(allocator.intern("a").unwrap(), b);
    }

    #[test]
    fn rename_assente_concorda_con_kernel_e_preserva_sorted_by() {
        use plenora_core::arrow::array::Int64Array;
        use plenora_core::arrow::RecordBatch;
        let batch = RecordBatch::try_new(
            Arc::new(Schema::new(vec![Field::new("id", DataType::Int64, false)])),
            vec![Arc::new(Int64Array::from(vec![1, 2]))],
        )
        .unwrap();
        for stale in [false, true] {
            let mut allocator = FieldAllocator::default();
            if stale {
                allocator.intern("assente").unwrap();
            }
            let input = DataContract::tabular(batch.schema());
            let sorted = analyze_table_contract(
                "table.sort",
                &[input],
                &json!({"columns": ["id"]}),
                &mut allocator,
                &Limits::default(),
            )
            .unwrap();
            let id = allocator.intern("id").unwrap();
            let config = json!({"renames": [{"old_name": "assente", "new_name": "id"}]});
            let output = analyze_table_contract(
                "table.rename",
                std::slice::from_ref(&sorted),
                &config,
                &mut allocator,
                &Limits::default(),
            )
            .unwrap();
            let actual =
                crate::columns::rename(&batch, &serde_json::from_value(config).unwrap()).unwrap();
            assert_eq!(actual, batch);
            assert_eq!(output.schema, actual.schema());
            assert_eq!(output.properties, sorted.properties);
            assert_eq!(allocator.intern("id").unwrap(), id);
            output.validate().unwrap();
        }
    }

    #[test]
    fn passthrough_preserves_geometry_dimensions_and_encoding() {
        use plenora_core::contract::{GeometryDimensions, GeometryEncoding};

        // Le op tabellari sono passthrough byte-preserving — la
        // dimensionalita' (anche `Unknown`) e l'encoding del contratto
        // di input attraversano invariati filtri e rinomine; MAI un xy
        // silenzioso.
        for dimensions in [
            GeometryDimensions::Xyz,
            GeometryDimensions::Xyzm,
            GeometryDimensions::Unknown,
        ] {
            let mut contract = geo_contract();
            contract.geometries[0].dimensions = dimensions;
            contract.geometries[0].encoding = Some(GeometryEncoding::Ewkb);

            let filtered = ok(
                "table.filter",
                &[contract.clone()],
                json!({"column": "id", "operator": ">", "value": 0}),
            );
            let geometry = filtered
                .active_geometry_column()
                .expect("geometria preservata da filter");
            assert_eq!(geometry.dimensions, dimensions, "filter: dimensions");
            assert_eq!(
                geometry.encoding,
                Some(GeometryEncoding::Ewkb),
                "filter: encoding"
            );

            let renamed = ok(
                "table.rename",
                &[contract],
                json!({"renames": [{"old_name": "geom", "new_name": "geometry"}]}),
            );
            let geometry = renamed
                .active_geometry_column()
                .expect("geometria preservata da rename");
            assert_eq!(geometry.name, "geometry");
            assert_eq!(geometry.dimensions, dimensions, "rename: dimensions");
            assert_eq!(
                geometry.encoding,
                Some(GeometryEncoding::Ewkb),
                "rename: encoding"
            );
        }
    }

    #[test]
    fn unknown_and_geo_ops_are_unsupported() {
        let inputs = vec![tabular_contract()];
        assert!(matches!(
            analyze_table_contract(
                "table.nonexistent",
                &inputs,
                &json!({}),
                &mut FieldAllocator::default(),
                &crate::Limits::default()
            ),
            Err(PlenoraError::Unsupported(_))
        ));
        assert!(matches!(
            analyze_table_contract(
                "geo.buffer",
                &inputs,
                &json!({}),
                &mut FieldAllocator::default(),
                &crate::Limits::default()
            ),
            Err(PlenoraError::Unsupported(_))
        ));
    }

    #[test]
    fn arity_is_enforced() {
        let one = vec![tabular_contract()];
        let three = [tabular_contract(), tabular_contract(), tabular_contract()];
        assert_invalid_plan(&err("table.join", &one, json!({})), "attesi 2 input");
        assert_invalid_plan(
            &err("table.filter", &three[..2], json!({})),
            "atteso 1 input",
        );
        assert_invalid_plan(
            &err("table.concat", &one, json!({})),
            "attesi almeno 2 input",
        );
        // concat N-aria: 3 input ammessi.
        let (a, b) = simple_pair();
        let (_, c) = simple_pair();
        let output = analyze_table_contract(
            "table.concat",
            &[a, b, c],
            &json!({}),
            &mut FieldAllocator::default(),
            &crate::Limits::default(),
        )
        .expect("concat ternario");
        assert_eq!(
            output
                .schema
                .fields()
                .iter()
                .map(|f| (f.name().as_str(), f.data_type(), f.is_nullable()))
                .collect::<Vec<_>>(),
            vec![
                ("id", &DataType::Int64, false),
                ("name", &DataType::Utf8, true)
            ]
        );
        assert_eq!(proven_rows(&output), 200);
        assert!(output.geometries.is_empty());
        assert_eq!(output.active_geometry, None);
        assert_eq!(output.properties.sorted_by, None);
    }

    // -- utility / strings / security / dates --------------------------------

    #[test]
    fn add_row_number_appends_int64_and_preserves_row_count() {
        let output = ok("table.add_row_number", &[proven_contract()], json!({}));
        assert_field(&output, "row_number", &DataType::Int64, false);
        assert_eq!(output.geometries.len(), 1);
        assert_eq!(proven_rows(&output), 100);
        assert!(output.properties.sorted_by.is_some());
        assert_invalid_plan(
            &err(
                "table.add_row_number",
                &[tabular_contract()],
                json!({"order_column": "id"}),
            ),
            "order_column non supportato",
        );
    }

    #[test]
    fn date_extract_appends_one_int64_per_part() {
        let output = ok(
            "table.date_extract",
            &[tabular_contract()],
            json!({"column": "name", "parts": ["year", "week"]}),
        );
        assert_field(&output, "name_year", &DataType::Int64, true);
        assert_field(&output, "name_week", &DataType::Int64, true);
        assert!(err(
            "table.date_extract",
            &[tabular_contract()],
            json!({"column": "missing"})
        )
        .to_string()
        .contains("missing"));
    }

    #[test]
    fn uuid_generator_appends_non_nullable_utf8() {
        let output = ok("table.uuid_generator", &[tabular_contract()], json!({}));
        assert_field(&output, "uuid", &DataType::Utf8, false);
        assert!(err(
            "table.uuid_generator",
            &[tabular_contract()],
            json!({"output_column": " "})
        )
        .to_string()
        .contains("nome"));
    }

    #[test]
    fn string_ops_validate_utf8_and_produce_expected_types() {
        let padded = ok(
            "table.string_pad",
            &[tabular_contract()],
            json!({"column": "name"}),
        );
        assert_field(&padded, "name", &DataType::Utf8, true);
        assert!(err(
            "table.string_pad",
            &[tabular_contract()],
            json!({"column": "value"})
        )
        .to_string()
        .contains("Utf8"));
        assert!(err(
            "table.string_pad",
            &[tabular_contract()],
            json!({"column": "name", "fill_char": "ab"})
        )
        .to_string()
        .contains("fill_char"));

        let length = ok(
            "table.string_length",
            &[tabular_contract()],
            json!({"column": "name"}),
        );
        assert_field(&length, "name_length", &DataType::Int64, true);
        assert!(err(
            "table.string_length",
            &[tabular_contract()],
            json!({"column": "flag"})
        )
        .to_string()
        .contains("Utf8"));

        let extracted = ok(
            "table.string_extract",
            &[tabular_contract()],
            json!({"column": "name", "pattern": "(?P<year>\\d{4})-(?P<month>\\d{2})"}),
        );
        assert_field(&extracted, "year", &DataType::Utf8, true);
        assert_field(&extracted, "month", &DataType::Utf8, true);
        let plain = ok(
            "table.string_extract",
            &[tabular_contract()],
            json!({"column": "name", "pattern": "\\d+"}),
        );
        assert_field(&plain, "name_extracted", &DataType::Utf8, true);
        assert!(err(
            "table.string_extract",
            &[tabular_contract()],
            json!({"column": "name", "pattern": "("})
        )
        .to_string()
        .contains("regex"));

        let normalized = ok(
            "table.text_normalize",
            &[tabular_contract()],
            json!({"columns": ["name"]}),
        );
        assert_field(&normalized, "name", &DataType::Utf8, true);
        assert!(err(
            "table.text_normalize",
            &[tabular_contract()],
            json!({"columns": []})
        )
        .to_string()
        .contains("columns"));
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "Assenza della colonna name_masked nello schema di successo con overwrite; non è un rifiuto del kernel. La colonna name è verificata per tipo e nullabilità."
    )]
    fn hash_and_mask_ops_append_utf8() {
        let md5 = ok(
            "table.md5_hash",
            &[tabular_contract()],
            json!({"columns": ["name"]}),
        );
        assert_field(&md5, "md5_hash", &DataType::Utf8, false);
        assert!(err(
            "table.md5_hash",
            &[tabular_contract()],
            json!({"columns": []})
        )
        .to_string()
        .contains("columns"));

        let sha = ok(
            "table.sha256_hash",
            &[tabular_contract()],
            json!({"columns": ["name"]}),
        );
        assert_field(&sha, "sha256_hash", &DataType::Utf8, false);
        assert!(err(
            "table.sha256_hash",
            &[tabular_contract()],
            json!({"columns": ["missing"]})
        )
        .to_string()
        .contains("missing"));

        let masked = ok(
            "table.mask_data",
            &[tabular_contract()],
            json!({"maskings": [{"column": "name"}]}),
        );
        assert_field(&masked, "name_masked", &DataType::Utf8, true);
        let overwritten = ok(
            "table.mask_data",
            &[tabular_contract()],
            json!({"maskings": [{"column": "name"}], "overwrite": true}),
        );
        assert!(overwritten.schema.field_with_name("name_masked").is_err());
        assert_field(&overwritten, "name", &DataType::Utf8, true);
        assert!(err(
            "table.mask_data",
            &[tabular_contract()],
            json!({"maskings": []})
        )
        .to_string()
        .contains("maskings"));
    }

    #[test]
    // Batteria di contratti sequenziale: la lunghezza e' nel numero di casi.
    #[allow(clippy::too_many_lines)]
    fn v1_1_extensions_analyze_contracts() {
        // select_columns: proiezione nell'ordine dato, geometria propagata se
        // selezionata inalterata.
        let output = ok(
            "table.select_columns",
            &[geo_contract()],
            json!({"columns": ["id", "geom"]}),
        );
        assert_eq!(output.schema.fields().len(), 2);
        assert_eq!(output.schema.field(0).name(), "id");
        assert_eq!(output.schema.field(1).name(), "geom");
        assert_eq!(output.geometries.len(), 1);
        assert_eq!(output.active_geometry, Some(FieldId(7)));
        // Geometria non selezionata: contratto tabellare.
        let output = ok(
            "table.select_columns",
            &[geo_contract()],
            json!({"columns": ["name", "id"]}),
        );
        assert!(output.geometries.is_empty());
        assert!(output.active_geometry.is_none());
        // Una colonna rimossa puo' essere chiave: sorted_by eliminato,
        // row_count invariato (1:1 sulle righe).
        let output = ok(
            "table.select_columns",
            &[proven_contract()],
            json!({"columns": ["id"]}),
        );
        assert!(output.properties.sorted_by.is_none());
        assert_eq!(proven_rows(&output), 100);
        assert!(err(
            "table.select_columns",
            &[tabular_contract()],
            json!({"columns": []})
        )
        .to_string()
        .contains("columns"));
        assert!(err(
            "table.select_columns",
            &[tabular_contract()],
            json!({"columns": ["missing"]})
        )
        .to_string()
        .contains("missing"));
        assert!(err(
            "table.select_columns",
            &[tabular_contract()],
            json!({"columns": ["id", "id"]})
        )
        .to_string()
        .contains("ripetuta"));

        // limit: schema invariato, ordine preservato, row_count non esatto.
        let output = ok("table.limit", &[proven_contract()], json!({"n": 10}));
        assert_eq!(output.schema.fields().len(), base_fields().len());
        assert!(output.properties.sorted_by.is_some());
        assert!(output.properties.row_count.is_none());
        assert!(err("table.limit", &[tabular_contract()], json!({}))
            .to_string()
            .contains("config"));

        // top_n: sorted_by Proven sulle chiavi, row_count = min(n, righe).
        let output = ok(
            "table.top_n",
            &[proven_contract()],
            json!({"columns": ["value"], "n": 10}),
        );
        assert_eq!(proven_sorted_keys(&output).len(), 1);
        assert_eq!(proven_rows(&output), 10);
        let output = ok(
            "table.top_n",
            &[proven_contract()],
            json!({"columns": ["value"], "n": 10_000}),
        );
        assert_eq!(proven_rows(&output), 100);
        assert!(err(
            "table.top_n",
            &[tabular_contract()],
            json!({"columns": [], "n": 1})
        )
        .to_string()
        .contains("columns"));
        assert!(err(
            "table.top_n",
            &[tabular_contract()],
            json!({"columns": ["missing"], "n": 1})
        )
        .to_string()
        .contains("missing"));

        // stable_fingerprint: append Utf8 non nullable; colonne validate.
        let output = ok(
            "table.stable_fingerprint",
            &[tabular_contract()],
            json!({"columns": ["id", "name"]}),
        );
        assert_field(&output, "fingerprint", &DataType::Utf8, false);
        assert!(err(
            "table.stable_fingerprint",
            &[tabular_contract()],
            json!({"columns": ["lst"]})
        )
        .to_string()
        .contains("scalare"));
        assert!(err(
            "table.stable_fingerprint",
            &[tabular_contract()],
            json!({"columns": ["id", "id"]})
        )
        .to_string()
        .contains("ripetuta"));
        // Default (tutte le colonne): lo schema di test contiene List/Struct,
        // non leggibili via profilo scalare -> fail-closed in validazione.
        assert!(
            err("table.stable_fingerprint", &[tabular_contract()], json!({}))
                .to_string()
                .contains("scalare")
        );
    }

    #[test]
    // Molte fixture in sequenza lineare: lunghezza intrinseca ai casi coperti.
    #[allow(clippy::too_many_lines)]
    fn v1_2_extensions_analyze_contracts() {
        // align_schema: riordino/proiezione + colonna aggiunta di null (o
        // default non nullable); mismatch di tipo -> errore (mai cast).
        let output = ok(
            "table.align_schema",
            &[proven_contract()],
            json!({"columns": [
                {"name": "name", "type": "Utf8"},
                {"name": "id", "type": "Int64"},
                {"name": "note", "type": "Utf8"},
                {"name": "score", "type": "Float64", "default": 0}
            ]}),
        );
        let names: Vec<_> = output
            .schema
            .fields()
            .iter()
            .map(|field| field.name().as_str())
            .collect();
        assert_eq!(names, ["name", "id", "note", "score"]);
        assert_field(&output, "note", &DataType::Utf8, true);
        assert_field(&output, "score", &DataType::Float64, false);
        // Colonne rimosse/aggiunte: sorted_by eliminato, row_count invariato.
        assert!(output.properties.sorted_by.is_none());
        assert_eq!(proven_rows(&output), 100);
        // Permutazione pura con keep_extra: sorted_by preservato.
        let output = ok(
            "table.align_schema",
            &[proven_contract()],
            json!({"columns": [
                {"name": "name", "type": "Utf8"},
                {"name": "id", "type": "Int64"}
            ], "keep_extra": true}),
        );
        assert!(output.properties.sorted_by.is_some());
        // Geometria dichiarata col tipo giusto (Binary) e' propagata.
        let output = ok(
            "table.align_schema",
            &[geo_contract()],
            json!({"columns": [{"name": "geom", "type": "Binary"}, {"name": "id", "type": "Int64"}]}),
        );
        assert_eq!(output.geometries.len(), 1);
        assert_eq!(output.active_geometry, Some(FieldId(7)));
        // Errori: tipo diverso, default non convertibile, duplicati, vuoto.
        assert!(err(
            "table.align_schema",
            &[tabular_contract()],
            json!({"columns": [{"name": "id", "type": "Utf8"}]})
        )
        .to_string()
        .contains("cast implicito"));
        assert!(err(
            "table.align_schema",
            &[tabular_contract()],
            json!({"columns": [{"name": "x", "type": "Int64", "default": "abc"}]})
        )
        .to_string()
        .contains("default"));
        assert!(err(
            "table.align_schema",
            &[tabular_contract()],
            json!({"columns": [{"name": "id", "type": "Int64"}, {"name": "id", "type": "Int64"}]})
        )
        .to_string()
        .contains("ripetuta"));
        assert!(err(
            "table.align_schema",
            &[tabular_contract()],
            json!({"columns": []})
        )
        .to_string()
        .contains("columns"));

        // concat_by_name: unione per nome su schemi diversi.
        let (a, b) = simple_pair();
        let third = DataContract::from_source(
            Arc::new(Schema::new(vec![
                Field::new("name", DataType::Utf8, true),
                Field::new("extra", DataType::Int64, false),
            ])),
            Vec::new(),
            None,
            ContractProperties {
                sorted_by: None,
                row_count: Some(ContractProperty::new(
                    PropertyConfidence::Proven(25),
                    PropertyScope::Dataset,
                )),
            },
        )
        .unwrap();
        let output = ok("table.concat_by_name", &[a, b, third], json!({}));
        let names: Vec<_> = output
            .schema
            .fields()
            .iter()
            .map(|field| field.name().as_str())
            .collect();
        assert_eq!(names, ["id", "name", "extra"]);
        // id manca nel terzo input -> nullable; row_count = somma esatta.
        assert_field(&output, "id", &DataType::Int64, true);
        assert_eq!(proven_rows(&output), 175);
        // Tipi incompatibili per nome: errore.
        let incompatible = DataContract::tabular(Arc::new(Schema::new(vec![Field::new(
            "id",
            DataType::Utf8,
            true,
        )])));
        let (a, b) = simple_pair();
        assert!(
            err("table.concat_by_name", &[a, incompatible, b], json!({}))
                .to_string()
                .contains("incompatibili")
        );
        // Strict: schemi permutati -> errore.
        let permuted = DataContract::tabular(Arc::new(Schema::new(vec![
            Field::new("name", DataType::Utf8, true),
            Field::new("id", DataType::Int64, false),
        ])));
        let (a, _) = simple_pair();
        assert!(err(
            "table.concat_by_name",
            &[a, permuted],
            json!({"strict": true})
        )
        .to_string()
        .contains("schemi"));

        // validate_rules annotate: tre colonne non nullable, row_count 1:1.
        let output = ok(
            "table.validate_rules",
            &[proven_contract()],
            json!({"rules": [
                {"name": "r1", "operator": "gt", "column": "value", "value": 0},
                {"name": "r2", "operator": "regex", "column": "name", "value": "^[a-z]+$", "severity": "warning"}
            ]}),
        );
        assert_field(&output, "_valid", &DataType::Boolean, false);
        assert_field(&output, "_errors", &DataType::Utf8, false);
        assert_field(&output, "_warnings", &DataType::Utf8, false);
        assert_eq!(proven_rows(&output), 100);
        // Summary: dataset nuovo (name, errors, warnings).
        let output = ok(
            "table.validate_rules",
            &[tabular_contract()],
            json!({"output_mode": "summary", "rules": [
                {"name": "r1", "operator": "isnull", "column": "name"}
            ]}),
        );
        assert_eq!(output.schema.fields().len(), 3);
        assert_field(&output, "name", &DataType::Utf8, false);
        assert_field(&output, "errors", &DataType::Int64, false);
        assert!(output.geometries.is_empty());
        // Errori di validazione: regex invalida, ordinato su Utf8, regex su
        // numerica, value mancante/non ammesso, regola duplicata.
        assert!(err(
            "table.validate_rules",
            &[tabular_contract()],
            json!({"rules": [{"name": "r", "operator": "regex", "column": "name", "value": "("}]})
        )
        .to_string()
        .contains("regex"));
        assert!(err(
            "table.validate_rules",
            &[tabular_contract()],
            json!({"rules": [{"name": "r", "operator": "gt", "column": "name", "value": 1}]})
        )
        .to_string()
        .contains("numerica"));
        assert!(err(
            "table.validate_rules",
            &[tabular_contract()],
            json!({"rules": [{"name": "r", "operator": "regex", "column": "id", "value": "1"}]})
        )
        .to_string()
        .contains("Utf8"));
        assert!(err(
            "table.validate_rules",
            &[tabular_contract()],
            json!({"rules": [{"name": "r", "operator": "eq", "column": "id"}]})
        )
        .to_string()
        .contains("value"));
        assert!(err(
            "table.validate_rules",
            &[tabular_contract()],
            json!({"rules": [{"name": "r", "operator": "isnull", "column": "id", "value": 1}]})
        )
        .to_string()
        .contains("value"));
        assert!(err(
            "table.validate_rules",
            &[tabular_contract()],
            json!({"rules": [
                {"name": "r", "operator": "isnull", "column": "id"},
                {"name": "r", "operator": "notnull", "column": "id"}
            ]})
        )
        .to_string()
        .contains("ripetuta"));
        assert!(err(
            "table.validate_rules",
            &[tabular_contract()],
            json!({"rules": []})
        )
        .to_string()
        .contains("rules"));

        // hmac_sha256: append Utf8; nullable solo con null_policy "null".
        let output = ok(
            "table.hmac_sha256",
            &[tabular_contract()],
            json!({"columns": ["id", "name"], "key_env": "PLENORA_HMAC"}),
        );
        assert_field(&output, "hmac", &DataType::Utf8, false);
        let output = ok(
            "table.hmac_sha256",
            &[tabular_contract()],
            json!({"columns": ["id"], "key_env": "PLENORA_HMAC", "null_policy": "null"}),
        );
        assert_field(&output, "hmac", &DataType::Utf8, true);
        assert!(err(
            "table.hmac_sha256",
            &[tabular_contract()],
            json!({"columns": [], "key_env": "K"})
        )
        .to_string()
        .contains("columns"));
        assert!(err(
            "table.hmac_sha256",
            &[tabular_contract()],
            json!({"columns": ["id"], "key_env": " "})
        )
        .to_string()
        .contains("key_env"));
        assert!(err(
            "table.hmac_sha256",
            &[tabular_contract()],
            json!({"columns": ["lst"], "key_env": "K"})
        )
        .to_string()
        .contains("scalare"));
        assert!(err(
            "table.hmac_sha256",
            &[tabular_contract()],
            json!({"columns": ["id", "id"], "key_env": "K"})
        )
        .to_string()
        .contains("ripetuta"));
    }

    #[test]
    fn v1_3_extensions_analyze_contracts() {
        // fuzzy_join: naming Manipola con chiave destra INCLUSA (_R) e score
        // Float64 in coda (non nullable in inner); proprieta' declassate.
        let inputs = [proven_contract(), right_contract()];
        let output = ok(
            "table.fuzzy_join",
            &inputs,
            json!({"left_key": "name", "right_key": "rname", "metric": "jaro_winkler", "threshold": 0.9, "blocking": "prefix"}),
        );
        let names: Vec<_> = output
            .schema
            .fields()
            .iter()
            .map(|field| field.name().as_str())
            .collect();
        assert_eq!(names.last(), Some(&"score"), "score in coda: {names:?}");
        assert!(
            names.contains(&"rname_R"),
            "chiave destra inclusa: {names:?}"
        );
        assert!(
            names.contains(&"name"),
            "chiave sinistra conserva il nome: {names:?}"
        );
        assert_field(&output, "score", &DataType::Float64, false);
        assert!(output.properties.sorted_by.is_none());
        assert!(output.properties.row_count.is_none());
        // how=left: score nullable; nome personalizzato.
        let output = ok(
            "table.fuzzy_join",
            &[tabular_contract(), right_contract()],
            json!({"left_key": "name", "right_key": "rname", "metric": "levenshtein", "threshold": 0.5, "blocking": "soundex", "how": "left", "score_column": "similarity"}),
        );
        assert_field(&output, "similarity", &DataType::Float64, true);
        // Soglia validata in analisi: 0 escluso, oltre 1 e NaN rifiutati.
        for bad in [json!(0.0), json!(-0.1), json!(1.5), json!(null)] {
            let mut config = json!({"left_key": "name", "right_key": "rname", "metric": "jaccard", "threshold": 0.5, "blocking": "none"});
            config["threshold"] = bad;
            assert!(err(
                "table.fuzzy_join",
                &[tabular_contract(), right_contract()],
                config
            )
            .to_string()
            .contains("fuzzy_join"));
        }
        // Chiavi mancanti o non Utf8, blocking_param fuori posto, collisione score.
        assert!(err("table.fuzzy_join", &[tabular_contract(), right_contract()], json!({"left_key": "missing", "right_key": "rname", "metric": "jaccard", "threshold": 0.5, "blocking": "prefix"})).to_string().contains("missing"));
        assert!(err("table.fuzzy_join", &[tabular_contract(), right_contract()], json!({"left_key": "id", "right_key": "rname", "metric": "jaccard", "threshold": 0.5, "blocking": "prefix"})).to_string().contains("Utf8"));
        assert!(err("table.fuzzy_join", &[tabular_contract(), right_contract()], json!({"left_key": "name", "right_key": "rname", "metric": "jaccard", "threshold": 0.5, "blocking": "soundex", "blocking_param": 3})).to_string().contains("blocking_param"));
        // Collisione score: l'unica possibile e' una chiave sinistra chiamata
        // come la colonna score (la chiave conserva il nome, le altre colonne
        // prendono suffisso _L/_R).
        let key_named_score = DataContract::tabular(Arc::new(Schema::new(vec![Field::new(
            "score",
            DataType::Utf8,
            true,
        )])));
        assert!(err("table.fuzzy_join", &[key_named_score, right_contract()], json!({"left_key": "score", "right_key": "rname", "metric": "jaccard", "threshold": 0.5, "blocking": "prefix"})).to_string().contains("collisione"));
    }

    #[test]
    fn date_ops_produce_expected_types() {
        let formatted = ok(
            "table.date_format",
            &[tabular_contract()],
            json!({"column": "name", "input_format": "%Y-%m-%d", "output_column": "df"}),
        );
        assert_field(&formatted, "df", &DataType::Utf8, true);

        let added = ok(
            "table.date_add",
            &[tabular_contract()],
            json!({"column": "name", "input_format": "%Y-%m-%d", "amount": 3, "unit": "days", "output_column": "da"}),
        );
        assert_field(&added, "da", &DataType::Utf8, true);
        assert!(err(
            "table.date_add",
            &[tabular_contract()],
            json!({"column": "name", "input_format": "%Y", "amount": 1, "output_column": "da"})
        )
        .to_string()
        .contains("unit"));

        let diffed = ok(
            "table.date_diff",
            &[tabular_contract()],
            json!({"start_column": "name", "end_column": "name", "input_format": "%Y", "unit": "days", "output_column": "dd"}),
        );
        assert_field(&diffed, "dd", &DataType::Float64, true);

        let converted = ok(
            "table.timezone_convert",
            &[tabular_contract()],
            json!({"column": "name", "input_format": "%Y", "source_timezone": "UTC", "target_timezone": "Europe/Rome", "output_column": "tc"}),
        );
        assert_field(&converted, "tc", &DataType::Utf8, true);
        assert!(err(
            "table.timezone_convert",
            &[tabular_contract()],
            json!({"column": "name", "input_format": "%Y", "source_timezone": "UTC", "target_timezone": "Marte/Olympus", "output_column": "tc"})
        )
        .to_string()
        .contains("timezone"));
    }

    // -- filtering / analysis -------------------------------------------------

    #[test]
    fn filter_preserves_schema_and_sorted_by_but_not_row_count() {
        let output = ok(
            "table.filter",
            &[proven_contract()],
            json!({"column": "value", "operator": ">", "value": 3}),
        );
        assert_eq!(output.schema.fields().len(), base_fields().len());
        assert_eq!(output.geometries.len(), 1, "filter preserva la geometria");
        assert_eq!(proven_sorted_keys(&output), &[FieldId(0)]);
        assert!(output.properties.row_count.is_none());
        assert!(err(
            "table.filter",
            &[tabular_contract()],
            json!({"column": "value", "operator": ">", "value": "abc"})
        )
        .to_string()
        .contains("numeric"));
        assert!(err(
            "table.filter",
            &[tabular_contract()],
            json!({"column": "missing", "operator": "==", "value": 1})
        )
        .to_string()
        .contains("missing"));
    }

    #[test]
    fn conditional_type_comes_from_config_literals() {
        let numeric = ok(
            "table.conditional",
            &[tabular_contract()],
            json!({"column": "value", "conditions": [{"operator": ">", "value": 3, "result": 1}], "default_value": 0}),
        );
        assert_field(&numeric, "result", &DataType::Float64, true);
        let textual = ok(
            "table.conditional",
            &[tabular_contract()],
            json!({"column": "value", "conditions": [{"operator": ">", "value": 3, "result": "high"}], "default_value": "low"}),
        );
        assert_field(&textual, "result", &DataType::Utf8, false);
        assert!(err(
            "table.conditional",
            &[tabular_contract()],
            json!({"column": "missing", "conditions": []})
        )
        .to_string()
        .contains("missing"));
    }

    #[test]
    fn lookup_bin_statistics_sample_behave_as_kernels() {
        let lookup = ok(
            "table.lookup",
            &[tabular_contract()],
            json!({"column": "name", "mapping": {"a": "A"}}),
        );
        assert_field(&lookup, "name", &DataType::Utf8, true);
        assert!(err(
            "table.lookup",
            &[tabular_contract()],
            json!({"column": "missing", "mapping": {}})
        )
        .to_string()
        .contains("missing"));

        let binned = ok(
            "table.bin",
            &[tabular_contract()],
            json!({"column": "value", "bins": 5}),
        );
        assert_field(&binned, "value_bin", &DataType::Utf8, true);
        assert!(err(
            "table.bin",
            &[tabular_contract()],
            json!({"column": "value", "bins": 1})
        )
        .to_string()
        .contains("2..=100"));
        assert!(err(
            "table.bin",
            &[tabular_contract()],
            json!({"column": "value", "bins": [0.0, 10.0, 5.0]})
        )
        .to_string()
        .contains("crescenti"));

        let stats = ok(
            "table.statistics",
            &[tabular_contract()],
            json!({"column": "value"}),
        );
        for name in [
            "value_count",
            "value_min",
            "value_max",
            "value_mean",
            "value_median",
            "value_std",
        ] {
            assert_field(&stats, name, &DataType::Float64, true);
        }
        assert!(err(
            "table.statistics",
            &[tabular_contract()],
            json!({"column": "flag"})
        )
        .to_string()
        .contains("numero"));

        let sampled = ok("table.sample", &[proven_contract()], json!({"n": 10}));
        assert_eq!(sampled.schema.fields().len(), base_fields().len());
        assert_eq!(
            proven_rows(&sampled),
            10,
            "sample senza stratify: min(n, righe)"
        );
        assert!(
            sampled.properties.sorted_by.is_none(),
            "sample mescola le righe"
        );
        assert!(err(
            "table.sample",
            &[tabular_contract()],
            json!({"fraction": 1.5})
        )
        .to_string()
        .contains("fraction"));
    }

    #[test]
    fn flatten_json_requires_explicit_output_columns() {
        let output = ok(
            "table.flatten_json",
            &[tabular_contract()],
            json!({"column": "name", "output_columns": ["name_a", "name_b"]}),
        );
        assert_field(&output, "name_a", &DataType::Utf8, true);
        assert_field(&output, "name_b", &DataType::Utf8, true);
        assert!(matches!(
            rifiuto(
                "table.flatten_json",
                &[tabular_contract()],
                json!({"column": "name"}),
                plenora_core::ErrorCategory::Unsupported
            ),
            PlenoraError::Unsupported(_)
        ));
        assert!(err(
            "table.flatten_json",
            &[tabular_contract()],
            json!({"column": "name", "output_columns": ["other"]})
        )
        .to_string()
        .contains("prefix"));
    }

    // -- aggregation ----------------------------------------------------------

    /// Una colonna `o` di due righe non nulle per ciascun tipo Arrow
    /// candidato, accanto a `v` (Float64) e `s` (Utf8).
    fn batch_per_tipo() -> Vec<(String, plenora_core::arrow::array::RecordBatch)> {
        use plenora_core::arrow::array::types::{Int32Type, Int64Type, Int8Type};
        use plenora_core::arrow::array::{
            ArrayRef, BinaryArray, BooleanArray, Date32Array, Date64Array, Decimal128Array,
            DictionaryArray, Float32Array, Float64Array, Int16Array, Int32Array, Int64Array,
            Int8Array, LargeBinaryArray, LargeStringArray, ListArray, NullArray, RecordBatch,
            StringArray, StringViewArray, StructArray, TimestampMicrosecondArray,
            TimestampMillisecondArray, TimestampNanosecondArray, TimestampSecondArray, UInt16Array,
            UInt32Array, UInt64Array, UInt8Array,
        };

        let colonne: Vec<ArrayRef> = vec![
            Arc::new(Int8Array::from(vec![2_i8, 1])),
            Arc::new(Int16Array::from(vec![2_i16, 1])),
            Arc::new(Int32Array::from(vec![2_i32, 1])),
            Arc::new(Int64Array::from(vec![2_i64, 1])),
            Arc::new(UInt8Array::from(vec![2_u8, 1])),
            Arc::new(UInt16Array::from(vec![2_u16, 1])),
            Arc::new(UInt32Array::from(vec![2_u32, 1])),
            Arc::new(UInt64Array::from(vec![2_u64, 1])),
            Arc::new(Float32Array::from(vec![2.0_f32, 1.0])),
            Arc::new(Float64Array::from(vec![2.0_f64, 1.0])),
            Arc::new(StringArray::from(vec!["b", "a"])),
            Arc::new(LargeStringArray::from(vec!["b", "a"])),
            Arc::new(StringViewArray::from(vec!["b", "a"])),
            Arc::new(BinaryArray::from(vec![b"b".as_slice(), b"a".as_slice()])),
            Arc::new(LargeBinaryArray::from(vec![
                b"b".as_slice(),
                b"a".as_slice(),
            ])),
            Arc::new(BooleanArray::from(vec![true, false])),
            Arc::new(Date32Array::from(vec![2_i32, 1])),
            // Allineati al giorno: un `Date64` con un'ora nascosta e' un
            // valore non valido, rifiutato riga per riga dal profilo
            // testuale (`scalar_as_string`), non un tipo da rifiutare.
            Arc::new(Date64Array::from(vec![2 * 86_400_000_i64, 86_400_000])),
            Arc::new(TimestampSecondArray::from(vec![2_i64, 1])),
            Arc::new(TimestampMillisecondArray::from(vec![2_i64, 1])),
            Arc::new(TimestampMillisecondArray::from(vec![2_i64, 1]).with_timezone("UTC")),
            Arc::new(TimestampMicrosecondArray::from(vec![2_i64, 1])),
            Arc::new(TimestampNanosecondArray::from(vec![2_i64, 1])),
            Arc::new(
                Decimal128Array::from(vec![2_i128, 1])
                    .with_precision_and_scale(10, 2)
                    .expect("decimal"),
            ),
            Arc::new(DictionaryArray::<Int32Type>::from_iter(["b", "a"])),
            Arc::new(DictionaryArray::<Int8Type>::from_iter(["b", "a"])),
            Arc::new(ListArray::from_iter_primitive::<Int64Type, _, _>(vec![
                Some(vec![Some(2_i64)]),
                Some(vec![Some(1)]),
            ])),
            Arc::new(StructArray::from(vec![(
                Arc::new(Field::new("x", DataType::Int64, false)),
                Arc::new(Int64Array::from(vec![2_i64, 1])) as ArrayRef,
            )])),
            Arc::new(NullArray::new(2)),
        ];
        colonne
            .into_iter()
            .map(|colonna| {
                let tipo = format!("{:?}", colonna.data_type());
                let schema = Schema::new(vec![
                    Field::new("v", DataType::Float64, true),
                    Field::new("s", DataType::Utf8, true),
                    Field::new("o", colonna.data_type().clone(), true),
                ]);
                let batch = RecordBatch::try_new(
                    Arc::new(schema),
                    vec![
                        Arc::new(Float64Array::from(vec![1.0, 2.0])),
                        Arc::new(StringArray::from(vec!["a", "b"])),
                        colonna,
                    ],
                )
                .expect("batch per tipo");
                (tipo, batch)
            })
            .collect()
    }

    /// Esegue il kernel di `op` con la stessa config JSON dell'analisi.
    fn esegui_kernel(
        op: &str,
        batch: &plenora_core::arrow::array::RecordBatch,
        config: &Value,
    ) -> Result<plenora_core::arrow::array::RecordBatch> {
        fn config_di<T: serde::de::DeserializeOwned>(config: &Value) -> T {
            serde_json::from_value(config.clone()).expect("config del kernel")
        }
        match op {
            "table.sort" => aggregation::sort(batch, &config_di(config)),
            "table.top_n" => aggregation::top_n(batch, &config_di(config)),
            "table.dedup_advanced" => aggregation::dedup_advanced(batch, &config_di(config)),
            "table.rolling_window" => aggregation::rolling_window(batch, &config_di(config)),
            "table.window_function" => aggregation::window_function(batch, &config_di(config)),
            "table.statistics" => analysis::statistics(batch, &config_di(config)),
            "table.aggregate" => aggregation::aggregate(batch, &config_di(config)),
            altro => panic!("operazione {altro} fuori dall'oracolo"),
        }
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn l_analisi_rifiuta_le_chiavi_d_ordine_che_il_kernel_rifiuta() {
        // Ogni operazione che ordina per una colonna della config, o che ne
        // legge una come chiave di partizione testuale: l'analisi accetta un
        // tipo se e solo se il kernel lo esegue.
        let casi = [
            ("table.sort", json!({"columns": ["o"]})),
            (
                "table.sort",
                json!({"columns": ["s", "o"], "ascending": false}),
            ),
            ("table.top_n", json!({"columns": ["o"], "n": 1})),
            (
                "table.dedup_advanced",
                json!({"subset": ["s"], "order_column": "o"}),
            ),
            (
                "table.rolling_window",
                json!({"column": "v", "function": "mean", "order_column": "o",
                       "window": 2, "output_column": "r"}),
            ),
            (
                "table.rolling_window",
                json!({"column": "v", "function": "mean", "group_by": "o",
                       "window": 2, "output_column": "r"}),
            ),
            (
                "table.window_function",
                json!({"column": "v", "function": "rank", "order_column": "o"}),
            ),
            (
                "table.window_function",
                json!({"column": "v", "function": "cumsum", "group_by": "o"}),
            ),
            (
                "table.statistics",
                json!({"column": "v", "group_by": "o", "stats": ["count"]}),
            ),
            (
                "table.aggregate",
                json!({"group_by": ["o"], "aggregations": [{"column": "v", "function": "sum"}]}),
            ),
        ];
        for (tipo, batch) in batch_per_tipo() {
            let contratto = DataContract::tabular(batch.schema());
            // Dominio delle schede sort/distinct; il corpus usa timestamp
            // rappresentabili e decimali con scala 2.
            let ammesso = match batch.column(2).data_type() {
                DataType::Int64
                | DataType::UInt64
                | DataType::Float64
                | DataType::Utf8
                | DataType::Binary
                | DataType::Boolean
                | DataType::Date32
                | DataType::Date64
                | DataType::Timestamp(_, _)
                | DataType::Decimal128(_, _) => true,
                DataType::Dictionary(key, value) => {
                    **key == DataType::Int32 && **value == DataType::Utf8
                }
                _ => false,
            };
            for (op, config) in &casi {
                let analisi = analyze_table_contract(
                    op,
                    std::slice::from_ref(&contratto),
                    config,
                    &mut FieldAllocator::default(),
                    &crate::Limits::default(),
                );
                let kernel = esegui_kernel(op, &batch, config);
                if !ammesso {
                    assert_rifiuto!(
                        analisi,
                        plenora_core::ErrorCategory::InvalidPlan,
                        plenora_core::ErrorPhase::Validate
                    );
                    assert_rifiuto!(
                        kernel,
                        plenora_core::ErrorCategory::Schema,
                        plenora_core::ErrorPhase::Validate
                    );
                    continue;
                }
                let ordinato = crate::select_rows(&batch, &[1, 0]).unwrap();
                let atteso = match *op {
                    "table.sort" | "table.dedup_advanced" => ordinato,
                    "table.top_n" => crate::select_rows(&batch, &[1]).unwrap(),
                    "table.aggregate" => plenora_core::arrow::array::RecordBatch::try_new(
                        Arc::new(Schema::new(vec![
                            batch.schema().field(2).clone(),
                            Field::new("v", DataType::Float64, true),
                        ])),
                        if batch.column(2).data_type() == &DataType::Boolean {
                            vec![batch.column(2).clone(), batch.column(0).clone()]
                        } else {
                            vec![
                                ordinato.column(2).clone(),
                                Arc::new(plenora_core::arrow::array::Float64Array::from(vec![
                                    2.0, 1.0,
                                ])),
                            ]
                        },
                    )
                    .unwrap(),
                    _ => {
                        let (base, name, values) = match *op {
                            "table.rolling_window" if config.get("order_column").is_some() => {
                                (ordinato, "r", vec![2.0, 1.5])
                            }
                            "table.rolling_window" => (batch.clone(), "r", vec![1.0, 2.0]),
                            "table.window_function" if config["function"] == "rank" => {
                                (ordinato, "v_rank", vec![2.0, 1.0])
                            }
                            "table.window_function" => (batch.clone(), "v_cumsum", vec![1.0, 2.0]),
                            "table.statistics" => (batch.clone(), "v_count", vec![1.0, 1.0]),
                            _ => panic!("scenario senza atteso"),
                        };
                        let mut fields: Vec<Field> = base
                            .schema()
                            .fields()
                            .iter()
                            .map(|f| f.as_ref().clone())
                            .collect();
                        fields.push(Field::new(name, DataType::Float64, true));
                        let mut columns = base.columns().to_vec();
                        columns.push(Arc::new(plenora_core::arrow::array::Float64Array::from(
                            values,
                        )));
                        plenora_core::arrow::array::RecordBatch::try_new(
                            Arc::new(Schema::new(fields)),
                            columns,
                        )
                        .unwrap()
                    }
                };
                assert_eq!(
                    analisi.expect("tipo ammesso").schema,
                    atteso.schema(),
                    "{op}: {tipo}"
                );
                assert_successo!(kernel, atteso);
            }
        }
    }

    #[test]
    fn il_verso_dell_ordinamento_entra_in_sorted_by() {
        for (op, ascendente, discendente) in [
            (
                "table.sort",
                json!({"columns": ["id"]}),
                json!({"columns": ["id"], "ascending": false}),
            ),
            (
                "table.top_n",
                json!({"columns": ["id"], "n": 3}),
                json!({"columns": ["id"], "n": 3, "descending": true}),
            ),
            (
                "table.dedup_advanced",
                json!({"subset": ["name"], "order_column": "id"}),
                json!({"subset": ["name"], "order_column": "id", "ascending": false}),
            ),
        ] {
            let a = ok(op, &[tabular_contract()], ascendente)
                .properties
                .sorted_by;
            let d = ok(op, &[tabular_contract()], discendente)
                .properties
                .sorted_by;
            assert!(a.is_some() && d.is_some(), "{op}");
            assert_ne!(
                a, d,
                "{op}: ascendente e discendente dichiarano lo stesso ordine"
            );
            // Null in coda in ascendente, in testa in discendente: il
            // discendente del kernel rovescia il comparatore intero.
            for (proprieta, direction, nulls) in [
                (a, SortDirection::Ascending, NullPlacement::Last),
                (d, SortDirection::Descending, NullPlacement::First),
            ] {
                let proprieta = proprieta.expect("sorted_by");
                assert_eq!(proprieta.scope, PropertyScope::Stream, "{op}");
                assert_eq!(
                    proprieta.confidence,
                    PropertyConfidence::Proven(SortOrder {
                        keys: vec![FieldId(0)],
                        direction,
                        nulls,
                    }),
                    "{op}"
                );
            }
        }
        // Finestre: il kernel ordina sempre in ascendente su order_column.
        for (op, config) in [
            (
                "table.rolling_window",
                json!({"column": "value", "function": "mean", "order_column": "id",
                       "window": 2, "output_column": "media"}),
            ),
            (
                "table.window_function",
                json!({"column": "value", "function": "rank", "order_column": "id"}),
            ),
        ] {
            let proprieta = ok(op, &[tabular_contract()], config)
                .properties
                .sorted_by
                .expect("sorted_by");
            assert_eq!(
                proprieta
                    .confidence
                    .proven_value()
                    .map(|o| (o.direction, o.nulls)),
                Some((SortDirection::Ascending, NullPlacement::Last)),
                "{op}"
            );
        }
    }

    #[test]
    fn sort_produces_proven_stream_sorted_by_and_keeps_rows() {
        let output = ok(
            "table.sort",
            &[proven_contract()],
            json!({"columns": ["id", "name"]}),
        );
        let keys = proven_sorted_keys(&output);
        assert_eq!(keys.len(), 2);
        assert_eq!(proven_rows(&output), 100);
        assert_eq!(output.geometries.len(), 1);
        assert!(
            err("table.sort", &[tabular_contract()], json!({"columns": []}))
                .to_string()
                .contains("columns")
        );
        assert!(err(
            "table.sort",
            &[tabular_contract()],
            json!({"columns": ["missing"]})
        )
        .to_string()
        .contains("missing"));
    }

    #[test]
    fn distinct_and_dedup_keep_schema_and_drop_row_count() {
        let distinct = ok(
            "table.distinct",
            &[proven_contract()],
            json!({"subset": ["name"]}),
        );
        assert_eq!(distinct.schema.fields().len(), base_fields().len());
        assert!(distinct.properties.row_count.is_none());
        assert_eq!(proven_sorted_keys(&distinct), &[FieldId(0)]);
        assert!(err(
            "table.distinct",
            &[tabular_contract()],
            json!({"subset": ["missing"]})
        )
        .to_string()
        .contains("missing"));

        let dedup = ok(
            "table.dedup_advanced",
            &[tabular_contract()],
            json!({"subset": ["name"], "order_column": "id"}),
        );
        assert_eq!(proven_sorted_keys(&dedup).len(), 1);
        assert_invalid_plan(
            &err(
                "table.dedup_advanced",
                &[tabular_contract()],
                json!({"subset": ["name"], "keep": "false"}),
            ),
            "keep=false non supportato",
        );
    }

    #[test]
    fn aggregate_builds_group_and_aggregation_columns() {
        let output = ok(
            "table.aggregate",
            &[tabular_contract()],
            json!({
                "group_by": ["name"],
                "aggregations": [
                    {"column": "value", "function": "sum"},
                    {"column": "value", "function": "mean"},
                    {"column": "id", "function": "count"}
                ]
            }),
        );
        assert_eq!(output.schema.fields().len(), 4);
        assert_field(&output, "name", &DataType::Utf8, true);
        assert_field(&output, "value_sum", &DataType::Float64, true);
        assert_field(&output, "value_mean", &DataType::Float64, true);
        assert_field(&output, "id", &DataType::Int64, false);
        assert!(
            output.geometries.is_empty(),
            "geometria non in group_by: tabellare"
        );
        assert!(output.properties.sorted_by.is_none());
        assert!(output.properties.row_count.is_none());

        let count_only = ok(
            "table.aggregate",
            &[tabular_contract()],
            json!({"group_by": ["name"]}),
        );
        assert_field(&count_only, "count", &DataType::Int64, false);

        assert!(err(
            "table.aggregate",
            &[tabular_contract()],
            json!({"group_by": []})
        )
        .to_string()
        .contains("group_by"));
        assert!(err(
            "table.aggregate",
            &[tabular_contract()],
            json!({"group_by": ["name"], "aggregations": [{"column": "value", "function": "quantile"}]})
        )
        .to_string()
        .contains("quantile"));
    }

    #[test]
    fn aggregate_preserves_geometry_grouped_by() {
        let output = ok(
            "table.aggregate",
            &[geo_contract()],
            json!({"group_by": ["geom"], "aggregations": [{"column": "id", "function": "count"}]}),
        );
        assert_eq!(output.geometries.len(), 1);
        assert_eq!(output.geometries[0].name, "geom");
        assert_eq!(output.geometries[0].field_id, FieldId(7));
    }

    #[test]
    fn rolling_and_window_append_float64_and_track_order() {
        let rolling = ok(
            "table.rolling_window",
            &[tabular_contract()],
            json!({"column": "value", "function": "sum", "window": 3, "order_column": "id", "output_column": "rw"}),
        );
        assert_field(&rolling, "rw", &DataType::Float64, true);
        assert_eq!(proven_sorted_keys(&rolling).len(), 1);
        assert!(err(
            "table.rolling_window",
            &[tabular_contract()],
            json!({"column": "value", "function": "sum", "window": 0, "output_column": "rw"})
        )
        .to_string()
        .contains("window"));

        let window = ok(
            "table.window_function",
            &[tabular_contract()],
            json!({"column": "value", "function": "rank"}),
        );
        assert_field(&window, "value_rank", &DataType::Float64, true);
        assert!(err(
            "table.window_function",
            &[tabular_contract()],
            json!({"column": "value", "function": "ntile"})
        )
        .to_string()
        .contains("buckets"));
        assert!(err(
            "table.window_function",
            &[tabular_contract()],
            json!({"column": "value", "function": "rank", "buckets": 4})
        )
        .to_string()
        .contains("buckets"));
    }

    // -- columns / cleansing ---------------------------------------------------

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "Assenza di geom dopo drop_columns riuscito; si verificano separatamente geometrie e contratto tabellare. field_with_name è una ricerca Arrow, non l’esito del kernel."
    )]
    fn drop_columns_removes_geometry_and_becomes_tabular() {
        let output = ok(
            "table.drop_columns",
            &[geo_contract()],
            json!({"columns": ["geom"]}),
        );
        assert!(output.schema.field_with_name("geom").is_err());
        assert!(
            output.geometries.is_empty(),
            "drop della geometria -> tabellare"
        );
        assert!(output.active_geometry.is_none());
        // Un nome inesistente non toglie niente e si accetta: dipende
        // dall'ingresso (lo stesso piano gira su tabelle diverse).
        let unchanged = ok(
            "table.drop_columns",
            &[geo_contract()],
            json!({"columns": ["nope"]}),
        );
        assert_eq!(unchanged.geometries.len(), 1);
        assert!(err(
            "table.drop_columns",
            &[tabular_contract()],
            json!({"columns": "x"})
        )
        .to_string()
        .contains("config"));
    }

    #[test]
    fn rename_preserves_field_id_and_changes_geometry_name() {
        let output = ok(
            "table.rename",
            &[geo_contract()],
            json!({"renames": [{"old_name": "geom", "new_name": "geometry"}]}),
        );
        assert_eq!(output.geometries.len(), 1);
        assert_eq!(output.geometries[0].name, "geometry");
        assert_eq!(
            output.geometries[0].field_id,
            FieldId(7),
            "rinomina preserva il FieldId"
        );
        assert_eq!(output.active_geometry, Some(FieldId(7)));
        assert!(err(
            "table.rename",
            &[tabular_contract()],
            json!({"renames": [{"old_name": "id", "new_name": "name"}]})
        )
        .to_string()
        .contains("duplicato"));
    }

    #[test]
    fn reorder_columns_validates_and_reorders() {
        let output = ok(
            "table.reorder_columns",
            &[tabular_contract()],
            json!({"columns": ["name", "id"]}),
        );
        assert_eq!(output.schema.field(0).name(), "name");
        assert_eq!(output.schema.field(1).name(), "id");
        assert_eq!(output.schema.fields().len(), base_fields().len());
        assert!(err(
            "table.reorder_columns",
            &[tabular_contract()],
            json!({"columns": ["id", "id"]})
        )
        .to_string()
        .contains("ripetuta"));
        assert!(err(
            "table.reorder_columns",
            &[tabular_contract()],
            json!({"columns": ["missing"]})
        )
        .to_string()
        .contains("missing"));
    }

    #[test]
    fn concat_and_split_columns_validate_utf8() {
        let concatenated = ok(
            "table.concat_columns",
            &[tabular_contract()],
            json!({"columns": ["name"]}),
        );
        assert_field(&concatenated, "concatenated", &DataType::Utf8, true);
        assert!(err(
            "table.concat_columns",
            &[tabular_contract()],
            json!({"columns": ["name", "value"]})
        )
        .to_string()
        .contains("Utf8"));

        let split = ok(
            "table.split_column",
            &[tabular_contract()],
            json!({"column": "name", "new_columns": ["first", "second"]}),
        );
        assert_field(&split, "first", &DataType::Utf8, true);
        assert_field(&split, "second", &DataType::Utf8, true);
        assert_field(&split, "name", &DataType::Utf8, true);
        assert!(err(
            "table.split_column",
            &[tabular_contract()],
            json!({"column": "name", "new_columns": []})
        )
        .to_string()
        .contains("new_columns"));
    }

    #[test]
    fn fill_na_checks_types_and_value_coherence() {
        let output = ok(
            "table.fill_na",
            &[tabular_contract()],
            json!({"column": "value", "value": 0}),
        );
        assert_field(&output, "value", &DataType::Float64, true);
        assert!(err(
            "table.fill_na",
            &[tabular_contract()],
            json!({"column": "value", "value": "abc"})
        )
        .to_string()
        .contains("fill"));
        // Senza column il target e' l'intero schema: Binary (geometria) non supportato.
        assert!(err("table.fill_na", &[geo_contract()], json!({}))
            .to_string()
            .contains("fill_na non supporta"));
    }

    #[test]
    fn replace_requires_utf8_and_valid_regex() {
        let output = ok(
            "table.replace",
            &[tabular_contract()],
            json!({"column": "name", "old_value": "a", "new_value": "b"}),
        );
        assert_field(&output, "name", &DataType::Utf8, true);
        assert!(err(
            "table.replace",
            &[tabular_contract()],
            json!({"column": "value", "old_value": "1", "new_value": "2"})
        )
        .to_string()
        .contains("Utf8"));
        assert!(err(
            "table.replace",
            &[tabular_contract()],
            json!({"column": "name", "old_value": "(", "new_value": "b", "regex": true})
        )
        .to_string()
        .contains("regex"));
    }

    #[test]
    fn type_cast_maps_target_types_and_drops_geometry_metadata() {
        let output = ok(
            "table.type_cast",
            &[tabular_contract()],
            json!({"column": "name", "target_type": "date32"}),
        );
        assert_field(&output, "name", &DataType::Date32, true);

        let decimal = ok(
            "table.type_cast",
            &[tabular_contract()],
            json!({"column": "name", "target_type": "decimal128", "precision": 12, "scale": 3}),
        );
        assert_field(&decimal, "name", &DataType::Decimal128(12, 3), true);

        let timestamp = ok(
            "table.type_cast",
            &[tabular_contract()],
            json!({"column": "name", "target_type": "timestamp_millis", "timezone": "UTC"}),
        );
        assert_field(
            &timestamp,
            "name",
            &DataType::Timestamp(TimeUnit::Millisecond, Some("UTC".into())),
            true,
        );

        // Cast della colonna geometrica: metadati geoarrow persi -> tabellare.
        let casted_geometry = ok(
            "table.type_cast",
            &[geo_contract()],
            json!({"column": "geom", "target_type": "str"}),
        );
        assert!(casted_geometry.geometries.is_empty());

        assert!(err(
            "table.type_cast",
            &[tabular_contract()],
            json!({"column": "name", "target_type": "decimal128"})
        )
        .to_string()
        .contains("precision"));
        assert!(err(
            "table.type_cast",
            &[tabular_contract()],
            json!({"column": "name", "target_type": "timestamp_millis", "timezone": "Marte/Olympus"})
        )
        .to_string()
        .contains("timezone"));
    }

    // -- formula / expression ---------------------------------------------------

    #[test]
    fn formula_infers_static_type() {
        let numeric = ok(
            "table.formula",
            &[tabular_contract()],
            json!({"new_column": "f", "formula": "value * 2 + id"}),
        );
        assert_field(&numeric, "f", &DataType::Float64, true);
        let textual = ok(
            "table.formula",
            &[tabular_contract()],
            json!({"new_column": "f", "formula": "name + ' suffix'"}),
        );
        assert_field(&textual, "f", &DataType::Utf8, true);
        assert!(err(
            "table.formula",
            &[tabular_contract()],
            json!({"new_column": "f", "formula": "value +"})
        )
        .to_string()
        .contains("formula"));
        assert!(err(
            "table.formula",
            &[tabular_contract()],
            json!({"new_column": "f", "formula": "missing + 1"})
        )
        .to_string()
        .contains("missing"));
        assert!(err(
            "table.formula",
            &[tabular_contract()],
            json!({"new_column": "f", "formula": "name - 'x'"})
        )
        .to_string()
        .contains("testo"));
    }

    #[test]
    fn expression_uses_declared_or_inferred_output_type() {
        // Una colonna Utf8 dichiarata booleana non passa. Il runtime
        // applica `boolean()`, che non converte, quindi ogni riga non nulla
        // fallirebbe: il tipo dichiarato non e' un lasciapassare.
        let incompatibile = err(
            "table.expression",
            &[tabular_contract()],
            json!({
                "output_column": "e",
                "expression": {"kind": "column", "name": "name"},
                "output_type": "boolean"
            }),
        );
        assert!(
            incompatibile
                .to_string()
                .contains("il runtime non converte"),
            "{incompatibile}"
        );
        let declared = ok(
            "table.expression",
            &[tabular_contract()],
            json!({
                "output_column": "e",
                "expression": {"kind": "column", "name": "flag"},
                "output_type": "boolean"
            }),
        );
        assert_field(&declared, "e", &DataType::Boolean, true);

        let inferred = ok(
            "table.expression",
            &[tabular_contract()],
            json!({
                "output_column": "e",
                "expression": {
                    "kind": "binary",
                    "op": "add",
                    "left": {"kind": "column", "name": "value"},
                    "right": {"kind": "literal", "value": 1}
                }
            }),
        );
        assert_field(&inferred, "e", &DataType::Float64, true);

        let heterogeneous = err(
            "table.expression",
            &[tabular_contract()],
            json!({
                "output_column": "e",
                "expression": {
                    "kind": "function",
                    "name": "coalesce",
                    "args": [{"kind": "column", "name": "value"}, {"kind": "column", "name": "name"}]
                }
            }),
        );
        assert!(
            heterogeneous.to_string().contains("eterogenei"),
            "{heterogeneous}"
        );
        assert!(err(
            "table.expression",
            &[tabular_contract()],
            json!({"output_column": "e", "expression": {"kind": "column", "name": "missing"}})
        )
        .to_string()
        .contains("missing"));
    }

    /// Contratto con colonne temporali native per `date_trunc`.
    fn temporal_contract() -> DataContract {
        DataContract::tabular(Arc::new(Schema::new(vec![
            Field::new("d", DataType::Date32, true),
            Field::new("ts", DataType::Timestamp(TimeUnit::Millisecond, None), true),
            Field::new(
                "tstz",
                DataType::Timestamp(TimeUnit::Millisecond, Some("UTC".into())),
                true,
            ),
            Field::new("name", DataType::Utf8, true),
        ])))
    }

    fn date_trunc(unit: &str, column: &str) -> Value {
        json!({
            "kind": "function",
            "name": "date_trunc",
            "args": [{"kind": "literal", "value": unit}, {"kind": "column", "name": column}]
        })
    }

    #[test]
    // Molte fixture in sequenza lineare: lunghezza intrinseca ai casi coperti.
    #[allow(clippy::too_many_lines)]
    fn expression_date_trunc_native_temporal_types() {
        // Auto: il tipo discende dalla colonna di input (mai Utf8).
        let date = ok(
            "table.expression",
            &[temporal_contract()],
            json!({"output_column": "e", "expression": date_trunc("month", "d")}),
        );
        assert_field(&date, "e", &DataType::Date32, true);
        let ts = ok(
            "table.expression",
            &[temporal_contract()],
            json!({"output_column": "e", "expression": date_trunc("hour", "ts")}),
        );
        assert_field(
            &ts,
            "e",
            &DataType::Timestamp(TimeUnit::Millisecond, None),
            true,
        );
        // output_type esplicito date32/timestamp_ms.
        let explicit = ok(
            "table.expression",
            &[temporal_contract()],
            json!({
                "output_column": "e",
                "expression": date_trunc("day", "ts"),
                "output_type": "timestamp_ms"
            }),
        );
        assert_field(
            &explicit,
            "e",
            &DataType::Timestamp(TimeUnit::Millisecond, None),
            true,
        );
        // Annidamento: il tipo discende dalla colonna radice.
        let nested = ok(
            "table.expression",
            &[temporal_contract()],
            json!({
                "output_column": "e",
                "expression": {
                    "kind": "function",
                    "name": "date_trunc",
                    "args": [{"kind": "literal", "value": "year"}, date_trunc("month", "ts")]
                }
            }),
        );
        assert_field(
            &nested,
            "e",
            &DataType::Timestamp(TimeUnit::Millisecond, None),
            true,
        );
        // Unita' invalida, non letterale, sub-day su Date32.
        assert!(err(
            "table.expression",
            &[temporal_contract()],
            json!({"output_column": "e", "expression": date_trunc("week", "ts")})
        )
        .to_string()
        .contains("unita' non valida"));
        assert!(err(
            "table.expression",
            &[temporal_contract()],
            json!({
                "output_column": "e",
                "expression": {
                    "kind": "function",
                    "name": "date_trunc",
                    "args": [{"kind": "column", "name": "name"}, {"kind": "column", "name": "ts"}]
                }
            })
        )
        .to_string()
        .contains("letterale"));
        assert!(err(
            "table.expression",
            &[temporal_contract()],
            json!({"output_column": "e", "expression": date_trunc("hour", "d")})
        )
        .to_string()
        .contains("sub-day"));
        // Input testuale (nessun parsing) e timezone-aware: errori in validazione.
        assert!(err(
            "table.expression",
            &[temporal_contract()],
            json!({"output_column": "e", "expression": date_trunc("day", "name")})
        )
        .to_string()
        .contains("Date32 o Timestamp"));
        assert!(err(
            "table.expression",
            &[temporal_contract()],
            json!({"output_column": "e", "expression": date_trunc("day", "tstz")})
        )
        .to_string()
        .contains("timezone-aware"));
        // Valore letterale null: tipo Any -> Utf8 in auto, come il kernel.
        let null_source = ok(
            "table.expression",
            &[temporal_contract()],
            json!({
                "output_column": "e",
                "expression": {
                    "kind": "function",
                    "name": "date_trunc",
                    "args": [{"kind": "literal", "value": "day"}, {"kind": "literal", "value": Value::Null}]
                }
            }),
        );
        assert_field(&null_source, "e", &DataType::Utf8, true);
        // Valore non temporale (letterale numerico): rifiutato a secco.
        assert!(err(
            "table.expression",
            &[temporal_contract()],
            json!({
                "output_column": "e",
                "expression": {
                    "kind": "function",
                    "name": "date_trunc",
                    "args": [{"kind": "literal", "value": "day"}, {"kind": "literal", "value": 5}]
                }
            })
        )
        .to_string()
        .contains("colonna temporale"));
        // Annidamento: sub-day su un date_trunc che produce Date32.
        assert!(err(
            "table.expression",
            &[temporal_contract()],
            json!({
                "output_column": "e",
                "expression": {
                    "kind": "function",
                    "name": "date_trunc",
                    "args": [{"kind": "literal", "value": "hour"}, date_trunc("month", "d")]
                }
            })
        )
        .to_string()
        .contains("sub-day"));
    }

    #[test]
    fn formula_rifiuta_colonne_con_tipo_non_valutabile() {
        // Il lookup di tipo dell'analisi rifiuta le colonne fuori dal
        // profilo scalare (qui List), prima di qualunque dato.
        let error = err(
            "table.formula",
            &[tabular_contract()],
            json!({"new_column": "f", "formula": "lst + 1"}),
        );
        assert!(
            error.to_string().contains("non convertibile in testo"),
            "{error}"
        );
    }

    // Batteria lineare: un caso per ramo dell'inferenza statica dell'AST.
    #[allow(clippy::too_many_lines)]
    #[test]
    fn expression_inferenza_statica_per_tutti_i_rami_dell_ast() {
        let infer = |expression: Value| {
            ok(
                "table.expression",
                &[tabular_contract()],
                json!({"output_column": "e", "expression": expression}),
            )
        };
        let infer_err = |expression: Value| {
            err(
                "table.expression",
                &[tabular_contract()],
                json!({"output_column": "e", "expression": expression}),
            )
        };
        let col = |name: &str| json!({"kind": "column", "name": name});
        let lit = |value: Value| json!({"kind": "literal", "value": value});
        let func =
            |name: &str, args: Vec<Value>| json!({"kind": "function", "name": name, "args": args});

        // Colonne: Boolean resta Boolean; i tipi fuori profilo sono errori.
        assert_field(&infer(col("flag")), "e", &DataType::Boolean, true);
        assert!(infer_err(col("lst"))
            .to_string()
            .contains("non convertibile in testo"));
        assert!(infer_err(col("st"))
            .to_string()
            .contains("non convertibile in testo"));
        // `Timestamp` di ogni unita' (qui i secondi): `column` lo manda al
        // percorso numerico, col valore nativo nell'unita' della colonna.
        assert_field(
            &ok(
                "table.expression",
                &[non_ms_contract()],
                json!({"output_column": "e", "expression": col("tsec")}),
            ),
            "e",
            &DataType::Float64,
            true,
        );

        // Letterali scalari: null -> Any (Utf8 in auto), bool, numero, testo.
        assert_field(&infer(lit(Value::Null)), "e", &DataType::Utf8, true);
        assert_field(&infer(lit(json!(true))), "e", &DataType::Boolean, true);
        assert_field(&infer(lit(json!(42))), "e", &DataType::Float64, true);
        assert_field(&infer(lit(json!("x"))), "e", &DataType::Utf8, true);

        // Unari: not/negate richiedono Boolean/Number; is_null e' Boolean.
        let unary = |op: &str, value: Value| json!({"kind": "unary", "op": op, "value": value});
        assert_field(
            &infer(unary("not", col("flag"))),
            "e",
            &DataType::Boolean,
            true,
        );
        assert_field(
            &infer(unary("negate", col("value"))),
            "e",
            &DataType::Float64,
            true,
        );
        assert_field(
            &infer(unary("is_null", col("name"))),
            "e",
            &DataType::Boolean,
            true,
        );
        assert_field(
            &infer(unary("is_not_null", col("value"))),
            "e",
            &DataType::Boolean,
            true,
        );
        assert!(infer_err(unary("not", col("value")))
            .to_string()
            .contains("operando Boolean"));
        assert!(infer_err(unary("negate", col("name")))
            .to_string()
            .contains("operando Number"));

        // Binari: logici su Boolean, confronti su tipi omogenei -> Boolean.
        let binary = |op: &str, left: Value, right: Value| json!({"kind": "binary", "op": op, "left": left, "right": right});
        assert_field(
            &infer(binary("and", col("flag"), lit(json!(true)))),
            "e",
            &DataType::Boolean,
            true,
        );
        assert_field(
            &infer(binary("or", col("flag"), unary("not", col("flag")))),
            "e",
            &DataType::Boolean,
            true,
        );
        assert!(infer_err(binary("and", col("value"), lit(json!(1))))
            .to_string()
            .contains("operando Boolean"));
        assert!(infer_err(binary("or", col("flag"), col("name")))
            .to_string()
            .contains("operando Boolean"));
        for op in [
            "equal",
            "not_equal",
            "greater",
            "greater_equal",
            "less",
            "less_equal",
        ] {
            assert_field(
                &infer(binary(op, col("value"), lit(json!(1)))),
                "e",
                &DataType::Boolean,
                true,
            );
        }

        // `in`: membership su lista di letterali -> Boolean.
        assert_field(
            &infer(func("in", vec![col("value"), lit(json!([1, 2, 3]))])),
            "e",
            &DataType::Boolean,
            true,
        );

        // Funzioni testuali: argomenti Text obbligatori.
        assert_field(
            &infer(func("lower", vec![col("name")])),
            "e",
            &DataType::Utf8,
            true,
        );
        assert_field(
            &infer(func("upper", vec![col("name")])),
            "e",
            &DataType::Utf8,
            true,
        );
        assert_field(
            &infer(func("trim", vec![col("name")])),
            "e",
            &DataType::Utf8,
            true,
        );
        assert!(infer_err(func("lower", vec![col("value")]))
            .to_string()
            .contains("operando Text"));
        assert_field(
            &infer(func(
                "concat",
                vec![col("name"), lit(json!("-")), col("name")],
            )),
            "e",
            &DataType::Utf8,
            true,
        );
        assert_field(
            &infer(func("length", vec![col("name")])),
            "e",
            &DataType::Float64,
            true,
        );
        assert!(infer_err(func("length", vec![col("value")]))
            .to_string()
            .contains("operando Text"));
        for name in ["contains", "starts_with", "ends_with"] {
            assert_field(
                &infer(func(name, vec![col("name"), lit(json!("a"))])),
                "e",
                &DataType::Boolean,
                true,
            );
        }
        assert!(
            infer_err(func("contains", vec![col("name"), lit(json!(1))]))
                .to_string()
                .contains("operando Text")
        );

        // Funzioni numeriche: argomenti Number obbligatori.
        for name in ["abs", "round", "floor", "ceil"] {
            assert_field(
                &infer(func(name, vec![col("value")])),
                "e",
                &DataType::Float64,
                true,
            );
        }
        // `year` sta nel ramo TESTUALE dell'interprete: legge una stringa e
        // ne fa il parsing come `%Y-%m-%d`, poi restituisce un numero. Su una
        // colonna temporale il runtime fallisce, perche' `column` la converte
        // in `Scalar::Number` e `text()` non converte.
        assert_field(
            &infer(func("year", vec![col("name")])),
            "e",
            &DataType::Float64,
            true,
        );
        assert!(infer_err(func("year", vec![col("d")]))
            .to_string()
            .contains("operando Text"));
        // `concat` chiama `text()` su ogni argomento: un numero e' un errore.
        assert!(infer_err(func("concat", vec![col("name"), col("value")]))
            .to_string()
            .contains("operando Text"));
        // `case when` passa da `boolean()`: la condizione dev'essere booleana.
        assert!(infer_err(json!({
            "kind": "case",
            "branches": [{"when": col("value"), "then": lit(json!(1))}],
            "else_value": lit(json!(2))
        }))
        .to_string()
        .contains("operando Boolean"));
        assert_field(
            &infer(func("power", vec![col("value"), lit(json!(2))])),
            "e",
            &DataType::Float64,
            true,
        );
        assert!(infer_err(func("abs", vec![col("name")]))
            .to_string()
            .contains("operando Number"));

        // substring: (testo, numero, numero?) -> testo.
        assert_field(
            &infer(func(
                "substring",
                vec![col("name"), lit(json!(0)), lit(json!(2))],
            )),
            "e",
            &DataType::Utf8,
            true,
        );
        assert_field(
            &infer(func("substring", vec![col("name"), lit(json!(1))])),
            "e",
            &DataType::Utf8,
            true,
        );
        // Senza argomenti: l'arieta' e' controllata dall'AST, come a ogni
        // riga valutata.
        assert!(infer_err(func("substring", vec![]))
            .to_string()
            .contains("numero di argomenti"));
        assert!(
            infer_err(func("substring", vec![col("value"), lit(json!(0))]))
                .to_string()
                .contains("operando Text")
        );
        assert!(infer_err(func("substring", vec![col("name"), col("name")]))
            .to_string()
            .contains("operando Number"));

        // regex_replace: tutti gli argomenti testuali -> testo.
        assert_field(
            &infer(func(
                "regex_replace",
                vec![col("name"), lit(json!("a")), lit(json!("b"))],
            )),
            "e",
            &DataType::Utf8,
            true,
        );
        assert!(infer_err(func(
            "regex_replace",
            vec![col("name"), lit(json!(1)), lit(json!("b"))]
        ))
        .to_string()
        .contains("operando Text"));

        // between: omogeneita' come i confronti -> Boolean.
        assert_field(
            &infer(func(
                "between",
                vec![col("value"), lit(json!(0)), lit(json!(1))],
            )),
            "e",
            &DataType::Boolean,
            true,
        );
        assert!(infer_err(func(
            "between",
            vec![col("value"), lit(json!(0)), col("name")]
        ))
        .to_string()
        .contains("eterogenei"));

        // greatest/least: tipo comune degli argomenti.
        assert_field(
            &infer(func("greatest", vec![col("value"), col("id")])),
            "e",
            &DataType::Float64,
            true,
        );
        assert_field(
            &infer(func("least", vec![col("value"), lit(json!(1))])),
            "e",
            &DataType::Float64,
            true,
        );

        // case: tipo comune dei rami e dell'else; eterogeneo -> errore.
        let case = |branches: Vec<Value>, else_value: Value| json!({"kind": "case", "branches": branches, "else_value": else_value});
        assert_field(
            &infer(case(
                vec![json!({"when": col("flag"), "then": lit(json!(1))})],
                lit(json!(2)),
            )),
            "e",
            &DataType::Float64,
            true,
        );
        assert!(infer_err(case(
            vec![json!({"when": col("flag"), "then": lit(json!(1))})],
            col("name"),
        ))
        .to_string()
        .contains("eterogenei"));

        // output_type dichiarato: l'AST si analizza LO STESSO, e il tipo
        // dichiarato dev'essere quello che l'espressione produce — il kernel
        // non converte, applica `number()`/`boolean()`/... e rifiuta il
        // resto.
        let declared_number = ok(
            "table.expression",
            &[tabular_contract()],
            json!({"output_column": "e", "expression": col("value"), "output_type": "number"}),
        );
        assert_field(&declared_number, "e", &DataType::Float64, true);
        assert!(err(
            "table.expression",
            &[tabular_contract()],
            json!({"output_column": "e", "expression": col("flag"), "output_type": "number"})
        )
        .to_string()
        .contains("il runtime non converte"));
        // `date32` lo produce solo `date_trunc`: una colonna Date32 letta
        // direttamente diventa `Scalar::Number`, che `scalar_date32` rifiuta.
        let declared_date = ok(
            "table.expression",
            &[tabular_contract()],
            json!({
                "output_column": "e",
                "expression": func("date_trunc", vec![lit(json!("day")), col("d")]),
                "output_type": "date32"
            }),
        );
        assert_field(&declared_date, "e", &DataType::Date32, true);
        assert!(err(
            "table.expression",
            &[tabular_contract()],
            json!({"output_column": "e", "expression": col("d"), "output_type": "date32"})
        )
        .to_string()
        .contains("il runtime non converte"));
        // Una colonna inesistente non passa neanche col tipo dichiarato.
        assert!(err(
            "table.expression",
            &[tabular_contract()],
            json!({"output_column": "e", "expression": col("missing"), "output_type": "text"})
        )
        .to_string()
        .contains("missing"));
        // L'eterogeneita' resta invece AMMESSA col tipo dichiarato: il
        // messaggio di `auto` indica proprio questa via d'uscita, e il
        // runtime decide riga per riga.
        let eterogenea = ok(
            "table.expression",
            &[tabular_contract()],
            json!({
                "output_column": "e",
                "expression": func("coalesce", vec![col("value"), col("name")]),
                "output_type": "text"
            }),
        );
        assert_field(&eterogenea, "e", &DataType::Utf8, true);
    }

    // -- quality / governance ----------------------------------------------------

    #[test]
    // Batteria di assert sequenziale: la lunghezza e' nel numero di casi.
    #[allow(clippy::too_many_lines)]
    fn assert_ops_validate_and_pass_through() {
        let input = proven_contract();
        let output = ok(
            "table.assert_schema",
            std::slice::from_ref(&input),
            json!({"fields": [
                {"name": "id", "data_type": "int64", "nullable": false},
                {"name": "name", "data_type": "utf8"}
            ], "allow_extra": true}),
        );
        assert_eq!(proven_rows(&output), 100);
        assert!(err(
            "table.assert_schema",
            &[tabular_contract()],
            json!({"fields": [{"name": "id", "data_type": "utf8"}], "allow_extra": true})
        )
        .to_string()
        .contains("tipo errato"));
        assert!(err(
            "table.assert_schema",
            &[tabular_contract()],
            json!({"fields": [{"name": "id", "data_type": "wat"}], "allow_extra": true})
        )
        .to_string()
        .contains("non supportato"));

        assert_eq!(
            ok(
                "table.assert_not_null",
                &[tabular_contract()],
                json!({"columns": ["id"]})
            )
            .schema
            .fields()
            .len(),
            base_fields().len()
        );
        assert!(err(
            "table.assert_not_null",
            &[tabular_contract()],
            json!({"columns": ["missing"]})
        )
        .to_string()
        .contains("missing"));

        assert_eq!(
            ok(
                "table.assert_unique",
                &[tabular_contract()],
                json!({"columns": ["id"]})
            )
            .schema
            .fields()
            .len(),
            base_fields().len()
        );
        assert!(err(
            "table.assert_unique",
            &[tabular_contract()],
            json!({"columns": ["st"]})
        )
        .to_string()
        .contains("scalare"));

        assert_eq!(
            ok(
                "table.assert_range",
                &[tabular_contract()],
                json!({"column": "value", "min": 0})
            )
            .schema
            .fields()
            .len(),
            base_fields().len()
        );
        assert!(err(
            "table.assert_range",
            &[tabular_contract()],
            json!({"column": "flag", "min": 0})
        )
        .to_string()
        .contains("numero"));

        assert_eq!(
            ok(
                "table.assert_regex",
                &[tabular_contract()],
                json!({"column": "name", "pattern": "^a+$"})
            )
            .schema
            .fields()
            .len(),
            base_fields().len()
        );
        assert!(err(
            "table.assert_regex",
            &[tabular_contract()],
            json!({"column": "name", "pattern": "("})
        )
        .to_string()
        .contains("regex"));
        assert!(err(
            "table.assert_regex",
            &[tabular_contract()],
            json!({"column": "value", "pattern": "a"})
        )
        .to_string()
        .contains("Utf8"));

        let coalesced = ok(
            "table.coalesce",
            &[tabular_contract()],
            json!({"columns": ["value"], "output_column": "c"}),
        );
        assert_field(&coalesced, "c", &DataType::Float64, true);
        assert!(err(
            "table.coalesce",
            &[tabular_contract()],
            json!({"columns": ["value", "id"], "output_column": "c"})
        )
        .to_string()
        .contains("identici"));
        assert!(err(
            "table.coalesce",
            &[tabular_contract()],
            json!({"columns": [], "output_column": "c"})
        )
        .to_string()
        .contains("almeno una"));
    }

    #[test]
    fn assert_schema_verifica_conteggio_posizione_nome_e_nullability() {
        // Le 11 colonne della fixture, in ordine: pass-through completo
        // (copre anche le famiglie list/struct/timestamp/decimal128).
        let expectations: Vec<Value> = [
            ("id", "int64"),
            ("name", "utf8"),
            ("value", "float64"),
            ("flag", "boolean"),
            ("d", "date32"),
            ("ts", "timestamp_millis"),
            ("dc", "decimal128"),
            ("u", "uint64"),
            ("lst", "list"),
            ("st", "struct"),
            ("geom", "binary"),
        ]
        .iter()
        .map(|(name, data_type)| json!({"name": name, "data_type": data_type}))
        .collect();
        let passed = ok(
            "table.assert_schema",
            &[tabular_contract()],
            json!({"fields": expectations, "allow_extra": false}),
        );
        assert_eq!(passed.schema.fields().len(), base_fields().len());

        // Conteggio diverso senza allow_extra.
        let error = err(
            "table.assert_schema",
            &[tabular_contract()],
            json!({"fields": [{"name": "id", "data_type": "int64"}]}),
        );
        assert!(error.to_string().contains("attese 1 colonne"), "{error}");

        // Ordered + allow_extra: la posizione oltre lo schema e' un errore.
        let mut beyond = expectations.clone();
        beyond.push(json!({"name": "extra", "data_type": "utf8"}));
        let error = err(
            "table.assert_schema",
            &[tabular_contract()],
            json!({"fields": beyond, "allow_extra": true}),
        );
        assert!(
            error
                .to_string()
                .contains("colonna mancante in posizione 11"),
            "{error}"
        );

        // Nome diverso in posizione: la colonna attesa non coincide.
        let mut renamed = expectations;
        renamed[0] = json!({"name": "wrong", "data_type": "int64"});
        let error = err(
            "table.assert_schema",
            &[tabular_contract()],
            json!({"fields": renamed, "allow_extra": true}),
        );
        assert!(
            error.to_string().contains("attesa wrong in posizione 0"),
            "{error}"
        );

        // Unordered: colonna assente per nome.
        let error = err(
            "table.assert_schema",
            &[tabular_contract()],
            json!({"fields": [{"name": "missing", "data_type": "utf8"}], "ordered": false, "allow_extra": true}),
        );
        assert!(error.to_string().contains("colonna mancante"), "{error}");

        // Nullability dichiarata diversa dalla colonna (unordered: il
        // confronto per posizione sarebbe respinto prima del nome).
        let error = err(
            "table.assert_schema",
            &[tabular_contract()],
            json!({"fields": [{"name": "name", "data_type": "utf8", "nullable": false}], "ordered": false, "allow_extra": true}),
        );
        assert!(error.to_string().contains("nullability errata"), "{error}");

        // dictionary_utf8: tipo parametrico con confronto esatto.
        let dict_contract = DataContract::tabular(Arc::new(Schema::new(vec![Field::new(
            "dict",
            DataType::Dictionary(Box::new(DataType::Int32), Box::new(DataType::Utf8)),
            true,
        )])));
        let passed = ok(
            "table.assert_schema",
            &[dict_contract],
            json!({"fields": [{"name": "dict", "data_type": "dictionary_utf8"}]}),
        );
        assert_eq!(passed.schema.fields().len(), 1);
    }

    #[test]
    fn validate_rules_rifiuta_regole_malformate_prima_dei_dati() {
        let rule_err = |rule: Value| {
            err(
                "table.validate_rules",
                &[tabular_contract()],
                json!({"rules": [rule]}),
            )
        };
        // Nome vuoto (solo spazi).
        assert!(
            rule_err(json!({"name": "  ", "operator": "isnull", "column": "id"}))
                .to_string()
                .contains("nome regola vuoto")
        );
        // Regola senza column.
        assert!(rule_err(json!({"name": "r", "operator": "isnull"}))
            .to_string()
            .contains("senza column"));
        // eq/ne su tipo non confrontabile (List).
        assert!(
            rule_err(json!({"name": "r", "operator": "eq", "column": "lst", "value": 1}))
                .to_string()
                .contains("non confrontabile")
        );
        // eq numerico con valore non parsabile.
        assert!(
            rule_err(json!({"name": "r", "operator": "eq", "column": "id", "value": "abc"}))
                .to_string()
                .contains("non numerico")
        );
        // Confronto ordinato con valore non numerico.
        assert!(rule_err(
            json!({"name": "r", "operator": "ge", "column": "value", "value": "abc"})
        )
        .to_string()
        .contains("valore numerico"));
        // range su colonna non numerica.
        assert!(rule_err(
            json!({"name": "r", "operator": "range", "column": "name", "value": "1,2"})
        )
        .to_string()
        .contains("range richiede colonna numerica"));
        // range senza la coppia min,max.
        assert!(
            rule_err(json!({"name": "r", "operator": "range", "column": "id", "value": "1"}))
                .to_string()
                .contains("min,max")
        );
        // range con estremi non numerici.
        assert!(rule_err(
            json!({"name": "r", "operator": "range", "column": "id", "value": "a,b"})
        )
        .to_string()
        .contains("estremi range non numerici"));
        // regex oltre il limite di byte.
        let long_pattern = "a".repeat(Limits::default().max_regex_bytes + 1);
        assert!(rule_err(
            json!({"name": "r", "operator": "regex", "column": "name", "value": long_pattern})
        )
        .to_string()
        .contains("max_regex_bytes"));
    }

    #[test]
    fn assert_cardinality_uses_proven_row_count() {
        assert_eq!(
            ok(
                "table.assert_cardinality",
                &[proven_contract()],
                json!({"min_rows": 50, "max_rows": 100})
            )
            .schema
            .fields()
            .len(),
            base_fields().len()
        );
        assert_invalid_plan(
            &err(
                "table.assert_cardinality",
                &[proven_contract()],
                json!({"exact_rows": 5}),
            ),
            "cardinalita' attestata incompatibile",
        );
    }

    #[test]
    fn assert_metadata_checks_schema_metadata() {
        let mut input = tabular_contract();
        input.schema = Arc::new(Schema::new_with_metadata(
            base_fields(),
            std::collections::HashMap::from([("source".to_owned(), "test".to_owned())]),
        ));
        assert!(ok(
            "table.assert_metadata",
            std::slice::from_ref(&input),
            json!({"expected": {"source": "test"}})
        )
        .schema
        .metadata()
        .contains_key("source"));
        assert!(err(
            "table.assert_metadata",
            &[input],
            json!({"expected": {"source": "other"}})
        )
        .to_string()
        .contains("metadata"));
        // Senza allow_extra i metadata oltre `expected` sono rifiutati.
        let mut input = tabular_contract();
        input.schema = Arc::new(Schema::new_with_metadata(
            base_fields(),
            std::collections::HashMap::from([
                ("source".to_owned(), "test".to_owned()),
                ("extra".to_owned(), "x".to_owned()),
            ]),
        ));
        assert!(err(
            "table.assert_metadata",
            &[input],
            json!({"expected": {"source": "test"}, "allow_extra": false})
        )
        .to_string()
        .contains("metadata extra"));
    }

    #[test]
    fn assert_foreign_key_and_reconcile_are_binary() {
        let left = tabular_contract();
        let right = right_contract();
        let output = ok(
            "table.assert_foreign_key",
            &[left.clone(), right.clone()],
            json!({"left_keys": ["id"], "right_keys": ["rid"]}),
        );
        assert_eq!(output.schema.fields().len(), base_fields().len());
        assert!(err(
            "table.assert_foreign_key",
            &[left.clone(), right.clone()],
            json!({"left_keys": ["id"], "right_keys": ["rname"]})
        )
        .to_string()
        .contains("tipi"));

        let report = ok(
            "table.reconcile",
            &[left, right],
            json!({"left_keys": ["id"], "right_keys": ["rid"]}),
        );
        assert_eq!(report.schema.fields().len(), 2);
        assert_field(&report, "metric", &DataType::Utf8, false);
        assert_field(&report, "value", &DataType::UInt64, false);
        assert_eq!(proven_rows(&report), 5);
        assert!(report.geometries.is_empty());
    }

    // -- reshape ------------------------------------------------------------------

    #[test]
    fn melt_builds_id_var_value_columns() {
        assert!(err(
            "table.melt",
            &[tabular_contract()],
            json!({"id_columns": ["id"], "value_columns": ["value", "dc"]})
        )
        .to_string()
        .contains("eterogenee"));
        let homogeneous = ok(
            "table.melt",
            &[proven_contract()],
            json!({"id_columns": ["id"], "value_columns": ["value"]}),
        );
        let fields = &homogeneous.schema;
        assert_eq!(fields.field(0).name(), "id");
        assert_field(&homogeneous, "variable", &DataType::Utf8, false);
        // collision_free del kernel: "value" esiste gia' nell'input -> "value_1".
        assert_field(&homogeneous, "value_1", &DataType::Float64, true);
        assert_eq!(proven_rows(&homogeneous), 100);

        let as_string = ok(
            "table.melt",
            &[tabular_contract()],
            json!({"id_columns": ["id"], "value_columns": ["value", "dc"], "type_policy": "string"}),
        );
        assert_field(&as_string, "value_1", &DataType::Utf8, true);

        // Collisione col nome di una colonna esistente: suffisso automatico.
        let collision = ok(
            "table.melt",
            &[tabular_contract()],
            json!({"id_columns": ["id"], "value_columns": ["value"], "var_name": "name"}),
        );
        assert_field(&collision, "name_1", &DataType::Utf8, false);

        // Geometria come colonna id: preservata.
        let with_geometry = ok(
            "table.melt",
            &[geo_contract()],
            json!({"id_columns": ["geom"], "value_columns": ["value"]}),
        );
        assert_eq!(with_geometry.geometries.len(), 1);
        assert_eq!(with_geometry.geometries[0].field_id, FieldId(7));
    }

    #[test]
    fn pivot_and_transpose_are_explicitly_unsupported() {
        let pivot = rifiuto(
            "table.pivot",
            &[tabular_contract()],
            json!({"index_col": "id", "pivot_col": "name", "value_col": "value"}),
            plenora_core::ErrorCategory::Unsupported,
        );
        assert!(matches!(pivot, PlenoraError::Unsupported(_)), "{pivot}");
        let transpose = rifiuto(
            "table.transpose",
            &[tabular_contract()],
            json!({"id_column": "id"}),
            plenora_core::ErrorCategory::Unsupported,
        );
        assert!(
            matches!(transpose, PlenoraError::Unsupported(_)),
            "{transpose}"
        );
        // Config invalida fallisce prima come Contract.
        assert_invalid_plan(
            &err(
                "table.pivot",
                &[tabular_contract()],
                json!({"index_col": 1}),
            ),
            "config non valida",
        );
    }

    #[test]
    fn pivot_con_mapping_ha_lo_schema_del_mapping() {
        let mapping = json!({"b": "col_b", "a": "col_a"});
        let contratto = |aggr_func: &str| {
            ok(
                "table.pivot",
                &[tabular_contract()],
                json!({"index_col": "id", "pivot_col": "name", "value_col": "value",
                       "aggr_func": aggr_func, "mapping": mapping}),
            )
        };
        // Indice, poi le voci nell'ordine delle chiavi (a, b), non dei nomi.
        let somma = contratto("sum");
        let nomi: Vec<&str> = somma
            .schema
            .fields()
            .iter()
            .map(|campo| campo.name().as_str())
            .collect();
        assert_eq!(nomi, ["id", "col_a", "col_b"]);
        assert_field(&somma, "id", &DataType::Int64, false);
        for (aggr_func, tipo) in [
            ("sum", DataType::Float64),
            ("mean", DataType::Float64),
            ("min", DataType::Float64),
            ("max", DataType::Float64),
            ("count", DataType::Int64),
            ("concat", DataType::Utf8),
            ("first", DataType::Float64),
            ("last", DataType::Float64),
        ] {
            assert_field(&contratto(aggr_func), "col_a", &tipo, true);
        }
        // `first`/`last` tengono il tipo del valore; senza aggr_func e' first.
        let primo = ok(
            "table.pivot",
            &[tabular_contract()],
            json!({"index_col": "id", "pivot_col": "name", "value_col": "d",
                   "mapping": {"a": "col_a"}}),
        );
        assert_field(&primo, "col_a", &DataType::Date32, true);
    }

    #[test]
    fn pivot_con_mapping_rifiuta_cio_che_il_kernel_rifiuterebbe() {
        let pivot = |config: Value| err("table.pivot", &[tabular_contract()], config);
        assert_invalid_plan(
            &pivot(
                json!({"index_col": "id", "pivot_col": "name", "value_col": "value",
                          "mapping": {"a": "x", "b": "x"}}),
            ),
            "nome di output ripetuto",
        );
        assert_invalid_plan(
            &pivot(
                json!({"index_col": "id", "pivot_col": "name", "value_col": "value",
                          "mapping": {"a": "id"}}),
            ),
            "uguale a una colonna indice",
        );
        assert_invalid_plan(
            &pivot(
                json!({"index_col": "id", "pivot_col": "name", "value_col": "value",
                          "mapping": {"a": " "}}),
            ),
            "vuoto",
        );
        assert_invalid_plan(
            &pivot(
                json!({"index_col": "id,id", "pivot_col": "name", "value_col": "value",
                          "mapping": {"a": "x"}}),
            ),
            "colonna ripetuta",
        );
        assert_invalid_plan(
            &pivot(
                json!({"index_col": " , ", "pivot_col": "name", "value_col": "value",
                          "mapping": {"a": "x"}}),
            ),
            "index_col vuoto",
        );
        // Tipi: somma su un booleano, chiave e pivot non testuali.
        assert_invalid_plan(
            &pivot(
                json!({"index_col": "id", "pivot_col": "name", "value_col": "flag",
                          "aggr_func": "sum", "mapping": {"a": "x"}}),
            ),
            "non convertibile in numero",
        );
        assert_invalid_plan(
            &pivot(
                json!({"index_col": "lst", "pivot_col": "name", "value_col": "value",
                          "mapping": {"a": "x"}}),
            ),
            "non leggibile come scalare testuale",
        );
        assert_invalid_plan(
            &pivot(
                json!({"index_col": "id", "pivot_col": "st", "value_col": "value",
                          "mapping": {"a": "x"}}),
            ),
            "non leggibile come scalare testuale",
        );
        // Chiavi che nessun valore della pivot_col puo' incontrare.
        assert_invalid_plan(
            &pivot(
                json!({"index_col": "name", "pivot_col": "id", "value_col": "value",
                       "mapping": {"01": "x"}}),
            ),
            "testo canonico",
        );
        assert_invalid_plan(
            &pivot(
                json!({"index_col": "name", "pivot_col": "value", "value_col": "id",
                       "mapping": {"1": "x"}}),
            ),
            "non e' prevedibile",
        );
        ok(
            "table.pivot",
            &[tabular_contract()],
            json!({"index_col": "name", "pivot_col": "id", "value_col": "value",
                   "mapping": {"-1": "x", "10": "y"}}),
        );
        // Colonne oltre il limite: lo stesso conto del kernel.
        let limite = analyze_table_contract(
            "table.pivot",
            &[tabular_contract()],
            &json!({"index_col": "id", "pivot_col": "name", "value_col": "value",
                    "mapping": {"a": "x", "b": "y"}}),
            &mut FieldAllocator::default(),
            &crate::Limits {
                max_columns: 2,
                ..crate::Limits::default()
            },
        )
        .expect_err("tre colonne oltre max_columns = 2");
        assert!(matches!(limite, PlenoraError::ResourceLimit(_)), "{limite}");
    }

    #[test]
    fn explode_replaces_list_with_element_type() {
        let output = ok("table.explode", &[geo_contract()], json!({"column": "lst"}));
        assert_field(&output, "lst", &DataType::Int64, true);
        assert_eq!(output.geometries.len(), 1);
        assert!(output.properties.row_count.is_none());
        let renamed = ok(
            "table.explode",
            &[tabular_contract()],
            json!({"column": "lst", "output_column": "element"}),
        );
        assert_field(&renamed, "element", &DataType::Int64, true);
        assert_field(
            &renamed,
            "lst",
            &DataType::List(Arc::new(Field::new("item", DataType::Int64, true))),
            true,
        );
        assert!(err(
            "table.explode",
            &[tabular_contract()],
            json!({"column": "id"})
        )
        .to_string()
        .contains("List"));
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "Assenza della sorgente st dopo unnest riuscito con drop_source predefinito; i campi espansi sono verificati per tipo e nullabilità."
    )]
    fn unnest_expands_struct_fields() {
        let output = ok("table.unnest", &[geo_contract()], json!({"column": "st"}));
        assert!(
            output.schema.field_with_name("st").is_err(),
            "drop_source di default"
        );
        assert_field(&output, "a", &DataType::Int64, true);
        assert_field(&output, "b", &DataType::Utf8, true);
        assert_eq!(output.geometries.len(), 1);
        let prefixed = ok(
            "table.unnest",
            &[tabular_contract()],
            json!({"column": "st", "prefix": "s_", "drop_source": false}),
        );
        assert_field(&prefixed, "s_a", &DataType::Int64, true);
        assert_field(
            &prefixed,
            "st",
            &DataType::Struct(
                vec![
                    Field::new("a", DataType::Int64, true),
                    Field::new("b", DataType::Utf8, true),
                ]
                .into(),
            ),
            true,
        );
        assert!(err(
            "table.unnest",
            &[tabular_contract()],
            json!({"column": "id"})
        )
        .to_string()
        .contains("Struct"));
        // Nome derivato che collide con una colonna esistente: errore.
        let colliding = DataContract::tabular(Arc::new(Schema::new(vec![
            Field::new("a", DataType::Int64, true),
            Field::new(
                "st",
                DataType::Struct(vec![Field::new("a", DataType::Int64, true)].into()),
                true,
            ),
        ])));
        assert!(err("table.unnest", &[colliding], json!({"column": "st"}))
            .to_string()
            .contains("collisione"));
    }

    #[test]
    fn table_diff_builds_key_compare_and_diff_columns() {
        let output = ok(
            "table.table_diff",
            &[tabular_contract(), right_contract()],
            json!({"left_keys": ["id"], "right_keys": ["rid"]}),
        );
        // compare di default: colonne left non chiave presenti in right.
        assert_field(&output, "id", &DataType::Int64, true);
        assert_field(&output, "name", &DataType::Utf8, true);
        assert_field(&output, "value", &DataType::Float64, true);
        assert_field(&output, "_diff_status", &DataType::Utf8, false);
        assert_field(&output, "_diff_columns", &DataType::Utf8, true);
        assert_field(&output, "_diff_old_values", &DataType::Utf8, true);
        assert_eq!(output.schema.fields().len(), 6);
        assert!(err(
            "table.table_diff",
            &[tabular_contract(), right_contract()],
            json!({"left_keys": [], "right_keys": []})
        )
        .to_string()
        .contains("chiavi"));
        assert!(err(
            "table.table_diff",
            &[tabular_contract(), right_contract()],
            json!({"left_keys": ["id"], "right_keys": ["rid"], "compare_columns": ["nope"]})
        )
        .to_string()
        .contains("nope"));
    }

    // -- joins / setops ------------------------------------------------------------

    #[test]
    fn join_primaria_sopravvissuta_oracolo_composizione() {
        // Copia del vettore contracts #57: la proiezione lascia solo la primaria.
        // Gli ingressi plurali restano unsupported; si prova il suo stato residuo.
        let oracle: Value = serde_json::from_str(include_str!(
            "../../../../target/contratti/vectors/primary-composition-v1/join-one-surviving-primary-canonical.json"
        ))
        .unwrap();
        assert_eq!(oracle["mapping"][0]["output"], oracle["expected_primary"]);
        assert!(oracle["expected_key"].is_null());
        let expected_id: u32 = oracle["expected_primary"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        let mut surviving = geo_contract();
        surviving.geometries[0].field_id = FieldId(expected_id);
        surviving
            .field_ids
            .insert("geom".into(), FieldId(expected_id));
        surviving.active_geometry = Some(FieldId(expected_id));
        for side in 0..2 {
            let inputs = if side == 0 {
                [surviving.clone(), right_contract()]
            } else {
                [right_contract(), surviving.clone()]
            };
            let (left_id, right_id, left_name, right_name) = if side == 0 {
                ("id", "rid", "name", "rname")
            } else {
                ("rid", "id", "rname", "name")
            };
            for (op, config) in [
                (
                    "table.join",
                    json!({"left_keys":[left_id],"right_keys":[right_id]}),
                ),
                (
                    "table.asof_join",
                    json!({"left_on":left_id,"right_on":right_id}),
                ),
                (
                    "table.fuzzy_join",
                    json!({"left_key":left_name,"right_key":right_name,"metric":"jaro_winkler","threshold":0.9,"blocking":"prefix"}),
                ),
                ("table.cross_join", json!({})),
            ] {
                let output = ok(op, &inputs, config);
                assert_eq!(
                    output.active_geometry,
                    Some(FieldId(expected_id)),
                    "{op} lato {side}"
                );
                let schema =
                    plenora_core::contract::arrow_schema::arrow_schema_from_contract(&output)
                        .unwrap();
                assert!(
                    !schema
                        .metadata()
                        .contains_key(plenora_core::contract::arrow_schema::PRIMARY_GEOMETRY_KEY),
                    "{op}"
                );
                let sort_column = output.schema.field(0).name().clone();
                let sorted = ok("table.sort", &[output], json!({"columns":[sort_column]}));
                assert!(sorted.active_geometry.is_some(), "{op}");
            }
        }
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "Assenza della chiave destra rid dopo join riuscito; colonne risultanti e geometria sono verificate separatamente, non è un rifiuto di produzione."
    )]
    fn join_suffixes_columns_and_forces_nullable() {
        let output = ok(
            "table.join",
            &[geo_contract(), right_contract()],
            json!({"left_keys": ["id"], "right_keys": ["rid"]}),
        );
        assert_field(&output, "id", &DataType::Int64, true);
        assert_field(&output, "name_L", &DataType::Utf8, true);
        assert_field(&output, "value_L", &DataType::Float64, true);
        assert_field(&output, "name_R", &DataType::Utf8, true);
        assert_field(&output, "rname_R", &DataType::Utf8, true);
        assert!(
            output.schema.field_with_name("rid").is_err(),
            "chiave right omessa"
        );
        // Geometria left non chiave: rinominata _L, FieldId preservato.
        assert_eq!(output.geometries.len(), 1);
        assert_eq!(output.geometries[0].name, "geom_L");
        assert_eq!(output.geometries[0].field_id, FieldId(7));
        assert_eq!(output.active_geometry, Some(FieldId(7)));
        for field in output.schema.fields() {
            assert!(
                field.is_nullable(),
                "join forza nullable=true su {}",
                field.name()
            );
        }
        assert!(err(
            "table.join",
            &[tabular_contract(), right_contract()],
            json!({"left_keys": ["id"], "right_keys": ["rname"]})
        )
        .to_string()
        .contains("tipi"));
        assert!(err(
            "table.join",
            &[tabular_contract(), right_contract()],
            json!({"left_keys": ["id"], "right_keys": []})
        )
        .to_string()
        .contains("chiavi"));
    }

    #[test]
    fn join_with_two_geometries_preserves_both_without_primary() {
        let mut right = right_contract();
        let mut fields: Vec<Field> = right
            .schema
            .fields()
            .iter()
            .map(|field| field.as_ref().clone())
            .collect();
        fields.push(Field::new("rgeom", DataType::Binary, true));
        right = DataContract::from_source(
            Arc::new(Schema::new(fields)),
            vec![geometry(70, "rgeom", true)],
            Some(FieldId(70)),
            ContractProperties::default(),
        )
        .unwrap();
        let output = ok(
            "table.join",
            &[geo_contract(), right],
            json!({"left_keys": ["id"], "right_keys": ["rid"]}),
        );
        assert_eq!(output.geometries.len(), 2);
        assert!(output.active_geometry.is_none());
    }

    #[test]
    fn cross_join_uses_pandas_suffixes() {
        let output = ok(
            "table.cross_join",
            &[tabular_contract(), right_contract()],
            json!({}),
        );
        assert_field(&output, "name_x", &DataType::Utf8, true);
        assert_field(&output, "name_y", &DataType::Utf8, true);
        assert_field(&output, "value_x", &DataType::Float64, true);
        assert_field(&output, "value_y", &DataType::Float64, true);
        assert_field(&output, "rid", &DataType::Int64, true);
        assert_field(&output, "rname", &DataType::Utf8, true);
        // Collisione residua dopo il rename: errore.
        let mut colliding_fields = base_fields();
        colliding_fields.push(Field::new("name_x", DataType::Utf8, true));
        let colliding = DataContract::tabular(Arc::new(Schema::new(colliding_fields)));
        assert!(err(
            "table.cross_join",
            &[colliding, right_contract()],
            json!({})
        )
        .to_string()
        .contains("collisione"));
    }

    #[test]
    fn membership_joins_return_left_unchanged() {
        for op in ["table.semi_join", "table.anti_join"] {
            let output = ok(
                op,
                &[proven_contract(), right_contract()],
                json!({"left_keys": ["id"], "right_keys": ["rid"]}),
            );
            assert_eq!(output.schema.fields().len(), base_fields().len());
            assert_eq!(output.geometries.len(), 1);
            assert_eq!(proven_sorted_keys(&output), &[FieldId(0)]);
            assert!(output.properties.row_count.is_none());
            assert!(err(
                op,
                &[tabular_contract(), right_contract()],
                json!({"left_keys": [], "right_keys": []})
            )
            .to_string()
            .contains("chiavi"));
        }
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "Assenza della chiave rid dopo asof_join riuscito; campi, numero righe e ordinamento del contratto sono verificati separatamente."
    )]
    fn asof_join_keeps_left_rows_and_appends_right_columns() {
        let output = ok(
            "table.asof_join",
            &[proven_contract(), right_contract()],
            json!({"left_on": "id", "right_on": "rid"}),
        );
        assert_field(&output, "id", &DataType::Int64, true);
        assert_field(&output, "name", &DataType::Utf8, true);
        assert_field(&output, "name_R", &DataType::Utf8, true);
        assert_field(&output, "value_R", &DataType::Float64, true);
        assert_field(&output, "rname", &DataType::Utf8, true);
        assert!(output.schema.field_with_name("rid").is_err());
        assert_eq!(proven_rows(&output), 100, "una riga per riga left");
        assert_eq!(proven_sorted_keys(&output), &[FieldId(0)]);
        assert!(err(
            "table.asof_join",
            &[tabular_contract(), right_contract()],
            json!({"left_on": "name", "right_on": "rname"})
        )
        .to_string()
        .contains("Int64 o Float64"));
        assert!(err(
            "table.asof_join",
            &[tabular_contract(), right_contract()],
            json!({"left_on": "id", "right_on": "rid", "tolerance": -1.0})
        )
        .to_string()
        .contains("tolerance"));
    }

    #[test]
    fn concat_merges_nullability_and_sums_row_count() {
        let inputs: [DataContract; 2] = simple_pair().into();
        let output = ok("table.concat", &inputs, json!({}));
        assert_field(&output, "id", &DataType::Int64, false);
        assert_field(&output, "name", &DataType::Utf8, true);
        assert_eq!(proven_rows(&output), 150);
        assert!(output.properties.sorted_by.is_none());
        assert!(err(
            "table.concat",
            &[simple_pair().0, right_contract()],
            json!({})
        )
        .to_string()
        .contains("schemi"));
    }

    #[test]
    fn set_operations_validate_schema_and_encoder_types() {
        let (left, right) = simple_pair();
        let union = ok(
            "table.union_distinct",
            &[left.clone(), right.clone()],
            json!({}),
        );
        assert_field(&union, "name", &DataType::Utf8, true);
        assert!(union.properties.row_count.is_none());

        for op in ["table.intersect", "table.except"] {
            let output = ok(op, &[left.clone(), right.clone()], json!({}));
            assert_eq!(output.schema.fields().len(), 2);
            assert!(output.properties.row_count.is_none());
            assert!(output.properties.sorted_by.is_none());
        }
        // Schema con List/Struct: l'encoder delle chiavi non li supporta.
        assert!(err(
            "table.union_distinct",
            &[tabular_contract(), tabular_contract()],
            json!({})
        )
        .to_string()
        .contains("non supportato"));
        assert!(err(
            "table.intersect",
            &[simple_pair().0, right_contract()],
            json!({})
        )
        .to_string()
        .contains("schemi"));
    }

    // -- Lineage dei metadata Arrow --------------------------------------------

    /// Clona il contratto sostituendo i metadata dello schema Arrow.
    fn with_schema_metadata(contract: &DataContract, entries: &[(&str, &str)]) -> DataContract {
        let metadata: HashMap<String, String> = entries
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect();
        let mut out = contract.clone();
        out.schema = Arc::new(Schema::new_with_metadata(
            contract.schema.fields().clone(),
            metadata,
        ));
        out
    }

    /// Clona il contratto aggiungendo metadata al campo `name`.
    fn with_field_metadata(
        contract: &DataContract,
        name: &str,
        entries: &[(&str, &str)],
    ) -> DataContract {
        let metadata: HashMap<String, String> = entries
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect();
        let patched: Vec<Field> = contract
            .schema
            .fields()
            .iter()
            .map(|field| {
                if field.name().as_str() == name {
                    field.as_ref().clone().with_metadata(metadata.clone())
                } else {
                    field.as_ref().clone()
                }
            })
            .collect();
        let mut out = contract.clone();
        out.schema = Arc::new(Schema::new_with_metadata(
            patched,
            contract.schema.metadata().clone(),
        ));
        out
    }

    #[test]
    fn schema_metadata_survive_aggregate_and_melt() {
        let input = with_schema_metadata(&tabular_contract(), &[("source", "driver-x")]);
        let aggregated = ok(
            "table.aggregate",
            std::slice::from_ref(&input),
            json!({"group_by": ["name"], "aggregations": [{"column": "value", "function": "sum"}]}),
        );
        assert_eq!(
            aggregated.schema.metadata().get("source"),
            Some(&"driver-x".to_owned()),
            "aggregate: metadata di schema conservati"
        );
        let melted = ok(
            "table.melt",
            &[input],
            json!({"id_columns": ["id"], "value_columns": ["value"]}),
        );
        assert_eq!(
            melted.schema.metadata().get("source"),
            Some(&"driver-x".to_owned()),
            "melt: metadata di schema conservati"
        );
    }

    #[test]
    fn join_merges_schema_metadata_and_fails_on_conflict() {
        let left = with_schema_metadata(
            &tabular_contract(),
            &[("left_only", "a"), ("shared", "same")],
        );
        let right = with_schema_metadata(
            &right_contract(),
            &[("right_only", "b"), ("shared", "same")],
        );
        let merged = ok(
            "table.join",
            &[left, right],
            json!({"left_keys": ["id"], "right_keys": ["rid"]}),
        );
        let metadata = merged.schema.metadata();
        assert_eq!(metadata.get("left_only"), Some(&"a".to_owned()));
        assert_eq!(metadata.get("right_only"), Some(&"b".to_owned()));
        assert_eq!(metadata.get("shared"), Some(&"same".to_owned()));

        // Stessa chiave con valori diversi: errore Contract che nomina la
        // chiave e non riporta mai i valori (errori senza dati).
        let conflicting = with_schema_metadata(&right_contract(), &[("shared", "other")]);
        let error = err(
            "table.join",
            &[
                with_schema_metadata(&tabular_contract(), &[("shared", "same")]),
                conflicting,
            ],
            json!({"left_keys": ["id"], "right_keys": ["rid"]}),
        );
        assert!(matches!(error, PlenoraError::InvalidPlan(_)), "{error}");
        let message = error.to_string();
        assert!(
            message.contains("shared"),
            "chiave in conflitto nominata: {message}"
        );
        assert!(
            !message.contains("same"),
            "mai valori negli errori: {message}"
        );
        assert!(
            !message.contains("other"),
            "mai valori negli errori: {message}"
        );
    }

    #[test]
    fn conflitto_c1_di_schema_non_diventa_un_nome_di_chiave() {
        let (left, right) = simple_pair();
        let left = with_schema_metadata(&left, &[("epoch", "2023.125")]);
        let right = with_schema_metadata(&right, &[("epoch", "2024.875")]);
        let analysis = err(
            "table.union_distinct",
            &[left.clone(), right.clone()],
            json!({}),
        );
        let kernel =
            crate::metadata_schema_input("table.union_distinct", &[&left.schema, &right.schema])
                .expect_err("rifiuto atteso: categoria verificata dalla prova");
        assert!(matches!(analysis, PlenoraError::InvalidPlan(_)));
        assert!(matches!(kernel, PlenoraError::Schema(_)));
        for error in [analysis, kernel] {
            let message = error.to_string();
            assert!(message.contains("proprieta' CRS di schema in conflitto"));
            assert!(!message.contains("sulla chiave"));
            assert_eq!(
                message.matches("schema violation:").count(),
                usize::from(matches!(error, PlenoraError::Schema(_)))
            );
            assert!(!message.contains("2023.125"));
            assert!(!message.contains("2024.875"));
        }
    }

    #[test]
    fn union_distinct_merges_schema_metadata_and_fails_on_conflict() {
        let (left, right) = simple_pair();
        let left = with_schema_metadata(&left, &[("shared", "one")]);
        let right = with_schema_metadata(&right, &[("extra", "two")]);
        let merged = ok("table.union_distinct", &[left.clone(), right], json!({}));
        let metadata = merged.schema.metadata();
        assert_eq!(metadata.get("shared"), Some(&"one".to_owned()));
        assert_eq!(metadata.get("extra"), Some(&"two".to_owned()));

        let conflicting = with_schema_metadata(&simple_pair().1, &[("shared", "other")]);
        assert_invalid_plan(
            &err("table.union_distinct", &[left, conflicting], json!({})),
            "metadato applicativo di schema in conflitto",
        );
    }

    #[test]
    fn field_metadata_survive_type_preserving_ops() {
        let expected: HashMap<String, String> =
            HashMap::from([("unit".to_owned(), "m/s".to_owned())]);
        let filled = ok(
            "table.fill_na",
            &[with_field_metadata(
                &tabular_contract(),
                "value",
                &[("unit", "m/s")],
            )],
            json!({"column": "value", "value": 0}),
        );
        let field = filled.schema.field_with_name("value").unwrap();
        assert_eq!(field.metadata(), &expected, "fill_na: metadata di campo");

        let replaced = ok(
            "table.replace",
            &[with_field_metadata(
                &tabular_contract(),
                "name",
                &[("unit", "m/s")],
            )],
            json!({"column": "name", "old_value": "a", "new_value": "b"}),
        );
        let field = replaced.schema.field_with_name("name").unwrap();
        assert_eq!(field.metadata(), &expected, "replace: metadata di campo");

        // Join identity-preserving: la rinomina `_L` conserva i metadata.
        let joined = ok(
            "table.join",
            &[
                with_field_metadata(&tabular_contract(), "name", &[("unit", "m/s")]),
                right_contract(),
            ],
            json!({"left_keys": ["id"], "right_keys": ["rid"]}),
        );
        let field = joined.schema.field_with_name("name_L").unwrap();
        assert_eq!(field.metadata(), &expected, "join: metadata di campo");
    }

    #[test]
    fn table_diff_merges_schema_metadata_and_drops_field_metadata() {
        let left = with_schema_metadata(&tabular_contract(), &[("shared", "v")]);
        let left = with_field_metadata(&left, "id", &[("origin", "left")]);
        let right = with_schema_metadata(&right_contract(), &[("shared", "v"), ("r_only", "1")]);
        let output = ok(
            "table.table_diff",
            &[left, right],
            json!({"left_keys": ["id"], "right_keys": ["rid"]}),
        );
        assert_eq!(
            output.schema.metadata().get("r_only"),
            Some(&"1".to_owned())
        );
        assert_eq!(
            output.schema.metadata().get("shared"),
            Some(&"v".to_owned())
        );
        // Campi ricostruiti = colonne derivate: nessun metadata ereditato.
        let field = output.schema.field_with_name("id").unwrap();
        assert!(
            field.metadata().is_empty(),
            "table_diff: campo derivato senza metadata ereditati"
        );
    }

    // -- Proprieta' e geometria ----------------------------------------------------

    #[test]
    fn append_ops_preserve_row_count_and_sorted_by() {
        let output = ok("table.uuid_generator", &[proven_contract()], json!({}));
        assert_eq!(proven_rows(&output), 100);
        assert_eq!(proven_sorted_keys(&output), &[FieldId(0)]);
        assert_eq!(output.geometries.len(), 1);
    }

    #[test]
    fn overwriting_a_column_drops_sorted_by() {
        // lookup di default sovrascrive la colonna sorgente: possibile chiave.
        let output = ok(
            "table.lookup",
            &[proven_contract()],
            json!({"column": "name", "mapping": {"a": "A"}}),
        );
        assert!(output.properties.sorted_by.is_none());
        assert_eq!(proven_rows(&output), 100);
    }

    #[test]
    fn field_allocator_avoids_collisions_with_input_ids() {
        let mut allocator = FieldAllocator::default();
        let fresh = allocator.alloc().expect("id fresco");
        assert_eq!(fresh, FieldId(0));
        // L'allocatore osserva gli id degli input (geometria FieldId(7),
        // chiavi FieldId(0)) prima di internare.
        let _ = ok_with_allocator(&mut allocator);
        let id = allocator.alloc().expect("id fresco");
        assert!(
            id.0 > 7,
            "alloc dopo observe deve superare gli id di input: {id}"
        );
    }

    fn ok_with_allocator(allocator: &mut FieldAllocator) -> DataContract {
        analyze_table_contract(
            "table.sort",
            &[proven_contract()],
            &json!({"columns": ["id"]}),
            allocator,
            &crate::Limits::default(),
        )
        .unwrap()
    }

    #[test]
    fn sample_and_sort_keep_geometry() {
        let sampled = ok("table.sample", &[geo_contract()], json!({"n": 5}));
        assert_eq!(sampled.geometries.len(), 1);
        // sample non rialloca identita': la geometria e quella attiva restano
        // lo stesso campo dell'input.
        assert_eq!(sampled.geometries[0].field_id, FieldId(7));
        assert_eq!(sampled.active_geometry, Some(FieldId(7)));
        let sorted = ok("table.sort", &[geo_contract()], json!({"columns": ["id"]}));
        assert_eq!(sorted.geometries.len(), 1);
        assert_eq!(sorted.geometries[0].field_id, FieldId(7));
    }

    #[test]
    fn config_with_unknown_fields_fails_closed() {
        // La stessa config senza il campo estraneo e' valida: il rifiuto viene
        // solo da `deny_unknown_fields`, via `typed`.
        let valid = json!({"column": "value", "operator": "==", "value": 1});
        ok("table.filter", &[tabular_contract()], valid);
        let error = err(
            "table.filter",
            &[tabular_contract()],
            json!({"column": "value", "operator": "==", "value": 1, "bogus": true}),
        );
        assert_invalid_plan(&error, "config non valida");
        assert_invalid_plan(
            &error,
            "campo sconosciuto; campi ammessi: `column`, `operator`, `value`",
        );
        // Errori senza dati: la chiave scritta non torna nel messaggio.
        assert!(!error.to_string().contains("bogus"), "{error}");
    }

    // -- Cross-check analyze vs kernel su batch reali --------------------------
    //
    // Esegue il kernel vero su un piccolo RecordBatch e confronta lo schema
    // del batch prodotto con quello inferito a secco da analyze_table_contract
    // (nomi, tipi, nullability, metadata dei campi e dello schema). Copre
    // tutte le op con schema deterministico. Ogni campo delle fixture porta
    // un metadata proprio e ogni schema una chiave propria, cosi' un kernel
    // che li perde (o un'analisi che li dichiara senza che il kernel li
    // conservi) diverge.

    mod kernel_crosscheck {
        use plenora_core::arrow::array::{
            types::Int64Type, ArrayRef, BinaryArray, BooleanArray, Float64Array, Int64Array,
            ListArray, RecordBatch, StringArray, StructArray,
        };

        use super::*;

        /// Nome, tipo, nullability e metadata (ordinati) di ogni campo.
        type Firma = (String, DataType, bool, Vec<(String, String)>);

        fn signature(schema: &Schema) -> Vec<Firma> {
            schema
                .fields()
                .iter()
                .map(|field| {
                    let mut metadata = field
                        .metadata()
                        .iter()
                        .map(|(chiave, valore)| (chiave.clone(), valore.clone()))
                        .collect::<Vec<_>>();
                    metadata.sort();
                    (
                        field.name().clone(),
                        field.data_type().clone(),
                        field.is_nullable(),
                        metadata,
                    )
                })
                .collect()
        }

        /// La fixture con un metadata per campo (`prova.campo` = nome) e una
        /// chiave di schema propria (`prova.<fixture>`).
        fn con_metadata(batch: &RecordBatch, fixture: &str) -> RecordBatch {
            let fields = batch
                .schema()
                .fields()
                .iter()
                .map(|field| {
                    field.as_ref().clone().with_metadata(HashMap::from([(
                        "prova.campo".to_owned(),
                        field.name().clone(),
                    )]))
                })
                .collect::<Vec<_>>();
            let schema = Schema::new_with_metadata(
                fields,
                HashMap::from([(format!("prova.{fixture}"), fixture.to_owned())]),
            );
            RecordBatch::try_new(Arc::new(schema), batch.columns().to_vec()).unwrap()
        }

        fn simple_batch() -> RecordBatch {
            con_metadata(
                &RecordBatch::try_new(
                    Arc::new(Schema::new(vec![
                        Field::new("id", DataType::Int64, false),
                        Field::new("name", DataType::Utf8, true),
                        Field::new("value", DataType::Float64, true),
                        Field::new("flag", DataType::Boolean, true),
                        Field::new("date", DataType::Utf8, true),
                        Field::new("json", DataType::Utf8, true),
                        Field::new("geom", DataType::Binary, true),
                    ])),
                    vec![
                        Arc::new(Int64Array::from(vec![3, 1, 2])),
                        Arc::new(StringArray::from(vec![Some("b"), Some("a"), None])),
                        Arc::new(Float64Array::from(vec![Some(3.5), Some(1.5), None])),
                        Arc::new(BooleanArray::from(vec![Some(true), Some(false), None])),
                        Arc::new(StringArray::from(vec![
                            Some("2024-01-02"),
                            Some("2025-03-04"),
                            None,
                        ])),
                        Arc::new(StringArray::from(vec![
                            Some("{\"a\":1}"),
                            Some("{\"a\":2}"),
                            None,
                        ])),
                        Arc::new(BinaryArray::from(vec![
                            Some(b"wkb-a".as_slice()),
                            Some(b"wkb-b".as_slice()),
                            None,
                        ])),
                    ],
                )
                .unwrap(),
                "simple",
            )
        }

        fn nested_batch() -> RecordBatch {
            let list: ArrayRef = Arc::new(ListArray::from_iter_primitive::<Int64Type, _, _>(vec![
                Some(vec![Some(1), Some(2)]),
                Some(vec![]),
                Some(vec![Some(3)]),
            ]));
            let structure: ArrayRef = Arc::new(StructArray::from(vec![
                (
                    Arc::new(Field::new("a", DataType::Int64, true)),
                    Arc::new(Int64Array::from(vec![Some(1), Some(2), None])) as ArrayRef,
                ),
                (
                    Arc::new(Field::new("b", DataType::Utf8, true)),
                    Arc::new(StringArray::from(vec![Some("x"), None, Some("z")])) as ArrayRef,
                ),
            ]));
            con_metadata(
                &RecordBatch::try_new(
                    Arc::new(Schema::new(vec![
                        Field::new("id", DataType::Int64, false),
                        Field::new("lst", list.data_type().clone(), true),
                        Field::new("st", structure.data_type().clone(), true),
                    ])),
                    vec![
                        Arc::new(Int64Array::from(vec![1, 2, 3])) as ArrayRef,
                        list,
                        structure,
                    ],
                )
                .unwrap(),
                "nested",
            )
        }

        fn right_batch() -> RecordBatch {
            con_metadata(
                &RecordBatch::try_new(
                    Arc::new(Schema::new(vec![
                        Field::new("rid", DataType::Int64, false),
                        Field::new("name", DataType::Utf8, true),
                        Field::new("value", DataType::Float64, true),
                        Field::new("rname", DataType::Utf8, true),
                    ])),
                    vec![
                        Arc::new(Int64Array::from(vec![1, 2, 3])),
                        Arc::new(StringArray::from(vec![Some("a"), Some("b"), None])),
                        Arc::new(Float64Array::from(vec![Some(10.0), Some(20.0), None])),
                        Arc::new(StringArray::from(vec![Some("x"), Some("y"), None])),
                    ],
                )
                .unwrap(),
                "right",
            )
        }

        fn geo_input(batch: &RecordBatch) -> DataContract {
            DataContract::from_source(
                batch.schema(),
                vec![geometry(1, "geom", true)],
                Some(FieldId(1)),
                ContractProperties::default(),
            )
            .unwrap()
        }

        thread_local! {
            static DIVERGENZE: std::cell::RefCell<Vec<String>> =
                const { std::cell::RefCell::new(Vec::new()) };
        }

        /// Fallisce con tutte le divergenze raccolte dal test corrente.
        fn riporta_divergenze() {
            let divergenze = DIVERGENZE.with_borrow_mut(std::mem::take);
            assert!(
                divergenze.is_empty(),
                "{}",
                divergenze.join(
                    "
"
                )
            );
        }

        /// Schemi attesi delle fixture, ricavati dalle schede, senza chiamare
        /// analisi o kernel. Un nuovo scenario richiede un ramo esplicito.
        #[allow(clippy::too_many_lines)]
        fn schema_atteso(op: &str, inputs: &[DataContract], config: &Value) -> Schema {
            let source = &inputs[0].schema;
            let mut fields: Vec<Field> =
                source.fields().iter().map(|f| f.as_ref().clone()).collect();
            let mut metadata = source.metadata().clone();
            let mut add = Vec::new();
            match op {
                "table.sort"
                | "table.distinct"
                | "table.dedup_advanced"
                | "table.filter"
                | "table.sample"
                | "table.fill_na"
                | "table.replace"
                | "table.assert_schema"
                | "table.assert_not_null"
                | "table.assert_unique"
                | "table.assert_range"
                | "table.assert_regex"
                | "table.assert_cardinality"
                | "table.assert_metadata"
                | "table.semi_join"
                | "table.anti_join"
                | "table.assert_foreign_key"
                | "table.intersect"
                | "table.except" => {}
                "table.add_row_number" => {
                    add.push(Field::new("row_number", DataType::Int64, false));
                }
                "table.rename" => fields[1] = fields[1].clone().with_name("label"),
                "table.drop_columns" => {
                    fields.remove(3);
                }
                "table.reorder_columns" => {
                    let name = fields.remove(1);
                    fields.insert(0, name);
                }
                "table.concat_columns" => {
                    add.push(Field::new("concatenated", DataType::Utf8, true));
                }
                "table.split_column" => add.push(Field::new("first", DataType::Utf8, true)),
                "table.type_cast" => fields[0] = Field::new("id", DataType::Utf8, true),
                "table.lookup" | "table.string_pad" | "table.text_normalize" => {
                    fields[1] = Field::new("name", DataType::Utf8, true);
                }
                "table.conditional" => {
                    let numeric = config["conditions"][0]["result"].is_number()
                        && config["default_value"].is_number();
                    add.push(Field::new(
                        "result",
                        if numeric {
                            DataType::Float64
                        } else {
                            DataType::Utf8
                        },
                        numeric
                            || config["conditions"][0]["result"].is_null()
                            || config["default_value"].is_null(),
                    ));
                }
                "table.bin" => add.push(Field::new("value_bin", DataType::Utf8, true)),
                "table.statistics" => {
                    for suffix in ["count", "min", "max", "mean", "median", "std"] {
                        add.push(Field::new(
                            format!("value_{suffix}"),
                            DataType::Float64,
                            true,
                        ));
                    }
                }
                "table.date_extract" => {
                    for name in ["date_year", "date_month"] {
                        add.push(Field::new(name, DataType::Int64, true));
                    }
                }
                "table.string_length" => add.push(Field::new("name_length", DataType::Int64, true)),
                "table.string_extract" => add.push(Field::new("x", DataType::Utf8, true)),
                "table.md5_hash" => add.push(Field::new("md5_hash", DataType::Utf8, false)),
                "table.sha256_hash" => add.push(Field::new("sha256_hash", DataType::Utf8, false)),
                "table.mask_data" => add.push(Field::new("name_masked", DataType::Utf8, true)),
                "table.uuid_generator" => add.push(Field::new("uuid", DataType::Utf8, false)),
                "table.date_format" => add.push(Field::new("df", DataType::Utf8, true)),
                "table.date_add" => add.push(Field::new("da", DataType::Utf8, true)),
                "table.date_diff" => add.push(Field::new("dd", DataType::Float64, true)),
                "table.timezone_convert" => add.push(Field::new("tc", DataType::Utf8, true)),
                "table.aggregate" => {
                    fields = vec![
                        fields[1].clone(),
                        Field::new("value", DataType::Float64, true),
                        Field::new("id", DataType::Int64, false),
                    ];
                }
                "table.rolling_window" => add.push(Field::new("rw", DataType::Float64, true)),
                "table.window_function" => {
                    add.push(Field::new("value_rank", DataType::Float64, true));
                }
                "table.coalesce" => add.push(Field::new("c", DataType::Float64, true)),
                "table.formula" => add.push(Field::new(
                    "f",
                    if config["formula"] == "value * 2" {
                        DataType::Float64
                    } else {
                        DataType::Utf8
                    },
                    true,
                )),
                "table.expression" => add.push(Field::new(
                    "e",
                    if config["output_type"] == "text" {
                        DataType::Utf8
                    } else {
                        DataType::Float64
                    },
                    true,
                )),
                "table.flatten_json" => add.push(Field::new("json_a", DataType::Utf8, true)),
                "table.melt" => {
                    fields = vec![
                        fields[0].clone(),
                        Field::new("variable", DataType::Utf8, false),
                        Field::new("value_1", DataType::Float64, true),
                    ];
                }
                "table.explode" => fields[1] = Field::new("lst", DataType::Int64, true),
                "table.unnest" => {
                    fields.pop();
                    add.extend([
                        Field::new("a", DataType::Int64, true),
                        Field::new("b", DataType::Utf8, true),
                    ]);
                }
                "table.concat" | "table.union_distinct" | "table.concat_by_name" => {
                    metadata.extend(inputs[1].schema.metadata().clone());
                }
                "table.join" | "table.asof_join" | "table.cross_join" | "table.fuzzy_join" => {
                    let right = &inputs[1].schema;
                    metadata.extend(right.metadata().clone());
                    for field in &mut fields {
                        let name = field.name();
                        let rename = match op {
                            "table.join" => (name != "id").then(|| format!("{name}_L")),
                            "table.fuzzy_join" => (name != "name").then(|| format!("{name}_L")),
                            "table.cross_join" => right
                                .fields()
                                .iter()
                                .any(|f| f.name() == name)
                                .then(|| format!("{name}_x")),
                            _ => None,
                        };
                        *field = field.clone().with_nullable(true);
                        if let Some(name) = rename {
                            *field = field.clone().with_name(name);
                        }
                    }
                    for field in right.fields() {
                        let name = field.name();
                        if matches!(op, "table.join" | "table.asof_join") && name == "rid" {
                            continue;
                        }
                        let out = match op {
                            "table.join" | "table.fuzzy_join" => format!("{name}_R"),
                            "table.cross_join"
                                if source.fields().iter().any(|f| f.name() == name) =>
                            {
                                format!("{name}_y")
                            }
                            "table.asof_join"
                                if source.fields().iter().any(|f| f.name() == name) =>
                            {
                                format!("{name}_R")
                            }
                            _ => name.clone(),
                        };
                        add.push(field.as_ref().clone().with_name(out).with_nullable(true));
                    }
                    if op == "table.fuzzy_join" {
                        add.push(Field::new("score", DataType::Float64, false));
                    }
                }
                "table.table_diff" => {
                    metadata.extend(inputs[1].schema.metadata().clone());
                    fields = vec![
                        Field::new("id", DataType::Int64, true),
                        Field::new("name", DataType::Utf8, true),
                        Field::new("value", DataType::Float64, true),
                        Field::new("_diff_status", DataType::Utf8, false),
                        Field::new("_diff_columns", DataType::Utf8, true),
                        Field::new("_diff_old_values", DataType::Utf8, true),
                    ];
                }
                "table.reconcile" => {
                    metadata.clear();
                    fields = vec![
                        Field::new("metric", DataType::Utf8, false),
                        Field::new("value", DataType::UInt64, false),
                    ];
                }
                _ => panic!("scenario senza schema atteso: {op}"),
            }
            fields.extend(add);
            Schema::new_with_metadata(fields, metadata)
        }

        /// Confronta lo schema dedotto da `analyze_table_contract` sugli
        /// `inputs` con quello prodotto davvero dal kernel.
        fn check_schema(
            op: &str,
            inputs: &[DataContract],
            config: &Value,
            expected: Result<RecordBatch>,
        ) -> DataContract {
            let oracle = schema_atteso(op, inputs, config);
            let expected = expected.unwrap_or_else(|e| panic!("kernel {op}: {e}"));
            assert_eq!(expected.schema().as_ref(), &oracle, "schema kernel {op}");
            let analyzed = analyze_table_contract(
                op,
                inputs,
                config,
                &mut FieldAllocator::default(),
                &crate::Limits::default(),
            )
            .unwrap_or_else(|e| panic!("analyze {op}: {e}"));
            assert_eq!(analyzed.schema.as_ref(), &oracle, "schema analisi {op}");
            // Le divergenze si raccolgono tutte e si riportano insieme alla
            // fine del test (`riporta_divergenze`), non alla prima.
            if signature(&analyzed.schema) != signature(&expected.schema()) {
                DIVERGENZE.with_borrow_mut(|divergenze| {
                    divergenze.push(format!(
                        "{op}: campi
  analisi {:?}
  kernel  {:?}",
                        signature(&analyzed.schema),
                        signature(&expected.schema())
                    ));
                });
            }
            if analyzed.schema.metadata() != expected.schema().metadata() {
                DIVERGENZE.with_borrow_mut(|divergenze| {
                    divergenze.push(format!(
                        "{op}: metadata di schema
  analisi {:?}
  kernel  {:?}",
                        analyzed.schema.metadata(),
                        expected.schema().metadata()
                    ));
                });
            }
            analyzed
        }

        #[allow(clippy::needless_pass_by_value)]
        fn check_unary(
            op: &str,
            batch: &RecordBatch,
            config: Value,
            kernel: impl FnOnce(&RecordBatch, &Value) -> Result<RecordBatch>,
        ) -> DataContract {
            let expected = kernel(batch, &config);
            check_schema(op, &[geo_input(batch)], &config, expected)
        }

        #[allow(clippy::needless_pass_by_value)]
        fn check_unary_plain(
            op: &str,
            batch: &RecordBatch,
            config: Value,
            kernel: impl FnOnce(&RecordBatch, &Value) -> Result<RecordBatch>,
        ) {
            let expected = kernel(batch, &config);
            check_schema(
                op,
                &[DataContract::tabular(batch.schema())],
                &config,
                expected,
            );
        }

        #[allow(clippy::needless_pass_by_value)]
        fn check_binary(
            op: &str,
            left: &RecordBatch,
            right: &RecordBatch,
            config: Value,
            kernel: impl FnOnce(&RecordBatch, &RecordBatch, &Value) -> Result<RecordBatch>,
        ) {
            let expected = kernel(left, right, &config);
            // La fixture senza metadati dichiara `geom` solo nel contratto:
            // anche il secondo ramo che la possiede deve dichiararla.
            let right_contract = if right.schema().fields().iter().any(|f| f.name() == "geom") {
                geo_input(right)
            } else {
                DataContract::tabular(right.schema())
            };
            let inputs = [geo_input(left), right_contract];
            check_schema(op, &inputs, &config, expected);
        }

        fn cfg<T: serde::de::DeserializeOwned>(config: &Value) -> T {
            serde_json::from_value(config.clone()).unwrap()
        }

        #[test]
        // Un cross-check per op: lunghezza intrinseca.
        #[allow(clippy::too_many_lines)]
        fn unary_ops_match_kernel_schemas() {
            let batch = simple_batch();
            let limits = Limits::default();

            check_unary("table.add_row_number", &batch, json!({}), |b, config| {
                utility::add_row_number(b, &cfg(config))
            });
            check_unary(
                "table.sort",
                &batch,
                json!({"columns": ["id"]}),
                |b, config| aggregation::sort(b, &cfg(config)),
            );
            check_unary("table.distinct", &batch, json!({}), |b, config| {
                aggregation::distinct(b, &cfg(config))
            });
            check_unary(
                "table.dedup_advanced",
                &batch,
                json!({"subset": ["name"]}),
                |b, config| aggregation::dedup_advanced(b, &cfg(config)),
            );
            let filtered = check_unary(
                "table.filter",
                &batch,
                json!({"column": "value", "operator": ">", "value": 2}),
                |b, config| filtering::filter(b, &cfg(config)),
            );
            assert_eq!(filtered.geometries.len(), 1);
            check_unary("table.sample", &batch, json!({"n": 2}), |b, config| {
                analysis::sample(b, &cfg(config))
            });
            check_unary(
                "table.rename",
                &batch,
                json!({"renames": [{"old_name": "name", "new_name": "label"}]}),
                |b, config| columns::rename(b, &cfg(config)),
            );
            check_unary(
                "table.drop_columns",
                &batch,
                json!({"columns": ["flag"]}),
                |b, config| columns::drop_columns(b, &cfg(config)),
            );
            check_unary(
                "table.reorder_columns",
                &batch,
                json!({"columns": ["name"]}),
                |b, config| columns::reorder_columns(b, &cfg(config)),
            );
            check_unary(
                "table.concat_columns",
                &batch,
                json!({"columns": ["name"]}),
                |b, config| columns::concat_columns(b, &cfg(config), &limits),
            );
            check_unary(
                "table.split_column",
                &batch,
                json!({"column": "name", "new_columns": ["first"]}),
                |b, config| columns::split_column(b, &cfg(config), &limits),
            );
            check_unary(
                "table.fill_na",
                &batch,
                json!({"column": "name", "value": "?"}),
                |b, config| cleansing::fill_na(b, &cfg(config)),
            );
            check_unary(
                "table.replace",
                &batch,
                json!({"column": "name", "old_value": "a", "new_value": "z"}),
                |b, config| cleansing::replace(b, &cfg(config)),
            );
            check_unary(
                "table.type_cast",
                &batch,
                json!({"column": "id", "target_type": "str"}),
                |b, config| cleansing::type_cast(b, &cfg(config)),
            );
            check_unary(
                "table.conditional",
                &batch,
                json!({"column": "value", "conditions": [{"operator": ">", "value": 2, "result": 1}], "default_value": 0}),
                |b, config| filtering::conditional(b, &cfg(config)),
            );
            check_unary(
                "table.conditional",
                &batch,
                json!({"column": "value", "conditions": [{"operator": ">", "value": 2, "result": "hi"}], "default_value": "lo"}),
                |b, config| filtering::conditional(b, &cfg(config)),
            );
            // `null` come risultato: la cella nulla, e la colonna utf8
            // nullable nel kernel come nell'analisi.
            check_unary(
                "table.conditional",
                &batch,
                json!({"column": "value", "conditions": [{"operator": ">", "value": 2, "result": "hi"}]}),
                |b, config| filtering::conditional(b, &cfg(config)),
            );
            check_unary(
                "table.conditional",
                &batch,
                json!({"column": "value", "conditions": [{"operator": ">", "value": 2, "result": null}], "default_value": ""}),
                |b, config| filtering::conditional(b, &cfg(config)),
            );
            check_unary(
                "table.conditional",
                &batch,
                json!({"column": "value", "conditions": [{"operator": ">", "value": 2, "result": 1}], "default_value": ""}),
                |b, config| filtering::conditional(b, &cfg(config)),
            );
            check_unary(
                "table.lookup",
                &batch,
                json!({"column": "name", "mapping": {"a": null, "b": ""}}),
                |b, config| analysis::lookup(b, &cfg(config)),
            );
            check_unary(
                "table.lookup",
                &batch,
                json!({"column": "name", "mapping": {"a": "A"}}),
                |b, config| analysis::lookup(b, &cfg(config)),
            );
            check_unary(
                "table.bin",
                &batch,
                json!({"column": "value", "bins": 2}),
                |b, config| analysis::bin(b, &cfg(config)),
            );
            check_unary(
                "table.statistics",
                &batch,
                json!({"column": "value"}),
                |b, config| analysis::statistics(b, &cfg(config)),
            );
            check_unary(
                "table.date_extract",
                &batch,
                json!({"column": "date", "parts": ["year", "month"]}),
                |b, config| utility::date_extract(b, &cfg(config)),
            );
            check_unary(
                "table.string_pad",
                &batch,
                json!({"column": "name"}),
                |b, config| strings::string_pad(b, &cfg(config), &limits),
            );
            check_unary(
                "table.string_length",
                &batch,
                json!({"column": "name"}),
                |b, config| strings::string_length(b, &cfg(config)),
            );
            check_unary(
                "table.string_extract",
                &batch,
                json!({"column": "name", "pattern": "(?P<x>a)"}),
                |b, config| strings::string_extract(b, &cfg(config), &limits),
            );
            check_unary(
                "table.text_normalize",
                &batch,
                json!({"columns": ["name"]}),
                |b, config| strings::text_normalize(b, &cfg(config), &limits),
            );
            check_unary(
                "table.md5_hash",
                &batch,
                json!({"columns": ["id"]}),
                |b, config| security::md5_hash(b, &cfg(config)),
            );
            check_unary(
                "table.sha256_hash",
                &batch,
                json!({"columns": ["id"]}),
                |b, config| security::sha256_hash(b, &cfg(config)),
            );
            check_unary(
                "table.mask_data",
                &batch,
                json!({"maskings": [{"column": "name"}]}),
                |b, config| security::mask_data(b, &cfg(config)),
            );
            check_unary("table.uuid_generator", &batch, json!({}), |b, config| {
                utility::uuid_generator(b, &cfg(config))
            });
            check_unary(
                "table.date_format",
                &batch,
                json!({"column": "date", "input_format": "%Y-%m-%d", "output_column": "df"}),
                |b, config| dates::date_format(b, &cfg(config)),
            );
            check_unary(
                "table.date_add",
                &batch,
                json!({"column": "date", "input_format": "%Y-%m-%d", "amount": 1, "unit": "days", "output_column": "da"}),
                |b, config| dates::date_add(b, &cfg(config)),
            );
            check_unary(
                "table.date_diff",
                &batch,
                json!({"start_column": "date", "end_column": "date", "input_format": "%Y-%m-%d", "unit": "days", "output_column": "dd"}),
                |b, config| dates::date_diff(b, &cfg(config)),
            );
            check_unary(
                "table.timezone_convert",
                &batch,
                json!({"column": "date", "input_format": "%Y-%m-%d", "source_timezone": "UTC", "target_timezone": "Europe/Rome", "output_column": "tc"}),
                |b, config| dates::timezone_convert(b, &cfg(config)),
            );
            check_unary(
                "table.aggregate",
                &batch,
                json!({"group_by": ["name"], "aggregations": [{"column": "value", "function": "sum"}, {"column": "id", "function": "count"}]}),
                |b, config| aggregation::aggregate(b, &cfg(config)),
            );
            check_unary(
                "table.rolling_window",
                &batch,
                json!({"column": "value", "function": "sum", "window": 2, "output_column": "rw"}),
                |b, config| aggregation::rolling_window(b, &cfg(config)),
            );
            check_unary(
                "table.window_function",
                &batch,
                json!({"column": "value", "function": "rank"}),
                |b, config| aggregation::window_function(b, &cfg(config)),
            );
            check_unary(
                "table.coalesce",
                &batch,
                json!({"columns": ["value"], "output_column": "c"}),
                |b, config| quality::coalesce(b, &cfg(config)),
            );
            check_unary(
                "table.formula",
                &batch,
                json!({"new_column": "f", "formula": "value * 2"}),
                |b, config| formula::formula(b, &cfg(config)),
            );
            check_unary(
                "table.formula",
                &batch,
                json!({"new_column": "f", "formula": "name + 'x'"}),
                |b, config| formula::formula(b, &cfg(config)),
            );
            check_unary(
                "table.expression",
                &batch,
                json!({"output_column": "e", "expression": {"kind": "binary", "op": "add", "left": {"kind": "column", "name": "value"}, "right": {"kind": "literal", "value": 1}}}),
                |b, config| expressions::expression(b, &cfg(config)),
            );
            check_unary(
                "table.expression",
                &batch,
                json!({"output_column": "e", "expression": {"kind": "column", "name": "name"}, "output_type": "text"}),
                |b, config| expressions::expression(b, &cfg(config)),
            );
            check_unary(
                "table.flatten_json",
                &batch,
                json!({"column": "json", "output_columns": ["json_a"]}),
                |b, config| analysis::flatten_json(b, &cfg(config), &limits),
            );
            check_unary(
                "table.melt",
                &batch,
                json!({"id_columns": ["id"], "value_columns": ["value"]}),
                |b, config| reshape::melt(b, &cfg(config), &limits),
            );
            check_unary(
                "table.assert_schema",
                &batch,
                json!({"fields": [{"name": "id", "data_type": "int64", "nullable": false}], "allow_extra": true}),
                |b, config| quality::assert_schema(b, &cfg(config)),
            );
            check_unary(
                "table.assert_not_null",
                &batch,
                json!({"columns": ["id"]}),
                |b, config| quality::assert_not_null(b, &cfg(config)),
            );
            check_unary(
                "table.assert_unique",
                &batch,
                json!({"columns": ["id"]}),
                |b, config| quality::assert_unique(b, &cfg(config)),
            );
            check_unary(
                "table.assert_range",
                &batch,
                json!({"column": "value", "min": 0, "allow_null": true}),
                |b, config| quality::assert_range(b, &cfg(config)),
            );
            check_unary(
                "table.assert_regex",
                &batch,
                json!({"column": "name", "pattern": "^[ab]$", "allow_null": true}),
                |b, config| quality::assert_regex(b, &cfg(config)),
            );
            check_unary(
                "table.assert_cardinality",
                &batch,
                json!({"min_rows": 1}),
                |b, config| governance::assert_cardinality(b, &cfg(config)),
            );
            check_unary(
                "table.assert_metadata",
                &batch,
                json!({"expected": {"prova.simple": "simple"}}),
                |b, config| governance::assert_metadata(b, &cfg(config)),
            );

            let nested = nested_batch();
            check_unary_plain(
                "table.explode",
                &nested,
                json!({"column": "lst"}),
                |b, config| reshape::explode(b, &cfg(config), &limits),
            );
            check_unary_plain(
                "table.unnest",
                &nested,
                json!({"column": "st"}),
                |b, config| reshape::unnest(b, &cfg(config), &limits),
            );
            riporta_divergenze();
        }

        #[test]
        fn metadata_di_schema_in_conflitto_sono_un_errore_in_analisi_e_nel_kernel() {
            let limits = Limits::default();
            let con_chiave = |batch: RecordBatch, valore: &str| {
                let schema = batch
                    .schema()
                    .as_ref()
                    .clone()
                    .with_metadata(HashMap::from([("k".to_owned(), valore.to_owned())]));
                RecordBatch::try_new(Arc::new(schema), batch.columns().to_vec()).unwrap()
            };
            let a = con_chiave(simple_batch(), "a");
            let b = con_chiave(simple_batch(), "b");
            let destra = con_chiave(right_batch(), "b");
            let casi: [(&str, &RecordBatch, &RecordBatch, Value); 5] = [
                ("table.concat", &a, &b, json!({})),
                ("table.union_distinct", &a, &b, json!({})),
                ("table.concat_by_name", &a, &b, json!({})),
                ("table.cross_join", &a, &destra, json!({})),
                (
                    "table.table_diff",
                    &a,
                    &destra,
                    json!({"left_keys": ["id"], "right_keys": ["rid"]}),
                ),
            ];
            for (op, sinistra, destra, config) in casi {
                let analisi = analyze_table_contract(
                    op,
                    &[
                        DataContract::tabular(sinistra.schema()),
                        DataContract::tabular(destra.schema()),
                    ],
                    &config,
                    &mut FieldAllocator::default(),
                    &crate::Limits::default(),
                );
                assert_rifiuto!(
                    analisi,
                    plenora_core::ErrorCategory::InvalidPlan,
                    plenora_core::ErrorPhase::Validate
                );
                let kernel = match op {
                    "table.concat" => joins::concat(sinistra, destra, &cfg(&config), &limits),
                    "table.union_distinct" => {
                        setops::union_distinct(sinistra, destra, &cfg(&config), &limits)
                    }
                    "table.concat_by_name" => {
                        joins::concat_by_name(&[sinistra, destra], &cfg(&config), &limits)
                    }
                    "table.cross_join" => {
                        joins::cross_join(sinistra, destra, &cfg(&config), &limits)
                    }
                    _ => reshape::table_diff(sinistra, destra, &cfg(&config), &limits),
                };
                assert!(
                    matches!(kernel, Err(PlenoraError::Schema(_))),
                    "kernel {op}: {kernel:?}"
                );
            }
        }

        #[test]
        #[allow(clippy::too_many_lines)]
        fn binary_ops_match_kernel_schemas() {
            let batch = simple_batch();
            let right = right_batch();
            let limits = Limits::default();

            check_binary(
                "table.join",
                &batch,
                &right,
                json!({"left_keys": ["id"], "right_keys": ["rid"]}),
                |l, r, config| joins::join(l, r, &cfg(config), &limits),
            );
            check_binary(
                "table.join",
                &batch,
                &right,
                json!({"left_keys": ["id"], "right_keys": ["rid"], "how": "outer"}),
                |l, r, config| joins::join(l, r, &cfg(config), &limits),
            );
            check_binary(
                "table.cross_join",
                &batch,
                &right,
                json!({}),
                |l, r, config| joins::cross_join(l, r, &cfg(config), &limits),
            );
            check_binary(
                "table.semi_join",
                &batch,
                &right,
                json!({"left_keys": ["id"], "right_keys": ["rid"]}),
                |l, r, config| joins::semi_join(l, r, &cfg(config)),
            );
            check_binary(
                "table.anti_join",
                &batch,
                &right,
                json!({"left_keys": ["id"], "right_keys": ["rid"]}),
                |l, r, config| joins::anti_join(l, r, &cfg(config)),
            );
            check_binary(
                "table.asof_join",
                &batch,
                &right,
                json!({"left_on": "id", "right_on": "rid"}),
                |l, r, config| joins::asof_join(l, r, &cfg(config), &limits),
            );
            check_binary("table.concat", &batch, &batch, json!({}), |l, r, config| {
                joins::concat(l, r, &cfg(config), &limits)
            });
            check_binary(
                "table.union_distinct",
                &batch,
                &batch,
                json!({}),
                |l, r, config| setops::union_distinct(l, r, &cfg(config), &limits),
            );
            check_binary(
                "table.intersect",
                &batch,
                &batch,
                json!({}),
                |l, r, config| setops::intersect(l, r, &cfg(config)),
            );
            check_binary("table.except", &batch, &batch, json!({}), |l, r, config| {
                setops::except(l, r, &cfg(config))
            });
            // Stesse colonne, metadata di schema diversi: l'unione delle
            // due sorgenti, non i metadata del solo lato sinistro.
            let altra = con_metadata(&simple_batch(), "altra");
            check_binary("table.concat", &batch, &altra, json!({}), |l, r, config| {
                joins::concat(l, r, &cfg(config), &limits)
            });
            check_binary(
                "table.union_distinct",
                &batch,
                &altra,
                json!({}),
                |l, r, config| setops::union_distinct(l, r, &cfg(config), &limits),
            );
            check_binary(
                "table.intersect",
                &batch,
                &altra,
                json!({}),
                |l, r, config| setops::intersect(l, r, &cfg(config)),
            );
            check_binary("table.except", &batch, &altra, json!({}), |l, r, config| {
                setops::except(l, r, &cfg(config))
            });
            check_binary(
                "table.concat_by_name",
                &batch,
                &altra,
                json!({}),
                |l, r, config| joins::concat_by_name(&[l, r], &cfg(config), &limits),
            );
            check_binary(
                "table.fuzzy_join",
                &batch,
                &right,
                json!({"left_key": "name", "right_key": "rname", "metric": "jaro_winkler",
                       "threshold": 0.9, "blocking": "prefix"}),
                |l, r, config| crate::fuzzy::fuzzy_join(l, r, &cfg(config), &limits),
            );
            check_binary(
                "table.table_diff",
                &batch,
                &right,
                json!({"left_keys": ["id"], "right_keys": ["rid"]}),
                |l, r, config| reshape::table_diff(l, r, &cfg(config), &limits),
            );
            check_binary(
                "table.reconcile",
                &batch,
                &right,
                json!({"left_keys": ["id"], "right_keys": ["rid"]}),
                |l, r, config| governance::reconcile(l, r, &cfg(config), &limits),
            );
            check_binary(
                "table.assert_foreign_key",
                &batch,
                &right,
                json!({"left_keys": ["id"], "right_keys": ["rid"]}),
                |l, r, config| governance::assert_foreign_key(l, r, &cfg(config), &limits),
            );
            riporta_divergenze();
        }
    }
}
