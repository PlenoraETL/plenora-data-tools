//! Controllo interno dei kernel con le fixture condivise del runner.
mod comune;
mod comune_geo;

use plenora_core::arrow::array::RecordBatch;
use plenora_core::avanzamento::{nel_passo, GRANULARITA};
use plenora_core::{ErrorCategory, Result};
use serde_json::json;
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc,
};

fn verifica<T>(op: &str, esegui: impl Fn() -> Result<T>) {
    let totale = Arc::new(AtomicU64::new(0));
    let visto = totale.clone();
    nel_passo(
        0,
        None,
        None,
        Some(Arc::new(move |e| {
            assert!(e.righe_elaborate > visto.swap(e.righe_elaborate, Ordering::Relaxed));
        })),
        &esegui,
    )
    .unwrap_or_else(|e| panic!("{op}: {e}"));
    let totale = totale.load(Ordering::Relaxed);
    if totale == 0
        && matches!(
            op,
            "table.assert_cardinality"
                | "table.assert_metadata"
                | "table.assert_schema"
                | "table.limit"
        )
    {
        return;
    }
    assert!(totale > 0, "{op}: nessun checkpoint interno");
    for soglia in [1, totale.div_ceil(2), totale] {
        let token = Arc::new(AtomicBool::new(false));
        let cancella = token.clone();
        let ultima = Arc::new(AtomicU64::new(0));
        let ricevuta = ultima.clone();
        let risultato = nel_passo(
            0,
            None,
            Some(token),
            Some(Arc::new(move |e| {
                assert!(e.righe_elaborate > ricevuta.swap(e.righe_elaborate, Ordering::Relaxed));
                if e.righe_elaborate >= soglia {
                    cancella.store(true, Ordering::Release);
                }
            })),
            &esegui,
        );
        let Err(errore) = risultato else {
            panic!("{op}: annullamento ignorato")
        };
        assert_eq!(
            errore.category(),
            ErrorCategory::Cancelled,
            "{op}: {errore}"
        );
        assert!(
            (soglia..soglia + GRANULARITA as u64).contains(&ultima.load(Ordering::Relaxed)),
            "{op}"
        );
    }
}

#[test]
fn tutti_i_kernel_tabellari_delle_fixture_si_interrompono_dentro_la_chiamata() {
    std::env::set_var(comune::CHIAVE_HMAC, "chiave-di-test-del-runner");
    for caso in comune::CASI {
        let config = serde_json::from_str(caso.config).expect("config");
        let tavole = comune::tabelle(caso.fixture);
        verifica(caso.op, || {
            comune::chiamata_diretta(caso.op, &config, &tavole)
        });
    }
}

#[test]
fn passi_geometrici_collettivi_e_binari_avanzano_e_si_interrompono() {
    use comune_geo::{poligoni, punti};
    let casi = [
        ("geo.dissolve", json!({}), vec![poligoni()]),
        ("geo.collect", json!({"group_by":["id"]}), vec![poligoni()]),
        ("geo.make_valid", json!({}), vec![poligoni()]),
        ("geo.explode", json!({}), vec![poligoni()]),
        (
            "geo.sjoin",
            json!({"predicate":"intersects"}),
            vec![punti(), poligoni()],
        ),
        ("geo.clip", json!({}), vec![poligoni(), poligoni()]),
        (
            "geo.overlay",
            json!({"mode":"intersection"}),
            vec![poligoni(), poligoni()],
        ),
    ];
    for (op, config, tavole) in casi {
        let nomi: Vec<_> = (0..tavole.len()).map(|i| format!("t{i}")).collect();
        let piano = plenora_pipeline::Pipeline::from_json(
            &json!({"version":1,"inputs":nomi,
            "steps":[{"out":"o","op":op,"in":nomi,"config":config}],"outputs":["o"]})
            .to_string(),
        )
        .expect("piano");
        let schemi: Vec<_> = nomi
            .iter()
            .zip(&tavole)
            .map(|(n, t)| (n.as_str(), t.schema()))
            .collect();
        let totale = Arc::new(AtomicU64::new(0));
        let visto = totale.clone();
        let input = || -> Vec<(String, RecordBatch)> {
            nomi.iter().cloned().zip(tavole.iter().cloned()).collect()
        };
        piano
            .validate(&schemi)
            .expect(op)
            .run_con_avanzamento(
                input(),
                &plenora_pipeline::Interruzione::default(),
                Some(Arc::new(move |e| {
                    assert!(e.righe_elaborate > visto.swap(e.righe_elaborate, Ordering::Relaxed));
                })),
            )
            .unwrap_or_else(|e| panic!("{op}: {e}"));
        let soglia = totale.load(Ordering::Relaxed).div_ceil(2);
        assert!(soglia > 0, "{op}");
        let token = Arc::new(AtomicBool::new(false));
        let cancella = token.clone();
        let ultima = Arc::new(AtomicU64::new(0));
        let ricevuta = ultima.clone();
        let errore = piano
            .validate(&schemi)
            .expect(op)
            .run_con_avanzamento(
                input(),
                &plenora_pipeline::Interruzione {
                    scadenza: None,
                    annullamento: Some(token),
                },
                Some(Arc::new(move |e| {
                    assert!(
                        e.righe_elaborate > ricevuta.swap(e.righe_elaborate, Ordering::Relaxed)
                    );
                    if e.righe_elaborate >= soglia {
                        cancella.store(true, Ordering::Release);
                    }
                })),
            )
            .expect_err("annullamento interno");
        assert_eq!(
            errore.category(),
            ErrorCategory::Cancelled,
            "{op}: {errore}"
        );
        assert!(
            (soglia..soglia + GRANULARITA as u64).contains(&ultima.load(Ordering::Relaxed)),
            "{op}"
        );
    }
}

#[test]
fn scansioni_lunghe_oltre_un_blocco() {
    use plenora_core::arrow::{
        array::Int64Array,
        schema::{DataType, Field, Schema},
    };
    let tabella = RecordBatch::try_new(
        Arc::new(Schema::new(vec![Field::new("k", DataType::Int64, false)])),
        vec![Arc::new(Int64Array::from(
            (0..8200)
                .map(|i| i64::from((i * 7) % 101))
                .collect::<Vec<_>>(),
        ))],
    )
    .expect("tabella");
    for (op, config) in [
        ("table.sort", json!({"columns":["k"]})),
        (
            "table.filter",
            json!({"column":"k","operator":">","value":50}),
        ),
        ("table.sample", json!({"n":100,"random_state":42})),
        ("table.distinct", json!({"subset":["k"]})),
        (
            "table.aggregate",
            json!({"group_by":["k"],"aggregations":[{"column":"k","function":"sum","alias":"s"}]}),
        ),
    ] {
        verifica(op, || {
            comune::chiamata_diretta(op, &config, std::slice::from_ref(&tabella))
        });
    }
}
