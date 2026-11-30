//! Promesse numeriche ai limiti: conversioni esatte e ordine senza overflow.
#![allow(clippy::unwrap_used, clippy::expect_used)]
#[macro_use]
#[path = "../../../tests/comune/esito.rs"]
mod esito;
use plenora_core::arrow::array::{
    ArrayRef, Decimal128Array, Int64Array, TimestampNanosecondArray, UInt64Array,
};
use plenora_core::{ErrorCategory, ErrorPhase};
use plenora_kernels_table::{
    compare_decimal128, compare_decimal128_values, compare_i128, exact_f64_from_decimal128,
    scalar_as_f64, NumericBound,
};
use std::cmp::Ordering::{Equal, Greater, Less};
use std::sync::Arc;

#[test]
fn conversione_scalare_non_arrotonda_interi_tempi_o_decimali() {
    let arrays: Vec<(ArrayRef, [Option<f64>; 2])> = vec![
        (
            Arc::new(Int64Array::from(vec![
                Some(1_i64 << 53),
                None,
                Some((1_i64 << 53) + 1),
            ])),
            [Some(9_007_199_254_740_992.0), None],
        ),
        (
            Arc::new(UInt64Array::from(vec![
                Some(1_u64 << 63),
                None,
                Some(u64::MAX),
            ])),
            [Some(9_223_372_036_854_775_808.0), None],
        ),
        (
            Arc::new(TimestampNanosecondArray::from(vec![
                Some(1_i64 << 53),
                None,
                Some((1_i64 << 53) + 1),
            ])),
            [Some(9_007_199_254_740_992.0), None],
        ),
        (
            Arc::new(
                Decimal128Array::from(vec![Some(5), None, Some(1)])
                    .with_precision_and_scale(2, 1)
                    .unwrap(),
            ),
            [Some(0.5), None],
        ),
    ];
    for (array, attesi) in arrays {
        plenora_core::valida_arrow::array(array.as_ref()).unwrap();
        for (row, atteso) in attesi.into_iter().enumerate() {
            assert_eq!(
                scalar_as_f64(array.as_ref(), row)
                    .unwrap()
                    .map(f64::to_bits),
                atteso.map(f64::to_bits)
            );
        }
        assert_rifiuto!(
            scalar_as_f64(array.as_ref(), 2),
            ErrorCategory::Schema,
            ErrorPhase::Validate
        );
    }
}

#[test]
fn scala_decimale_non_rende_esatto_un_valore_arrotondato() {
    // 5 * (2^53 + 1) / 10 non e' un double, pur essendo un decimale valido.
    assert_eq!(exact_f64_from_decimal128(45_035_996_273_704_965, 1), None);
    assert_eq!(exact_f64_from_decimal128(i128::MAX, -1), None);
    assert_eq!(exact_f64_from_decimal128(1, 55), None);
    assert_eq!(
        exact_f64_from_decimal128(0, i8::MIN).map(f64::to_bits),
        Some(0.0_f64.to_bits())
    );
    // 2^126 * 10 e' esatto, anche se il prodotto intermedio non entra in i128.
    assert_eq!(
        exact_f64_from_decimal128(1_i128 << 126, -1).map(f64::to_bits),
        Some((5.0 * 2.0_f64.powi(127)).to_bits())
    );
}

#[test]
fn ordine_decimale_conserva_il_segno_anche_quando_il_riscalaggio_trabocca() {
    let grande = 10_i128.pow(38) - 1;
    for (left, ls, right, rs, atteso) in [
        (grande, -38, grande, 38, Greater),
        (-grande, -38, -grande, 38, Less),
        (grande, 38, grande, -38, Less),
        (-grande, 38, -grande, -38, Greater),
        (0, -38, 0, 38, Equal),
    ] {
        assert_eq!(compare_decimal128_values(left, ls, right, rs), atteso);
    }
    for (value, scale, bound, atteso) in [
        (grande, 38, 2.0, Less),
        (-grande, 38, -2.0, Greater),
        (grande, -38, 2.0, Greater),
        (-grande, -38, -2.0, Less),
        (1, -1, 10.0, Equal),
        (1, 1, f64::INFINITY, Less),
        (1, 1, f64::NEG_INFINITY, Greater),
    ] {
        assert_eq!(
            compare_decimal128(value, scale, NumericBound::F64(bound)),
            Some(atteso)
        );
    }
    assert_eq!(
        compare_i128(i128::MIN, NumericBound::I64(i64::MIN)),
        Some(Less)
    );
    assert_eq!(
        compare_i128(i128::MAX, NumericBound::U64(u64::MAX)),
        Some(Greater)
    );
    assert_eq!(
        compare_i128(
            12,
            NumericBound::Decimal {
                unscaled: 120,
                scale: 1
            }
        ),
        Some(Equal)
    );
}

#[test]
fn ordine_totale_mette_nan_dopo_ogni_numero_e_unifica_gli_zeri() {
    use plenora_kernels_table::ordine_esatto;
    let nan = NumericBound::F64(f64::NAN);
    for numero in [
        NumericBound::I64(i64::MIN),
        NumericBound::U64(u64::MAX),
        NumericBound::F64(f64::NEG_INFINITY),
        NumericBound::F64(f64::INFINITY),
    ] {
        assert_eq!(ordine_esatto(nan, numero), Greater);
        assert_eq!(ordine_esatto(numero, nan), Less);
    }
    assert_eq!(ordine_esatto(nan, NumericBound::F64(-f64::NAN)), Equal);
    assert_eq!(
        ordine_esatto(NumericBound::F64(-0.0), NumericBound::F64(0.0)),
        Equal
    );
}
