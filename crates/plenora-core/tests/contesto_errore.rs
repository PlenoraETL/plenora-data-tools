//! Il contesto d'esecuzione attraversa i wrapper senza alterare la causa.
#![allow(clippy::unwrap_used, clippy::expect_used)]
use plenora_core::diagnostics::{
    RowDiagnosticExample, RowDiagnosticScope, RowDiagnostics, RowDiagnosticsCompleteness,
    ROW_DIAGNOSTICS_CONTRACT, ROW_DIAGNOSTICS_INDEX_BASIS,
};
use plenora_core::error::RemoteEffect;
use plenora_core::{ErrorCategory, ErrorPhase, PlenoraError};

fn diagnostica() -> RowDiagnostics {
    RowDiagnostics {
        contract: ROW_DIAGNOSTICS_CONTRACT.into(),
        scope: RowDiagnosticScope::Read,
        index_basis: ROW_DIAGNOSTICS_INDEX_BASIS.into(),
        completeness: RowDiagnosticsCompleteness::Complete,
        knowledge_limits: None,
        observed_total: 1,
        total: Some(1),
        input_total: None,
        counts: [("conversion.invalid_date".into(), 1)].into(),
        examples_limit: 1,
        examples_truncated: false,
        examples: vec![RowDiagnosticExample {
            source_index: 0,
            cause: "conversion.invalid_date".into(),
            column: None,
            key: None,
            write_state: None,
        }],
        diagnostic_state_counts: None,
        write_outcome: None,
    }
}

#[test]
fn execution_id_si_assegna_una_volta_senza_perdere_fase_effetto_o_diagnostica() {
    let diagnostics = diagnostica();
    diagnostics.validate_for_emission().unwrap();
    let errore = PlenoraError::Execution {
        node: "passo".into(),
        operation: "table.type_cast".into(),
        execution_id: String::new(),
        reason: "conversione rifiutata".into(),
    }
    .with_row_diagnostics(diagnostics.clone())
    .with_phase(ErrorPhase::Read)
    .with_remote_effect(RemoteEffect::Partial);
    assert_eq!(
        errore.execution_location(),
        Some(("passo", "table.type_cast", None))
    );
    assert_eq!(errore.execution_context(), None);
    assert_eq!(errore.execution_reason(), Some("conversione rifiutata"));
    let errore = errore
        .with_execution_id("prima")
        .with_execution_id("seconda");
    assert_eq!(
        errore.execution_context(),
        Some(("passo", "table.type_cast", "prima"))
    );
    assert_eq!(
        errore.execution_location(),
        Some(("passo", "table.type_cast", Some("prima")))
    );
    assert_eq!(errore.execution_reason(), Some("conversione rifiutata"));
    assert_eq!(errore.category(), ErrorCategory::Execution);
    assert_eq!(errore.phase(), ErrorPhase::Read);
    assert_eq!(errore.remote_effect(), RemoteEffect::Partial);
    assert_eq!(errore.row_diagnostics(), Some(&diagnostics));
}

#[test]
fn execution_id_non_inventa_contesto_su_un_errore_non_execution() {
    let errore = PlenoraError::Schema("schema non valido".into()).with_execution_id("esecuzione");
    assert_eq!(errore.execution_context(), None);
    assert_eq!(errore.execution_location(), None);
    assert_eq!(errore.execution_reason(), None);
    assert_eq!(errore.category(), ErrorCategory::Schema);
    assert_eq!(errore.phase(), ErrorPhase::Validate);
    assert_eq!(errore.to_string(), "schema violation: schema non valido");
}
