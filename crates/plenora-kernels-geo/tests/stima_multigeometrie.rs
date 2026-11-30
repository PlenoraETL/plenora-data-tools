//! La stima dichiarata conta anche componenti e anelli delle multigeometrie.
use geo::{Geometry, GeometryCollection, LineString, MultiLineString, MultiPolygon, Polygon};
use plenora_kernels_geo::memory_estimate::estimate_geometry_native_bytes;

#[test]
fn multigeometrie_e_collection_contano_tutti_i_componenti_e_i_buchi() {
    let line = LineString::from(vec![(0.0, 0.0), (1.0, 1.0)]);
    let lines = Geometry::MultiLineString(MultiLineString(vec![line.clone(), line]));
    let shell = LineString::from(vec![
        (0.0, 0.0),
        (4.0, 0.0),
        (4.0, 4.0),
        (0.0, 4.0),
        (0.0, 0.0),
    ]);
    let hole = LineString::from(vec![
        (1.0, 1.0),
        (1.0, 2.0),
        (2.0, 2.0),
        (2.0, 1.0),
        (1.0, 1.0),
    ]);
    let polygons = Geometry::MultiPolygon(MultiPolygon(vec![
        Polygon::new(shell.clone(), vec![]),
        Polygon::new(shell, vec![hole]),
    ]));
    // Euristica pubblica: 16 byte per XY, 24 per vettore, 32 per nodo.
    // Due linee: 4 XY, tre vettori, un nodo. Due poligoni: 15 XY,
    // sei vettori (componenti, anelli esterni e interni), un nodo.
    assert_eq!(estimate_geometry_native_bytes(&lines), 168);
    assert_eq!(estimate_geometry_native_bytes(&polygons), 416);
    let collection = Geometry::GeometryCollection(GeometryCollection(vec![lines, polygons]));
    assert_eq!(estimate_geometry_native_bytes(&collection), 640);
}
