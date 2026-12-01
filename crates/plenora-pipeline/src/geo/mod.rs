//! Le operazioni geo del runner: funzioni `RecordBatch` → `RecordBatch`
//! sui kernel di `plenora-kernels-geo`.
//!
//! Il contratto d'uscita lo decide l'analisi dei kernel
//! (`analyze_geo_contract`, in validazione); qui la config si legge con gli
//! stessi tipi dell'analisi (`plenora_kernels_geo::analyze::config`), una
//! volta, e in esecuzione il passo calcola le colonne dell'uscita nell'ordine
//! del contratto e le monta sul suo schema. Nessuna fusione, nessuno
//! streaming: una tabella intera per ingresso, come per le tabellari.
//!
//! **Verifica unica** ([`Lato::verifica`]): per ogni colonna geometria
//! operando, il contratto del campo su tutte le celle (buona forma, SRID,
//! tipi, dimensioni: `valori_arrow`, l'ordine dei vettori di famiglia), poi
//! una passata di decodifica in ordine di riga con, per cella, struttura
//! WKB, tipi dichiarati dal contratto, dominio di validita' del CRS
//! (`validate_geometry_domain`, per le operazioni che dipendono dagli assi)
//! e validita' OGC, quando il kernel la richiede ([`Esigenza`]). Il primo
//! errore in ordine di riga vince; un lato si verifica per intero prima del
//! successivo. Le altre
//! colonne geometria degli ingressi, che il kernel non tocca, si verificano
//! dopo nella sola forma del contratto del campo. I kernel ricevono dati
//! verificati e non ripetono i controlli: la validazione OGC e' una per
//! geometria, qui. La precisione dei kernel che la chiedono e' 1 cm a terra
//! nelle unita' del CRS (`Precision::from_crs`), calcolata in validazione.
//!
//! I buffer Arrow degli ingressi li valida il runner, una volta per tabella.
//!
//! Sull'uscita: una geometria null in una colonna che il contratto dichiara
//! non nullable e' un errore esplicito del passo (una geometria vuota in
//! ingresso a `point_on_surface`, per esempio), e ogni geometria prodotta
//! deve avere un tipo che il contratto dichiara (altrimenti `Internal`:
//! analisi e kernel divergono).

mod binari;
mod collettivi;
mod errori;
mod unari;

use std::sync::Arc;

use geo::Geometry;
use plenora_core::arrow::array::{Array, ArrayRef, BinaryArray, RecordBatch};
use plenora_core::catalog::OperationDescriptor;
use plenora_core::contract::{
    DataContract, GeometryColumnContract, GeometryType, TypesDeclaration,
};
use plenora_core::crs::ResolvedCrs;
use plenora_core::limits::Limits;
use plenora_core::{PlenoraError, Result};
use plenora_kernels_geo::arrow_adapter::map_cells;
use plenora_kernels_geo::decoded_size::decoded_size_xy;
use plenora_kernels_geo::geodetica::EllissoideGeodetico;
use plenora_kernels_geo::margine::MargineMemoria;
use plenora_kernels_geo::rust_backend::precision::Precision;
use plenora_kernels_geo::valori_arrow::{verifica_colonne, ContrattoValore};
use serde::de::DeserializeOwned;
use serde_json::Value;

use self::binari::KernelBinario;
use self::collettivi::KernelCollettivo;
use self::unari::KernelUnario;

/// Una colonna geometria d'ingresso di un passo.
#[derive(Debug)]
pub struct Lato {
    /// Posizione nello schema dell'ingresso.
    indice: usize,
    nome: String,
    crs: ResolvedCrs,
    /// Tipi dichiarati con un elenco (`exact` o `mixed`), se ci sono.
    tipi: Option<Vec<GeometryType>>,
    /// Il dominio del CRS si verifica per le operazioni che dipendono dagli
    /// assi (`richiede_ordine_assi`).
    dominio: bool,
}

/// Che cosa il kernel chiede delle celle della colonna, deciso in
/// preparazione.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Esigenza {
    /// Struttura WKB, contratto del campo e dominio del CRS: `make_valid` e
    /// `geometry_diagnostics` lavorano anche su geometrie OGC-invalide.
    Struttura,
    /// Anche la validita' OGC, una volta per geometria.
    Valide,
}

/// Una colonna geometria dopo la verifica: i byte e, se il kernel lavora su
/// tutta la colonna insieme, le geometrie decodificate (una voce per riga).
pub struct Verificate<'a> {
    pub celle: &'a BinaryArray,
    pub geometrie: Option<Vec<Option<Geometry<f64>>>>,
}

impl Verificate<'_> {
    /// Le geometrie decodificate: `Internal` se il kernel non le ha chieste.
    fn geometrie(self, op: &str) -> Result<Vec<Option<Geometry<f64>>>> {
        self.geometrie.ok_or_else(|| {
            PlenoraError::Internal(format!(
                "{op}: kernel collettivo senza le geometrie decodificate"
            ))
        })
    }
}

impl Lato {
    /// L'operando geometrico scelto dal selettore (o la primaria), con il
    /// suo CRS risolto.
    ///
    /// L'analisi ha gia' risolto l'operando, XY e con CRS risolto: un'assenza
    /// qui e' `Internal`.
    fn di(op: &str, contratto: &DataContract, geometria: &GeometryColumnContract) -> Result<Self> {
        let crs = geometria.crs.as_resolved().cloned().ok_or_else(|| {
            PlenoraError::Internal(format!("{op}: geometria senza CRS risolto dopo l'analisi"))
        })?;
        let indice = contratto.schema.index_of(&geometria.name).map_err(|_| {
            PlenoraError::Internal(format!("{op}: colonna geometria assente dallo schema"))
        })?;
        Ok(Self {
            indice,
            nome: geometria.name.clone(),
            crs,
            tipi: tipi_con_elenco(geometria),
            dominio: plenora_kernels_geo::analyze::richiede_ordine_assi(op),
        })
    }

    /// La colonna `Binary` del lato nel batch (lo schema e' quello validato).
    fn celle<'a>(&self, op: &str, batch: &'a RecordBatch) -> Result<&'a BinaryArray> {
        plenora_core::colonna_tipizzata::<BinaryArray>(batch, self.indice).ok_or_else(|| {
            PlenoraError::Internal(format!(
                "{op}: la colonna geometria `{}` non e' Binary dopo la validazione",
                self.nome
            ))
        })
    }

    /// La precisione dichiarata delle operazioni geografiche nel CRS della
    /// colonna: 1 cm a terra.
    fn precisione(&self) -> Result<Precision> {
        Precision::from_crs(&self.crs).map_err(PlenoraError::from)
    }

    /// L'ellissoide del datum del CRS della colonna, per le misure
    /// geodetiche: `Crs` (`ELLIPSOID_REQUIRED`) se il CRS non lo porta
    /// (l'analisi lo ha gia' chiesto: qui e' una seconda difesa).
    fn ellissoide(&self, op: &str) -> Result<EllissoideGeodetico> {
        EllissoideGeodetico::da_crs(&self.crs)
            .map_err(|errore| PlenoraError::from(errore).con_contesto(op))
    }

    /// La verifica unica della colonna: il contratto del campo (buona forma,
    /// SRID, tipi, dimensioni) su tutte le celle, poi per ogni cella non-null
    /// in ordine di riga la struttura WKB con la decodifica, i tipi dichiarati
    /// dal contratto, il dominio del CRS e, se il kernel la chiede, la
    /// validita' OGC. Con `materializza` restituisce anche le geometrie
    /// decodificate.
    fn verifica<'a>(
        &self,
        op: &str,
        batch: &'a RecordBatch,
        esigenza: Esigenza,
        materializza: bool,
    ) -> Result<Verificate<'a>> {
        let schema = batch.schema();
        let campo = schema.field(self.indice);
        plenora_core::contract::geometry_metadata_policy::require_planar(campo)?;
        // Il contratto dei valori e' quello del campo della tabella (encoding,
        // SRID, tipi, dimensioni dichiarati), letto una volta per passo: lo
        // schema canonico del contratto normalizza l'encoding e non basta.
        let chiavi = ContrattoValore::da_campo(campo)?;
        let celle = self.celle(op, batch)?;
        // Prima il contratto del campo su tutta la colonna (buona forma, SRID,
        // tipi, dimensioni dichiarati: l'ordine GEO-011/REJ-002 dei vettori di
        // famiglia), poi la decodifica: un SRID EWKB diverso dal campo alla
        // riga N si dice prima del protocollo 2D che rifiuta ogni SRID alla
        // riga 0.
        map_cells(celle, |payload| chiavi.verifica(payload).map(|()| Some(())))?;
        let verifica_una = |payload: &[u8]| -> Result<Geometry<f64>> {
            let geometria = plenora_kernels_geo::wkb_decoder::decode_validated(payload)?;
            if let Some(ammessi) = self.tipi.as_deref() {
                if !tipo_wkb(payload).is_some_and(|tipo| ammessi.contains(&tipo)) {
                    return Err(PlenoraError::Schema(format!(
                        "{op}: una geometria della colonna `{}` ha un tipo che il contratto \
                         dell'ingresso non dichiara",
                        self.nome
                    )));
                }
            }
            if self.dominio {
                nel_dominio(op, &geometria, &self.crs)?;
            }
            if esigenza == Esigenza::Valide {
                plenora_kernels_geo::verifica_ogc(&geometria)?;
            }
            Ok(geometria)
        };
        let geometrie = if materializza {
            Some(map_cells(celle, |payload| verifica_una(payload).map(Some))?)
        } else {
            map_cells(celle, |payload| verifica_una(payload).map(|_| Some(())))?;
            None
        };
        Ok(Verificate { celle, geometrie })
    }
}

/// I byte delle geometrie decodificate di una colonna, dalle intestazioni
/// del WKB e senza decodificare: il posto di ogni riga piu' l'heap che il
/// decoder costruirebbe ([`decoded_size_xy`], esatto per il nostro
/// decoder). Una cella che la camminata rifiuta conta solo il suo posto: la
/// verifica la rifiutera'.
fn byte_decodificate_previste(celle: &BinaryArray) -> u64 {
    let posto = std::mem::size_of::<Option<Geometry<f64>>>() as u64;
    (0..celle.len()).fold(0_u64, |totale, riga| {
        let heap = if celle.is_null(riga) {
            0
        } else {
            decoded_size_xy(celle.value(riga)).unwrap_or(0)
        };
        totale.saturating_add(posto).saturating_add(heap)
    })
}

/// Ogni cella non-null nel dominio di validita' del CRS, dopo la sola
/// decodifica strutturale.
fn verifica_dominio(op: &str, celle: &BinaryArray, crs: &ResolvedCrs) -> Result<()> {
    map_cells(celle, |cella| {
        let geometria = plenora_kernels_geo::wkb_decoder::decode_validated(cella)?;
        nel_dominio(op, &geometria, crs)?;
        Ok(None::<()>)
    })
    .map(drop)
}

/// I tipi dichiarati con un elenco non vuoto (`exact` o `mixed`).
fn tipi_con_elenco(geometria: &GeometryColumnContract) -> Option<Vec<GeometryType>> {
    let dichiarati = geometria.types.value()?;
    match dichiarati.declaration() {
        TypesDeclaration::Exact | TypesDeclaration::Mixed if !dichiarati.types().is_empty() => {
            Some(dichiarati.types().to_vec())
        }
        _ => None,
    }
}

/// Ogni coordinata nel dominio di validita' del CRS.
fn nel_dominio(op: &str, geometria: &Geometry<f64>, crs: &ResolvedCrs) -> Result<()> {
    plenora_kernels_geo::crs::validate_geometry_domain(geometria, crs)
        .map_err(|errore| PlenoraError::from(errore).con_contesto(op))
}

/// Il tipo geometrico dal type code di una cella WKB (ISO, o EWKB con i
/// flag alti); `None` se la cella e' troncata o il codice sconosciuto.
fn tipo_wkb(cella: &[u8]) -> Option<GeometryType> {
    let (&ordine, resto) = cella.split_first()?;
    let byte = *resto.first_chunk::<4>()?;
    let codice = match ordine {
        0 => u32::from_be_bytes(byte),
        1 => u32::from_le_bytes(byte),
        _ => return None,
    };
    let base = if codice & 0xE000_0000 == 0 {
        codice % 1000
    } else {
        codice & 0x0000_FFFF
    };
    GeometryType::from_wkb_base_type(base)
}

/// Ogni cella non-null e' di un tipo dell'elenco (nessun controllo senza
/// elenco). `Err(())` alla prima che non lo e'.
fn verifica_tipi_dichiarati(
    celle: &BinaryArray,
    ammessi: Option<&[GeometryType]>,
) -> Result<std::result::Result<(), ()>> {
    let Some(ammessi) = ammessi else {
        return Ok(Ok(()));
    };
    for riga in 0..celle.len() {
        plenora_core::avanzamento::checkpoint(1)?;
        if celle.is_null(riga) {
            continue;
        }
        match tipo_wkb(celle.value(riga)) {
            Some(tipo) if ammessi.contains(&tipo) => {}
            _ => return Ok(Err(())),
        }
    }
    Ok(Ok(()))
}

/// Monta le colonne calcolate sullo schema del contratto d'uscita.
///
/// # Errors
///
/// - `InvalidPlan` per una geometria null in una colonna non nullable;
/// - `Internal` per un numero di colonne diverso dal contratto o una
///   geometria di un tipo che il contratto non dichiara.
fn monta(
    op: &str,
    uscita: &DataContract,
    colonne: Vec<ArrayRef>,
    righe: usize,
) -> Result<RecordBatch> {
    if colonne.len() != uscita.schema.fields().len() {
        return Err(PlenoraError::Internal(format!(
            "{op}: colonne calcolate diverse da quelle del contratto"
        )));
    }
    for geometria in &uscita.geometries {
        plenora_core::avanzamento::checkpoint(1)?;
        let indice = uscita.schema.index_of(&geometria.name).map_err(|_| {
            PlenoraError::Internal(format!(
                "{op}: geometria del contratto assente dallo schema"
            ))
        })?;
        let celle = colonne
            .get(indice)
            .and_then(|colonna| colonna.as_any().downcast_ref::<BinaryArray>())
            .ok_or_else(|| {
                PlenoraError::Internal(format!("{op}: colonna geometria calcolata non Binary"))
            })?;
        if !geometria.nullable && celle.null_count() > 0 {
            return Err(PlenoraError::InvalidPlan(format!(
                "{op}: il risultato di una riga e' vuoto (null), ma la colonna geometria \
                 `{}` del contratto non ammette null",
                geometria.name
            )));
        }
        verifica_tipi_dichiarati(celle, tipi_con_elenco(geometria).as_deref())?.map_err(|()| {
            PlenoraError::Internal(format!(
                "{op}: una geometria prodotta ha un tipo che il contratto d'uscita non \
                     dichiara (analisi e kernel divergono)"
            ))
        })?;
    }
    plenora_core::batch_with_rows(uscita.schema.clone(), colonne, righe)
}

/// Sostituisce la colonna `indice` con `nuove` (una o piu' colonne);
/// `Internal` se l'indice e' fuori dalle colonne.
fn sostituisci(
    op: &str,
    colonne: &mut Vec<ArrayRef>,
    indice: usize,
    nuove: Vec<ArrayRef>,
) -> Result<()> {
    if indice >= colonne.len() {
        return Err(PlenoraError::Internal(format!(
            "{op}: colonna geometria oltre le colonne dell'ingresso"
        )));
    }
    colonne.splice(indice..=indice, nuove).for_each(drop);
    Ok(())
}

/// Una colonna `Binary` di celle WKB.
fn binaria(celle: &[Option<Vec<u8>>]) -> Result<ArrayRef> {
    Ok(Arc::new(plenora_core::avanzamento::con_iter(
        celle,
        |it| it.map(Option::as_deref).collect::<BinaryArray>(),
    )?))
}

/// La config nei tipi dell'analisi: l'analisi l'ha gia' accettata con lo
/// stesso tipo, un rifiuto qui e' comunque un errore di piano.
fn config<T: DeserializeOwned>(op: &str, config: &Value) -> Result<T> {
    // Senza il testo di serde, che cita i valori scritti.
    T::deserialize(config).map_err(|errore| {
        PlenoraError::InvalidPlan(format!(
            "{op}: config non valida: {}",
            plenora_core::json::descrivi_errore_config(&errore)
        ))
    })
}

/// Il kernel di un passo geo, con la config gia' letta.
#[derive(Debug)]
enum Kernel {
    Unario(Box<KernelUnario>),
    /// Con il limite di righe dell'arco d'uscita, tetto dei kernel.
    Collettivo(Box<KernelCollettivo>, u64),
    /// Due tabelle (left, right), con lo stesso limite di righe.
    Binario(Box<KernelBinario>, u64),
}

impl Kernel {
    /// Che cosa il kernel chiede delle celle e se vuole le geometrie
    /// decodificate di tutta la colonna.
    fn esigenza(&self) -> (Esigenza, bool) {
        match self {
            Self::Unario(kernel) => kernel.esigenza(),
            Self::Collettivo(kernel, _) => kernel.esigenza(),
            Self::Binario(..) => (Esigenza::Valide, true),
        }
    }
}

/// Un passo geo validato: il kernel e le colonne geometria degli ingressi.
#[derive(Debug)]
pub struct PassoGeo {
    op: &'static str,
    /// Una voce per ingresso: la sua colonna geometria, se ne ha una.
    lati: Vec<Option<Lato>>,
    kernel: Kernel,
}

/// Il limite di righe dell'arco d'uscita, che i kernel ricevono come tetto
/// dell'output: `max_output_rows` per un output
/// del piano, `max_rows_per_edge` altrimenti.
const fn righe_massime(limiti: &Limits, uscita_del_piano: bool) -> u64 {
    if uscita_del_piano {
        limiti.rows.max_output_rows
    } else {
        limiti.rows.max_rows_per_edge
    }
}

impl PassoGeo {
    /// Legge la config e prepara il kernel.
    ///
    /// # Errors
    ///
    /// - `Unsupported`: operazione geo senza dispatch nel runner;
    /// - gli errori di lettura della config e della precisione del CRS.
    pub(crate) fn prepara_risolto(
        descrittore: &'static OperationDescriptor,
        preparazione: &mut plenora_kernels_geo::analyze::PreparedGeoContract,
        ingressi: &[DataContract],
        limiti: &Limits,
        uscita_del_piano: bool,
    ) -> Result<Self> {
        let op = descrittore.id;
        let valore = &preparazione.config;
        let uscita = &preparazione.contract;
        let lati = plenora_core::avanzamento::con_iter(ingressi.iter(), |visite_controllate| {
            visite_controllate
                .zip(preparazione.operands.iter().map(Option::as_ref))
                .map(|(contratto, geometry)| {
                    geometry
                        .map(|geometry| Lato::di(op, contratto, geometry))
                        .transpose()
                })
                .collect::<Result<Vec<_>>>()
        })??;
        let righe = righe_massime(limiti, uscita_del_piano);
        let kernel = if let Some(unario) =
            KernelUnario::prepara(op, valore, &lati, ingressi, uscita, righe)?
        {
            Kernel::Unario(Box::new(unario))
        } else if let Some(collettivo) =
            KernelCollettivo::prepara(op, valore, &lati, ingressi, limiti)?
        {
            Kernel::Collettivo(Box::new(collettivo), righe)
        } else if let Some(binario) =
            KernelBinario::prepara(op, valore, &lati, limiti, preparazione.sjoin.take())?
        {
            Kernel::Binario(Box::new(binario), righe)
        } else {
            return Err(PlenoraError::Unsupported(format!(
                "{op}: operazione geo senza dispatch nel runner"
            )));
        };
        Ok(Self { op, lati, kernel })
    }

    /// Righe dell'uscita note a secco, per il modello di costo
    /// (`generate_grid`: le celle della griglia); zero altrimenti.
    pub fn righe_previste(uscita: &DataContract) -> u64 {
        uscita
            .properties
            .row_count
            .as_ref()
            .and_then(|righe| righe.value().copied())
            .unwrap_or(0)
    }

    /// Esegue il passo sugli ingressi, gia' validati come buffer Arrow dal
    /// runner (una volta per tabella), e monta l'uscita sul contratto.
    ///
    /// Prima del kernel la **verifica unica** degli ingressi: i lati
    /// operandi ([`Lato::verifica`]), nell'ordine degli ingressi, poi le
    /// altre colonne geometria nella forma del contratto del campo.
    ///
    /// `margine` sono i byte che il passo puo' ancora occupare (budget meno
    /// byte vivi, come per i kernel tabellari): i kernel geo che crescono
    /// con i dati lo ricevono ([`plenora_kernels_geo::margine`]) e si
    /// fermano con `ResourceLimit` prima di superarlo. Per i kernel binari,
    /// che tengono vive le geometrie decodificate dei due lati, il margine
    /// si verifica dalle intestazioni del WKB prima di decodificare.
    ///
    /// Rende la tabella montata e, per `make_valid` con `tipo_ingresso`, le
    /// parti scartate: l'unico canale degli effetti verso il resoconto.
    ///
    /// # Errors
    ///
    /// Gli errori della verifica degli ingressi, dei kernel e del montaggio.
    pub fn esegui(
        &self,
        ingressi: &[&RecordBatch],
        uscita: &DataContract,
        margine: usize,
    ) -> Result<(
        RecordBatch,
        Option<plenora_kernels_geo::rust_backend::mantieni::PartiScartate>,
    )> {
        let margine = MargineMemoria::byte(u64::try_from(margine).unwrap_or(u64::MAX));
        if ingressi.len() != self.lati.len() {
            return Err(PlenoraError::Internal(format!(
                "{}: numero di ingressi diverso da quello validato",
                self.op
            )));
        }
        let (esigenza, materializza) = self.kernel.esigenza();
        if let Kernel::Binario(..) = &self.kernel {
            plenora_core::avanzamento::checkpoint(0)?;
            let mut previsti = 0_u64;
            for (lato, batch) in self.lati.iter().zip(ingressi) {
                if let Some(lato) = lato {
                    previsti = previsti
                        .saturating_add(byte_decodificate_previste(lato.celle(self.op, batch)?));
                }
            }
            margine.verifica(previsti).map_err(|superato| {
                PlenoraError::ResourceLimit(format!("{}: {superato}", self.op))
            })?;
        }
        let mut verificati = Vec::with_capacity(self.lati.len());
        for (lato, batch) in self.lati.iter().zip(ingressi) {
            plenora_core::avanzamento::checkpoint(1)?;
            verificati.push(
                lato.as_ref()
                    .map(|lato| {
                        lato.verifica(self.op, batch, esigenza, materializza)
                            .map(|verificate| (lato, verificate))
                    })
                    .transpose()?,
            );
        }
        for (lato, batch) in self.lati.iter().zip(ingressi) {
            let escluse: Vec<usize> = lato.iter().map(|lato| lato.indice).collect();
            verifica_colonne(batch, &escluse)?;
        }
        let mut verificati = verificati.into_iter();
        let mut parti_scartate = None;
        let (colonne, righe) = match &self.kernel {
            Kernel::Unario(kernel) => {
                let [batch] = ingressi else {
                    return Err(PlenoraError::Internal(format!(
                        "{}: operazione unaria con piu' ingressi",
                        self.op
                    )));
                };
                let operando = verificati.next().flatten();
                kernel.esegui(
                    self.op,
                    operando
                        .as_ref()
                        .map(|(lato, verificate)| (*lato, verificate.celle)),
                    batch,
                    uscita,
                    margine,
                )?
            }
            Kernel::Collettivo(kernel, righe_massime) => {
                let [batch] = ingressi else {
                    return Err(PlenoraError::Internal(format!(
                        "{}: operazione unaria con piu' ingressi",
                        self.op
                    )));
                };
                let (colonne, righe, perse) = kernel.esegui(
                    self.op,
                    verificati.next().flatten(),
                    batch,
                    *righe_massime,
                    margine,
                )?;
                parti_scartate = perse;
                (colonne, righe)
            }
            Kernel::Binario(kernel, righe_massime) => {
                let ([sinistra, destra], Some(geo_left), Some(geo_right)) = (
                    ingressi,
                    verificati.next().flatten(),
                    verificati.next().flatten(),
                ) else {
                    return Err(PlenoraError::Internal(format!(
                        "{}: operazione binaria senza due ingressi geometrici",
                        self.op
                    )));
                };
                kernel.esegui(
                    self.op,
                    (geo_left, geo_right),
                    (sinistra, destra),
                    *righe_massime,
                    margine,
                )?
            }
        };
        monta(self.op, uscita, colonne, righe).map(|tabella| (tabella, parti_scartate))
    }
}

#[deny(clippy::disallowed_methods)]
#[cfg(test)]
mod tests {
    use plenora_core::contract::GeometryType;

    use super::tipo_wkb;

    /// **La config riletta dal runner non cita i valori scritti** (errori
    /// senza dati): l'analisi la accetta prima con lo stesso tipo, ma un
    /// rifiuto qui avrebbe il testo di serde.
    #[test]
    fn la_config_rifiutata_non_cita_i_valori_scritti() {
        let errore = super::config::<plenora_kernels_geo::analyze::config::BufferConfig>(
            "geo.buffer",
            &serde_json::json!({"distance": "VALORE_SEGRETO", "CHIAVE_SEGRETA": 1}),
        )
        .expect_err("config rifiutata");
        assert_eq!(errore.category(), plenora_core::ErrorCategory::InvalidPlan);
        assert_eq!(errore.phase(), plenora_core::ErrorPhase::Validate);
        let errore = errore.to_string();
        assert!(
            errore.contains("geo.buffer: config non valida: "),
            "{errore}"
        );
        assert!(!errore.contains("SEGRET"), "{errore}");
    }

    #[test]
    fn il_tipo_si_legge_dal_type_code_iso_ed_ewkb() {
        assert_eq!(tipo_wkb(&[1, 3, 0, 0, 0]), Some(GeometryType::Polygon));
        assert_eq!(tipo_wkb(&[0, 0, 0, 0, 6]), Some(GeometryType::MultiPolygon));
        // ISO Z (1001) e EWKB Z (0x80000001).
        assert_eq!(tipo_wkb(&[1, 0xE9, 3, 0, 0]), Some(GeometryType::Point));
        assert_eq!(tipo_wkb(&[1, 1, 0, 0, 0x80]), Some(GeometryType::Point));
        assert_eq!(tipo_wkb(&[1, 3, 0]), None);
        assert_eq!(tipo_wkb(&[2, 1, 0, 0, 0]), None);
        assert_eq!(tipo_wkb(&[1, 99, 0, 0, 0]), None);
    }
}
