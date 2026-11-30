//! Suite breve: fixture del benchmark di validazione, una warmup e sette campioni.
#[allow(dead_code)]
#[path = "bench_validazione_multipoligoni.rs"]
mod fixture;

use geo::{Geometry, LineString, Polygon};
use plenora_kernels_geo::extensions::collect_geometries;
use plenora_kernels_geo::rust_backend::{make_valid_geometry, precision::Precision, RepairMethod};
use plenora_kernels_geo::spatial_join::{spatial_join, JoinPredicate};
use plenora_kernels_geo::topology::{polygon_overlay, OverlayMode};
use std::{hint::black_box, time::Instant};

fn misura<T>(nome: &str, mut operazione: impl FnMut() -> T) {
    black_box(operazione());
    let mut campioni = Vec::new();
    for _ in 0..7 {
        let inizio = Instant::now();
        for _ in 0..100 {
            black_box(operazione());
        }
        campioni.push(inizio.elapsed().as_secs_f64() / 100.0);
    }
    campioni.sort_by(f64::total_cmp);
    println!(
        "{}",
        serde_json::json!({"scenario": nome, "repetitions": 7,
        "median_seconds": campioni[3], "samples_seconds": campioni})
    );
}

fn main() {
    let geometrie: Vec<_> = fixture::reticolo(100)
        .into_iter()
        .map(Geometry::Polygon)
        .collect();
    let wkb: Vec<_> = geometrie
        .iter()
        .map(|g| plenora_kernels_geo::arrow_adapter::encode_geometry(g).expect("WKB"))
        .collect();
    let opzionali: Vec<_> = geometrie.iter().cloned().map(Some).collect();
    let (batch, config) = fixture::tabella_dissolve(100);
    let precisione = Precision::new(0.01).expect("precisione");
    let limiti = plenora_kernels_table::Limits::default();
    let farfalla = Geometry::Polygon(Polygon::new(
        LineString::from(vec![(0., 0.), (2., 2.), (0., 2.), (2., 0.), (0., 0.)]),
        vec![],
    ));
    misura("geo_unario", || {
        wkb.iter()
            .map(|b| {
                plenora_kernels_geo::transform_wkb(plenora_kernels_geo::Operation::Centroid, b)
                    .expect("centroid")
            })
            .collect::<Vec<_>>()
    });
    misura("geo_binario", || {
        polygon_overlay(
            &geometrie,
            &geometrie,
            OverlayMode::Intersection,
            100_000,
            100_000,
            precisione,
        )
        .expect("overlay")
    });
    misura("geo_collettivo", || {
        collect_geometries(&opzionali).expect("collect")
    });
    misura("dissolve", || {
        plenora_kernels_geo::dissolve::dissolve_by_fields(&batch, 0, &config, precisione, &limiti)
            .expect("dissolve")
    });
    misura("sjoin", || {
        spatial_join(&geometrie, &geometrie, JoinPredicate::Intersects, 100_000).expect("sjoin")
    });
    misura("make_valid", || {
        make_valid_geometry(&farfalla, RepairMethod::Linework, true, precisione)
            .expect("make_valid")
    });
}
