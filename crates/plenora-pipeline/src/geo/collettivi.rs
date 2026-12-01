//! Operazioni geo bloccanti: espansioni 1:N, aggregazioni e operazioni
//! collettive, coperture e griglia generativa.
//!
//! I kernel collettivi vedono tutte le righe della tabella del passo: la
//! verifica unica del passo (`Lato::verifica`) consegna loro le geometrie
//! gia' decodificate e verificate; `make_valid` lavora sui byte (ripara
//! anche geometrie OGC-invalide) e le espansioni 1:N riga per riga.

// Singolare e plurale (`cella`/`celle`, `madre`/`madri`) sono i nomi
// giusti, non refusi.
#![allow(clippy::similar_names)]

use std::sync::Arc;

use geo::{Geometry, GeometryCollection};
use plenora_core::arrow::array::{
    ArrayRef, BinaryArray, Float64Array, RecordBatch, StringArray, UInt64Array,
};
use plenora_core::arrow::select::take::take;
use plenora_core::contract::arrow_metadata::MAX_CELL_COORDINATES;
use plenora_core::contract::DataContract;
use plenora_core::{PlenoraError, Result};
use plenora_kernels_geo::analyze::config::{
    CleanTopologyConfig, ClusterDbscanConfig, CollectConfig, CoverageValidateConfig,
    GenerateGridConfig, PolygonizeConfig, SharedPathsConfig, SplitConfig, SubdivideConfig,
    VoronoiConfig,
};
use plenora_kernels_geo::arrow_adapter::{encode_geometry, map_cells};
use plenora_kernels_geo::extensions2::{GridExtent, GridShape};
use plenora_kernels_geo::rust_backend::arrow::{
    make_valid_celle, polygonize_geometrie, split_geometrie, PolygonizeParams,
};
use plenora_kernels_geo::rust_backend::precision::Precision;
use plenora_kernels_geo::rust_backend::MAX_CLEAN_VERTICES;
use plenora_kernels_geo::{
    advanced, cluster, construction, extended_algorithms, extensions, extensions2, extensions3,
    operations, topology,
};
use serde_json::Value;

use plenora_kernels_geo::margine::MargineMemoria;

use super::errori::del_kernel;

/// I byte di una riga d'uscita di `geo.coverage_validate` oltre la zona
/// (che il kernel conta): tipo (offset e testo), due indici, area, con le
/// validita'.
const BYTE_RIGA_PROBLEMA: u64 = 64;
use super::{binaria, config, sostituisci, Esigenza, Lato, Verificate};

/// Punti massimi di `voronoi` senza `max_points` in config.
const VORONOI_PUNTI_PREDEFINITI: u64 = 100_000;

/// Geometrie massime di `clean_topology`.
const PULIZIA_GEOMETRIE_MASSIME: u64 = 100_000_000;

/// Espansione 1:N di una riga.
#[derive(Debug)]
pub(super) enum Espansione {
    Esplodi,
    Triangola,
    Suddividi {
        vertici: usize,
        precisione: Precision,
    },
}

/// Il kernel di un'operazione bloccante, con la config letta.
#[derive(Debug)]
pub(super) enum KernelCollettivo {
    /// Righe per parte, attributi della riga madre, `__parent_index`.
    Espandi(Espansione),
    /// `split`: la lama della config, decodificata e verificata una volta,
    /// su ogni riga.
    Dividi {
        lama: Geometry<f64>,
        tolleranza: Option<f64>,
        precisione: Precision,
    },
    /// `make_valid`: in place, sui byte.
    Ripara(
        Precision,
        plenora_kernels_geo::rust_backend::mantieni::Mantieni,
    ),
    /// Una riga per gruppo con l'aggregato delle geometrie: config validata
    /// e chiavi risolte in preparazione.
    Dissolvi {
        precisione: Precision,
        config: plenora_kernels_geo::analyze::config::DissolveConfig,
        limiti: plenora_kernels_table::Limits,
        chiavi: Vec<usize>,
    },
    Linea,
    Poligono,
    /// Una riga per linea fusa.
    FondiLinee,
    /// L'adapter dei kernel: geometria e `__class`.
    Poligonizza(PolygonizeParams, Precision),
    /// Una riga per gruppo: geometria raccolta e colonne chiave.
    Raccogli(Vec<usize>),
    /// Collettive allineate alle righe non-null.
    Voronoi {
        punti: usize,
        precisione: Precision,
    },
    Pulisci {
        aggancio: f64,
        sovrapposizioni: bool,
        buchi: bool,
        precisione: Precision,
    },
    Raggruppa {
        eps: f64,
        punti: usize,
    },
    /// Coperture: schema nuovo, una riga per problema o tratto.
    Copertura {
        tolleranza: f64,
        problemi: usize,
        precisione: Precision,
    },
    TrattiComuni {
        tolleranza: f64,
        lunghezza: f64,
    },
    /// La griglia: l'ingresso fa solo da innesco.
    Griglia {
        estensione: GridExtent,
        lato: f64,
        forma: GridShape,
        centroidi: bool,
    },
}

fn in_usize(op: &str, nome: &str, valore: u64) -> Result<usize> {
    usize::try_from(valore).map_err(|_| {
        PlenoraError::ResourceLimit(format!(
            "{op}: `{nome}` oltre quanto questa piattaforma sa rappresentare"
        ))
    })
}

impl KernelCollettivo {
    /// Il kernel di `op`, se e' un'operazione bloccante unaria.
    #[allow(clippy::too_many_lines)] // Un braccio per operazione.
    pub(super) fn prepara(
        op: &str,
        valore: &Value,
        lati: &[Option<Lato>],
        ingressi: &[DataContract],
        limiti: &plenora_core::limits::Limits,
    ) -> Result<Option<Self>> {
        let [contratto] = ingressi else {
            return Ok(None);
        };
        if op == "geo.generate_grid" {
            let letta: GenerateGridConfig = config(op, valore)?;
            let estensione = GridExtent::new(
                letta.extent.xmin,
                letta.extent.ymin,
                letta.extent.xmax,
                letta.extent.ymax,
            )
            .map_err(|e| del_kernel(op, &e))?;
            return Ok(Some(Self::Griglia {
                estensione,
                lato: letta.cell_size,
                forma: letta.shape.unwrap_or(GridShape::Square),
                centroidi: letta.include_centroid.unwrap_or(false),
            }));
        }
        let Some(Some(geometria)) = lati.first() else {
            return Ok(None);
        };
        Ok(Some(match op {
            "geo.explode" => Self::Espandi(Espansione::Esplodi),
            "geo.delaunay" => Self::Espandi(Espansione::Triangola),
            "geo.subdivide" => {
                let letta: SubdivideConfig = config(op, valore)?;
                extensions2::verifica_max_vertices(letta.max_vertices)?;
                Self::Espandi(Espansione::Suddividi {
                    vertici: letta.max_vertices,
                    precisione: geometria.precisione()?,
                })
            }
            "geo.split" => {
                let letta: SplitConfig = config(op, valore)?;
                let byte =
                    plenora_kernels_geo::wkb_hex_to_bytes(&letta.other_wkb).ok_or_else(|| {
                        PlenoraError::InvalidPlan(format!("{op}: parametro `other_wkb` non valido"))
                    })?;
                Self::Dividi {
                    lama: plenora_kernels_geo::geometry_from_wkb(&byte)?,
                    tolleranza: letta.tolerance,
                    precisione: geometria.precisione()?,
                }
            }
            "geo.make_valid" => {
                let letta: plenora_kernels_geo::analyze::config::MakeValidConfig =
                    config(op, valore)?;
                Self::Ripara(geometria.precisione()?, letta.mantieni.unwrap_or_default())
            }
            "geo.dissolve" => {
                let parsed = config(op, valore)?;
                let limits = crate::validazione::limiti_dei_kernel_tabellari(limiti)?;
                let chiavi = plenora_kernels_geo::dissolve::prepara_chiavi(
                    &contratto.schema,
                    geometria.indice,
                    &parsed,
                    &limits,
                )?;
                Self::Dissolvi {
                    precisione: geometria.precisione()?,
                    config: parsed,
                    limiti: limits,
                    chiavi,
                }
            }
            "geo.line_builder" => Self::Linea,
            "geo.polygon_builder" => Self::Poligono,
            "geo.line_merge" => Self::FondiLinee,
            "geo.polygonize" => {
                let letta: PolygonizeConfig = config(op, valore)?;
                Self::Poligonizza(
                    PolygonizeParams {
                        node_input: letta.node_input,
                        require_complete: letta.require_complete,
                    },
                    geometria.precisione()?,
                )
            }
            "geo.collect" => {
                let letta: CollectConfig = config(op, valore)?;
                let chiavi = plenora_core::avanzamento::con_iter(
                    letta.group_by.iter(),
                    |visite_controllate| {
                        visite_controllate
                            .map(|nome| {
                                contratto.schema.index_of(nome).map_err(|_| {
                                    PlenoraError::Internal(format!(
                                        "{op}: colonna chiave assente dopo l'analisi"
                                    ))
                                })
                            })
                            .collect::<Result<Vec<_>>>()
                    },
                )??;
                Self::Raccogli(chiavi)
            }
            "geo.voronoi" => {
                let letta: VoronoiConfig = config(op, valore)?;
                Self::Voronoi {
                    punti: in_usize(
                        op,
                        "max_points",
                        letta.max_points.unwrap_or(VORONOI_PUNTI_PREDEFINITI),
                    )?,
                    precisione: geometria.precisione()?,
                }
            }
            "geo.clean_topology" => {
                let letta: CleanTopologyConfig = config(op, valore)?;
                Self::Pulisci {
                    aggancio: letta.snap_tolerance,
                    sovrapposizioni: letta.remove_overlaps,
                    buchi: letta.fill_gaps,
                    precisione: geometria.precisione()?,
                }
            }
            "geo.cluster_dbscan" => {
                let letta: ClusterDbscanConfig = config(op, valore)?;
                cluster::verifica_parametri_dbscan(letta.eps, letta.min_points)?;
                Self::Raggruppa {
                    eps: letta.eps,
                    punti: letta.min_points,
                }
            }
            "geo.coverage_validate" => {
                let letta: CoverageValidateConfig = config(op, valore)?;
                Self::Copertura {
                    tolleranza: letta.tolerance.unwrap_or(0.0),
                    problemi: letta.max_issues.unwrap_or(extensions3::DEFAULT_MAX_ISSUES),
                    precisione: geometria.precisione()?,
                }
            }
            "geo.shared_paths" => {
                let letta: SharedPathsConfig = config(op, valore)?;
                Self::TrattiComuni {
                    tolleranza: letta.tolerance.unwrap_or(0.0),
                    lunghezza: letta.min_length.unwrap_or(0.0),
                }
            }
            _ => return Ok(None),
        }))
    }

    /// Che cosa chiede delle celle e se vuole tutta la colonna decodificata:
    /// `make_valid` ripara anche geometrie OGC-invalide e lavora sui byte; le
    /// espansioni 1:N vanno riga per riga; gli altri kernel vedono tutte le
    /// geometrie insieme.
    pub(super) const fn esigenza(&self) -> (Esigenza, bool) {
        match self {
            Self::Ripara(..) => (Esigenza::Struttura, false),
            Self::Espandi(_) | Self::Griglia { .. } => (Esigenza::Valide, false),
            _ => (Esigenza::Valide, true),
        }
    }

    /// Le colonne dell'uscita, nell'ordine del contratto, e le righe.
    #[allow(clippy::too_many_lines)] // Un braccio per operazione.
    pub(super) fn esegui(
        &self,
        op: &str,
        lato: Option<(&Lato, Verificate<'_>)>,
        batch: &RecordBatch,
        righe_massime: u64,
        margine: MargineMemoria,
    ) -> Result<(
        Vec<ArrayRef>,
        usize,
        Option<plenora_kernels_geo::rust_backend::mantieni::PartiScartate>,
    )> {
        let senza_perdite = |(colonne, righe)| (colonne, righe, None);
        if let Self::Griglia {
            estensione,
            lato,
            forma,
            centroidi,
        } = self
        {
            return griglia(estensione, *lato, *forma, *centroidi).map(senza_perdite);
        }
        let (lato, verificate) = lato.ok_or_else(|| {
            PlenoraError::Internal(format!("{op}: operazione senza colonna geometria"))
        })?;
        let celle = verificate.celle;
        let righe = batch.num_rows();
        match self {
            Self::Espandi(espansione) => {
                espandi(op, espansione, (lato, celle), batch, righe_massime).map(senza_perdite)
            }
            Self::Ripara(precisione, mantieni) => {
                let (riparate, perse) = make_valid_celle(celle, *precisione, *mantieni)?;
                let perse = (*mantieni
                    == plenora_kernels_geo::rust_backend::mantieni::Mantieni::TipoIngresso)
                    .then_some(perse);
                let mut colonne = batch.columns().to_vec();
                sostituisci(op, &mut colonne, lato.indice, vec![binaria(&riparate)?])?;
                Ok((colonne, righe, perse))
            }
            _ => self
                .esegui_decodificate(
                    op,
                    lato,
                    verificate.geometrie(op)?,
                    batch,
                    righe_massime,
                    margine,
                )
                .map(senza_perdite),
        }
    }

    /// I kernel che vedono tutte le geometrie decodificate insieme.
    #[allow(clippy::too_many_lines)] // Un braccio per operazione.
    fn esegui_decodificate(
        &self,
        op: &str,
        lato: &Lato,
        geometrie: Vec<Option<Geometry<f64>>>,
        batch: &RecordBatch,
        righe_massime: u64,
        margine: MargineMemoria,
    ) -> Result<(Vec<ArrayRef>, usize)> {
        let righe = batch.num_rows();
        match self {
            Self::Dividi {
                lama,
                tolleranza,
                precisione,
            } => {
                let (parti, madri) =
                    split_geometrie(&geometrie, lama, *tolleranza, righe_massime, *precisione)?;
                let indici = UInt64Array::from(madri);
                let mut colonne = Vec::with_capacity(batch.num_columns() + 1);
                for (indice, colonna) in batch.columns().iter().enumerate() {
                    plenora_core::avanzamento::checkpoint(1)?;
                    if indice == lato.indice {
                        colonne.push(parti.clone());
                    } else {
                        colonne.push(take(colonna.as_ref(), &indici, None)?);
                    }
                }
                let righe = indici.len();
                colonne.push(Arc::new(indici));
                Ok((colonne, righe))
            }
            Self::Dissolvi {
                precisione,
                config,
                limiti,
                chiavi,
            } => plenora_kernels_geo::dissolve::dissolve_geometrie(
                batch,
                chiavi,
                config,
                *precisione,
                &plenora_kernels_table::Limits {
                    max_governed_memory_bytes: usize::try_from(margine.byte_disponibili())
                        .unwrap_or(usize::MAX),
                    ..limiti.clone()
                },
                geometrie,
            ),
            Self::Linea => {
                let linea = construction::line_from_ordered_points(&geometrie)
                    .map_err(|e| del_kernel(op, &e))?;
                una_geometria(linea.as_ref())
            }
            Self::Poligono => {
                let poligono = construction::polygon_from_ordered_points(&geometrie)
                    .map_err(|e| del_kernel(op, &e))?;
                una_geometria(poligono.as_ref())
            }
            Self::FondiLinee => {
                let linee: GeometryCollection<f64> = geometrie.into_iter().flatten().collect();
                let fuse = extended_algorithms::line_merge_validated(
                    &Geometry::GeometryCollection(linee),
                    MAX_CLEAN_VERTICES,
                    righe_massime,
                )
                .map_err(|e| del_kernel(op, &e))?;
                let celle = plenora_core::avanzamento::con_iter(fuse, |visite_controllate| {
                    visite_controllate
                        .map(|linea| encode_geometry(&Geometry::LineString(linea)).map(Some))
                        .collect::<Result<Vec<_>>>()
                })??;
                let righe = celle.len();
                Ok((vec![binaria(&celle)?], righe))
            }
            Self::Poligonizza(parametri, precisione) => {
                let linee: Vec<Geometry<f64>> = geometrie.into_iter().flatten().collect();
                let (poligoni, classi) =
                    polygonize_geometrie(linee, *parametri, righe_massime, *precisione)?;
                let righe = poligoni.len();
                let celle: Vec<Option<Vec<u8>>> = poligoni.into_iter().map(Some).collect();
                Ok((
                    vec![binaria(&celle)?, Arc::new(StringArray::from(classi))],
                    righe,
                ))
            }
            Self::Raccogli(chiavi) => raccogli(op, &geometrie, batch, chiavi),
            Self::Voronoi { punti, precisione } => {
                allineate_alle_righe(op, (lato, geometrie), batch, |geometrie| {
                    advanced::voronoi_cells(geometrie, *punti, *precisione)
                        .map(|celle| celle.into_iter().map(Some).collect())
                        .map_err(|e| del_kernel(op, &e))
                })
            }
            Self::Pulisci {
                aggancio,
                sovrapposizioni,
                buchi,
                precisione,
            } => allineate_alle_righe(op, (lato, geometrie), batch, |geometrie| {
                topology::clean_valid_polygon_topology_validated(
                    geometrie,
                    *aggancio,
                    *sovrapposizioni,
                    *buchi,
                    PULIZIA_GEOMETRIE_MASSIME,
                    MAX_CLEAN_VERTICES,
                    *precisione,
                )
                .map_err(|e| del_kernel(op, &e))
            }),
            Self::Raggruppa { eps, punti } => {
                let etichette = cluster::dbscan_geometrie(&geometrie, *eps, *punti)?;
                let mut colonne = batch.columns().to_vec();
                colonne.push(Arc::new(UInt64Array::from(etichette)));
                Ok((colonne, righe))
            }
            Self::Copertura {
                tolleranza,
                problemi,
                precisione,
            } => {
                // Una riga d'uscita per problema: tipo, due indici, area.
                let problemi = extensions3::coverage_validate_geometrie_con_margine(
                    &geometrie,
                    *tolleranza,
                    *problemi,
                    *precisione,
                    margine.con_uscita_per_risultato(BYTE_RIGA_PROBLEMA),
                )?;
                let righe = problemi.len();
                Ok((
                    vec![
                        Arc::new(StringArray::from(plenora_core::avanzamento::con_iter(
                            problemi.iter(),
                            |visite_controllate| {
                                visite_controllate.map(|p| p.issue_type).collect::<Vec<_>>()
                            },
                        )?)),
                        Arc::new(UInt64Array::from_iter_values(
                            problemi.iter().map(|p| p.index_a),
                        )),
                        Arc::new(UInt64Array::from_iter_values(
                            problemi.iter().map(|p| p.index_b),
                        )),
                        Arc::new(Float64Array::from_iter_values(
                            problemi.iter().map(|p| p.area),
                        )),
                        Arc::new(plenora_core::avanzamento::con_iter(
                            problemi.iter(),
                            |visite_controllate| {
                                visite_controllate
                                    .map(|p| Some(p.wkb.as_slice()))
                                    .collect::<BinaryArray>()
                            },
                        )?),
                    ],
                    righe,
                ))
            }
            Self::TrattiComuni {
                tolleranza,
                lunghezza,
            } => {
                let tratti =
                    extensions3::shared_paths_geometrie(&geometrie, *tolleranza, *lunghezza)?;
                let righe = tratti.len();
                Ok((
                    vec![
                        Arc::new(UInt64Array::from_iter_values(
                            tratti.iter().map(|t| t.index_a),
                        )),
                        Arc::new(UInt64Array::from_iter_values(
                            tratti.iter().map(|t| t.index_b),
                        )),
                        Arc::new(Float64Array::from_iter_values(
                            tratti.iter().map(|t| t.shared_length),
                        )),
                        Arc::new(plenora_core::avanzamento::con_iter(
                            tratti.iter(),
                            |visite_controllate| {
                                visite_controllate
                                    .map(|t| Some(t.wkb.as_slice()))
                                    .collect::<BinaryArray>()
                            },
                        )?),
                    ],
                    righe,
                ))
            }
            Self::Griglia { .. } | Self::Espandi(_) | Self::Ripara(..) => {
                Err(PlenoraError::Internal(format!(
                    "{op}: kernel riga per riga sul percorso delle geometrie decodificate"
                )))
            }
        }
    }
}

/// Una riga con una sola colonna geometria (null se non c'e').
fn una_geometria(geometria: Option<&Geometry<f64>>) -> Result<(Vec<ArrayRef>, usize)> {
    let cella = geometria.map(encode_geometry).transpose()?;
    Ok((vec![binaria(&[cella])?], 1))
}

/// Espansione 1:N: una riga per parte con gli attributi della riga madre e
/// il suo indice in `__parent_index`. `explode` e
/// `delaunay` saltano le geometrie null (nessuna parte), `subdivide` le
/// tiene come una riga con geometria null.
fn espandi(
    op: &str,
    espansione: &Espansione,
    (lato, celle): (&Lato, &BinaryArray),
    batch: &RecordBatch,
    righe_massime: u64,
) -> Result<(Vec<ArrayRef>, usize)> {
    let parti = map_cells(celle, |cella| {
        let geometria = plenora_kernels_geo::wkb_decoder::decode_validated(cella)?;
        let parti: Vec<Vec<u8>> = match espansione {
            Espansione::Suddividi {
                vertici,
                precisione,
            } => extensions2::subdivide_geometria_validated(&geometria, *vertici, *precisione)?,
            Espansione::Esplodi => operations::explode_validated(&geometria)
                .map_err(|e| del_kernel(op, &e))?
                .iter()
                .map(encode_geometry)
                .collect::<Result<_>>()?,
            Espansione::Triangola => extended_algorithms::delaunay_validated(
                &geometria,
                MAX_CELL_COORDINATES,
                righe_massime,
            )
            .map_err(|e| del_kernel(op, &e))?
            .into_iter()
            .map(|triangolo| encode_geometry(&Geometry::Polygon(triangolo)))
            .collect::<Result<_>>()?,
        };
        Ok(Some(parti))
    })?;
    let tiene_i_null = matches!(espansione, Espansione::Suddividi { .. });
    let mut madri: Vec<u64> = Vec::new();
    let mut celle: Vec<Option<Vec<u8>>> = Vec::new();
    for (riga, parti) in parti.into_iter().enumerate() {
        plenora_core::avanzamento::checkpoint(1)?;
        let madre = u64::try_from(riga)
            .map_err(|_| PlenoraError::Internal(format!("{op}: riga non rappresentabile")))?;
        match parti {
            Some(parti) => {
                for parte in parti {
                    plenora_core::avanzamento::checkpoint(1)?;
                    madri.push(madre);
                    celle.push(Some(parte));
                }
            }
            None if tiene_i_null => {
                madri.push(madre);
                celle.push(None);
            }
            None => {}
        }
        let prodotte = u64::try_from(celle.len())
            .map_err(|_| PlenoraError::Internal(format!("{op}: righe non rappresentabili")))?;
        if prodotte > righe_massime {
            return Err(PlenoraError::ResourceLimit(format!(
                "{op}: righe prodotte oltre il limite {righe_massime} dell'arco"
            )));
        }
    }
    let indici = UInt64Array::from(madri);
    let mut colonne = Vec::with_capacity(batch.num_columns() + 1);
    for (indice, colonna) in batch.columns().iter().enumerate() {
        plenora_core::avanzamento::checkpoint(1)?;
        if indice == lato.indice {
            colonne.push(binaria(&celle)?);
        } else {
            colonne.push(take(colonna.as_ref(), &indici, None)?);
        }
    }
    let righe = indici.len();
    colonne.push(Arc::new(indici));
    Ok((colonne, righe))
}

/// Un kernel collettivo sulle geometrie non-null, con un risultato per
/// ciascuna, riportato alla sua riga; le righe null restano null e gli
/// attributi invariati.
fn allineate_alle_righe(
    op: &str,
    (lato, tutte): (&Lato, Vec<Option<Geometry<f64>>>),
    batch: &RecordBatch,
    kernel: impl FnOnce(&[Geometry<f64>]) -> Result<Vec<Option<Geometry<f64>>>>,
) -> Result<(Vec<ArrayRef>, usize)> {
    let mut posizioni = Vec::new();
    let mut presenti = Vec::new();
    for (riga, geometria) in tutte.into_iter().enumerate() {
        plenora_core::avanzamento::checkpoint(1)?;
        if let Some(geometria) = geometria {
            posizioni.push(riga);
            presenti.push(geometria);
        }
    }
    let risultati = kernel(&presenti)?;
    if risultati.len() != posizioni.len() {
        return Err(PlenoraError::Internal(format!(
            "{op}: il kernel non ha reso un risultato per ogni riga non nulla"
        )));
    }
    let mut celle: Vec<Option<Vec<u8>>> = vec![None; batch.num_rows()];
    for (riga, risultato) in posizioni.into_iter().zip(risultati) {
        plenora_core::avanzamento::checkpoint(1)?;
        let cella = celle
            .get_mut(riga)
            .ok_or_else(|| PlenoraError::Internal(format!("{op}: posizione oltre le righe")))?;
        *cella = risultato.as_ref().map(encode_geometry).transpose()?;
    }
    let mut colonne = batch.columns().to_vec();
    sostituisci(op, &mut colonne, lato.indice, vec![binaria(&celle)?])?;
    Ok((colonne, batch.num_rows()))
}

/// `collect`: gruppi nell'**ordine naturale dei valori tipizzati** delle
/// chiavi, dalla prima: il confronto di `table.sort`
/// (`compare_cells_typed` dei kernel tabellari: numeri per valore, testo per
/// byte, date e istanti per istante, `Float64` con `total_cmp`, null dopo i
/// valori). Le geometrie del gruppo restano in ordine d'ingresso; per ogni
/// gruppo la geometria raccolta e i valori chiave della prima riga.
///
/// La permutazione e' quella di `table.sort` (stabile, crescente) su una
/// tabella delle sole chiavi con l'indice di riga in coda: le righe di uno
/// stesso gruppo restano nell'ordine d'ingresso, e il gruppo cambia dove
/// una chiave differisce per lo stesso comparatore.
fn raccogli(
    op: &str,
    geometrie: &[Option<Geometry<f64>>],
    batch: &RecordBatch,
    chiavi: &[usize],
) -> Result<(Vec<ArrayRef>, usize)> {
    let gruppi = plenora_kernels_geo::dissolve::gruppi_in_ordine_verificato(op, batch, chiavi)?;
    let mut raccolte: Vec<Option<Vec<u8>>> = Vec::with_capacity(gruppi.len());
    let mut rappresentanti: Vec<u64> = Vec::with_capacity(gruppi.len());
    for righe in &gruppi {
        plenora_core::avanzamento::checkpoint(1)?;
        let mut gruppo = Vec::with_capacity(righe.len());
        for &riga in righe {
            plenora_core::avanzamento::checkpoint(1)?;
            gruppo.push(geometrie.get(riga).cloned().flatten());
        }
        let raccolta =
            extensions::collect_geometries_validated(&gruppo).map_err(|e| del_kernel(op, &e))?;
        raccolte.push(raccolta.as_ref().map(encode_geometry).transpose()?);
        let prima = righe
            .first()
            .copied()
            .ok_or_else(|| PlenoraError::Internal(format!("{op}: gruppo senza righe")))?;
        rappresentanti.push(
            u64::try_from(prima)
                .map_err(|_| PlenoraError::Internal(format!("{op}: riga non rappresentabile")))?,
        );
    }
    let indici = UInt64Array::from(rappresentanti);
    let mut colonne: Vec<ArrayRef> = Vec::with_capacity(chiavi.len() + 1);
    colonne.push(binaria(&raccolte)?);
    for &indice in chiavi {
        plenora_core::avanzamento::checkpoint(1)?;
        let colonna = batch.columns().get(indice).ok_or_else(|| {
            PlenoraError::Internal(format!("{op}: colonna chiave oltre lo schema"))
        })?;
        colonne.push(take(colonna.as_ref(), &indici, None)?);
    }
    Ok((colonne, indici.len()))
}

/// `generate_grid`: geometria, `cell_i`, `cell_j` e, se chiesti, i
/// centroidi; l'ingresso fa solo da innesco.
fn griglia(
    estensione: &GridExtent,
    lato: f64,
    forma: GridShape,
    centroidi: bool,
) -> Result<(Vec<ArrayRef>, usize)> {
    let celle = extensions2::generate_grid_rows(estensione, lato, forma)?;
    let mut colonne: Vec<ArrayRef> = vec![
        Arc::new(plenora_core::avanzamento::con_iter(
            celle.iter(),
            |visite_controllate| {
                visite_controllate
                    .map(|cella| Some(cella.wkb.as_slice()))
                    .collect::<BinaryArray>()
            },
        )?),
        Arc::new(UInt64Array::from_iter_values(
            celle.iter().map(|c| c.cell_i),
        )),
        Arc::new(UInt64Array::from_iter_values(
            celle.iter().map(|c| c.cell_j),
        )),
    ];
    if centroidi {
        colonne.push(Arc::new(Float64Array::from_iter_values(
            celle.iter().map(|c| c.centroid_x),
        )));
        colonne.push(Arc::new(Float64Array::from_iter_values(
            celle.iter().map(|c| c.centroid_y),
        )));
    }
    Ok((colonne, celle.len()))
}
