//! Server-rendered HTML views. `maud` templates are type-checked at compile
//! time and emit into `axum` `Response`s directly (via the `axum` feature).

use std::collections::HashMap;

use axum::extract::{Form, Multipart, Path, Query, State};
use axum::response::Redirect;
use maud::{html, Markup, DOCTYPE};
use rust_decimal::Decimal;
use serde::Deserialize;

use crate::http::{AppState, WebError};
use crate::storage::repo::{self, TransactionListItem};
use crate::{Account, AccountId, AccountKind, Currency};

const ACCOUNT_KINDS: &[AccountKind] = &[
    AccountKind::Cash,
    AccountKind::CreditCard,
    AccountKind::Brokerage,
];

const CURRENCIES: &[Currency] = &[Currency::Cad, Currency::Usd, Currency::Eur];

pub async fn index() -> Redirect {
    Redirect::to("/accounts")
}

#[derive(Debug, Deserialize, Default)]
pub struct AccountsFlash {
    pub created: Option<String>,
    pub updated: Option<String>,
    pub deleted: Option<String>,
    pub imported: Option<String>,
    pub files: Option<usize>,
    pub total: Option<usize>,
    pub inserted: Option<usize>,
    pub skipped: Option<usize>,
    pub error: Option<String>,
}

pub async fn accounts_page(
    Query(flash): Query<AccountsFlash>,
    State(state): State<AppState>,
) -> Result<Markup, WebError> {
    let accounts = repo::list_accounts(&state.pool).await?;
    let balances = repo::account_balances(&state.pool).await?;
    Ok(layout(
        "Accounts",
        html! {
            h1 { "Accounts" }
            @if let Some(msg) = &flash.error {
                p.flash.error { "Import failed: " (msg) }
            }
            @if let Some(name) = &flash.created {
                p.flash { "Created account " strong { (name) } "." }
            }
            @if let Some(name) = &flash.updated {
                p.flash { "Updated account " strong { (name) } "." }
            }
            @if let Some(name) = &flash.deleted {
                p.flash { "Deleted account " strong { (name) } " and its transactions." }
            }
            @if let Some(name) = &flash.imported {
                p.flash {
                    "Imported into " strong { (name) } " from "
                    (flash.files.unwrap_or(1)) " file(s): "
                    (flash.total.unwrap_or(0)) " row(s), "
                    (flash.inserted.unwrap_or(0)) " new, "
                    (flash.skipped.unwrap_or(0)) " duplicates."
                }
            }
            @if accounts.is_empty() {
                p.empty { "No accounts yet. Create one below." }
            } @else {
                table.grid {
                    thead {
                        tr {
                            th { "Name" }
                            th { "Institution" }
                            th { "Kind" }
                            th { "Currency" }
                            th.num { "Balance" }
                            th.num { "Transactions" }
                            th { "Import" }
                            th { "Actions" }
                        }
                    }
                    tbody {
                        @for a in &accounts {
                            (account_row(a, &balances))
                        }
                    }
                }
            }
            section.new-account {
                h2 { "New account" }
                form method="post" action="/accounts" {
                    label {
                        "Name "
                        input type="text" name="name" required placeholder="e.g. CIBC Dividend";
                    }
                    label {
                        "Institution "
                        input type="text" name="institution" required placeholder="e.g. CIBC";
                    }
                    label {
                        "Kind "
                        select name="kind" required {
                            @for k in ACCOUNT_KINDS {
                                option value=(k) { (k) }
                            }
                        }
                    }
                    label {
                        "Currency "
                        select name="currency" required {
                            @for c in CURRENCIES {
                                option value=(c.code()) { (c.code()) }
                            }
                        }
                    }
                    button type="submit" { "Create" }
                }
            }
        },
    ))
}

#[derive(Debug, Deserialize)]
pub struct NewAccountForm {
    pub name: String,
    pub institution: String,
    pub kind: String,
    pub currency: String,
}

pub async fn create_account(
    State(state): State<AppState>,
    Form(form): Form<NewAccountForm>,
) -> Result<Redirect, WebError> {
    let name = form.name.trim();
    let institution = form.institution.trim();
    if name.is_empty() || institution.is_empty() {
        return Err(WebError(anyhow::anyhow!(
            "name and institution are required"
        )));
    }
    let kind: AccountKind = form
        .kind
        .parse()
        .map_err(|_| anyhow::anyhow!("unknown account kind {:?}", form.kind))?;
    let currency: Currency = form
        .currency
        .parse()
        .map_err(|_| anyhow::anyhow!("unknown currency {:?}", form.currency))?;

    repo::create_account(&state.pool, name, institution, kind, currency).await?;

    let qs = form_urlencoded::Serializer::new(String::new())
        .append_pair("created", name)
        .finish();
    Ok(Redirect::to(&format!("/accounts?{qs}")))
}

pub async fn edit_account_page(
    Path(account_id): Path<i64>,
    State(state): State<AppState>,
) -> Result<Markup, WebError> {
    let acct = repo::get_account(&state.pool, AccountId(account_id))
        .await?
        .ok_or_else(|| anyhow::anyhow!("account {account_id} not found"))?;
    let update_action = format!("/accounts/{}", acct.id.0);
    Ok(layout(
        "Edit account",
        html! {
            h1 { "Edit account" }
            form.edit-account method="post" action=(update_action) {
                label {
                    "Name "
                    input type="text" name="name" required value=(acct.name);
                }
                label {
                    "Institution "
                    input type="text" name="institution" required value=(acct.institution);
                }
                label {
                    "Kind "
                    select name="kind" required {
                        @for k in ACCOUNT_KINDS {
                            option value=(k) selected[*k == acct.kind] { (k) }
                        }
                    }
                }
                label {
                    "Currency "
                    select name="currency" required {
                        @for c in CURRENCIES {
                            option value=(c.code()) selected[*c == acct.currency] { (c.code()) }
                        }
                    }
                }
                button type="submit" { "Save" }
                a href="/accounts" { "Cancel" }
            }
        },
    ))
}

pub async fn update_account(
    Path(account_id): Path<i64>,
    State(state): State<AppState>,
    Form(form): Form<NewAccountForm>,
) -> Result<Redirect, WebError> {
    let name = form.name.trim();
    let institution = form.institution.trim();
    if name.is_empty() || institution.is_empty() {
        return Err(WebError(anyhow::anyhow!(
            "name and institution are required"
        )));
    }
    let kind: AccountKind = form
        .kind
        .parse()
        .map_err(|_| anyhow::anyhow!("unknown account kind {:?}", form.kind))?;
    let currency: Currency = form
        .currency
        .parse()
        .map_err(|_| anyhow::anyhow!("unknown currency {:?}", form.currency))?;

    let found = repo::update_account(
        &state.pool,
        AccountId(account_id),
        name,
        institution,
        kind,
        currency,
    )
    .await?;
    if !found {
        return Err(WebError(anyhow::anyhow!("account {account_id} not found")));
    }

    let qs = form_urlencoded::Serializer::new(String::new())
        .append_pair("updated", name)
        .finish();
    Ok(Redirect::to(&format!("/accounts?{qs}")))
}

pub async fn delete_account(
    Path(account_id): Path<i64>,
    State(state): State<AppState>,
) -> Result<Redirect, WebError> {
    let acct = repo::get_account(&state.pool, AccountId(account_id))
        .await?
        .ok_or_else(|| anyhow::anyhow!("account {account_id} not found"))?;
    let name = acct.name.clone();
    let removed = repo::delete_account(&state.pool, acct.id).await?;
    if !removed {
        return Err(WebError(anyhow::anyhow!(
            "account {account_id} disappeared mid-request"
        )));
    }
    let qs = form_urlencoded::Serializer::new(String::new())
        .append_pair("deleted", &name)
        .finish();
    Ok(Redirect::to(&format!("/accounts?{qs}")))
}

pub async fn import_into_account(
    Path(account_id): Path<i64>,
    State(state): State<AppState>,
    mut multipart: Multipart,
) -> Result<Redirect, WebError> {
    let mut source: Option<String> = None;
    let mut files: Vec<(Option<String>, Vec<u8>)> = Vec::new();

    // Any failure reading the multipart body (including the body-size limit
    // being exceeded, or the browser closing the connection mid-upload) is
    // converted to a flash redirect rather than a 500, so the user gets a
    // readable banner on /accounts instead of a blank page.
    loop {
        let field = match multipart.next_field().await {
            Ok(Some(f)) => f,
            Ok(None) => break,
            Err(e) => return Ok(import_error_redirect(&format_upload_err(&e))),
        };
        match field.name() {
            Some("source") => match field.text().await {
                Ok(t) => source = Some(t),
                Err(e) => return Ok(import_error_redirect(&format_upload_err(&e))),
            },
            Some("file") => {
                let name = field.file_name().map(|s| s.to_string());
                let bytes = match field.bytes().await {
                    Ok(b) => b,
                    Err(e) => return Ok(import_error_redirect(&format_upload_err(&e))),
                };
                if !bytes.is_empty() {
                    files.push((name, bytes.to_vec()));
                }
            }
            _ => {}
        }
    }

    let Some(source) = source else {
        return Ok(import_error_redirect("missing `source` field"));
    };
    if files.is_empty() {
        return Ok(import_error_redirect("no file uploaded"));
    }

    let acct = AccountId(account_id);
    let mut totals = crate::import::ImportSummary::default();
    for (label, bytes) in &files {
        // "auto" picks the importer per-file by content-sniffing, so a
        // mixed batch (e.g. one PDF + one CSV) imports without the user
        // having to split it up. An explicit `source` still overrides.
        let kind = match source.as_str() {
            "auto" => match crate::import::detect_source(bytes) {
                Some(k) => k,
                None => {
                    let name = label.as_deref().unwrap_or("file");
                    return Ok(import_error_redirect(&format!(
                        "{name}: {}",
                        crate::import::ImportError::DetectionFailed
                    )));
                }
            },
            other => match other.parse::<crate::import::ImportKind>() {
                Ok(k) => k,
                Err(_) => return Ok(import_error_redirect(&format!("unknown source {other:?}"))),
            },
        };
        let result =
            crate::import::import_bytes_as(&state.pool, acct, kind, bytes, label.as_deref()).await;
        match result {
            Ok(s) => {
                totals.total += s.total;
                totals.inserted += s.inserted;
                totals.skipped_duplicates += s.skipped_duplicates;
            }
            Err(e) => {
                // Partial inserts from earlier files in this batch stay
                // committed (each importer owns its own tx). Dedup on
                // source_row_hash makes re-uploading the whole set safe.
                let name = label.as_deref().unwrap_or("file");
                return Ok(import_error_redirect(&format!("{name}: {e}")));
            }
        }
    }

    // Look up the account name for the flash message so the user sees which
    // account they just imported into.
    let accounts = repo::list_accounts(&state.pool).await?;
    let name = accounts
        .iter()
        .find(|a| a.id.0 == account_id)
        .map(|a| a.name.clone())
        .unwrap_or_else(|| format!("#{account_id}"));

    let qs = form_urlencoded::Serializer::new(String::new())
        .append_pair("imported", &name)
        .append_pair("files", &files.len().to_string())
        .append_pair("total", &totals.total.to_string())
        .append_pair("inserted", &totals.inserted.to_string())
        .append_pair("skipped", &totals.skipped_duplicates.to_string())
        .finish();
    Ok(Redirect::to(&format!("/accounts?{qs}")))
}

fn import_error_redirect(msg: &str) -> Redirect {
    let qs = form_urlencoded::Serializer::new(String::new())
        .append_pair("error", msg)
        .finish();
    Redirect::to(&format!("/accounts?{qs}"))
}

/// Multipart errors from axum are terse ("Error parsing multipart/form-data
/// request") and don't identify the cause. The most common cause here is the
/// body-size limit being exceeded, so name it explicitly in the flash.
fn format_upload_err(e: &axum::extract::multipart::MultipartError) -> String {
    let status = e.status();
    if status == axum::http::StatusCode::PAYLOAD_TOO_LARGE {
        "upload too large — try importing fewer files at once".to_string()
    } else {
        format!("could not read upload: {e}")
    }
}

fn account_row(a: &Account, balances: &HashMap<i64, Decimal>) -> Markup {
    let raw = balances.get(&a.id.0).copied().unwrap_or(Decimal::ZERO);
    // Show the balance from the account holder's perspective: positive means
    // "you have this much", negative means "you owe / overdrawn". For a
    // CreditCard the CSV sum runs positive when you owe money, so flip it.
    let display = match a.kind {
        AccountKind::CreditCard => -raw,
        AccountKind::Cash | AccountKind::Brokerage => raw,
    };
    let balance_class = if display.is_zero() {
        "num"
    } else if display.is_sign_negative() {
        "num neg"
    } else {
        "num pos"
    };
    let tx_href = format!("/transactions?account_id={}", a.id.0);
    let import_action = format!("/accounts/{}/import", a.id.0);
    let edit_href = format!("/accounts/{}/edit", a.id.0);
    let delete_action = format!("/accounts/{}/delete", a.id.0);
    let confirm = format!(
        "Delete {} and all its transactions? This cannot be undone.",
        a.name
    );
    html! {
        tr {
            td { (a.name) }
            td { (a.institution) }
            td { (a.kind) }
            td { (a.currency.code()) }
            td class=(balance_class) { (format_money(display, a.currency.code())) }
            td.num { a href=(tx_href) { "View" } }
            td.import-cell {
                form method="post" action=(import_action) enctype="multipart/form-data" {
                    select name="source" required {
                        option value="auto" selected { "Auto-detect" }
                        option value="rogers" { "Rogers CSV" }
                        option value="cibc" { "CIBC CSV" }
                        option value="rogers_pdf" { "Rogers PDF statement" }
                    }
                    input type="file" name="file" accept=".csv,text/csv,.pdf,application/pdf" multiple required;
                    button type="submit" { "Import" }
                }
            }
            td.actions-cell {
                a.btn href=(edit_href) { "Edit" }
                form method="post" action=(delete_action) onsubmit=(format!("return confirm({:?})", confirm)) {
                    button.btn.danger type="submit" { "Delete" }
                }
            }
        }
    }
}

#[derive(Debug, Deserialize, Default)]
pub struct TransactionsQuery {
    // The "All accounts" option in the filter form submits `account_id=`
    // (empty string). Without the custom deserializer, serde tries to parse
    // that as an i64 and fails with a 500. Treat empty / missing as `None`.
    #[serde(default, deserialize_with = "empty_string_as_none")]
    pub account_id: Option<i64>,
    #[serde(default, deserialize_with = "empty_string_as_none")]
    pub limit: Option<i64>,
}

fn empty_string_as_none<'de, D, T>(de: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: std::str::FromStr,
    T::Err: std::fmt::Display,
{
    let opt = Option::<String>::deserialize(de)?;
    match opt.as_deref() {
        None | Some("") => Ok(None),
        Some(s) => s.parse::<T>().map(Some).map_err(serde::de::Error::custom),
    }
}

pub async fn transactions_page(
    Query(q): Query<TransactionsQuery>,
    State(state): State<AppState>,
) -> Result<Markup, WebError> {
    let limit = q.limit.unwrap_or(200).clamp(1, 1000);
    let account_filter = q.account_id.map(AccountId);
    let accounts = repo::list_accounts(&state.pool).await?;
    let txns = repo::list_transactions(&state.pool, account_filter, limit).await?;

    let selected_name = q.account_id.and_then(|id| {
        accounts
            .iter()
            .find(|a| a.id.0 == id)
            .map(|a| a.name.clone())
    });

    Ok(layout(
        "Transactions",
        html! {
            h1 {
                "Transactions"
                @if let Some(name) = &selected_name {
                    " — " (name)
                }
            }
            form.filters method="get" action="/transactions" {
                label {
                    "Account "
                    select name="account_id" onchange="this.form.submit()" {
                        option value="" selected[q.account_id.is_none()] { "All" }
                        @for a in &accounts {
                            option value=(a.id.0) selected[q.account_id == Some(a.id.0)] {
                                (a.name)
                            }
                        }
                    }
                }
                button type="submit" { "Filter" }
            }
            @if txns.is_empty() {
                p.empty { "No transactions match this filter." }
            } @else {
                table.grid {
                    thead {
                        tr {
                            th { "Date" }
                            th { "Account" }
                            th { "Description" }
                            th { "Merchant" }
                            th.num { "Amount" }
                        }
                    }
                    tbody {
                        @for t in &txns {
                            (transaction_row(t))
                        }
                    }
                }
                p.count { (txns.len()) " row(s), newest first" }
            }
        },
    ))
}

fn transaction_row(t: &TransactionListItem) -> Markup {
    let date = t.posted_at.date();
    // For asset accounts (Cash, Brokerage) a positive amount means money in →
    // green. For liability accounts (CreditCard) the CSVs store charges as
    // positive (new debt, red) and payments/refunds as negative (money back,
    // green) — so the sign-to-color mapping is inverted.
    let inflow = match t.account_kind {
        AccountKind::CreditCard => t.amount.is_sign_negative(),
        AccountKind::Cash | AccountKind::Brokerage => !t.amount.is_sign_negative(),
    };
    let amount_class = if inflow { "num pos" } else { "num neg" };
    html! {
        tr {
            td { (date) }
            td { (t.account_name) }
            td { (t.description_raw) }
            td { (t.merchant.as_deref().unwrap_or("")) }
            td class=(amount_class) { (format_money(t.amount, t.currency.code())) }
        }
    }
}

fn format_money(amount: Decimal, code: &str) -> String {
    // Two fractional digits for CAD/USD/EUR; matches how the CSV importers
    // store it. Negative sign is part of the number already.
    format!("{:.2} {}", amount, code)
}

fn layout(title: &str, body: Markup) -> Markup {
    html! {
        (DOCTYPE)
        html lang="en" {
            head {
                meta charset="utf-8";
                meta name="viewport" content="width=device-width, initial-scale=1";
                title { (title) " · nutstash" }
                style { (STYLESHEET) }
            }
            body {
                nav {
                    a href="/accounts" { "Accounts" }
                    a href="/transactions" { "Transactions" }
                }
                main { (body) }
            }
        }
    }
}

const STYLESHEET: &str = r#"
:root {
    color-scheme: light dark;
    font: 15px/1.45 system-ui, sans-serif;
    --neg: #c0392b;
    --pos: #1e824c;
}
@media (prefers-color-scheme: dark) {
    :root { --neg: #ff6b6b; --pos: #5ed297; }
}
body { margin: 0; background: Canvas; color: CanvasText; }
nav { padding: .75rem 1rem; border-bottom: 1px solid color-mix(in srgb, CanvasText 15%, transparent); display: flex; gap: 1rem; }
nav a { text-decoration: none; color: inherit; font-weight: 600; }
main { padding: 1rem 1.25rem; max-width: 72rem; margin: 0 auto; }
h1 { margin: 0 0 1rem; font-size: 1.25rem; }
.grid { width: 100%; border-collapse: collapse; font-variant-numeric: tabular-nums; }
.grid th, .grid td { padding: .4rem .6rem; border-bottom: 1px solid color-mix(in srgb, CanvasText 10%, transparent); text-align: left; vertical-align: top; }
.grid th { font-weight: 600; text-align: left; }
.grid td.num, .grid th.num { text-align: right; }
.neg { color: var(--neg); }
.pos { color: var(--pos); }
.empty { color: color-mix(in srgb, CanvasText 60%, transparent); }
.filters { margin-bottom: 1rem; }
.count { color: color-mix(in srgb, CanvasText 60%, transparent); margin-top: .5rem; font-size: .85rem; }
.flash { padding: .5rem .75rem; border-radius: .25rem; background: color-mix(in srgb, var(--pos) 15%, transparent); border: 1px solid var(--pos); margin: 0 0 1rem; }
.flash.error { background: color-mix(in srgb, var(--neg) 15%, transparent); border-color: var(--neg); }
.new-account { margin-top: 2rem; padding-top: 1rem; border-top: 1px solid color-mix(in srgb, CanvasText 10%, transparent); }
.new-account h2 { font-size: 1rem; margin: 0 0 .75rem; }
.new-account form { display: flex; flex-wrap: wrap; gap: .75rem; align-items: end; }
.new-account label { display: flex; flex-direction: column; font-size: .85rem; gap: .2rem; }
.new-account input, .new-account select, .new-account button { font: inherit; padding: .3rem .5rem; }
.edit-account { display: flex; flex-wrap: wrap; gap: .75rem; align-items: end; }
.edit-account label { display: flex; flex-direction: column; font-size: .85rem; gap: .2rem; }
.edit-account input, .edit-account select, .edit-account button { font: inherit; padding: .3rem .5rem; }
.edit-account a { align-self: center; color: inherit; }
.actions-cell { display: flex; gap: .4rem; align-items: center; }
.actions-cell form { margin: 0; }
.btn { font: inherit; padding: .25rem .55rem; border: 1px solid color-mix(in srgb, CanvasText 25%, transparent); border-radius: .25rem; background: Canvas; color: CanvasText; text-decoration: none; cursor: pointer; }
.btn.danger { border-color: var(--neg); color: var(--neg); }
.btn.danger:hover { background: color-mix(in srgb, var(--neg) 12%, transparent); }
"#;
