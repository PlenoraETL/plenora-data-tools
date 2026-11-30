//! Matrice fissa di data.run/data.validate: artefatti confrontati anche dallo SDK.
#[path = "comune/qualifica_415.rs"]
#[allow(dead_code)]
mod fixture;
use plenora_cli::api;
use plenora_io::{FileIngresso, FileUscita, OpzioniScrittura};
use plenora_pipeline::{Interruzione, Pipeline};
use serde_json::{json, Value};
use std::{path::Path, process::Command};

fn plan(op: &str, config: &Value, binary: bool) -> Value {
    let inputs = if binary { vec!["t", "t"] } else { vec!["t"] };
    json!({"version":1,"inputs":["t"],"steps":[{"out":"o","op":op,"in":inputs,"config":config}],"outputs":["o"]})
}

fn error(value: &Value) -> Value {
    json!({"status":"error","error":{
        "code":value["code"],"category":value["category"],"phase":value["phase"],
        "remote_effect":value["remote_effect"],"retry":value["retry"]}})
}

#[test]
#[allow(clippy::too_many_lines)] // I nove manifesti attraversano gli stessi ingressi pubblici.
fn matrice_cli_rust() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/equivalenza/casi");
    std::fs::create_dir_all(&root).unwrap();
    let good = fixture::batch(true, "geometry", "EPSG:32632");
    let mut missing = good
        .schema()
        .fields()
        .iter()
        .map(|f| f.as_ref().clone())
        .collect::<Vec<_>>();
    let mut metadata = missing[1].metadata().clone();
    for key in [
        "plenora.geometry.crs_id",
        "plenora.geometry.axis_order",
        "plenora.geometry.srid",
        "ARROW:extension:metadata",
        "plenora.postgres.native_declaration",
    ] {
        metadata.remove(key);
    }
    metadata.insert("plenora.geometry.crs_resolution", "missing");
    missing[1] = missing[1].clone().with_metadata(metadata);
    let missing = plenora_core::arrow::RecordBatch::try_new(
        std::sync::Arc::new(plenora_core::arrow::Schema::new_with_metadata(
            missing,
            good.schema().metadata().clone(),
        )),
        good.columns().to_vec(),
    )
    .unwrap();
    let mut limited = plan(
        "table.sort",
        &json!({"columns":["id"],"ascending":true}),
        false,
    );
    limited["limits"] = json!({"max_input_rows":1});
    let cases = [
        (
            "tabellare",
            plan(
                "table.sort",
                &json!({"columns":["id"],"ascending":true}),
                false,
            ),
            &good,
        ),
        ("binaria", plan("geo.intersection", &json!({}), true), &good),
        (
            "collettiva",
            plan("geo.collect", &json!({"group_by":["id"]}), false),
            &good,
        ),
        (
            "dissolve",
            plan("geo.dissolve", &json!({"group_by":[]}), false),
            &good,
        ),
        (
            "sjoin",
            plan(
                "geo.sjoin",
                &json!({"predicate":"intersects","duplicates":"first"}),
                true,
            ),
            &good,
        ),
        (
            "make_valid",
            plan("geo.make_valid", &json!({}), false),
            &good,
        ),
        ("manifesto_non_valido", json!({"version":999}), &good),
        (
            "crs_mancante",
            plan("geo.centroid", &json!({}), false),
            &missing,
        ),
        ("limite_superato", limited, &good),
    ];
    let mut inventory = Vec::new();
    for (name, manifest, batch) in cases {
        let dir = root.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        let source = dir.join("input.arrow");
        plenora_io::ipc::scrivi(batch, std::fs::File::create(&source).unwrap()).unwrap();
        let path = dir.join("plan.json");
        std::fs::write(&path, manifest.to_string()).unwrap();
        let inputs = [FileIngresso {
            nome: "t".into(),
            percorso: source.clone(),
            formato: None,
        }];
        let mut results = serde_json::Map::new();
        for mode in ["validate", "run"] {
            let destination = dir.join("rust.arrow");
            let rust = api::leggi_piano(&path).and_then(|p: Pipeline| {
                if mode == "validate" {
                    api::valida(&p, &inputs, &Interruzione::default())
                } else {
                    api::esegui(
                        &p,
                        &inputs,
                        &[FileUscita {
                            nome: "o".into(),
                            percorso: destination.clone(),
                            formato: None,
                        }],
                        &OpzioniScrittura {
                            sovrascrivi: true,
                            ..OpzioniScrittura::default()
                        },
                        &Interruzione::default(),
                    )
                }
            });
            let mut cli = Command::new(env!("CARGO_BIN_EXE_plenora-data"));
            cli.arg(mode)
                .arg("--plan")
                .arg(&path)
                .arg("--input")
                .arg(format!("t={}", source.display()));
            if mode == "run" {
                cli.arg("--output")
                    .arg(format!("o={}", dir.join("cli.arrow").display()))
                    .arg("--overwrite");
            }
            let cli = cli.output().unwrap();
            assert!(cli.stderr.is_empty(), "{name}/{mode}: stderr");
            let document: Value = serde_json::from_slice(&cli.stdout).unwrap();
            let canonical = match rust {
                Ok(report) => {
                    assert!(cli.status.success(), "{name}/{mode}: {document}");
                    assert_eq!(document["result"], report, "{name}/{mode}: resoconto");
                    if mode == "run" {
                        assert!(
                            !name.contains("non_valido")
                                && name != "crs_mancante"
                                && name != "limite_superato"
                        );
                        assert_eq!(
                            plenora_io::leggi_tabella(&destination, None, u64::MAX).unwrap(),
                            plenora_io::leggi_tabella(&dir.join("cli.arrow"), None, u64::MAX)
                                .unwrap()
                        );
                    }
                    json!({"status":"ok","result":report})
                }
                Err(e) => {
                    assert!(!cli.status.success(), "{name}/{mode}");
                    assert!(
                        matches!(
                            name,
                            "manifesto_non_valido" | "crs_mancante" | "limite_superato"
                        ),
                        "{name}/{mode}: {e}"
                    );
                    let public = serde_json::to_value(e.public_projection()).unwrap();
                    assert_eq!(error(&document["error"]), error(&public), "{name}/{mode}");
                    error(&public)
                }
            };
            results.insert(mode.into(), canonical);
        }
        std::fs::write(
            dir.join("rust-cli.json"),
            Value::Object(results).to_string(),
        )
        .unwrap();
        inventory.push(name);
    }
    std::fs::write(
        root.join("cases.json"),
        serde_json::to_string(&inventory).unwrap(),
    )
    .unwrap();
}
