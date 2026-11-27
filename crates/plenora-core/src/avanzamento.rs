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
    let risultato = esegui()?;
    checkpoint(0)?;
    Ok(risultato)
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
