//! Lettura e scrittura dei formati Arrow/Parquet su 10000 interi fissi.
use plenora_core::arrow::{
    array::{Int64Array, RecordBatch},
    DataType, Field, Schema,
};
use plenora_io::{leggi_tabella, scrivi_tabella, OpzioniScrittura};
use std::{hint::black_box, sync::Arc, time::Instant};

fn misura<T>(nome: &str, mut operazione: impl FnMut() -> T) {
    black_box(operazione());
    let mut campioni = Vec::new();
    for _ in 0..7 {
        let inizio = Instant::now();
        let uscita = operazione();
        campioni.push(inizio.elapsed().as_secs_f64());
        black_box(uscita);
    }
    campioni.sort_by(f64::total_cmp);
    println!(
        "{}",
        serde_json::json!({"scenario": nome, "repetitions": 7,
        "median_seconds": campioni[3], "samples_seconds": campioni})
    );
}

fn main() {
    let batch = RecordBatch::try_new(
        Arc::new(Schema::new(vec![Field::new("id", DataType::Int64, false)])),
        vec![Arc::new(Int64Array::from_iter_values(0..10_000))],
    )
    .expect("fixture");
    let directory = tempfile::tempdir().expect("directory");
    for formato in ["arrow", "parquet"] {
        let path = directory.path().join(format!("fixture.{formato}"));
        let opzioni = OpzioniScrittura::default();
        misura(&format!("{formato}_write"), || {
            scrivi_tabella(&batch, &path, &opzioni).expect("scrittura");
            std::fs::remove_file(&path).expect("cleanup");
        });
        scrivi_tabella(&batch, &path, &opzioni).expect("fixture su disco");
        misura(&format!("{formato}_read"), || {
            leggi_tabella(&path, None, u64::MAX).expect("lettura")
        });
    }
}
