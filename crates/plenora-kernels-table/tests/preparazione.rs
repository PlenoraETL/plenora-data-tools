//! Preparazione tipizzata: una forma non strutturata non diventa una config di default.
#![allow(clippy::unwrap_used, clippy::expect_used)]
#[macro_use]
#[path = "../../../tests/comune/esito.rs"]
mod esito;

use plenora_core::catalog::{Family, CATALOG};
use plenora_core::{ErrorCategory, ErrorPhase, PlenoraError};
use plenora_kernels_table::preparazione::PassoPreparato;
use serde_json::json;

#[test]
fn ogni_config_tabellare_rifiuta_scalari_senza_esporne_il_valore() {
    for operazione in CATALOG.iter().filter(|op| op.family == Family::Table) {
        for config in [
            json!(null),
            json!(true),
            json!(123),
            json!("valore riservato"),
        ] {
            let errore = assert_rifiuto!(
                PassoPreparato::prepara(operazione.id, &config),
                ErrorCategory::InvalidPlan,
                ErrorPhase::Validate
            );
            assert!(matches!(errore, PlenoraError::InvalidPlan(ref testo)
                if testo == "config non valida: tipo, valore o forma di un campo non validi"));
        }
    }
}

fn numeri() -> plenora_core::arrow::array::RecordBatch {
    use plenora_core::arrow::{
        array::Int64Array,
        schema::{DataType, Field, Schema},
    };
    use std::sync::Arc;
    plenora_core::arrow::array::RecordBatch::try_new(
        Arc::new(Schema::new(vec![Field::new("x", DataType::Int64, false)])),
        vec![Arc::new(Int64Array::from(vec![2, 0]))],
    )
    .unwrap()
}

#[test]
fn esecuzione_preparata_senza_effetti_conserva_i_null_della_divisione() {
    use plenora_core::arrow::array::Float64Array;
    use plenora_kernels_table::Limits;
    let batch = numeri();
    for (id, config) in [
        (
            "table.formula",
            json!({"new_column":"y", "formula":"1 / x"}),
        ),
        (
            "table.expression",
            json!({"output_column":"y", "expression":{
            "kind":"binary", "op":"divide", "left":{"kind":"literal","value":1},
            "right":{"kind":"column","name":"x"}}}),
        ),
    ] {
        let passo = PassoPreparato::prepara(id, &config).unwrap();
        let risultato = passo.esegui_unario(&batch, &Limits::default()).unwrap();
        assert_eq!(risultato.num_columns(), 2);
        assert_eq!(risultato.column(0).to_data(), batch.column(0).to_data());
        assert_eq!(risultato.schema().field(1).name(), "y");
        assert_eq!(
            risultato
                .column(1)
                .as_any()
                .downcast_ref::<Float64Array>()
                .unwrap(),
            &Float64Array::from(vec![Some(0.5), None])
        );
    }
}

#[test]
fn la_faccia_preparata_rifiuta_unarieta_o_binarieta_sbagliate() {
    use plenora_kernels_table::Limits;
    let batch = numeri();
    let binario = PassoPreparato::prepara("table.concat", &json!({})).unwrap();
    let unario = PassoPreparato::prepara("table.limit", &json!({"n":1})).unwrap();
    assert_rifiuto!(
        binario.esegui_unario(&batch, &Limits::default()),
        ErrorCategory::Internal,
        ErrorPhase::Write
    );
    assert_rifiuto!(
        unario.esegui_binario(&batch, &batch, &Limits::default()),
        ErrorCategory::Internal,
        ErrorPhase::Write
    );
}
