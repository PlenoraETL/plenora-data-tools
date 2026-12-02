//! Percorso 6.1 conservato come oracolo differenziale della voce memoria 14.
//!
//! L'uguaglianza e' scritta in forma diversa dal prodotto: ogni geometria si
//! appiattisce in parti (tipo, conteggio, anelli di coordinate) e le due
//! liste si confrontano voce per voce. La normalizzazione resta quella del
//! percorso 6.1.
use super::*;

/// Due scalari uguali: stessi bit (anche gli infiniti), entrambi NaN, oppure
/// entro la tolleranza (che copre anche +0 e -0).
fn vicini(a: f64, b: f64, tolerance: f64) -> bool {
    a.to_bits() == b.to_bits() || (a.is_nan() && b.is_nan()) || (a - b).abs() <= tolerance
}

struct Parte {
    tipo: u8,
    conteggio: usize,
    anelli: Vec<Vec<(f64, f64)>>,
}

fn anello(line: &LineString<f64>) -> Vec<(f64, f64)> {
    line.0.iter().map(|c| (c.x, c.y)).collect()
}

fn anelli_del_poligono(polygon: &Polygon<f64>) -> Vec<Vec<(f64, f64)>> {
    std::iter::once(polygon.exterior())
        .chain(polygon.interiors())
        .map(anello)
        .collect()
}

fn parti(geometry: &Geometry<f64>, out: &mut Vec<Parte>) {
    let parte = |tipo: u8, anelli: Vec<Vec<(f64, f64)>>| Parte {
        tipo,
        conteggio: anelli.len(),
        anelli,
    };
    match geometry {
        Geometry::Point(p) => out.push(parte(1, vec![vec![(p.0.x, p.0.y)]])),
        Geometry::Line(l) => out.push(parte(
            2,
            vec![vec![(l.start.x, l.start.y), (l.end.x, l.end.y)]],
        )),
        Geometry::LineString(l) => out.push(parte(3, vec![anello(l)])),
        Geometry::Polygon(p) => out.push(parte(4, anelli_del_poligono(p))),
        Geometry::MultiPoint(m) => {
            out.push(parte(5, vec![m.0.iter().map(|p| (p.0.x, p.0.y)).collect()]));
        }
        Geometry::MultiLineString(m) => out.push(parte(6, m.0.iter().map(anello).collect())),
        Geometry::MultiPolygon(m) => {
            out.push(Parte {
                tipo: 7,
                conteggio: m.0.len(),
                anelli: Vec::new(),
            });
            for p in &m.0 {
                out.push(parte(4, anelli_del_poligono(p)));
            }
        }
        Geometry::GeometryCollection(c) => {
            out.push(Parte {
                tipo: 8,
                conteggio: c.0.len(),
                anelli: Vec::new(),
            });
            for g in &c.0 {
                parti(g, out);
            }
        }
        Geometry::Rect(r) => out.push(parte(
            9,
            vec![vec![(r.min().x, r.min().y), (r.max().x, r.max().y)]],
        )),
        Geometry::Triangle(t) => out.push(parte(
            10,
            vec![vec![
                (t.v1().x, t.v1().y),
                (t.v2().x, t.v2().y),
                (t.v3().x, t.v3().y),
            ]],
        )),
    }
}

/// Uguaglianza per-coordinate: stesse parti nello stesso ordine, stessi
/// conteggi, coordinate corrispondenti entro la tolleranza.
fn geometry_eq(left: &Geometry<f64>, right: &Geometry<f64>, tolerance: f64) -> bool {
    let (mut a, mut b) = (Vec::new(), Vec::new());
    parti(left, &mut a);
    parti(right, &mut b);
    a.len() == b.len()
        && a.iter().zip(&b).all(|(x, y)| {
            x.tipo == y.tipo
                && x.conteggio == y.conteggio
                && x.anelli.len() == y.anelli.len()
                && x.anelli.iter().zip(&y.anelli).all(|(r, s)| {
                    r.len() == s.len()
                        && r.iter().zip(s).all(|(p, q)| {
                            vicini(p.0, q.0, tolerance) && vicini(p.1, q.1, tolerance)
                        })
                })
        })
}
/// Chiave canonica di uno scalare per l'ordinamento: `-0.0` e' mappato su
/// `+0.0`, coerentemente con la semantica di uguaglianza.
fn canonical_scalar(value: f64) -> f64 {
    if value == 0.0 {
        0.0
    } else {
        value
    }
}

/// Ordine totale deterministico sulle coordinate (x poi y; `total_cmp`
/// rende deterministico anche il caso `NaN`).
fn cmp_coord(left: &Coord<f64>, right: &Coord<f64>) -> Ordering {
    canonical_scalar(left.x)
        .total_cmp(&canonical_scalar(right.x))
        .then_with(|| canonical_scalar(left.y).total_cmp(&canonical_scalar(right.y)))
}

/// Ordine lessicografico su sequenze di coordinate (prefisso piu' corto
/// ordinato prima).
fn cmp_coords(left: &[Coord<f64>], right: &[Coord<f64>]) -> Ordering {
    for (a, b) in left.iter().zip(right.iter()) {
        let ordering = cmp_coord(a, b);
        if ordering != Ordering::Equal {
            return ordering;
        }
    }
    left.len().cmp(&right.len())
}

fn cmp_line_string(left: &LineString<f64>, right: &LineString<f64>) -> Ordering {
    cmp_coords(&left.0, &right.0)
}

fn cmp_polygon(left: &Polygon<f64>, right: &Polygon<f64>) -> Ordering {
    cmp_line_string(left.exterior(), right.exterior()).then_with(|| {
        for (a, b) in left.interiors().iter().zip(right.interiors().iter()) {
            let ordering = cmp_line_string(a, b);
            if ordering != Ordering::Equal {
                return ordering;
            }
        }
        left.interiors().len().cmp(&right.interiors().len())
    })
}

/// Rotazione canonica di una sequenza aperta: si parte dalla prima
/// occorrenza della coordinata minima; a parita' di vertice iniziale si
/// sceglie la rotazione lessicograficamente minima.
fn best_rotation(open: &[Coord<f64>]) -> Vec<Coord<f64>> {
    // La rotazione 0 (la sequenza stessa) e' sempre un candidato valido:
    // l'insieme delle rotazioni non e' mai vuoto per costruzione.
    let mut best: Vec<Coord<f64>> = open.to_vec();
    for start in 1..open.len() {
        let candidate: Vec<Coord<f64>> = open[start..]
            .iter()
            .chain(open[..start].iter())
            .copied()
            .collect();
        if cmp_coords(&candidate, &best) == Ordering::Less {
            best = candidate;
        }
    }
    best
}

/// Canonizzazione di un anello: punto iniziale = vertice minimo,
/// orientamento = sequenza lessicograficamente minima tra i due sensi di
/// percorrenza. L'anello resta chiuso (ultimo vertice = primo) se lo e' in
/// ingresso.
fn normalize_ring(ring: &LineString<f64>) -> LineString<f64> {
    let coords = &ring.0;
    let closed = coords.len() >= 2 && coords.first() == coords.last();
    let open: &[Coord<f64>] = if closed {
        &coords[..coords.len() - 1]
    } else {
        coords
    };
    if open.is_empty() {
        return ring.clone();
    }
    // Stesso anello percorso in senso opposto, a parita' di vertice iniziale.
    let reversed: Vec<Coord<f64>> = std::iter::once(open[0])
        .chain(open[1..].iter().rev().copied())
        .collect();
    let forward = best_rotation(open);
    let backward = best_rotation(&reversed);
    let mut canonical = if cmp_coords(&forward, &backward) == Ordering::Less {
        forward
    } else {
        backward
    };
    if closed {
        canonical.push(canonical[0]);
    }
    LineString(canonical)
}

/// Canonizzazione di una `LineString`: direzione lessicograficamente minima
/// (una linea percorsa al contrario e' la stessa rappresentazione
/// geometrica).
fn normalize_line_string(line: &LineString<f64>) -> LineString<f64> {
    let reversed: Vec<Coord<f64>> = line.0.iter().rev().copied().collect();
    if cmp_coords(&reversed, &line.0) == Ordering::Less {
        LineString(reversed)
    } else {
        line.clone()
    }
}

fn normalize_polygon(polygon: &Polygon<f64>) -> Polygon<f64> {
    let exterior = normalize_ring(polygon.exterior());
    let mut interiors: Vec<LineString<f64>> =
        polygon.interiors().iter().map(normalize_ring).collect();
    interiors.sort_by(cmp_line_string);
    Polygon::new(exterior, interiors)
}

/// Normalizzazione topologica opzionale: rende il confronto
/// insensibile a rappresentazioni equivalenti della stessa geometria.
///
/// Cosa canonizza:
/// - anelli poligonali: punto iniziale canonico (vertice minimo) e
///   orientamento canonico (sequenza lessicograficamente minima);
/// - buchi interni: stessa canonizzazione degli anelli, poi ordinati;
/// - `LineString` e `Line`: direzione canonica;
/// - `MultiPoint` / `MultiLineString` / `MultiPolygon`: componenti
///   canonizzati e ordinati.
///
/// L'ordine dei figli di una `GeometryCollection` eterogenea e' invece
/// preservato, cosi' come `Rect` e `Triangle`. La normalizzazione e' esatta
/// (non dipende dalla tolleranza) ed e' idempotente.
pub(super) fn normalize_geometry(geometry: &Geometry<f64>) -> Geometry<f64> {
    match geometry {
        Geometry::Point(_) | Geometry::Rect(_) | Geometry::Triangle(_) => geometry.clone(),
        Geometry::Line(line) => {
            if cmp_coord(&line.end, &line.start) == Ordering::Less {
                Geometry::Line(geo::Line::new(line.end, line.start))
            } else {
                geometry.clone()
            }
        }
        Geometry::LineString(line) => Geometry::LineString(normalize_line_string(line)),
        Geometry::Polygon(polygon) => Geometry::Polygon(normalize_polygon(polygon)),
        Geometry::MultiPoint(points) => {
            let mut points = points.0.clone();
            points.sort_by(|a, b| cmp_coord(&a.0, &b.0));
            Geometry::MultiPoint(geo::MultiPoint(points))
        }
        Geometry::MultiLineString(lines) => {
            let mut lines: Vec<LineString<f64>> =
                lines.0.iter().map(normalize_line_string).collect();
            lines.sort_by(cmp_line_string);
            Geometry::MultiLineString(geo::MultiLineString(lines))
        }
        Geometry::MultiPolygon(polygons) => {
            let mut polygons: Vec<Polygon<f64>> =
                polygons.0.iter().map(normalize_polygon).collect();
            polygons.sort_by(cmp_polygon);
            Geometry::MultiPolygon(geo::MultiPolygon(polygons))
        }
        Geometry::GeometryCollection(collection) => Geometry::GeometryCollection(
            geo::GeometryCollection(collection.0.iter().map(normalize_geometry).collect()),
        ),
    }
}

/// Uguaglianza geometrica con tolleranza dichiarata.
///
/// Confronto per-coordinate sulla struttura, con normalizzazione topologica
/// opzionale quando `comparison.normalize` e' `true`.
#[must_use]
pub(super) fn geo_equals_with_tolerance(
    left: &Geometry<f64>,
    right: &Geometry<f64>,
    comparison: GeometryComparison,
) -> bool {
    if comparison.normalize {
        geometry_eq(
            &normalize_geometry(left),
            &normalize_geometry(right),
            comparison.tolerance,
        )
    } else {
        geometry_eq(left, right, comparison.tolerance)
    }
}
