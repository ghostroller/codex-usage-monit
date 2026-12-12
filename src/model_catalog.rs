use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::time::UtcTimestamp;

pub(crate) const MODEL_CATALOG_VERSION: u32 = 1;
pub(crate) const BUNDLED_ESTIMATOR_REVISION: u32 = 11;
pub(crate) const BUNDLED_API_PRICING_CATALOG_REVISION: u32 = 8;
pub(crate) const BUNDLED_API_PRICING_RATES_AS_OF: &str = "2026-12-12";
pub(crate) const BUNDLED_API_PRICING_SOURCE_URL: &str =
    "https://developers.openai.com/api/docs/pricing";

const MODEL_CATALOG_FILE: &str = "model-catalog.json";
const MAX_CATALOG_BYTES: u64 = 1_048_576;
const MAX_MODELS: usize = 256;
const MAX_ALIASES_PER_MODEL: usize = 64;
const MAX_MODEL_NAME_BYTES: usize = 128;
const MAX_METADATA_BYTES: usize = 2_048;
const CREDIT_UNITS_PER_CREDIT: u128 = 8;
const MICRO_USD_PER_USD: u128 = 1_000_000;
// A configured rate can participate in up to four API components, or three
// credit components whose Longx multipliers total 5.5x. Reserving six full
// u64 token components guarantees that every per-call multiplication and
// component sum remains representable in u128 without relying on saturation.
const MAX_CONFIGURED_RATE_UNITS: u128 = u128::MAX / (u64::MAX as u128) / 6;
const CATALOG_FINGERPRINT_DOMAIN: &[u8] = b"codex-usage-monit/model-catalog/v1\0";
pub(crate) const MODEL_CATALOG_FINGERPRINT_PREFIX: &str = "model-catalog-sha256-v1-";

static ACTIVE_CATALOG: OnceLock<CatalogState> = OnceLock::new();

#[derive(Clone, Copy)]
pub(crate) enum PricingTier {
    Standard,
    Fast,
    Ultrafast,
}

impl PricingTier {
    pub(crate) fn from_recorded(value: Option<&str>) -> Option<Self> {
        let value = value?.trim();
        if value.eq_ignore_ascii_case("default") || value.eq_ignore_ascii_case("standard") {
            Some(Self::Standard)
        } else if value.eq_ignore_ascii_case("fast") || value.eq_ignore_ascii_case("priority") {
            Some(Self::Fast)
        } else if value.eq_ignore_ascii_case("ultrafast") {
            Some(Self::Ultrafast)
        } else {
            None
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CreditTokenRates {
    pub(crate) input: u128,
    pub(crate) cached_input: u128,
    pub(crate) output: u128,
}

impl CreditTokenRates {
    const fn new(input: u128, cached_input: u128, output: u128) -> Self {
        Self {
            input,
            cached_input,
            output,
        }
    }

    pub(crate) fn long_context(self) -> Self {
        Self {
            input: self.input.saturating_mul(2),
            cached_input: self.cached_input.saturating_mul(2),
            output: self.output.saturating_mul(3) / 2,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CreditModelRates {
    pub(crate) standard: CreditTokenRates,
    pub(crate) fast: Option<CreditTokenRates>,
    pub(crate) ultrafast: Option<CreditTokenRates>,
    pub(crate) long_context_pricing: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ApiTokenRates {
    pub(crate) input: u128,
    pub(crate) cached_input: u128,
    pub(crate) cache_write: Option<u128>,
    pub(crate) output: u128,
}

impl ApiTokenRates {
    const fn new(input: u128, cached_input: u128, cache_write: Option<u128>, output: u128) -> Self {
        Self {
            input,
            cached_input,
            cache_write,
            output,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ApiLongContextRates {
    Published(ApiTokenRates),
    Flat,
    Unavailable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ApiTierRates {
    pub(crate) short: ApiTokenRates,
    pub(crate) long: ApiLongContextRates,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ApiModelRates {
    standard: ApiTierRates,
    fast: Option<ApiTierRates>,
    ultrafast: Option<ApiUltrafastRates>,
}

impl ApiModelRates {
    pub(crate) fn rates_for(
        &self,
        tier: PricingTier,
        observed_at: UtcTimestamp,
    ) -> Option<&ApiTierRates> {
        match tier {
            PricingTier::Standard => Some(&self.standard),
            PricingTier::Fast => self.fast.as_ref(),
            PricingTier::Ultrafast => {
                let ultrafast = self.ultrafast.as_ref()?;
                Some(
                    ultrafast
                        .promotion
                        .as_ref()
                        .filter(|promotion| observed_at < promotion.ends_at)
                        .map_or(&ultrafast.rates, |promotion| &promotion.rates),
                )
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ApiUltrafastRates {
    rates: ApiTierRates,
    promotion: Option<ApiTierPromotion>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ApiTierPromotion {
    ends_at: UtcTimestamp,
    rates: ApiTierRates,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ModelEntry {
    credit: Option<CreditModelRates>,
    api: Option<ApiModelRates>,
}

#[derive(Debug)]
struct ModelCatalog {
    estimator_revision: u32,
    api_pricing_catalog_revision: u32,
    rates_as_of: String,
    source_url: String,
    long_context_input_threshold: u64,
    credit_fallback_model: String,
    models: BTreeMap<String, ModelEntry>,
}

#[derive(Debug)]
struct CatalogState {
    catalog: ModelCatalog,
    fingerprint: String,
    configured_path: Option<PathBuf>,
    external: bool,
    error: Option<(io::ErrorKind, String)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CatalogStatus {
    pub(crate) configured_path: Option<PathBuf>,
    pub(crate) external: bool,
    pub(crate) estimator_revision: u32,
    pub(crate) api_pricing_catalog_revision: u32,
    pub(crate) fingerprint: String,
}

pub(crate) fn initialize(path_override: Option<PathBuf>) -> io::Result<CatalogStatus> {
    let state = ACTIVE_CATALOG.get_or_init(|| {
        if cfg!(test) {
            let catalog = bundled_catalog();
            CatalogState {
                fingerprint: catalog_fingerprint(&catalog),
                catalog,
                configured_path: path_override,
                external: false,
                error: None,
            }
        } else {
            discover_catalog(path_override)
        }
    });
    if let Some((kind, message)) = &state.error {
        return Err(io::Error::new(*kind, message.clone()));
    }
    Ok(CatalogStatus {
        configured_path: state.configured_path.clone(),
        external: state.external,
        estimator_revision: state.catalog.estimator_revision,
        api_pricing_catalog_revision: state.catalog.api_pricing_catalog_revision,
        fingerprint: state.fingerprint.clone(),
    })
}

pub(crate) fn credit_rates(model: Option<&str>, tier: PricingTier) -> Option<CreditTokenRates> {
    let rates = lookup(model)?.credit?;
    match tier {
        PricingTier::Standard => Some(rates.standard),
        PricingTier::Fast => rates.fast,
        PricingTier::Ultrafast => rates.ultrafast,
    }
}

pub(crate) fn fallback_credit_rates(tier: PricingTier) -> CreditTokenRates {
    let catalog = active_catalog();
    let rates = catalog
        .models
        .get(&catalog.credit_fallback_model)
        .and_then(|entry| entry.credit)
        .expect("validated model catalog credit fallback is available");
    if matches!(tier, PricingTier::Fast) {
        rates
            .fast
            .expect("validated model catalog fast credit fallback is available")
    } else {
        rates.standard
    }
}

pub(crate) fn model_supports_credit_long_context(model: Option<&str>) -> bool {
    lookup(model)
        .and_then(|entry| entry.credit)
        .is_some_and(|rates| rates.long_context_pricing)
}

pub(crate) fn api_model_rates(model: Option<&str>) -> Option<&'static ApiModelRates> {
    lookup(model)?.api.as_ref()
}

pub(crate) fn long_context_input_threshold() -> u64 {
    active_catalog().long_context_input_threshold
}

pub(crate) fn estimator_revision() -> u32 {
    active_catalog().estimator_revision
}

pub(crate) fn api_pricing_catalog_revision() -> u32 {
    active_catalog().api_pricing_catalog_revision
}

pub(crate) fn api_pricing_rates_as_of() -> &'static str {
    active_catalog().rates_as_of.as_str()
}

pub(crate) fn api_pricing_source_url() -> &'static str {
    active_catalog().source_url.as_str()
}

pub(crate) fn model_catalog_fingerprint() -> &'static str {
    active_state().fingerprint.as_str()
}

fn lookup(model: Option<&str>) -> Option<&'static ModelEntry> {
    let normalized = normalize_model_name(model?);
    if normalized.is_empty() {
        return None;
    }
    active_catalog().models.get(&normalized)
}

fn active_catalog() -> &'static ModelCatalog {
    &active_state().catalog
}

fn active_state() -> &'static CatalogState {
    ACTIVE_CATALOG.get_or_init(|| {
        if cfg!(test) {
            let catalog = bundled_catalog();
            CatalogState {
                fingerprint: catalog_fingerprint(&catalog),
                catalog,
                configured_path: None,
                external: false,
                error: None,
            }
        } else {
            discover_catalog(None)
        }
    })
}

fn discover_catalog(path_override: Option<PathBuf>) -> CatalogState {
    let configured_path = configured_catalog_path(path_override);
    let Some(path) = configured_path.clone() else {
        let catalog = bundled_catalog();
        return CatalogState {
            fingerprint: catalog_fingerprint(&catalog),
            catalog,
            configured_path: None,
            external: false,
            error: None,
        };
    };

    match load_catalog(&path) {
        Ok(Some(catalog)) => {
            let fingerprint = catalog_fingerprint(&catalog);
            CatalogState {
                catalog,
                fingerprint,
                configured_path: Some(path),
                external: true,
                error: None,
            }
        }
        Ok(None) => {
            let catalog = bundled_catalog();
            CatalogState {
                fingerprint: catalog_fingerprint(&catalog),
                catalog,
                configured_path: Some(path),
                external: false,
                error: None,
            }
        }
        Err(error) => {
            let catalog = bundled_catalog();
            CatalogState {
                fingerprint: catalog_fingerprint(&catalog),
                catalog,
                configured_path: Some(path.clone()),
                external: false,
                error: Some((
                    error.kind(),
                    format!("unable to load model catalog {}: {error}", path.display()),
                )),
            }
        }
    }
}

pub(crate) fn configured_catalog_path(path_override: Option<PathBuf>) -> Option<PathBuf> {
    if path_override.is_some() {
        return path_override;
    }
    crate::open_config::default_open_config_path()
        .and_then(|path| path.parent().map(|parent| parent.join(MODEL_CATALOG_FILE)))
}

pub(crate) fn catalog_path_beside(config_file: &Path) -> Option<PathBuf> {
    config_file
        .parent()
        .map(|parent| parent.join(MODEL_CATALOG_FILE))
}

fn load_catalog(path: &Path) -> io::Result<Option<ModelCatalog>> {
    // Distinguish a genuinely absent path from an existing dangling link.
    // The opened-handle checks below remain authoritative if the entry is
    // replaced between this probe and `open`.
    match fs::symlink_metadata(path) {
        // Windows rejects an attempt to open a directory through OpenOptions
        // before we can inspect the opened handle. Reject known non-files at
        // the metadata probe as well, while retaining the handle checks below
        // as the authority against replacement races.
        Ok(metadata)
            if metadata_is_link_or_reparse(&metadata) || !metadata.file_type().is_file() =>
        {
            return Err(invalid_config(
                "model catalog path must be a regular non-link file",
            ));
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    }

    let mut options = OpenOptions::new();
    options.read(true);
    add_nofollow_flags(&mut options);
    let mut file = match options.open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(map_nofollow_error(error)),
    };
    let metadata = file.metadata()?;
    if metadata_is_link_or_reparse(&metadata) || !metadata.file_type().is_file() {
        return Err(invalid_config(
            "model catalog path must be a regular non-link file",
        ));
    }
    if metadata.len() > MAX_CATALOG_BYTES {
        return Err(invalid_config(format!(
            "model catalog exceeds the {MAX_CATALOG_BYTES}-byte limit"
        )));
    }
    let capacity = usize::try_from(metadata.len().min(MAX_CATALOG_BYTES)).unwrap_or(0);
    let mut contents = Vec::with_capacity(capacity);
    Read::by_ref(&mut file)
        .take(MAX_CATALOG_BYTES.saturating_add(1))
        .read_to_end(&mut contents)?;
    if u64::try_from(contents.len()).unwrap_or(u64::MAX) > MAX_CATALOG_BYTES {
        return Err(invalid_config(format!(
            "model catalog exceeds the {MAX_CATALOG_BYTES}-byte limit"
        )));
    }
    parse_catalog(&contents).map(Some)
}

fn add_nofollow_flags(options: &mut OpenOptions) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;

        // O_NOFOLLOW closes the final-component link race. O_NONBLOCK keeps a
        // FIFO or device swapped into place from blocking before fstat rejects
        // the opened handle as non-regular.
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;

        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
}

fn map_nofollow_error(error: io::Error) -> io::Error {
    #[cfg(unix)]
    if error.raw_os_error() == Some(libc::ELOOP) {
        return invalid_config("model catalog path must not be a symbolic link");
    }
    error
}

#[cfg(unix)]
fn metadata_is_link_or_reparse(metadata: &fs::Metadata) -> bool {
    metadata.file_type().is_symlink()
}

#[cfg(windows)]
fn metadata_is_link_or_reparse(metadata: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;

    metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

#[cfg(not(any(unix, windows)))]
fn metadata_is_link_or_reparse(metadata: &fs::Metadata) -> bool {
    metadata.file_type().is_symlink()
}

fn parse_catalog(contents: &[u8]) -> io::Result<ModelCatalog> {
    let config: CatalogConfig = serde_json::from_slice(contents)
        .map_err(|error| invalid_config(format!("invalid model catalog JSON: {error}")))?;
    ModelCatalog::from_config(config)
}

impl ModelCatalog {
    fn from_config(config: CatalogConfig) -> io::Result<Self> {
        if config.version != MODEL_CATALOG_VERSION {
            return Err(invalid_config(format!(
                "unsupported model catalog version {}; expected {}",
                config.version, MODEL_CATALOG_VERSION
            )));
        }
        if config.estimator_revision <= BUNDLED_ESTIMATOR_REVISION {
            return Err(invalid_config(format!(
                "estimatorRevision must be greater than the bundled revision {BUNDLED_ESTIMATOR_REVISION}"
            )));
        }
        if config.api_pricing_catalog_revision <= BUNDLED_API_PRICING_CATALOG_REVISION {
            return Err(invalid_config(format!(
                "apiPricingCatalogRevision must be greater than the bundled revision {BUNDLED_API_PRICING_CATALOG_REVISION}"
            )));
        }
        validate_metadata("ratesAsOf", &config.rates_as_of)?;
        validate_metadata("sourceUrl", &config.source_url)?;
        if config.long_context_input_threshold == 0 {
            return Err(invalid_config(
                "longContextInputThreshold must be greater than zero",
            ));
        }
        validate_model_name("creditFallbackModel", &config.credit_fallback_model)?;
        if config.models.is_empty() || config.models.len() > MAX_MODELS {
            return Err(invalid_config(format!(
                "models must contain between 1 and {MAX_MODELS} entries"
            )));
        }

        let mut catalog = Self {
            estimator_revision: config.estimator_revision,
            api_pricing_catalog_revision: config.api_pricing_catalog_revision,
            rates_as_of: config.rates_as_of,
            source_url: config.source_url,
            long_context_input_threshold: config.long_context_input_threshold,
            credit_fallback_model: normalize_model_name(&config.credit_fallback_model),
            models: BTreeMap::new(),
        };
        for model in config.models {
            catalog.insert_configured(model)?;
        }
        let fallback = catalog
            .models
            .get(&catalog.credit_fallback_model)
            .and_then(|entry| entry.credit)
            .ok_or_else(|| {
                invalid_config("creditFallbackModel must reference a model with credit rates")
            })?;
        if fallback.fast.is_none() {
            return Err(invalid_config(
                "creditFallbackModel must define both Standard and Fast credit rates",
            ));
        }
        Ok(catalog)
    }

    fn insert_configured(&mut self, model: ModelConfig) -> io::Result<()> {
        validate_model_name("model id", &model.id)?;
        if model.aliases.len() > MAX_ALIASES_PER_MODEL {
            return Err(invalid_config(format!(
                "model {} has more than {MAX_ALIASES_PER_MODEL} aliases",
                model.id
            )));
        }
        if model.credit.is_none() && model.api.is_none() {
            return Err(invalid_config(format!(
                "model {} must define credit, api, or both",
                model.id
            )));
        }

        let entry = ModelEntry {
            credit: model
                .credit
                .map(CreditModelRates::from_config)
                .transpose()?,
            api: model.api.map(ApiModelRates::from_config).transpose()?,
        };
        self.insert_name(&model.id, entry)?;
        for alias in model.aliases {
            validate_model_name("model alias", &alias)?;
            self.insert_name(&alias, entry)?;
        }
        Ok(())
    }

    fn insert_name(&mut self, name: &str, entry: ModelEntry) -> io::Result<()> {
        let normalized = normalize_model_name(name);
        if self.models.insert(normalized.clone(), entry).is_some() {
            return Err(invalid_config(format!(
                "duplicate model id or alias {normalized:?}"
            )));
        }
        Ok(())
    }

    fn insert_builtin(&mut self, names: &[&str], entry: ModelEntry) {
        for name in names {
            let previous = self.models.insert(normalize_model_name(name), entry);
            debug_assert!(previous.is_none(), "duplicate bundled model name {name}");
        }
    }
}

impl CreditModelRates {
    fn from_config(config: CreditModelConfig) -> io::Result<Self> {
        let rates = Self {
            standard: CreditTokenRates::from_config(config.standard, "credit.standard")?,
            fast: config
                .fast
                .map(|rates| CreditTokenRates::from_config(rates, "credit.fast"))
                .transpose()?,
            ultrafast: config
                .ultrafast
                .map(|rates| CreditTokenRates::from_config(rates, "credit.ultrafast"))
                .transpose()?,
            long_context_pricing: config.long_context_pricing,
        };
        if rates.long_context_pricing
            && [Some(rates.standard), rates.fast, rates.ultrafast]
                .into_iter()
                .flatten()
                .any(|tier| !tier.output.is_multiple_of(2))
        {
            return Err(invalid_config(
                "credit long-context output rates must support an exact 1.5x multiplier",
            ));
        }
        Ok(rates)
    }
}

impl CreditTokenRates {
    fn from_config(config: CreditTokenRatesConfig, field: &str) -> io::Result<Self> {
        let rates = Self {
            input: parse_scaled_decimal(
                &config.input,
                CREDIT_UNITS_PER_CREDIT,
                &format!("{field}.input"),
            )?,
            cached_input: parse_scaled_decimal(
                &config.cached_input,
                CREDIT_UNITS_PER_CREDIT,
                &format!("{field}.cachedInput"),
            )?,
            output: parse_scaled_decimal(
                &config.output,
                CREDIT_UNITS_PER_CREDIT,
                &format!("{field}.output"),
            )?,
        };
        validate_required_rates(field, rates.input, rates.cached_input, rates.output)?;
        validate_rate_bounds(
            field,
            &[
                ("input", rates.input),
                ("cachedInput", rates.cached_input),
                ("output", rates.output),
            ],
        )?;
        Ok(rates)
    }
}

impl ApiModelRates {
    fn from_config(config: ApiModelConfig) -> io::Result<Self> {
        Ok(Self {
            standard: ApiTierRates::from_config(config.standard, "api.standard")?,
            fast: config
                .fast
                .map(|rates| ApiTierRates::from_config(rates, "api.fast"))
                .transpose()?,
            ultrafast: config
                .ultrafast
                .map(ApiUltrafastRates::from_config)
                .transpose()?,
        })
    }
}

impl ApiUltrafastRates {
    fn from_config(config: ApiUltrafastConfig) -> io::Result<Self> {
        let rates = ApiTierRates::from_config(config.rates, "api.ultrafast.rates")?;
        let promotion = if let Some(promotion) = config.promotion {
            Some(ApiTierPromotion {
                ends_at: promotion.ends_at,
                rates: ApiTierRates::from_config(promotion.rates, "api.ultrafast.promotion.rates")?,
            })
        } else {
            None
        };
        Ok(Self { rates, promotion })
    }
}

impl ApiTierRates {
    fn from_config(config: ApiTierConfig, field: &str) -> io::Result<Self> {
        let short = ApiTokenRates::from_config(config.short, &format!("{field}.short"))?;
        let long = match config.long {
            ApiLongContextConfig::Published { rates } => ApiLongContextRates::Published(
                ApiTokenRates::from_config(rates, &format!("{field}.long.rates"))?,
            ),
            ApiLongContextConfig::Flat => ApiLongContextRates::Flat,
            ApiLongContextConfig::Unavailable => ApiLongContextRates::Unavailable,
        };
        Ok(Self { short, long })
    }
}

impl ApiTokenRates {
    fn from_config(config: ApiTokenRatesConfig, field: &str) -> io::Result<Self> {
        let rates = Self {
            input: parse_scaled_decimal(
                &config.input,
                MICRO_USD_PER_USD,
                &format!("{field}.input"),
            )?,
            cached_input: parse_scaled_decimal(
                &config.cached_input,
                MICRO_USD_PER_USD,
                &format!("{field}.cachedInput"),
            )?,
            cache_write: config
                .cache_write
                .as_ref()
                .map(|value| {
                    parse_scaled_decimal(value, MICRO_USD_PER_USD, &format!("{field}.cacheWrite"))
                })
                .transpose()?,
            output: parse_scaled_decimal(
                &config.output,
                MICRO_USD_PER_USD,
                &format!("{field}.output"),
            )?,
        };
        validate_required_rates(field, rates.input, rates.cached_input, rates.output)?;
        validate_rate_bounds(
            field,
            &[
                ("input", rates.input),
                ("cachedInput", rates.cached_input),
                ("cacheWrite", rates.cache_write.unwrap_or_default()),
                ("output", rates.output),
            ],
        )?;
        Ok(rates)
    }
}

fn validate_required_rates(
    field: &str,
    input: u128,
    _cached_input: u128,
    output: u128,
) -> io::Result<()> {
    if input == 0 || output == 0 {
        Err(invalid_config(format!(
            "{field} input and output rates must be greater than zero"
        )))
    } else {
        Ok(())
    }
}

fn validate_rate_bounds(field: &str, rates: &[(&str, u128)]) -> io::Result<()> {
    if let Some((component, _)) = rates
        .iter()
        .find(|(_, rate)| *rate > MAX_CONFIGURED_RATE_UNITS)
    {
        return Err(invalid_config(format!(
            "{field}.{component} exceeds the maximum safe configured rate"
        )));
    }
    Ok(())
}

fn parse_scaled_decimal(value: &DecimalValue, scale: u128, field: &str) -> io::Result<u128> {
    let raw = value.to_plain_string();
    let raw = raw.trim();
    if raw.is_empty() || raw.starts_with('-') || raw.starts_with('+') {
        return Err(invalid_config(format!(
            "{field} must be a non-negative plain decimal"
        )));
    }
    let mut pieces = raw.split('.');
    let whole = pieces.next().unwrap_or_default();
    let fraction = pieces.next();
    if pieces.next().is_some()
        || whole.is_empty()
        || !whole.bytes().all(|byte| byte.is_ascii_digit())
        || fraction
            .is_some_and(|part| part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit()))
    {
        return Err(invalid_config(format!(
            "{field} must be a non-negative plain decimal"
        )));
    }
    let whole = whole
        .parse::<u128>()
        .map_err(|_| invalid_config(format!("{field} is too large")))?;
    let (fraction, denominator) = if let Some(fraction) = fraction {
        let denominator = 10_u128
            .checked_pow(u32::try_from(fraction.len()).unwrap_or(u32::MAX))
            .ok_or_else(|| invalid_config(format!("{field} has too many decimal places")))?;
        let fraction = fraction
            .parse::<u128>()
            .map_err(|_| invalid_config(format!("{field} is too large")))?;
        (fraction, denominator)
    } else {
        (0, 1)
    };
    let numerator = whole
        .checked_mul(denominator)
        .and_then(|value| value.checked_add(fraction))
        .and_then(|value| value.checked_mul(scale))
        .ok_or_else(|| invalid_config(format!("{field} is too large")))?;
    if numerator % denominator != 0 {
        return Err(invalid_config(format!(
            "{field} cannot be represented exactly at the supported precision"
        )));
    }
    Ok(numerator / denominator)
}

fn validate_model_name(field: &str, value: &str) -> io::Result<()> {
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_MODEL_NAME_BYTES {
        return Err(invalid_config(format!(
            "{field} must contain 1 to {MAX_MODEL_NAME_BYTES} bytes"
        )));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(invalid_config(format!(
            "{field} must not contain control characters"
        )));
    }
    Ok(())
}

fn validate_metadata(field: &str, value: &str) -> io::Result<()> {
    if value.trim().is_empty() || value.len() > MAX_METADATA_BYTES {
        Err(invalid_config(format!(
            "{field} must contain 1 to {MAX_METADATA_BYTES} bytes"
        )))
    } else if value.chars().any(char::is_control) {
        Err(invalid_config(format!(
            "{field} must not contain control characters"
        )))
    } else {
        Ok(())
    }
}

fn normalize_model_name(value: &str) -> String {
    value.trim().to_ascii_lowercase()
}

fn catalog_fingerprint(catalog: &ModelCatalog) -> String {
    let mut digest = Sha256::new();
    digest.update(CATALOG_FINGERPRINT_DOMAIN);
    fingerprint_u32(&mut digest, b"catalog-version", MODEL_CATALOG_VERSION);
    fingerprint_u32(
        &mut digest,
        b"estimator-revision",
        catalog.estimator_revision,
    );
    fingerprint_u32(
        &mut digest,
        b"api-pricing-catalog-revision",
        catalog.api_pricing_catalog_revision,
    );
    fingerprint_bytes(&mut digest, b"rates-as-of", catalog.rates_as_of.as_bytes());
    fingerprint_bytes(&mut digest, b"source-url", catalog.source_url.as_bytes());
    fingerprint_u64(
        &mut digest,
        b"long-context-input-threshold",
        catalog.long_context_input_threshold,
    );
    fingerprint_bytes(
        &mut digest,
        b"credit-fallback-model",
        catalog.credit_fallback_model.as_bytes(),
    );
    fingerprint_u64(
        &mut digest,
        b"model-name-count",
        u64::try_from(catalog.models.len()).expect("bounded catalog length fits in u64"),
    );
    for (name, entry) in &catalog.models {
        fingerprint_bytes(&mut digest, b"model-name", name.as_bytes());
        fingerprint_credit_model(&mut digest, entry.credit);
        fingerprint_api_model(&mut digest, entry.api.as_ref());
    }
    format!("{MODEL_CATALOG_FINGERPRINT_PREFIX}{:x}", digest.finalize())
}

fn fingerprint_credit_model(digest: &mut Sha256, rates: Option<CreditModelRates>) {
    fingerprint_bool(digest, b"credit-present", rates.is_some());
    let Some(rates) = rates else {
        return;
    };
    fingerprint_credit_rates(digest, b"credit-standard", rates.standard);
    fingerprint_bool(digest, b"credit-fast-present", rates.fast.is_some());
    if let Some(fast) = rates.fast {
        fingerprint_credit_rates(digest, b"credit-fast", fast);
    }
    fingerprint_bool(
        digest,
        b"credit-long-context-pricing",
        rates.long_context_pricing,
    );
    // Even an absent Ultrafast rate has new semantics: explicit Ultrafast
    // observations now use the partial fallback instead of Standard pricing.
    fingerprint_bool(
        digest,
        b"credit-ultrafast-present",
        rates.ultrafast.is_some(),
    );
    if let Some(ultrafast) = rates.ultrafast {
        fingerprint_credit_rates(digest, b"credit-ultrafast", ultrafast);
    }
}

fn fingerprint_credit_rates(digest: &mut Sha256, label: &[u8], rates: CreditTokenRates) {
    fingerprint_bytes(digest, label, &[]);
    fingerprint_u128(digest, b"credit-input", rates.input);
    fingerprint_u128(digest, b"credit-cached-input", rates.cached_input);
    fingerprint_u128(digest, b"credit-output", rates.output);
}

fn fingerprint_api_model(digest: &mut Sha256, rates: Option<&ApiModelRates>) {
    fingerprint_bool(digest, b"api-present", rates.is_some());
    let Some(rates) = rates else {
        return;
    };
    fingerprint_api_tier(digest, b"api-standard", rates.standard);
    fingerprint_bool(digest, b"api-fast-present", rates.fast.is_some());
    if let Some(fast) = rates.fast {
        fingerprint_api_tier(digest, b"api-fast", fast);
    }
    fingerprint_bool(digest, b"api-ultrafast-present", rates.ultrafast.is_some());
    if let Some(ultrafast) = &rates.ultrafast {
        fingerprint_api_tier(digest, b"api-ultrafast", ultrafast.rates);
        fingerprint_bool(
            digest,
            b"api-ultrafast-promotion-present",
            ultrafast.promotion.is_some(),
        );
        if let Some(promotion) = &ultrafast.promotion {
            fingerprint_bytes(
                digest,
                b"api-ultrafast-promotion-end-seconds",
                &promotion.ends_at.timestamp().to_be_bytes(),
            );
            fingerprint_u32(
                digest,
                b"api-ultrafast-promotion-end-nanoseconds",
                promotion.ends_at.timestamp_subsec_nanos(),
            );
            fingerprint_api_tier(digest, b"api-ultrafast-promotion", promotion.rates);
        }
    }
}

fn fingerprint_api_tier(digest: &mut Sha256, label: &[u8], rates: ApiTierRates) {
    fingerprint_bytes(digest, label, &[]);
    fingerprint_api_rates(digest, b"api-short", rates.short);
    match rates.long {
        ApiLongContextRates::Published(long) => {
            fingerprint_bytes(digest, b"api-long-mode", b"published");
            fingerprint_api_rates(digest, b"api-long", long);
        }
        ApiLongContextRates::Flat => fingerprint_bytes(digest, b"api-long-mode", b"flat"),
        ApiLongContextRates::Unavailable => {
            fingerprint_bytes(digest, b"api-long-mode", b"unavailable");
        }
    }
}

fn fingerprint_api_rates(digest: &mut Sha256, label: &[u8], rates: ApiTokenRates) {
    fingerprint_bytes(digest, label, &[]);
    fingerprint_u128(digest, b"api-input", rates.input);
    fingerprint_u128(digest, b"api-cached-input", rates.cached_input);
    fingerprint_bool(
        digest,
        b"api-cache-write-present",
        rates.cache_write.is_some(),
    );
    if let Some(cache_write) = rates.cache_write {
        fingerprint_u128(digest, b"api-cache-write", cache_write);
    }
    fingerprint_u128(digest, b"api-output", rates.output);
}

fn fingerprint_bool(digest: &mut Sha256, label: &[u8], value: bool) {
    fingerprint_bytes(digest, label, &[u8::from(value)]);
}

fn fingerprint_u32(digest: &mut Sha256, label: &[u8], value: u32) {
    fingerprint_bytes(digest, label, &value.to_be_bytes());
}

fn fingerprint_u64(digest: &mut Sha256, label: &[u8], value: u64) {
    fingerprint_bytes(digest, label, &value.to_be_bytes());
}

fn fingerprint_u128(digest: &mut Sha256, label: &[u8], value: u128) {
    fingerprint_bytes(digest, label, &value.to_be_bytes());
}

fn fingerprint_bytes(digest: &mut Sha256, label: &[u8], value: &[u8]) {
    digest.update(
        u64::try_from(label.len())
            .expect("fingerprint labels fit in u64")
            .to_be_bytes(),
    );
    digest.update(label);
    digest.update(
        u64::try_from(value.len())
            .expect("bounded catalog fields fit in u64")
            .to_be_bytes(),
    );
    digest.update(value);
}

fn invalid_config(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CatalogConfig {
    version: u32,
    estimator_revision: u32,
    api_pricing_catalog_revision: u32,
    rates_as_of: String,
    source_url: String,
    long_context_input_threshold: u64,
    credit_fallback_model: String,
    models: Vec<ModelConfig>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ModelConfig {
    id: String,
    #[serde(default)]
    aliases: Vec<String>,
    #[serde(default)]
    credit: Option<CreditModelConfig>,
    #[serde(default)]
    api: Option<ApiModelConfig>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CreditModelConfig {
    standard: CreditTokenRatesConfig,
    #[serde(default)]
    fast: Option<CreditTokenRatesConfig>,
    #[serde(default)]
    ultrafast: Option<CreditTokenRatesConfig>,
    #[serde(default)]
    long_context_pricing: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CreditTokenRatesConfig {
    input: DecimalValue,
    cached_input: DecimalValue,
    output: DecimalValue,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ApiModelConfig {
    standard: ApiTierConfig,
    #[serde(default)]
    fast: Option<ApiTierConfig>,
    #[serde(default)]
    ultrafast: Option<ApiUltrafastConfig>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ApiUltrafastConfig {
    rates: ApiTierConfig,
    #[serde(default)]
    promotion: Option<ApiTierPromotionConfig>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ApiTierPromotionConfig {
    ends_at: UtcTimestamp,
    rates: ApiTierConfig,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ApiTierConfig {
    short: ApiTokenRatesConfig,
    long: ApiLongContextConfig,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "mode", rename_all = "camelCase", deny_unknown_fields)]
enum ApiLongContextConfig {
    Published { rates: ApiTokenRatesConfig },
    Flat,
    Unavailable,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ApiTokenRatesConfig {
    input: DecimalValue,
    cached_input: DecimalValue,
    #[serde(default)]
    cache_write: Option<DecimalValue>,
    output: DecimalValue,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum DecimalValue {
    String(String),
    Number(serde_json::Number),
}

impl DecimalValue {
    fn to_plain_string(&self) -> String {
        match self {
            Self::String(value) => value.clone(),
            Self::Number(value) => value.to_string(),
        }
    }
}

fn credit_model(
    standard: CreditTokenRates,
    fast: Option<CreditTokenRates>,
    ultrafast: Option<CreditTokenRates>,
    long_context_pricing: bool,
) -> Option<CreditModelRates> {
    Some(CreditModelRates {
        standard,
        fast,
        ultrafast,
        long_context_pricing,
    })
}

const fn api_tier(short: ApiTokenRates, long: ApiLongContextRates) -> ApiTierRates {
    ApiTierRates { short, long }
}

const fn luna_api_rates() -> ApiModelRates {
    ApiModelRates {
        standard: api_tier(
            ApiTokenRates::new(200_000, 20_000, Some(250_000), 1_200_000),
            ApiLongContextRates::Published(ApiTokenRates::new(
                400_000,
                40_000,
                Some(500_000),
                1_800_000,
            )),
        ),
        fast: Some(api_tier(
            ApiTokenRates::new(400_000, 40_000, Some(500_000), 2_400_000),
            ApiLongContextRates::Published(ApiTokenRates::new(
                800_000,
                80_000,
                Some(1_000_000),
                3_600_000,
            )),
        )),
        ultrafast: None,
    }
}

fn bundled_catalog() -> ModelCatalog {
    let mut catalog = ModelCatalog {
        estimator_revision: BUNDLED_ESTIMATOR_REVISION,
        api_pricing_catalog_revision: BUNDLED_API_PRICING_CATALOG_REVISION,
        rates_as_of: BUNDLED_API_PRICING_RATES_AS_OF.to_string(),
        source_url: BUNDLED_API_PRICING_SOURCE_URL.to_string(),
        long_context_input_threshold: 272_000,
        credit_fallback_model: "gpt-5.6-luna".to_string(),
        models: BTreeMap::new(),
    };

    // The GPT-6.2 API promotion ends at midnight Pacific Standard Time.
    let gpt_6_2_ultrafast_promotion_end = UtcTimestamp::from_utc(2027, 3, 1, 8, 0, 0)
        .expect("published GPT-6.2 Ultrafast promotion cutoff");

    // Credits use included-usage multipliers. API cache writes use the
    // 30-minute rates. See docs/model-catalog-maintenance.md.
    // GPT-6.3 and GPT-6.2 Astra share Standard and Fast prices, but only
    // the latter has an Ultrafast row.
    let astra_standard_credit = CreditTokenRates::new(1_600, 80, 8_000);
    let astra_fast_credit = CreditTokenRates::new(3_200, 160, 16_000);
    let astra_standard_api = api_tier(
        ApiTokenRates::new(8_000_000, 400_000, Some(10_000_000), 40_000_000),
        ApiLongContextRates::Published(ApiTokenRates::new(
            16_000_000,
            800_000,
            Some(20_000_000),
            60_000_000,
        )),
    );
    let astra_fast_api = api_tier(
        ApiTokenRates::new(16_000_000, 800_000, Some(20_000_000), 80_000_000),
        ApiLongContextRates::Published(ApiTokenRates::new(
            32_000_000,
            1_600_000,
            Some(40_000_000),
            120_000_000,
        )),
    );
    catalog.insert_builtin(
        &["gpt-6.3-astra"],
        ModelEntry {
            credit: credit_model(astra_standard_credit, Some(astra_fast_credit), None, true),
            api: Some(ApiModelRates {
                standard: astra_standard_api,
                fast: Some(astra_fast_api),
                ultrafast: None,
            }),
        },
    );
    catalog.insert_builtin(
        &["gpt-6.2-astra"],
        ModelEntry {
            credit: credit_model(
                astra_standard_credit,
                Some(astra_fast_credit),
                Some(CreditTokenRates::new(9_600, 480, 48_000)),
                true,
            ),
            api: Some(ApiModelRates {
                standard: astra_standard_api,
                fast: Some(astra_fast_api),
                ultrafast: Some(ApiUltrafastRates {
                    rates: api_tier(
                        ApiTokenRates::new(48_000_000, 2_400_000, Some(60_000_000), 240_000_000),
                        ApiLongContextRates::Published(ApiTokenRates::new(
                            96_000_000,
                            4_800_000,
                            Some(120_000_000),
                            360_000_000,
                        )),
                    ),
                    promotion: Some(ApiTierPromotion {
                        ends_at: gpt_6_2_ultrafast_promotion_end,
                        rates: api_tier(
                            ApiTokenRates::new(
                                24_000_000,
                                1_200_000,
                                Some(30_000_000),
                                120_000_000,
                            ),
                            ApiLongContextRates::Published(ApiTokenRates::new(
                                48_000_000,
                                2_400_000,
                                Some(60_000_000),
                                180_000_000,
                            )),
                        ),
                    }),
                }),
            }),
        },
    );
    catalog.insert_builtin(
        &["gpt-6.2-sol"],
        ModelEntry {
            credit: credit_model(
                CreditTokenRates::new(400, 20, 2_000),
                Some(CreditTokenRates::new(800, 40, 4_000)),
                Some(CreditTokenRates::new(2_400, 120, 12_000)),
                true,
            ),
            api: Some(ApiModelRates {
                standard: api_tier(
                    ApiTokenRates::new(2_000_000, 100_000, Some(2_500_000), 10_000_000),
                    ApiLongContextRates::Published(ApiTokenRates::new(
                        4_000_000,
                        200_000,
                        Some(5_000_000),
                        15_000_000,
                    )),
                ),
                fast: Some(api_tier(
                    ApiTokenRates::new(4_000_000, 200_000, Some(5_000_000), 20_000_000),
                    ApiLongContextRates::Published(ApiTokenRates::new(
                        8_000_000,
                        400_000,
                        Some(10_000_000),
                        30_000_000,
                    )),
                )),
                ultrafast: Some(ApiUltrafastRates {
                    rates: api_tier(
                        ApiTokenRates::new(12_000_000, 600_000, Some(15_000_000), 60_000_000),
                        ApiLongContextRates::Published(ApiTokenRates::new(
                            24_000_000,
                            1_200_000,
                            Some(30_000_000),
                            90_000_000,
                        )),
                    ),
                    promotion: Some(ApiTierPromotion {
                        ends_at: gpt_6_2_ultrafast_promotion_end,
                        rates: api_tier(
                            ApiTokenRates::new(6_000_000, 300_000, Some(7_500_000), 30_000_000),
                            ApiLongContextRates::Published(ApiTokenRates::new(
                                12_000_000,
                                600_000,
                                Some(15_000_000),
                                45_000_000,
                            )),
                        ),
                    }),
                }),
            }),
        },
    );
    catalog.insert_builtin(
        &["gpt-6-astra"],
        ModelEntry {
            credit: credit_model(
                CreditTokenRates::new(2_000, 200, 10_000),
                Some(CreditTokenRates::new(5_000, 500, 25_000)),
                Some(CreditTokenRates::new(16_000, 1_600, 80_000)),
                true,
            ),
            api: Some(ApiModelRates {
                standard: api_tier(
                    ApiTokenRates::new(10_000_000, 1_000_000, Some(12_500_000), 50_000_000),
                    ApiLongContextRates::Published(ApiTokenRates::new(
                        20_000_000,
                        2_000_000,
                        Some(25_000_000),
                        75_000_000,
                    )),
                ),
                fast: Some(api_tier(
                    ApiTokenRates::new(20_000_000, 2_000_000, Some(25_000_000), 100_000_000),
                    ApiLongContextRates::Published(ApiTokenRates::new(
                        40_000_000,
                        4_000_000,
                        Some(50_000_000),
                        150_000_000,
                    )),
                )),
                ultrafast: Some(ApiUltrafastRates {
                    rates: api_tier(
                        ApiTokenRates::new(60_000_000, 6_000_000, Some(75_000_000), 300_000_000),
                        ApiLongContextRates::Published(ApiTokenRates::new(
                            120_000_000,
                            12_000_000,
                            Some(150_000_000),
                            450_000_000,
                        )),
                    ),
                    promotion: None,
                }),
            }),
        },
    );
    catalog.insert_builtin(
        &["gpt-6.1-sol"],
        ModelEntry {
            credit: credit_model(
                CreditTokenRates::new(400, 20, 2_000),
                Some(CreditTokenRates::new(1_000, 50, 5_000)),
                Some(CreditTokenRates::new(3_200, 160, 16_000)),
                true,
            ),
            api: Some(ApiModelRates {
                standard: api_tier(
                    ApiTokenRates::new(2_000_000, 100_000, Some(2_500_000), 10_000_000),
                    ApiLongContextRates::Published(ApiTokenRates::new(
                        4_000_000,
                        200_000,
                        Some(5_000_000),
                        15_000_000,
                    )),
                ),
                fast: Some(api_tier(
                    ApiTokenRates::new(4_000_000, 200_000, Some(5_000_000), 20_000_000),
                    ApiLongContextRates::Published(ApiTokenRates::new(
                        8_000_000,
                        400_000,
                        Some(10_000_000),
                        30_000_000,
                    )),
                )),
                ultrafast: Some(ApiUltrafastRates {
                    rates: api_tier(
                        ApiTokenRates::new(12_000_000, 600_000, Some(15_000_000), 60_000_000),
                        ApiLongContextRates::Published(ApiTokenRates::new(
                            24_000_000,
                            1_200_000,
                            Some(30_000_000),
                            90_000_000,
                        )),
                    ),
                    promotion: None,
                }),
            }),
        },
    );
    catalog.insert_builtin(
        &["gpt-6.1-terra"],
        ModelEntry {
            credit: credit_model(
                CreditTokenRates::new(200, 10, 1_000),
                Some(CreditTokenRates::new(500, 25, 2_500)),
                None,
                true,
            ),
            api: Some(ApiModelRates {
                standard: api_tier(
                    ApiTokenRates::new(1_000_000, 50_000, Some(1_250_000), 5_000_000),
                    ApiLongContextRates::Published(ApiTokenRates::new(
                        2_000_000,
                        100_000,
                        Some(2_500_000),
                        7_500_000,
                    )),
                ),
                fast: Some(api_tier(
                    ApiTokenRates::new(2_000_000, 100_000, Some(2_500_000), 10_000_000),
                    ApiLongContextRates::Published(ApiTokenRates::new(
                        4_000_000,
                        200_000,
                        Some(5_000_000),
                        15_000_000,
                    )),
                )),
                ultrafast: None,
            }),
        },
    );
    catalog.insert_builtin(
        &["gpt-6-sol"],
        ModelEntry {
            credit: credit_model(
                CreditTokenRates::new(400, 40, 2_000),
                Some(CreditTokenRates::new(1_000, 100, 5_000)),
                None,
                true,
            ),
            api: Some(ApiModelRates {
                standard: api_tier(
                    ApiTokenRates::new(2_000_000, 200_000, Some(2_500_000), 10_000_000),
                    ApiLongContextRates::Published(ApiTokenRates::new(
                        4_000_000,
                        400_000,
                        Some(5_000_000),
                        15_000_000,
                    )),
                ),
                fast: Some(api_tier(
                    ApiTokenRates::new(4_000_000, 400_000, Some(5_000_000), 20_000_000),
                    ApiLongContextRates::Published(ApiTokenRates::new(
                        8_000_000,
                        800_000,
                        Some(10_000_000),
                        30_000_000,
                    )),
                )),
                ultrafast: None,
            }),
        },
    );
    catalog.insert_builtin(
        &["gpt-6-luna"],
        ModelEntry {
            credit: credit_model(
                CreditTokenRates::new(20, 2, 100),
                Some(CreditTokenRates::new(50, 5, 250)),
                None,
                true,
            ),
            api: Some(ApiModelRates {
                standard: api_tier(
                    ApiTokenRates::new(100_000, 10_000, Some(125_000), 500_000),
                    ApiLongContextRates::Published(ApiTokenRates::new(
                        200_000,
                        20_000,
                        Some(250_000),
                        750_000,
                    )),
                ),
                fast: Some(api_tier(
                    ApiTokenRates::new(200_000, 20_000, Some(250_000), 1_000_000),
                    ApiLongContextRates::Published(ApiTokenRates::new(
                        400_000,
                        40_000,
                        Some(500_000),
                        1_500_000,
                    )),
                )),
                ultrafast: None,
            }),
        },
    );
    catalog.insert_builtin(
        &[
            "gpt-5.6-sol",
            "gpt-5.6",
            "daybreak-blue-latest",
            "gpt-daybreak-blue-latest",
        ],
        ModelEntry {
            // The current card no longer lists Fast for Sol. Retain the
            // historical 2.5x included-usage weight on its new base rates.
            credit: credit_model(
                CreditTokenRates::new(1_000, 100, 6_000),
                Some(CreditTokenRates::new(2_500, 250, 15_000)),
                None,
                true,
            ),
            api: Some(ApiModelRates {
                standard: api_tier(
                    ApiTokenRates::new(5_000_000, 500_000, Some(6_250_000), 30_000_000),
                    ApiLongContextRates::Published(ApiTokenRates::new(
                        10_000_000,
                        1_000_000,
                        Some(12_500_000),
                        45_000_000,
                    )),
                ),
                fast: Some(api_tier(
                    ApiTokenRates::new(10_000_000, 1_000_000, Some(12_500_000), 60_000_000),
                    ApiLongContextRates::Published(ApiTokenRates::new(
                        20_000_000,
                        2_000_000,
                        Some(25_000_000),
                        90_000_000,
                    )),
                )),
                ultrafast: None,
            }),
        },
    );
    catalog.insert_builtin(
        &["gpt-5.6-terra"],
        ModelEntry {
            credit: credit_model(
                CreditTokenRates::new(400, 40, 2_400),
                Some(CreditTokenRates::new(1_000, 100, 6_000)),
                None,
                true,
            ),
            api: Some(ApiModelRates {
                standard: api_tier(
                    ApiTokenRates::new(2_000_000, 200_000, Some(2_500_000), 12_000_000),
                    ApiLongContextRates::Published(ApiTokenRates::new(
                        4_000_000,
                        400_000,
                        Some(5_000_000),
                        18_000_000,
                    )),
                ),
                fast: Some(api_tier(
                    ApiTokenRates::new(4_000_000, 400_000, Some(5_000_000), 24_000_000),
                    ApiLongContextRates::Published(ApiTokenRates::new(
                        8_000_000,
                        800_000,
                        Some(10_000_000),
                        36_000_000,
                    )),
                )),
                ultrafast: None,
            }),
        },
    );
    catalog.insert_builtin(
        &["gpt-5.6-luna"],
        ModelEntry {
            credit: credit_model(
                CreditTokenRates::new(40, 4, 240),
                Some(CreditTokenRates::new(100, 10, 600)),
                None,
                true,
            ),
            api: Some(luna_api_rates()),
        },
    );
    catalog.insert_builtin(
        &["codex-auto-review"],
        ModelEntry {
            credit: None,
            api: Some(luna_api_rates()),
        },
    );
    catalog.insert_builtin(
        &["gpt-5.5"],
        ModelEntry {
            credit: credit_model(
                CreditTokenRates::new(1_000, 100, 6_000),
                Some(CreditTokenRates::new(2_500, 250, 15_000)),
                None,
                true,
            ),
            api: Some(ApiModelRates {
                standard: api_tier(
                    ApiTokenRates::new(5_000_000, 500_000, None, 30_000_000),
                    ApiLongContextRates::Published(ApiTokenRates::new(
                        10_000_000, 1_000_000, None, 45_000_000,
                    )),
                ),
                fast: Some(api_tier(
                    ApiTokenRates::new(12_500_000, 1_250_000, None, 75_000_000),
                    ApiLongContextRates::Unavailable,
                )),
                ultrafast: None,
            }),
        },
    );
    catalog.insert_builtin(
        &["gpt-5.4"],
        ModelEntry {
            credit: credit_model(
                CreditTokenRates::new(500, 50, 3_000),
                Some(CreditTokenRates::new(1_000, 100, 6_000)),
                None,
                true,
            ),
            api: Some(ApiModelRates {
                standard: api_tier(
                    ApiTokenRates::new(2_500_000, 250_000, None, 15_000_000),
                    ApiLongContextRates::Published(ApiTokenRates::new(
                        5_000_000, 500_000, None, 22_500_000,
                    )),
                ),
                fast: Some(api_tier(
                    ApiTokenRates::new(5_000_000, 500_000, None, 30_000_000),
                    ApiLongContextRates::Unavailable,
                )),
                ultrafast: None,
            }),
        },
    );
    catalog.insert_builtin(
        &["gpt-5.4-mini"],
        ModelEntry {
            credit: credit_model(
                CreditTokenRates::new(150, 15, 904),
                Some(CreditTokenRates::new(300, 30, 1_808)),
                None,
                false,
            ),
            api: Some(ApiModelRates {
                standard: api_tier(
                    ApiTokenRates::new(750_000, 75_000, None, 4_500_000),
                    ApiLongContextRates::Flat,
                ),
                fast: Some(api_tier(
                    ApiTokenRates::new(1_500_000, 150_000, None, 9_000_000),
                    ApiLongContextRates::Flat,
                )),
                ultrafast: None,
            }),
        },
    );
    catalog.insert_builtin(
        &["gpt-5.3-codex", "gpt-5.2"],
        ModelEntry {
            credit: credit_model(
                CreditTokenRates::new(350, 35, 2_800),
                Some(CreditTokenRates::new(350, 35, 2_800)),
                None,
                false,
            ),
            api: Some(ApiModelRates {
                standard: api_tier(
                    ApiTokenRates::new(1_750_000, 175_000, None, 14_000_000),
                    ApiLongContextRates::Flat,
                ),
                fast: Some(api_tier(
                    ApiTokenRates::new(3_500_000, 350_000, None, 28_000_000),
                    ApiLongContextRates::Flat,
                )),
                ultrafast: None,
            }),
        },
    );
    catalog.insert_builtin(
        &["gpt-5.2-codex"],
        ModelEntry {
            credit: credit_model(
                CreditTokenRates::new(350, 35, 2_800),
                Some(CreditTokenRates::new(350, 35, 2_800)),
                None,
                false,
            ),
            api: Some(ApiModelRates {
                standard: api_tier(
                    ApiTokenRates::new(1_750_000, 175_000, None, 14_000_000),
                    ApiLongContextRates::Flat,
                ),
                fast: None,
                ultrafast: None,
            }),
        },
    );
    catalog.insert_builtin(
        &["gpt-6-cyber"],
        ModelEntry {
            credit: credit_model(CreditTokenRates::new(4_000, 400, 20_000), None, None, true),
            api: Some(ApiModelRates {
                standard: api_tier(
                    ApiTokenRates::new(20_000_000, 2_000_000, Some(25_000_000), 100_000_000),
                    ApiLongContextRates::Published(ApiTokenRates::new(
                        40_000_000,
                        4_000_000,
                        Some(50_000_000),
                        150_000_000,
                    )),
                ),
                fast: None,
                ultrafast: None,
            }),
        },
    );
    catalog.insert_builtin(
        &[
            "gpt-5.6-cyber",
            "daybreak-red-latest",
            "gpt-daybreak-red-latest",
        ],
        ModelEntry {
            credit: credit_model(
                CreditTokenRates::new(2_500, 250, 15_000),
                Some(CreditTokenRates::new(6_250, 625, 37_500)),
                None,
                true,
            ),
            api: Some(ApiModelRates {
                standard: api_tier(
                    ApiTokenRates::new(12_500_000, 1_250_000, Some(15_625_000), 75_000_000),
                    ApiLongContextRates::Unavailable,
                ),
                fast: None,
                ultrafast: None,
            }),
        },
    );
    catalog.insert_builtin(
        &["gpt-5.5-cyber"],
        ModelEntry {
            credit: credit_model(
                CreditTokenRates::new(2_500, 250, 15_000),
                Some(CreditTokenRates::new(6_250, 625, 37_500)),
                None,
                false,
            ),
            api: Some(ApiModelRates {
                standard: api_tier(
                    ApiTokenRates::new(12_500_000, 1_250_000, None, 75_000_000),
                    ApiLongContextRates::Unavailable,
                ),
                fast: None,
                ultrafast: None,
            }),
        },
    );
    catalog
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decimal(value: u128) -> DecimalValue {
        DecimalValue::String(value.to_string())
    }

    fn parse_next_revision_catalog(contents: &[u8]) -> io::Result<ModelCatalog> {
        let mut config: serde_json::Value = serde_json::from_slice(contents).unwrap();
        config["estimatorRevision"] = (BUNDLED_ESTIMATOR_REVISION + 1).into();
        config["apiPricingCatalogRevision"] = (BUNDLED_API_PRICING_CATALOG_REVISION + 1).into();
        parse_catalog(&serde_json::to_vec(&config).unwrap())
    }

    #[test]
    fn bundled_catalog_contains_astra_credit_and_api_rates() {
        let catalog = bundled_catalog();
        let astra = catalog.models.get("gpt-6-astra").unwrap();
        let credit = astra.credit.unwrap();
        assert_eq!(credit.standard, CreditTokenRates::new(2_000, 200, 10_000));
        assert_eq!(credit.fast, Some(CreditTokenRates::new(5_000, 500, 25_000)));
        let api = astra.api.unwrap();
        assert_eq!(api.standard.short.input, 10_000_000);
        assert_eq!(api.standard.short.cached_input, 1_000_000);
        assert_eq!(api.standard.short.cache_write, Some(12_500_000));
        assert_eq!(api.standard.short.output, 50_000_000);
    }

    #[test]
    fn bundled_standard_and_fast_models_keep_fractional_rates_exact() {
        let catalog = bundled_catalog();
        let cases = [
            (
                "gpt-6.3-astra",
                CreditTokenRates::new(1_600, 80, 8_000),
                CreditTokenRates::new(3_200, 160, 16_000),
                ApiTokenRates::new(8_000_000, 400_000, Some(10_000_000), 40_000_000),
                ApiTokenRates::new(16_000_000, 800_000, Some(20_000_000), 60_000_000),
                ApiTokenRates::new(16_000_000, 800_000, Some(20_000_000), 80_000_000),
                ApiTokenRates::new(32_000_000, 1_600_000, Some(40_000_000), 120_000_000),
            ),
            (
                "gpt-6.2-astra",
                CreditTokenRates::new(1_600, 80, 8_000),
                CreditTokenRates::new(3_200, 160, 16_000),
                ApiTokenRates::new(8_000_000, 400_000, Some(10_000_000), 40_000_000),
                ApiTokenRates::new(16_000_000, 800_000, Some(20_000_000), 60_000_000),
                ApiTokenRates::new(16_000_000, 800_000, Some(20_000_000), 80_000_000),
                ApiTokenRates::new(32_000_000, 1_600_000, Some(40_000_000), 120_000_000),
            ),
            (
                "gpt-6.2-sol",
                CreditTokenRates::new(400, 20, 2_000),
                CreditTokenRates::new(800, 40, 4_000),
                ApiTokenRates::new(2_000_000, 100_000, Some(2_500_000), 10_000_000),
                ApiTokenRates::new(4_000_000, 200_000, Some(5_000_000), 15_000_000),
                ApiTokenRates::new(4_000_000, 200_000, Some(5_000_000), 20_000_000),
                ApiTokenRates::new(8_000_000, 400_000, Some(10_000_000), 30_000_000),
            ),
            (
                "gpt-6.1-sol",
                CreditTokenRates::new(400, 20, 2_000),
                CreditTokenRates::new(1_000, 50, 5_000),
                ApiTokenRates::new(2_000_000, 100_000, Some(2_500_000), 10_000_000),
                ApiTokenRates::new(4_000_000, 200_000, Some(5_000_000), 15_000_000),
                ApiTokenRates::new(4_000_000, 200_000, Some(5_000_000), 20_000_000),
                ApiTokenRates::new(8_000_000, 400_000, Some(10_000_000), 30_000_000),
            ),
            (
                "gpt-6.1-terra",
                CreditTokenRates::new(200, 10, 1_000),
                CreditTokenRates::new(500, 25, 2_500),
                ApiTokenRates::new(1_000_000, 50_000, Some(1_250_000), 5_000_000),
                ApiTokenRates::new(2_000_000, 100_000, Some(2_500_000), 7_500_000),
                ApiTokenRates::new(2_000_000, 100_000, Some(2_500_000), 10_000_000),
                ApiTokenRates::new(4_000_000, 200_000, Some(5_000_000), 15_000_000),
            ),
            (
                "gpt-6-sol",
                CreditTokenRates::new(400, 40, 2_000),
                CreditTokenRates::new(1_000, 100, 5_000),
                ApiTokenRates::new(2_000_000, 200_000, Some(2_500_000), 10_000_000),
                ApiTokenRates::new(4_000_000, 400_000, Some(5_000_000), 15_000_000),
                ApiTokenRates::new(4_000_000, 400_000, Some(5_000_000), 20_000_000),
                ApiTokenRates::new(8_000_000, 800_000, Some(10_000_000), 30_000_000),
            ),
            (
                "gpt-6-luna",
                CreditTokenRates::new(20, 2, 100),
                CreditTokenRates::new(50, 5, 250),
                ApiTokenRates::new(100_000, 10_000, Some(125_000), 500_000),
                ApiTokenRates::new(200_000, 20_000, Some(250_000), 750_000),
                ApiTokenRates::new(200_000, 20_000, Some(250_000), 1_000_000),
                ApiTokenRates::new(400_000, 40_000, Some(500_000), 1_500_000),
            ),
            (
                "gpt-5.6-sol",
                CreditTokenRates::new(1_000, 100, 6_000),
                CreditTokenRates::new(2_500, 250, 15_000),
                ApiTokenRates::new(5_000_000, 500_000, Some(6_250_000), 30_000_000),
                ApiTokenRates::new(10_000_000, 1_000_000, Some(12_500_000), 45_000_000),
                ApiTokenRates::new(10_000_000, 1_000_000, Some(12_500_000), 60_000_000),
                ApiTokenRates::new(20_000_000, 2_000_000, Some(25_000_000), 90_000_000),
            ),
        ];
        for (model, standard, fast, short, long, fast_short, fast_long) in cases {
            let entry = catalog.models.get(model).unwrap();
            let credit = entry.credit.unwrap();
            assert_eq!(credit.standard, standard, "{model}");
            assert_eq!(credit.fast, Some(fast), "{model}");
            assert!(credit.long_context_pricing, "{model}");
            let api = entry.api.as_ref().unwrap();
            assert_eq!(
                api.standard,
                api_tier(short, ApiLongContextRates::Published(long)),
                "{model}",
            );
            assert_eq!(
                api.fast,
                Some(api_tier(
                    fast_short,
                    ApiLongContextRates::Published(fast_long),
                )),
                "{model}",
            );
            assert_eq!(
                lookup(Some(&format!("  {}  ", model.to_uppercase()))),
                Some(entry)
            );
        }
        for unlisted in [
            "gpt-6",
            "gpt-6.1",
            "gpt-6.2",
            "gpt-6.3",
            "gpt-6.3-astra-latest",
            "gpt-6-cyber-latest",
            "gpt-6.2-astra-latest",
            "gpt-6.2-sol-latest",
            "gpt-6.1-sol-latest",
            "gpt-6.1-terra-latest",
            "gpt-6-sol-latest",
            "gpt-6-luna-latest",
        ] {
            assert_eq!(lookup(Some(unlisted)), None, "{unlisted}");
        }
    }

    #[test]
    fn gpt_6_cyber_is_standard_only_and_distinct_from_legacy_daybreak_red() {
        let cyber = lookup(Some("gpt-6-cyber")).unwrap();
        assert_eq!(
            cyber.credit,
            credit_model(CreditTokenRates::new(4_000, 400, 20_000), None, None, true)
        );
        let api = cyber.api.unwrap();
        assert_eq!(
            api.standard.short,
            ApiTokenRates::new(20_000_000, 2_000_000, Some(25_000_000), 100_000_000)
        );
        assert_eq!(
            api.standard.long,
            ApiLongContextRates::Published(ApiTokenRates::new(
                40_000_000,
                4_000_000,
                Some(50_000_000),
                150_000_000
            ))
        );
        assert_eq!(api.fast, None);
        assert_eq!(api.ultrafast, None);
        for alias in ["daybreak-red-latest", "gpt-daybreak-red-latest"] {
            assert_eq!(lookup(Some(alias)), lookup(Some("gpt-5.6-cyber")));
            assert_ne!(lookup(Some(alias)), Some(cyber));
        }
    }

    #[test]
    fn auto_review_is_api_only_and_uses_luna_api_rates() {
        let catalog = bundled_catalog();
        let auto_review = catalog.models.get("codex-auto-review").unwrap();
        let luna = catalog.models.get("gpt-5.6-luna").unwrap();

        assert_eq!(catalog.credit_fallback_model, "gpt-5.6-luna");
        assert_eq!(auto_review.credit, None);
        assert_eq!(auto_review.api, luna.api);
        assert_ne!(
            auto_review.api,
            catalog.models.get("gpt-6-luna").unwrap().api
        );
        assert!(luna.credit.is_some());
    }

    #[test]
    fn configured_catalog_parses_decimal_rates_and_aliases() {
        let catalog = parse_next_revision_catalog(
            br#"{
              "version": 1,
              "ratesAsOf": "2026-09-07",
              "sourceUrl": "https://example.invalid/rates",
              "longContextInputThreshold": 123,
              "creditFallbackModel": "new-model",
              "models": [{
                "id": "new-model",
                "aliases": ["new-model-latest"],
                "credit": {
                  "standard": {"input": "31.25", "cachedInput": "3.125", "output": 100},
                  "fast": {"input": "62.5", "cachedInput": "6.25", "output": 200},
                  "longContextPricing": true
                },
                "api": {
                  "standard": {
                    "short": {"input": "1.25", "cachedInput": "0.125", "cacheWrite": "1.5625", "output": 10},
                    "long": {"mode": "flat"}
                  }
                }
              }]
            }"#,
        )
        .unwrap();

        assert_eq!(catalog.estimator_revision, BUNDLED_ESTIMATOR_REVISION + 1);
        assert_eq!(
            catalog.api_pricing_catalog_revision,
            BUNDLED_API_PRICING_CATALOG_REVISION + 1
        );
        assert_eq!(catalog.long_context_input_threshold, 123);
        let entry = catalog.models.get("new-model-latest").unwrap();
        assert_eq!(
            entry.credit.unwrap().standard,
            CreditTokenRates::new(250, 25, 800)
        );
        assert_eq!(
            entry.api.unwrap().standard.short.cache_write,
            Some(1_562_500)
        );
    }

    #[test]
    fn catalog_fingerprint_is_canonical_and_changes_with_pricing_content() {
        fn configured(input: &str, aliases: &str) -> ModelCatalog {
            parse_next_revision_catalog(
                format!(
                    r#"{{
                      "version": 1,
                      "ratesAsOf": "2026-09-07",
                      "sourceUrl": "https://example.invalid/rates",
                      "longContextInputThreshold": 272000,
                      "creditFallbackModel": "fallback",
                      "models": [{{
                        "id": "fallback",
                        "credit": {{
                          "standard": {{"input": 1, "cachedInput": 1, "output": 2}},
                          "fast": {{"input": 2, "cachedInput": 2, "output": 4}}
                        }}
                      }}, {{
                        "id": "api-only",
                        "aliases": {aliases},
                        "api": {{
                          "standard": {{
                            "short": {{"input": {input}, "cachedInput": 0, "output": 2}},
                            "long": {{"mode": "flat"}}
                          }}
                        }}
                      }}]
                    }}"#
                )
                .as_bytes(),
            )
            .unwrap()
        }

        let first = configured("1", r#"["alias-b", "alias-a"]"#);
        let reordered = configured("1.0", r#"["ALIAS-A", "ALIAS-B"]"#);
        let changed_rate = configured("1.5", r#"["alias-a", "alias-b"]"#);
        let first_fingerprint = catalog_fingerprint(&first);

        assert!(first_fingerprint.starts_with(MODEL_CATALOG_FINGERPRINT_PREFIX));
        assert_eq!(
            first_fingerprint.len(),
            MODEL_CATALOG_FINGERPRINT_PREFIX.len() + 64
        );
        assert_eq!(first_fingerprint, catalog_fingerprint(&reordered));
        assert_ne!(first_fingerprint, catalog_fingerprint(&changed_rate));
    }

    #[test]
    fn documented_complete_catalog_is_valid_and_contains_current_aliases() {
        let catalog = parse_catalog(include_bytes!("../docs/model-catalog.example.json")).unwrap();

        for model in ["gpt-6-astra", "gpt-6.1-sol", "gpt-6-sol", "gpt-6-luna"] {
            assert!(catalog.models.contains_key(model), "{model}");
        }
        assert_eq!(
            catalog.models.get("gpt-daybreak-blue-latest").unwrap().api,
            catalog.models.get("gpt-5.6-sol").unwrap().api
        );
        assert_eq!(
            catalog
                .models
                .get("gpt-daybreak-red-latest")
                .unwrap()
                .credit,
            catalog.models.get("gpt-5.6-cyber").unwrap().credit
        );
        let auto_review = catalog.models.get("codex-auto-review").unwrap();
        assert_eq!(auto_review.credit, None);
        assert_eq!(
            auto_review.api,
            catalog.models.get("gpt-5.6-luna").unwrap().api
        );
    }

    #[test]
    fn documented_complete_catalog_matches_bundled_catalog_semantics() {
        let documented =
            parse_catalog(include_bytes!("../docs/model-catalog.example.json")).unwrap();
        let bundled = bundled_catalog();

        // The example intentionally carries newer numeric revisions so it is
        // accepted as an override. Everything that affects lookup, pricing,
        // Longx behavior, or provenance must otherwise remain identical.
        assert_eq!(documented.rates_as_of, bundled.rates_as_of);
        assert_eq!(documented.source_url, bundled.source_url);
        assert_eq!(
            documented.long_context_input_threshold,
            bundled.long_context_input_threshold
        );
        assert_eq!(
            documented.credit_fallback_model,
            bundled.credit_fallback_model
        );
        assert_eq!(documented.models, bundled.models);
    }

    #[test]
    fn configured_ultrafast_fingerprint_covers_rates_and_normalized_promotion_cutoff() {
        let example = include_bytes!("../docs/model-catalog.example.json");
        let base = catalog_fingerprint(&parse_catalog(example).unwrap());
        let mut config: serde_json::Value = serde_json::from_slice(example).unwrap();
        let astra_index = config["models"]
            .as_array()
            .unwrap()
            .iter()
            .position(|model| model["id"] == "gpt-6.2-astra")
            .unwrap();
        let fingerprint = |config: &serde_json::Value| {
            catalog_fingerprint(&parse_catalog(&serde_json::to_vec(config).unwrap()).unwrap())
        };

        config["models"][astra_index]["api"]["ultrafast"]["promotion"]["endsAt"] =
            "2027-03-01T00:00:00-08:00".into();
        assert_eq!(fingerprint(&config), base);
        config["models"][astra_index]["api"]["ultrafast"]["promotion"]["endsAt"] =
            "2027-03-01T08:00:00.001Z".into();
        let extended = fingerprint(&config);
        assert_ne!(extended, base);
        config["models"][astra_index]["api"]["ultrafast"]["promotion"]["rates"]["short"]["input"] =
            25.into();
        let api_changed = fingerprint(&config);
        assert_ne!(api_changed, extended);
        config["models"][astra_index]["credit"]["ultrafast"]["output"] = 6_001.into();
        assert_ne!(fingerprint(&config), api_changed);

        config["models"][astra_index]["credit"]["ultrafast"]["output"] = "6000.125".into();
        let error = parse_catalog(&serde_json::to_vec(&config).unwrap()).unwrap_err();
        assert!(error.to_string().contains("exact 1.5x multiplier"));
    }

    #[test]
    fn configured_catalog_rejects_duplicate_aliases_and_stale_revisions() {
        let duplicate = br#"{
          "version": 1,
          "ratesAsOf": "2026-09-07",
          "sourceUrl": "https://example.invalid/rates",
          "longContextInputThreshold": 272000,
          "creditFallbackModel": "a",
          "models": [
            {"id":"a","aliases":["same"],"credit":{"standard":{"input":1,"cachedInput":1,"output":1},"fast":{"input":1,"cachedInput":1,"output":1}}},
            {"id":"b","aliases":["SAME"],"credit":{"standard":{"input":1,"cachedInput":1,"output":1},"fast":{"input":1,"cachedInput":1,"output":1}}}
          ]
        }"#;
        assert!(
            parse_next_revision_catalog(duplicate)
                .unwrap_err()
                .to_string()
                .contains("duplicate")
        );

        let stale = br#"{
          "version": 1,
          "estimatorRevision": 6,
          "apiPricingCatalogRevision": 3,
          "ratesAsOf": "2026-09-07",
          "sourceUrl": "https://example.invalid/rates",
          "longContextInputThreshold": 272000,
          "creditFallbackModel": "a",
          "models": [{"id":"a","credit":{"standard":{"input":1,"cachedInput":1,"output":1},"fast":{"input":1,"cachedInput":1,"output":1}}}]
        }"#;
        assert!(
            parse_catalog(stale)
                .unwrap_err()
                .to_string()
                .contains("greater than")
        );
    }

    #[test]
    fn configured_rate_limit_keeps_runtime_products_and_sums_representable() {
        let max_tokens = u128::from(u64::MAX);
        let even_rate = MAX_CONFIGURED_RATE_UNITS & !1;
        let long_credit = CreditTokenRates::new(
            MAX_CONFIGURED_RATE_UNITS,
            MAX_CONFIGURED_RATE_UNITS,
            even_rate,
        )
        .long_context();
        let checked_sum = |rates: &[u128]| {
            rates.iter().try_fold(0_u128, |total, rate| {
                max_tokens
                    .checked_mul(*rate)
                    .and_then(|component| total.checked_add(component))
            })
        };
        assert!(
            checked_sum(&[
                long_credit.input,
                long_credit.cached_input,
                long_credit.output,
            ])
            .is_some()
        );
        assert!(checked_sum(&[MAX_CONFIGURED_RATE_UNITS; 4]).is_some());

        let safe_credit = MAX_CONFIGURED_RATE_UNITS / CREDIT_UNITS_PER_CREDIT;
        CreditTokenRates::from_config(
            CreditTokenRatesConfig {
                input: decimal(safe_credit),
                cached_input: decimal(0),
                output: decimal(1),
            },
            "credit.standard",
        )
        .unwrap();
        let unsafe_credit = safe_credit + 1;
        let error = CreditTokenRates::from_config(
            CreditTokenRatesConfig {
                input: decimal(unsafe_credit),
                cached_input: decimal(0),
                output: decimal(1),
            },
            "credit.standard",
        )
        .unwrap_err();
        assert!(error.to_string().contains("maximum safe configured rate"));

        let unsafe_api = MAX_CONFIGURED_RATE_UNITS / MICRO_USD_PER_USD + 1;
        let error = ApiTokenRates::from_config(
            ApiTokenRatesConfig {
                input: decimal(1),
                cached_input: decimal(0),
                cache_write: Some(decimal(unsafe_api)),
                output: decimal(1),
            },
            "api.standard.short",
        )
        .unwrap_err();
        assert!(error.to_string().contains("api.standard.short.cacheWrite"));
    }

    #[test]
    fn catalog_loader_rejects_non_regular_and_oversized_files() {
        let directory = tempfile::tempdir().unwrap();
        let non_regular = load_catalog(directory.path()).unwrap_err();
        assert!(non_regular.to_string().contains("regular non-link file"));

        let oversized = directory.path().join("oversized.json");
        fs::write(
            &oversized,
            vec![b' '; usize::try_from(MAX_CATALOG_BYTES + 1).unwrap()],
        )
        .unwrap();
        let error = load_catalog(&oversized).unwrap_err();
        assert!(error.to_string().contains("exceeds"));
    }

    #[cfg(unix)]
    #[test]
    fn catalog_loader_rejects_symbolic_links_without_following_them() {
        use std::os::unix::fs::symlink;

        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().join("target.json");
        fs::write(
            &target,
            include_bytes!("../docs/model-catalog.example.json"),
        )
        .unwrap();
        let link = directory.path().join("model-catalog.json");
        symlink(&target, &link).unwrap();

        let error = load_catalog(&link).unwrap_err();
        assert!(error.to_string().contains("non-link file"));

        fs::remove_file(&target).unwrap();
        let dangling_error = load_catalog(&link).unwrap_err();
        assert!(dangling_error.to_string().contains("non-link file"));
    }
}
