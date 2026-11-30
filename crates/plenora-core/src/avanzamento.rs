//! Controllo cooperativo delle scansioni, locale al thread coordinatore.
//! I lavoratori paralleli completano al massimo un sottoblocco prima del controllo.

use std::cell::RefCell;
use std::sync::{atomic::AtomicBool, Arc};
use std::time::Instant;

use crate::{PlenoraError, Result};

/// Numero massimo di righe fra due checkpoint delle scansioni strumentate.
pub const GRANULARITA: usize = 4_096;

/// Avanzamento cumulativo delle visite alle righe nel passo corrente.
/// Una seconda scansione della stessa riga conta come una seconda visita.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Avanzamento {
    pub passo: usize,
    pub righe_elaborate: u64,
}

/// Callback sincrona eseguita dal coordinatore, fuori dai prestiti dello stato.
pub type Osservatore = Arc<dyn Fn(Avanzamento) + Send + Sync>;

struct Stato {
    scadenza: Option<Instant>,
    annullamento: Option<Arc<AtomicBool>>,
    osservatore: Option<Osservatore>,
    evento: Avanzamento,
}

thread_local! {
    static STATO: RefCell<Option<Stato>> = const { RefCell::new(None) };
}

struct Ripristina(Option<Stato>);

impl Drop for Ripristina {
    fn drop(&mut self) {
        STATO.with(|stato| *stato.borrow_mut() = self.0.take());
    }
}

/// Installa il contesto solo durante `esegui`; ripristina anche dopo un panico.
///
/// # Errors
/// Propaga gli errori dell'esecuzione e dei checkpoint.
pub fn nel_passo<T>(
    passo: usize,
    scadenza: Option<Instant>,
    annullamento: Option<Arc<AtomicBool>>,
    osservatore: Option<Osservatore>,
    esegui: impl FnOnce() -> Result<T>,
) -> Result<T> {
    let stato = Stato {
        scadenza,
        annullamento,
        osservatore,
        evento: Avanzamento {
            passo,
            righe_elaborate: 0,
        },
    };
    let precedente = STATO.with(|corrente| corrente.replace(Some(stato)));
    let _ripristina = Ripristina(precedente);
    checkpoint(0)?;
    let risultato = esegui();
    checkpoint(0)?;
    risultato
}

/// Registra righe effettivamente elaborate e controlla scadenza e token.
/// Fuori da un contesto non produce effetti. Zero controlla senza notificare
/// nuovamente un avanzamento invariato.
///
/// # Errors
/// `Timeout` prima di `Cancelled`; `ResourceLimit` se il conteggio trabocca.
pub fn checkpoint(righe: usize) -> Result<()> {
    let notifica = STATO.with(|corrente| -> Result<_> {
        let mut corrente = corrente.borrow_mut();
        let Some(stato) = corrente.as_mut() else {
            return Ok(None);
        };
        crate::tempo::verifica_interruzione(
            stato.scadenza,
            stato.annullamento.as_deref(),
            || PlenoraError::Timeout("scadenza superata durante il passo".into()),
            || PlenoraError::Cancelled("esecuzione annullata durante il passo".into()),
        )?;
        stato.evento.righe_elaborate = stato
            .evento
            .righe_elaborate
            .checked_add(u64::try_from(righe).map_err(|_| {
                PlenoraError::ResourceLimit("conteggio avanzamento non rappresentabile".into())
            })?)
            .ok_or_else(|| PlenoraError::ResourceLimit("overflow conteggio avanzamento".into()))?;
        Ok((righe > 0).then(|| (stato.osservatore.clone(), stato.evento)))
    })?;
    if let Some((Some(osservatore), evento)) = notifica {
        osservatore(evento);
        // Un callback puo' alzare il token: non iniziare il sottoblocco seguente.
        checkpoint(0)?;
    }
    Ok(())
}

/// Indica se il thread deve osservare un controllo o notificare avanzamento.
/// I percorsi paralleli senza propagazione del contesto usano il ramo
/// sequenziale quando questa funzione restituisce true.
#[must_use]
pub fn attivo() -> bool {
    STATO.with(|stato| {
        stato.borrow().as_ref().is_some_and(|s| {
            s.scadenza.is_some() || s.annullamento.is_some() || s.osservatore.is_some()
        })
    })
}

/// Ordinamento instabile in loco, senza scratch, interrompibile anche
/// durante i confronti. Il chiamante aggiunge lo spareggio sull'indice
/// originale quando il contratto richiede stabilita'.
///
/// # Errors
/// Propaga l'errore del comparatore e dei checkpoint, senza inventare un
/// ordinamento per poter proseguire dopo un errore.
pub fn ordina_instabile<T>(
    values: &mut [T],
    mut compare: impl FnMut(&T, &T) -> Result<std::cmp::Ordering>,
) -> Result<()> {
    for root in (0..values.len() / 2).rev() {
        ripara_heap(values, root, &mut compare)?;
    }
    for end in (1..values.len()).rev() {
        checkpoint(1)?;
        values.swap(0, end);
        ripara_heap(&mut values[..end], 0, &mut compare)?;
    }
    Ok(())
}

fn ripara_heap<T>(
    values: &mut [T],
    mut root: usize,
    compare: &mut impl FnMut(&T, &T) -> Result<std::cmp::Ordering>,
) -> Result<()> {
    while root < values.len() / 2 {
        checkpoint(1)?;
        let mut child = 2 * root + 1;
        if child + 1 < values.len() && compare(&values[child], &values[child + 1])?.is_lt() {
            child += 1;
        }
        if !compare(&values[root], &values[child])?.is_lt() {
            break;
        }
        values.swap(root, child);
        root = child;
    }
    Ok(())
}

/// Ordinamento stabile fallibile, senza buffer proporzionali all'ingresso.
///
/// Il merge in loco usa rotazioni controllate: O(n log^2 n) confronti e
/// spostamenti nel caso peggiore, O(log n) stack. Serve quando l'identita'
/// del primo elemento tra chiavi uguali e' parte del risultato.
///
/// # Errors
/// Propaga gli errori del checkpoint e del comparatore.
pub fn ordina_stabile<T>(
    values: &mut [T],
    mut compare: impl FnMut(&T, &T) -> Result<std::cmp::Ordering>,
) -> Result<()> {
    let mut width = 1_usize;
    while width < values.len() {
        for start in (0..values.len()).step_by(width.saturating_mul(2)) {
            let end = start
                .saturating_add(width.saturating_mul(2))
                .min(values.len());
            let middle = width.min(end - start);
            fondi_stabile(&mut values[start..end], middle, &mut compare)?;
        }
        width = width.saturating_mul(2);
    }
    Ok(())
}

fn fondi_stabile<T>(
    values: &mut [T],
    middle: usize,
    compare: &mut impl FnMut(&T, &T) -> Result<std::cmp::Ordering>,
) -> Result<()> {
    checkpoint(0)?;
    if middle == 0 || middle == values.len() {
        return Ok(());
    }
    if values.len() == 2 {
        checkpoint(1)?;
        if compare(&values[1], &values[0])?.is_lt() {
            values.swap(0, 1);
        }
        return Ok(());
    }
    let (first, second) = if middle > values.len() - middle {
        let first = middle / 2;
        let (mut low, mut high) = (middle, values.len());
        while low < high {
            checkpoint(1)?;
            let pivot = low + (high - low) / 2;
            if compare(&values[pivot], &values[first])?.is_lt() {
                low = pivot + 1;
            } else {
                high = pivot;
            }
        }
        (first, low)
    } else {
        let second = middle + (values.len() - middle) / 2;
        let (mut low, mut high) = (0, middle);
        while low < high {
            checkpoint(1)?;
            let pivot = low + (high - low) / 2;
            if compare(&values[second], &values[pivot])?.is_lt() {
                high = pivot;
            } else {
                low = pivot + 1;
            }
        }
        (low, second)
    };
    for (start, end) in [(first, middle), (middle, second), (first, second)] {
        for offset in 0..(end - start) / 2 {
            checkpoint(1)?;
            values.swap(start + offset, end - 1 - offset);
        }
    }
    let split = first + (second - middle);
    fondi_stabile(&mut values[..split], first, compare)?;
    fondi_stabile(&mut values[split..], second - split, compare)
}

/// Materializza un iteratore controllando anche gli elementi null.
///
/// # Errors
/// Gli errori del checkpoint comune.
pub fn raccogli<I: IntoIterator>(iter: I) -> Result<Vec<I::Item>> {
    checkpoint(0)?;
    let iter = iter.into_iter();
    let mut output = Vec::with_capacity(iter.size_hint().0);
    let mut error = None;
    for value in (IterControllato {
        inner: iter,
        error: &mut error,
    }) {
        output.push(value);
    }
    if let Some(error) = error {
        return Err(error);
    }
    Ok(output)
}

#[cfg(test)]
#[deny(clippy::disallowed_methods)]
mod scansioni_tests {
    use super::*;

    #[test]
    fn merge_e_consumatore_infallibile_non_pubblicano_prefissi() {
        use std::sync::atomic::Ordering;
        for stop in [1, 4_096, 4_097] {
            for stable in [false, true] {
                let token = Arc::new(AtomicBool::new(false));
                let cancel = token.clone();
                let mut input: Vec<_> = (0..10_000).rev().collect();
                let result = nel_passo(
                    0,
                    None,
                    Some(token),
                    Some(Arc::new(move |e| {
                        if e.righe_elaborate == stop {
                            cancel.store(true, Ordering::Release);
                        }
                    })),
                    || {
                        if stable {
                            ordina_stabile(&mut input, |a, b| Ok(a.cmp(b)))
                        } else {
                            con_iter(&input, |iter| iter.count())
                                .map(|_| ())
                                .map_err(Into::into)
                        }
                    },
                );
                assert!(matches!(result, Err(PlenoraError::Cancelled(_))));
            }
        }
    }

    #[test]
    fn heap_contro_ordinamento_standard_e_interruzione_interna() {
        use std::sync::atomic::Ordering;
        for len in 0..130 {
            for modulo in [1, 3, 19, 131] {
                let input: Vec<_> = (0..len).map(|i| ((i * 37 + len) % modulo, i)).collect();
                let mut expected = input.clone();
                expected.sort_unstable();
                let mut actual = input.clone();
                ordina_instabile(&mut actual, |a, b| Ok(a.cmp(b))).expect("sort");
                assert_eq!(actual, expected);
                let mut stable = input.clone();
                let mut oracle = input;
                oracle.sort_by_key(|v| v.0);
                ordina_stabile(&mut stable, |a, b| Ok(a.0.cmp(&b.0))).expect("stabile");
                assert_eq!(stable, oracle);
            }
        }
        let token = Arc::new(AtomicBool::new(false));
        let cancel = token.clone();
        let mut values: Vec<_> = (0..10_000).rev().collect();
        let result = nel_passo(
            0,
            None,
            Some(token),
            Some(Arc::new(move |e| {
                if e.righe_elaborate == 4_097 {
                    cancel.store(true, Ordering::Release);
                }
            })),
            || ordina_instabile(&mut values, |a, b| Ok(a.cmp(b))),
        );
        assert!(matches!(result, Err(PlenoraError::Cancelled(_))));
    }
}

/// Errore del checkpoint nei kernel con un proprio enum pubblico.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Interruzione {
    /// Scadenza raggiunta.
    #[error("scadenza superata durante il passo")]
    Scaduta,
    /// Annullamento richiesto.
    #[error("esecuzione annullata durante il passo")]
    Annullata,
    /// Conteggio non rappresentabile.
    #[error("conteggio avanzamento non rappresentabile")]
    Conteggio,
    /// Violazione del contratto del checkpoint.
    #[error("errore interno del checkpoint")]
    Interna,
}

impl From<Interruzione> for PlenoraError {
    fn from(error: Interruzione) -> Self {
        match error {
            Interruzione::Scaduta => Self::Timeout(error.to_string()),
            Interruzione::Annullata => Self::Cancelled(error.to_string()),
            Interruzione::Conteggio => Self::ResourceLimit(error.to_string()),
            Interruzione::Interna => Self::Internal(error.to_string()),
        }
    }
}

const fn interruzione(error: &PlenoraError) -> Interruzione {
    match error {
        PlenoraError::Timeout(_) => Interruzione::Scaduta,
        PlenoraError::Cancelled(_) => Interruzione::Annullata,
        PlenoraError::ResourceLimit(_) => Interruzione::Conteggio,
        _ => Interruzione::Interna,
    }
}

/// Adatta il checkpoint comune agli enum dei kernel senza perdere la categoria.
///
/// # Errors
/// Scadenza, annullamento, overflow del conteggio o errore interno.
pub fn checkpoint_tipizzato(visite: usize) -> std::result::Result<(), Interruzione> {
    checkpoint(visite).map_err(|error| interruzione(&error))
}

/// Controlla il consumo di un iteratore anche quando il consumatore ha
/// un'API infallibile (per esempio una riduzione o una dipendenza).
///
/// Al primo errore l'iteratore termina e il risultato del consumatore
/// viene scartato: nessun risultato parziale puo' uscire dalla guardia.
/// Il lavoro interno del consumatore resta atomico, anche quello successivo
/// all'esaurimento dell'iteratore: la guardia non interrompe una dipendenza
/// che continua a elaborare gli elementi gia' consumati.
///
/// # Errors
/// Gli errori del checkpoint comune, prima dell'eventuale risultato.
pub fn con_iter<I: IntoIterator, T>(
    input: I,
    consume: impl FnOnce(&mut IterControllato<'_, I::IntoIter>) -> T,
) -> std::result::Result<T, Interruzione> {
    checkpoint_tipizzato(0)?;
    let mut error = None;
    let result = consume(&mut IterControllato {
        inner: input.into_iter(),
        error: &mut error,
    });
    if let Some(error) = error {
        return Err(interruzione(&error));
    }
    checkpoint_tipizzato(0)?;
    Ok(result)
}

/// Iteratore prestato esclusivamente dalla guardia `con_iter`.
/// Il consumatore non puo' separarlo dal controllo finale dell'errore.
pub struct IterControllato<'a, I> {
    inner: I,
    error: &'a mut Option<PlenoraError>,
}

impl<I: Iterator> Iterator for IterControllato<'_, I> {
    type Item = I::Item;
    fn next(&mut self) -> Option<Self::Item> {
        if self.error.is_some() {
            return None;
        }
        let value = self.inner.next()?;
        match checkpoint(1) {
            Ok(()) => Some(value),
            Err(error) => {
                *self.error = Some(error);
                None
            }
        }
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        (0, self.inner.size_hint().1)
    }
}

/// Elenco statico delle operazioni instradate dal runner attraverso il
/// checkpoint comune. Il test di enumerazione lo confronta con CATALOG;
/// una nuova registrazione deve esplicitamente entrare anche qui.
pub const KERNEL_CON_CHECKPOINT: &[&str] = &[
    "geo.affine_transform",
    "geo.area",
    "geo.bearing",
    "geo.boundary",
    "geo.bounds_extractor",
    "geo.buffer",
    "geo.centroid",
    "geo.clean_topology",
    "geo.clip",
    "geo.cluster_dbscan",
    "geo.collect",
    "geo.concave_hull",
    "geo.convex_hull",
    "geo.count_points_in_polygons",
    "geo.coverage_validate",
    "geo.delaunay",
    "geo.densify",
    "geo.difference",
    "geo.dissolve",
    "geo.distance",
    "geo.envelope",
    "geo.explode",
    "geo.frechet_distance",
    "geo.from_coords",
    "geo.from_wkt",
    "geo.generate_grid",
    "geo.geodesic_area",
    "geo.geodesic_distance",
    "geo.geodesic_line_length",
    "geo.geometry_accessors",
    "geo.geometry_diagnostics",
    "geo.hausdorff_distance",
    "geo.haversine_distance",
    "geo.intersection",
    "geo.length",
    "geo.line_builder",
    "geo.line_interpolate_point",
    "geo.line_locate_point",
    "geo.line_merge",
    "geo.line_substring",
    "geo.make_valid",
    "geo.nearest",
    "geo.overlay",
    "geo.perimeter",
    "geo.point_on_surface",
    "geo.polygon_builder",
    "geo.polygonize",
    "geo.predicate_contains",
    "geo.predicate_contains_properly",
    "geo.predicate_covered_by",
    "geo.predicate_covers",
    "geo.predicate_crosses",
    "geo.predicate_disjoint",
    "geo.predicate_equals_topo",
    "geo.predicate_intersects",
    "geo.predicate_overlaps",
    "geo.predicate_touches",
    "geo.predicate_within",
    "geo.reproject",
    "geo.rotate",
    "geo.scale",
    "geo.shared_paths",
    "geo.simplify",
    "geo.sjoin",
    "geo.snap",
    "geo.snap_to_grid",
    "geo.split",
    "geo.subdivide",
    "geo.symmetric_difference",
    "geo.to_wkt",
    "geo.translate",
    "geo.union",
    "geo.vertex_count",
    "geo.voronoi",
    "geo.within",
    "table.add_row_number",
    "table.aggregate",
    "table.align_schema",
    "table.anti_join",
    "table.asof_join",
    "table.assert_cardinality",
    "table.assert_foreign_key",
    "table.assert_metadata",
    "table.assert_not_null",
    "table.assert_range",
    "table.assert_regex",
    "table.assert_schema",
    "table.assert_unique",
    "table.bin",
    "table.coalesce",
    "table.concat",
    "table.concat_by_name",
    "table.concat_columns",
    "table.conditional",
    "table.cross_join",
    "table.date_add",
    "table.date_diff",
    "table.date_extract",
    "table.date_format",
    "table.dedup_advanced",
    "table.distinct",
    "table.drop_columns",
    "table.except",
    "table.explode",
    "table.expression",
    "table.fill_na",
    "table.filter",
    "table.flatten_json",
    "table.formula",
    "table.fuzzy_join",
    "table.hmac_sha256",
    "table.intersect",
    "table.join",
    "table.limit",
    "table.lookup",
    "table.mask_data",
    "table.md5_hash",
    "table.melt",
    "table.pivot",
    "table.reconcile",
    "table.rename",
    "table.reorder_columns",
    "table.replace",
    "table.rolling_window",
    "table.sample",
    "table.select_columns",
    "table.semi_join",
    "table.sha256_hash",
    "table.sort",
    "table.split_column",
    "table.stable_fingerprint",
    "table.statistics",
    "table.string_extract",
    "table.string_length",
    "table.string_pad",
    "table.table_diff",
    "table.text_normalize",
    "table.timezone_convert",
    "table.top_n",
    "table.transpose",
    "table.type_cast",
    "table.union_distinct",
    "table.unnest",
    "table.uuid_generator",
    "table.validate_rules",
    "table.window_function",
];

/// Checkpoint del dispatch, anche per operazioni vuote o solo di schema.
///
/// # Errors
/// Errore interno per un kernel senza registrazione; errori del checkpoint.
pub fn checkpoint_kernel(id: &str) -> Result<()> {
    if !KERNEL_CON_CHECKPOINT.contains(&id) {
        return Err(PlenoraError::Internal(
            "kernel senza registrazione del checkpoint".into(),
        ));
    }
    checkpoint(0)
}

#[cfg(test)]
#[deny(clippy::disallowed_methods)]
mod enumerazione_tests {
    use super::*;
    use std::sync::atomic::Ordering;

    #[test]
    fn tutti_i_kernel_registrati_passano_dal_checkpoint() {
        let mut expected: Vec<_> = crate::catalog::CATALOG.iter().map(|op| op.id).collect();
        expected.sort_unstable();
        assert_eq!(KERNEL_CON_CHECKPOINT, expected);
        for id in KERNEL_CON_CHECKPOINT {
            let token = Arc::new(AtomicBool::new(false));
            let cancel = token.clone();
            let result = nel_passo(0, None, Some(token), None, || {
                cancel.store(true, Ordering::Release);
                checkpoint_kernel(id)
            });
            assert!(matches!(result, Err(PlenoraError::Cancelled(_))), "{id}");
        }
        assert!(matches!(
            checkpoint_kernel("kernel_inesistente"),
            Err(PlenoraError::Internal(_))
        ));
    }
}

/// Ordinamento stabile per kernel con errori tipizzati, senza scratch.
///
/// # Errors
/// Restituisce l'interruzione del checkpoint comune.
pub fn ordina<T>(
    values: &mut [T],
    mut compare: impl FnMut(&T, &T) -> std::cmp::Ordering,
) -> std::result::Result<(), Interruzione> {
    ordina_stabile(values, |a, b| Ok(compare(a, b))).map_err(|error| interruzione(&error))
}
