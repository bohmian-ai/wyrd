//! Versioned pricing selection, the genai-prices catalog, and exact decimal
//! cost arithmetic.
//!
//! The contract layer carries decimals as canonical text; this module owns
//! the arithmetic. Unknown pricing, an unpriced usage dimension, a unit
//! mismatch, absent usage, or an unsupported catalog condition yields
//! `None` — never zero. [`PriceBook`] consults the tenant's own prices before
//! a [`PriceCatalog`] revision, so tenant overrides always win.

use std::num::NonZeroU128;
use std::ops::Add;
use std::str::FromStr;

use bigdecimal::{BigDecimal, RoundingMode, Zero};
use chrono::{DateTime, Utc};
use wyrd_spec::accounting::Decimal;
use wyrd_spec::gateway::{
    CurrencyCode, GATEWAY_USAGE_SUBSETS, GatewayContractError, GatewayGovernancePolicy,
    GatewayModelPricing, GatewayPriceRate, GatewayRates, GatewayUsageAmount, ModelRef,
};

use crate::request::RequestJson;
use crate::snapshot::PreparedDeployment;

/// Fractional digits kept in computed costs; longer fractions truncate.
const COST_SCALE: i64 = 12;

/// Exact non-negative monetary amount used for reservation and settlement.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct GatewayCost(BigDecimal);

impl GatewayCost {
    /// The zero amount.
    #[must_use]
    pub fn zero() -> Self {
        Self(BigDecimal::from(0))
    }

    /// Converts a contract decimal.
    #[must_use]
    pub fn from_decimal(value: &Decimal) -> Self {
        // A Decimal is always `digits[.digits]`, which BigDecimal parses.
        Self(BigDecimal::from_str(value.as_str()).unwrap_or_default())
    }

    /// Parses decimal text such as a Postgres `NUMERIC` rendered as text.
    ///
    /// # Errors
    ///
    /// Returns the contract error when `value` is not a non-negative decimal.
    pub fn parse(value: &str) -> Result<Self, GatewayContractError> {
        Ok(Self::from_decimal(&Decimal::new(value)?))
    }

    /// True when the amount is exactly zero.
    #[must_use]
    pub fn is_zero(&self) -> bool {
        self.0.is_zero()
    }

    /// `self - other`, floored at zero.
    #[must_use]
    pub fn saturating_sub(&self, other: &Self) -> Self {
        if other >= self {
            Self::zero()
        } else {
            Self(&self.0 - &other.0)
        }
    }

    /// `self * factor / divisor`, as a rate prices a quantity per unit.
    ///
    /// Multiplication is exact; a division whose quotient does not
    /// terminate keeps far more digits than [`Self::to_decimal`] renders,
    /// so rendering truncates it exactly as it truncates any other cost.
    #[must_use]
    pub fn mul_div(&self, factor: &Self, divisor: NonZeroU128) -> Self {
        Self(&self.0 * &factor.0 / BigDecimal::from(divisor.get()))
    }

    /// The amount in whole units of `currency`'s smallest denomination, half
    /// up, as an invoice line charges it.
    ///
    /// # Panics
    ///
    /// Never for amounts built by this module, like [`Self::to_decimal`].
    #[must_use]
    pub fn to_invoice_decimal(&self, currency: &CurrencyCode) -> Decimal {
        let digits = i64::from(currency.minor_digits());
        Self(self.0.with_scale_round(digits, RoundingMode::HalfUp)).to_decimal()
    }

    /// Renders the canonical contract decimal, truncated to 12 fractional
    /// digits.
    ///
    /// # Panics
    ///
    /// Never for amounts built by this module: they are non-negative, so
    /// their plain rendering satisfies the decimal grammar.
    #[must_use]
    pub fn to_decimal(&self) -> Decimal {
        let text = self.0.with_scale(COST_SCALE).normalized().to_plain_string();
        Decimal::new(&text).expect("non-negative plain decimal text is a gateway decimal")
    }
}

impl From<u128> for GatewayCost {
    /// The exact whole amount `value`, such as a measured byte count.
    fn from(value: u128) -> Self {
        Self(BigDecimal::from(value))
    }
}

impl Add for GatewayCost {
    type Output = Self;

    /// Exact decimal sum; costs never round, so settlement totals match the
    /// attempt costs they add.
    fn add(self, other: Self) -> Self {
        Self(self.0 + other.0)
    }
}

impl std::iter::Sum for GatewayCost {
    /// Adds every amount starting from zero, so an empty iterator totals zero.
    fn sum<I: Iterator<Item = Self>>(iter: I) -> Self {
        iter.fold(Self::zero(), Add::add)
    }
}

/// The price one valuation applies to one model at admission: a tenant
/// pricing version or a catalog revision's entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PricedModel<'a> {
    /// Immutable version label calls record.
    version: &'a str,
    /// Price currency.
    currency: &'a CurrencyCode,
    /// Rates, several per dimension when tiered.
    rates: &'a [GatewayPriceRate],
    /// Whether the price comes from a catalog rather than the tenant.
    catalog: bool,
}

/// One rate lookup for a usage amount.
enum Rate<'r> {
    /// The rate that applies.
    Found(&'r GatewayPriceRate, u64),
    /// No rate names the dimension in a compatible unit.
    Missing,
    /// Rates are tiered by input tokens, and input usage is unknown.
    Unknown,
}

impl<'a> PricedModel<'a> {
    /// Selects the tenant's active entry for `model` with the greatest
    /// `effective_at` not later than `admitted_at`.
    #[must_use]
    pub fn select(
        governance: &'a GatewayGovernancePolicy,
        model: &ModelRef,
        admitted_at: DateTime<Utc>,
    ) -> Option<Self> {
        governance
            .pricing
            .iter()
            .filter(|p| p.active && p.model == *model && p.effective_at <= admitted_at)
            .max_by_key(|p| p.effective_at)
            .map(Self::tenant)
    }

    /// The tenant pricing version `pricing`.
    #[must_use]
    pub fn tenant(pricing: &'a GatewayModelPricing) -> Self {
        Self {
            version: &pricing.version,
            currency: &pricing.currency,
            rates: &pricing.rates,
            catalog: false,
        }
    }

    /// Immutable pricing version label.
    #[must_use]
    pub const fn version(&self) -> &'a str {
        self.version
    }

    /// Pricing currency.
    #[must_use]
    pub const fn currency(&self) -> &'a CurrencyCode {
        self.currency
    }

    /// The rates.
    #[must_use]
    pub const fn rates(&self) -> &'a [GatewayPriceRate] {
        self.rates
    }

    /// Whether the price comes from a catalog rather than the tenant.
    #[must_use]
    pub const fn is_catalog(&self) -> bool {
        self.catalog
    }

    /// Prices `usage`, or `None` when it is empty, an amount lacks a rate,
    /// or a tiered rate needs unknown input usage.
    ///
    /// A rate matches an amount with the same dimension and a unit of
    /// `<n>_<usage unit>` or the usage unit itself, where `n` is `1k` or
    /// `1m`. Of several tiered rates, the one with the greatest
    /// `min_input_tokens` not above the call's `input_tokens` applies. A
    /// subset dimension of [`GATEWAY_USAGE_SUBSETS`] with its own rate is
    /// charged at it and removed from its parent's quantity; a subset
    /// without a rate is already charged within its parent. Nothing is
    /// added twice.
    #[must_use]
    pub fn cost(&self, usage: &[GatewayUsageAmount]) -> Option<GatewayCost> {
        if usage.is_empty() {
            return None;
        }
        let input = usage
            .iter()
            .find(|amount| amount.dimension == "input_tokens" && amount.unit == "tokens")
            .map(|amount| GatewayCost::from_decimal(&amount.quantity));
        let mut charged: Vec<(&GatewayUsageAmount, BigDecimal, &GatewayPriceRate, u64)> =
            Vec::with_capacity(usage.len());
        for amount in usage {
            match self.rate(amount, input.as_ref()) {
                Rate::Found(rate, scale) => charged.push((
                    amount,
                    GatewayCost::from_decimal(&amount.quantity).0,
                    rate,
                    scale,
                )),
                Rate::Missing if subset_parent(&amount.dimension).is_some() => {}
                Rate::Missing | Rate::Unknown => return None,
            }
        }
        let subsets: Vec<(&str, &str, BigDecimal)> = charged
            .iter()
            .filter_map(|(amount, quantity, ..)| {
                subset_parent(&amount.dimension)
                    .map(|parent| (parent, amount.unit.as_str(), quantity.clone()))
            })
            .collect();
        let total = charged
            .into_iter()
            .map(|(amount, mut quantity, rate, scale)| {
                for (parent, unit, part) in &subsets {
                    if *parent == amount.dimension && *unit == amount.unit {
                        quantity -= part;
                    }
                }
                if quantity < BigDecimal::zero() {
                    quantity = BigDecimal::zero();
                }
                GatewayCost(
                    quantity * GatewayCost::from_decimal(&rate.price).0 / BigDecimal::from(scale),
                )
            })
            .sum();
        Some(total)
    }

    /// The rate that applies to `amount` given the call's `input` tokens.
    fn rate(&self, amount: &GatewayUsageAmount, input: Option<&GatewayCost>) -> Rate<'a> {
        let candidates: Vec<(&'a GatewayPriceRate, u64)> = self
            .rates
            .iter()
            .filter(|rate| rate.dimension == amount.dimension)
            .filter_map(|rate| Some((rate, unit_scale(&rate.unit, &amount.unit)?)))
            .collect();
        let Some(&(first, scale)) = candidates.first() else {
            return Rate::Missing;
        };
        if candidates
            .iter()
            .all(|(rate, _)| rate.min_input_tokens.is_none())
        {
            return Rate::Found(first, scale);
        }
        let Some(input) = input else {
            return Rate::Unknown;
        };
        candidates
            .into_iter()
            .filter(|(rate, _)| {
                GatewayCost(BigDecimal::from(rate.min_input_tokens.unwrap_or(0))) <= *input
            })
            .max_by_key(|(rate, _)| rate.min_input_tokens.unwrap_or(0))
            .map_or(Rate::Missing, |(rate, scale)| Rate::Found(rate, scale))
    }
}

/// The parent dimension `dimension` counts a part of, if it is a subset.
pub(crate) fn subset_parent(dimension: &str) -> Option<&'static str> {
    GATEWAY_USAGE_SUBSETS
        .iter()
        .find(|(subset, _)| *subset == dimension)
        .map(|(_, parent)| *parent)
}

/// Billing-relevant properties of one request that determine whether a
/// catalog entry with optional server-side surcharges or price variants
/// can price it exactly.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PricingContext {
    /// Whether the request may incur provider-hosted search surcharges
    /// (such as OpenAI `web_search` or `file_search` tools), or cannot be
    /// proven free of them.
    pub hosted_search_tools: bool,
    /// Whether the request selects a non-default service tier or processing
    /// variant (such as `flex`, `priority`, `fast`, or `batch`).
    pub non_default_variant: bool,
}

impl PricingContext {
    /// Extracts pricing eligibility facts from `is_batch` and `body`.
    ///
    /// Inspects only the `tools` and `service_tier` members of `body` so
    /// canonical bodies stay undecoded when neither is present. Any tool that
    /// is neither a function nor a namespace of functions (or a malformed
    /// `tools` value) conservatively sets `hosted_search_tools`; any batch
    /// call or explicit `service_tier` other than `"default"` conservatively
    /// sets `non_default_variant`.
    #[must_use]
    pub fn from_request(is_batch: bool, body: &RequestJson) -> Self {
        let hosted_search_tools = match body.member("tools") {
            None => false,
            Some(value) if value.is_null() => false,
            Some(tools) => !tools.as_array().is_some_and(|tools| {
                tools.iter().all(|tool| {
                    is_function(tool)
                        || (tool["type"] == "namespace"
                            && tool["tools"]
                                .as_array()
                                .is_some_and(|members| members.iter().all(is_function)))
                })
            }),
        };
        let non_default_variant = is_batch
            || match body.member("service_tier") {
                None => false,
                Some(value) if value.is_null() => false,
                Some(value) => value.as_str() != Some("default"),
            };
        Self {
            hosted_search_tools,
            non_default_variant,
        }
    }
}

/// Whether `tool` declares a function the caller runs, which costs only tokens.
fn is_function(tool: &serde_json::Value) -> bool {
    tool["type"] == "function"
}

/// The prices one valuation consults: the tenant's own versions first, then
/// a catalog revision for models the tenant does not price.
#[derive(Debug, Clone, Copy)]
pub struct PriceBook<'a> {
    /// Tenant governance with its pricing versions.
    governance: &'a GatewayGovernancePolicy,
    /// The tenant's deployments, which name each model's adapter.
    deployments: &'a [PreparedDeployment],
    /// Catalog revision consulted after tenant prices, if any.
    catalog: Option<&'a PriceCatalog>,
}

impl<'a> PriceBook<'a> {
    /// A book over `governance`'s prices and then `catalog`'s entries for
    /// the adapters of `deployments`.
    #[must_use]
    pub const fn new(
        governance: &'a GatewayGovernancePolicy,
        deployments: &'a [PreparedDeployment],
        catalog: Option<&'a PriceCatalog>,
    ) -> Self {
        Self {
            governance,
            deployments,
            catalog,
        }
    }

    /// The price of `model` at `admitted_at` under standard request context:
    /// the tenant's version in force, else the catalog entry for its
    /// deployment's adapter, else `None` (unpriced).
    #[must_use]
    pub fn select(&self, model: &ModelRef, admitted_at: DateTime<Utc>) -> Option<PricedModel<'a>> {
        self.select_for(model, admitted_at, PricingContext::default())
    }

    /// The price of `model` at `admitted_at` for a request described by
    /// `context`: the tenant's version in force, else the catalog entry for
    /// its deployment's adapter when `context` does not invoke an unbilled
    /// surcharge or unresolved price variant, else `None` (unpriced).
    #[must_use]
    pub fn select_for(
        &self,
        model: &ModelRef,
        admitted_at: DateTime<Utc>,
        context: PricingContext,
    ) -> Option<PricedModel<'a>> {
        PricedModel::select(self.governance, model, admitted_at).or_else(|| {
            let deployment = self
                .deployments
                .iter()
                .find(|deployment| deployment.name == model.deployment)?;
            self.catalog?
                .price_for(deployment, model.model.as_str(), admitted_at, context)
        })
    }

    /// What a caller without `gateway:read` may know about the price of
    /// `model` at `now` under standard request context.
    ///
    /// A catalog price is public and shown as an estimate. The tenant's own
    /// version may hold negotiated terms, so only its existence is told.
    #[must_use]
    pub fn disclosed(&self, model: &ModelRef, now: DateTime<Utc>) -> GatewayRates {
        match (self.select(model, now), self.catalog) {
            (Some(price), Some(catalog)) if price.is_catalog() => GatewayRates::ReferenceEstimate {
                revision: price.version().to_owned(),
                as_of: catalog.fetched_at(),
                currency: price.currency().clone(),
                components: price.rates().to_vec(),
            },
            (Some(_), _) => GatewayRates::WorkspacePrivate,
            (None, _) => GatewayRates::Unknown,
        }
    }
}

/// Source name of the supported price catalog.
pub const PRICE_CATALOG_SOURCE: &str = "genai-prices";

/// Why a fetched catalog document is not a usable revision.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PriceCatalogError {
    /// The document is not the catalog's JSON shape.
    #[error("the price catalog document does not decode")]
    Shape,
    /// The document decodes but prices no model.
    #[error("the price catalog prices no model")]
    Empty,
}

/// One validated revision of the genai-prices catalog, in USD.
///
/// Only plain and tiered per-million-token prices for known usage
/// dimensions, with optional start-date conditions, are supported. A model
/// whose matching entry uses any other condition or price kind stays
/// unpriced rather than approximated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PriceCatalog {
    /// Content revision of the document.
    revision: String,
    /// Version label calls record: `catalog:<revision>`.
    version: String,
    /// When the document was fetched.
    fetched_at: DateTime<Utc>,
    /// Catalog currency.
    currency: CurrencyCode,
    /// Priced providers by catalog provider id.
    providers: Vec<(String, Vec<CatalogModel>)>,
}

/// One parsed genai-prices rate set and whether it carries optional
/// hosted-search surcharges that apply only to requests using hosted search
/// tools.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CatalogRateSet {
    /// Supported per-million-token rates.
    rates: Vec<GatewayPriceRate>,
    /// True when the catalog entry declares optional hosted-search surcharges
    /// (`web_searches_kcount` / `storage_searches_kcount`).
    has_hosted_search_surcharges: bool,
}

/// A model's catalog rates, each with the start date it applies from, or
/// `None` for rates with no start date.
type DatedRates = Vec<(Option<DateTime<Utc>>, CatalogRateSet)>;

/// One catalog model entry.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CatalogModel {
    /// Model-name predicate.
    matcher: Clause,
    /// Supported rates, or `None` when any price condition or kind is
    /// unsupported.
    prices: Option<DatedRates>,
    /// True when the model declares non-empty `price_variants` (such as
    /// `flex`, `priority`, `fast`, or `batch`), so non-default request
    /// variants stay unpriced until variant selection is wired.
    has_price_variants: bool,
}

/// A genai-prices model-name predicate.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Clause {
    /// Exact name.
    Equals(String),
    /// Name prefix.
    StartsWith(String),
    /// Name suffix.
    EndsWith(String),
    /// Name substring.
    Contains(String),
    /// Any clause.
    Or(Vec<Clause>),
    /// Every clause.
    And(Vec<Clause>),
    /// An unsupported predicate, such as a regex, which never matches.
    Never,
}

impl Clause {
    /// Decodes one predicate object.
    fn parse(value: &serde_json::Value) -> Self {
        let Some((kind, operand)) = value.as_object().and_then(|object| object.iter().next())
        else {
            return Self::Never;
        };
        let text = || operand.as_str().map(str::to_ascii_lowercase);
        let all = || {
            operand
                .as_array()
                .map(|clauses| clauses.iter().map(Self::parse).collect())
        };
        match kind.as_str() {
            "equals" => text().map_or(Self::Never, Self::Equals),
            "starts_with" => text().map_or(Self::Never, Self::StartsWith),
            "ends_with" => text().map_or(Self::Never, Self::EndsWith),
            "contains" => text().map_or(Self::Never, Self::Contains),
            "or" => all().map_or(Self::Never, Self::Or),
            "and" => all().map_or(Self::Never, Self::And),
            _ => Self::Never,
        }
    }

    /// Whether lowercase `name` satisfies the predicate.
    fn matches(&self, name: &str) -> bool {
        match self {
            Self::Equals(value) => name == value,
            Self::StartsWith(value) => name.starts_with(value.as_str()),
            Self::EndsWith(value) => name.ends_with(value.as_str()),
            Self::Contains(value) => name.contains(value.as_str()),
            Self::Or(clauses) => clauses.iter().any(|clause| clause.matches(name)),
            Self::And(clauses) => clauses.iter().all(|clause| clause.matches(name)),
            Self::Never => false,
        }
    }
}

/// The genai-prices price keys Wyrd supports and the usage dimension each
/// prices per million tokens.
const CATALOG_DIMENSIONS: [(&str, &str); 6] = [
    ("input_mtok", "input_tokens"),
    ("output_mtok", "output_tokens"),
    ("cache_read_mtok", "cache_read_input_tokens"),
    ("cache_write_mtok", "cache_write_input_tokens"),
    ("input_audio_mtok", "audio_input_tokens"),
    ("output_audio_mtok", "audio_output_tokens"),
];

/// Optional server-side search surcharge keys declared in genai-prices v2.
///
/// Unlike mandatory per-request fees such as `requests_kcount`, these apply
/// only when a request invokes provider-hosted search tools. Calls proven free
/// of hosted search tools remain exact-priced on token rates; calls that may
/// invoke hosted search stay unpriced (`None`).
const OPTIONAL_SEARCH_SURCHARGE_KEYS: [&str; 2] =
    ["web_searches_kcount", "storage_searches_kcount"];

impl PriceCatalog {
    /// Validates and parses one fetched genai-prices `document` as
    /// `revision`, fetched at `fetched_at`.
    ///
    /// The document is a JSON array of providers, each with an `id` and
    /// `models`; each model has a `match` predicate and `prices`, either one
    /// price set or a list of `{constraint?, prices}` entries.
    ///
    /// # Errors
    ///
    /// Returns [`PriceCatalogError::Shape`] when the document is not that
    /// shape, the revision is not bounded text, and
    /// [`PriceCatalogError::Empty`] when no model has a supported price.
    pub fn parse(
        document: &[u8],
        revision: &str,
        fetched_at: DateTime<Utc>,
    ) -> Result<Self, PriceCatalogError> {
        let value: serde_json::Value =
            serde_json::from_slice(document).map_err(|_| PriceCatalogError::Shape)?;
        let version = format!("catalog:{revision}");
        if revision.is_empty() || version.len() > 128 || !revision.is_ascii() {
            return Err(PriceCatalogError::Shape);
        }
        let providers = value
            .as_array()
            .ok_or(PriceCatalogError::Shape)?
            .iter()
            .map(|provider| {
                let id = provider
                    .get("id")
                    .and_then(serde_json::Value::as_str)
                    .ok_or(PriceCatalogError::Shape)?;
                let models = provider
                    .get("models")
                    .and_then(serde_json::Value::as_array)
                    .ok_or(PriceCatalogError::Shape)?
                    .iter()
                    .map(|model| {
                        let matcher = model.get("match").ok_or(PriceCatalogError::Shape)?;
                        let prices = model.get("prices").ok_or(PriceCatalogError::Shape)?;
                        let has_price_variants = model
                            .get("price_variants")
                            .and_then(serde_json::Value::as_array)
                            .is_some_and(|variants| !variants.is_empty());
                        Ok(CatalogModel {
                            matcher: Clause::parse(matcher),
                            prices: catalog_prices(prices),
                            has_price_variants,
                        })
                    })
                    .collect::<Result<Vec<_>, PriceCatalogError>>()?;
                Ok((id.to_owned(), models))
            })
            .collect::<Result<Vec<_>, PriceCatalogError>>()?;
        if !providers
            .iter()
            .flat_map(|(_, models)| models)
            .any(|model| model.prices.is_some())
        {
            return Err(PriceCatalogError::Empty);
        }
        Ok(Self {
            revision: revision.to_owned(),
            version,
            fetched_at,
            currency: CurrencyCode::new("USD").map_err(|_| PriceCatalogError::Shape)?,
            providers,
        })
    }

    /// Content revision.
    #[must_use]
    pub fn revision(&self) -> &str {
        &self.revision
    }

    /// When the revision was fetched.
    #[must_use]
    pub const fn fetched_at(&self) -> DateTime<Utc> {
        self.fetched_at
    }

    /// The catalog price of `model` on `deployment` at `admitted_at`
    /// under standard request context, or `None` when its provider has no
    /// catalog prices, no entry matches, or the matching entry is
    /// unsupported.
    ///
    /// The first matching entry of the catalog provider applies; of its
    /// prices, the last whose start date has passed, as genai-prices
    /// specifies.
    #[must_use]
    pub fn price(
        &self,
        deployment: &PreparedDeployment,
        model: &str,
        admitted_at: DateTime<Utc>,
    ) -> Option<PricedModel<'_>> {
        self.price_for(deployment, model, admitted_at, PricingContext::default())
    }

    /// The catalog price of `model` on `deployment` at `admitted_at` for
    /// `context`, or `None` when its provider has no catalog prices, no entry
    /// matches, the matching entry is unsupported, or `context` triggers an
    /// optional hosted-search surcharge or unresolved price variant.
    #[must_use]
    pub fn price_for(
        &self,
        deployment: &PreparedDeployment,
        model: &str,
        admitted_at: DateTime<Utc>,
        context: PricingContext,
    ) -> Option<PricedModel<'_>> {
        let provider = deployment.provider().catalog_id()?;
        let name = model.to_ascii_lowercase();
        let (_, models) = self.providers.iter().find(|(id, _)| id == provider)?;
        let entry = models.iter().find(|entry| entry.matcher.matches(&name))?;
        if entry.has_price_variants && context.non_default_variant {
            return None;
        }
        let rate_set = entry
            .prices
            .as_ref()?
            .iter()
            .rev()
            .find(|(from, _)| from.is_none_or(|from| from <= admitted_at))
            .map(|(_, rate_set)| rate_set)?;
        if rate_set.has_hosted_search_surcharges && context.hosted_search_tools {
            return None;
        }
        Some(PricedModel {
            version: &self.version,
            currency: &self.currency,
            rates: &rate_set.rates,
            catalog: true,
        })
    }
}

/// Supported rates of one model's `prices`, or `None` when any entry uses an
/// unsupported condition or price kind.
fn catalog_prices(prices: &serde_json::Value) -> Option<DatedRates> {
    let Some(entries) = prices.as_array() else {
        return Some(vec![(None, catalog_rates(prices)?)]);
    };
    entries
        .iter()
        .map(|entry| {
            let from = match entry.get("constraint") {
                None | Some(serde_json::Value::Null) => None,
                Some(constraint) => {
                    let date = constraint.get("start_date")?.as_str()?;
                    if constraint.as_object()?.len() != 1 {
                        return None;
                    }
                    Some(
                        chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d")
                            .ok()?
                            .and_hms_opt(0, 0, 0)?
                            .and_utc(),
                    )
                }
            };
            Some((from, catalog_rates(entry.get("prices")?)?))
        })
        .collect()
}

/// Rates of one genai-prices price set, or `None` when it names an
/// unsupported mandatory key or a malformed price. A tier starting at `start`
/// applies to calls whose input exceeds `start` tokens.
fn catalog_rates(set: &serde_json::Value) -> Option<CatalogRateSet> {
    let rate = |dimension: &str, price: &serde_json::Value, min| {
        Some(GatewayPriceRate {
            dimension: dimension.to_owned(),
            unit: "1m_tokens".to_owned(),
            price: catalog_decimal(price)?,
            min_input_tokens: min,
        })
    };
    let mut rates = Vec::new();
    let mut has_hosted_search_surcharges = false;
    for (key, price) in set.as_object()? {
        if OPTIONAL_SEARCH_SURCHARGE_KEYS.contains(&key.as_str()) {
            // Validate the surcharge shape so malformed documents are still rejected.
            if price.is_number() {
                catalog_decimal(price)?;
            } else {
                catalog_decimal(price.get("base")?)?;
            }
            has_hosted_search_surcharges = true;
            continue;
        }
        let (_, dimension) = CATALOG_DIMENSIONS.iter().find(|(name, _)| name == key)?;
        if price.is_number() {
            rates.push(rate(dimension, price, None)?);
            continue;
        }
        rates.push(rate(dimension, price.get("base")?, None)?);
        for tier in price.get("tiers")?.as_array()? {
            let start = tier.get("start")?.as_u64()?;
            rates.push(rate(
                dimension,
                tier.get("price")?,
                Some(start.checked_add(1)?),
            )?);
        }
    }
    (!rates.is_empty()).then_some(CatalogRateSet {
        rates,
        has_hosted_search_surcharges,
    })
}

/// The exact non-negative decimal of a JSON number price.
fn catalog_decimal(price: &serde_json::Value) -> Option<Decimal> {
    let number = price.as_number()?;
    let exact = BigDecimal::from_str(&number.to_string()).ok()?;
    if exact < BigDecimal::zero() {
        return None;
    }
    Decimal::new(&exact.normalized().to_plain_string()).ok()
}

/// Divisor turning a usage quantity in `usage_unit` into billing `rate_unit`s.
fn unit_scale(rate_unit: &str, usage_unit: &str) -> Option<u64> {
    if rate_unit == usage_unit {
        return Some(1);
    }
    let (prefix, base) = rate_unit.split_once('_')?;
    (base == usage_unit).then_some(())?;
    match prefix {
        "1k" => Some(1_000),
        "1m" => Some(1_000_000),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Parses a governance document.
    fn governance(value: serde_json::Value) -> GatewayGovernancePolicy {
        serde_json::from_value(value).expect("governance decodes")
    }

    /// An unauthenticated deployment of `adapter`.
    fn served(adapter: serde_json::Value) -> PreparedDeployment {
        serde_json::from_value(json!({"name": "dep", "adapter": adapter, "auth": "none"}))
            .expect("deployment decodes")
    }

    /// Builds usage amounts from `(dimension, unit, quantity)`.
    fn usage(items: &[(&str, &str, &str)]) -> Vec<GatewayUsageAmount> {
        items
            .iter()
            .map(|(dimension, unit, quantity)| GatewayUsageAmount {
                dimension: (*dimension).to_owned(),
                unit: (*unit).to_owned(),
                quantity: Decimal::new(quantity).expect("quantity"),
            })
            .collect()
    }

    /// A whole quantity priced per unit multiplies exactly, and a repeating
    /// quotient renders truncated to 12 fractional digits, never rounded.
    ///
    /// # Panics
    /// Panics when a product or its rendering differs.
    #[test]
    fn scaled_amounts_are_exact_and_render_truncated() {
        let per = |value: u128| NonZeroU128::new(value).expect("nonzero divisor");
        let rate = GatewayCost::parse("0.25").expect("rate");
        assert_eq!(
            GatewayCost::from(1_073_741_824 * 3)
                .mul_div(&rate, per(1_073_741_824))
                .to_decimal()
                .as_str(),
            "0.75"
        );
        assert_eq!(
            GatewayCost::from(2)
                .mul_div(&GatewayCost::from(1), per(3))
                .to_decimal()
                .as_str(),
            "0.666666666666"
        );
        assert!(
            GatewayCost::from(7)
                .mul_div(&GatewayCost::zero(), per(9))
                .is_zero()
        );
    }

    /// The latest active effective entry prices usage exactly, and missing
    /// rates, unit mismatches, or absent usage stay unknown.
    #[test]
    fn pricing_selects_latest_active_entry_and_keeps_unknown_null() {
        let model = ModelRef::from_projection("openai/gpt-4o").expect("model");
        let policy = governance(json!({
            "limits": [], "budgets": [], "unknown_cost": "allow_unpriced",
            "pricing": [
                {"model": model, "version": "v1", "currency": "USD", "effective_at": "2026-01-01T00:00:00Z", "active": true,
                 "rates": [{"dimension": "input_tokens", "unit": "1m_tokens", "price": "2.5"}]},
                {"model": model, "version": "v2", "currency": "USD", "effective_at": "2026-06-01T00:00:00Z", "active": true,
                 "rates": [{"dimension": "input_tokens", "unit": "1m_tokens", "price": "3"},
                           {"dimension": "output_tokens", "unit": "1k_tokens", "price": "0.01"}]},
                {"model": model, "version": "v3", "currency": "USD", "effective_at": "2026-08-01T00:00:00Z", "active": false,
                 "rates": [{"dimension": "input_tokens", "unit": "1m_tokens", "price": "9"}]},
            ]
        }));
        let at = |value: &str| value.parse::<DateTime<Utc>>().expect("timestamp");

        assert_eq!(
            PricedModel::select(&policy, &model, at("2025-12-31T00:00:00Z")),
            None
        );
        let v1 = PricedModel::select(&policy, &model, at("2026-03-01T00:00:00Z")).expect("v1");
        assert_eq!(v1.version(), "v1");
        let v2 = PricedModel::select(&policy, &model, at("2026-09-01T00:00:00Z")).expect("v2");
        assert_eq!(v2.version(), "v2", "inactive v3 is never selected");

        let cost = v2
            .cost(&usage(&[
                ("input_tokens", "tokens", "1000"),
                ("output_tokens", "tokens", "500"),
            ]))
            .expect("priced");
        assert_eq!(cost.to_decimal().as_str(), "0.008");
        assert_eq!(v1.cost(&usage(&[("output_tokens", "tokens", "1")])), None);
        assert_eq!(
            v2.cost(&usage(&[("input_tokens", "characters", "1")])),
            None
        );
        assert_eq!(v2.cost(&[]), None);

        let total: GatewayCost = [cost.clone(), cost.clone()].into_iter().sum();
        assert_eq!(total.to_decimal().as_str(), "0.016");
        assert!(cost.saturating_sub(&total).is_zero());
        assert_eq!(total.saturating_sub(&cost), cost);
        assert_eq!(
            GatewayCost::parse("1.500000")
                .expect("parses")
                .to_decimal()
                .as_str(),
            "1.5"
        );
    }

    /// A priced subset is charged at its own rate and removed from its
    /// parent; an unpriced subset stays inside its parent; tiers follow the
    /// call's input tokens and are unknown without them.
    #[test]
    fn subsets_are_never_double_charged_and_tiers_follow_input() {
        let rates: Vec<GatewayPriceRate> = serde_json::from_value(json!([
            {"dimension": "input_tokens", "unit": "1m_tokens", "price": "2"},
            {"dimension": "input_tokens", "unit": "1m_tokens", "price": "4", "min_input_tokens": 1001},
            {"dimension": "output_tokens", "unit": "1m_tokens", "price": "10"},
            {"dimension": "cache_read_input_tokens", "unit": "1m_tokens", "price": "1"},
        ]))
        .expect("rates");
        let currency = CurrencyCode::new("USD").expect("currency");
        let price = PricedModel {
            version: "v1",
            currency: &currency,
            rates: &rates,
            catalog: false,
        };
        let cost = |items: &[(&str, &str, &str)]| {
            price
                .cost(&usage(items))
                .map(|cost| cost.to_decimal().as_str().to_owned())
        };

        // 600 uncached input at 2, 400 cached at 1, 100 output at 10.
        assert_eq!(
            cost(&[
                ("input_tokens", "tokens", "1000"),
                ("cache_read_input_tokens", "tokens", "400"),
                ("output_tokens", "tokens", "100"),
            ])
            .as_deref(),
            Some("0.0026")
        );
        // Reasoning has no rate, so it is already inside output.
        assert_eq!(
            cost(&[
                ("output_tokens", "tokens", "100"),
                ("reasoning_output_tokens", "tokens", "60"),
            ])
            .as_deref(),
            Some("0.001")
        );
        // Above the tier threshold the whole input is charged at 4.
        assert_eq!(
            cost(&[("input_tokens", "tokens", "2000")]).as_deref(),
            Some("0.008")
        );
        // A tiered dimension with no input usage is unknown, never zero.
        assert_eq!(
            cost(&[("output_tokens", "tokens", "1")]).as_deref(),
            Some("0.00001")
        );
        let tiered_output: Vec<GatewayPriceRate> = serde_json::from_value(json!([
            {"dimension": "output_tokens", "unit": "1m_tokens", "price": "1"},
            {"dimension": "output_tokens", "unit": "1m_tokens", "price": "2", "min_input_tokens": 10},
        ]))
        .expect("rates");
        let tiered = PricedModel {
            rates: &tiered_output,
            ..price
        };
        assert_eq!(
            tiered.cost(&usage(&[("output_tokens", "tokens", "5")])),
            None
        );
    }

    /// Catalog of revision `abc` with supported, tiered, and unsupported
    /// entries.
    fn catalog() -> PriceCatalog {
        let document = json!([
            {"id": "openai", "name": "OpenAI", "api_pattern": "x", "models": [
                {"id": "gpt-4o", "match": {"or": [{"equals": "gpt-4o"}, {"starts_with": "gpt-4o-2024"}]},
                 "prices": [
                    {"prices": {"input_mtok": 5, "output_mtok": 15}},
                    {"constraint": {"start_date": "2026-01-01"},
                     "prices": {"input_mtok": 2.5, "cache_read_mtok": 1.25, "output_mtok": 10}}
                 ]},
                {"id": "o-timed", "match": {"equals": "o-timed"},
                 "prices": [{"constraint": {"start_time": "08:00:00", "end_time": "12:00:00"}, "prices": {"input_mtok": 1}}]},
                {"id": "o-requests", "match": {"equals": "o-requests"},
                 "prices": {"input_mtok": 1, "requests_kcount": 3}},
                {"id": "o-regex", "match": {"regex": "o-regex.*"}, "prices": {"input_mtok": 1}}
            ]},
            {"id": "google", "name": "Google", "api_pattern": "x", "models": [
                {"id": "gemini", "match": {"starts_with": "gemini-2.5-pro"},
                 "prices": {"input_mtok": {"base": 1.25, "tiers": [{"start": 200_000, "price": 2.5}]}, "output_mtok": 10}}
            ]}
        ]);
        let fetched = "2026-11-01T00:00:00Z"
            .parse::<DateTime<Utc>>()
            .expect("time");
        PriceCatalog::parse(document.to_string().as_bytes(), "abc", fetched).expect("catalog")
    }

    /// The catalog prices adapters' models by match clause and start date and
    /// leaves unsupported conditions and price kinds unpriced.
    #[test]
    fn catalog_prices_supported_entries() {
        let catalog = catalog();
        assert_eq!(catalog.revision(), "abc");
        let at = |value: &str| value.parse::<DateTime<Utc>>().expect("timestamp");
        let now = at("2026-11-25T00:00:00Z");

        let gpt = catalog
            .price(&served(json!("openai")), "GPT-4o", now)
            .expect("gpt-4o priced");
        assert_eq!(gpt.version(), "catalog:abc");
        assert!(gpt.is_catalog());
        assert_eq!(gpt.currency().as_str(), "USD");
        assert_eq!(
            gpt.cost(&usage(&[("input_tokens", "tokens", "1000000")]))
                .expect("cost")
                .to_decimal()
                .as_str(),
            "2.5"
        );
        let before = catalog
            .price(
                &served(json!("openai")),
                "gpt-4o-2024-08-06",
                at("2025-06-01T00:00:00Z"),
            )
            .expect("earlier price");
        assert_eq!(
            before
                .cost(&usage(&[("input_tokens", "tokens", "1000000")]))
                .expect("cost")
                .to_decimal()
                .as_str(),
            "5"
        );
        for unsupported in ["o-timed", "o-requests", "o-regex", "unknown"] {
            assert_eq!(
                catalog.price(&served(json!("openai")), unsupported, now),
                None
            );
        }
        assert_eq!(catalog.price(&served(json!("jev")), "gpt-4o", now), None);
        assert_eq!(
            catalog.price(&served(json!("anthropic")), "gpt-4o", now),
            None
        );

        let compatible = json!({"openai_compatible": {"base_url": "https://acme.example/v1"}});
        assert_eq!(
            catalog.price(&served(compatible), "gpt-4o", now),
            None,
            "a compatible endpoint never inherits an OpenAI price"
        );

        let gemini = catalog
            .price(&served(json!("gemini")), "gemini-2.5-pro", now)
            .expect("gemini priced");
        assert_eq!(
            gemini
                .cost(&usage(&[("input_tokens", "tokens", "300000")]))
                .expect("cost")
                .to_decimal()
                .as_str(),
            "0.75"
        );

        let vertex = json!({"vertex": {"project": "acme", "location": "us-central1"}});
        assert_eq!(
            catalog.price(&served(vertex), "gemini-2.5-pro", now),
            Some(gemini)
        );
    }

    /// `DeepSeek` is priced by its own catalog entries, cached input at its own
    /// rate and counted once; a tenant's endpoint of that name inherits none,
    /// and an entry priced by time of day stays unpriced.
    ///
    /// # Panics
    /// Panics when a price applies elsewhere or a cost differs.
    #[test]
    fn deepseek_is_priced_from_its_own_entries_only() {
        let now = "2026-11-25T02:00:00Z"
            .parse::<DateTime<Utc>>()
            .expect("time");
        let prices = json!({"input_mtok": 0.15, "cache_read_mtok": 0.003, "output_mtok": 0.6});
        let peak = json!({"input_mtok": 0.3, "cache_read_mtok": 0.006, "output_mtok": 1.2});
        let parsed = |prices: serde_json::Value| {
            let document = json!([
                {"id": "openai", "models": [{"id": "x", "match": {"equals": "x"}, "prices": {"input_mtok": 1}}]},
                {"id": "deepseek", "models": [
                    {"id": "deepseek-flash", "match": {"equals": "deepseek-flash"}, "prices": prices},
                ]},
            ]);
            PriceCatalog::parse(document.to_string().as_bytes(), "abc", now).expect("catalog")
        };
        let plain = parsed(prices.clone());
        let builtin = served(json!("deepseek"));
        let cost = plain
            .price(&builtin, "deepseek-flash", now)
            .expect("priced")
            .cost(&usage(&[
                ("input_tokens", "tokens", "1000000"),
                ("output_tokens", "tokens", "1000000"),
                ("cache_read_input_tokens", "tokens", "400000"),
                ("reasoning_output_tokens", "tokens", "900000"),
            ]))
            .expect("cost");
        // 600k at 0.15, 400k at 0.003 and 1M output at 0.6, all per million.
        assert_eq!(cost.to_decimal().as_str(), "0.6912");
        assert_eq!(plain.price(&builtin, "deepseek-flash-2", now), None);
        let compatible = json!({"openai_compatible": {"base_url": "https://api.deepseek.com"}});
        assert_eq!(
            plain.price(&served(compatible), "deepseek-flash", now),
            None
        );

        let scheduled = parsed(json!([
            {"prices": prices},
            {"constraint": {"start_time": "01:00:00Z", "end_time": "04:00:00Z"}, "prices": peak},
        ]));
        assert_eq!(scheduled.price(&builtin, "deepseek-flash", now), None);
    }

    /// Grok is priced by xAI's own catalog entries, whole calls at the higher tier
    /// once their input reaches it. The same model offered by Google or another
    /// reseller, listed first here, prices no direct call.
    ///
    /// # Panics
    /// Panics when another supplier's price applies or a cost differs.
    #[test]
    fn grok_is_priced_from_its_own_entries_only() {
        let now = "2026-12-31T02:00:00Z"
            .parse::<DateTime<Utc>>()
            .expect("time");
        let resold = |id: &str| {
            json!({"id": id, "models": [{"id": "grok-4.7", "match": {"equals": "grok-4.7"},
                "prices": {"input_mtok": 1000, "output_mtok": 1000}}]})
        };
        let tiered =
            |base: f64| json!({"base": base, "tiers": [{"start": 199_999, "price": base * 2.0}]});
        let own = json!({"id": "x-ai", "models": [{"id": "grok-4.7",
            "match": {"or": [{"equals": "grok-4.7"}, {"equals": "grok-4.7-latest"}]},
            "prices": {"input_mtok": tiered(2.0), "cache_read_mtok": tiered(0.5),
                "output_mtok": tiered(6.0)}}]});
        let parsed = |document: serde_json::Value| {
            PriceCatalog::parse(document.to_string().as_bytes(), "abc", now).expect("catalog")
        };
        let grok = served(json!("grok"));
        let resellers = parsed(json!([resold("google"), resold("openrouter")]));
        assert_eq!(resellers.price(&grok, "grok-4.7", now), None);

        let all = parsed(json!([resold("google"), own, resold("openrouter")]));
        let price = all.price(&grok, "grok-4.7", now).expect("priced");
        for (input, cached, cost) in [
            // 60k at 2, 40k at 0.5 and 10k output at 6, all per million.
            ("100000", "40000", "0.2"),
            // 160k at 4, 40k at 1 and 10k output at 12.
            ("200000", "40000", "0.8"),
        ] {
            let used = usage(&[
                ("input_tokens", "tokens", input),
                ("output_tokens", "tokens", "10000"),
                ("cache_read_input_tokens", "tokens", cached),
                ("reasoning_output_tokens", "tokens", "9000"),
            ]);
            let charged = price.cost(&used).expect("cost");
            assert_eq!(charged.to_decimal().as_str(), cost, "{input}");
        }
        assert_eq!(all.price(&grok, "grok-4.7-fast", now), None);
        let compatible = json!({"openai_compatible": {"base_url": "https://api.grok.com/v1"}});
        assert_eq!(all.price(&served(compatible), "grok-4.7", now), None);
    }

    /// Mistral and Meta are priced by their own catalog entries only. The
    /// document copies the published ones: `mistral-large-4` names the served
    /// identifier in its match rule, and Google lists a model of Meta's name at
    /// its own price.
    ///
    /// # Panics
    /// Panics when an entry applies outside its rule or its supplier, or a cost
    /// differs.
    #[test]
    fn mistral_and_meta_are_priced_by_their_own_match_rules() {
        let at = |text: &str| text.parse::<DateTime<Utc>>().expect("time");
        let now = at("2026-12-31T00:00:00Z");
        let document = json!([
            {"id": "google", "models": [{"id": "muse-spark-1.3",
                "match": {"or": [{"equals": "muse-spark-1.3"}, {"ends_with": "/muse-spark-1.3"}]},
                "prices": {"input_mtok": 7, "output_mtok": 9}}]},
            {"id": "meta", "models": [{"id": "muse-spark-1.3",
                "match": {"equals": "muse-spark-1.3"},
                "prices": {"input_mtok": 1.25, "cache_read_mtok": 0.15, "output_mtok": 4.25,
                    "web_searches_kcount": 2.5}}]},
            {"id": "mistral", "models": [
                {"id": "mistral-large-2512", "match": {"equals": "mistral-large-2512"},
                    "prices": {"input_mtok": 0.5, "output_mtok": 1.5}},
                {"id": "mistral-large-4",
                    "match": {"or": [{"equals": "mistral-large-4"}, {"equals": "mistral-large-4-0"}]},
                    "prices": [
                        {"prices": {"input_mtok": 0.68, "cache_read_mtok": 0.07, "output_mtok": 2.09}},
                        {"constraint": {"start_date": "2026-10-20"},
                            "prices": {"input_mtok": 1.36, "cache_read_mtok": 0.14, "output_mtok": 4.18}},
                        {"constraint": {"start_date": "2026-10-29"},
                            "prices": {"input_mtok": 0.7, "cache_read_mtok": 0.07, "output_mtok": 2.1}},
                    ],
                    "price_variants": [{"when": {"processing": "batch"}, "prices": {"input_mtok": 0.35}}]},
            ]},
        ]);
        let catalog = PriceCatalog::parse(document.to_string().as_bytes(), "abc", now);
        let catalog = catalog.expect("catalog");
        let turn = usage(&[
            ("input_tokens", "tokens", "1000000"),
            ("output_tokens", "tokens", "1000000"),
            ("cache_read_input_tokens", "tokens", "400000"),
        ]);
        let cost = |adapter: &str, model: &str, when| {
            let price = catalog.price(&served(json!(adapter)), model, when)?;
            Some(price.cost(&turn)?.to_decimal().as_str().to_owned())
        };
        // 600k input, 400k cached and 1M output, at the rates in force.
        for (adapter, model, when, expected) in [
            ("mistral", "mistral-large-4-0", now, Some("2.548")),
            ("mistral", "mistral-large-4", now, Some("2.548")),
            (
                "mistral",
                "mistral-large-4-0",
                at("2026-10-21T00:00:00Z"),
                Some("5.052"),
            ),
            ("mistral", "mistral-large-4-1", now, None),
            ("mistral", "mistral-large-4-0-fast", now, None),
            ("mistral", "mistral-large-40", now, None),
            ("mistral", "mistral-large", now, None),
            ("mistral", "muse-spark-1.3", now, None),
            ("meta", "muse-spark-1.3", now, Some("5.06")),
            ("meta", "vendor/muse-spark-1.3", now, None),
            ("meta", "muse-spark-1.3-contributor", now, None),
            ("meta", "mistral-large-4-0", now, None),
            ("gemini", "muse-spark-1.3", now, Some("16")),
        ] {
            assert_eq!(
                cost(adapter, model, when).as_deref(),
                expected,
                "{adapter} {model}"
            );
        }
        for (name, url) in [
            ("mistral-large-4-0", "https://api.mistral.ai/v1"),
            ("muse-spark-1.3", "https://api.meta.ai/v1"),
        ] {
            let own = served(json!({"openai_compatible": {"base_url": url}}));
            assert_eq!(catalog.price(&own, name, now), None, "{url}");
        }

        // Without a Meta entry, Google's never stands in, nor the reverse.
        let without = |supplier: &str| {
            let mut document = document.clone();
            let providers = document.as_array_mut().expect("providers");
            providers.retain(|provider| provider["id"] != supplier);
            PriceCatalog::parse(document.to_string().as_bytes(), "abc", now).expect("catalog")
        };
        for (missing, adapter) in [("meta", "meta"), ("google", "gemini")] {
            let price = without(missing);
            let price = price.price(&served(json!(adapter)), "muse-spark-1.3", now);
            assert_eq!(price, None, "{adapter}");
        }
    }

    /// A tenant price wins over the catalog, which prices the models the tenant
    /// does not; a document without usable entries is no catalog.
    #[test]
    fn tenant_prices_win_over_the_catalog() {
        let catalog = catalog();
        let now = "2026-11-25T00:00:00Z"
            .parse::<DateTime<Utc>>()
            .expect("time");
        let deployments: Vec<PreparedDeployment> = serde_json::from_value(json!([
            {"name": "openai", "adapter": "openai", "auth": "none"}
        ]))
        .expect("deployments decode");
        let model = ModelRef::from_projection("openai/gpt-4o").expect("model");
        let tenant = governance(json!({
            "limits": [], "budgets": [], "unknown_cost": "allow_unpriced",
            "pricing": [{"model": model, "version": "mine", "currency": "EUR", "effective_at": "2026-01-01T00:00:00Z",
                         "active": true, "rates": [{"dimension": "input_tokens", "unit": "1m_tokens", "price": "1"}]}]
        }));
        let empty = governance(
            json!({"limits": [], "budgets": [], "unknown_cost": "allow_unpriced", "pricing": []}),
        );
        assert_eq!(
            PriceBook::new(&tenant, &deployments, Some(&catalog))
                .select(&model, now)
                .map(|price| price.version()),
            Some("mine")
        );
        assert_eq!(
            PriceBook::new(&empty, &deployments, Some(&catalog))
                .select(&model, now)
                .map(|price| price.version()),
            Some("catalog:abc")
        );
        assert_eq!(
            PriceBook::new(&empty, &deployments, None).select(&model, now),
            None
        );

        assert_eq!(
            PriceCatalog::parse(b"{}", "abc", now),
            Err(PriceCatalogError::Shape)
        );
        assert_eq!(
            PriceCatalog::parse(br#"[{"id":"openai","models":[]}]"#, "abc", now),
            Err(PriceCatalogError::Empty)
        );
    }

    /// A namespace of functions costs only tokens, so it is priced like the
    /// functions themselves; one that holds anything else, or lists nothing
    /// readable, may carry a surcharge.
    #[test]
    fn only_namespaces_of_functions_are_free_of_hosted_surcharges() {
        let hosted = |member: serde_json::Value| {
            let body = RequestJson::from(json!({
                "tools": [
                    {"type": "function", "name": "exec_command"},
                    {"type": "namespace", "name": "crm", "description": "d", "tools": member}
                ]
            }));
            PricingContext::from_request(false, &body).hosted_search_tools
        };

        assert!(!hosted(json!([{"type": "function", "name": "lookup"}])));
        assert!(hosted(json!([
            {"type": "function", "name": "lookup"},
            {"type": "web_search"}
        ])));
        assert!(hosted(json!(null)));
    }

    /// Representative genai-prices v2 entries with optional search surcharges
    /// and price variants price ordinary function-tool calls exactly while
    /// keeping hosted-search, non-default service_tier, batch, and mandatory
    /// per-request fee entries unpriced.
    #[test]
    fn v2_catalog_prices_ordinary_requests_and_gates_search_and_variants() {
        let fetched = Utc::now();
        let document = json!([
            {"id": "openai", "models": [
                {"id": "gpt-6-luna",
                 "match": {"or": [{"equals": "gpt-6-luna"}, {"regex": r"^gpt-6-luna-\d{4}-\d{2}-\d{2}$"}]},
                 "prices": {
                     "input_mtok": {"base": 0.1, "tiers": [{"start": 272_000, "price": 0.2}]},
                     "cache_write_mtok": {"base": 0.125, "tiers": [{"start": 272_000, "price": 0.25}]},
                     "cache_read_mtok": {"base": 0.01, "tiers": [{"start": 272_000, "price": 0.02}]},
                     "output_mtok": {"base": 0.5, "tiers": [{"start": 272_000, "price": 0.75}]},
                     "web_searches_kcount": 10,
                     "storage_searches_kcount": 2.5
                 },
                 "price_variants": [
                     {"when": {"service_tier": "default"}, "prices": {}},
                     {"when": {"service_tier": "priority"}, "prices": {"input_mtok": 0.2, "output_mtok": 1.0}}
                 ]},
                {"id": "o-requests",
                 "match": {"equals": "o-requests"},
                 "prices": {"input_mtok": 1, "requests_kcount": 3}}
            ]}
        ]);
        let catalog =
            PriceCatalog::parse(document.to_string().as_bytes(), "v2rev", fetched).expect("v2");

        // Ordinary function-tool request: priced exactly.
        let ordinary_body = RequestJson::from(json!({
            "model": "gpt-6-luna",
            "tools": [{"type": "function", "name": "wyrd_tool", "parameters": {}}]
        }));
        let ordinary_ctx = PricingContext::from_request(false, &ordinary_body);
        assert_eq!(ordinary_ctx, PricingContext::default());
        let priced = catalog
            .price_for(
                &served(json!("openai")),
                "gpt-6-luna",
                fetched,
                ordinary_ctx,
            )
            .expect("gpt-6-luna ordinary price");
        // 6,826 uncached in @ 0.1/M = 0.0006826; 26,565 cached @ 0.01/M = 0.00026565;
        // 641 out @ 0.5/M = 0.0003205; total = 0.00126875 USD.
        let cost = priced
            .cost(&usage(&[
                ("input_tokens", "tokens", "33391"),
                ("cache_read_input_tokens", "tokens", "26565"),
                ("output_tokens", "tokens", "641"),
            ]))
            .expect("exact cost");
        assert_eq!(cost.to_decimal().as_str(), "0.00126875");

        // Hosted web_search tool: unpriced (never under-bill).
        let search_body = RequestJson::from(json!({
            "model": "gpt-6-luna",
            "tools": [{"type": "web_search_preview"}]
        }));
        let search_ctx = PricingContext::from_request(false, &search_body);
        assert!(search_ctx.hosted_search_tools);
        assert_eq!(
            catalog.price_for(&served(json!("openai")), "gpt-6-luna", fetched, search_ctx),
            None
        );

        // Non-default service_tier and batch calls: unpriced until variant pricing is wired.
        let priority_body = RequestJson::from(json!({
            "model": "gpt-6-luna",
            "service_tier": "priority"
        }));
        let priority_ctx = PricingContext::from_request(false, &priority_body);
        assert!(priority_ctx.non_default_variant);
        assert_eq!(
            catalog.price_for(
                &served(json!("openai")),
                "gpt-6-luna",
                fetched,
                priority_ctx
            ),
            None
        );
        let batch_ctx = PricingContext::from_request(true, &ordinary_body);
        assert!(batch_ctx.non_default_variant);
        assert_eq!(
            catalog.price_for(&served(json!("openai")), "gpt-6-luna", fetched, batch_ctx),
            None
        );

        // Mandatory per-request fee stays rejected even for ordinary requests.
        assert_eq!(
            catalog.price_for(
                &served(json!("openai")),
                "o-requests",
                fetched,
                ordinary_ctx
            ),
            None
        );
        // Dated regex alias stays conservatively unpriced.
        assert_eq!(
            catalog.price_for(
                &served(json!("openai")),
                "gpt-6-luna-2026-10-01",
                fetched,
                ordinary_ctx
            ),
            None
        );
    }
}
