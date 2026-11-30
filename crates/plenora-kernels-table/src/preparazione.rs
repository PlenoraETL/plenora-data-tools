//! Dispatch delle operazioni tabellari: la config tipizzata una volta in
//! validazione, il kernel chiamato con quella in esecuzione.
//!
//! Il dispatch usa gli id canonici del catalogo, senza alias.

use crate::{
    aggregation, analysis, cleansing, columns, dates, expressions, filtering, formula, fuzzy,
    governance, joins, quality, reshape, security, setops, strings, utility, EffettiKernel, Limits,
};
use plenora_core::arrow::array::RecordBatch;
use plenora_core::arrow::schema::Schema;
use plenora_core::{PlenoraError, Result};
use serde::de::DeserializeOwned;
use serde_json::Value;

// Config, identificatore e parser hanno una sola dichiarazione.
macro_rules! configurazioni {
    ($($variante:ident($tipo:ty) => $id:literal),+ $(,)?) => {
        /// Config tipizzata condivisa fra analisi del contratto ed esecuzione.
        #[derive(Debug)]
        pub enum PassoPreparato {
            $($variante(Box<$tipo>)),+
        }

        impl PassoPreparato {
            /// Identificatore canonico della configurazione tipizzata.
            #[must_use]
            pub const fn operazione(&self) -> &'static str {
                match self { $(Self::$variante(_) => $id),+ }
            }

            /// Deserializza la configurazione del passo una volta sola.
            ///
            /// # Errors
            /// `InvalidPlan` per configurazioni non valide; `Unsupported`
            /// per operazioni senza dispatch tabellare.
            #[allow(clippy::too_many_lines)]
            pub fn prepara(op: &str, config: &Value) -> Result<Self> {
                match op {
                    $($id => Ok(Self::$variante(Box::new(decodifica(config)?)))),+,
                    altra => Err(PlenoraError::Unsupported(format!(
                        "{altra}: operazione senza dispatch nel runner"
                    ))),
                }
            }
        }
    };
}

configurazioni! {
    DropColumns(columns::DropColumns) => "table.drop_columns",
    Rename(columns::Rename) => "table.rename",
    ReorderColumns(columns::ReorderColumns) => "table.reorder_columns",
    SelectColumns(columns::SelectColumns) => "table.select_columns",
    AlignSchema(columns::AlignSchema) => "table.align_schema",
    ConcatColumns(columns::ConcatColumns) => "table.concat_columns",
    SplitColumn(columns::SplitColumn) => "table.split_column",
    StringPad(strings::StringPad) => "table.string_pad",
    StringLength(strings::StringLength) => "table.string_length",
    TextNormalize(strings::TextNormalize) => "table.text_normalize",
    FillNa(cleansing::FillNa) => "table.fill_na",
    Replace(cleansing::Replace) => "table.replace",
    TypeCast(cleansing::TypeCast) => "table.type_cast",
    Filter(filtering::Filter) => "table.filter",
    Conditional(filtering::Conditional) => "table.conditional",
    StringExtract(strings::StringExtract) => "table.string_extract",
    DateExtract(utility::DateExtract) => "table.date_extract",
    UuidGenerator(utility::UuidGenerator) => "table.uuid_generator",
    Limit(utility::Limit) => "table.limit",
    Lookup(analysis::Lookup) => "table.lookup",
    FlattenJson(analysis::FlattenJson) => "table.flatten_json",
    MaskData(security::MaskData) => "table.mask_data",
    Md5Hash(security::Md5Hash) => "table.md5_hash",
    AddRowNumber(utility::AddRowNumber) => "table.add_row_number",
    Bin(analysis::Bin) => "table.bin",
    Sample(analysis::Sample) => "table.sample",
    Statistics(analysis::Statistics) => "table.statistics",
    Sort(aggregation::Sort) => "table.sort",
    TopN(aggregation::TopN) => "table.top_n",
    Distinct(aggregation::Distinct) => "table.distinct",
    DedupAdvanced(aggregation::DedupAdvanced) => "table.dedup_advanced",
    Aggregate(aggregation::Aggregate) => "table.aggregate",
    WindowFunction(aggregation::WindowFunction) => "table.window_function",
    RollingWindow(aggregation::RollingWindow) => "table.rolling_window",
    Melt(reshape::Melt) => "table.melt",
    Pivot(reshape::Pivot) => "table.pivot",
    Transpose(reshape::Transpose) => "table.transpose",
    Formula(formula::Formula) => "table.formula",
    Expression(expressions::ExpressionTransform) => "table.expression",
    AssertCardinality(governance::AssertCardinality) => "table.assert_cardinality",
    AssertMetadata(governance::AssertMetadata) => "table.assert_metadata",
    AssertSchema(quality::AssertSchema) => "table.assert_schema",
    AssertNotNull(quality::AssertNotNull) => "table.assert_not_null",
    AssertUnique(quality::AssertUnique) => "table.assert_unique",
    AssertRange(quality::AssertRange) => "table.assert_range",
    AssertRegex(quality::AssertRegex) => "table.assert_regex",
    Coalesce(quality::Coalesce) => "table.coalesce",
    DateFormat(dates::DateFormat) => "table.date_format",
    DateAdd(dates::DateAdd) => "table.date_add",
    DateDiff(dates::DateDiff) => "table.date_diff",
    TimezoneConvert(dates::TimezoneConvert) => "table.timezone_convert",
    Sha256Hash(security::Sha256Hash) => "table.sha256_hash",
    StableFingerprint(security::StableFingerprint) => "table.stable_fingerprint",
    HmacSha256(security::HmacSha256) => "table.hmac_sha256",
    ValidateRules(governance::ValidateRules) => "table.validate_rules",
    Explode(reshape::Explode) => "table.explode",
    Unnest(reshape::Unnest) => "table.unnest",
    Join(joins::Join) => "table.join",
    Concat(joins::Concat) => "table.concat",
    ConcatByName(joins::ConcatByName) => "table.concat_by_name",
    CrossJoin(joins::CrossJoin) => "table.cross_join",
    TableDiff(reshape::TableDiff) => "table.table_diff",
    SemiJoin(joins::MembershipJoin) => "table.semi_join",
    AntiJoin(joins::MembershipJoin) => "table.anti_join",
    AsOfJoin(joins::AsOfJoin) => "table.asof_join",
    FuzzyJoin(fuzzy::FuzzyJoin) => "table.fuzzy_join",
    UnionDistinct(setops::SetOperation) => "table.union_distinct",
    Intersect(setops::SetOperation) => "table.intersect",
    Except(setops::SetOperation) => "table.except",
    AssertForeignKey(governance::ForeignKey) => "table.assert_foreign_key",
    Reconcile(governance::Reconcile) => "table.reconcile",
}

fn decodifica<T: DeserializeOwned>(config: &Value) -> Result<T> {
    // Un rifiuto della config e' un errore di piano, mai un default.
    // Senza il testo di serde, che cita i valori scritti.
    T::deserialize(config).map_err(|errore| {
        PlenoraError::InvalidPlan(format!(
            "config non valida: {}",
            plenora_core::json::descrivi_errore_config(&errore)
        ))
    })
}

impl PassoPreparato {
    /// Espansione fissata dalla config e dallo schema del primo ingresso:
    /// righe d'uscita = righe d'ingresso per questo fattore, esattamente
    /// (le colonne valore di `melt`). Non e' un'espansione dei dati: il
    /// fattore di espansione non la misura (una `melt` di 365 colonne
    /// giornaliere e' 365 volte l'ingresso per costruzione), e il runner
    /// verifica invece che l'uscita abbia esattamente quelle righe.
    #[must_use]
    pub fn moltiplicatore_dichiarato(&self, primo_ingresso: &Schema) -> Option<u64> {
        match self {
            Self::Melt(config) => u64::try_from(config.numero_colonne_valore(primo_ingresso)).ok(),
            _ => None,
        }
    }

    /// Come [`Self::esegui_unario`], con gli effetti che l'uscita non mostra
    /// (le righe con una divisione per zero di `formula` ed `expression`);
    /// per le altre operazioni sono zero.
    ///
    /// # Errors
    ///
    /// Come [`Self::esegui_unario`].
    pub fn esegui_unario_con_effetti(
        &self,
        batch: &RecordBatch,
        limits: &Limits,
    ) -> Result<(RecordBatch, EffettiKernel)> {
        plenora_core::valida_arrow::batch(batch)?;
        match self {
            Self::Formula(config) => formula::formula_con_effetti(batch, config, limits),
            Self::Expression(config) => expressions::expression_con_effetti(batch, config, limits),
            _ => self
                .esegui_unario(batch, limits)
                .map(|uscita| (uscita, EffettiKernel::default())),
        }
    }

    /// Esegue un passo unario con la config già tipizzata.
    ///
    /// # Errors
    ///
    /// Gli errori del kernel; `Internal` se il passo non è unario (la
    /// validazione lo esclude).
    #[allow(clippy::too_many_lines)] // Un braccio per operazione, in un solo match verificabile.
    pub fn esegui_unario(&self, batch: &RecordBatch, limits: &Limits) -> Result<RecordBatch> {
        plenora_core::valida_arrow::batch(batch)?;
        match self {
            Self::DropColumns(config) => columns::drop_columns(batch, config),
            Self::Rename(config) => columns::rename(batch, config),
            Self::ReorderColumns(config) => columns::reorder_columns(batch, config),
            Self::SelectColumns(config) => columns::select_columns(batch, config),
            Self::AlignSchema(config) => columns::align_schema(batch, config),
            Self::ConcatColumns(config) => columns::concat_columns(batch, config, limits),
            Self::SplitColumn(config) => columns::split_column(batch, config, limits),
            Self::StringPad(config) => strings::string_pad(batch, config, limits),
            Self::StringLength(config) => strings::string_length(batch, config),
            Self::TextNormalize(config) => strings::text_normalize(batch, config, limits),
            Self::FillNa(config) => cleansing::fill_na(batch, config),
            Self::Replace(config) => cleansing::replace_con_limiti(batch, config, limits),
            Self::TypeCast(config) => cleansing::type_cast(batch, config),
            Self::Filter(config) => filtering::filter(batch, config),
            Self::Conditional(config) => filtering::conditional(batch, config),
            Self::StringExtract(config) => strings::string_extract(batch, config, limits),
            Self::DateExtract(config) => utility::date_extract(batch, config),
            Self::UuidGenerator(config) => utility::uuid_generator(batch, config),
            Self::Limit(config) => utility::limit(batch, config),
            Self::Lookup(config) => analysis::lookup(batch, config),
            Self::FlattenJson(config) => analysis::flatten_json(batch, config, limits),
            Self::MaskData(config) => security::mask_data_con_limiti(batch, config, limits),
            Self::Md5Hash(config) => security::md5_hash(batch, config),
            Self::AddRowNumber(config) => utility::add_row_number(batch, config),
            Self::Bin(config) => analysis::bin_con_limiti(batch, config, limits),
            Self::Sample(config) => analysis::sample(batch, config),
            Self::Statistics(config) => analysis::statistics(batch, config),
            Self::Sort(config) => aggregation::sort(batch, config),
            Self::TopN(config) => aggregation::top_n(batch, config),
            Self::Distinct(config) => aggregation::distinct(batch, config),
            Self::DedupAdvanced(config) => aggregation::dedup_advanced(batch, config),
            Self::Aggregate(config) => aggregation::aggregate_con_limiti(batch, config, limits),
            Self::WindowFunction(config) => aggregation::window_function(batch, config),
            Self::RollingWindow(config) => aggregation::rolling_window(batch, config),
            Self::Melt(config) => reshape::melt(batch, config, limits),
            Self::Pivot(config) => reshape::pivot(batch, config, limits),
            Self::Transpose(config) => reshape::transpose(batch, config, limits),
            Self::Formula(config) => {
                formula::formula_con_effetti(batch, config, limits).map(|(uscita, _)| uscita)
            }
            Self::Expression(config) => {
                expressions::expression_con_effetti(batch, config, limits).map(|(uscita, _)| uscita)
            }
            Self::AssertCardinality(config) => governance::assert_cardinality(batch, config),
            Self::AssertMetadata(config) => governance::assert_metadata(batch, config),
            Self::AssertSchema(config) => quality::assert_schema(batch, config),
            Self::AssertNotNull(config) => quality::assert_not_null(batch, config),
            Self::AssertUnique(config) => quality::assert_unique(batch, config),
            Self::AssertRange(config) => quality::assert_range(batch, config),
            Self::AssertRegex(config) => quality::assert_regex(batch, config),
            Self::Coalesce(config) => quality::coalesce(batch, config),
            Self::DateFormat(config) => dates::date_format(batch, config),
            Self::DateAdd(config) => dates::date_add(batch, config),
            Self::DateDiff(config) => dates::date_diff(batch, config),
            Self::TimezoneConvert(config) => dates::timezone_convert(batch, config),
            Self::Sha256Hash(config) => security::sha256_hash(batch, config),
            Self::StableFingerprint(config) => security::stable_fingerprint(batch, config),
            Self::HmacSha256(config) => security::hmac_sha256(batch, config),
            Self::ValidateRules(config) => governance::validate_rules(batch, config),
            Self::Explode(config) => reshape::explode(batch, config, limits),
            Self::Unnest(config) => reshape::unnest(batch, config, limits),
            Self::Join(_)
            | Self::Concat(_)
            | Self::ConcatByName(_)
            | Self::CrossJoin(_)
            | Self::TableDiff(_)
            | Self::SemiJoin(_)
            | Self::AntiJoin(_)
            | Self::AsOfJoin(_)
            | Self::FuzzyJoin(_)
            | Self::UnionDistinct(_)
            | Self::Intersect(_)
            | Self::Except(_)
            | Self::AssertForeignKey(_)
            | Self::Reconcile(_) => Err(PlenoraError::Internal(
                "passo binario sul percorso unario".to_owned(),
            )),
        }
    }

    /// Esegue un passo a due input (left, right) con la config già tipizzata.
    ///
    /// # Errors
    ///
    /// Gli errori del kernel; `Internal` se il passo non è binario (la
    /// validazione lo esclude).
    pub fn esegui_binario(
        &self,
        left: &RecordBatch,
        right: &RecordBatch,
        limits: &Limits,
    ) -> Result<RecordBatch> {
        plenora_core::valida_arrow::batch(left)?;
        plenora_core::valida_arrow::batch(right)?;
        match self {
            Self::Join(config) => joins::join(left, right, config, limits),
            Self::Concat(config) => joins::concat(left, right, config, limits),
            Self::ConcatByName(config) => joins::concat_by_name(&[left, right], config, limits),
            Self::CrossJoin(config) => joins::cross_join(left, right, config, limits),
            Self::TableDiff(config) => reshape::table_diff(left, right, config, limits),
            Self::SemiJoin(config) => joins::semi_join(left, right, config),
            Self::AntiJoin(config) => joins::anti_join(left, right, config),
            Self::AsOfJoin(config) => joins::asof_join(left, right, config, limits),
            Self::FuzzyJoin(config) => fuzzy::fuzzy_join(left, right, config, limits),
            Self::UnionDistinct(config) => setops::union_distinct(left, right, config, limits),
            Self::Intersect(config) => setops::intersect(left, right, config),
            Self::Except(config) => setops::except(left, right, config),
            Self::AssertForeignKey(config) => {
                governance::assert_foreign_key(left, right, config, limits)
            }
            Self::Reconcile(config) => governance::reconcile(left, right, config, limits),
            _ => Err(PlenoraError::Internal(
                "passo unario sul percorso binario".to_owned(),
            )),
        }
    }
}
