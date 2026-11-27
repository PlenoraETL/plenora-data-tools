//! Filtro dimensionale successivo alla riparazione, senza modificare il noder.

use geo::{CoordsIter, Geometry, MultiLineString, MultiPoint, MultiPolygon};
use plenora_core::{PlenoraError, Result};
use serde::{Deserialize, Serialize};

/// Parti conservate da `make_valid`; assente equivale a `Tutte`.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Mantieni {
    /// Conserva anche le parti collassate, come il comportamento storico.
    #[default]
    Tutte,
    /// Conserva la dimensione del tipo d'ingresso (massima nelle collezioni).
    TipoIngresso,
}

/// Conteggi di componenti atomiche non vuote scartate, senza dati delle celle.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize)]
pub struct PartiScartate {
    /// Componenti puntuali.
    pub points: u64,
    /// Componenti lineari.
    pub lines: u64,
    /// Componenti areali (un poligono con i suoi buchi conta uno).
    pub areas: u64,
}

impl PartiScartate {
    /// Accumula senza saturare i conteggi.
    ///
    /// # Errors
    /// `ResourceLimit` se un conteggio supera `u64`.
    pub(super) fn aggiungi(&mut self, altra: Self) -> Result<()> {
        let somma = |a: u64, b: u64| {
            a.checked_add(b).ok_or_else(|| {
                PlenoraError::ResourceLimit("make_valid: conteggio parti scartate oltre u64".into())
            })
        };
        *self = Self {
            points: somma(self.points, altra.points)?,
            lines: somma(self.lines, altra.lines)?,
            areas: somma(self.areas, altra.areas)?,
        };
        Ok(())
    }
}

fn dimensione(g: &Geometry<f64>) -> Option<u8> {
    match g {
        Geometry::Point(_) | Geometry::MultiPoint(_) => Some(0),
        Geometry::Line(_) | Geometry::LineString(_) | Geometry::MultiLineString(_) => Some(1),
        Geometry::Polygon(_)
        | Geometry::MultiPolygon(_)
        | Geometry::Rect(_)
        | Geometry::Triangle(_) => Some(2),
        Geometry::GeometryCollection(c) => c.iter().filter_map(dimensione).max(),
    }
}

/// Filtra l'esito gia' riparato, visitando anche Multi e collezioni annidate.
/// Zero parti produce Multi vuota, una parte il tipo semplice, molte Multi.
/// Una collezione d'ingresso vuota conserva l'esito vuoto.
pub(super) fn filtra(
    ingresso: &Geometry<f64>,
    esito: Geometry<f64>,
) -> Result<(Geometry<f64>, PartiScartate)> {
    let Some(dim) = dimensione(ingresso) else {
        return Ok((esito, PartiScartate::default()));
    };
    let mut pila = vec![esito];
    let (mut punti, mut linee, mut aree) = (Vec::new(), Vec::new(), Vec::new());
    let mut perse = PartiScartate::default();
    while let Some(g) = pila.pop() {
        match g {
            Geometry::GeometryCollection(c) => pila.extend(c.0.into_iter().rev()),
            Geometry::MultiPoint(c) => pila.extend(c.0.into_iter().rev().map(Geometry::Point)),
            Geometry::MultiLineString(c) => {
                pila.extend(c.0.into_iter().rev().map(Geometry::LineString));
            }
            Geometry::MultiPolygon(c) => pila.extend(c.0.into_iter().rev().map(Geometry::Polygon)),
            g if g.coords_count() == 0 => {}
            Geometry::Point(p) if dim == 0 => punti.push(p),
            Geometry::LineString(l) if dim == 1 => linee.push(l),
            Geometry::Polygon(p) if dim == 2 => aree.push(p),
            g => {
                let perdita = match dimensione(&g) {
                    Some(0) => PartiScartate {
                        points: 1,
                        ..PartiScartate::default()
                    },
                    Some(1) => PartiScartate {
                        lines: 1,
                        ..PartiScartate::default()
                    },
                    Some(2) => PartiScartate {
                        areas: 1,
                        ..PartiScartate::default()
                    },
                    _ => {
                        return Err(PlenoraError::Internal(
                            "make_valid: dimensione non classificata".into(),
                        ))
                    }
                };
                perse.aggiungi(perdita)?;
            }
        }
    }
    let risultato = match dim {
        0 => {
            if punti.len() == 1 {
                Geometry::Point(punti.remove(0))
            } else {
                Geometry::MultiPoint(MultiPoint(punti))
            }
        }
        1 => {
            if linee.len() == 1 {
                Geometry::LineString(linee.remove(0))
            } else {
                Geometry::MultiLineString(MultiLineString(linee))
            }
        }
        _ => {
            if aree.len() == 1 {
                Geometry::Polygon(aree.remove(0))
            } else {
                Geometry::MultiPolygon(MultiPolygon(aree))
            }
        }
    };
    Ok((risultato, perse))
}

#[cfg(test)]
#[deny(clippy::disallowed_methods)]
mod tests {
    use super::*;
    use geo::{GeometryCollection, LineString, Point, Polygon};

    fn parti() -> [Geometry<f64>; 3] {
        [
            Point::new(0.0, 0.0).into(),
            LineString::from(vec![(0.0, 0.0), (1.0, 1.0)]).into(),
            Polygon::new(
                LineString::from(vec![(0.0, 0.0), (2.0, 0.0), (0.0, 2.0), (0.0, 0.0)]),
                vec![],
            )
            .into(),
        ]
    }

    #[test]
    fn dimensioni_per_zero_una_molte_parti_e_collezioni_miste() {
        let atomiche = parti();
        for (dim, input) in atomiche.iter().enumerate() {
            for quante in [0, 1, 3] {
                let mut contenuto = vec![input.clone(); quante];
                for (altra, g) in atomiche.iter().enumerate() {
                    if altra != dim {
                        contenuto.push(g.clone());
                    }
                }
                let mista = Geometry::GeometryCollection(GeometryCollection(vec![
                    Geometry::GeometryCollection(GeometryCollection(contenuto)),
                    Geometry::MultiPoint(MultiPoint(vec![])),
                    Geometry::MultiLineString(MultiLineString(vec![])),
                    Geometry::MultiPolygon(MultiPolygon(vec![])),
                ]));
                let (output, perse) = filtra(input, mista).expect("filtro");
                assert_eq!(
                    [perse.points, perse.lines, perse.areas],
                    std::array::from_fn(|i| u64::from(i != dim))
                );
                let attesa = if quante == 1 {
                    input.clone()
                } else {
                    match input {
                        Geometry::Point(p) => Geometry::MultiPoint(MultiPoint(vec![*p; quante])),
                        Geometry::LineString(l) => {
                            Geometry::MultiLineString(MultiLineString(vec![l.clone(); quante]))
                        }
                        Geometry::Polygon(p) => {
                            Geometry::MultiPolygon(MultiPolygon(vec![p.clone(); quante]))
                        }
                        _ => panic!("fixture atomica"),
                    }
                };
                assert_eq!(output, attesa);
                let multi_input = match input {
                    Geometry::Point(p) => Geometry::MultiPoint(MultiPoint(vec![*p])),
                    Geometry::LineString(l) => {
                        Geometry::MultiLineString(MultiLineString(vec![l.clone()]))
                    }
                    Geometry::Polygon(p) => Geometry::MultiPolygon(MultiPolygon(vec![p.clone()])),
                    _ => panic!("fixture atomica"),
                };
                assert_eq!(
                    filtra(&multi_input, output.clone()).expect("multi").0,
                    output
                );
            }
        }
    }

    #[test]
    fn ingresso_misto_dimensione_massima_e_conteggio_atomico() {
        let [p, l, a] = parti();
        let input =
            Geometry::GeometryCollection(GeometryCollection(vec![p.clone(), l.clone(), a.clone()]));
        let result = filtra(&input, input.clone()).expect("mista");
        assert_eq!(
            result,
            (
                a,
                PartiScartate {
                    points: 1,
                    lines: 1,
                    areas: 0
                }
            )
        );
        let Geometry::Point(p) = p else {
            panic!("punto")
        };
        let Geometry::LineString(l) = l else {
            panic!("linea")
        };
        let output = Geometry::GeometryCollection(GeometryCollection(vec![
            Geometry::MultiPoint(MultiPoint(vec![p, p])),
            Geometry::MultiLineString(MultiLineString(vec![l.clone(), l])),
        ]));
        let (empty, counts) = filtra(&input, output).expect("collasso");
        assert_eq!(empty, Geometry::MultiPolygon(MultiPolygon(vec![])));
        assert_eq!(
            counts,
            PartiScartate {
                points: 2,
                lines: 2,
                areas: 0
            }
        );
        let vuota = Geometry::GeometryCollection(GeometryCollection(vec![]));
        assert_eq!(
            filtra(&vuota, vuota.clone()).expect("vuota"),
            (vuota, PartiScartate::default())
        );
    }

    #[test]
    fn overflow_conteggi_esplicito_e_atomico() {
        for dim in 0..3 {
            let mut counts = PartiScartate {
                points: u64::MAX,
                lines: u64::MAX,
                areas: u64::MAX,
            };
            let before = counts;
            let other = PartiScartate {
                points: u64::from(dim == 0),
                lines: u64::from(dim == 1),
                areas: u64::from(dim == 2),
            };
            assert!(matches!(
                counts.aggiungi(other),
                Err(PlenoraError::ResourceLimit(_))
            ));
            assert_eq!(counts, before);
        }
    }
}
