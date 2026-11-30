//! Domini pubblici dei riquadri e inversa delle celle UTM sul meridiano centrale.
#![allow(clippy::unwrap_used, clippy::expect_used)]
use plenora_core::crs::riproiezione::utm::inverse_utm_cell_wgs84;
use plenora_core::crs::{GeographicBounds, ProjectedBounds};

#[test]
fn i_riquadri_includono_i_bordi_ma_escludono_esterno_e_non_finiti() {
    let proiettato = ProjectedBounds::new(10.0, 20.0, 30.0, 40.0);
    for (x, y) in [(10.0, 20.0), (30.0, 40.0), (20.0, 30.0)] {
        assert!(proiettato.contains(x, y));
    }
    for (x, y) in [
        (9.0, 30.0),
        (31.0, 30.0),
        (20.0, 19.0),
        (20.0, 41.0),
        (f64::NAN, 30.0),
        (20.0, f64::INFINITY),
    ] {
        assert!(!proiettato.contains(x, y));
    }
    let geografico = GeographicBounds::new(170.0, -10.0, -170.0, 10.0);
    for lon in [170.0, 180.0, -180.0, -170.0] {
        assert!(geografico.contains(lon, 10.0));
    }
    for lon in [0.0, 169.0, -169.0, f64::NAN, f64::INFINITY] {
        assert!(!geografico.contains(lon, 0.0));
    }
    assert!(!geografico.contains(180.0, 11.0));
}

#[test]
fn celle_utm_equatoriali_tornano_sul_meridiano_centrale_in_entrambi_gli_emisferi() {
    for zona in 1_u8..=60 {
        for (nord, northing) in [(true, 0.0), (false, 10_000_000.0)] {
            let (lon, lat) = inverse_utm_cell_wgs84(zona, nord, 500_000.0, northing).unwrap();
            assert!((lon - (f64::from(i16::from(zona) * 6 - 183))).abs() < 1e-10);
            assert!(lat.abs() < 1e-10);
        }
    }
    for (zona, x, y) in [
        (0, 500_000.0, 0.0),
        (61, 500_000.0, 0.0),
        (1, f64::NAN, 0.0),
        (1, 500_000.0, f64::INFINITY),
    ] {
        assert!(matches!(
            inverse_utm_cell_wgs84(zona, true, x, y),
            Err(plenora_core::crs::CrsError::ReprojectionNotConverged)
        ));
    }
}
