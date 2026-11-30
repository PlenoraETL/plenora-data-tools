//! Le facciate introdotte da P10 conservano dati, limiti e consumo del reader.
#![allow(clippy::unwrap_used, clippy::expect_used)]
mod comune;
#[macro_use]
#[path = "../../../tests/comune/esito.rs"]
mod esito;

use parquet::file::reader::{ChunkReader, Length};
use plenora_core::{ErrorCategory, ErrorPhase};
use plenora_io::{ipc, parquet_io, scrivi_tabella, LimitiLettura, OpzioniScrittura};
use std::fs::File;
use std::io::{Cursor, Read};

#[test]
fn ipc_da_memoria_conserva_tabella_e_metadati() {
    let tabella = comune::tabella_larga();
    let dir = comune::cartella();
    for nome in ["dati.arrow", "dati.arrows"] {
        let percorso = dir.path().join(nome);
        scrivi_tabella(&tabella, &percorso, &OpzioniScrittura::default()).unwrap();
        let byte = std::fs::read(percorso).unwrap();
        comune::identiche(
            &tabella,
            &ipc::leggi_bytes(&byte, u64::MAX, &LimitiLettura::default()).unwrap(),
        );
    }
}

#[test]
fn ipc_reader_consuma_solo_la_lunghezza_dichiarata_dalla_posizione_corrente() {
    let tabella = comune::tabella_larga();
    let dir = comune::cartella();
    let percorso = dir.path().join("dati.arrow");
    scrivi_tabella(&tabella, &percorso, &OpzioniScrittura::default()).unwrap();
    let byte = std::fs::read(percorso).unwrap();
    let mut ingresso = b"prefisso".to_vec();
    ingresso.extend_from_slice(&byte);
    ingresso.extend_from_slice(b"successivo");
    let mut reader = Cursor::new(ingresso);
    reader.set_position(8);
    let letta = ipc::leggi_reader(
        &mut reader,
        byte.len() as u64,
        u64::MAX,
        &LimitiLettura::default(),
    )
    .unwrap();
    comune::identiche(&tabella, &letta);
    let mut resto = Vec::new();
    reader.read_to_end(&mut resto).unwrap();
    assert_eq!(resto, b"successivo");
}

#[test]
fn ipc_reader_rifiuta_budget_prima_di_consumare_e_troncamento_come_io() {
    let limiti = LimitiLettura::default();
    let mut reader = Cursor::new(b"ARROW1");
    assert_rifiuto!(
        ipc::leggi_reader(&mut reader, 7, 6, &limiti),
        ErrorCategory::ResourceLimit,
        ErrorPhase::Write
    );
    assert_eq!(reader.position(), 0);
    assert_rifiuto!(
        ipc::leggi_reader(&mut reader, 7, 7, &limiti),
        ErrorCategory::Io,
        ErrorPhase::Write
    );
}

#[test]
fn parquet_reader_file_e_bytes_conservano_tabella_e_metadati() {
    let tabella = comune::tabella_larga();
    let dir = comune::cartella();
    let percorso = dir.path().join("dati.parquet");
    scrivi_tabella(&tabella, &percorso, &OpzioniScrittura::default()).unwrap();
    let file = File::open(&percorso).unwrap();
    let byte = file
        .get_bytes(0, usize::try_from(file.len()).unwrap())
        .unwrap();
    let limiti = LimitiLettura::default();
    comune::identiche(
        &tabella,
        &parquet_io::leggi_reader(file, u64::MAX, &limiti).unwrap(),
    );
    comune::identiche(
        &tabella,
        &parquet_io::leggi_reader(byte, u64::MAX, &limiti).unwrap(),
    );
}

#[test]
fn parquet_reader_applica_il_tetto_del_footer_anche_da_memoria() {
    let tabella = comune::tabella_larga();
    let dir = comune::cartella();
    let percorso = dir.path().join("dati.parquet");
    scrivi_tabella(&tabella, &percorso, &OpzioniScrittura::default()).unwrap();
    let file = File::open(&percorso).unwrap();
    let byte = file
        .get_bytes(0, usize::try_from(file.len()).unwrap())
        .unwrap();
    let limiti = LimitiLettura {
        max_byte_metadati: 0,
        ..LimitiLettura::default()
    };
    assert_rifiuto!(
        parquet_io::leggi_reader(byte, u64::MAX, &limiti),
        ErrorCategory::ResourceLimit,
        ErrorPhase::Write
    );
    assert_rifiuto!(
        parquet_io::leggi_reader(file, u64::MAX, &limiti),
        ErrorCategory::ResourceLimit,
        ErrorPhase::Write
    );
}

#[test]
fn parquet_reader_rifiuta_la_coda_assente_senza_inventare_righe() {
    let dir = comune::cartella();
    let percorso = dir.path().join("corto.parquet");
    for contenuto in [b"".as_slice(), b"PAR1", b"PAR1xxxx"] {
        std::fs::write(&percorso, contenuto).unwrap();
        let file = File::open(&percorso).unwrap();
        let byte = file.get_bytes(0, contenuto.len()).unwrap();
        let limiti = LimitiLettura {
            max_byte_metadati: u64::MAX,
            ..LimitiLettura::default()
        };
        assert_rifiuto!(
            parquet_io::leggi_reader(byte, u64::MAX, &limiti),
            ErrorCategory::DataMapping,
            ErrorPhase::Write
        );
        assert_rifiuto!(
            parquet_io::leggi_reader(file, u64::MAX, &limiti),
            ErrorCategory::DataMapping,
            ErrorPhase::Write
        );
    }
}
