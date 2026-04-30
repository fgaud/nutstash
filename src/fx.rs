//! Foreign-exchange cache backed by the Bank of Canada Valet API.
//!
//! We store one multiplier per (date, currency) in `fx_rates`. Conversions
//! into CAD use forward-fill — if the requested date has no rate (weekend,
//! holiday, or just not yet fetched), the most recent prior rate is used.
//! This matches how BoC's published series behaves: they don't publish on
//! non-business days, and the previous business day's rate is the correct
//! stand-in.
//!
//! The fetcher is wrapped in a small trait so tests can feed canned JSON
//! instead of hitting the network.

use rust_decimal::Decimal;
use serde::Deserialize;
use sqlx::{Row, SqlitePool};
use thiserror::Error;
use time::format_description::well_known::Iso8601;
use time::macros::format_description;
use time::Date;

use crate::money::Currency;
use crate::storage::StorageError;

#[derive(Debug, Error)]
pub enum FxError {
    #[error(transparent)]
    Storage(#[from] StorageError),
    #[error("no FX rate available for {currency} on or before {date}")]
    NoRate { currency: Currency, date: String },
    #[error("valet api error: {0}")]
    Valet(String),
    #[error("invalid rate {value:?} for {currency} on {date}: {reason}")]
    InvalidRate {
        currency: Currency,
        date: String,
        value: String,
        reason: String,
    },
}

/// Source of Bank of Canada rate observations. Implemented by `ValetClient`
/// for production and by a fixture for tests.
#[async_trait::async_trait]
pub trait RateSource: Send + Sync {
    /// Inclusive range. Returns `(date, rate)` pairs for the currency's
    /// `FX<ccy>CAD` series. BoC only has observations on business days, so
    /// the returned list may be shorter than `end - start`.
    async fn fetch(
        &self,
        currency: Currency,
        start: Date,
        end: Date,
    ) -> Result<Vec<(Date, Decimal)>, FxError>;
}

/// Calls the public Valet API at `https://www.bankofcanada.ca/valet`.
pub struct ValetClient {
    http: reqwest::Client,
    base: String,
}

impl ValetClient {
    pub fn new() -> Self {
        Self {
            http: reqwest::Client::new(),
            base: "https://www.bankofcanada.ca/valet".to_string(),
        }
    }
}

impl Default for ValetClient {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait::async_trait]
impl RateSource for ValetClient {
    async fn fetch(
        &self,
        currency: Currency,
        start: Date,
        end: Date,
    ) -> Result<Vec<(Date, Decimal)>, FxError> {
        let series = series_name(currency)?;
        let url = format!(
            "{}/observations/{}/json?start_date={}&end_date={}",
            self.base, series, start, end
        );
        let resp = self
            .http
            .get(&url)
            .send()
            .await
            .map_err(|e| FxError::Valet(e.to_string()))?;
        if !resp.status().is_success() {
            return Err(FxError::Valet(format!(
                "GET {url} returned {}",
                resp.status()
            )));
        }
        let parsed: ValetResponse = resp
            .json()
            .await
            .map_err(|e| FxError::Valet(format!("decode: {e}")))?;
        parse_observations(&parsed, currency)
    }
}

/// Ensure the cache has rates for `currency` up to `target` inclusive.
/// Fetches only what's missing: one call from `last_cached + 1` to
/// `target` (or `start_floor` to `target` if the cache is empty for this
/// currency). No-op if `target` is already covered.
///
/// `start_floor` bounds how far back we're willing to populate when
/// seeding an empty cache — passing e.g. five years ago keeps the first
/// fetch small without losing usable coverage.
pub async fn ensure_rates_through<S: RateSource>(
    pool: &SqlitePool,
    source: &S,
    currency: Currency,
    target: Date,
    start_floor: Date,
) -> Result<(), FxError> {
    if currency == Currency::Cad {
        return Ok(());
    }
    let max_cached = max_cached_date(pool, currency).await?;
    let start = match max_cached {
        Some(d) if d >= target => return Ok(()),
        Some(d) => d.next_day().unwrap_or(d),
        None => start_floor,
    };
    let observations = source.fetch(currency, start, target).await?;
    insert_rates(pool, currency, &observations).await?;
    Ok(())
}

/// Convert `amount` in `currency` to CAD using the cached rate for `date`
/// (forward-filling to the most recent prior rate if the exact date is
/// missing). CAD → CAD is a no-op.
pub async fn convert_to_cad(
    pool: &SqlitePool,
    amount: Decimal,
    currency: Currency,
    date: Date,
) -> Result<Decimal, FxError> {
    if currency == Currency::Cad {
        return Ok(amount);
    }
    let rate = lookup_rate(pool, currency, date).await?;
    Ok(amount * rate)
}

/// Find the rate for `currency` on `date`, forward-filling from the most
/// recent prior cached date when `date` itself isn't present.
async fn lookup_rate(
    pool: &SqlitePool,
    currency: Currency,
    date: Date,
) -> Result<Decimal, FxError> {
    let row = sqlx::query(
        "SELECT rate_to_cad FROM fx_rates
         WHERE currency = ?1 AND date <= ?2
         ORDER BY date DESC
         LIMIT 1",
    )
    .bind(currency.code())
    .bind(date.to_string())
    .fetch_optional(pool)
    .await
    .map_err(StorageError::from)?;

    let row = row.ok_or_else(|| FxError::NoRate {
        currency,
        date: date.to_string(),
    })?;
    let s: String = row.get("rate_to_cad");
    s.parse::<Decimal>().map_err(|e| FxError::InvalidRate {
        currency,
        date: date.to_string(),
        value: s,
        reason: e.to_string(),
    })
}

async fn max_cached_date(pool: &SqlitePool, currency: Currency) -> Result<Option<Date>, FxError> {
    let row = sqlx::query("SELECT MAX(date) AS d FROM fx_rates WHERE currency = ?")
        .bind(currency.code())
        .fetch_one(pool)
        .await
        .map_err(StorageError::from)?;
    let d: Option<String> = row.get("d");
    match d {
        None => Ok(None),
        Some(s) => {
            let fmt = format_description!("[year]-[month]-[day]");
            Ok(Some(Date::parse(&s, fmt).map_err(|e| {
                FxError::Storage(StorageError::Decode(format!("bad date {s:?}: {e}")))
            })?))
        }
    }
}

async fn insert_rates(
    pool: &SqlitePool,
    currency: Currency,
    rows: &[(Date, Decimal)],
) -> Result<(), FxError> {
    let mut tx = pool.begin().await.map_err(StorageError::from)?;
    for (date, rate) in rows {
        sqlx::query(
            "INSERT INTO fx_rates (date, currency, rate_to_cad) VALUES (?, ?, ?)
             ON CONFLICT(date, currency) DO UPDATE SET rate_to_cad = excluded.rate_to_cad",
        )
        .bind(date.to_string())
        .bind(currency.code())
        .bind(rate.to_string())
        .execute(&mut *tx)
        .await
        .map_err(StorageError::from)?;
    }
    tx.commit().await.map_err(StorageError::from)?;
    Ok(())
}

fn series_name(currency: Currency) -> Result<&'static str, FxError> {
    match currency {
        Currency::Usd => Ok("FXUSDCAD"),
        Currency::Eur => Ok("FXEURCAD"),
        Currency::Cad => Err(FxError::Valet(
            "CAD does not have a self-quoted series".into(),
        )),
    }
}

#[derive(Debug, Deserialize)]
struct ValetResponse {
    #[serde(default)]
    observations: Vec<ValetObservation>,
}

#[derive(Debug, Deserialize)]
struct ValetObservation {
    d: String,
    #[serde(flatten)]
    rest: serde_json::Map<String, serde_json::Value>,
}

fn parse_observations(
    resp: &ValetResponse,
    currency: Currency,
) -> Result<Vec<(Date, Decimal)>, FxError> {
    let series = series_name(currency)?;
    let mut out = Vec::with_capacity(resp.observations.len());
    for obs in &resp.observations {
        let date = Date::parse(&obs.d, &Iso8601::DATE)
            .map_err(|e| FxError::Valet(format!("bad observation date {d:?}: {e}", d = obs.d)))?;
        let v = obs
            .rest
            .get(series)
            .and_then(|v| v.get("v"))
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                FxError::Valet(format!("observation missing {series} on {date}: {obs:?}"))
            })?;
        let rate: Decimal = v.parse().map_err(|e| FxError::InvalidRate {
            currency,
            date: date.to_string(),
            value: v.to_string(),
            reason: format!("{e}"),
        })?;
        out.push((date, rate));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::open_in_memory;
    use time::macros::date;

    struct FixtureSource {
        rows: Vec<(Currency, Date, Decimal)>,
    }

    #[async_trait::async_trait]
    impl RateSource for FixtureSource {
        async fn fetch(
            &self,
            currency: Currency,
            start: Date,
            end: Date,
        ) -> Result<Vec<(Date, Decimal)>, FxError> {
            Ok(self
                .rows
                .iter()
                .filter(|(c, d, _)| *c == currency && *d >= start && *d <= end)
                .map(|(_, d, r)| (*d, *r))
                .collect())
        }
    }

    fn dec(n: &str) -> Decimal {
        n.parse().unwrap()
    }

    #[tokio::test]
    async fn valet_json_is_parsed_into_observations() {
        // Canned shape we already confirmed from the API.
        let raw = r#"{
            "observations": [
                {"d": "2026-04-20", "FXUSDCAD": {"v": "1.3660"}},
                {"d": "2026-04-21", "FXUSDCAD": {"v": "1.3653"}}
            ]
        }"#;
        let resp: ValetResponse = serde_json::from_str(raw).unwrap();
        let parsed = parse_observations(&resp, Currency::Usd).unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0], (date!(2026 - 04 - 20), dec("1.3660")));
        assert_eq!(parsed[1], (date!(2026 - 04 - 21), dec("1.3653")));
    }

    #[tokio::test]
    async fn cad_converts_to_itself_without_touching_the_cache() {
        // A never-seeded pool is fine for CAD → CAD.
        let pool = open_in_memory().await.unwrap();
        let got = convert_to_cad(&pool, dec("100"), Currency::Cad, date!(2026 - 04 - 20))
            .await
            .unwrap();
        assert_eq!(got, dec("100"));
    }

    #[tokio::test]
    async fn lookup_forward_fills_over_weekends() {
        let pool = open_in_memory().await.unwrap();
        let source = FixtureSource {
            rows: vec![
                (Currency::Usd, date!(2026 - 04 - 24), dec("1.3678")),
                (Currency::Usd, date!(2026 - 04 - 27), dec("1.3615")),
            ],
        };
        ensure_rates_through(
            &pool,
            &source,
            Currency::Usd,
            date!(2026 - 04 - 27),
            date!(2026 - 04 - 24),
        )
        .await
        .unwrap();

        // Exact hit.
        let r = lookup_rate(&pool, Currency::Usd, date!(2026 - 04 - 24))
            .await
            .unwrap();
        assert_eq!(r, dec("1.3678"));
        // Weekend — forward-fills from Friday (Apr 24).
        let r = lookup_rate(&pool, Currency::Usd, date!(2026 - 04 - 26))
            .await
            .unwrap();
        assert_eq!(r, dec("1.3678"));
        // Monday has its own rate.
        let r = lookup_rate(&pool, Currency::Usd, date!(2026 - 04 - 27))
            .await
            .unwrap();
        assert_eq!(r, dec("1.3615"));
    }

    #[tokio::test]
    async fn lookup_errs_when_no_rate_on_or_before_date() {
        let pool = open_in_memory().await.unwrap();
        let err = lookup_rate(&pool, Currency::Usd, date!(2026 - 01 - 01))
            .await
            .unwrap_err();
        assert!(matches!(err, FxError::NoRate { .. }));
    }

    #[tokio::test]
    async fn ensure_is_a_noop_when_cache_already_covers_target() {
        // After the first fetch, a second call with the same target
        // must not hit the source again.
        let pool = open_in_memory().await.unwrap();
        let source = FixtureSource {
            rows: vec![(Currency::Eur, date!(2026 - 04 - 24), dec("1.5010"))],
        };
        ensure_rates_through(
            &pool,
            &source,
            Currency::Eur,
            date!(2026 - 04 - 24),
            date!(2026 - 04 - 24),
        )
        .await
        .unwrap();
        // Sabotage the fixture: if a second fetch happened, this would
        // overwrite with a wrong rate.
        let sabotaged = FixtureSource {
            rows: vec![(Currency::Eur, date!(2026 - 04 - 24), dec("999"))],
        };
        ensure_rates_through(
            &pool,
            &sabotaged,
            Currency::Eur,
            date!(2026 - 04 - 24),
            date!(2026 - 04 - 24),
        )
        .await
        .unwrap();
        let r = lookup_rate(&pool, Currency::Eur, date!(2026 - 04 - 24))
            .await
            .unwrap();
        assert_eq!(r, dec("1.5010"));
    }

    #[tokio::test]
    async fn convert_uses_cached_rate() {
        let pool = open_in_memory().await.unwrap();
        let source = FixtureSource {
            rows: vec![(Currency::Usd, date!(2026 - 04 - 24), dec("1.37"))],
        };
        ensure_rates_through(
            &pool,
            &source,
            Currency::Usd,
            date!(2026 - 04 - 24),
            date!(2026 - 04 - 24),
        )
        .await
        .unwrap();
        let got = convert_to_cad(&pool, dec("100"), Currency::Usd, date!(2026 - 04 - 24))
            .await
            .unwrap();
        assert_eq!(got, dec("137.00"));
    }
}
