//! `make_valid` sulle superfici JSON e CLI, inclusa la forma additiva del resoconto.
mod comune;
#[path = "comune/qualifica_415.rs"]
#[allow(dead_code)]
mod fixture;

use plenora_core::arrow::{
    array::{Array, BinaryArray},
    RecordBatch,
};
use plenora_io::Ingresso;
use plenora_pipeline::{Interruzione, Pipeline};
use serde_json::{json, Value};
use std::sync::Arc;

fn input() -> RecordBatch {
    let base = fixture::batch(true, "geometry", "EPSG:32632");
    let mut wkb = vec![1_u8];
    for count in [3_u32, 1, 4] {
        wkb.extend(count.to_le_bytes());
    }
    for (x, y) in [(0.0_f64, 0.0_f64), (2.0, 0.0), (4.0, 0.0), (0.0, 0.0)] {
        wkb.extend(x.to_le_bytes());
        wkb.extend(y.to_le_bytes());
    }
    let mut columns = base.columns().to_vec();
    columns[1] = Arc::new(BinaryArray::from(vec![
        Some(wkb.as_slice()),
        Some(wkb.as_slice()),
        None,
    ]));
    RecordBatch::try_new(base.schema(), columns).unwrap()
}

fn plan(config: &Value) -> Value {
    json!({"version":1,"inputs":["t"],"steps":[{"out":"o","op":"geo.make_valid","in":["t"],"config":config}],"outputs":["o"]})
}

#[test]
fn sjoin_manifesto_schema_e_cli() {
    let schema: Value = serde_json::from_str(include_str!("../schemas/sjoin.schema.json")).unwrap();
    let registro = comune::Registro::locale(schema);
    let input = fixture::batch(true, "geometry", "EPSG:32632");
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("input.arrow");
    let target = dir.path().join("output.arrow");
    let file = dir.path().join("plan.json");
    plenora_io::ipc::scrivi(&input, std::fs::File::create(&source).unwrap()).unwrap();
    for predicate in [
        "intersects",
        "contains",
        "within",
        "touches",
        "overlaps",
        "crosses",
        "dwithin",
    ] {
        let mut config = json!({"predicate":predicate,"join_type":"left","duplicates":"first","include_right":true});
        if predicate == "dwithin" {
            config["distance"] = json!(0.0);
        }
        registro.valida("data-sjoin.schema.json", &config).unwrap();
        let plan = json!({"version":1,"inputs":["t"],"steps":[{"out":"o","op":"geo.sjoin","in":["t","t"],"config":config}],"outputs":["o"]});
        let (report, outputs) = plenora_cli::api::esegui_in_memoria(
            &Pipeline::from_json(&plan.to_string()).unwrap(),
            vec![Ingresso::Tabella {
                nome: "t".into(),
                tabella: input.clone(),
            }],
            &Interruzione::default(),
        )
        .unwrap();
        assert_eq!(outputs[0].1.num_rows(), 3);
        assert!(outputs[0].1.column_by_name("id_right").is_some());
        std::fs::write(&file, plan.to_string()).unwrap();
        let run = std::process::Command::new(env!("CARGO_BIN_EXE_plenora-data"))
            .arg("run")
            .arg("--plan")
            .arg(&file)
            .arg("--input")
            .arg(format!("t={}", source.display()))
            .arg("--output")
            .arg(format!("o={}", target.display()))
            .args(["--format", "json"])
            .output()
            .unwrap();
        assert!(
            run.status.success(),
            "{}",
            String::from_utf8_lossy(&run.stdout)
        );
        let wire: Value = serde_json::from_slice(&run.stdout).unwrap();
        assert_eq!(wire["result"]["steps"], report["steps"]);
        assert_eq!(
            plenora_io::leggi_tabella(&target, None, u64::MAX).unwrap(),
            outputs[0].1
        );
        std::fs::remove_file(&target).unwrap();
    }
    for config in [
        json!({"predicate":"dwithin"}),
        json!({"predicate":"intersects","distance":1}),
        json!({"predicate":"dwithin","distance":-1}),
        json!({"predicate":"within","join_type":"outer"}),
        json!({"predicate":"within","duplicates":"any"}),
        json!({"predicate":"within","right_suffix":"x"}),
    ] {
        let error = registro
            .valida("data-sjoin.schema.json", &config)
            .expect_err("config rifiutata");
        assert!(!error.starts_with("schema:"), "{error}");
        let p = json!({"version":1,"inputs":["t"],"steps":[{"out":"o","op":"geo.sjoin","in":["t","t"],"config":config}],"outputs":["o"]});
        let error = Pipeline::from_json(&p.to_string())
            .unwrap()
            .validate(&[("t", input.schema())])
            .expect_err("validazione rifiutata");
        assert_eq!(error.category(), plenora_core::ErrorCategory::InvalidPlan);
    }
}

#[test]
fn dissolve_manifesto_schema_e_cli() {
    let schema: Value =
        serde_json::from_str(include_str!("../schemas/dissolve.schema.json")).unwrap();
    let registro = comune::Registro::locale(schema);
    let input = fixture::batch(true, "geometry", "EPSG:32632");
    for keys in [json!([]), json!(["id"])] {
        let config = json!({"group_by":keys,"aggregations":[{"column":"id","function":"sum","alias":"somma"}]});
        registro
            .valida("data-dissolve.schema.json", &config)
            .unwrap();
        let mut plan = plan(&config);
        plan["steps"][0]["op"] = json!("geo.dissolve");
        let (report, outputs) = plenora_cli::api::esegui_in_memoria(
            &Pipeline::from_json(&plan.to_string()).unwrap(),
            vec![Ingresso::Tabella {
                nome: "t".into(),
                tabella: input.clone(),
            }],
            &Interruzione::default(),
        )
        .unwrap();
        assert_eq!(
            outputs[0].1.num_rows(),
            if keys.as_array().unwrap().is_empty() {
                1
            } else {
                3
            }
        );
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("input.arrow");
        let target = dir.path().join("output.arrow");
        let file = dir.path().join("plan.json");
        plenora_io::ipc::scrivi(&input, std::fs::File::create(&source).unwrap()).unwrap();
        std::fs::write(&file, plan.to_string()).unwrap();
        let run = std::process::Command::new(env!("CARGO_BIN_EXE_plenora-data"))
            .arg("run")
            .arg("--plan")
            .arg(file)
            .arg("--input")
            .arg(format!("t={}", source.display()))
            .arg("--output")
            .arg(format!("o={}", target.display()))
            .args(["--format", "json"])
            .output()
            .unwrap();
        assert!(
            run.status.success(),
            "{}",
            String::from_utf8_lossy(&run.stdout)
        );
        let wire: Value = serde_json::from_slice(&run.stdout).unwrap();
        assert_eq!(wire["result"]["steps"], report["steps"]);
        assert_eq!(
            plenora_io::leggi_tabella(&target, None, u64::MAX).unwrap(),
            outputs[0].1
        );
    }
    for config in [
        json!({"group_by":["id","id"]}),
        json!({"group_by":null}),
        json!({"aggregations":[{"column":"id","function":"unknown"}]}),
    ] {
        let error = registro
            .valida("data-dissolve.schema.json", &config)
            .expect_err("config rifiutata");
        assert!(!error.starts_with("schema:"), "{error}");
    }
}

#[test]
#[allow(clippy::too_many_lines)] // Matrice condivisa tra config, API, CLI e schema.
fn mantieni_json_cli_resoconto_e_schema() {
    let schema: Value =
        serde_json::from_str(include_str!("../schemas/make-valid.schema.json")).unwrap();
    let registro = comune::Registro::locale(schema.clone());
    let mut config_schema = schema["$defs"]["config"].clone();
    config_schema["$id"] = json!("config-ld8");
    let config_registro = comune::Registro::locale(config_schema);
    let input = input();
    for config in [
        json!({}),
        json!({"mantieni":"tutte"}),
        json!({"mantieni":"tipo_ingresso"}),
    ] {
        config_registro.valida("config-ld8", &config).unwrap();
        let plan = plan(&config).to_string();
        let (report, outputs) = plenora_cli::api::esegui_in_memoria(
            &Pipeline::from_json(&plan).unwrap(),
            vec![Ingresso::Tabella {
                nome: "t".into(),
                tabella: input.clone(),
            }],
            &Interruzione::default(),
        )
        .unwrap();
        registro
            .valida("data-make-valid-ld8.schema.json", &report)
            .unwrap();
        let counts = &report["steps"][0]["losses"]["make_valid_dimension_discarded"];
        let cells = outputs[0]
            .1
            .column(1)
            .as_any()
            .downcast_ref::<BinaryArray>()
            .unwrap();
        assert!(cells.is_null(2));
        if config["mantieni"] == "tipo_ingresso" {
            assert_eq!(counts["points"], 0);
            assert_eq!(counts["areas"], 0);
            assert!(counts["lines"].as_u64().unwrap() > 0);
            assert_eq!(cells.value(0), &[1, 6, 0, 0, 0, 0, 0, 0, 0]);
        } else {
            assert!(report["steps"][0].get("losses").is_none());
        }
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("input.arrow");
        let target = dir.path().join("output.arrow");
        let file = dir.path().join("plan.json");
        plenora_io::ipc::scrivi(&input, std::fs::File::create(&source).unwrap()).unwrap();
        std::fs::write(&file, plan).unwrap();
        let run = std::process::Command::new(env!("CARGO_BIN_EXE_plenora-data"))
            .arg("run")
            .arg("--plan")
            .arg(&file)
            .arg("--input")
            .arg(format!("t={}", source.display()))
            .arg("--output")
            .arg(format!("o={}", target.display()))
            .args(["--format", "json"])
            .output()
            .unwrap();
        assert!(
            run.status.success(),
            "{}",
            String::from_utf8_lossy(&run.stdout)
        );
        let wire: Value = serde_json::from_slice(&run.stdout).unwrap();
        assert_eq!(wire["result"]["steps"], report["steps"]);
        assert_eq!(
            plenora_io::leggi_tabella(&target, None, u64::MAX).unwrap(),
            outputs[0].1
        );
        for bad in [json!(-1), json!(1.5), json!("2"), json!(null)] {
            let mut invalid = report.clone();
            invalid["steps"][0]["losses"]["make_valid_dimension_discarded"]["lines"] = bad;
            let error = registro
                .valida("data-make-valid-ld8.schema.json", &invalid)
                .expect_err("conteggio fuori schema");
            assert!(!error.starts_with("schema:"), "{error}");
        }
        let mut previous = report;
        previous["steps"][0]
            .as_object_mut()
            .unwrap()
            .remove("losses");
        registro
            .valida("data-make-valid-ld8.schema.json", &previous)
            .unwrap();
    }
    for value in [
        json!("SEGRETO"),
        json!(null),
        json!(3),
        json!(true),
        json!([]),
    ] {
        let config = json!({"mantieni":value});
        let error = config_registro
            .valida("config-ld8", &config)
            .expect_err("enum rifiutato");
        assert!(!error.starts_with("schema:"), "{error}");
        let error = plenora_cli::api::esegui_in_memoria(
            &Pipeline::from_json(&plan(&config).to_string()).unwrap(),
            vec![Ingresso::Tabella {
                nome: "t".into(),
                tabella: input.clone(),
            }],
            &Interruzione::default(),
        )
        .expect_err("config rifiutata");
        assert_eq!(error.category(), plenora_core::ErrorCategory::InvalidPlan);
        assert!(!error.to_string().contains("SEGRETO"));
    }
}
