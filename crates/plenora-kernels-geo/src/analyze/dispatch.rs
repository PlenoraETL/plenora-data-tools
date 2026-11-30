//! Dispatcher per forma di risultato: validazione dei parametri delle
//! trasformazioni 1:1, inferenza delle op "unarie" con secondo operando da
//! config e dispatcher esaustivi per le arieta' unaria e binaria.

use plenora_core::arrow::{DataType, Field};
use plenora_core::catalog::OperationDescriptor;
use plenora_core::contract::FieldOrigin;
use plenora_core::contract::{
    ContractCrs, ContractProperties, DataContract, FieldAllocator, GeometryColumnContract,
    GeometryType, GeometryTypesProperty, TypesDeclaration,
};
use plenora_core::crs::{validate_requirement, ResolvedCrs};
use plenora_core::{PlenoraError, Result};
use serde_json::Value;

use super::config::{
    AffineTransformConfig, BufferConfig, CleanTopologyConfig, ConcaveHullConfig, DensifyConfig,
    EmptyConfig, LineInterpolatePointConfig, LineSubstringConfig, NearestConfig, OtherWkbConfig,
    OutputColumnConfig, OverlayConfig, PolygonizeConfig, RotateConfig, SJoinConfig, ScaleConfig,
    SimplifyConfig, SnapToGridConfig, SplitConfig, TranslateConfig, VoronoiConfig,
};
use super::helpers::{
    crs_requirement, ensure_finite, ensure_name_free, ensure_non_negative, ensure_positive,
    ensure_ratio, invalid_param, merge_schema_metadata, output_fields, output_name, parse_config,
    rebuild, require_identifiable_geometry, require_xy_dimensions, short_id, validate_other_wkb,
    with_geometry_types, with_geometry_types_property, with_schema_metadata,
};
use super::measures::{
    analyze_bounds, analyze_diagnostics, analyze_geometry_accessors, analyze_line_locate_point,
    analyze_measure,
};
use super::producers::{
    analyze_add_column, analyze_collect, analyze_expand, analyze_geometry_only, analyze_snap,
    analyze_subdivide, with_geometry_nullability,
};
use super::quality::{analyze_cluster_dbscan, analyze_coverage_validate, analyze_shared_paths};
use super::{
    CLASS_COLUMN, COUNT_COLUMN, DISTANCE_COLUMN, LEFT_INDEX_COLUMN, RIGHT_INDEX_COLUMN,
    WITHIN_COLUMN, WKT_COLUMN,
};

// ---------------------------------------------------------------------------
// Validazione parametri per gruppo di operazioni.
// ---------------------------------------------------------------------------

/// Il controllo del CRS risolto, in validazione del piano e mai a meta'
/// esecuzione.
///
/// Una colonna con CRS non risolto attraversa le op senza `CrsRequirement` e
/// si ferma qui, quando la tocca un'op che dichiara il requisito. L'errore e'
/// `PlenoraError::Crs` e il messaggio distingue `Missing` (nessun CRS
/// dichiarato: mai un CRS inventato) da `DeclaredUnresolved` (la colonna
/// dichiara un'incoerenza che solo il piano puo' risolvere).
pub(in crate::analyze) fn require_resolved_crs<'a>(
    op: &str,
    geometry: &'a GeometryColumnContract,
) -> Result<&'a ResolvedCrs> {
    match &geometry.crs {
        ContractCrs::Resolved(crs) | ContractCrs::ResolvedByDecision(crs) => Ok(crs),
        ContractCrs::Missing => Err(PlenoraError::Crs(format!(
            "{op}: colonna geometria `{}`: nessun CRS dichiarato in alcuna \
             rappresentazione accettata",
            geometry.name
        ))),
        ContractCrs::DeclaredUnresolved { .. } => Err(PlenoraError::Crs(format!(
            "{op}: colonna geometria `{}`: la colonna dichiara un'incoerenza CRS \
             non risolta (`declared_unresolved`); la risoluzione richiede una \
             decisione esplicita nel piano",
            geometry.name
        ))),
    }
}

/// Le misure geodetiche (`geodesic_distance`, `geodesic_line_length`,
/// `geodesic_area`, `bearing`, `haversine_distance`) si calcolano
/// sull'ellissoide del datum del CRS della colonna: un CRS che non lo porta
/// (risolto dal chiamante, fuori tabella) si rifiuta qui, in validazione,
/// con `Crs` (`ELLIPSOID_REQUIRED`), mai con un ripiego su WGS 84.
pub(in crate::analyze) fn require_geodetic_ellipsoid(op: &str, crs: &ResolvedCrs) -> Result<()> {
    crate::geodetica::EllissoideGeodetico::da_crs(crs)
        .map(drop)
        .map_err(|error| PlenoraError::from(error).con_contesto(op))
}

/// Le operazioni che misurano sull'ellissoide del datum.
pub(in crate::analyze) const fn is_geodetic_measure(op: &str) -> bool {
    matches!(
        op.as_bytes(),
        b"geo.geodesic_distance"
            | b"geo.geodesic_line_length"
            | b"geo.geodesic_area"
            | b"geo.bearing"
            | b"geo.haversine_distance"
    )
}

/// Trasformazioni 1:1 in place con parametri: config stretta (campi
/// sconosciuti rifiutati) e domini dei parametri, `InvalidPlan` se violati.
pub(in crate::analyze) fn validate_transform_params(op: &str, config: &Value) -> Result<()> {
    match op {
        "geo.centroid"
        | "geo.convex_hull"
        | "geo.envelope"
        | "geo.boundary"
        | "geo.point_on_surface" => {
            let _: EmptyConfig = parse_config(op, config)?;
        }
        "geo.make_valid" => {
            let _: super::config::MakeValidConfig = parse_config(op, config)?;
        }
        "geo.buffer" => {
            let parsed: BufferConfig = parse_config(op, config)?;
            ensure_finite(op, "distance", parsed.distance)?;
            let _ = &parsed.cap;
        }
        "geo.simplify" => {
            let parsed: SimplifyConfig = parse_config(op, config)?;
            parsed.soglia(op)?;
        }
        "geo.affine_transform" => {
            let parsed: AffineTransformConfig = parse_config(op, config)?;
            if parsed.coefficients.len() != 6 {
                return Err(invalid_param(
                    op,
                    "coefficients",
                    "devono essere esattamente 6 coefficienti",
                ));
            }
            if parsed.coefficients.iter().any(|value| !value.is_finite()) {
                return Err(invalid_param(op, "coefficients", "devono essere finiti"));
            }
        }
        "geo.translate" => {
            let parsed: TranslateConfig = parse_config(op, config)?;
            ensure_finite(op, "x_offset", parsed.x_offset)?;
            ensure_finite(op, "y_offset", parsed.y_offset)?;
        }
        "geo.scale" => {
            let parsed: ScaleConfig = parse_config(op, config)?;
            ensure_finite(op, "x_factor", parsed.x_factor)?;
            ensure_finite(op, "y_factor", parsed.y_factor)?;
            for (name, value) in [("x_origin", parsed.x_origin), ("y_origin", parsed.y_origin)] {
                if let Some(value) = value {
                    ensure_finite(op, name, value)?;
                }
            }
        }
        "geo.rotate" => {
            let parsed: RotateConfig = parse_config(op, config)?;
            ensure_finite(op, "degrees", parsed.degrees)?;
            for (name, value) in [("x_origin", parsed.x_origin), ("y_origin", parsed.y_origin)] {
                if let Some(value) = value {
                    ensure_finite(op, name, value)?;
                }
            }
        }
        "geo.concave_hull" => {
            let parsed: ConcaveHullConfig = parse_config(op, config)?;
            ensure_positive(op, "concavity", parsed.concavity)?;
            if let Some(value) = parsed.length_threshold {
                ensure_non_negative(op, "length_threshold", value)?;
            }
        }
        "geo.densify" => {
            let parsed: DensifyConfig = parse_config(op, config)?;
            ensure_positive(op, "max_segment_length", parsed.max_segment_length)?;
        }
        "geo.snap_to_grid" => {
            let parsed: SnapToGridConfig = parse_config(op, config)?;
            ensure_positive(op, "grid_size", parsed.grid_size)?;
        }
        "geo.line_substring" => {
            let parsed: LineSubstringConfig = parse_config(op, config)?;
            ensure_ratio(op, "start_ratio", parsed.start_ratio)?;
            ensure_ratio(op, "end_ratio", parsed.end_ratio)?;
            if parsed.start_ratio > parsed.end_ratio {
                return Err(invalid_param(
                    op,
                    "start_ratio/end_ratio",
                    "start_ratio non puo superare end_ratio",
                ));
            }
        }
        "geo.line_interpolate_point" => {
            let parsed: LineInterpolatePointConfig = parse_config(op, config)?;
            ensure_ratio(op, "ratio", parsed.ratio)?;
        }
        _ => {
            return Err(PlenoraError::Internal(
                "validate_transform_params: op non una trasformazione".to_owned(),
            ));
        }
    }
    Ok(())
}

/// Predicati e distanze "unari" con secondo operando da config (`other_wkb`),
/// che deve stare nel dominio di validita' del CRS dell'input.
pub(in crate::analyze) fn analyze_unary_pair(
    op: &str,
    input: &DataContract,
    geometry: &GeometryColumnContract,
    config: &Value,
    data_type: DataType,
    allocator: &mut plenora_core::contract::FieldAllocator,
) -> Result<DataContract> {
    let parsed: OtherWkbConfig = parse_config(op, config)?;
    validate_other_wkb(op, &parsed.other_wkb)?;
    let other = super::helpers::validate_other_wkb_domain(op, &parsed.other_wkb, geometry)?;
    // Il tipo che il kernel chiede al secondo operando: si decide dalla
    // config, quindi qui, e non alla prima riga non null (che una tabella
    // vuota o tutta null non avrebbe mai).
    let atteso = match op {
        "geo.frechet_distance" => Some((
            "una LineString",
            matches!(other, geo::Geometry::LineString(_)),
        )),
        "geo.haversine_distance" | "geo.geodesic_distance" | "geo.bearing" => {
            Some(("un Point", matches!(other, geo::Geometry::Point(_))))
        }
        _ => None,
    };
    if let Some((tipo, false)) = atteso {
        return Err(PlenoraError::InvalidPlan(format!(
            "{op}: parametro `other_wkb` non valido: deve essere {tipo}"
        )));
    }
    let name = output_name(op, parsed.output_column.as_deref(), short_id(op))?;
    // Le distanze piane da o verso una geometria vuota non hanno valore
    // (`None` del kernel): null anche per una geometria presente. Le altre
    // (predicati, distanze geografiche, azimut) hanno un valore per ogni
    // geometria presente.
    let nullable = geometry.nullable
        || matches!(
            op,
            "geo.distance" | "geo.hausdorff_distance" | "geo.frechet_distance"
        );
    analyze_add_column(op, input, name, data_type, nullable, allocator)
}

/// Proprieta' `exact` della mappa tipi di output: le liste della mappa sono
/// statiche e coerenti per costruzione; un fallimento di costruzione e' una
/// invariante interna violata, mai un errore dell'utente.
fn exact_types(types: Vec<GeometryType>) -> Result<GeometryTypesProperty> {
    GeometryTypesProperty::new(TypesDeclaration::Exact, types).map_err(|error| {
        PlenoraError::Internal(format!("mappa tipi di output incoerente: {error}"))
    })
}

/// Tipi geometrici dell'output delle trasformazioni 1:1 in place, per
/// operazione.
///
/// `Some` con i tipi dell'OUTPUT, verificati contro i kernel, per le op che
/// cambiano il tipo; `None` per quelle che lo preservano. Casi non ovvi:
/// `convex_hull` e `concave_hull` producono sempre `Polygon`: un inviluppo
/// degenere (punto, segmento, punti allineati) non diventa `Point` o
/// `LineString` come in GEOS, ma un poligono non valido che il kernel
/// rifiuta con `InvalidPlan`; `make_valid` dichiara `mixed` senza elenco, perche' la
/// riparazione cella per cella (backend Rust, `rust_backend`) puo' cambiare
/// tipo e l'insieme non e' enumerabile a secco.
fn transform_output_types(op: &str) -> Result<Option<GeometryTypesProperty>> {
    match op {
        "geo.centroid" | "geo.point_on_surface" | "geo.line_interpolate_point" => {
            exact_types(vec![GeometryType::Point]).map(Some)
        }
        "geo.convex_hull" | "geo.concave_hull" => {
            exact_types(vec![GeometryType::Polygon]).map(Some)
        }
        "geo.envelope" => exact_types(vec![
            GeometryType::Point,
            GeometryType::LineString,
            GeometryType::Polygon,
        ])
        .map(Some),
        "geo.line_substring" => {
            exact_types(vec![GeometryType::Point, GeometryType::LineString]).map(Some)
        }
        "geo.buffer" => exact_types(vec![GeometryType::MultiPolygon]).map(Some),
        "geo.boundary" => exact_types(vec![
            GeometryType::MultiPoint,
            GeometryType::MultiLineString,
            GeometryType::GeometryCollection,
        ])
        .map(Some),
        "geo.make_valid" => GeometryTypesProperty::new(TypesDeclaration::Mixed, Vec::new())
            .map(Some)
            .map_err(|error| {
                PlenoraError::Internal(format!("mappa tipi di output incoerente: {error}"))
            }),
        "geo.simplify"
        | "geo.affine_transform"
        | "geo.translate"
        | "geo.scale"
        | "geo.rotate"
        | "geo.densify"
        | "geo.snap_to_grid" => Ok(None),
        _ => Err(PlenoraError::Internal(format!(
            "transform_output_types: `{op}` non e' una trasformazione 1:1"
        ))),
    }
}

/// Inferenza per le operazioni unarie (tutto tranne `from_coords` e le
/// binarie, gestite altrove). `fields` alloca i `FieldId` delle op che
/// creano una nuova colonna geometria.
// Dispatcher esaustivo sulle op unarie del catalogo: la lunghezza e' la
// sequenza lineare dei casi sul contratto, non complessita' logica.
pub(in crate::analyze) fn analyze_unary(
    descriptor: &OperationDescriptor,
    input: &DataContract,
    geometry: &GeometryColumnContract,
    config: &Value,
    fields: &mut FieldAllocator,
) -> Result<DataContract> {
    let output = analyze_unary_shape(descriptor, input, geometry, config, fields)?;
    redeclare_output_types(descriptor.id, geometry, output, fields)
}

/// I tipi dell'uscita delle operazioni che spezzano, raccolgono o
/// ricostruiscono le geometrie (`analyze::tipi`); le altre passano
/// invariate.
fn redeclare_output_types(
    op: &str,
    geometry: &GeometryColumnContract,
    output: DataContract,
    allocator: &mut plenora_core::contract::FieldAllocator,
) -> Result<DataContract> {
    let Some(types) = super::tipi::tipi_di_uscita(op, &geometry.types)? else {
        return Ok(output);
    };
    let target = output
        .geometries
        .iter()
        .find(|candidate| candidate.field_id == geometry.field_id)
        .cloned()
        .ok_or_else(|| {
            PlenoraError::Internal(format!("{op}: colonna geometria assente dall'uscita"))
        })?;
    with_geometry_types_property(&output, &target, types, allocator)
}

#[allow(clippy::too_many_lines)]
fn analyze_unary_shape(
    descriptor: &OperationDescriptor,
    input: &DataContract,
    geometry: &GeometryColumnContract,
    config: &Value,
    fields: &mut FieldAllocator,
) -> Result<DataContract> {
    let op = descriptor.id;
    // La colonna deve essere identificabile come geometria (estensione
    // `geoarrow.wkb` o sole chiavi canoniche): rifiuto in validazione, mai a
    // meta' esecuzione.
    require_identifiable_geometry(op, input, geometry)?;
    // Ogni op unaria che consuma una geometria la decodifica in XY:
    // dimensionalita' diversa rifiutata in validazione (mai a meta'
    // esecuzione).
    require_xy_dimensions(op, geometry)?;
    let requirement = crs_requirement(op, descriptor)?;
    match op {
        // Trasformazioni 1:1 in place: schema e FieldId invariati; le op
        // che CAMBIANO il tipo geometrico dichiarano i tipi dell'output
        // (`transform_output_types`).
        "geo.centroid"
        | "geo.convex_hull"
        | "geo.envelope"
        | "geo.boundary"
        | "geo.point_on_surface"
        | "geo.make_valid"
        | "geo.buffer"
        | "geo.simplify"
        | "geo.affine_transform"
        | "geo.translate"
        | "geo.scale"
        | "geo.rotate"
        | "geo.concave_hull"
        | "geo.densify"
        | "geo.snap_to_grid"
        | "geo.line_substring"
        | "geo.line_interpolate_point" => {
            validate_transform_params(op, config)?;
            validate_requirement(requirement, &[require_resolved_crs(op, geometry)?])?;
            transform_output_types(op)?.map_or_else(
                || Ok(input.clone()),
                |types| with_geometry_types(input, geometry, types, fields),
            )
        }
        "geo.area"
        | "geo.length"
        | "geo.perimeter"
        | "geo.geodesic_line_length"
        | "geo.geodesic_area" => {
            let crs = require_resolved_crs(op, geometry)?;
            validate_requirement(requirement, &[crs])?;
            if is_geodetic_measure(op) {
                require_geodetic_ellipsoid(op, crs)?;
            }
            analyze_measure(op, input, geometry, config, fields)
        }
        "geo.vertex_count" => {
            let parsed: OutputColumnConfig = parse_config(op, config)?;
            validate_requirement(requirement, &[require_resolved_crs(op, geometry)?])?;
            let name = output_name(op, parsed.output_column.as_deref(), short_id(op))?;
            analyze_add_column(op, input, name, DataType::UInt64, geometry.nullable, fields)
        }
        "geo.to_wkt" => {
            let parsed: OutputColumnConfig = parse_config(op, config)?;
            validate_requirement(requirement, &[require_resolved_crs(op, geometry)?])?;
            let name = output_name(op, parsed.output_column.as_deref(), WKT_COLUMN)?;
            analyze_add_column(op, input, name, DataType::Utf8, geometry.nullable, fields)
        }
        "geo.bounds_extractor" => {
            let _: EmptyConfig = parse_config(op, config)?;
            validate_requirement(requirement, &[require_resolved_crs(op, geometry)?])?;
            analyze_bounds(op, input, geometry, fields)
        }
        "geo.geometry_diagnostics" => {
            let _: EmptyConfig = parse_config(op, config)?;
            validate_requirement(requirement, &[require_resolved_crs(op, geometry)?])?;
            analyze_diagnostics(op, input, geometry, fields)
        }
        "geo.explode" | "geo.delaunay" => {
            let _: EmptyConfig = parse_config(op, config)?;
            validate_requirement(requirement, &[require_resolved_crs(op, geometry)?])?;
            analyze_expand(op, input, geometry, fields)
        }
        "geo.split" => {
            let parsed: SplitConfig = parse_config(op, config)?;
            validate_other_wkb(op, &parsed.other_wkb)?;
            if let Some(tolerance) = parsed.tolerance {
                ensure_non_negative(op, "tolerance", tolerance)?;
            }
            validate_requirement(requirement, &[require_resolved_crs(op, geometry)?])?;
            // La lama arriva dalla config nel CRS dell'operando selezionato:
            // stesso dominio del secondo operando di
            // distanze e predicati.
            let _ = super::helpers::validate_other_wkb_domain(op, &parsed.other_wkb, geometry)?;
            analyze_expand(op, input, geometry, fields)
        }
        "geo.voronoi" => {
            let parsed: VoronoiConfig = parse_config(op, config)?;
            if let Some(max_points) = parsed.max_points {
                if max_points < 2 {
                    return Err(invalid_param(op, "max_points", "deve essere almeno 2"));
                }
            }
            validate_requirement(requirement, &[require_resolved_crs(op, geometry)?])?;
            // Le celle di Voronoi sono sempre poligoni (l'input puntuale non
            // e' il tipo dell'output).
            with_geometry_types(
                input,
                geometry,
                exact_types(vec![GeometryType::Polygon])?,
                fields,
            )
        }
        "geo.clean_topology" => {
            let parsed: CleanTopologyConfig = parse_config(op, config)?;
            ensure_non_negative(op, "snap_tolerance", parsed.snap_tolerance)?;
            // `remove_overlaps` e `fill_gaps` sono obbligatori: la loro
            // assenza la rifiuta la lettura della config, qui sopra.
            let _ = (parsed.remove_overlaps, parsed.fill_gaps);
            validate_requirement(requirement, &[require_resolved_crs(op, geometry)?])?;
            // Input poligonale, output poligonale: una riga non toccata resta
            // del suo tipo, la chiusura e la rimozione delle sovrapposizioni
            // (differenza) danno `MultiPolygon`. Insieme noto, dichiarazione
            // exact. Una riga coperta del tutto dalle precedenti diventa null:
            // la geometria dell'uscita e' nullable anche quando quella
            // dell'ingresso non lo e'.
            let typed = with_geometry_types(
                input,
                geometry,
                exact_types(vec![GeometryType::Polygon, GeometryType::MultiPolygon])?,
                fields,
            )?;
            with_nullable_geometry(&typed, geometry, fields)
        }
        "geo.dissolve" => {
            validate_requirement(requirement, &[require_resolved_crs(op, geometry)?])?;
            super::producers::analyze_dissolve(op, input, geometry, config, fields)
        }
        "geo.line_builder" | "geo.polygon_builder" | "geo.line_merge" => {
            let _: EmptyConfig = parse_config(op, config)?;
            validate_requirement(requirement, &[require_resolved_crs(op, geometry)?])?;
            // `line_merge` emette una riga per linea fusa, mai null; le altre
            // una riga, null per una tabella vuota o tutta null (e i builder
            // anche per meno punti di quanti ne servono).
            analyze_geometry_only(input, geometry, &[], op != "geo.line_merge", fields)
        }
        "geo.collect" => {
            validate_requirement(requirement, &[require_resolved_crs(op, geometry)?])?;
            analyze_collect(op, input, geometry, config, fields)
        }
        "geo.geometry_accessors" => {
            validate_requirement(requirement, &[require_resolved_crs(op, geometry)?])?;
            analyze_geometry_accessors(op, input, geometry, config, fields)
        }
        "geo.line_locate_point" => {
            validate_requirement(requirement, &[require_resolved_crs(op, geometry)?])?;
            analyze_line_locate_point(op, input, geometry, config, fields)
        }
        "geo.subdivide" => {
            validate_requirement(requirement, &[require_resolved_crs(op, geometry)?])?;
            analyze_subdivide(op, input, geometry, config, fields)
        }
        "geo.snap" => {
            validate_requirement(requirement, &[require_resolved_crs(op, geometry)?])?;
            analyze_snap(op, input, geometry, config)
        }
        "geo.coverage_validate" => {
            validate_requirement(requirement, &[require_resolved_crs(op, geometry)?])?;
            analyze_coverage_validate(op, input, geometry, config, fields)
        }
        "geo.shared_paths" => {
            validate_requirement(requirement, &[require_resolved_crs(op, geometry)?])?;
            analyze_shared_paths(op, input, geometry, config, fields)
        }
        "geo.cluster_dbscan" => {
            validate_requirement(requirement, &[require_resolved_crs(op, geometry)?])?;
            analyze_cluster_dbscan(op, input, config, fields)
        }
        "geo.polygonize" => {
            let parsed: PolygonizeConfig = parse_config(op, config)?;
            let _ = (&parsed.node_input, &parsed.require_complete);
            validate_requirement(requirement, &[require_resolved_crs(op, geometry)?])?;
            // Una riga per faccia o residuo prodotto: mai null.
            analyze_geometry_only(
                input,
                geometry,
                &[(
                    Field::new(CLASS_COLUMN, DataType::Utf8, false),
                    FieldOrigin::New,
                )],
                false,
                fields,
            )
        }
        "geo.distance"
        | "geo.hausdorff_distance"
        | "geo.frechet_distance"
        | "geo.haversine_distance"
        | "geo.geodesic_distance"
        | "geo.bearing" => {
            let crs = require_resolved_crs(op, geometry)?;
            validate_requirement(requirement, &[crs])?;
            if is_geodetic_measure(op) {
                require_geodetic_ellipsoid(op, crs)?;
            }
            analyze_unary_pair(op, input, geometry, config, DataType::Float64, fields)
        }
        _ if op.starts_with("geo.predicate_") => {
            validate_requirement(requirement, &[require_resolved_crs(op, geometry)?])?;
            analyze_unary_pair(op, input, geometry, config, DataType::Boolean, fields)
        }
        _ => Err(PlenoraError::Unsupported(format!(
            "{op}: analyze_contract non implementata"
        ))),
    }
}

/// Il contratto con la colonna geometria `geometry` resa nullable (campo e
/// contratto di colonna), il resto invariato.
fn with_nullable_geometry(
    contract: &DataContract,
    geometry: &GeometryColumnContract,
    allocator: &mut plenora_core::contract::FieldAllocator,
) -> Result<DataContract> {
    let fields: Vec<Field> = contract
        .schema
        .fields()
        .iter()
        .map(|field| {
            if field.name() == &geometry.name {
                field.as_ref().clone().with_nullable(true)
            } else {
                field.as_ref().clone()
            }
        })
        .collect();
    let mut geometries = contract.geometries.clone();
    for candidate in &mut geometries {
        if candidate.field_id == geometry.field_id {
            candidate.nullable = true;
        }
    }
    contract.rebuild(
        std::sync::Arc::new(plenora_core::arrow::Schema::new_with_metadata(
            fields,
            contract.schema.metadata().clone(),
        )),
        contract.field_origins(),
        geometries,
        contract.active_geometry,
        contract.properties.clone(),
        allocator,
    )
}

/// Inferenza per le operazioni binarie ordinate (left, right).
///
/// Entrambi i lati: una colonna geometria selezionata, identificabile, XY, con CRS
/// risolto e che soddisfa il requisito del catalogo (per le binarie geo lo
/// stesso CRS proiettato sui due lati). Il contratto d'uscita parte sempre
/// dalla sinistra: le colonne della destra non passano.
///
/// I metadati di SCHEMA dell'output sono la fusione di quelli delle due
/// sorgenti ([`super::helpers::merge_schema_metadata`]): chiave presente in una sola copiata, uguale
/// in entrambe copiata, diversa in entrambe -> errore che nomina la chiave.
// Un braccio per operazione, con provenienza esplicita di ogni campo prodotto.
#[allow(clippy::too_many_lines)]
pub(in crate::analyze) fn analyze_binary(
    descriptor: &OperationDescriptor,
    inputs: &[DataContract],
    geometries: &[Option<&GeometryColumnContract>],
    config: &Value,
    allocator: &mut plenora_core::contract::FieldAllocator,
    sjoin: &mut Option<crate::sjoin::PreparedSJoin>,
) -> Result<DataContract> {
    let op = descriptor.id;
    let left = &inputs[0];
    let right = &inputs[1];
    let left_geometry = super::operand(geometries, 0)?;
    let right_geometry = super::operand(geometries, 1)?;
    // Come per le unarie: identificabilita' della colonna verificata in
    // validazione su entrambi gli operandi.
    require_identifiable_geometry(op, left, left_geometry)?;
    require_identifiable_geometry(op, right, right_geometry)?;
    // Come per le unarie: entrambi gli operandi devono essere XY.
    require_xy_dimensions(op, left_geometry)?;
    require_xy_dimensions(op, right_geometry)?;
    plenora_core::contract::arrow_metadata::require_geometry_compatibility(
        left.schema.field_with_name(&left_geometry.name)?,
        &left.geometries,
        right.schema.field_with_name(&right_geometry.name)?,
        &right.geometries,
        plenora_core::contract::arrow_metadata::GeometryComparison::Reference,
    )?;
    let requirement = crs_requirement(op, descriptor)?;
    validate_requirement(
        requirement,
        &[
            require_resolved_crs(op, left_geometry)?,
            require_resolved_crs(op, right_geometry)?,
        ],
    )?;
    let output = match op {
        // Schema left invariato, geometria sostituita in place; una riga
        // d'uscita per riga left, quindi proprieta' preservate. Le booleane
        // poligonali producono sempre `MultiPolygon` (forma unica del
        // kernel), non il tipo di left. Un risultato vuoto (geometrie
        // disgiunte, maschera che non copre) e' null: la geometria
        // dell'uscita e' nullable anche quando quella di left non lo e'.
        "geo.clip"
        | "geo.intersection"
        | "geo.union"
        | "geo.difference"
        | "geo.symmetric_difference" => {
            let _: EmptyConfig = parse_config(op, config)?;
            let typed = with_geometry_types(
                left,
                left_geometry,
                exact_types(vec![GeometryType::MultiPolygon])?,
                allocator,
            )?;
            with_nullable_geometry(&typed, left_geometry, allocator)
        }
        "geo.within" => {
            let parsed: OutputColumnConfig = parse_config(op, config)?;
            let name = output_name(op, parsed.output_column.as_deref(), WITHIN_COLUMN)?;
            analyze_add_column(
                op,
                left,
                name,
                DataType::Boolean,
                left_geometry.nullable,
                allocator,
            )
        }
        "geo.count_points_in_polygons" => {
            let parsed: OutputColumnConfig = parse_config(op, config)?;
            let name = output_name(op, parsed.output_column.as_deref(), COUNT_COLUMN)?;
            analyze_add_column(
                op,
                left,
                name,
                DataType::UInt64,
                left_geometry.nullable,
                allocator,
            )
        }
        // Join con lineage: righe moltiplicate, proprieta' eliminate. Non
        // c'e' `__left_index`: il contratto dichiara le colonne left piu'
        // `__right_index`.
        "geo.sjoin" => {
            let parsed: SJoinConfig = parse_config(op, config)?;
            crate::sjoin::validate_config(&parsed)?;
            let mut fields = output_fields(left);
            ensure_name_free(op, &fields, RIGHT_INDEX_COLUMN)?;
            let is_left = parsed.join_type == super::config::SpatialJoinType::Left;
            fields.push(Field::new(RIGHT_INDEX_COLUMN, DataType::UInt64, is_left));
            let selected = crate::sjoin::right_fields(&left.schema, &right.schema, &parsed)?;
            *sjoin = Some(crate::sjoin::PreparedSJoin {
                config: parsed,
                right_indices: selected.iter().map(|(index, _)| *index).collect(),
            });
            for (index, name) in selected {
                let source = right.schema.field(index);
                fields.push(
                    source
                        .as_ref()
                        .clone()
                        .with_name(name)
                        .with_nullable(is_left || source.is_nullable()),
                );
            }
            let output = rebuild(left, fields, ContractProperties::default(), allocator)?;
            with_geometry_nullability(
                &output,
                left_geometry,
                is_left && left_geometry.nullable,
                allocator,
            )
        }
        "geo.nearest" => {
            let parsed: NearestConfig = parse_config(op, config)?;
            if let Some(max_distance) = parsed.max_distance {
                ensure_non_negative(op, "max_distance", max_distance)?;
            }
            // Una riga per coppia trovata: `__right_index` e `distance` ci
            // sono sempre (una riga sinistra senza vicino non compare).
            let mut fields = output_fields(left);
            for (name, data_type) in [
                (RIGHT_INDEX_COLUMN, DataType::UInt64),
                (DISTANCE_COLUMN, DataType::Float64),
            ] {
                ensure_name_free(op, &fields, name)?;
                fields.push(Field::new(name, data_type, false));
            }
            let output = rebuild(left, fields, ContractProperties::default(), allocator)?;
            with_geometry_nullability(&output, left_geometry, false, allocator)
        }
        "geo.overlay" => {
            let parsed: OverlayConfig = parse_config(op, config)?;
            let _ = &parsed.mode;
            // Un pezzo non e' mai vuoto ne' null; `__left_index` o
            // `__right_index` e' null per un resto dell'altro lato.
            analyze_geometry_only(
                left,
                left_geometry,
                &[
                    (
                        Field::new(LEFT_INDEX_COLUMN, DataType::UInt64, true),
                        FieldOrigin::New,
                    ),
                    (
                        Field::new(RIGHT_INDEX_COLUMN, DataType::UInt64, true),
                        FieldOrigin::New,
                    ),
                ],
                false,
                allocator,
            )
        }
        _ => Err(PlenoraError::Unsupported(format!(
            "{op}: analyze_contract non implementata"
        ))),
    }?;
    let output = redeclare_output_types(op, left_geometry, output, allocator)?;
    // I metadati di SCHEMA delle due sorgenti sono fusi; un conflitto su
    // valori diversi fallisce qui, in validazione, mai in esecuzione.
    let schema_metadata = merge_schema_metadata(op, left, right)?;
    with_schema_metadata(&output, schema_metadata, allocator)
}
