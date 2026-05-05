use rust_decimal::Decimal;
use sqlx::{Row, SqlitePool};
use time::format_description::well_known::Rfc3339;
use time::macros::format_description;
use time::{Date, Duration, OffsetDateTime};

use crate::account::Registration;
use crate::storage::StorageError;
use crate::{Account, AccountId, AccountKind, Currency, Institution};

/// A row shaped for the transactions list view: joins `accounts.name` and
/// drops the fields the UI doesn't need (category, import_id, hashes).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransactionListItem {
    pub id: i64,
    pub account_id: AccountId,
    pub account_name: String,
    pub account_kind: AccountKind,
    pub posted_at: OffsetDateTime,
    pub amount: Decimal,
    pub currency: Currency,
    pub description_raw: String,
    pub merchant: Option<String>,
    pub memo: Option<String>,
}

fn parse_dt(s: Option<&str>) -> Result<Option<OffsetDateTime>, StorageError> {
    match s {
        None => Ok(None),
        Some(v) => OffsetDateTime::parse(v, &Rfc3339)
            .map(Some)
            .map_err(|e| StorageError::Decode(format!("invalid RFC3339 timestamp {v:?}: {e}"))),
    }
}

/// Balance for one account. `Single` is the common case (Rogers, CIBC,
/// Wealthsimple): one currency, one number. `MultiCurrency` covers accounts
/// flagged `multi_currency = 1` (Wise), where rows in CAD/USD/EUR coexist
/// and no single-number total is meaningful.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccountBalance {
    Single(Decimal),
    MultiCurrency(Vec<(Currency, Decimal)>),
}

/// Balance per account. Accounts with no matching transactions are omitted
/// from the map; callers should treat absence as zero.
///
/// For **single-currency accounts**: counts only transactions whose
/// currency matches the account's currency. If a PDF statement has been
/// imported for that account, the oldest statement's `previous_balance` is
/// used as an anchor and the balance becomes
/// `previous_balance + sum(transactions on/after period_start)`. This is
/// more accurate than summing every imported transaction when the CSV
/// export doesn't reach back to account opening.
///
/// For **multi-currency accounts** (Wise): groups transactions by each
/// row's `currency`, sums each group into a `Decimal`, and returns them
/// sorted by currency code. The PDF anchor logic is bypassed because Wise
/// has no PDF importer — its CSV reaches back to account opening.
///
/// Performance: O(N) over transactions because SQLite coerces NUMERIC text
/// to REAL in `SUM()` and would lose cents precision, so the sum is done
/// in Rust over `Decimal`. Acceptable for a personal ledger (thousands of
/// rows).
pub async fn account_balances(
    pool: &SqlitePool,
) -> Result<std::collections::HashMap<i64, AccountBalance>, StorageError> {
    use std::collections::HashMap;

    // Load every account's currency and multi-currency flag up front — we
    // need both to decide which balance shape to return and (for single-
    // currency accounts) which currency to filter transactions on.
    let account_rows = sqlx::query("SELECT id, currency, multi_currency FROM accounts")
        .fetch_all(pool)
        .await?;
    let mut account_info: HashMap<i64, (Currency, bool)> = HashMap::new();
    for row in account_rows {
        let id: i64 = row.get("id");
        let currency_s: String = row.get("currency");
        let multi: i64 = row.get("multi_currency");
        let currency: Currency = currency_s.parse().map_err(|_| {
            StorageError::Decode(format!("invalid account currency {currency_s:?}"))
        })?;
        account_info.insert(id, (currency, multi != 0));
    }

    // Fetch every (account, previous_balance, period_start) tuple from PDF
    // statement imports (rogers_pdf, cibc_pdf) that have both values, then
    // pick the minimum period_start per account in Rust. Doing this in SQL
    // with GROUP BY would require a window function or self-join —
    // in-Rust selection is clearer and the cardinality is low (one row per
    // imported statement).
    //
    // The JOIN onto `transactions` is how we discover which account each
    // import belongs to (the `imports` table has no `account_id` column).
    // Side effect: a PDF whose rows were *all* pre-filtered by the CSV-
    // overlap check leaves no linked transactions, so it silently doesn't
    // anchor — the balance falls back to sum-all for that account. That
    // only happens when the CSV fully covers the PDF's period, in which
    // case the CSV sum is already authoritative, so the fallback is fine.
    // Match the account's own currency here so the anchor attaches only
    // to transactions the sum-query below will actually see — otherwise a
    // stray off-currency PDF row (not emitted today, but not blocked by
    // the schema) would anchor the balance without contributing any
    // transactions, skewing the result by `previous_balance`.
    //
    // `period_start` is stored as `YYYY-MM-DD` (Rust `Date::to_string()`),
    // so lexicographic comparison equals chronological order. If the
    // format ever changes, parse into `Date` before comparing.
    // Enumerate PDF-statement source kinds from the enum so adding a new
    // importer (e.g. Wealthsimple PDF someday) automatically extends the
    // anchor set without a second edit here. `?,?,?` placeholders are built
    // from `ImportKind::ALL` and each value bound below.
    let pdf_kinds: Vec<&'static str> = crate::import::ImportKind::ALL
        .iter()
        .filter(|k| k.is_pdf_statement())
        .map(|k| k.db_source_kind())
        .collect();
    let placeholders = vec!["?"; pdf_kinds.len()].join(",");
    let anchor_sql = format!(
        "SELECT DISTINCT t.account_id,
                i.previous_balance AS prev,
                i.period_start     AS start_date
         FROM imports i
         JOIN transactions t ON t.import_id = i.id
         JOIN accounts     a ON a.id = t.account_id
         WHERE i.source_kind IN ({placeholders})
           AND i.previous_balance IS NOT NULL
           AND i.period_start     IS NOT NULL
           AND t.currency = a.currency
           AND a.multi_currency = 0"
    );
    let mut q = sqlx::query(&anchor_sql);
    for k in &pdf_kinds {
        q = q.bind(*k);
    }
    let anchor_rows = q.fetch_all(pool).await?;

    let mut anchors: HashMap<i64, (Decimal, String)> = HashMap::new();
    for row in anchor_rows {
        let account_id: i64 = row.get("account_id");
        let prev_s: String = row.get("prev");
        let start: String = row.get("start_date");
        let prev: Decimal = prev_s.parse().map_err(|e| {
            StorageError::Decode(format!("invalid previous_balance {prev_s:?}: {e}"))
        })?;
        match anchors.get(&account_id) {
            Some((_, existing)) if existing.as_str() <= start.as_str() => {}
            _ => {
                anchors.insert(account_id, (prev, start));
            }
        }
    }

    // Single-currency accounts filter by account currency in SQL (same as
    // before). Multi-currency accounts pass every row through and group by
    // the row's currency in Rust. Handled with one UNION-ALL query so we
    // keep a single scan of `transactions`.
    let rows = sqlx::query(
        "SELECT t.account_id,
                t.currency AS row_currency,
                CAST(t.amount AS TEXT) AS amount,
                substr(t.posted_at, 1, 10) AS posted_date,
                a.multi_currency AS multi_currency
         FROM transactions t
         JOIN accounts a ON a.id = t.account_id
         WHERE (a.multi_currency = 1) OR (t.currency = a.currency)",
    )
    .fetch_all(pool)
    .await?;

    let mut single_totals: HashMap<i64, Decimal> = HashMap::new();
    let mut multi_totals: HashMap<i64, HashMap<Currency, Decimal>> = HashMap::new();
    for row in rows {
        let account_id: i64 = row.get("account_id");
        let row_currency_s: String = row.get("row_currency");
        let amount_str: String = row.get("amount");
        let posted_date: String = row.get("posted_date");
        let multi_currency: i64 = row.get("multi_currency");
        let amount: Decimal = amount_str
            .parse()
            .map_err(|e| StorageError::Decode(format!("invalid amount {amount_str:?}: {e}")))?;

        if multi_currency != 0 {
            let currency: Currency = row_currency_s.parse().map_err(|_| {
                StorageError::Decode(format!("invalid transaction currency {row_currency_s:?}"))
            })?;
            *multi_totals
                .entry(account_id)
                .or_default()
                .entry(currency)
                .or_insert(Decimal::ZERO) += amount;
        } else {
            // Skip transactions that predate an anchor for this account —
            // the anchor's previous_balance already accounts for them.
            if let Some((_, start)) = anchors.get(&account_id) {
                if posted_date.as_str() < start.as_str() {
                    continue;
                }
            }
            *single_totals.entry(account_id).or_insert(Decimal::ZERO) += amount;
        }
    }

    // Fold anchors into single-currency totals.
    for (account_id, (prev, _)) in &anchors {
        *single_totals.entry(*account_id).or_insert(Decimal::ZERO) += *prev;
    }

    let mut out: HashMap<i64, AccountBalance> = HashMap::new();
    for (account_id, total) in single_totals {
        out.insert(account_id, AccountBalance::Single(total));
    }
    for (account_id, per_currency) in multi_totals {
        let mut entries: Vec<(Currency, Decimal)> = per_currency.into_iter().collect();
        entries.sort_by_key(|(c, _)| c.code());
        out.insert(account_id, AccountBalance::MultiCurrency(entries));
    }

    Ok(out)
}

/// Granularity of a time-series bucketing. Used by `cashflow_by_bucket_cad`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Granularity {
    Day,
    Week,
    Month,
    Year,
}

impl Granularity {
    /// Parse from a URL query value. Accepted values: `day`, `week`, `month`,
    /// `year` (case-insensitive). Returns `None` for anything else.
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "day" => Some(Self::Day),
            "week" => Some(Self::Week),
            "month" => Some(Self::Month),
            "year" => Some(Self::Year),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Day => "day",
            Self::Week => "week",
            Self::Month => "month",
            Self::Year => "year",
        }
    }

    /// Sortable string key for the bucket `date` falls into.
    ///
    /// - Day: `YYYY-MM-DD`
    /// - Week: `YYYY-MM-DD` of that ISO week's Monday
    /// - Month: `YYYY-MM`
    /// - Year: `YYYY`
    fn bucket_of(self, d: Date) -> String {
        match self {
            Self::Day => d.to_string(),
            Self::Week => {
                let shift = d.weekday().number_days_from_monday() as i64;
                (d - Duration::days(shift)).to_string()
            }
            Self::Month => format!("{:04}-{:02}", d.year(), u8::from(d.month())),
            Self::Year => format!("{:04}", d.year()),
        }
    }

    /// Earliest date included in the default window ending at `today`:
    /// 30 days / 12 weeks / 12 months / 5 years.
    pub fn window_start(self, today: Date) -> Date {
        match self {
            Self::Day => today - Duration::days(29),
            Self::Week => {
                let monday_shift = today.weekday().number_days_from_monday() as i64;
                today - Duration::days(monday_shift) - Duration::weeks(11)
            }
            Self::Month => {
                let mut y = today.year();
                let mut m = i32::from(u8::from(today.month())) - 11;
                while m <= 0 {
                    m += 12;
                    y -= 1;
                }
                Date::from_calendar_date(y, time::Month::try_from(m as u8).unwrap(), 1).unwrap()
            }
            Self::Year => {
                Date::from_calendar_date(today.year() - 4, time::Month::January, 1).unwrap()
            }
        }
    }

    /// All bucket labels in `[start, end]`, sorted. `end` inclusive — its
    /// bucket always appears last even if no transactions fall in it.
    fn enumerate(self, start: Date, end: Date) -> Vec<String> {
        let mut out = Vec::new();
        let (mut cursor, end_key) = (start, self.bucket_of(end));
        loop {
            let key = self.bucket_of(cursor);
            if out.last().map(String::as_str) != Some(key.as_str()) {
                out.push(key.clone());
            }
            if key == end_key {
                break;
            }
            cursor = match self {
                Self::Day => cursor + Duration::days(1),
                Self::Week => cursor + Duration::days(7),
                Self::Month => {
                    let (mut y, mut m) = (cursor.year(), u8::from(cursor.month()));
                    m += 1;
                    if m > 12 {
                        m = 1;
                        y += 1;
                    }
                    Date::from_calendar_date(y, time::Month::try_from(m).unwrap(), 1).unwrap()
                }
                Self::Year => {
                    Date::from_calendar_date(cursor.year() + 1, time::Month::January, 1).unwrap()
                }
            };
        }
        out
    }
}

/// Per-account time-series of CAD-converted cashflow.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountSeries {
    pub account_id: i64,
    pub account_name: String,
    /// One value per bucket in `BucketedCashflow::buckets`, same order.
    /// Zero means "no activity in that bucket" (not "missing data").
    pub data: Vec<Decimal>,
}

/// Result of `cashflow_by_bucket_cad`. `buckets[i]` labels column `i`;
/// `series[j].data[i]` is account `j`'s total in bucket `i`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BucketedCashflow {
    pub buckets: Vec<String>,
    pub series: Vec<AccountSeries>,
}

/// Which side of the ledger to sum in `cashflow_by_bucket_cad`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cashflow {
    /// "How much did I spend": CreditCard charges (`amount > 0`) and
    /// Cash/Investment withdrawals (`amount < 0`), converted to positive
    /// CAD magnitudes.
    Spending,
    /// "How much did I earn": Cash/Investment inflows (`amount > 0`) only.
    /// Credit-card refunds and payments are excluded — they're either
    /// reimbursements for spending or transfers, not new money in.
    Income,
}

/// Sum per-account cashflow in CAD, bucketed by `granularity`, in the
/// window `[window_start, today]` (inclusive, UTC dates).
///
/// `direction` picks between "spending" and "income" (see [`Cashflow`]).
/// Transfers between the user's own accounts are excluded in both modes —
/// see [`detect_transfer_ids`] for the heuristic.
///
/// Non-CAD transactions are converted using the cached FX rate for the
/// posted-date (forward-filled to the most recent prior cached date —
/// matches `fx::lookup_rate`). Callers must populate `fx_rates` up through
/// `today` first; rows whose currency has no applicable rate are skipped
/// with a `tracing::warn` rather than failing the whole query.
///
/// Accounts with zero activity across all buckets are omitted from
/// `series`; the chart UI has nothing to stack from them anyway.
pub async fn cashflow_by_bucket_cad(
    pool: &SqlitePool,
    direction: Cashflow,
    granularity: Granularity,
    window_start: Date,
    today: Date,
) -> Result<BucketedCashflow, StorageError> {
    use std::collections::{BTreeMap, HashMap};

    // Pull all foreign-currency rates once. Personal ledgers have ~5 years ×
    // ~250 business days × 2 currencies ≈ 2500 rows — trivial. Keep them
    // sorted per-currency so lookup is a single `partition_point`.
    let fx_rows = sqlx::query(
        "SELECT currency, date, rate_to_cad
         FROM fx_rates
         WHERE date <= ?
         ORDER BY currency, date",
    )
    .bind(today.to_string())
    .fetch_all(pool)
    .await?;

    let mut fx: HashMap<Currency, Vec<(Date, Decimal)>> = HashMap::new();
    for row in fx_rows {
        let ccy_s: String = row.get("currency");
        let Ok(currency) = ccy_s.parse::<Currency>() else {
            continue;
        };
        let date_s: String = row.get("date");
        let fmt = format_description!("[year]-[month]-[day]");
        let date = Date::parse(&date_s, fmt)
            .map_err(|e| StorageError::Decode(format!("invalid fx date {date_s:?}: {e}")))?;
        let rate_s: String = row.get("rate_to_cad");
        let rate: Decimal = rate_s
            .parse()
            .map_err(|e| StorageError::Decode(format!("invalid fx rate {rate_s:?}: {e}")))?;
        fx.entry(currency).or_default().push((date, rate));
    }

    // Pairs of transactions that cancel each other across the user's own
    // accounts — excluded from both spending and income so a credit-card
    // payment doesn't show up as an outflow on the chequing side and an
    // investment contribution doesn't count as "income" on the investment
    // account.
    // The pair detection scans the whole table (not just the window) so a
    // pair straddling the window boundary is still caught.
    let transfer_ids = detect_transfer_ids(pool).await?;

    // Transactions in window plus the account's kind (to decide which sign
    // counts) and name (for the chart legend). Category kind is joined
    // optionally so Income mode can exclude interest/dividend rows — those
    // represent passive returns on capital, not earned money, and the user
    // wants /income to track earned money only.
    let txn_rows = sqlx::query(
        "SELECT t.id AS txn_id,
                t.account_id,
                a.name AS account_name,
                a.kind AS account_kind,
                CAST(t.amount AS TEXT) AS amount,
                t.currency,
                substr(t.posted_at, 1, 10) AS posted_date,
                c.kind AS category_kind
         FROM transactions t
         JOIN accounts a ON a.id = t.account_id
         LEFT JOIN categories c ON c.id = t.category_id
         WHERE substr(t.posted_at, 1, 10) >= ?1
           AND substr(t.posted_at, 1, 10) <= ?2",
    )
    .bind(window_start.to_string())
    .bind(today.to_string())
    .fetch_all(pool)
    .await?;

    let buckets = granularity.enumerate(window_start, today);
    let bucket_index: HashMap<&str, usize> = buckets
        .iter()
        .enumerate()
        .map(|(i, s)| (s.as_str(), i))
        .collect();

    // (account_id, account_name) -> Vec<Decimal> aligned with `buckets`.
    let mut acct_data: BTreeMap<i64, (String, Vec<Decimal>)> = BTreeMap::new();

    for row in txn_rows {
        let txn_id: i64 = row.get("txn_id");
        if transfer_ids.contains(&txn_id) {
            continue;
        }
        let account_id: i64 = row.get("account_id");
        let account_name: String = row.get("account_name");
        let kind_s: String = row.get("account_kind");
        let kind: AccountKind = kind_s
            .parse()
            .map_err(|_| StorageError::Decode(format!("unknown account kind {kind_s:?}")))?;
        let amount_s: String = row.get("amount");
        let amount: Decimal = amount_s
            .parse()
            .map_err(|e| StorageError::Decode(format!("invalid amount {amount_s:?}: {e}")))?;
        let ccy_s: String = row.get("currency");
        let currency: Currency = ccy_s
            .parse()
            .map_err(|_| StorageError::Decode(format!("unsupported currency {ccy_s:?}")))?;
        let date_s: String = row.get("posted_date");
        let fmt = format_description!("[year]-[month]-[day]");
        let date = Date::parse(&date_s, fmt)
            .map_err(|e| StorageError::Decode(format!("invalid posted_date {date_s:?}: {e}")))?;
        let category_kind: Option<String> = row.get("category_kind");

        // `/income` is earned income only — interest/dividend rows are
        // passive returns on capital, and rewards/grants (RESP grants,
        // giveaways, fee refunds) are windfalls. Both are plotted
        // separately. Excluding here (rather than in the spending path)
        // keeps spending totals intact.
        if direction == Cashflow::Income
            && matches!(
                category_kind.as_deref(),
                Some("interest_and_dividends") | Some("rewards_and_grants")
            )
        {
            continue;
        }

        let magnitude = match (direction, kind) {
            // Spending: CC charge (positive) or asset withdrawal (negative).
            (Cashflow::Spending, AccountKind::CreditCard) if amount.is_sign_positive() => amount,
            (Cashflow::Spending, AccountKind::Cash | AccountKind::Investment)
                if amount.is_sign_negative() =>
            {
                -amount
            }
            // Income: asset inflow only. Credit-card refunds aren't "income" —
            // they reverse spending that already showed up.
            (Cashflow::Income, AccountKind::Cash | AccountKind::Investment)
                if amount.is_sign_positive() =>
            {
                amount
            }
            _ => continue,
        };

        let cad = if currency == Currency::Cad {
            magnitude
        } else {
            match fx_lookup(&fx, currency, date) {
                Some(rate) => magnitude * rate,
                None => {
                    tracing::warn!(
                        currency = %currency,
                        date = %date,
                        "no FX rate cached; excluding transaction from cashflow chart"
                    );
                    continue;
                }
            }
        };

        let bucket_key = granularity.bucket_of(date);
        let Some(&i) = bucket_index.get(bucket_key.as_str()) else {
            continue;
        };
        let entry = acct_data
            .entry(account_id)
            .or_insert_with(|| (account_name.clone(), vec![Decimal::ZERO; buckets.len()]));
        entry.1[i] += cad;
    }

    // Drop accounts whose every bucket is zero — they add a legend entry but
    // nothing to stack.
    let series: Vec<AccountSeries> = acct_data
        .into_iter()
        .filter(|(_, (_, d))| d.iter().any(|v| !v.is_zero()))
        .map(|(account_id, (account_name, data))| AccountSeries {
            account_id,
            account_name,
            data,
        })
        .collect();

    Ok(BucketedCashflow { buckets, series })
}

/// Identify transactions that are part of a transfer between the user's own
/// accounts. Returned ids are excluded from both spending and income totals.
///
/// Matching rules (greedy; each row pairs at most once):
///
/// - **Asset ↔ asset** (Cash/Investment → Cash/Investment): a negative row
///   on account A pairs with a positive row on account B of equal magnitude
///   and same currency, posted within ±3 days. Covers chequing → investment
///   contributions, inter-bank transfers, etc.
/// - **Asset → CreditCard payment** (Cash/Investment → CreditCard): a
///   negative row on an asset account pairs with a negative row (payment)
///   on a CC of equal magnitude and same currency, posted within ±3 days.
///   CC payments are stored as negative (money returned to the issuer).
///
/// The ±3-day window absorbs posting-date drift between two banks. Within
/// a candidate pair, the closest-in-time match wins; outflows are visited
/// in date order, so the earliest outflow claims its best partner first.
/// Rows that can't find a partner stay unflagged and keep their normal
/// spending/income treatment.
///
/// **Known limitations:**
/// - Exact-magnitude match. A $0.50 wire fee (e.g. `-500.00 / +499.50`)
///   breaks the pair; both rows then flow through as normal spending /
///   income. Widening to a small tolerance risks false positives on
///   round-number spending.
/// - Greedy ordering. When two outflows compete for the same partner, the
///   earlier outflow wins even if the later one is a closer temporal match.
///   Acceptable for a personal ledger; proper bipartite matching is overkill.
///
/// A personal ledger has thousands of rows; the cost is dominated by the
/// SQL round-trip.
pub(crate) async fn detect_transfer_ids(
    pool: &SqlitePool,
) -> Result<std::collections::HashSet<i64>, StorageError> {
    use std::collections::{HashMap, HashSet};

    let rows = sqlx::query(
        "SELECT t.id, t.account_id, a.kind AS account_kind,
                CAST(t.amount AS TEXT) AS amount, t.currency,
                substr(t.posted_at, 1, 10) AS posted_date
         FROM transactions t
         JOIN accounts a ON a.id = t.account_id",
    )
    .fetch_all(pool)
    .await?;

    #[derive(Clone, Copy)]
    struct Row {
        id: i64,
        account_id: i64,
        kind: AccountKind,
        amount: Decimal,
        currency: Currency,
        date: Date,
    }

    let mut parsed: Vec<Row> = Vec::with_capacity(rows.len());
    for row in rows {
        let kind_s: String = row.get("account_kind");
        let kind: AccountKind = kind_s
            .parse()
            .map_err(|_| StorageError::Decode(format!("unknown account kind {kind_s:?}")))?;
        let amount_s: String = row.get("amount");
        let amount: Decimal = amount_s
            .parse()
            .map_err(|e| StorageError::Decode(format!("invalid amount {amount_s:?}: {e}")))?;
        let ccy_s: String = row.get("currency");
        // Unsupported currencies can't be part of a transfer pair we'd
        // recognize anyway — skip silently rather than failing the chart.
        let Ok(currency) = ccy_s.parse::<Currency>() else {
            continue;
        };
        let date_s: String = row.get("posted_date");
        let fmt = format_description!("[year]-[month]-[day]");
        let date = Date::parse(&date_s, fmt)
            .map_err(|e| StorageError::Decode(format!("invalid posted_date {date_s:?}: {e}")))?;
        parsed.push(Row {
            id: row.get("id"),
            account_id: row.get("account_id"),
            kind,
            amount,
            currency,
            date,
        });
    }

    // Sort by date so closer matches win the greedy pairing.
    parsed.sort_by_key(|r| r.date);

    // Index of unmatched counterpart rows: `(currency, magnitude, role)
    // → Vec<row_idx>`. `Role` distinguishes an asset inflow from a
    // CC payment, which cancel opposite roles.
    //
    // For an asset outflow (`amount < 0` on Cash/Investment), the partner is
    // either an asset inflow (`amount > 0` on Cash/Investment) on a different
    // account, or a CC payment (`amount < 0` on CreditCard) on a different
    // account. Iterate outflows first, consume counterpart rows from the
    // index as they match.
    #[derive(Clone, Copy, PartialEq, Eq, Hash)]
    enum Role {
        AssetInflow,
        CcPayment,
    }

    // Build counterpart index: everything that could match an asset outflow.
    let mut index: HashMap<(Currency, Decimal, Role), Vec<usize>> = HashMap::new();
    for (i, r) in parsed.iter().enumerate() {
        let role = match (r.kind, r.amount.is_sign_positive(), r.amount.is_zero()) {
            (AccountKind::Cash | AccountKind::Investment, true, false) => Role::AssetInflow,
            (AccountKind::CreditCard, false, false) => Role::CcPayment,
            _ => continue,
        };
        index
            .entry((r.currency, r.amount.abs(), role))
            .or_default()
            .push(i);
    }

    let mut matched: HashSet<i64> = HashSet::new();
    let tolerance = Duration::days(3);

    for (i, r) in parsed.iter().enumerate() {
        // Only drive from asset outflows — guarantees each pair is visited
        // from one side and avoids double-matching.
        let is_asset_outflow = matches!(r.kind, AccountKind::Cash | AccountKind::Investment)
            && r.amount.is_sign_negative();
        if !is_asset_outflow || matched.contains(&r.id) {
            continue;
        }

        let magnitude = r.amount.abs();
        // Try asset-inflow partner first, then CC payment. Within each
        // bucket, pick the closest-in-time counterpart on a different
        // account that is itself unmatched and within tolerance.
        let mut found: Option<(Role, usize)> = None;
        for role in [Role::AssetInflow, Role::CcPayment] {
            let Some(candidates) = index.get(&(r.currency, magnitude, role)) else {
                continue;
            };
            let best = candidates
                .iter()
                .copied()
                .filter(|&j| j != i)
                .filter(|&j| !matched.contains(&parsed[j].id))
                .filter(|&j| parsed[j].account_id != r.account_id)
                .filter(|&j| (parsed[j].date - r.date).abs() <= tolerance)
                .min_by_key(|&j| (parsed[j].date - r.date).whole_days().abs());
            if let Some(j) = best {
                found = Some((role, j));
                break;
            }
        }
        if let Some((_, j)) = found {
            matched.insert(r.id);
            matched.insert(parsed[j].id);
        }
    }

    Ok(matched)
}

/// Forward-fill: return the rate for the latest cached date `<= target`.
fn fx_lookup(
    fx: &std::collections::HashMap<Currency, Vec<(Date, Decimal)>>,
    currency: Currency,
    target: Date,
) -> Option<Decimal> {
    let series = fx.get(&currency)?;
    // `partition_point` gives the first index where date > target; the rate
    // we want is the element just before.
    let idx = series.partition_point(|(d, _)| *d <= target);
    if idx == 0 {
        None
    } else {
        Some(series[idx - 1].1)
    }
}

/// List transactions, newest first. `account_id` filters to a single account.
pub async fn list_transactions(
    pool: &SqlitePool,
    account_id: Option<AccountId>,
    limit: i64,
) -> Result<Vec<TransactionListItem>, StorageError> {
    // One query handles both the filtered and unfiltered case: a NULL bind
    // short-circuits the account filter.
    let rows = sqlx::query(
        "SELECT t.id, t.account_id, a.name AS account_name, a.kind AS account_kind,
                t.posted_at, CAST(t.amount AS TEXT) AS amount, t.currency,
                t.description_raw, t.merchant, t.memo
         FROM transactions t
         JOIN accounts a ON a.id = t.account_id
         WHERE (?1 IS NULL OR t.account_id = ?1)
         ORDER BY t.posted_at DESC, t.id DESC
         LIMIT ?2",
    )
    .bind(account_id.map(|a| a.0))
    .bind(limit)
    .fetch_all(pool)
    .await?;

    rows.into_iter()
        .map(|row| {
            let currency_str: String = row.get("currency");
            let currency: Currency = currency_str.parse().map_err(|_| {
                StorageError::Decode(format!("unsupported currency {currency_str:?}"))
            })?;
            let kind_str: String = row.get("account_kind");
            let account_kind: AccountKind = kind_str
                .parse()
                .map_err(|_| StorageError::Decode(format!("unknown account kind {kind_str:?}")))?;
            let amount_str: String = row.get("amount");
            let amount: Decimal = amount_str
                .parse()
                .map_err(|e| StorageError::Decode(format!("invalid amount {amount_str:?}: {e}")))?;
            let posted_at_str: String = row.get("posted_at");
            let posted_at = OffsetDateTime::parse(&posted_at_str, &Rfc3339).map_err(|e| {
                StorageError::Decode(format!("invalid posted_at {posted_at_str:?}: {e}"))
            })?;
            Ok(TransactionListItem {
                id: row.get("id"),
                account_id: AccountId(row.get::<i64, _>("account_id")),
                account_name: row.get("account_name"),
                account_kind,
                posted_at,
                amount,
                currency,
                description_raw: row.get("description_raw"),
                merchant: row.get("merchant"),
                memo: row.get("memo"),
            })
        })
        .collect()
}

/// Enforce the `(kind, registration)` invariant in Rust so a bad pairing
/// returns `InvalidAccount` rather than surfacing as a raw SQLite CHECK
/// error. Handlers translate this into a user-facing validation message.
fn validate_registration(
    kind: AccountKind,
    registration: Option<Registration>,
) -> Result<(), StorageError> {
    match (kind, registration) {
        (AccountKind::CreditCard, Some(_)) => Err(StorageError::InvalidAccount(
            "credit-card accounts do not carry a registration".to_string(),
        )),
        (AccountKind::Cash | AccountKind::Investment, None) => Err(StorageError::InvalidAccount(
            "cash and investment accounts require a registration".to_string(),
        )),
        _ => Ok(()),
    }
}

/// Insert a new account and return its id. `name` is stored verbatim after
/// trimming. `currency` is chosen by the caller (the web form narrows it to
/// `institution.supported_currencies()`); `multi_currency` is derived from
/// `institution` so the per-row currency flag stays in lockstep with the
/// institution profile. `registration` must be `Some(_)` for Cash/Investment
/// and `None` for CreditCard — enforced by [`validate_registration`] before
/// the INSERT, so a bad pairing surfaces as `InvalidAccount` instead of a
/// raw SQLite CHECK failure.
pub async fn create_account(
    pool: &SqlitePool,
    name: &str,
    institution: Institution,
    kind: AccountKind,
    currency: Currency,
    registration: Option<Registration>,
) -> Result<AccountId, StorageError> {
    validate_registration(kind, registration)?;
    let id: i64 = sqlx::query(
        "INSERT INTO accounts (name, institution, kind, currency, multi_currency, registration)
         VALUES (?, ?, ?, ?, ?, ?) RETURNING id",
    )
    .bind(name.trim())
    .bind(institution.as_str())
    .bind(kind.to_string())
    .bind(currency.code())
    .bind(institution.is_multi_currency() as i64)
    .bind(registration.map(|r| r.to_string()))
    .fetch_one(pool)
    .await?
    .get(0);
    Ok(AccountId(id))
}

/// Update an existing account's mutable fields. Returns `Ok(false)` if no
/// row matched `id`. `multi_currency` is re-derived from `institution` so
/// changing institution flips it; `currency` and `registration` are
/// supplied by the caller and subject to the same `(kind, registration)`
/// invariant as `create_account`.
pub async fn update_account(
    pool: &SqlitePool,
    id: AccountId,
    name: &str,
    institution: Institution,
    kind: AccountKind,
    currency: Currency,
    registration: Option<Registration>,
) -> Result<bool, StorageError> {
    validate_registration(kind, registration)?;
    let result = sqlx::query(
        "UPDATE accounts SET name = ?, institution = ?, kind = ?, currency = ?,
                             multi_currency = ?, registration = ?
         WHERE id = ?",
    )
    .bind(name.trim())
    .bind(institution.as_str())
    .bind(kind.to_string())
    .bind(currency.code())
    .bind(institution.is_multi_currency() as i64)
    .bind(registration.map(|r| r.to_string()))
    .bind(id.0)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() == 1)
}

/// Delete an account and all its transactions. `imports.account_id` is
/// `ON DELETE CASCADE`, so the account's import history is cleaned up
/// automatically when the `accounts` row goes. Transactions are cleared
/// explicitly first because their FK is `ON DELETE RESTRICT`. Runs in a
/// single transaction so a partial failure doesn't leave dangling state.
pub async fn delete_account(pool: &SqlitePool, id: AccountId) -> Result<bool, StorageError> {
    let mut tx = pool.begin().await?;
    sqlx::query("DELETE FROM transactions WHERE account_id = ?")
        .bind(id.0)
        .execute(&mut *tx)
        .await?;
    let result = sqlx::query("DELETE FROM accounts WHERE id = ?")
        .bind(id.0)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(result.rows_affected() == 1)
}

fn decode_registration(raw: Option<String>) -> Result<Option<Registration>, StorageError> {
    match raw {
        None => Ok(None),
        Some(s) => s
            .parse::<Registration>()
            .map(Some)
            .map_err(|_| StorageError::Decode(format!("unknown registration {s:?}"))),
    }
}

pub async fn get_account(
    pool: &SqlitePool,
    id: AccountId,
) -> Result<Option<Account>, StorageError> {
    let row = sqlx::query(
        "SELECT id, name, institution, kind, currency, multi_currency,
                registration, opened_at, closed_at
         FROM accounts WHERE id = ?",
    )
    .bind(id.0)
    .fetch_optional(pool)
    .await?;
    let Some(row) = row else { return Ok(None) };

    let currency_str: String = row.get("currency");
    let currency: Currency = currency_str
        .parse()
        .map_err(|_| StorageError::Decode(format!("unsupported currency {currency_str:?}")))?;
    let kind_str: String = row.get("kind");
    let kind: AccountKind = kind_str
        .parse()
        .map_err(|_| StorageError::Decode(format!("unknown account kind {kind_str:?}")))?;
    let institution_str: String = row.get("institution");
    let institution: Institution = institution_str
        .parse()
        .map_err(|_| StorageError::Decode(format!("unknown institution {institution_str:?}")))?;
    let multi_currency: i64 = row.get("multi_currency");
    let registration = decode_registration(row.get("registration"))?;
    let opened_at: Option<String> = row.get("opened_at");
    let closed_at: Option<String> = row.get("closed_at");
    Ok(Some(Account {
        id: AccountId(row.get::<i64, _>("id")),
        name: row.get("name"),
        institution,
        kind,
        currency,
        multi_currency: multi_currency != 0,
        registration,
        opened_at: parse_dt(opened_at.as_deref())?,
        closed_at: parse_dt(closed_at.as_deref())?,
    }))
}

pub async fn list_accounts(pool: &SqlitePool) -> Result<Vec<Account>, StorageError> {
    let rows = sqlx::query(
        "SELECT id, name, institution, kind, currency, multi_currency,
                registration, opened_at, closed_at
         FROM accounts ORDER BY name",
    )
    .fetch_all(pool)
    .await?;

    rows.into_iter()
        .map(|row| {
            let currency_str: String = row.get("currency");
            let currency: Currency = currency_str.parse().map_err(|_| {
                StorageError::Decode(format!("unsupported currency {currency_str:?}"))
            })?;
            let kind_str: String = row.get("kind");
            let kind: AccountKind = kind_str
                .parse()
                .map_err(|_| StorageError::Decode(format!("unknown account kind {kind_str:?}")))?;
            let institution_str: String = row.get("institution");
            let institution: Institution = institution_str.parse().map_err(|_| {
                StorageError::Decode(format!("unknown institution {institution_str:?}"))
            })?;
            let multi_currency: i64 = row.get("multi_currency");
            let registration = decode_registration(row.get("registration"))?;
            let opened_at: Option<String> = row.get("opened_at");
            let closed_at: Option<String> = row.get("closed_at");
            Ok(Account {
                id: AccountId(row.get::<i64, _>("id")),
                name: row.get("name"),
                institution,
                kind,
                currency,
                multi_currency: multi_currency != 0,
                registration,
                opened_at: parse_dt(opened_at.as_deref())?,
                closed_at: parse_dt(closed_at.as_deref())?,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::open_in_memory;

    async fn insert_account(
        pool: &SqlitePool,
        name: &str,
        institution: &str,
        kind: &str,
        currency: &str,
        opened_at: Option<&str>,
    ) {
        // Registration is the DB-CHECK-satisfying default: NULL for
        // CreditCard, 'NonRegistered' otherwise. Tests that need a
        // specific registration should build their own INSERT.
        let registration = if kind == "CreditCard" {
            None
        } else {
            Some("NonRegistered")
        };
        sqlx::query(
            "INSERT INTO accounts (name, institution, kind, currency, registration, opened_at)
             VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(name)
        .bind(institution)
        .bind(kind)
        .bind(currency)
        .bind(registration)
        .bind(opened_at)
        .execute(pool)
        .await
        .expect("insert account");
    }

    #[tokio::test]
    async fn list_accounts_empty() {
        let pool = open_in_memory().await.unwrap();
        assert!(list_accounts(&pool).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn list_accounts_returns_rows_sorted_by_name() {
        // Every institution in the enum gets a row so sorting-by-name covers
        // the closed list; Wealthsimple sits between Alpha-Rogers and
        // Zeta-CIBC to prove alphabetic (not insertion) order.
        let pool = open_in_memory().await.unwrap();
        insert_account(&pool, "Zeta", "CIBC", "Cash", "CAD", None).await;
        insert_account(
            &pool,
            "Alpha",
            "Rogers",
            "CreditCard",
            "CAD",
            Some("2024-01-02T03:04:05Z"),
        )
        .await;
        insert_account(&pool, "Middle", "Wealthsimple", "CreditCard", "CAD", None).await;

        let got = list_accounts(&pool).await.unwrap();
        let names: Vec<_> = got.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(names, vec!["Alpha", "Middle", "Zeta"]);

        let alpha = &got[0];
        assert_eq!(alpha.institution, Institution::Rogers);
        assert!(matches!(alpha.kind, AccountKind::CreditCard));
        assert_eq!(alpha.currency.code(), "CAD");
        assert!(alpha.opened_at.is_some());
        assert!(alpha.closed_at.is_none());

        assert_eq!(got[1].institution, Institution::Wealthsimple);
        assert!(matches!(got[1].kind, AccountKind::CreditCard));
    }

    #[tokio::test]
    async fn schema_rejects_bad_timestamp_on_insert() {
        // The CHECK constraint on opened_at should reject non-RFC3339 strings
        // before they ever reach `list_accounts`.
        let pool = open_in_memory().await.unwrap();
        let err = sqlx::query(
            "INSERT INTO accounts (name, institution, kind, currency, opened_at)
             VALUES (?, ?, ?, ?, ?)",
        )
        .bind("A")
        .bind("X")
        .bind("Cash")
        .bind("CAD")
        .bind("not-a-timestamp")
        .execute(&pool)
        .await
        .expect_err("CHECK should reject bogus timestamp");
        assert!(
            err.to_string().to_lowercase().contains("check"),
            "got {err}"
        );
    }

    #[test]
    fn parse_dt_rejects_bad_strings() {
        let err = parse_dt(Some("nope")).unwrap_err();
        assert!(matches!(err, StorageError::Decode(_)), "got {err:?}");
        assert_eq!(parse_dt(None).unwrap(), None);
    }

    #[tokio::test]
    async fn account_balances_skips_currency_mismatches() {
        // Two CAD rows and one stray USD row on the same CAD account. The
        // balance must ignore the USD row so it doesn't silently corrupt
        // the displayed total.
        let pool = open_in_memory().await.unwrap();
        let acct: i64 = sqlx::query(
            "INSERT INTO accounts (name, institution, kind, currency)
             VALUES ('A', 'Rogers', 'CreditCard', 'CAD') RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap()
        .get(0);
        sqlx::query(
            "INSERT INTO transactions (account_id, posted_at, amount, currency, description_raw)
             VALUES (?, '2026-03-15T00:00:00Z', '10.00', 'CAD', 'CAD row'),
                    (?, '2026-03-16T00:00:00Z', '-3.00', 'CAD', 'CAD row'),
                    (?, '2026-03-17T00:00:00Z', '9999.00', 'USD', 'stray USD row')",
        )
        .bind(acct)
        .bind(acct)
        .bind(acct)
        .execute(&pool)
        .await
        .unwrap();

        let balances = account_balances(&pool).await.unwrap();
        assert_eq!(
            balances.get(&acct),
            Some(&AccountBalance::Single(Decimal::new(700, 2)))
        );
    }

    async fn row_count(pool: &SqlitePool, table: &str) -> i64 {
        let (n,): (i64,) = sqlx::query_as(&format!("SELECT COUNT(*) FROM {table}"))
            .fetch_one(pool)
            .await
            .unwrap();
        n
    }

    #[tokio::test]
    async fn update_account_overwrites_mutable_fields() {
        let pool = open_in_memory().await.unwrap();
        let id = create_account(
            &pool,
            "Old",
            Institution::Cibc,
            AccountKind::Cash,
            Currency::Cad,
            Some(Registration::NonRegistered),
        )
        .await
        .unwrap();
        let changed = update_account(
            &pool,
            id,
            "New",
            Institution::Wise,
            AccountKind::Cash,
            Currency::Cad,
            Some(Registration::NonRegistered),
        )
        .await
        .unwrap();
        assert!(changed);
        let got = get_account(&pool, id).await.unwrap().unwrap();
        assert_eq!(got.name, "New");
        assert_eq!(got.institution, Institution::Wise);
        assert!(matches!(got.kind, AccountKind::Cash));
        // Wise's profile flips multi_currency on and keeps CAD as the
        // declared currency — proves the institution drives both.
        assert_eq!(got.currency.code(), "CAD");
        assert!(got.multi_currency);
        assert_eq!(got.registration, Some(Registration::NonRegistered));
    }

    #[tokio::test]
    async fn update_account_returns_false_when_missing() {
        let pool = open_in_memory().await.unwrap();
        let changed = update_account(
            &pool,
            AccountId(999),
            "X",
            Institution::Rogers,
            AccountKind::CreditCard,
            Currency::Cad,
            None,
        )
        .await
        .unwrap();
        assert!(!changed);
    }

    #[tokio::test]
    async fn create_account_rejects_registration_on_credit_card() {
        let pool = open_in_memory().await.unwrap();
        let err = create_account(
            &pool,
            "Card",
            Institution::Rogers,
            AccountKind::CreditCard,
            Currency::Cad,
            Some(Registration::Tfsa),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, StorageError::InvalidAccount(_)),
            "got {err:?}"
        );
    }

    #[tokio::test]
    async fn create_account_rejects_missing_registration_for_cash() {
        let pool = open_in_memory().await.unwrap();
        let err = create_account(
            &pool,
            "Chequing",
            Institution::Cibc,
            AccountKind::Cash,
            Currency::Cad,
            None,
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, StorageError::InvalidAccount(_)),
            "got {err:?}"
        );
    }

    #[tokio::test]
    async fn create_account_rejects_missing_registration_for_investment() {
        let pool = open_in_memory().await.unwrap();
        let err = create_account(
            &pool,
            "RRSP",
            Institution::Wealthsimple,
            AccountKind::Investment,
            Currency::Cad,
            None,
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, StorageError::InvalidAccount(_)),
            "got {err:?}"
        );
    }

    #[tokio::test]
    async fn update_account_rejects_cross_kind_registration_mismatch() {
        let pool = open_in_memory().await.unwrap();
        let id = create_account(
            &pool,
            "Old",
            Institution::Wealthsimple,
            AccountKind::Investment,
            Currency::Cad,
            Some(Registration::Rrsp),
        )
        .await
        .unwrap();
        // Switching kind to CreditCard while leaving registration populated
        // must fail — matches the DB CHECK.
        let err = update_account(
            &pool,
            id,
            "Old",
            Institution::Wealthsimple,
            AccountKind::CreditCard,
            Currency::Cad,
            Some(Registration::Rrsp),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, StorageError::InvalidAccount(_)),
            "got {err:?}"
        );
    }

    #[tokio::test]
    async fn delete_account_removes_account_and_its_transactions() {
        let pool = open_in_memory().await.unwrap();
        let a = create_account(
            &pool,
            "A",
            Institution::Rogers,
            AccountKind::CreditCard,
            Currency::Cad,
            None,
        )
        .await
        .unwrap();
        let b = create_account(
            &pool,
            "B",
            Institution::Cibc,
            AccountKind::CreditCard,
            Currency::Cad,
            None,
        )
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO transactions (account_id, posted_at, amount, currency, description_raw)
             VALUES (?, '2026-03-15T00:00:00Z', '1.00', 'CAD', 'a'),
                    (?, '2026-03-15T00:00:00Z', '2.00', 'CAD', 'b')",
        )
        .bind(a.0)
        .bind(b.0)
        .execute(&pool)
        .await
        .unwrap();

        assert!(delete_account(&pool, a).await.unwrap());
        assert!(get_account(&pool, a).await.unwrap().is_none());
        assert_eq!(row_count(&pool, "transactions").await, 1);
        assert!(get_account(&pool, b).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn delete_account_returns_false_when_missing() {
        let pool = open_in_memory().await.unwrap();
        assert!(!delete_account(&pool, AccountId(999)).await.unwrap());
    }

    /// Insert a PDF-statement import row with the given statement metadata
    /// and return its id. The companion `seed_pdf_txn` pegs transactions to
    /// it. `source_kind` is `rogers_pdf` or `cibc_pdf`.
    async fn seed_pdf_import(
        pool: &SqlitePool,
        source_kind: &str,
        previous_balance: &str,
        new_balance: &str,
        period_start: &str,
        period_end: &str,
    ) -> i64 {
        sqlx::query(
            "INSERT INTO imports
               (source_kind, file_path, row_count, status,
                previous_balance, new_balance, period_start, period_end)
             VALUES (?, 'synth.pdf', 0, 'completed', ?, ?, ?, ?)
             RETURNING id",
        )
        .bind(source_kind)
        .bind(previous_balance)
        .bind(new_balance)
        .bind(period_start)
        .bind(period_end)
        .fetch_one(pool)
        .await
        .unwrap()
        .get(0)
    }

    async fn seed_pdf_txn(
        pool: &SqlitePool,
        account_id: i64,
        import_id: i64,
        posted_at: &str,
        amount: &str,
        tag: &str,
    ) {
        sqlx::query(
            "INSERT INTO transactions
               (account_id, posted_at, amount, currency,
                description_raw, import_id, source_row_hash)
             VALUES (?, ?, ?, 'CAD', ?, ?, ?)",
        )
        .bind(account_id)
        .bind(posted_at)
        .bind(amount)
        .bind(tag)
        .bind(import_id)
        .bind(format!("seed-{tag}"))
        .execute(pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn account_balance_anchors_on_oldest_rogers_pdf_statement() {
        // Two PDF imports: one covers Jan (previous=500), one covers Feb.
        // The Jan import is the oldest anchor — the balance
        // must equal 500 + sum(transactions on/after 2026-01-01), and a
        // transaction dated before 2026-01-01 must be ignored (its effect is
        // already folded into Jan's Previous Balance).
        let pool = open_in_memory().await.unwrap();
        let acct: i64 = sqlx::query(
            "INSERT INTO accounts (name, institution, kind, currency)
             VALUES ('A', 'Rogers', 'CreditCard', 'CAD') RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap()
        .get(0);

        let jan = seed_pdf_import(
            &pool,
            "rogers_pdf",
            "500.00",
            "600.00",
            "2026-01-01",
            "2026-01-31",
        )
        .await;
        let feb = seed_pdf_import(
            &pool,
            "rogers_pdf",
            "600.00",
            "650.00",
            "2026-02-01",
            "2026-02-28",
        )
        .await;

        // Predates the anchor — must be excluded from the sum.
        seed_pdf_txn(&pool, acct, jan, "2025-12-15T00:00:00Z", "42.00", "old").await;
        // In Jan and Feb — both included in the sum.
        seed_pdf_txn(&pool, acct, jan, "2026-01-10T00:00:00Z", "100.00", "jan").await;
        seed_pdf_txn(&pool, acct, feb, "2026-02-15T00:00:00Z", "50.00", "feb").await;

        let balances = account_balances(&pool).await.unwrap();
        // 500 (anchor) + 100 (Jan) + 50 (Feb) = 650.00
        assert_eq!(
            balances.get(&acct),
            Some(&AccountBalance::Single(Decimal::new(65000, 2)))
        );
    }

    #[tokio::test]
    async fn account_balance_anchors_on_oldest_cibc_pdf_statement() {
        // Same invariant as the Rogers test, but proves the anchor query
        // also recognizes `cibc_pdf` imports.
        let pool = open_in_memory().await.unwrap();
        let acct: i64 = sqlx::query(
            "INSERT INTO accounts (name, institution, kind, currency)
             VALUES ('A', 'CIBC', 'CreditCard', 'CAD') RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap()
        .get(0);

        let feb = seed_pdf_import(
            &pool,
            "cibc_pdf",
            "500.00",
            "539.63",
            "2026-02-01",
            "2026-02-28",
        )
        .await;
        // Predates the anchor — excluded.
        seed_pdf_txn(&pool, acct, feb, "2026-01-15T00:00:00Z", "42.00", "old").await;
        seed_pdf_txn(&pool, acct, feb, "2026-02-10T00:00:00Z", "39.63", "feb").await;

        let balances = account_balances(&pool).await.unwrap();
        // 500 (anchor) + 39.63 = 539.63
        assert_eq!(
            balances.get(&acct),
            Some(&AccountBalance::Single(Decimal::new(53963, 2)))
        );
    }

    #[tokio::test]
    async fn account_balance_without_pdf_falls_back_to_sum_all() {
        // CSV-only account: no `rogers_pdf` anchor, so the balance is the
        // sum of every transaction.
        let pool = open_in_memory().await.unwrap();
        let acct: i64 = sqlx::query(
            "INSERT INTO accounts (name, institution, kind, currency, registration)
             VALUES ('A', 'CIBC', 'Cash', 'CAD', 'NonRegistered') RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap()
        .get(0);
        sqlx::query(
            "INSERT INTO transactions (account_id, posted_at, amount, currency, description_raw)
             VALUES (?, '2026-03-15T00:00:00Z', '10.00', 'CAD', 'a'),
                    (?, '2026-03-16T00:00:00Z', '-3.00', 'CAD', 'b')",
        )
        .bind(acct)
        .bind(acct)
        .execute(&pool)
        .await
        .unwrap();

        let balances = account_balances(&pool).await.unwrap();
        assert_eq!(
            balances.get(&acct),
            Some(&AccountBalance::Single(Decimal::new(700, 2)))
        );
    }

    #[tokio::test]
    async fn account_balance_ignores_anchor_when_pdf_rows_are_off_currency() {
        // Defensive case: a `rogers_pdf` import on a CAD account whose only
        // linked transaction happens to be USD. The sum query filters by the
        // account's currency, so that USD row is excluded; the anchor join
        // must also filter by currency, otherwise the anchor would attach
        // without contributing any transactions and the balance would be
        // skewed by `previous_balance` alone. Today the importer hardcodes
        // CAD so this can't occur in practice — the test pins the invariant
        // in case that ever relaxes.
        let pool = open_in_memory().await.unwrap();
        let acct: i64 = sqlx::query(
            "INSERT INTO accounts (name, institution, kind, currency)
             VALUES ('A', 'Rogers', 'CreditCard', 'CAD') RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap()
        .get(0);

        let jan = seed_pdf_import(
            &pool,
            "rogers_pdf",
            "500.00",
            "600.00",
            "2026-01-01",
            "2026-01-31",
        )
        .await;
        // USD transaction — currency-mismatched; neither sum nor anchor
        // should see it.
        sqlx::query(
            "INSERT INTO transactions
               (account_id, posted_at, amount, currency,
                description_raw, import_id, source_row_hash)
             VALUES (?, '2026-01-10T00:00:00Z', '100.00', 'USD', 'x', ?, 'seed-x')",
        )
        .bind(acct)
        .bind(jan)
        .execute(&pool)
        .await
        .unwrap();

        let balances = account_balances(&pool).await.unwrap();
        // No CAD transactions, no anchor → account omitted from the map.
        assert_eq!(balances.get(&acct), None);
    }

    #[tokio::test]
    async fn account_balance_lists_per_currency_for_multi_currency_account() {
        // A Wise-style account (multi_currency = 1) holds rows in multiple
        // currencies. Balance must be reported per-currency, sorted by code,
        // bypassing the PDF anchor logic.
        let pool = open_in_memory().await.unwrap();
        let acct: i64 = sqlx::query(
            "INSERT INTO accounts (name, institution, kind, currency, multi_currency, registration)
             VALUES ('Wise', 'Wise', 'Cash', 'CAD', 1, 'NonRegistered') RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap()
        .get(0);
        sqlx::query(
            "INSERT INTO transactions
               (account_id, posted_at, amount, currency, description_raw)
             VALUES (?, '2026-03-15T00:00:00Z', '100.00', 'CAD', 'a'),
                    (?, '2026-03-16T00:00:00Z', '-25.00', 'CAD', 'b'),
                    (?, '2026-03-17T00:00:00Z', '7.50', 'USD', 'c'),
                    (?, '2026-03-18T00:00:00Z', '10.00', 'EUR', 'd')",
        )
        .bind(acct)
        .bind(acct)
        .bind(acct)
        .bind(acct)
        .execute(&pool)
        .await
        .unwrap();

        let balances = account_balances(&pool).await.unwrap();
        assert_eq!(
            balances.get(&acct),
            Some(&AccountBalance::MultiCurrency(vec![
                (Currency::Cad, Decimal::new(7500, 2)),
                (Currency::Eur, Decimal::new(1000, 2)),
                (Currency::Usd, Decimal::new(750, 2)),
            ]))
        );
    }

    #[tokio::test]
    async fn multi_currency_account_skips_pdf_anchor() {
        // Defensive: even if a PDF statement happens to be linked to a
        // multi_currency account (shouldn't happen in practice — no PDF
        // importer targets Wise), the anchor must not add itself in.
        let pool = open_in_memory().await.unwrap();
        let acct: i64 = sqlx::query(
            "INSERT INTO accounts (name, institution, kind, currency, multi_currency, registration)
             VALUES ('Wise', 'Wise', 'Cash', 'CAD', 1, 'NonRegistered') RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap()
        .get(0);
        let import_id = seed_pdf_import(
            &pool,
            "rogers_pdf",
            "500.00",
            "600.00",
            "2026-01-01",
            "2026-01-31",
        )
        .await;
        sqlx::query(
            "INSERT INTO transactions
               (account_id, posted_at, amount, currency,
                description_raw, import_id, source_row_hash)
             VALUES (?, '2026-03-15T00:00:00Z', '42.00', 'CAD', 'a', ?, 'mc-a')",
        )
        .bind(acct)
        .bind(import_id)
        .execute(&pool)
        .await
        .unwrap();

        let balances = account_balances(&pool).await.unwrap();
        assert_eq!(
            balances.get(&acct),
            Some(&AccountBalance::MultiCurrency(vec![(
                Currency::Cad,
                Decimal::new(4200, 2),
            )]))
        );
    }

    use time::macros::date;

    fn dec(s: &str) -> Decimal {
        s.parse().unwrap()
    }

    async fn seed_spend_txn(
        pool: &SqlitePool,
        account_id: i64,
        posted_at: &str,
        amount: &str,
        currency: &str,
        tag: &str,
    ) {
        sqlx::query(
            "INSERT INTO transactions
               (account_id, posted_at, amount, currency,
                description_raw, source_row_hash)
             VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(account_id)
        .bind(posted_at)
        .bind(amount)
        .bind(currency)
        .bind(tag)
        .bind(format!("seed-{tag}"))
        .execute(pool)
        .await
        .unwrap();
    }

    async fn seed_fx(pool: &SqlitePool, currency: &str, date: &str, rate: &str) {
        sqlx::query("INSERT INTO fx_rates (date, currency, rate_to_cad) VALUES (?, ?, ?)")
            .bind(date)
            .bind(currency)
            .bind(rate)
            .execute(pool)
            .await
            .unwrap();
    }

    #[test]
    fn granularity_bucket_of_groups_correctly() {
        // Feb 20 2026 is a Friday; ISO Monday is Feb 16.
        assert_eq!(
            Granularity::Day.bucket_of(date!(2026 - 02 - 20)),
            "2026-02-20"
        );
        assert_eq!(
            Granularity::Week.bucket_of(date!(2026 - 02 - 20)),
            "2026-02-16"
        );
        assert_eq!(
            Granularity::Month.bucket_of(date!(2026 - 02 - 20)),
            "2026-02"
        );
        assert_eq!(Granularity::Year.bucket_of(date!(2026 - 02 - 20)), "2026");
    }

    #[test]
    fn granularity_enumerate_is_inclusive_and_contiguous() {
        let buckets = Granularity::Month.enumerate(date!(2025 - 11 - 15), date!(2026 - 02 - 03));
        assert_eq!(buckets, vec!["2025-11", "2025-12", "2026-01", "2026-02"]);

        let buckets = Granularity::Day.enumerate(date!(2026 - 01 - 30), date!(2026 - 02 - 02));
        assert_eq!(
            buckets,
            vec!["2026-01-30", "2026-01-31", "2026-02-01", "2026-02-02"]
        );

        let buckets = Granularity::Year.enumerate(date!(2024 - 07 - 01), date!(2026 - 03 - 03));
        assert_eq!(buckets, vec!["2024", "2025", "2026"]);
    }

    #[tokio::test]
    async fn spending_by_bucket_sums_credit_card_charges_and_drops_payments() {
        // Two Rogers charges in March, one payment. Only the charges count.
        let pool = open_in_memory().await.unwrap();
        let acct: i64 = sqlx::query(
            "INSERT INTO accounts (name, institution, kind, currency)
             VALUES ('Rogers WE', 'Rogers', 'CreditCard', 'CAD') RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap()
        .get(0);
        seed_spend_txn(&pool, acct, "2026-03-05T00:00:00Z", "30.00", "CAD", "a").await;
        seed_spend_txn(&pool, acct, "2026-03-20T00:00:00Z", "70.00", "CAD", "b").await;
        seed_spend_txn(&pool, acct, "2026-03-25T00:00:00Z", "-500.00", "CAD", "pay").await;

        let got = cashflow_by_bucket_cad(
            &pool,
            Cashflow::Spending,
            Granularity::Month,
            date!(2026 - 01 - 01),
            date!(2026 - 03 - 31),
        )
        .await
        .unwrap();
        assert_eq!(got.buckets, vec!["2026-01", "2026-02", "2026-03"]);
        assert_eq!(got.series.len(), 1);
        let s = &got.series[0];
        assert_eq!(s.account_name, "Rogers WE");
        assert_eq!(s.data, vec![dec("0"), dec("0"), dec("100.00")]);
    }

    #[tokio::test]
    async fn spending_by_bucket_converts_non_cad_to_cad_via_fx() {
        // USD charge on Apr 2 2026; FX rate is 1.37 that day → 13.70 CAD.
        let pool = open_in_memory().await.unwrap();
        let acct: i64 = sqlx::query(
            "INSERT INTO accounts (name, institution, kind, currency)
             VALUES ('USD Card', 'Rogers', 'CreditCard', 'USD') RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap()
        .get(0);
        seed_fx(&pool, "USD", "2026-04-02", "1.37").await;
        seed_spend_txn(&pool, acct, "2026-04-02T12:00:00Z", "10.00", "USD", "usd").await;

        let got = cashflow_by_bucket_cad(
            &pool,
            Cashflow::Spending,
            Granularity::Month,
            date!(2026 - 04 - 01),
            date!(2026 - 04 - 30),
        )
        .await
        .unwrap();
        assert_eq!(got.series.len(), 1);
        assert_eq!(got.series[0].data, vec![dec("13.70")]);
    }

    #[tokio::test]
    async fn spending_by_bucket_forward_fills_fx_over_weekends() {
        // Weekend charge (Apr 4 = Saturday). Only the Friday rate is cached;
        // the conversion must fall back to it.
        let pool = open_in_memory().await.unwrap();
        let acct: i64 = sqlx::query(
            "INSERT INTO accounts (name, institution, kind, currency)
             VALUES ('EUR Card', 'Rogers', 'CreditCard', 'EUR') RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap()
        .get(0);
        seed_fx(&pool, "EUR", "2026-04-03", "1.50").await; // Friday
        seed_spend_txn(&pool, acct, "2026-04-04T10:00:00Z", "20.00", "EUR", "sat").await;

        let got = cashflow_by_bucket_cad(
            &pool,
            Cashflow::Spending,
            Granularity::Month,
            date!(2026 - 04 - 01),
            date!(2026 - 04 - 30),
        )
        .await
        .unwrap();
        assert_eq!(got.series[0].data, vec![dec("30.00")]); // 20 * 1.50
    }

    #[tokio::test]
    async fn spending_by_bucket_skips_txn_when_no_fx_rate_on_or_before() {
        // USD charge before any cached rate exists: skipped, not errored.
        let pool = open_in_memory().await.unwrap();
        let acct: i64 = sqlx::query(
            "INSERT INTO accounts (name, institution, kind, currency)
             VALUES ('USD', 'Rogers', 'CreditCard', 'USD') RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap()
        .get(0);
        seed_fx(&pool, "USD", "2026-04-10", "1.37").await;
        seed_spend_txn(&pool, acct, "2026-04-01T00:00:00Z", "10.00", "USD", "early").await;

        let got = cashflow_by_bucket_cad(
            &pool,
            Cashflow::Spending,
            Granularity::Month,
            date!(2026 - 04 - 01),
            date!(2026 - 04 - 30),
        )
        .await
        .unwrap();
        // Skipped → the account contributes zero and is filtered out entirely.
        assert!(got.series.is_empty(), "got {:?}", got.series);
    }

    #[tokio::test]
    async fn spending_by_bucket_cash_account_counts_negative_as_outflow() {
        // Cash account: withdrawals (negative) are spending; deposits (positive)
        // are not.
        let pool = open_in_memory().await.unwrap();
        let acct: i64 = sqlx::query(
            "INSERT INTO accounts (name, institution, kind, currency, registration)
             VALUES ('Chequing', 'CIBC', 'Cash', 'CAD', 'NonRegistered') RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap()
        .get(0);
        seed_spend_txn(&pool, acct, "2026-03-05T00:00:00Z", "-40.00", "CAD", "w").await;
        seed_spend_txn(&pool, acct, "2026-03-10T00:00:00Z", "100.00", "CAD", "d").await;

        let got = cashflow_by_bucket_cad(
            &pool,
            Cashflow::Spending,
            Granularity::Month,
            date!(2026 - 03 - 01),
            date!(2026 - 03 - 31),
        )
        .await
        .unwrap();
        assert_eq!(got.series.len(), 1);
        assert_eq!(got.series[0].data, vec![dec("40.00")]);
    }

    #[tokio::test]
    async fn spending_by_bucket_drops_accounts_with_zero_spend() {
        // A second account exists but only has a payment (refund-shaped);
        // it must not appear in series even though other accounts do.
        let pool = open_in_memory().await.unwrap();
        let charger: i64 = sqlx::query(
            "INSERT INTO accounts (name, institution, kind, currency)
             VALUES ('Spender', 'Rogers', 'CreditCard', 'CAD') RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap()
        .get(0);
        let refunder: i64 = sqlx::query(
            "INSERT INTO accounts (name, institution, kind, currency)
             VALUES ('NoSpend', 'CIBC', 'CreditCard', 'CAD') RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap()
        .get(0);
        seed_spend_txn(&pool, charger, "2026-03-05T00:00:00Z", "10.00", "CAD", "a").await;
        seed_spend_txn(
            &pool,
            refunder,
            "2026-03-06T00:00:00Z",
            "-50.00",
            "CAD",
            "r",
        )
        .await;

        let got = cashflow_by_bucket_cad(
            &pool,
            Cashflow::Spending,
            Granularity::Month,
            date!(2026 - 03 - 01),
            date!(2026 - 03 - 31),
        )
        .await
        .unwrap();
        assert_eq!(got.series.len(), 1);
        assert_eq!(got.series[0].account_name, "Spender");
    }

    #[tokio::test]
    async fn income_by_bucket_sums_cash_inflows_only() {
        // Chequing account: a deposit (positive) is income, a withdrawal
        // (negative) is not. CC refunds on another account must not show up
        // as income either.
        let pool = open_in_memory().await.unwrap();
        let chequing: i64 = sqlx::query(
            "INSERT INTO accounts (name, institution, kind, currency, registration)
             VALUES ('Chequing', 'CIBC', 'Cash', 'CAD', 'NonRegistered') RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap()
        .get(0);
        let cc: i64 = sqlx::query(
            "INSERT INTO accounts (name, institution, kind, currency)
             VALUES ('Card', 'Rogers', 'CreditCard', 'CAD') RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap()
        .get(0);
        seed_spend_txn(
            &pool,
            chequing,
            "2026-03-05T00:00:00Z",
            "2500.00",
            "CAD",
            "pay",
        )
        .await;
        seed_spend_txn(
            &pool,
            chequing,
            "2026-03-10T00:00:00Z",
            "-40.00",
            "CAD",
            "wdr",
        )
        .await;
        seed_spend_txn(&pool, cc, "2026-03-12T00:00:00Z", "-15.00", "CAD", "refund").await;

        let got = cashflow_by_bucket_cad(
            &pool,
            Cashflow::Income,
            Granularity::Month,
            date!(2026 - 03 - 01),
            date!(2026 - 03 - 31),
        )
        .await
        .unwrap();
        assert_eq!(got.series.len(), 1);
        assert_eq!(got.series[0].account_name, "Chequing");
        assert_eq!(got.series[0].data, vec![dec("2500.00")]);
    }

    #[tokio::test]
    async fn income_excludes_rows_tagged_interest_and_dividends() {
        // A row categorized as `interest_and_dividends` (HISA interest,
        // investment dividends) represents passive return on capital, not
        // earned income. /income totals must skip it so the chart shows
        // earned money only.
        let pool = open_in_memory().await.unwrap();
        let chequing: i64 = sqlx::query(
            "INSERT INTO accounts (name, institution, kind, currency, registration)
             VALUES ('Chequing', 'CIBC', 'Cash', 'CAD', 'NonRegistered') RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap()
        .get(0);
        // Interest category id is seeded by migration 0010.
        let interest_cat: i64 = sqlx::query(
            "SELECT id FROM categories
             WHERE parent_id IS NULL
               AND name = 'Interest'
               AND kind = 'interest_and_dividends'",
        )
        .fetch_one(&pool)
        .await
        .unwrap()
        .get(0);

        // Salary: earned, counts.
        seed_spend_txn(
            &pool,
            chequing,
            "2026-03-05T00:00:00Z",
            "2000.00",
            "CAD",
            "salary",
        )
        .await;
        // Interest row: tagged to the seeded Interest category.
        sqlx::query(
            "INSERT INTO transactions
               (account_id, posted_at, amount, currency,
                description_raw, source_row_hash, category_id)
             VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(chequing)
        .bind("2026-03-31T00:00:00Z")
        .bind("10.00")
        .bind("CAD")
        .bind("Interest received")
        .bind("seed-interest")
        .bind(interest_cat)
        .execute(&pool)
        .await
        .unwrap();

        let got = cashflow_by_bucket_cad(
            &pool,
            Cashflow::Income,
            Granularity::Month,
            date!(2026 - 03 - 01),
            date!(2026 - 03 - 31),
        )
        .await
        .unwrap();
        assert_eq!(got.series.len(), 1);
        // 2000 only — the 10.00 interest row is excluded.
        assert_eq!(got.series[0].data, vec![dec("2000.00")]);
    }

    #[tokio::test]
    async fn income_excludes_rows_tagged_rewards_and_grants() {
        // A row tagged `rewards_and_grants` (RESP grant, account-opening
        // giveaway, fee refund) is a windfall, not earned income.
        // /income totals must skip it alongside interest/dividends.
        let pool = open_in_memory().await.unwrap();
        let chequing: i64 = sqlx::query(
            "INSERT INTO accounts (name, institution, kind, currency, registration)
             VALUES ('Chequing', 'Wealthsimple', 'Cash', 'CAD', 'NonRegistered') RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap()
        .get(0);
        // Rewards & grants root is seeded by migration 0011.
        let rewards_cat: i64 = sqlx::query(
            "SELECT id FROM categories
             WHERE parent_id IS NULL
               AND name = 'Rewards & grants'
               AND kind = 'rewards_and_grants'",
        )
        .fetch_one(&pool)
        .await
        .unwrap()
        .get(0);

        seed_spend_txn(
            &pool,
            chequing,
            "2026-03-05T00:00:00Z",
            "2000.00",
            "CAD",
            "salary",
        )
        .await;
        sqlx::query(
            "INSERT INTO transactions
               (account_id, posted_at, amount, currency,
                description_raw, source_row_hash, category_id)
             VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(chequing)
        .bind("2026-03-26T00:00:00Z")
        .bind("50.00")
        .bind("CAD")
        .bind("Grant payment")
        .bind("seed-grant")
        .bind(rewards_cat)
        .execute(&pool)
        .await
        .unwrap();

        let got = cashflow_by_bucket_cad(
            &pool,
            Cashflow::Income,
            Granularity::Month,
            date!(2026 - 03 - 01),
            date!(2026 - 03 - 31),
        )
        .await
        .unwrap();
        assert_eq!(got.series.len(), 1);
        assert_eq!(got.series[0].data, vec![dec("2000.00")]);
    }

    #[tokio::test]
    async fn detect_transfers_pairs_chequing_to_investment() {
        // Classic contribution: -500 on chequing on Mar 5, +500 on investment
        // on Mar 6. Both rows must be flagged and excluded from spending.
        let pool = open_in_memory().await.unwrap();
        let chequing: i64 = sqlx::query(
            "INSERT INTO accounts (name, institution, kind, currency, registration)
             VALUES ('Chequing', 'CIBC', 'Cash', 'CAD', 'NonRegistered') RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap()
        .get(0);
        let broker: i64 = sqlx::query(
            "INSERT INTO accounts (name, institution, kind, currency, registration)
             VALUES ('Wealthsimple', 'Wealthsimple', 'Investment', 'CAD', 'NonRegistered') RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap()
        .get(0);
        seed_spend_txn(
            &pool,
            chequing,
            "2026-03-05T00:00:00Z",
            "-500.00",
            "CAD",
            "out",
        )
        .await;
        seed_spend_txn(&pool, broker, "2026-03-06T00:00:00Z", "500.00", "CAD", "in").await;

        let transfers = detect_transfer_ids(&pool).await.unwrap();
        assert_eq!(transfers.len(), 2);

        // Spending should not include the chequing outflow.
        let spending = cashflow_by_bucket_cad(
            &pool,
            Cashflow::Spending,
            Granularity::Month,
            date!(2026 - 03 - 01),
            date!(2026 - 03 - 31),
        )
        .await
        .unwrap();
        assert!(spending.series.is_empty(), "got {:?}", spending.series);

        // Income should not include the investment inflow.
        let income = cashflow_by_bucket_cad(
            &pool,
            Cashflow::Income,
            Granularity::Month,
            date!(2026 - 03 - 01),
            date!(2026 - 03 - 31),
        )
        .await
        .unwrap();
        assert!(income.series.is_empty(), "got {:?}", income.series);
    }

    #[tokio::test]
    async fn detect_transfers_pairs_cc_payment_from_chequing() {
        // -1000 on chequing on Apr 1 and -1000 on the CC on Apr 3 is a
        // payment. Both must drop out of spending.
        let pool = open_in_memory().await.unwrap();
        let chequing: i64 = sqlx::query(
            "INSERT INTO accounts (name, institution, kind, currency, registration)
             VALUES ('Chequing', 'CIBC', 'Cash', 'CAD', 'NonRegistered') RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap()
        .get(0);
        let cc: i64 = sqlx::query(
            "INSERT INTO accounts (name, institution, kind, currency)
             VALUES ('Card', 'Rogers', 'CreditCard', 'CAD') RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap()
        .get(0);
        seed_spend_txn(
            &pool,
            chequing,
            "2026-04-01T00:00:00Z",
            "-1000.00",
            "CAD",
            "pay",
        )
        .await;
        seed_spend_txn(
            &pool,
            cc,
            "2026-04-03T00:00:00Z",
            "-1000.00",
            "CAD",
            "apply",
        )
        .await;
        // Plus a real charge on the card that must still count as spending.
        seed_spend_txn(&pool, cc, "2026-04-10T00:00:00Z", "25.00", "CAD", "coffee").await;

        let transfers = detect_transfer_ids(&pool).await.unwrap();
        assert_eq!(transfers.len(), 2);

        let spending = cashflow_by_bucket_cad(
            &pool,
            Cashflow::Spending,
            Granularity::Month,
            date!(2026 - 04 - 01),
            date!(2026 - 04 - 30),
        )
        .await
        .unwrap();
        assert_eq!(spending.series.len(), 1);
        assert_eq!(spending.series[0].account_name, "Card");
        assert_eq!(spending.series[0].data, vec![dec("25.00")]);
    }

    #[tokio::test]
    async fn detect_transfers_leaves_unpaired_rows_alone() {
        // -500 on chequing and +600 on investment aren't a pair (different
        // magnitudes). The chequing row still shows up as spending.
        let pool = open_in_memory().await.unwrap();
        let chequing: i64 = sqlx::query(
            "INSERT INTO accounts (name, institution, kind, currency, registration)
             VALUES ('Chequing', 'CIBC', 'Cash', 'CAD', 'NonRegistered') RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap()
        .get(0);
        let broker: i64 = sqlx::query(
            "INSERT INTO accounts (name, institution, kind, currency, registration)
             VALUES ('Broker', 'Wealthsimple', 'Investment', 'CAD', 'NonRegistered') RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap()
        .get(0);
        seed_spend_txn(
            &pool,
            chequing,
            "2026-03-05T00:00:00Z",
            "-500.00",
            "CAD",
            "out",
        )
        .await;
        seed_spend_txn(
            &pool,
            broker,
            "2026-03-06T00:00:00Z",
            "600.00",
            "CAD",
            "mismatch",
        )
        .await;

        let transfers = detect_transfer_ids(&pool).await.unwrap();
        assert!(transfers.is_empty());

        let spending = cashflow_by_bucket_cad(
            &pool,
            Cashflow::Spending,
            Granularity::Month,
            date!(2026 - 03 - 01),
            date!(2026 - 03 - 31),
        )
        .await
        .unwrap();
        assert_eq!(spending.series.len(), 1);
        assert_eq!(spending.series[0].data, vec![dec("500.00")]);
    }

    #[tokio::test]
    async fn detect_transfers_ignores_rows_outside_date_tolerance() {
        // -500 on chequing on Mar 1, +500 on investment on Mar 15 — 14 days
        // apart, well past the ±3-day tolerance. Not a pair.
        let pool = open_in_memory().await.unwrap();
        let chequing: i64 = sqlx::query(
            "INSERT INTO accounts (name, institution, kind, currency, registration)
             VALUES ('Chequing', 'CIBC', 'Cash', 'CAD', 'NonRegistered') RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap()
        .get(0);
        let broker: i64 = sqlx::query(
            "INSERT INTO accounts (name, institution, kind, currency, registration)
             VALUES ('Broker', 'Wealthsimple', 'Investment', 'CAD', 'NonRegistered') RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap()
        .get(0);
        seed_spend_txn(
            &pool,
            chequing,
            "2026-03-01T00:00:00Z",
            "-500.00",
            "CAD",
            "a",
        )
        .await;
        seed_spend_txn(&pool, broker, "2026-03-15T00:00:00Z", "500.00", "CAD", "b").await;

        let transfers = detect_transfer_ids(&pool).await.unwrap();
        assert!(transfers.is_empty());
    }

    #[tokio::test]
    async fn detect_transfers_requires_distinct_accounts() {
        // Two offsetting rows on the same chequing account must NOT pair
        // (that's a refund/reversal, not a transfer).
        let pool = open_in_memory().await.unwrap();
        let chequing: i64 = sqlx::query(
            "INSERT INTO accounts (name, institution, kind, currency, registration)
             VALUES ('Chequing', 'CIBC', 'Cash', 'CAD', 'NonRegistered') RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap()
        .get(0);
        seed_spend_txn(
            &pool,
            chequing,
            "2026-03-05T00:00:00Z",
            "-50.00",
            "CAD",
            "out",
        )
        .await;
        seed_spend_txn(
            &pool,
            chequing,
            "2026-03-06T00:00:00Z",
            "50.00",
            "CAD",
            "reverse",
        )
        .await;

        let transfers = detect_transfer_ids(&pool).await.unwrap();
        assert!(transfers.is_empty());
    }

    #[tokio::test]
    async fn detect_transfers_pairs_investment_to_investment() {
        // Moving $200 from one investment to another is still a transfer —
        // neither leg should count as spending or income.
        let pool = open_in_memory().await.unwrap();
        let a: i64 = sqlx::query(
            "INSERT INTO accounts (name, institution, kind, currency, registration)
             VALUES ('Broker A', 'Wealthsimple', 'Investment', 'CAD', 'NonRegistered') RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap()
        .get(0);
        let b: i64 = sqlx::query(
            "INSERT INTO accounts (name, institution, kind, currency, registration)
             VALUES ('Broker B', 'Wealthsimple', 'Investment', 'CAD', 'NonRegistered') RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap()
        .get(0);
        seed_spend_txn(&pool, a, "2026-03-05T00:00:00Z", "-200.00", "CAD", "out").await;
        seed_spend_txn(&pool, b, "2026-03-05T00:00:00Z", "200.00", "CAD", "in").await;

        let transfers = detect_transfer_ids(&pool).await.unwrap();
        assert_eq!(transfers.len(), 2);
    }
}
