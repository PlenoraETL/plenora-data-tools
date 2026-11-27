//! Distanza planare inclusiva senza arrotondare il confronto con la soglia.
//! Ogni binary64 finito e' un intero in unita' 2^-1074. Per un segmento
//! si confronta la distanza quadrata razionale senza divisioni o radici.

use crate::margine::MargineMemoria;
use crate::predicates::{PredicateError, SpatialPredicate};
use crate::spatial_join::JoinPair;
use geo::{Coord, CoordsIter, Geometry, Line, LinesIter};
use num_bigint::BigInt;
use plenora_core::{PlenoraError, Result};

const MAX_WORK: usize = 1_000_000;
const MAX_COORDS: usize = 4_096;

fn step(work: &mut usize) -> Result<()> {
    plenora_core::avanzamento::checkpoint(1)?;
    if *work >= MAX_WORK {
        return Err(PlenoraError::ResourceLimit(
            "geo.sjoin dwithin: limite di lavoro superato".into(),
        ));
    }
    *work += 1;
    Ok(())
}

fn integer(value: f64) -> Result<BigInt> {
    if !value.is_finite() {
        return Err(PlenoraError::InvalidPlan(
            "geo.sjoin dwithin: coordinata non finita".into(),
        ));
    }
    let bits = value.to_bits();
    let exponent = usize::try_from((bits >> 52) & 0x7ff).map_err(|_| {
        PlenoraError::Internal("geo.sjoin dwithin: esponente non rappresentabile".into())
    })?;
    let mantissa = (bits & ((1_u64 << 52) - 1)) | if exponent == 0 { 0 } else { 1_u64 << 52 };
    let value = BigInt::from(mantissa) << exponent.saturating_sub(1);
    Ok(if bits >> 63 == 0 { value } else { -value })
}

fn point_distance(a: Coord<f64>, b: Coord<f64>, threshold: &BigInt) -> Result<bool> {
    let x = integer(a.x)? - integer(b.x)?;
    let y = integer(a.y)? - integer(b.y)?;
    Ok(&x * &x + &y * &y <= *threshold)
}

fn segment_distance(point: Coord<f64>, line: Line<f64>, threshold: &BigInt) -> Result<bool> {
    let vx = integer(line.end.x)? - integer(line.start.x)?;
    let vy = integer(line.end.y)? - integer(line.start.y)?;
    let wx = integer(point.x)? - integer(line.start.x)?;
    let wy = integer(point.y)? - integer(line.start.y)?;
    let dot = &vx * &wx + &vy * &wy;
    let vv = &vx * &vx + &vy * &vy;
    if dot <= BigInt::from(0) {
        return point_distance(point, line.start, threshold);
    }
    if dot >= vv {
        return point_distance(point, line.end, threshold);
    }
    let ww = &wx * &wx + &wy * &wy;
    Ok(ww * &vv - &dot * &dot <= threshold * vv)
}

type Components = (Vec<Coord<f64>>, Vec<Line<f64>>);

fn components(geometry: &Geometry<f64>) -> Result<Components> {
    let mut points: Vec<_> = geometry.coords_iter().take(MAX_COORDS + 1).collect();
    if points.len() > MAX_COORDS {
        return Err(PlenoraError::ResourceLimit(
            "geo.sjoin dwithin: limite coordinate per geometria".into(),
        ));
    }
    let mut lines = Vec::new();
    let mut pending = vec![geometry];
    let mut visited = 0;
    while let Some(geometry) = pending.pop() {
        plenora_core::avanzamento::checkpoint(1)?;
        visited += 1;
        if visited > MAX_COORDS || pending.len() > MAX_COORDS {
            return Err(PlenoraError::ResourceLimit(
                "geo.sjoin dwithin: limite componenti".into(),
            ));
        }
        match geometry {
            Geometry::Point(_) | Geometry::MultiPoint(_) => {}
            Geometry::Line(g) => lines.push(*g),
            Geometry::LineString(g) => lines.extend(g.lines_iter()),
            Geometry::Polygon(g) => lines.extend(g.lines_iter()),
            Geometry::MultiLineString(g) => lines.extend(g.lines_iter()),
            Geometry::MultiPolygon(g) => lines.extend(g.lines_iter()),
            Geometry::Rect(g) => lines.extend(g.lines_iter()),
            Geometry::Triangle(g) => lines.extend(g.lines_iter()),
            Geometry::GeometryCollection(g) => {
                if g.0.len() > MAX_COORDS {
                    return Err(PlenoraError::ResourceLimit(
                        "geo.sjoin dwithin: limite componenti".into(),
                    ));
                }
                pending.extend(&g.0);
            }
        }
        if lines.len() > MAX_COORDS {
            return Err(PlenoraError::ResourceLimit(
                "geo.sjoin dwithin: limite segmenti".into(),
            ));
        }
    }
    // Include i quattro vertici dei Rect, anche se CoordsIter ne espone solo due.
    for line in &lines {
        plenora_core::avanzamento::checkpoint(1)?;
        points.extend([line.start, line.end]);
    }
    Ok((points, lines))
}

fn within(
    left: &Geometry<f64>,
    right: &Geometry<f64>,
    threshold: &BigInt,
    work: &mut usize,
    margin: MargineMemoria,
) -> Result<bool> {
    let (lp, ls) = components(left)?;
    let (rp, rs) = components(right)?;
    if lp.is_empty() || rp.is_empty() {
        return Ok(false);
    }
    // Una geometria interna a un'area ha distanza zero anche senza bordi vicini.
    if crate::predicates::relate_matrix_with_limits(
        left,
        right,
        crate::predicates::RelateLimits {
            max_reserved_bytes: margin.byte_disponibili(),
            ..crate::predicates::RelateLimits::default()
        },
        None,
    )
    .map_err(|error| predicate_error(&error))?
    .evaluate(SpatialPredicate::Intersects)
    {
        return Ok(true);
    }
    for &a in &lp {
        for &b in &rp {
            step(work)?;
            if point_distance(a, b, threshold)? {
                return Ok(true);
            }
        }
        for &b in &rs {
            step(work)?;
            if segment_distance(a, b, threshold)? {
                return Ok(true);
            }
        }
    }
    for &b in &rp {
        for &a in &ls {
            step(work)?;
            if segment_distance(b, a, threshold)? {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

pub(super) fn pairs(
    left: &[Option<Geometry<f64>>],
    right: &[Option<Geometry<f64>>],
    distance: f64,
    limit: u64,
    margin: MargineMemoria,
    first: bool,
) -> Result<Vec<JoinPair>> {
    // Due buffer di componenti limitati e temporanei BigInt, oltre alle coppie.
    const SCRATCH: u64 = 1_048_576;
    margin.verifica(SCRATCH).map_err(|_| {
        PlenoraError::ResourceLimit("geo.sjoin dwithin: margine scratch insufficiente".into())
    })?;
    let margin = margin.con_byte(margin.byte_disponibili() - SCRATCH);
    let distance = integer(distance)?;
    let threshold = &distance * &distance;
    let mut work = 0;
    let mut output = Vec::new();
    for (i, left) in left.iter().enumerate() {
        if let Some(left) = left {
            for (j, right) in right.iter().enumerate() {
                step(&mut work)?;
                if let Some(right) = right {
                    if within(
                        left,
                        right,
                        &threshold,
                        &mut work,
                        margin.con_byte(
                            margin.byte_disponibili().saturating_sub(
                                u64::try_from(output.len())
                                    .unwrap_or(u64::MAX)
                                    .saturating_mul(margin.byte_per_risultato(64)),
                            ),
                        ),
                    )? {
                        let count = u64::try_from(output.len()).map_err(|_| {
                            PlenoraError::ResourceLimit(
                                "geo.sjoin dwithin: conteggio non rappresentabile".into(),
                            )
                        })?;
                        if count >= limit || count >= margin.risultati_massimi(64) {
                            return Err(PlenoraError::ResourceLimit(
                                "geo.sjoin dwithin: limite coppie o memoria superato".into(),
                            ));
                        }
                        output.push(JoinPair {
                            left: u64::try_from(i).map_err(|_| {
                                PlenoraError::ResourceLimit(
                                    "geo.sjoin dwithin: indice non rappresentabile".into(),
                                )
                            })?,
                            right: u64::try_from(j).map_err(|_| {
                                PlenoraError::ResourceLimit(
                                    "geo.sjoin dwithin: indice non rappresentabile".into(),
                                )
                            })?,
                        });
                        if first {
                            break;
                        }
                    }
                }
            }
        }
        plenora_core::avanzamento::checkpoint(1)?;
    }
    Ok(output)
}

fn predicate_error(error: &PredicateError) -> PlenoraError {
    let message = format!("geo.sjoin dwithin: {error}");
    match error {
        PredicateError::WorkLimit
        | PredicateError::ReservationLimit
        | PredicateError::AllocationFailed => PlenoraError::ResourceLimit(message),
        PredicateError::Cancelled => PlenoraError::Cancelled(message),
        PredicateError::DeadlineExceeded => PlenoraError::Timeout(message),
        PredicateError::CalcoloNonConcluso(_) | PredicateError::ValidazioneNonConclusa(_) => {
            PlenoraError::Internal(message)
        }
        PredicateError::UnsupportedGeometry
        | PredicateError::AccuracyUnproven
        | PredicateError::InvalidRoundedTopology => PlenoraError::Unsupported(message),
        PredicateError::NonFiniteCoordinate { .. } | PredicateError::InvalidGeometry { .. } => {
            PlenoraError::InvalidPlan(message)
        }
    }
}

#[cfg(test)]
#[deny(clippy::disallowed_methods)]
mod tests {
    use super::*;

    #[test]
    fn proiezione_razionale_segmento_ed_estremi() {
        let line = Line::new((0., 0.), (4., 0.));
        for (point, distance, expected) in [
            ((2., 3.), 3.0_f64, true),
            ((2., 3.), 3.0_f64.next_down(), false),
            ((-3., 4.), 5.0, true),
            ((7., 4.), 5.0, true),
            ((2., 0.), 0.0, true),
        ] {
            let d = integer(distance).expect("soglia");
            assert_eq!(
                segment_distance(Coord::from(point), line, &(&d * &d)).expect("confronto"),
                expected
            );
        }
        let tiny = f64::from_bits(1);
        let d = integer(tiny).expect("subnormale");
        assert!(segment_distance(
            Coord::from((tiny, tiny)),
            Line::new((0., 0.), (tiny, 0.)),
            &(&d * &d)
        )
        .expect("subnormale"));
    }
}
