//! Opzioni del join spaziale sopra il kernel delle coppie esistente.

use crate::analyze::config::{SJoinConfig, SJoinPredicate, SpatialDuplicates, SpatialJoinType};
use crate::margine::MargineMemoria;
use crate::spatial_join::{JoinPair, SpatialJoinError};
use geo::Geometry;
use plenora_core::{PlenoraError, Result};

mod distanza;

/// Configurazione e indici destri conservati dall'analisi del contratto.
#[derive(Debug)]
pub struct PreparedSJoin {
    pub config: SJoinConfig,
    pub right_indices: Vec<usize>,
}

/// Coppia pubblicata: la destra manca solo nelle righe senza match del left join.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SpatialMatch {
    pub left: u64,
    pub right: Option<u64>,
}

/// Valida combinazioni di opzioni prima dei dati.
///
/// # Errors
/// `InvalidPlan` per distanza mancante/non finita/negativa o opzioni inapplicabili.
pub fn validate_config(config: &SJoinConfig) -> Result<()> {
    let distance_ok = match (config.predicate, config.distance) {
        (SJoinPredicate::Topological(_), None) => true,
        (SJoinPredicate::Distance(_), Some(d)) => d.is_finite() && d >= 0.0,
        _ => false,
    };
    if !distance_ok
        || (!config.include_right
            && (config.right_prefix.is_some() || config.right_suffix.is_some()))
    {
        return Err(PlenoraError::InvalidPlan(
            "geo.sjoin: combinazione di parametri non valida".into(),
        ));
    }
    Ok(())
}

/// Indici e nomi degli attributi destri; geometrie destre escluse.
///
/// # Errors
/// `InvalidPlan` per collisioni residue, incluso l'indice di provenienza.
pub fn right_fields(
    left: &plenora_core::arrow::Schema,
    right: &plenora_core::arrow::Schema,
    config: &SJoinConfig,
) -> Result<Vec<(usize, String)>> {
    validate_config(config)?;
    if !config.include_right {
        return Ok(Vec::new());
    }
    let mut names: std::collections::BTreeSet<String> =
        left.fields().iter().map(|f| f.name().clone()).collect();
    names.insert("__right_index".into());
    let mut output = Vec::new();
    for (index, field) in right.fields().iter().enumerate() {
        if plenora_core::contract::arrow_metadata::field_declares_wkb_geometry(field) {
            continue;
        }
        let name = if left.index_of(field.name()).is_ok() {
            format!(
                "{}{}{}",
                config.right_prefix.as_deref().unwrap_or(""),
                field.name(),
                config.right_suffix.as_deref().unwrap_or("_right")
            )
        } else {
            field.name().clone()
        };
        if name.is_empty() || !names.insert(name.clone()) {
            return Err(PlenoraError::InvalidPlan(
                "geo.sjoin: collisione nei nomi di uscita".into(),
            ));
        }
        output.push((index, name));
    }
    Ok(output)
}

/// Join completo, ordinato per indice sinistro e poi destro.
/// `first` sceglie il minimo indice destro; i null non fanno match.
///
/// # Errors
/// Rifiuti dei predicati, della validazione OGC, del limite di coppie/memoria,
/// della distanza esatta e dell'interruzione cooperativa.
pub fn spatial_join_complete(
    left: &[Option<Geometry<f64>>],
    right: &[Option<Geometry<f64>>],
    config: &SJoinConfig,
    max_rows: u64,
    margin: MargineMemoria,
) -> Result<Vec<SpatialMatch>> {
    validate_config(config)?;
    for geometry in left.iter().chain(right) {
        plenora_core::avanzamento::checkpoint(1)?;
        if let Some(geometry) = geometry {
            crate::valida_ogc(geometry)?;
        }
    }
    spatial_join_complete_validated(left, right, config, max_rows, margin)
}

/// [`spatial_join_complete`] su geometrie **gia' verificate OGC** e config
/// gia' validata ([`validate_config`]) dal chiamante: la fase di verifica
/// del runner.
///
/// # Errors
///
/// Come [`spatial_join_complete`], senza i rifiuti di config e OGC.
pub fn spatial_join_complete_validated(
    left: &[Option<Geometry<f64>>],
    right: &[Option<Geometry<f64>>],
    config: &SJoinConfig,
    max_rows: u64,
    margin: MargineMemoria,
) -> Result<Vec<SpatialMatch>> {
    if max_rows == 0 {
        return Err(PlenoraError::InvalidPlan("geo.sjoin: limite nullo".into()));
    }
    let pair_limit = max_rows;
    let pairs = match config.predicate {
        SJoinPredicate::Topological(predicate) if config.duplicates == SpatialDuplicates::First => {
            first_topological(left, right, predicate, max_rows, margin)?
        }
        SJoinPredicate::Topological(predicate) => {
            crate::spatial_join::spatial_join_nullable_validated_con_margine(
                left, right, predicate, pair_limit, margin,
            )
            .map_err(|error| errore_join(&error))?
        }
        SJoinPredicate::Distance(_) => distanza::pairs(
            left,
            right,
            config
                .distance
                .ok_or_else(|| PlenoraError::InvalidPlan("geo.sjoin: distanza assente".into()))?,
            pair_limit,
            margin,
            config.duplicates == SpatialDuplicates::First,
        )?,
    };
    let pair_bytes = u64::try_from(pairs.capacity())
        .unwrap_or(u64::MAX)
        .saturating_mul(std::mem::size_of::<JoinPair>() as u64);
    margin
        .verifica(pair_bytes)
        .map_err(|_| PlenoraError::ResourceLimit("geo.sjoin: margine coppie superato".into()))?;
    complete_pairs(
        left.len(),
        &pairs,
        config,
        max_rows,
        margin.con_byte(margin.byte_disponibili() - pair_bytes),
    )
}

fn complete_pairs(
    left_len: usize,
    pairs: &[JoinPair],
    config: &SJoinConfig,
    max_rows: u64,
    margin: MargineMemoria,
) -> Result<Vec<SpatialMatch>> {
    let mut output = Vec::new();
    let mut cursor = 0;
    for row in 0..left_len {
        plenora_core::avanzamento::checkpoint(0)?;
        let left = u64::try_from(row).map_err(|_| {
            PlenoraError::ResourceLimit("geo.sjoin: indice non rappresentabile".into())
        })?;
        let start = cursor;
        while cursor < pairs.len() && pairs[cursor].left == left {
            plenora_core::avanzamento::checkpoint(1)?;
            cursor += 1;
        }
        let end = if config.duplicates == SpatialDuplicates::First {
            (start + 1).min(cursor)
        } else {
            cursor
        };
        let count = if start == cursor && config.join_type == SpatialJoinType::Left {
            1
        } else {
            end - start
        };
        let total = output
            .len()
            .checked_add(count)
            .ok_or_else(|| PlenoraError::ResourceLimit("geo.sjoin: overflow righe".into()))?;
        let total = u64::try_from(total).map_err(|_| {
            PlenoraError::ResourceLimit("geo.sjoin: righe non rappresentabili".into())
        })?;
        if total > max_rows {
            return Err(PlenoraError::ResourceLimit(
                "geo.sjoin: limite righe superato".into(),
            ));
        }
        margin
            .verifica(total.saturating_mul(
                margin.byte_per_risultato(4 * std::mem::size_of::<SpatialMatch>() as u64),
            ))
            .map_err(|_| {
                PlenoraError::ResourceLimit("geo.sjoin: margine memoria superato".into())
            })?;
        if start == cursor && count == 1 {
            output.push(SpatialMatch { left, right: None });
        }
        for pair in &pairs[start..end] {
            plenora_core::avanzamento::checkpoint(1)?;
            output.push(SpatialMatch {
                left,
                right: Some(pair.right),
            });
        }
        plenora_core::avanzamento::checkpoint(1)?;
    }
    Ok(output)
}

fn errore_join(error: &SpatialJoinError) -> PlenoraError {
    let message = format!("geo.sjoin: {error}");
    match error {
        SpatialJoinError::Avanzamento(error) => (*error).into(),
        SpatialJoinError::PairLimitExceeded { .. } | SpatialJoinError::MargineMemoria(_) => {
            PlenoraError::ResourceLimit(message)
        }
        SpatialJoinError::CalcoloNonConcluso(_)
        | SpatialJoinError::ValidazioneNonConclusa(_)
        | SpatialJoinError::Internal(_) => PlenoraError::Internal(message),
        SpatialJoinError::IndexOverflow
        | SpatialJoinError::InvalidPairLimit
        | SpatialJoinError::NonFiniteCoordinate { .. }
        | SpatialJoinError::InvalidGeometry { .. } => PlenoraError::InvalidPlan(message),
    }
}

fn first_topological(
    left: &[Option<Geometry<f64>>],
    right: &[Option<Geometry<f64>>],
    predicate: crate::spatial_join::JoinPredicate,
    limit: u64,
    margin: MargineMemoria,
) -> Result<Vec<JoinPair>> {
    let mut output = Vec::new();
    let mut work = 0_usize;
    for (i, lhs) in left.iter().enumerate() {
        plenora_core::avanzamento::checkpoint(1)?;
        if lhs.is_none() {
            continue;
        }
        for (j, rhs) in right.iter().enumerate() {
            plenora_core::avanzamento::checkpoint(1)?;
            if work >= 1_000_000 {
                return Err(PlenoraError::ResourceLimit(
                    "geo.sjoin first: limite candidati superato".into(),
                ));
            }
            work += 1;
            if rhs.is_none() {
                continue;
            }
            let held = u64::try_from(output.capacity())
                .unwrap_or(u64::MAX)
                .saturating_mul(std::mem::size_of::<JoinPair>() as u64);
            margin.verifica(held).map_err(|_| {
                PlenoraError::ResourceLimit("geo.sjoin first: margine coppie superato".into())
            })?;
            let remaining = margin.con_byte(margin.byte_disponibili() - held);
            let matches = crate::spatial_join::spatial_join_nullable_validated_con_margine(
                std::slice::from_ref(lhs),
                std::slice::from_ref(rhs),
                predicate,
                1,
                remaining,
            )
            .map_err(|error| errore_join(&error))?;
            if !matches.is_empty() {
                let count = u64::try_from(output.len()).unwrap_or(u64::MAX);
                if count >= limit || count >= margin.risultati_massimi(64) {
                    return Err(PlenoraError::ResourceLimit(
                        "geo.sjoin first: limite coppie superato".into(),
                    ));
                }
                output.push(JoinPair {
                    left: u64::try_from(i).map_err(|_| {
                        PlenoraError::ResourceLimit("geo.sjoin: indice non rappresentabile".into())
                    })?,
                    right: u64::try_from(j).map_err(|_| {
                        PlenoraError::ResourceLimit("geo.sjoin: indice non rappresentabile".into())
                    })?,
                });
                break;
            }
        }
        plenora_core::avanzamento::checkpoint(1)?;
    }
    Ok(output)
}

#[cfg(test)]
#[deny(clippy::disallowed_methods)]
mod tests {
    use super::*;
    use geo::{
        GeometryCollection, LineString, MultiLineString, MultiPoint, MultiPolygon, Point, Polygon,
    };
    use serde_json::json;

    // Si entra direttamente nella fase: la validazione iniziale non puo'
    // mascherare un checkpoint mancante nella ricerca o materializzazione.
    fn annulla_durante<T>(stop: u64, esegui: impl FnOnce() -> Result<T>) {
        use plenora_core::avanzamento::nel_passo;
        use std::sync::{
            atomic::{AtomicBool, AtomicU64, Ordering},
            Arc,
        };
        let token = Arc::new(AtomicBool::new(false));
        let cancel = token.clone();
        let ultimo = Arc::new(AtomicU64::new(0));
        let ricevuto = ultimo.clone();
        let result = nel_passo(
            7,
            None,
            Some(token),
            Some(Arc::new(move |evento| {
                assert_eq!(evento.passo, 7);
                assert!(
                    evento.righe_elaborate
                        > ricevuto.swap(evento.righe_elaborate, Ordering::SeqCst)
                );
                if evento.righe_elaborate >= stop {
                    cancel.store(true, Ordering::SeqCst);
                }
            })),
            esegui,
        );
        assert!(matches!(result, Err(PlenoraError::Cancelled(_))));
        assert_eq!(ultimo.load(Ordering::SeqCst), stop);
    }

    #[test]
    fn checkpoint_validazione_include_i_null() {
        let config = serde_json::from_value(json!({"predicate":"intersects"})).expect("config");
        let rows = vec![None; 8_200];
        for stop in [1, 4_096, 4_097, 8_199] {
            annulla_durante(stop, || {
                spatial_join_complete(&rows, &[], &config, 10_000, MargineMemoria::byte(u64::MAX))
            });
        }
    }

    #[test]
    fn checkpoint_first_dentro_una_sola_riga_sinistra() {
        let left = [Some(Geometry::Point(Point::new(0., 0.)))];
        let right = vec![None; 8_200];
        for stop in [1, 4_096, 4_097, 8_199] {
            annulla_durante(stop, || {
                first_topological(
                    &left,
                    &right,
                    crate::spatial_join::JoinPredicate::Intersects,
                    10_000,
                    MargineMemoria::byte(u64::MAX),
                )
            });
        }
        annulla_durante(4_097, || {
            first_topological(
                &right,
                &[],
                crate::spatial_join::JoinPredicate::Intersects,
                10_000,
                MargineMemoria::byte(u64::MAX),
            )
        });
    }

    #[test]
    fn checkpoint_dwithin_dentro_una_sola_riga_sinistra() {
        let left = [Some(Geometry::Point(Point::new(0., 0.)))];
        let right = vec![None; 8_200];
        for stop in [1, 4_096, 4_097, 8_199] {
            annulla_durante(stop, || {
                distanza::pairs(
                    &left,
                    &right,
                    0.,
                    10_000,
                    MargineMemoria::byte(u64::MAX),
                    false,
                )
            });
        }
    }

    #[test]
    fn checkpoint_duplicati_dentro_una_sola_riga_sinistra() {
        let config = serde_json::from_value(json!({"predicate":"intersects"})).expect("config");
        let pairs: Vec<_> = (0..8_200)
            .map(|right| JoinPair { left: 0, right })
            .collect();
        // Prima scansione degli indici, poi materializzazione dei duplicati.
        for stop in [4_096, 8_200, 8_201, 12_297] {
            annulla_durante(stop, || {
                complete_pairs(1, &pairs, &config, 10_000, MargineMemoria::byte(u64::MAX))
            });
        }
    }

    #[test]
    fn first_non_materializza_i_duplicati_e_conta_le_capacita() {
        let point = Some(Geometry::Point(Point::new(0., 0.)));
        let config = serde_json::from_value(json!({"predicate":"intersects","duplicates":"first"}))
            .expect("config");
        let right = vec![point.clone(); 10_000];
        let result = spatial_join_complete(
            std::slice::from_ref(&point),
            &right,
            &config,
            1,
            MargineMemoria::byte(160),
        )
        .expect("un match");
        assert_eq!(
            result,
            vec![SpatialMatch {
                left: 0,
                right: Some(0)
            }]
        );
        let error = spatial_join_complete(&[point], &right, &config, 1, MargineMemoria::byte(159))
            .expect_err("capacita vive");
        assert_eq!(error.category(), plenora_core::ErrorCategory::ResourceLimit);
    }

    #[test]
    fn predicati_tipi_join_e_duplicati() {
        let polygon = Polygon::new(
            LineString::from(vec![(0., 0.), (4., 0.), (4., 4.), (0., 4.), (0., 0.)]),
            vec![],
        );
        let line = LineString::from(vec![(-1., 2.), (5., 2.)]);
        let types = vec![
            Some(Geometry::Point(Point::new(2., 2.))),
            Some(Geometry::LineString(line.clone())),
            Some(Geometry::Polygon(polygon.clone())),
            Some(Geometry::MultiPoint(MultiPoint(vec![
                Point::new(2., 2.),
                Point::new(8., 8.),
            ]))),
            Some(Geometry::MultiLineString(MultiLineString(vec![line]))),
            Some(Geometry::MultiPolygon(MultiPolygon(vec![polygon]))),
            Some(Geometry::GeometryCollection(GeometryCollection(vec![
                Geometry::Point(Point::new(2., 2.)),
            ]))),
            None,
        ];
        let right: Vec<_> = types.iter().chain(&types).cloned().collect();
        for predicate in [
            "intersects",
            "contains",
            "within",
            "touches",
            "overlaps",
            "crosses",
            "dwithin",
        ] {
            let legacy = serde_json::from_value(json!(if predicate == "dwithin" {
                "intersects"
            } else {
                predicate
            }))
            .expect("predicato");
            let expected =
                crate::spatial_join::spatial_join_nullable(&types, &right, legacy, 10_000)
                    .expect("oracolo");
            for kind in ["inner", "left"] {
                for duplicates in ["first", "all"] {
                    let mut value =
                        json!({"predicate":predicate,"join_type":kind,"duplicates":duplicates});
                    if predicate == "dwithin" {
                        value["distance"] = json!(0.0);
                    }
                    let config = serde_json::from_value(value).expect("config");
                    let mut oracle = Vec::new();
                    for row in 0..types.len() {
                        let row = u64::try_from(row).expect("indice");
                        let matches: Vec<_> =
                            expected.iter().filter(|pair| pair.left == row).collect();
                        if matches.is_empty() && kind == "left" {
                            oracle.push(SpatialMatch {
                                left: row,
                                right: None,
                            });
                        }
                        let limit = if duplicates == "first" {
                            1
                        } else {
                            matches.len()
                        };
                        oracle.extend(matches.into_iter().take(limit).map(|pair| SpatialMatch {
                            left: row,
                            right: Some(pair.right),
                        }));
                    }
                    assert_eq!(
                        spatial_join_complete(
                            &types,
                            &right,
                            &config,
                            10_000,
                            MargineMemoria::ILLIMITATO
                        )
                        .expect("join"),
                        oracle
                    );
                }
            }
        }
    }

    #[test]
    fn distanza_inclusiva_esatta_e_sottorappresentabile() {
        for (point, threshold, expected) in [
            ((3., 4.), 5.0_f64, true),
            ((3., 4.), 5.0_f64.next_down(), false),
            ((3., 4.), 5.0_f64.next_up(), true),
            ((f64::from_bits(1), 0.), 0., false),
            ((f64::from_bits(1), 0.), f64::from_bits(1), true),
        ] {
            let config =
                serde_json::from_value(json!({"predicate":"dwithin","distance":threshold}))
                    .expect("config");
            let left = [Some(Geometry::Point(Point::new(0., 0.)))];
            let right = [Some(Geometry::Point(Point::new(point.0, point.1)))];
            let pairs =
                spatial_join_complete(&left, &right, &config, 10, MargineMemoria::ILLIMITATO)
                    .expect("distanza");
            assert_eq!(!pairs.is_empty(), expected);
        }
    }
}
