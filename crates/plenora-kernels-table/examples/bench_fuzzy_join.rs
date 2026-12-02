//! Benchmark autonomo per il kernel `table.fuzzy_join`.
//!
//! Fixture deterministica (seed logico 42, LCG): anagrafica destra di nomi
//! sintetici "puliti" e anagrafica sinistra con errori di battitura
//! (trasposizione/sostituzione di un carattere), scenario tipico di
//! riconciliazione per similarita' testuale.
//!
//! Uso: `bench_fuzzy_join <left_rows> <right_rows> <repetitions>`
//! (default 100000 10000 3). Emette una riga JSON per
//! scenario con mediana dei tempi, righe/s e peak RSS (`VmHWM`).

#[path = "comune/mod.rs"]
mod comune;

use comune::lcg::Lcg;
use comune::nomi::{name_of, typo};

use comune::run_scenario;

use std::sync::Arc;

use plenora_core::arrow::array::{Int64Array, RecordBatch, StringArray};
use plenora_core::arrow::schema::{DataType, Field, Schema};
use plenora_kernels_table::fuzzy::{fuzzy_join, FuzzyJoin};
use plenora_kernels_table::Limits;
use serde_json::json;

fn table(rows: usize, names: &[String], payload_prefix: i64) -> RecordBatch {
    let payload = (0..rows)
        .map(|row| Some(payload_prefix + i64::try_from(row).unwrap_or(0)))
        .collect::<Vec<_>>();
    RecordBatch::try_new(
        Arc::new(Schema::new(vec![
            Field::new("name", DataType::Utf8, false),
            Field::new("payload", DataType::Int64, true),
        ])),
        vec![
            Arc::new(StringArray::from(names.to_vec())),
            Arc::new(Int64Array::from(payload)),
        ],
    )
    .expect("fixture")
}

fn config(metric: &str, blocking: &str) -> FuzzyJoin {
    serde_json::from_value(json!({
        "left_key": "name",
        "right_key": "name",
        "metric": metric,
        "threshold": 0.85,
        "blocking": blocking,
        // Prefissi di 2 caratteri su ~30 sillabe iniziali: blocchi da
        // qualche centinaio di righe sul lato destro.
        "max_candidates": 2_000,
    }))
    .expect("config benchmark")
}

fn main() {
    let left_rows = comune::argomenti::intero_positivo_arg(1, "left_rows", 100_000);
    let right_rows = comune::argomenti::intero_positivo_arg(2, "right_rows", 10_000);
    let repetitions = comune::argomenti::intero_positivo_arg(3, "repetitions", 3);
    let limits = Limits {
        max_rows: 1_000_000_000,
        ..Limits::default()
    };

    // Destra: nomi puliti (con possibili duplicati, come nelle anagrafiche).
    let clean: Vec<String> = (0..right_rows)
        .map(|row| name_of(u64::try_from(row).unwrap_or(0)))
        .collect();
    // Sinistra: ogni riga deriva da un nome destro con un errore di battitura.
    let mut lcg = Lcg::seeded();
    let dirty: Vec<String> = (0..left_rows)
        .map(|row| {
            // Bound evidente: below(n) < n e n = right_rows deriva da usize,
            // quindi il risultato rientra in usize.
            #[allow(clippy::cast_possible_truncation)]
            let source = &clean[lcg.below(right_rows as u64) as usize];
            if lcg.below(4) == 0 {
                source.clone() // ~25% gia' puliti
            } else {
                typo(source, u64::try_from(row).unwrap_or(0))
            }
        })
        .collect();
    let left = table(left_rows, &dirty, 0);
    let right = table(right_rows, &clean, 1_000_000);

    run_scenario("fuzzy_jaro_winkler_prefix", left_rows, repetitions, || {
        fuzzy_join(&left, &right, &config("jaro_winkler", "prefix"), &limits)
            .expect("fuzzy jaro_winkler")
    });
    run_scenario("fuzzy_levenshtein_prefix", left_rows, repetitions, || {
        fuzzy_join(&left, &right, &config("levenshtein", "prefix"), &limits)
            .expect("fuzzy levenshtein")
    });
    run_scenario("fuzzy_jaro_winkler_soundex", left_rows, repetitions, || {
        fuzzy_join(&left, &right, &config("jaro_winkler", "soundex"), &limits)
            .expect("fuzzy soundex")
    });
}
