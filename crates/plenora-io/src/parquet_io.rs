//! Parquet e `GeoParquet`: lettura in un solo `RecordBatch`, scrittura
//! deterministica.
//!
//! **Lettura.** Prima che `parquet` lo decodifichi, il footer dichiarato
//! deve stare nel tetto dei metadati; la decodifica stessa ha un tetto di
//! memoria ([`budget_del_footer`]) e una profondità massima dello schema
//! ([`MAX_PROFONDITA_SCHEMA`]), entrambi del fork `parquet` (lo schema si
//! converte per ricorsione: senza tetto uno schema profondo esauriva lo
//! stack, un aborto); dopo, i row group entro il massimo
//! ([`crate::confine`]). Ogni chiamata a `parquet` sui byte del file gira
//! dentro la barriera anti-panico ([`crate::confine::barriera`]); un
//! aborto per allocazione dentro `parquet` non si ferma (docs/file.md, «File»,
//! limiti dichiarati). Poi si controllano i codec di tutti i
//! column chunk (solo `UNCOMPRESSED`, `SNAPPY`, `ZSTD` sono compilati) e lo
//! schema Arrow incorporato (`ARROW:schema`): se c'è, lo schema che
//! `parquet` applica deve coincidere campo per campo (nome, tipo,
//! nullabilità, metadati) con quello incorporato, perché `parquet` ricade in
//! silenzio sul tipo Parquet quando il tipo incorporato non è applicabile.
//! La lettura usa un batch grande quanto il file (un solo `RecordBatch`
//! anche con più row group: niente `concat_batches`, niente seconda copia);
//! poi i byte vivi esatti contro il budget residuo, e con il metadato di
//! file `geo` la mappatura `GeoParquet` ([`crate::geoparquet`]).
//!
//! **Scrittura.** Proprietà fisse: `created_by` costante (quello di
//! `parquet-rs` alla versione pinnata), formato 1.0 delle pagine, row group
//! di al più [`RIGHE_PER_ROW_GROUP`] righe, statistiche di pagina, niente
//! bloom filter; lo stesso batch dà gli stessi byte. Dopo la scrittura si
//! rilegge il footer del file e se ne verifica lo schema incorporato
//! ([`verifica_schema`]).

use std::collections::BTreeMap;
use std::fs::File;
use std::io::Write;
use std::path::Path;
use std::sync::Arc;

use base64::Engine;
use parquet::arrow::arrow_reader::{
    ArrowReaderMetadata, ArrowReaderOptions, ParquetRecordBatchReaderBuilder,
};
use parquet::arrow::{ArrowWriter, ARROW_SCHEMA_META_KEY};
use parquet::basic::LogicalType;
use parquet::basic::{Compression, ConvertedType, Type as TipoFisico, ZstdLevel};
use parquet::errors::ParquetError;
use parquet::file::metadata::{
    KeyValue, ParquetMetaData, ParquetMetaDataOptions, ParquetMetaDataReader,
};
use parquet::file::properties::{
    EnabledStatistics, WriterProperties, WriterVersion, DEFAULT_CREATED_BY,
};
use parquet::schema::types::Type as TipoParquet;
use plenora_core::arrow::array::cast::AsArray;
use plenora_core::arrow::array::types::{
    Decimal128Type, Decimal256Type, Decimal32Type, Decimal64Type, IntervalDayTimeType,
    IntervalYearMonthType,
};
use plenora_core::arrow::array::{make_array, Array, ArrayRef, RecordBatch};
use plenora_core::arrow::schema::{DataType, IntervalUnit};
use plenora_core::arrow::schema::{Schema, SchemaRef};
use plenora_core::arrow::select::concat::concat_batches;
use plenora_core::contract::arrow_metadata::GEO_METADATA_KEY;
use plenora_core::memoria::byte_vivi;
use plenora_core::{PlenoraError, Result};

use crate::confine::{
    barriera, malformato, oltre_il_limite, verifica_metadati_custom, LimitiLettura,
};
use crate::formato::CompressioneParquet;
use crate::geoparquet;
use crate::memoria::{oltre_il_budget, stima_byte};

/// Righe massime per row group in scrittura.
pub const RIGHE_PER_ROW_GROUP: usize = 1024 * 1024;

/// Profondità massima dello schema del footer.
///
/// È quella predefinita del fork `parquet` (`DEFAULT_MAX_SCHEMA_DEPTH`),
/// dichiarata qui perché la lettura non dipenda da un default. Gli schemi reali hanno pochi livelli; le
/// geometrie native `GeoParquet` ne raggiungono cinque o sei.
pub const MAX_PROFONDITA_SCHEMA: usize = parquet::file::metadata::DEFAULT_MAX_SCHEMA_DEPTH;

/// Quante volte il tetto dei metadati può occupare la decodifica del footer.
///
/// Le strutture Rust dei metadati (un `ColumnChunkMetaData` per colonna e
/// row group, i percorsi delle foglie) pesano più dei byte Thrift che le
/// descrivono. Con il tetto predefinito (16 MiB) sono 256 MiB.
pub const FATTORE_FOOTER: u64 = 16;

/// Il tetto di memoria della decodifica del footer.
///
/// [`FATTORE_FOOTER`] volte il tetto dei metadati, e mai oltre il budget
/// residuo. È un limite anche
/// con un budget illimitato: il costo dei percorsi delle foglie cresce col
/// quadrato dei byte del footer.
#[must_use]
pub fn budget_del_footer(residuo: u64, limiti: &LimitiLettura) -> u64 {
    limiti
        .metadati_entro(residuo)
        .saturating_mul(FATTORE_FOOTER)
        .min(residuo)
}

/// Le opzioni di lettura di ogni footer: profondità e tetto di memoria.
fn opzioni_di_lettura(budget_footer: u64) -> ArrowReaderOptions {
    ArrowReaderOptions::new()
        .with_max_schema_depth(MAX_PROFONDITA_SCHEMA)
        .with_footer_memory_budget(budget_footer)
}

/// Le stesse opzioni per il solo footer, letto prima della conversione
/// dello schema in Arrow.
fn opzioni_del_footer(budget_footer: u64) -> ParquetMetaDataOptions {
    ParquetMetaDataOptions::new()
        .with_max_schema_depth(MAX_PROFONDITA_SCHEMA)
        .with_footer_memory_budget(budget_footer)
}

/// Il nome di un tipo logico Parquet che la lettura non qualifica, se lo è.
///
/// Elenco chiuso dei qualificati: testo, mappe, liste, enum, decimali,
/// date, ore, istanti, interi, JSON, BSON, UUID, `FLOAT16`, geometrie,
/// geografie e `UNKNOWN` (il tipo «sempre nullo», letto come colonna `Null`:
/// il fork rifiuta un suo valore, `UNKNOWN_WITH_VALUES`, che prima scartava
/// in silenzio). Tutto il resto si rifiuta: `VARIANT` (non qualificato nel fork: i suoi gruppi
/// si leggevano come struct di byte), `FILE` e i tipi che il fork non
/// riconosce (si leggevano come byte). Un tipo nuovo del fork non compila
/// finché non è classificato qui.
const fn tipo_logico_non_qualificato(tipo: &LogicalType) -> Option<&'static str> {
    match tipo {
        LogicalType::String
        | LogicalType::Map
        | LogicalType::List
        | LogicalType::Enum
        | LogicalType::Decimal(_)
        | LogicalType::Date
        | LogicalType::Time(_)
        | LogicalType::Timestamp(_)
        | LogicalType::Integer(_)
        | LogicalType::Json
        | LogicalType::Bson
        | LogicalType::Uuid
        | LogicalType::Float16
        | LogicalType::Geometry(_)
        | LogicalType::Geography(_)
        | LogicalType::Unknown => None,
        LogicalType::Variant(_) => Some("VARIANT"),
        LogicalType::File => Some("FILE"),
        LogicalType::_Unknown { .. } => Some("non riconosciuto"),
    }
}

/// Se l'annotazione di un nodo è della sua forma: su un gruppo solo `LIST`
/// e `MAP` (logici) o `LIST`, `MAP`, `MAP_KEY_VALUE` (convertiti); su una
/// colonna nessuna delle due. L'abbinamento al tipo fisico di una colonna
/// lo verifica già il costruttore dello schema di `parquet`, e quello dei
/// gruppi del fork (`GROUP_WITH_PRIMITIVE_ANNOTATION`).
fn annotazione_della_forma(nodo: &TipoParquet) -> bool {
    let info = nodo.get_basic_info();
    let di_gruppo_logico = matches!(
        info.logical_type_ref(),
        Some(LogicalType::List | LogicalType::Map)
    );
    let di_gruppo_convertito = matches!(
        info.converted_type(),
        ConvertedType::LIST | ConvertedType::MAP | ConvertedType::MAP_KEY_VALUE
    );
    if nodo.is_group() {
        (info.logical_type_ref().is_none() || di_gruppo_logico)
            && (info.converted_type() == ConvertedType::NONE || di_gruppo_convertito)
    } else {
        !di_gruppo_logico && !di_gruppo_convertito
    }
}

/// Ogni nodo dello schema del footer, gruppi compresi, ha un tipo logico
/// qualificato o nessuno ([`tipo_logico_non_qualificato`]), e un'annotazione
/// della sua forma ([`annotazione_della_forma`]): un'annotazione non
/// qualificata o fuori forma è `Unsupported`, prima della conversione in
/// Arrow (un gruppo annotato `UUID` diventava una struct).
fn verifica_tipi_logici(metadati: &ParquetMetaData) -> Result<()> {
    let mut da_vedere: Vec<&TipoParquet> = vec![metadati.file_metadata().schema()];
    while let Some(nodo) = da_vedere.pop() {
        if let Some(nome) = nodo
            .get_basic_info()
            .logical_type_ref()
            .and_then(tipo_logico_non_qualificato)
        {
            return Err(PlenoraError::Unsupported(format!(
                "tipo logico Parquet {nome}: non qualificato in lettura"
            )));
        }
        if !annotazione_della_forma(nodo) {
            return Err(PlenoraError::Unsupported(
                "annotazione Parquet di un tipo su un nodo di un'altra forma (gruppo o colonna)"
                    .to_owned(),
            ));
        }
        if nodo.is_group() {
            da_vedere.extend(nodo.get_fields().iter().map(AsRef::as_ref));
        }
    }
    Ok(())
}

/// I rifiuti dei limiti di decodifica del footer del fork `parquet`
/// (`vendor/parquet-60.0.0-eof`, `patches/parquet-footer-budget.patch`):
/// il prefisso del testo di `ParquetError::General`. Sono testi costanti
/// del fork, senza valori del file; la prova `tests/parquet_footer.rs` li
/// esercita.
const LIMITI_DEL_FOOTER: [&str; 3] = [
    "Parquet schema deeper than ",
    "Parquet schema too costly to convert",
    "Parquet footer metadata exceeds the decoding memory budget",
];

/// I rifiuti espliciti del fork `parquet` (testi fissi, senza valori del
/// file): `Unsupported`. Il testo arriva così com'è da `ParquetError::NYI`, o
/// dentro `ArrowError::ParquetError` quando l'errore nasce leggendo i batch.
fn rifiuto_del_fork(testo: &str) -> Option<PlenoraError> {
    if testo.contains(parquet::basic::ENCODING_NOT_QUALIFIED) {
        return Some(codifica_non_qualificata());
    }
    if testo.contains(parquet::basic::FLBA_AS_DICTIONARY) {
        return Some(PlenoraError::Unsupported(
            "colonna FIXED_LEN_BYTE_ARRAY letta come dizionario Arrow: non supportata".to_owned(),
        ));
    }
    if testo.contains(parquet::basic::PAGE_INDEX_NOT_QUALIFIED)
        || testo.contains(parquet::basic::BLOOM_FILTER_NOT_QUALIFIED)
    {
        return Some(PlenoraError::Unsupported(
            "indici di pagina o bloom filter Parquet: non supportati in lettura".to_owned(),
        ));
    }
    if testo.contains(parquet::basic::SKIP_NOT_QUALIFIED) {
        return Some(PlenoraError::Unsupported(
            "salto Parquet o selezione di righe: non supportato".to_owned(),
        ));
    }
    if testo.contains(parquet::basic::PAGE_TYPE_NOT_QUALIFIED) {
        return Some(PlenoraError::Unsupported(
            "pagina Parquet di un tipo non qualificato (INDEX_PAGE): non supportata".to_owned(),
        ));
    }
    if testo.contains(parquet::basic::BINARY_DICTIONARY_OVER_TEXT) {
        return Some(PlenoraError::Unsupported(
            "dizionario Arrow binario su una colonna di byte annotata come testo: non supportato"
                .to_owned(),
        ));
    }
    if testo.contains(parquet::basic::STRING_WITHOUT_ANNOTATION) {
        return Some(PlenoraError::Unsupported(
            "tipo Arrow testo su una colonna di byte senza annotazione di testo: non supportato"
                .to_owned(),
        ));
    }
    None
}

/// Un errore Arrow della lettura dei batch: i rifiuti del fork restano
/// `Unsupported`, il resto come ogni errore Arrow.
fn da_arrow_lettura(errore: plenora_core::arrow::ArrowError) -> PlenoraError {
    if let plenora_core::arrow::ArrowError::ParquetError(testo) = &errore {
        if let Some(rifiuto) = rifiuto_del_fork(testo) {
            return rifiuto;
        }
    }
    PlenoraError::from(errore)
}

/// Una codifica di valori che la lettura non accetta: `Unsupported`, con un
/// testo fisso (docs/limiti.md, «Codifiche Parquet non qualificate»).
fn codifica_non_qualificata() -> PlenoraError {
    PlenoraError::Unsupported(
        "codifica Parquet non qualificata per la lettura (lette: PLAIN, PLAIN_DICTIONARY, \
         RLE_DICTIONARY; RLE per i booleani e i livelli)"
            .to_owned(),
    )
}

/// Le codifiche che un column chunk dichiara (l'elenco e, se c'è, le
/// statistiche delle pagine) sono fra quelle lette. Il fork `parquet`
/// controlla anche ogni pagina letta davvero: un footer che dichiara una
/// codifica e una pagina che ne usa un'altra si rifiutano entrambi.
///
/// `BIT_PACKED` dichiarata nell'elenco passa: l'elenco non dice se è dei
/// livelli o dei valori, e parquet-mr la dichiara per i livelli assenti di
/// ogni colonna (40 dei 106 file di `parquet-testing` e `arrow-testing`;
/// nessuno ha una pagina letta che la usi). I livelli `BIT_PACKED` si rifiutano pagina per pagina nel fork;
/// `BIT_PACKED` come codifica di valori, nelle statistiche delle pagine o in
/// una pagina, si rifiuta come ogni codifica non qualificata.
#[allow(deprecated)] // BIT_PACKED: deprecata, dichiarata dai livelli assenti.
fn verifica_codifiche(chunk: &parquet::file::metadata::ColumnChunkMetaData) -> Result<()> {
    use parquet::basic::{is_qualified_value_encoding, Encoding};
    let ammessa = |codifica: Encoding| {
        is_qualified_value_encoding(codifica) || codifica == Encoding::BIT_PACKED
    };
    let dichiarate_ok = chunk.encodings().all(ammessa);
    let pagine_ok = chunk.page_encoding_stats().is_none_or(|statistiche| {
        statistiche
            .iter()
            .all(|voce| is_qualified_value_encoding(voce.encoding))
    });
    if dichiarate_ok && pagine_ok {
        Ok(())
    } else {
        Err(codifica_non_qualificata())
    }
}

/// Errore di `parquet` con un codice nostro, mai il testo della dipendenza
/// (che può contenere valori): la stessa regola di `arrow_error_code`.
#[must_use]
pub fn da_parquet(errore: &ParquetError) -> PlenoraError {
    if let ParquetError::NYI(testo) = errore {
        if let Some(rifiuto) = rifiuto_del_fork(testo) {
            return rifiuto;
        }
    }
    if let ParquetError::General(testo) = errore {
        // Lo schema Arrow incorporato contraddice il tipo Parquet (un fuso su
        // un istante locale, un'altra scala di un decimale): come uno schema
        // incorporato non applicabile.
        if testo.contains(parquet::basic::ARROW_HINT_CONTRADICTS) {
            return PlenoraError::Schema(
                "lo schema Arrow incorporato nel file contraddice i tipi Parquet".to_owned(),
            );
        }
        if LIMITI_DEL_FOOTER
            .iter()
            .any(|limite| testo.starts_with(limite))
        {
            return PlenoraError::ResourceLimit(
                "footer Parquet oltre i limiti di decodifica (profondita' dello schema o \
                 memoria)"
                    .to_owned(),
            );
        }
    }
    let codice = match errore {
        ParquetError::General(_) => "general",
        ParquetError::NYI(_) => "not_yet_implemented",
        ParquetError::EOF(_) => "eof",
        ParquetError::ArrowError(_) => "arrow",
        ParquetError::IndexOutOfBound(_, _) => "index_out_of_bound",
        ParquetError::External(_) => "external",
        ParquetError::NeedMoreData(_) | ParquetError::NeedMoreDataRange(_) => "need_more_data",
        _ => "other",
    };
    PlenoraError::DataMapping(format!("parquet error: {codice}"))
}

#[allow(clippy::needless_pass_by_value)] // Per `map_err`, che passa l'errore per valore.
fn da_parquet_valore(errore: ParquetError) -> PlenoraError {
    da_parquet(&errore)
}

/// I codec di tutti i column chunk devono essere fra quelli compilati, le
/// codifiche dichiarate fra quelle lette ([`verifica_codifiche`]), e
/// nessuna colonna è `INT96`: `parquet` la converte in nanosecondi con
/// aritmetica che avvolge, e le date oltre ±292 anni dal 1970 diventano
/// altre date senza errore.
fn verifica_colonne(metadati: &ParquetMetaData) -> Result<()> {
    if metadati
        .file_metadata()
        .schema_descr()
        .columns()
        .iter()
        .any(|colonna| colonna.physical_type() == TipoFisico::INT96)
    {
        return Err(PlenoraError::Unsupported(
            "INT96 (timestamp legacy): conversione non supportata".into(),
        ));
    }
    for gruppo in metadati.row_groups() {
        for chunk in gruppo.columns() {
            let codec = chunk.compression();
            if !matches!(
                codec,
                Compression::UNCOMPRESSED | Compression::SNAPPY | Compression::ZSTD(_)
            ) {
                return Err(PlenoraError::Unsupported(format!(
                    "codec Parquet {codec} non abilitato (abilitati: UNCOMPRESSED, SNAPPY, ZSTD)"
                )));
            }
            verifica_codifiche(chunk)?;
        }
    }
    Ok(())
}

/// Le voci dei metadati chiave-valore hanno un valore (anche vuoto) e
/// chiavi uniche, e non contraddicono i metadati dello schema incorporato:
/// `parquet` scarterebbe in silenzio una voce senza valore, terrebbe
/// l'ultima di due chiavi uguali, e una chiave del file prevale in silenzio
/// su quella dello schema.
fn verifica_chiavi(metadati: &ParquetMetaData, incorporato: Option<&Schema>) -> Result<()> {
    let mut viste: BTreeMap<&str, &str> = BTreeMap::new();
    for voce in metadati
        .file_metadata()
        .key_value_metadata()
        .map_or(&[][..], Vec::as_slice)
    {
        let Some(valore) = voce.value.as_deref() else {
            return Err(PlenoraError::DataMapping(format!(
                "metadati del file con la chiave `{}` senza valore",
                voce.key
            )));
        };
        if viste.insert(voce.key.as_str(), valore).is_some() {
            return Err(PlenoraError::DataMapping(format!(
                "metadati del file con la chiave `{}` ripetuta: documento ambiguo",
                voce.key
            )));
        }
    }
    if let Some(incorporato) = incorporato {
        for (chiave, valore) in incorporato.metadata() {
            if let Some(nel_file) = viste.get(chiave.as_str()) {
                if *nel_file != valore.as_str() {
                    return Err(PlenoraError::DataMapping(format!(
                        "metadato `{chiave}` diverso fra il file e lo schema Arrow incorporato"
                    )));
                }
            }
        }
    }
    Ok(())
}

/// Ogni decimale sta nella precisione dichiarata del suo tipo: `parquet`
/// scrive i decimali con precisione piccola restringendo il valore
/// (`as i32`/`as i64`, byte troncati), e un valore fuori precisione
/// tornerebbe un altro numero senza errore. Arrow non impone la precisione
/// sui valori, quindi si verifica qui, a ogni profondità (figli di liste e
/// strutture, valori dei dizionari).
fn verifica_decimali(nome: &str, array: &ArrayRef) -> Result<()> {
    let valida = match *array.data_type() {
        DataType::Decimal32(precisione, _) => array
            .as_primitive_opt::<Decimal32Type>()
            .map(|a| a.validate_decimal_precision(precisione).is_ok()),
        DataType::Decimal64(precisione, _) => array
            .as_primitive_opt::<Decimal64Type>()
            .map(|a| a.validate_decimal_precision(precisione).is_ok()),
        DataType::Decimal128(precisione, _) => array
            .as_primitive_opt::<Decimal128Type>()
            .map(|a| a.validate_decimal_precision(precisione).is_ok()),
        DataType::Decimal256(precisione, _) => array
            .as_primitive_opt::<Decimal256Type>()
            .map(|a| a.validate_decimal_precision(precisione).is_ok()),
        _ => Some(true),
    };
    match valida {
        Some(true) => {}
        Some(false) => {
            return Err(PlenoraError::DataMapping(format!(
                "colonna `{nome}`: decimale oltre la precisione del suo tipo"
            )))
        }
        None => {
            return Err(PlenoraError::Internal(
                "array decimale con un tipo incoerente".to_owned(),
            ))
        }
    }
    array
        .to_data()
        .child_data()
        .iter()
        .try_for_each(|figlio| verifica_decimali(nome, &make_array(figlio.clone())))
}

/// Ogni intervallo ha componenti non negative: in Parquet un `INTERVAL` è
/// di tre interi senza segno (mesi, giorni, millisecondi), e `parquet`
/// scriveva un valore negativo nei suoi byte in complemento a due, che un
/// lettore della specifica legge come un numero enorme (-3 mesi erano
/// 4294967293) e il fork rifiuta (`INTERVAL_OUT_OF_RANGE`). Anche annidati.
fn verifica_intervalli(nome: &str, array: &ArrayRef) -> Result<()> {
    let negativo = match *array.data_type() {
        DataType::Interval(IntervalUnit::YearMonth) => array
            .as_primitive_opt::<IntervalYearMonthType>()
            .map(|a| a.iter().flatten().any(|mesi| mesi < 0)),
        DataType::Interval(IntervalUnit::DayTime) => {
            array.as_primitive_opt::<IntervalDayTimeType>().map(|a| {
                a.iter()
                    .flatten()
                    .any(|valore| valore.days < 0 || valore.milliseconds < 0)
            })
        }
        _ => Some(false),
    };
    match negativo {
        Some(false) => {}
        Some(true) => {
            return Err(PlenoraError::DataMapping(format!(
                "colonna `{nome}`: intervallo con una componente negativa, che un INTERVAL \
                 Parquet (senza segno) non rappresenta"
            )))
        }
        None => {
            return Err(PlenoraError::Internal(
                "array di intervalli con un tipo incoerente".to_owned(),
            ))
        }
    }
    array
        .to_data()
        .child_data()
        .iter()
        .try_for_each(|figlio| verifica_intervalli(nome, &make_array(figlio.clone())))
}

/// Lo schema Arrow incorporato nei metadati chiave-valore, se c'è.
fn schema_incorporato(metadati: &ParquetMetaData) -> Result<Option<Schema>> {
    let Some(voce) = metadati
        .file_metadata()
        .key_value_metadata()
        .and_then(|voci| voci.iter().find(|voce| voce.key == ARROW_SCHEMA_META_KEY))
    else {
        return Ok(None);
    };
    let illeggibile =
        || PlenoraError::DataMapping("schema Arrow incorporato illeggibile".to_owned());
    let testo = voce.value.as_deref().ok_or_else(illeggibile)?;
    let byte = base64::engine::general_purpose::STANDARD
        .decode(testo)
        .map_err(|_| illeggibile())?;
    // Messaggio IPC con prefisso di continuazione (0xFFFFFFFF + lunghezza)
    // o senza, come in `parquet`.
    let fetta = if byte.len() > 8 && byte[0..4] == [255_u8; 4] {
        &byte[8..]
    } else {
        byte.as_slice()
    };
    let messaggio = plenora_core::arrow::ipc::root_as_message(fetta).map_err(|_| illeggibile())?;
    let intestazione = messaggio.header_as_schema().ok_or_else(illeggibile)?;
    // Come in un file IPC: una voce dei metadati senza chiave o senza
    // valore, o una chiave ripetuta, sparirebbe in silenzio nella
    // conversione (e nello schema che `parquet` applica, decodificato allo
    // stesso modo).
    crate::ipc::verifica_chiavi_uniche(&intestazione)?;
    // `try_fb_to_schema` rifiuta gli schemi che il verificatore flatbuffer
    // accetta ma che non sono Arrow validi; la barriera resta per i panici
    // che rimangono nella conversione.
    let schema = barriera("arrow-ipc", || {
        Ok(plenora_core::arrow::ipc::convert::try_fb_to_schema(
            intestazione,
        )?)
    })?;
    Ok(Some(schema))
}

/// Lo schema che `parquet` applica coincide con quello incorporato, campo
/// per campo.
fn verifica_applicato(applicato: &Schema, incorporato: Option<&Schema>) -> Result<()> {
    if let Some(incorporato) = incorporato {
        if applicato.fields() != incorporato.fields() {
            return Err(PlenoraError::Schema(
                "lo schema Arrow incorporato nel file non e' applicabile ai tipi Parquet: \
                 la lettura cambierebbe i tipi"
                    .to_owned(),
            ));
        }
    }
    Ok(())
}

/// Stima dei byte Arrow della tabella decodificata, dal solo footer.
///
/// È il maggiore fra i byte non compressi dei column chunk e i valori (null
/// compresi) per la larghezza fisica di ogni colonna foglia; per
/// `BYTE_ARRAY`, 4 byte di offset per valore più i byte decodificati che il
/// footer dichiara (`unencoded_byte_array_data_bytes`, scritto da
/// `parquet-rs` e da Arrow C++ recenti). È una previsione, non un limite:
/// senza quella statistica un `BYTE_ARRAY` codificato a dizionario si
/// decodifica in valori ripetuti che nessuno dei due termini vede.
#[must_use]
pub fn stima_decodificata(metadati: &ParquetMetaData) -> u64 {
    let mut non_compressi = 0_u64;
    let mut larghezze = 0_u64;
    for gruppo in metadati.row_groups() {
        // `parquet` riserva per le righe del batch, non per i valori del
        // chunk: un chunk che dichiara meno valori delle righe non abbassa la
        // stima (larghezza FIXED_LEN_BYTE_ARRAY per righe).
        let righe = u64::try_from(gruppo.num_rows()).unwrap_or(0);
        for chunk in gruppo.columns() {
            non_compressi =
                non_compressi.saturating_add(u64::try_from(chunk.uncompressed_size()).unwrap_or(0));
            let descrittore = chunk.column_descr();
            let per_valore = match descrittore.physical_type() {
                TipoFisico::BOOLEAN => 1,
                TipoFisico::INT32 | TipoFisico::FLOAT | TipoFisico::BYTE_ARRAY => 4,
                TipoFisico::INT64 | TipoFisico::DOUBLE => 8,
                TipoFisico::INT96 => 12,
                TipoFisico::FIXED_LEN_BYTE_ARRAY => {
                    u64::try_from(descrittore.type_length()).unwrap_or(0)
                }
            };
            let decodificati = chunk
                .unencoded_byte_array_data_bytes()
                .and_then(|byte| u64::try_from(byte).ok())
                .unwrap_or(0);
            larghezze = larghezze
                .saturating_add(
                    u64::try_from(chunk.num_values())
                        .unwrap_or(0)
                        .max(righe)
                        .saturating_mul(per_valore),
                )
                .saturating_add(decodificati);
        }
    }
    non_compressi.max(larghezze)
}

fn picco_previsto(metadati: &ParquetMetaData) -> u64 {
    stima_decodificata(metadati)
        .saturating_mul(FATTORE_LETTURA)
        .saturating_add(crate::memoria::MARGINE)
}

/// Fattore del picco di decodifica sulla stima dal footer.
pub const FATTORE_LETTURA: u64 = 5;

/// La lunghezza del footer dichiarata in coda (4 byte prima di `PAR1`)
/// entro il tetto dei metadati, prima che `parquet` la legga.
fn verifica_footer(file: &mut File, tetto: u64) -> Result<()> {
    use std::io::{Read, Seek, SeekFrom};
    let mut coda = [0_u8; 8];
    if file.seek(SeekFrom::End(-8)).is_ok() && file.read_exact(&mut coda).is_ok() {
        verifica_coda(coda, tetto)?;
    }
    // Un file più corto di 8 byte lo rifiuta `parquet`.
    Ok(())
}

fn verifica_coda(coda: [u8; 8], tetto: u64) -> Result<()> {
    let [a, b, c, d, ..] = coda;
    let dichiarati = u64::from(u32::from_le_bytes([a, b, c, d]));
    if dichiarati > tetto {
        return Err(oltre_il_limite("footer Parquet (byte)", dichiarati, tetto));
    }
    Ok(())
}

/// Righe dei row group non negative e con la somma del footer.
fn verifica_righe(metadati: &ParquetMetaData) -> Result<usize> {
    let malformate = || PlenoraError::DataMapping("numero di righe non valido".to_owned());
    let somma = metadati
        .row_groups()
        .iter()
        .try_fold(0_i64, |somma, gruppo| {
            (gruppo.num_rows() >= 0)
                .then(|| somma.checked_add(gruppo.num_rows()))
                .flatten()
        })
        .ok_or_else(malformate)?;
    if somma != metadati.file_metadata().num_rows() {
        return Err(PlenoraError::DataMapping(
            "righe dei row group diverse da quelle del footer".to_owned(),
        ));
    }
    usize::try_from(somma).map_err(|_| malformate())
}

/// Legge un file Parquet (o `GeoParquet`) in un solo `RecordBatch`.
///
/// `residuo` è il budget che la tabella può occupare; `limiti` quelli del
/// confine di lettura.
///
/// # Errors
///
/// `Unsupported` per un codec non abilitato; `Schema` per uno schema
/// incorporato non applicabile; `ResourceLimit` se la tabella, il footer, i
/// row group o i metadati non stanno in `residuo` o in `limiti`; quelli di
/// [`geoparquet::applica`]; `DataMapping` per un file malformato (anche
/// quando `parquet` va in panico); `Io`.
pub fn leggi(percorso: &Path, residuo: u64, limiti: &LimitiLettura) -> Result<RecordBatch> {
    let mut file = File::open(percorso)?;
    verifica_footer(&mut file, limiti.metadati_entro(residuo))?;
    leggi_verificato(file, residuo, limiti)
}

/// Legge Parquet da un `ChunkReader`, inclusi File e Bytes, condividendo
/// contratto, budget e conversione con [`leggi`].
///
/// # Errors
/// Gli stessi rifiuti di [`leggi`], senza apertura del file.
pub fn leggi_reader<R: parquet::file::reader::ChunkReader + 'static>(
    file: R,
    residuo: u64,
    limiti: &LimitiLettura,
) -> Result<RecordBatch> {
    use std::io::Read;
    let mut coda = [0_u8; 8];
    let letta = file
        .len()
        .checked_sub(8)
        .and_then(|start| file.get_read(start).ok())
        .is_some_and(|mut tail| tail.read_exact(&mut coda).is_ok());
    if letta {
        verifica_coda(coda, limiti.metadati_entro(residuo))?;
    }
    leggi_verificato(file, residuo, limiti)
}

fn leggi_verificato<R: parquet::file::reader::ChunkReader + 'static>(
    file: R,
    residuo: u64,
    limiti: &LimitiLettura,
) -> Result<RecordBatch> {
    let budget_footer = budget_del_footer(residuo, limiti);
    // Il footer prima, per rifiutare un tipo logico non qualificato prima
    // che la conversione dello schema lo trasformi in un altro tipo.
    let letti = barriera("parquet", || {
        ParquetMetaDataReader::new()
            .with_metadata_options(Some(opzioni_del_footer(budget_footer)))
            .parse_and_finish(&file)
            .map_err(da_parquet_valore)
    })?;
    verifica_tipi_logici(&letti)?;
    verifica_colonne(&letti)?;
    let opzioni = opzioni_di_lettura(budget_footer);
    let costruttore = barriera("parquet", || {
        let arrow =
            ArrowReaderMetadata::try_new(Arc::new(letti), opzioni).map_err(da_parquet_valore)?;
        Ok(ParquetRecordBatchReaderBuilder::new_with_metadata(
            file, arrow,
        ))
    })?;
    let metadati = Arc::clone(costruttore.metadata());
    let gruppi = u64::try_from(metadati.num_row_groups()).unwrap_or(u64::MAX);
    if gruppi > limiti.max_blocchi {
        return Err(oltre_il_limite(
            "row group del file Parquet",
            gruppi,
            limiti.max_blocchi,
        ));
    }
    let righe = verifica_righe(&metadati)?;
    let previsto = picco_previsto(&metadati);
    if previsto > residuo {
        return Err(oltre_il_budget(previsto, residuo));
    }
    let schema: SchemaRef = Arc::clone(costruttore.schema());
    // `parquet` toglie `ARROW:schema` e le voci senza valore dai metadati
    // dello schema: si contano anche i metadati chiave-valore del file.
    let chiavi_valori = metadati
        .file_metadata()
        .key_value_metadata()
        .map_or(&[][..], Vec::as_slice)
        .iter()
        .fold(0_u64, |totale, voce| {
            let valore = voce.value.as_ref().map_or(0, String::len);
            totale.saturating_add(u64::try_from(voce.key.len() + valore).unwrap_or(u64::MAX))
        });
    verifica_metadati_custom(&schema, chiavi_valori, limiti.max_byte_metadati_custom)?;
    let incorporato = schema_incorporato(&metadati)?;
    verifica_chiavi(&metadati, incorporato.as_ref())?;
    verifica_applicato(&schema, incorporato.as_ref())?;
    let lettore = barriera("parquet", || {
        costruttore
            .with_batch_size(righe.max(1))
            .build()
            .map_err(da_parquet_valore)
    })?;
    let blocchi = barriera("parquet", || {
        lettore
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(da_arrow_lettura)
    })?;
    let tabella = match blocchi.len() {
        0 => plenora_core::batch_vuoto(Arc::clone(&schema))
            .map_err(|_| malformato("Parquet", "uno schema senza tabella vuota costruibile"))?,
        1 => blocchi
            .into_iter()
            .next()
            .ok_or_else(|| PlenoraError::Internal("blocco atteso e assente".to_owned()))?,
        _ => {
            // Non accade con un batch grande quanto il file; se accadesse la
            // ricomposizione conta nel budget.
            let stima = byte_vivi(blocchi.iter())?.saturating_add(stima_byte(&blocchi));
            if stima > residuo {
                return Err(oltre_il_budget(stima, residuo));
            }
            barriera("arrow-select", || Ok(concat_batches(&schema, &blocchi)?))?
        }
    };
    if tabella.num_rows() != righe {
        return Err(PlenoraError::DataMapping(
            "righe lette diverse da quelle del footer".to_owned(),
        ));
    }
    // Il lettore rende i campi senza i metadati di schema: si rimettono,
    // dopo aver verificato che i campi siano quelli del footer.
    if tabella.schema().fields() != schema.fields() {
        return Err(PlenoraError::Internal(
            "campi letti diversi da quelli del footer".to_owned(),
        ));
    }
    let tabella = tabella.with_schema(Arc::clone(&schema))?;
    let vivi = byte_vivi(std::iter::once(&tabella))?;
    if vivi > residuo {
        return Err(oltre_il_budget(vivi, residuo));
    }
    match schema.metadata().get(GEO_METADATA_KEY).cloned() {
        Some(geo) => geoparquet::applica(&tabella, &geo),
        None => Ok(tabella),
    }
}

fn proprieta(compressione: CompressioneParquet, geo: Option<String>) -> Result<WriterProperties> {
    let codec = match compressione {
        CompressioneParquet::Nessuna => Compression::UNCOMPRESSED,
        CompressioneParquet::Snappy => Compression::SNAPPY,
        CompressioneParquet::Zstd => {
            Compression::ZSTD(ZstdLevel::try_new(3).map_err(da_parquet_valore)?)
        }
    };
    Ok(WriterProperties::builder()
        .set_created_by(DEFAULT_CREATED_BY.to_owned())
        .set_writer_version(WriterVersion::PARQUET_1_0)
        .set_compression(codec)
        .set_max_row_group_row_count(Some(RIGHE_PER_ROW_GROUP))
        .set_statistics_enabled(EnabledStatistics::Page)
        .set_bloom_filter_enabled(false)
        .set_key_value_metadata(
            geo.map(|testo| vec![KeyValue::new(GEO_METADATA_KEY.to_owned(), testo)]),
        )
        .build())
}

/// La tabella che si scriverà davvero (per `GeoParquet`, con lo schema
/// preparato) e le proprietà.
fn da_scrivere(
    tabella: &RecordBatch,
    compressione: CompressioneParquet,
) -> Result<(RecordBatch, WriterProperties)> {
    if tabella.num_columns() == 0 {
        return Err(PlenoraError::Unsupported(
            "Parquet non rappresenta una tabella senza colonne (il numero di righe andrebbe \
             perso): usare Arrow IPC"
                .to_owned(),
        ));
    }
    for (campo, colonna) in tabella.schema().fields().iter().zip(tabella.columns()) {
        verifica_decimali(campo.name(), colonna)?;
        verifica_intervalli(campo.name(), colonna)?;
    }
    match geoparquet::prepara(tabella)? {
        Some(preparata) => {
            let proprieta = proprieta(compressione, Some(preparata.geo))?;
            Ok((preparata.tabella, proprieta))
        }
        None => Ok((tabella.clone(), proprieta(compressione, None)?)),
    }
}

/// Scrive la tabella come Parquet (`GeoParquet` se ha colonne geometriche) e
/// rende lo schema Arrow scritto, da verificare con [`verifica_schema`].
///
/// # Errors
///
/// `Unsupported` per una tabella senza colonne; quelli di
/// [`geoparquet::prepara`]; `DataMapping` e `Io` dalla codifica.
pub fn scrivi(
    tabella: &RecordBatch,
    uscita: impl Write + Send,
    compressione: CompressioneParquet,
) -> Result<SchemaRef> {
    plenora_core::valida_arrow::batch(tabella)?;
    if tabella
        .schema()
        .fields()
        .iter()
        .any(|campo| dizionario_di_binari_fissi(campo.data_type()))
    {
        return Err(PlenoraError::Unsupported(
            "dizionario di FixedSizeBinary non scrivibile in Parquet: parquet-rs ne scrive \
             il dizionario con i prefissi di lunghezza, fuori dalla specifica, e la lettura \
             lo rifiuta"
                .to_owned(),
        ));
    }
    let (tabella, proprieta) = da_scrivere(tabella, compressione)?;
    let schema = tabella.schema();
    let mut scrittore = ArrowWriter::try_new(uscita, Arc::clone(&schema), Some(proprieta))
        .map_err(da_parquet_valore)?;
    scrittore.write(&tabella).map_err(da_parquet_valore)?;
    scrittore.close().map_err(da_parquet_valore)?;
    Ok(schema)
}

/// Un dizionario con valori `FixedSizeBinary`, a qualunque profondità.
/// `ArrowWriter` lo scrive in una colonna `FIXED_LEN_BYTE_ARRAY` con il
/// dizionario nella forma dei byte array variabili (prefisso di lunghezza),
/// che la lettura rifiuta (docs/file.md, «Confine di lettura»): un file che
/// questo crate non saprebbe rileggere non si scrive.
fn dizionario_di_binari_fissi(tipo: &DataType) -> bool {
    match tipo {
        DataType::Dictionary(_, valori) => {
            matches!(valori.as_ref(), DataType::FixedSizeBinary(_))
                || dizionario_di_binari_fissi(valori)
        }
        DataType::List(campo)
        | DataType::LargeList(campo)
        | DataType::ListView(campo)
        | DataType::LargeListView(campo)
        | DataType::FixedSizeList(campo, _)
        | DataType::Map(campo, _) => dizionario_di_binari_fissi(campo.data_type()),
        DataType::Struct(campi) => campi
            .iter()
            .any(|campo| dizionario_di_binari_fissi(campo.data_type())),
        _ => false,
    }
}

/// Rilegge il footer di un file appena scritto: lo schema incorporato deve
/// essere quello scritto e `parquet` deve applicarlo senza cambiarlo.
///
/// # Errors
///
/// `Schema` se lo schema incorporato manca, è diverso da `scritto` o non si
/// applica; `DataMapping`, `Io` dalla lettura del footer.
pub fn verifica_schema(percorso: &Path, scritto: &Schema) -> Result<()> {
    // Il file l'ha appena scritto questo crate: gli stessi limiti di una
    // lettura con il budget pieno.
    let opzioni = opzioni_di_lettura(budget_del_footer(u64::MAX, &LimitiLettura::default()));
    let costruttore =
        ParquetRecordBatchReaderBuilder::try_new_with_options(File::open(percorso)?, opzioni)
            .map_err(da_parquet_valore)?;
    let incorporato = schema_incorporato(costruttore.metadata())?.ok_or_else(|| {
        PlenoraError::Schema("schema Arrow incorporato assente nel file scritto".to_owned())
    })?;
    if incorporato.fields() != scritto.fields() || incorporato.metadata() != scritto.metadata() {
        return Err(PlenoraError::Schema(
            "schema Arrow incorporato diverso da quello scritto".to_owned(),
        ));
    }
    verifica_applicato(costruttore.schema(), Some(&incorporato))
}

/// Transitorio previsto della scrittura Parquet.
///
/// Vale [`FATTORE_SCRITTURA`] volte i byte Arrow del row group più grande (il row group in corso si tiene
/// codificato in memoria, con i livelli e i dizionari delle colonne), più
/// [`MARGINE_SCRITTURA`] per i buffer fissi di pagina e dei codec (docs/file.md,
/// «File», per le misure).
#[must_use]
///
/// Precondizione Arrow: dati gia' validati con `plenora_core::valida_arrow`.
/// Limite: `docs/limiti.md#helper-arrow-con-precondizione`; gli ingressi
/// operativi validano i dati prima di chiamare questo helper.
pub fn transitorio_scrittura(tabella: &RecordBatch) -> u64 {
    crate::memoria::fetta_massima(tabella, RIGHE_PER_ROW_GROUP)
        .saturating_mul(FATTORE_SCRITTURA)
        .saturating_add(MARGINE_SCRITTURA)
}

/// Fattore del transitorio di scrittura sul row group.
pub const FATTORE_SCRITTURA: u64 = 4;

/// Parte fissa del transitorio di scrittura.
pub const MARGINE_SCRITTURA: u64 = 8 * 1024 * 1024;
