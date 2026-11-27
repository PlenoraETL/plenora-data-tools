//! Struct serde di configurazione per l'analisi dei contratti `geo.*`.
//!
//! Pubbliche perche' l'esecutore (`plenora-pipeline`) legga la config con
//! gli stessi tipi dell'analisi: una sola lettura della config, nessuna
//! seconda copia dei nomi e dei default che potrebbe divergere.
//!
//! Ogni campo facoltativo omesso vale il suo default; scritto `null` si
//! rifiuta ([`plenora_core::json::mai_null`]): `null` non e' l'assenza, e un
//! parametro scritto non si ignora. Nessuna config geo da' a `null` un
//! significato proprio.

use serde::Deserialize;

use crate::spatial_join::JoinPredicate;
use crate::topology::OverlayMode;

// ---------------------------------------------------------------------------
// Config serde minimali: stessi nomi e domini del protocollo legacy, senza i
// parametri di trasporto.
// ---------------------------------------------------------------------------

/// Config vuota (`{}`) delle operazioni senza parametri: ogni chiave si
/// rifiuta con `InvalidPlan`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EmptyConfig {}

/// Config di `geo.make_valid`: filtro applicato dopo la riparazione.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MakeValidConfig {
    /// Assente conserva tutto; null e valori ignoti sono rifiutati.
    #[serde(default, deserialize_with = "plenora_core::json::mai_null")]
    pub mantieni: Option<crate::rust_backend::mantieni::Mantieni>,
}

/// Config delle misure e delle conversioni che aggiungono una colonna
/// (`area`, `length`, `perimeter`, `vertex_count`, `to_wkt`, misure
/// geodetiche).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OutputColumnConfig {
    /// Nome della colonna aggiunta; assente vale il nome di default
    /// dell'operazione (l'id senza `geo.`, `wkt` per `to_wkt`). Deve essere
    /// un nome valido e libero nello schema d'ingresso.
    #[serde(default, deserialize_with = "plenora_core::json::mai_null")]
    pub output_column: Option<String>,
}

/// Estremita' delle linee di `geo.buffer` (`cap`; default `round`, come il
/// kernel). Specchio di `operations::BufferCapStyle`.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum BufferCapParam {
    /// `round`: arco attorno all'estremo.
    Round,
    /// `flat`: taglio netto all'estremo; i punti non hanno buffer.
    Flat,
    /// `square`: quadrato che sporge di `|distance|` oltre l'estremo.
    Square,
}

/// Algoritmo di `geo.simplify` (`policy`; default `douglas_peucker`).
/// Specchio di `operations::SimplifyPolicy`.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum SimplifyPolicyParam {
    /// `douglas_peucker`: Ramer-Douglas-Peucker, soglia `tolerance`, una
    /// distanza.
    DouglasPeucker,
    /// `preserve_topology`: Visvalingam-Whyatt con conservazione della
    /// topologia, soglia `min_area`, un'area.
    PreserveTopology,
}

/// Config di `geo.buffer`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BufferConfig {
    /// Distanza del buffer nelle unita' del CRS, obbligatoria e finita;
    /// negativa erode le parti areali, nulla ne da' l'unione.
    pub distance: f64,
    /// Estremita' delle linee; assente vale `round`.
    #[serde(default, deserialize_with = "plenora_core::json::mai_null")]
    pub cap: Option<BufferCapParam>,
}

/// Config di `geo.simplify`.
///
/// La soglia ha un nome per algoritmo, perche' non e' la stessa grandezza:
/// `tolerance` e' una distanza (Douglas-Peucker, come in GEOS), `min_area`
/// un'area (Visvalingam-Whyatt). Ognuna vale solo con il suo algoritmo:
/// l'altra si rifiuta, e `tolerance` con `preserve_topology` non si
/// reinterpreta come area ([`Self::soglia`]).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SimplifyConfig {
    /// Con `douglas_peucker`, obbligatoria: distanza massima di un vertice
    /// tolto dalla linea semplificata (unita' del CRS), finita e non
    /// negativa. Con `preserve_topology` si rifiuta.
    #[serde(default, deserialize_with = "plenora_core::json::mai_null")]
    pub tolerance: Option<f64>,
    /// Con `preserve_topology`, obbligatoria: area del triangolo di un
    /// vertice con i due vicini (unita' del CRS al quadrato) sotto la quale,
    /// uguaglianza compresa, il vertice si toglie; finita e non negativa.
    /// Con `douglas_peucker` si rifiuta.
    #[serde(default, deserialize_with = "plenora_core::json::mai_null")]
    pub min_area: Option<f64>,
    /// Algoritmo; assente vale `douglas_peucker`.
    #[serde(default, deserialize_with = "plenora_core::json::mai_null")]
    pub policy: Option<SimplifyPolicyParam>,
}

impl SimplifyConfig {
    /// L'algoritmo e la sua soglia, la sola lettura della config che
    /// analisi e runner condividono.
    ///
    /// # Errors
    ///
    /// `InvalidPlan` se manca la soglia dell'algoritmo, se c'e' quella
    /// dell'altro (`tolerance` con `preserve_topology`: la soglia di
    /// Visvalingam-Whyatt e' un'area, non una distanza come in GEOS), o se
    /// la soglia non e' finita o e' negativa.
    pub fn soglia(&self, op: &str) -> plenora_core::Result<(SimplifyPolicyParam, f64)> {
        let politica = self.policy.unwrap_or(SimplifyPolicyParam::DouglasPeucker);
        let rifiuto = |motivo: &str| {
            plenora_core::PlenoraError::InvalidPlan(format!("{op}: config non valida: {motivo}"))
        };
        let (nome, soglia) = match (politica, self.tolerance, self.min_area) {
            (SimplifyPolicyParam::DouglasPeucker, Some(tolleranza), None) => {
                ("tolerance", tolleranza)
            }
            (SimplifyPolicyParam::PreserveTopology, None, Some(area)) => ("min_area", area),
            (SimplifyPolicyParam::DouglasPeucker, _, Some(_)) => {
                return Err(rifiuto(
                    "`min_area` vale solo con `policy: preserve_topology`; con \
                     `douglas_peucker` la soglia e' la distanza `tolerance`",
                ))
            }
            (SimplifyPolicyParam::DouglasPeucker, None, None) => {
                return Err(rifiuto(
                    "`tolerance` obbligatorio con `policy: douglas_peucker`",
                ))
            }
            (SimplifyPolicyParam::PreserveTopology, Some(_), _) => {
                return Err(rifiuto(
                    "`tolerance` non vale con `policy: preserve_topology`: la soglia di \
                     Visvalingam-Whyatt e' un'area, `min_area` (unita' del CRS al quadrato), \
                     non una distanza",
                ))
            }
            (SimplifyPolicyParam::PreserveTopology, None, None) => {
                return Err(rifiuto(
                    "`min_area` obbligatorio con `policy: preserve_topology`",
                ))
            }
        };
        super::helpers::ensure_non_negative(op, nome, soglia)?;
        Ok((politica, soglia))
    }
}

/// `affine_transform`: la matrice affine 2D.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AffineTransformConfig {
    /// Obbligatorio: esattamente sei numeri finiti `[a, b, xoff, d, e,
    /// yoff]`; `(x, y)` diventa `(a x + b y + xoff, d x + e y + yoff)`.
    pub coefficients: Vec<f64>,
}

/// `translate`: spostamento nelle unita' del CRS.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TranslateConfig {
    /// Obbligatorio, finito: spostamento lungo x.
    pub x_offset: f64,
    /// Obbligatorio, finito: spostamento lungo y.
    pub y_offset: f64,
}

/// `scale`: fattori per asse attorno a un'origine.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScaleConfig {
    /// Obbligatorio, finito: fattore lungo x (negativo: riflessione).
    pub x_factor: f64,
    /// Obbligatorio, finito: fattore lungo y (negativo: riflessione).
    pub y_factor: f64,
    /// Facoltativo, finito: x dell'origine che resta ferma. Il valore
    /// usato quando manca non e' deciso qui: il kernel riceve l'origine
    /// esplicita, e il runner passa `0`.
    #[serde(default, deserialize_with = "plenora_core::json::mai_null")]
    pub x_origin: Option<f64>,
    /// Facoltativo, finito: y dell'origine, come `x_origin`.
    #[serde(default, deserialize_with = "plenora_core::json::mai_null")]
    pub y_origin: Option<f64>,
}

/// `rotate`: angolo attorno a un centro.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RotateConfig {
    /// Obbligatorio, finito: angolo in gradi, positivo in verso
    /// antiorario.
    pub degrees: f64,
    /// Facoltativo, finito: x del centro di rotazione. Il valore usato
    /// quando manca non e' deciso qui: il kernel riceve il centro esplicito,
    /// e il runner passa `0`.
    #[serde(default, deserialize_with = "plenora_core::json::mai_null")]
    pub x_origin: Option<f64>,
    /// Facoltativo, finito: y del centro di rotazione, come `x_origin`.
    #[serde(default, deserialize_with = "plenora_core::json::mai_null")]
    pub y_origin: Option<f64>,
}

/// `concave_hull`: parametri dell'algoritmo di `geo`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConcaveHullConfig {
    /// Obbligatorio, finito e maggiore di zero: piu' piccolo, piu'
    /// concavo.
    pub concavity: f64,
    /// Facoltativo, finito e non negativo: lunghezza sotto la quale un
    /// lato non si scava. Il valore usato quando manca non e' deciso qui:
    /// il kernel lo riceve esplicito, e il runner passa `0`.
    #[serde(default, deserialize_with = "plenora_core::json::mai_null")]
    pub length_threshold: Option<f64>,
}

/// `densify`: un solo parametro, obbligatorio.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DensifyConfig {
    /// Lunghezza massima di un lato dopo la densificazione, nelle unita' del
    /// CRS; finita e maggiore di zero.
    pub max_segment_length: f64,
}

/// `snap_to_grid`: un solo parametro, obbligatorio.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SnapToGridConfig {
    /// Passo della griglia con origine in `(0, 0)`, nelle unita' del CRS;
    /// finito e maggiore di zero.
    pub grid_size: f64,
}

/// `line_substring`: due frazioni obbligatorie, `start_ratio <= end_ratio`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LineSubstringConfig {
    /// Frazione della lunghezza a cui comincia la porzione; in `[0, 1]`.
    pub start_ratio: f64,
    /// Frazione della lunghezza a cui finisce la porzione; in `[0, 1]`,
    /// non minore di `start_ratio`.
    pub end_ratio: f64,
}

/// `line_interpolate_point`: un solo parametro, obbligatorio.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LineInterpolatePointConfig {
    /// Frazione della lunghezza dall'inizio della linea; in `[0, 1]`.
    pub ratio: f64,
}

/// `geo.clean_topology`: pulizia topologica ordinata di poligoni validi
/// (kernel `topology::clean_valid_polygon_topology`).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CleanTopologyConfig {
    /// Raggio della chiusura morfologica, nelle unita' del CRS;
    /// obbligatorio, finito e non negativo (`InvalidPlan` altrimenti).
    /// Con `0` la chiusura non si fa.
    pub snap_tolerance: f64,
    /// Toglie a ogni riga la parte coperta dalle righe precedenti.
    /// Obbligatorio, senza valore predefinito: cambia la geometria di ogni
    /// riga che ne tocca una precedente, e un piano lo dice esplicitamente
    /// (assente: `InvalidPlan` in validazione).
    pub remove_overlaps: bool,
    /// Chiude, riga per riga, rientranze e varchi piu' stretti di
    /// `2 * snap_tolerance`. Obbligatorio, come `remove_overlaps`.
    pub fill_gaps: bool,
}

/// `voronoi`: tutti i campi opzionali.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VoronoiConfig {
    /// Numero massimo di punti (righe) dell'ingresso; almeno 2 se presente.
    /// Senza, l'analisi non fissa un limite.
    #[serde(default, deserialize_with = "plenora_core::json::mai_null")]
    pub max_points: Option<u64>,
}

/// `polygonize`: entrambi i campi facoltativi.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PolygonizeConfig {
    /// Noda le linee negli incroci prima del grafo; assente vale `true`.
    #[serde(default, deserialize_with = "plenora_core::json::mai_null")]
    pub node_input: Option<bool>,
    /// Fallisce se restano residui; assente vale `false`.
    #[serde(default, deserialize_with = "plenora_core::json::mai_null")]
    pub require_complete: Option<bool>,
}

/// Config di `geo.from_coords`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FromCoordsConfig {
    /// Colonna della x, `float64` o `int64`; assente vale `x`.
    #[serde(default, deserialize_with = "plenora_core::json::mai_null")]
    pub x_column: Option<String>,
    /// Colonna della y, `float64` o `int64`; assente vale `y`.
    #[serde(default, deserialize_with = "plenora_core::json::mai_null")]
    pub y_column: Option<String>,
    /// Nome della colonna geometria prodotta, libero; assente vale
    /// `geometry`.
    #[serde(default, deserialize_with = "plenora_core::json::mai_null")]
    pub geometry_column: Option<String>,
    /// CRS della colonna prodotta (tabella integrata, o la definizione del
    /// CRS di piano scritta uguale); assente vale il CRS di piano, e senza
    /// nessuno dei due il passo si rifiuta. Deve essere proiettato.
    #[serde(default, deserialize_with = "plenora_core::json::mai_null")]
    pub crs: Option<String>,
}

/// Config dei predicati e delle distanze fra la geometria di ogni riga e un
/// secondo operando fisso.
///
/// L'operazione consuma la colonna geometria selezionata; il secondo
/// operando arriva dalla config, come WKB esadecimale, e si valida in
/// analisi: contratto WKB strutturale, validità OGC e dominio del CRS
/// dell'ingresso, che si assume sia anche il suo.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OtherWkbConfig {
    /// Secondo operando: WKB ISO XY in esadecimale.
    pub other_wkb: String,
    /// Nome della colonna aggiunta; assente vale l'id dell'operazione senza
    /// `geo.`.
    #[serde(default, deserialize_with = "plenora_core::json::mai_null")]
    pub output_column: Option<String>,
}

/// `split`: la lama dalla config, nello stesso CRS della colonna.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SplitConfig {
    /// La lama, WKB esadecimale: struttura, validita' OGC e coordinate nel
    /// dominio del CRS della colonna, verificate in analisi.
    pub other_wkb: String,
    /// Tolleranza del taglio delle sorgenti `LineString`, finita e non
    /// negativa; assente vale `0`. Sulle sorgenti poligonali non ha effetto.
    #[serde(default, deserialize_with = "plenora_core::json::mai_null")]
    pub tolerance: Option<f64>,
}

/// `geo.dissolve`: unione poligonale per chiavi, con aggregazioni tabellari.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DissolveConfig {
    #[serde(default)]
    pub group_by: Vec<String>,
    /// Funzioni e parametri di table.aggregate; lista vuota: soli geometria e chiavi.
    #[serde(default)]
    pub aggregations: Vec<plenora_kernels_table::aggregation::Aggregation>,
}

/// `geo.sjoin`: join spaziale (kernel `spatial_join::spatial_join_nullable`).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SJoinConfig {
    /// Il predicato che una coppia (sinistra, destra) deve soddisfare;
    /// obbligatorio: `intersects`, `contains`, `within`, `crosses`,
    /// `overlaps`, `touches` ([`JoinPredicate`]) oppure `dwithin` con distanza.
    /// La distanza e' planare nelle unita' del CRS, non geodetica.
    #[serde(deserialize_with = "sjoin_predicate")]
    pub predicate: SJoinPredicate,
    #[serde(default)]
    pub join_type: SpatialJoinType,
    #[serde(default)]
    pub duplicates: SpatialDuplicates,
    #[serde(default, deserialize_with = "plenora_core::json::mai_null")]
    pub distance: Option<f64>,
    #[serde(default)]
    pub include_right: bool,
    #[serde(default, deserialize_with = "plenora_core::json::mai_null")]
    pub right_prefix: Option<String>,
    #[serde(default, deserialize_with = "plenora_core::json::mai_null")]
    pub right_suffix: Option<String>,
}

fn sjoin_predicate<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<SJoinPredicate, D::Error> {
    let name = String::deserialize(deserializer)?;
    if name == "dwithin" {
        Ok(SJoinPredicate::Distance(DistancePredicate::DWithin))
    } else {
        JoinPredicate::deserialize(serde::de::value::StringDeserializer::new(name))
            .map(SJoinPredicate::Topological)
    }
}

/// Predicati legacy oppure distanza planare inclusiva.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum SJoinPredicate {
    Topological(JoinPredicate),
    Distance(DistancePredicate),
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
pub enum DistancePredicate {
    #[serde(rename = "dwithin")]
    DWithin,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SpatialJoinType {
    #[default]
    Inner,
    Left,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SpatialDuplicates {
    First,
    #[default]
    All,
}

/// `geo.nearest`: vicino piu' prossimo (kernel
/// `analysis::nearest_matches`).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NearestConfig {
    /// Distanza massima, nelle unita' del CRS: una riga sinistra il cui
    /// vicino e' piu' lontano non ha abbinamenti. Facoltativa (assente:
    /// nessun limite); finita e non negativa (`InvalidPlan` altrimenti).
    #[serde(default, deserialize_with = "plenora_core::json::mai_null")]
    pub max_distance: Option<f64>,
}

/// `geo.overlay`: overlay poligonale con provenienza (kernel
/// `topology::polygon_overlay`).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OverlayConfig {
    /// Quali pezzi emettere; obbligatorio: `intersection`, `union`,
    /// `identity`, `symmetric_difference` ([`OverlayMode`]).
    pub mode: OverlayMode,
}

/// `from_wkt`: colonna `Utf8` con il testo WKT. `on_error` (default `null`)
/// si valida qui e non cambia nulla: entrambi i valori rifiutano la colonna
/// al primo WKT invalido.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FromWktConfig {
    /// La colonna `Utf8` da leggere; non vuota.
    pub wkt_column: String,
    /// Nome della colonna geometria creata; assente vale `geometry`.
    #[serde(default, deserialize_with = "plenora_core::json::mai_null")]
    pub output_column: Option<String>,
    /// `null` o `fail`; assente vale `null`.
    #[serde(default, deserialize_with = "plenora_core::json::mai_null")]
    pub on_error: Option<crate::extensions::OnWktError>,
    /// CRS della colonna creata; assente vale il CRS di piano.
    #[serde(default, deserialize_with = "plenora_core::json::mai_null")]
    pub crs: Option<String>,
}

/// Campo accessorio richiedibile in `geometry_accessors.fields`.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum AccessorFieldParam {
    /// `geometry_type`: il nome del tipo (`Utf8`).
    GeometryType,
    /// `num_geometries`: le parti (`UInt64`).
    NumGeometries,
    /// `num_interior_rings`: gli anelli interni (`UInt64`).
    NumInteriorRings,
    /// `start_point`: il primo punto di una linea aperta, in WKT (`Utf8`).
    StartPoint,
    /// `end_point`: l'ultimo punto di una linea aperta, in WKT (`Utf8`).
    EndPoint,
    /// `is_closed`: se la geometria e' chiusa (`Boolean`).
    IsClosed,
}

impl AccessorFieldParam {
    /// Indice in [`super::ACCESSOR_COLUMNS`] (ordine canonico di output).
    #[must_use]
    pub const fn column_index(self) -> usize {
        match self {
            Self::GeometryType => 0,
            Self::NumGeometries => 1,
            Self::NumInteriorRings => 2,
            Self::StartPoint => 3,
            Self::EndPoint => 4,
            Self::IsClosed => 5,
        }
    }
}

/// `geometry_accessors`: entrambi i campi facoltativi.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GeometryAccessorsConfig {
    /// Colonne da aggiungere, non vuota e senza ripetizioni; assente vale
    /// tutte e sei. Escono sempre nell'ordine di
    /// [`super::ACCESSOR_COLUMNS`].
    #[serde(default, deserialize_with = "plenora_core::json::mai_null")]
    pub fields: Option<Vec<AccessorFieldParam>>,
    /// Prefisso dei nomi delle colonne aggiunte; assente vale `""`.
    #[serde(default, deserialize_with = "plenora_core::json::mai_null")]
    pub output_prefix: Option<String>,
}

/// `collect`: le chiavi di gruppo.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CollectConfig {
    /// Colonne dell'ingresso, non vuota, senza ripetizioni, senza la
    /// colonna geometria.
    pub group_by: Vec<String>,
}

/// `line_locate_point`: il punto dalla config, nello stesso CRS della
/// colonna.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LineLocatePointConfig {
    /// Il punto, WKB esadecimale di un `Point` valido nel dominio del CRS
    /// della colonna.
    pub point_wkb: String,
    /// Nome della colonna aggiunta; assente vale `fraction`.
    #[serde(default, deserialize_with = "plenora_core::json::mai_null")]
    pub output_column: Option<String>,
}

/// Extent di `generate_grid`: finito e non degenere (dominio verificato dal
/// kernel [`crate::extensions2::GridExtent`]), con i quattro vertici nel
/// dominio del CRS della griglia.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GridExtentConfig {
    /// Ascissa minima.
    pub xmin: f64,
    /// Ordinata minima.
    pub ymin: f64,
    /// Ascissa massima, maggiore di `xmin`.
    pub xmax: f64,
    /// Ordinata massima, maggiore di `ymin`.
    pub ymax: f64,
}

/// `generate_grid` (generativa): `shape` default `square`,
/// `include_centroid` default false, CRS da `crs` o di piano.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GenerateGridConfig {
    /// Il rettangolo da coprire.
    pub extent: GridExtentConfig,
    /// Lato della cella, finito e positivo.
    pub cell_size: f64,
    /// `square` o `hex`; assente vale `square`.
    #[serde(default, deserialize_with = "plenora_core::json::mai_null")]
    pub shape: Option<crate::extensions2::GridShape>,
    /// CRS della griglia; assente vale il CRS di piano.
    #[serde(default, deserialize_with = "plenora_core::json::mai_null")]
    pub crs: Option<String>,
    /// Aggiunge `centroid_x` e `centroid_y`; assente vale `false`.
    #[serde(default, deserialize_with = "plenora_core::json::mai_null")]
    pub include_centroid: Option<bool>,
}

/// `subdivide`: `output_column` rinomina la colonna geometria
/// (default: nome invariato, in place come `explode`).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubdivideConfig {
    /// Vertici massimi per parte, almeno
    /// [`crate::extensions2::MIN_SUBDIVIDE_VERTICES`].
    pub max_vertices: usize,
    /// Nuovo nome della colonna geometria; assente la lascia com'e'.
    #[serde(default, deserialize_with = "plenora_core::json::mai_null")]
    pub output_column: Option<String>,
}

/// `snap`: riferimento WKB esadecimale dalla config, nello stesso CRS della
/// colonna, decodificato e validato (OGC e dominio del CRS) in analisi.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SnapConfig {
    /// Il riferimento: ne contano solo i vertici.
    pub reference_wkb: String,
    /// Distanza massima d'aggancio, finita e non negativa.
    pub tolerance: f64,
}

/// `coverage_validate`: tutti i campi opzionali; default kernel
/// (`tolerance` 0, `max_issues` [`crate::extensions3::DEFAULT_MAX_ISSUES`]).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CoverageValidateConfig {
    /// Area minima segnalata (strettamente maggiore), finita e non
    /// negativa.
    #[serde(default, deserialize_with = "plenora_core::json::mai_null")]
    pub tolerance: Option<f64>,
    /// Sovrapposizioni massime, maggiore di zero: oltre, errore.
    #[serde(default, deserialize_with = "plenora_core::json::mai_null")]
    pub max_issues: Option<usize>,
}

/// `shared_paths`: tutti i campi opzionali; default kernel
/// (`tolerance` 0, `min_length` 0).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SharedPathsConfig {
    /// Lunghezza sotto cui (compresa) un tratto condiviso si scarta,
    /// finita e non negativa.
    #[serde(default, deserialize_with = "plenora_core::json::mai_null")]
    pub tolerance: Option<f64>,
    /// Lunghezza condivisa totale minima di una coppia, finita e non
    /// negativa.
    #[serde(default, deserialize_with = "plenora_core::json::mai_null")]
    pub min_length: Option<f64>,
}

/// `cluster_dbscan`: `eps` e `min_points` obbligatori; `output_column`
/// opzionale (default [`super::CLUSTER_ID_COLUMN`]).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClusterDbscanConfig {
    /// Raggio del vicinato, finito e positivo.
    pub eps: f64,
    /// Punti minimi del vicinato di un core, almeno 1.
    pub min_points: usize,
    /// Nome della colonna dell'etichetta.
    #[serde(default, deserialize_with = "plenora_core::json::mai_null")]
    pub output_column: Option<String>,
}

#[deny(clippy::disallowed_methods)]
#[cfg(test)]
mod tests {
    use super::*;
    use crate::riproiezione::{GrigliaConfig, ReprojectConfig};
    use serde::de::DeserializeOwned;
    use serde_json::json;

    /// I campi di `T` come li elenca serde per un campo sconosciuto.
    fn campi<T: DeserializeOwned>() -> Vec<String> {
        let Err(errore) = serde_json::from_value::<T>(json!({"zz_campo_sconosciuto": 0})) else {
            panic!("campo sconosciuto accettato");
        };
        assert_eq!(errore.classify(), serde_json::error::Category::Data);
        let errore = errore.to_string();
        errore.split_once(", expected ").map_or_else(
            || {
                assert!(errore.contains("there are no fields"), "{errore}");
                Vec::new()
            },
            |(_, elenco)| {
                elenco
                    .split('`')
                    .skip(1)
                    .step_by(2)
                    .map(str::to_owned)
                    .collect()
            },
        )
    }

    /// I campi di `T` che leggono un `null` scritto come se mancassero:
    /// con `{campo: null}` serde visita il campo prima di cercare quelli
    /// obbligatori, quindi un `null` rifiutato da' un errore che non e' il
    /// campo mancante.
    fn null_letti_come_assenti<T: DeserializeOwned>(nome: &str) -> Vec<String> {
        for campo in campi::<T>() {
            let Err(errore) = serde_json::from_value::<T>(json!({ campo.clone(): null })) else {
                panic!("{nome}.{campo}: null deve essere rifiutato");
            };
            assert_eq!(errore.classify(), serde_json::error::Category::Data);
            let messaggio = errore.to_string();
            assert!(
                messaggio == plenora_core::json::MESSAGGIO_NULL_NON_AMMESSO
                    || messaggio.starts_with("invalid type: null, expected "),
                "{nome}.{campo}: causa del rifiuto inattesa: {messaggio}"
            );
        }
        Vec::new()
    }

    macro_rules! config_geo {
        ($($tipo:ident),* $(,)?) => {
            (
                vec![$(null_letti_come_assenti::<$tipo>(stringify!($tipo))),*]
                    .into_iter()
                    .flatten()
                    .collect::<Vec<String>>(),
                vec![$(stringify!($tipo)),*],
            )
        };
    }

    /// **Nessun campo di nessuna config geo legge `null` come assente.**
    ///
    /// L'elenco dei tipi si confronta con le `pub struct` di questo file:
    /// una config nuova fa fallire la prova finche' non entra qui.
    #[test]
    fn nessun_campo_geo_legge_null_come_assente() {
        let (difetti, provati) = config_geo!(
            EmptyConfig,
            MakeValidConfig,
            DissolveConfig,
            OutputColumnConfig,
            BufferConfig,
            SimplifyConfig,
            AffineTransformConfig,
            TranslateConfig,
            ScaleConfig,
            RotateConfig,
            ConcaveHullConfig,
            DensifyConfig,
            SnapToGridConfig,
            LineSubstringConfig,
            LineInterpolatePointConfig,
            CleanTopologyConfig,
            VoronoiConfig,
            PolygonizeConfig,
            FromCoordsConfig,
            OtherWkbConfig,
            SplitConfig,
            SJoinConfig,
            NearestConfig,
            OverlayConfig,
            FromWktConfig,
            GeometryAccessorsConfig,
            CollectConfig,
            LineLocatePointConfig,
            GridExtentConfig,
            GenerateGridConfig,
            SubdivideConfig,
            SnapConfig,
            CoverageValidateConfig,
            SharedPathsConfig,
            ClusterDbscanConfig,
            ReprojectConfig,
            GrigliaConfig,
        );
        assert!(difetti.is_empty(), "null letto come assente: {difetti:?}");
        let dichiarati: Vec<&str> = include_str!("config.rs")
            .lines()
            .filter_map(|riga| riga.strip_prefix("pub struct "))
            .filter_map(|resto| resto.split([' ', '{']).next())
            .chain(["ReprojectConfig", "GrigliaConfig"])
            .collect();
        let mut attesi = dichiarati.clone();
        attesi.sort_unstable();
        let mut visti = provati;
        visti.sort_unstable();
        assert_eq!(visti, attesi, "config geo non provate");
    }

    /// **Omesso vale il default, `null` si rifiuta con il messaggio fisso.**
    #[test]
    fn omesso_e_null_si_distinguono() {
        let omessa: ScaleConfig =
            serde_json::from_value(json!({"x_factor": 2.0, "y_factor": 2.0})).expect("omesso");
        assert_eq!(omessa.x_origin, None);
        let errore = serde_json::from_value::<ScaleConfig>(
            json!({"x_factor": 2.0, "y_factor": 2.0, "x_origin": null}),
        )
        .expect_err("null non e' l'assenza");
        assert_eq!(errore.classify(), serde_json::error::Category::Data);
        let errore = errore.to_string();
        assert!(
            errore.contains(plenora_core::json::MESSAGGIO_NULL_NON_AMMESSO),
            "{errore}"
        );
        // `on_error` di `from_wkt`: la stringa `"null"` e' un valore, il
        // `null` JSON no.
        let stringa: FromWktConfig =
            serde_json::from_value(json!({"wkt_column": "w", "on_error": "null"}))
                .expect("la stringa \"null\" e' un valore");
        assert_eq!(stringa.on_error, Some(crate::extensions::OnWktError::Null));
        let errore =
            serde_json::from_value::<FromWktConfig>(json!({"wkt_column": "w", "on_error": null}))
                .expect_err("null JSON non ammesso");
        assert_eq!(errore.classify(), serde_json::error::Category::Data);
        assert_eq!(
            errore.to_string(),
            plenora_core::json::MESSAGGIO_NULL_NON_AMMESSO
        );
    }
}
