//! Nomi sintetici e refusi deterministici per i bench del fuzzy join.
use super::lcg::Lcg;

const SYLLABLES: &[&str] = &[
    "mar", "ros", "ber", "lan", "gio", "van", "fer", "col", "ric", "fra", "gal", "ben", "pas",
    "lom", "tre", "vis", "zan", "qui", "dor", "mel", "nar", "fos", "bru", "car", "sil", "tam",
    "ver", "oni", "etti", "ini",
];

/// Nome sintetico da tre sillabe (lettera iniziale maiuscola).
pub fn name_of(seed: u64) -> String {
    let mut lcg = Lcg::con_seme(seed.wrapping_add(1));
    // Bound evidente: below(n) < n e n = SYLLABLES.len() deriva da usize,
    // quindi il risultato rientra in usize.
    #[allow(clippy::cast_possible_truncation)]
    let pick = |lcg: &mut Lcg| SYLLABLES[lcg.below(SYLLABLES.len() as u64) as usize];
    let first = pick(&mut lcg);
    let mut name = String::with_capacity(12);
    let mut chars = first.chars();
    if let Some(head) = chars.next() {
        name.extend(head.to_uppercase());
    }
    name.push_str(chars.as_str());
    name.push_str(pick(&mut lcg));
    name.push_str(pick(&mut lcg));
    name
}

/// Errore di battitura deterministico: trasposizione di due caratteri
/// adiacenti o sostituzione con una lettera vicina.
pub fn typo(name: &str, seed: u64) -> String {
    let mut lcg = Lcg::con_seme(seed.wrapping_add(7));
    let mut chars: Vec<char> = name.chars().collect();
    if chars.len() < 2 {
        return name.to_owned();
    }
    // Bound evidente: below(n) < n e n = chars.len() - 1 deriva da usize,
    // quindi il risultato rientra in usize.
    #[allow(clippy::cast_possible_truncation)]
    let position = lcg.below((chars.len() - 1) as u64) as usize;
    if lcg.below(2) == 0 {
        chars.swap(position, position + 1);
    } else {
        let replacement = (b'a' + u8::try_from(lcg.below(26)).unwrap_or(0)) as char;
        chars[position + 1] = replacement;
    }
    chars.into_iter().collect()
}
