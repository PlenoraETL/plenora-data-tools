use std::cmp::Ordering;

use chrono::{Datelike, NaiveDate, TimeDelta};
use serde_json::Value;

use super::interpreter::evaluate;
use super::scalar::{compare, literal, Scalar};
use super::{Expression, Function};
use crate::column_index;
use plenora_core::arrow::array::{Array, Date32Array, RecordBatch};
use plenora_core::arrow::schema::{DataType, TimeUnit};
use plenora_core::{PlenoraError, Result};

// ---------------------------------------------------------------------------
// date_trunc / in: nodi speciali valutati in `evaluate` (non in `function`)
// perche' richiedono accesso all'AST degli argomenti: `date_trunc` legge la
// colonna temporalmente tipizzata (Date32/Timestamp di ogni unita') in modo
// nativo e `in`
// accetta una lista di letterali (non uno scalare).
// ---------------------------------------------------------------------------

/// Unita' di troncamento di `date_trunc`: set chiuso, validato staticamente
/// in `validate`/`analyze` (l'unita' deve essere un letterale stringa).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TruncUnit {
    Year,
    Month,
    Day,
    Hour,
    Minute,
    Second,
}

/// Rifiuto di un'unita' di `date_trunc` fuori elenco: dice le unita'
/// ammesse, non quella scritta (un testo del piano, che non entra nei
/// messaggi).
pub const MESSAGGIO_UNITA_TRUNC_NON_VALIDA: &str =
    "date_trunc: unita' non valida; ammesse: year, month, day, hour, minute, second";

fn trunc_unit(value: &str) -> Result<TruncUnit> {
    match value {
        "year" => Ok(TruncUnit::Year),
        "month" => Ok(TruncUnit::Month),
        "day" => Ok(TruncUnit::Day),
        "hour" => Ok(TruncUnit::Hour),
        "minute" => Ok(TruncUnit::Minute),
        "second" => Ok(TruncUnit::Second),
        _ => Err(PlenoraError::InvalidPlan(
            MESSAGGIO_UNITA_TRUNC_NON_VALIDA.into(),
        )),
    }
}

/// L'unita' di `date_trunc` deve essere un letterale stringa del set chiuso:
/// cosi' la validazione a secco rifiuta unita' sconosciute senza dati.
pub fn literal_unit(expression: &Expression) -> Result<TruncUnit> {
    match expression {
        Expression::Literal {
            value: Value::String(unit),
        } => trunc_unit(unit),
        _ => Err(PlenoraError::InvalidPlan(
            "date_trunc: unit deve essere un letterale stringa".into(),
        )),
    }
}

fn date32_epoch() -> Result<NaiveDate> {
    NaiveDate::from_ymd_opt(1970, 1, 1)
        .ok_or_else(|| PlenoraError::Internal("epoca Date32 valida".into()))
}

/// Unita' sub-day non ammesse su Date32 (una data non ha componente oraria).
pub fn check_date32_unit(unit: TruncUnit) -> Result<()> {
    if matches!(
        unit,
        TruncUnit::Hour | TruncUnit::Minute | TruncUnit::Second
    ) {
        return Err(PlenoraError::InvalidPlan(
            "date_trunc: unita' sub-day non ammessa su Date32".into(),
        ));
    }
    Ok(())
}

/// Troncamento Date32 (giorni dall'epoca) a year/month/day.
pub fn trunc_date32_days(days: i32, unit: TruncUnit) -> Result<i32> {
    check_date32_unit(unit)?;
    // Somma controllata: Date32 arriva a milioni di anni, oltre l'intervallo
    // di chrono, e `+` andrebbe in panico.
    let date = date32_epoch()?
        .checked_add_signed(TimeDelta::days(i64::from(days)))
        .ok_or_else(|| PlenoraError::Schema("date_trunc: data fuori range".into()))?;
    let truncated = match unit {
        TruncUnit::Year => NaiveDate::from_ymd_opt(date.year(), 1, 1),
        TruncUnit::Month => NaiveDate::from_ymd_opt(date.year(), date.month(), 1),
        TruncUnit::Day => Some(date),
        TruncUnit::Hour | TruncUnit::Minute | TruncUnit::Second => {
            return Err(PlenoraError::Internal(
                "unita' sub-day gia' rifiutata da check_date32_unit".into(),
            ));
        }
    }
    .ok_or_else(|| PlenoraError::Schema("date_trunc: data fuori range".into()))?;
    i32::try_from((truncated - date32_epoch()?).num_days())
        .map_err(|_| PlenoraError::Schema("date_trunc: data fuori range Date32".into()))
}

/// Troncamento Timestamp(ms) naive UTC: year/month via calendario, unita'
/// day e inferiori per aritmetica sui millisecondi (`rem_euclid` copre i
/// timestamp pre-1970).
pub fn trunc_timestamp_ms_value(ms: i64, unit: TruncUnit) -> Result<i64> {
    // Sottrazione controllata: vicino a `i64::MIN` il troncamento verso il
    // basso esce dalla gamma (`i64::MIN - 192`), e con i controlli di
    // overflow attivi sarebbe un panico, senza un valore sbagliato.
    let tronca = |passo: i64| {
        ms.checked_sub(ms.rem_euclid(passo))
            .ok_or_else(|| PlenoraError::Schema("date_trunc: timestamp fuori range".into()))
    };
    Ok(match unit {
        TruncUnit::Second => tronca(1_000)?,
        TruncUnit::Minute => tronca(60_000)?,
        TruncUnit::Hour => tronca(3_600_000)?,
        TruncUnit::Day => tronca(86_400_000)?,
        TruncUnit::Year | TruncUnit::Month => {
            let datetime = chrono::DateTime::from_timestamp_millis(ms)
                .ok_or_else(|| PlenoraError::Schema("date_trunc: timestamp fuori range".into()))?;
            let date = datetime.date_naive();
            let first = match unit {
                TruncUnit::Year => NaiveDate::from_ymd_opt(date.year(), 1, 1),
                _ => NaiveDate::from_ymd_opt(date.year(), date.month(), 1),
            }
            .ok_or_else(|| PlenoraError::Schema("date_trunc: data fuori range".into()))?;
            first
                .and_hms_opt(0, 0, 0)
                .ok_or_else(|| PlenoraError::Schema("date_trunc: orario non valido".into()))?
                .and_utc()
                .timestamp_millis()
        }
    })
}

/// Il valore nativo di un `Timestamp` nell'unita' `unita`, in millisecondi
/// **per difetto** (verso meno infinito), il dominio di
/// [`trunc_timestamp_ms_value`].
///
/// Esatto per `date_trunc`: l'unita' piu' fine e' il secondo, e il
/// troncamento per difetto composto e' il troncamento per difetto
/// (`floor(floor(x / 1000) / 1000) = floor(x / 10^6)`), quindi troncare i
/// millisecondi per difetto da' lo stesso istante che troncare il valore
/// nativo. Per i secondi la moltiplicazione e' controllata: un valore oltre
/// la gamma dei millisecondi e' un errore, non un valore saturato.
///
/// # Errors
///
/// `Schema` se il valore in secondi non ha un equivalente in millisecondi.
pub fn millisecondi_per_difetto(valore: i64, unita: TimeUnit) -> Result<i64> {
    match unita {
        TimeUnit::Second => valore
            .checked_mul(1_000)
            .ok_or_else(|| PlenoraError::Schema("date_trunc: timestamp fuori range".into())),
        TimeUnit::Millisecond => Ok(valore),
        TimeUnit::Microsecond => Ok(valore.div_euclid(1_000)),
        TimeUnit::Nanosecond => Ok(valore.div_euclid(1_000_000)),
    }
}

/// Valutazione di `date_trunc(unit, value)`: null propagato (tri-state), il
/// valore e' letto nativamente da `eval_temporal`.
///
/// Precondizione Arrow: dati gia' validati con `plenora_core::valida_arrow`.
/// Limite: `docs/limiti.md#helper-arrow-con-precondizione`; gli ingressi
/// operativi validano i dati prima di chiamare questo helper.
pub fn date_trunc_generic(args: &[Expression], batch: &RecordBatch, row: usize) -> Result<Scalar> {
    if args.len() != 2 {
        return Err(PlenoraError::InvalidPlan(
            "date_trunc richiede 2 argomenti".into(),
        ));
    }
    let unit = literal_unit(&args[0])?;
    match eval_temporal(&args[1], batch, row)? {
        Scalar::Null => Ok(Scalar::Null),
        Scalar::Date32(days) => Ok(Scalar::Date32(trunc_date32_days(days, unit)?)),
        Scalar::TimestampMs(ms) => Ok(Scalar::TimestampMs(trunc_timestamp_ms_value(ms, unit)?)),
        _ => Err(PlenoraError::Internal(
            "eval_temporal produce solo valori temporali".into(),
        )),
    }
}

/// Sorgente temporale di `date_trunc`.
///
/// Colonna Date32 o Timestamp di ogni unita' letta nativamente (in
/// millisecondi per difetto, [`millisecondi_per_difetto`]), `date_trunc`
/// annidato, letterale null. Nessun parsing implicito di stringhe; timestamp
/// timezone-aware rifiutati (la semantica tz del troncamento non e'
/// definibile in modo sicuro, quindi l'output Timestamp e' sempre senza
/// timezone, in millisecondi).
///
/// Precondizione Arrow: dati gia' validati con `plenora_core::valida_arrow`.
/// Limite: `docs/limiti.md#helper-arrow-con-precondizione`; gli ingressi
/// operativi validano i dati prima di chiamare questo helper.
pub fn eval_temporal(expression: &Expression, batch: &RecordBatch, row: usize) -> Result<Scalar> {
    match expression {
        Expression::Column { name } => {
            let index = column_index(batch, name)?;
            let array = batch.column(index);
            match array.data_type() {
                DataType::Date32 => {
                    let values = array
                        .as_any()
                        .downcast_ref::<Date32Array>()
                        .ok_or_else(|| PlenoraError::Schema("array Date32 incoerente".into()))?;
                    Ok(if values.is_null(row) {
                        Scalar::Null
                    } else {
                        Scalar::Date32(values.value(row))
                    })
                }
                DataType::Timestamp(unita, timezone) => {
                    if timezone.is_some() {
                        return Err(PlenoraError::Schema(
                            "date_trunc: timestamp timezone-aware non supportato".into(),
                        ));
                    }
                    let values = crate::interi_temporali::InteriTemporali::new(array.as_ref())
                        .ok_or_else(|| PlenoraError::Schema("array Timestamp incoerente".into()))?;
                    Ok(match values.valore(row) {
                        None => Scalar::Null,
                        Some(valore) => {
                            Scalar::TimestampMs(millisecondi_per_difetto(valore, *unita)?)
                        }
                    })
                }
                other => Err(PlenoraError::Schema(format!(
                    "date_trunc richiede una colonna Date32 o Timestamp, trovato {}",
                    plenora_core::tipo_arrow::descrivi_tipo(other)
                ))),
            }
        }
        Expression::Function {
            name: Function::DateTrunc,
            args,
        } => date_trunc_generic(args, batch, row),
        Expression::Literal { value: Value::Null } => Ok(Scalar::Null),
        _ => Err(PlenoraError::InvalidPlan(
            "date_trunc: il valore deve essere una colonna temporale".into(),
        )),
    }
}

/// Valutazione di `in(value, [letterali])`.
///
/// Null propagato; confronti con la stessa semantica dei `BinaryOperator`
/// (tipi incompatibili -> errore, elementi null mai uguali). Lista vuota
/// ammessa: sempre `false`.
///
/// Precondizione Arrow: dati gia' validati con `plenora_core::valida_arrow`.
/// Limite: `docs/limiti.md#helper-arrow-con-precondizione`; gli ingressi
/// operativi validano i dati prima di chiamare questo helper.
pub fn in_generic(
    args: &[Expression],
    batch: &RecordBatch,
    row: usize,
    ctx: &super::Contesto<'_>,
) -> Result<Scalar> {
    if args.len() != 2 {
        return Err(PlenoraError::InvalidPlan("in richiede 2 argomenti".into()));
    }
    let Expression::Literal {
        value: Value::Array(items),
    } = &args[1]
    else {
        return Err(PlenoraError::InvalidPlan(
            "in richiede una lista di letterali come secondo argomento".into(),
        ));
    };
    let value = evaluate(&args[0], batch, row, ctx)?;
    if value == Scalar::Null {
        return Ok(Scalar::Null);
    }
    for item in items {
        plenora_core::avanzamento::checkpoint(1)?;
        if compare(value.clone(), literal(item)?)? == Some(Ordering::Equal) {
            return Ok(Scalar::Boolean(true));
        }
    }
    Ok(Scalar::Boolean(false))
}
