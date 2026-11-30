//! Contratti pubblici del catalogo: uguaglianza e hashing dei fattori.
use plenora_core::catalog::ExpansionConstraint;
use std::collections::HashSet;

#[test]
fn i_vincoli_sono_chiavi_distinte_e_custom_conserva_i_bit() {
    use ExpansionConstraint::{Custom, LeftRelative, MaxRelative, RightRelative, SumRelative};
    let valori = [
        SumRelative,
        LeftRelative,
        RightRelative,
        MaxRelative,
        Custom(1.0),
        Custom(0.0),
        Custom(-0.0),
        Custom(f64::from_bits(0x7ff8_0000_0000_0001)),
        Custom(f64::from_bits(0x7ff8_0000_0000_0002)),
    ];
    let mut insieme = HashSet::new();
    for valore in valori {
        assert!(insieme.insert(valore));
        assert!(!insieme.insert(valore));
        assert!(insieme.contains(&valore));
    }
    assert_eq!(insieme.len(), 9);
}
