//! Server-rendered HTML views. `maud` templates are type-checked at compile
//! time and emit into `axum` `Response`s directly (via the `axum` feature).

use std::collections::HashMap;

use axum::extract::{Form, Multipart, Path, Query, State};
use axum::response::Redirect;
use maud::{html, Markup, PreEscaped, DOCTYPE};
use rust_decimal::Decimal;
use serde::Deserialize;
use time::OffsetDateTime;

use crate::http::{AppState, WebError};
use crate::import::ImportKind;
use crate::storage::repo::{self, AccountBalance, Cashflow, Granularity, TransactionListItem};
use crate::{Account, AccountId, AccountKind, Currency, Institution, Registration};

const ALL_KINDS: &[AccountKind] = &[
    AccountKind::Cash,
    AccountKind::CreditCard,
    AccountKind::Investment,
];

/// `AccountKind`s that require (and accept) a `Registration`. The JS
/// narrowing for the registration select checks membership against this
/// set via a `data-registration-required` attribute on each kind option.
fn kind_requires_registration(k: AccountKind) -> bool {
    matches!(k, AccountKind::Cash | AccountKind::Investment)
}

/// Currencies offered to the user across any institution. The per-institution
/// narrowing in `supported_currencies_attr` hides the ones that don't apply.
const ALL_CURRENCIES: &[Currency] = &[Currency::Cad, Currency::Usd, Currency::Eur];

/// Comma-separated `AccountKind` names for an institution, used as the
/// `data-kinds` attribute so the client-side Kind-dropdown filter can narrow
/// the options without a second request.
fn supported_kinds_attr(inst: Institution) -> String {
    inst.supported_kinds()
        .iter()
        .map(|k| k.to_string())
        .collect::<Vec<_>>()
        .join(",")
}

/// Comma-separated ISO currency codes for an institution — powers the
/// currency dropdown's `data-currencies` filter, same shape as `data-kinds`.
fn supported_currencies_attr(inst: Institution) -> String {
    inst.supported_currencies()
        .iter()
        .map(|c| c.code())
        .collect::<Vec<_>>()
        .join(",")
}

/// Build an `accept="..."` string covering the MIME types and extensions for
/// the importers this institution supports. Keeps the file picker from
/// listing PDF files for an account that only takes CSV, and vice versa.
fn import_accept_for(importers: &[ImportKind]) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for k in importers {
        match k {
            ImportKind::RogersCsv
            | ImportKind::CibcCsv
            | ImportKind::CibcChequingCsv
            | ImportKind::WealthsimpleCsv
            | ImportKind::WealthsimpleStatementCsv
            | ImportKind::WiseCsv => {
                if !parts.contains(&".csv") {
                    parts.push(".csv");
                    parts.push("text/csv");
                }
            }
            ImportKind::RogersPdf
            | ImportKind::CibcPdf
            | ImportKind::CibcChequingPdf
            | ImportKind::EqBankPdf => {
                if !parts.contains(&".pdf") {
                    parts.push(".pdf");
                    parts.push("application/pdf");
                }
            }
        }
    }
    parts.join(",")
}

/// Narrow dependent `<select>` controls to the currently-selected
/// institution's profile. Hooked up via two attribute pairs on the
/// institution `<select>`:
///
///   - `data-kind-target` + per-option `data-kinds`
///   - `data-currency-target` + per-option `data-currencies`
///
/// Each targets the id of a dependent `<select>`. Preserves the current
/// value if still valid; otherwise the browser keeps whatever option
/// remains selected (typically the first).
///
/// Separately, the kind `<select>` drives the visibility of the
/// registration `<select>` via a `data-registration-target` attribute
/// and a per-option `data-registration-required="1"` flag: registration
/// is shown (and required) only for kinds that accept one.
const KIND_FILTER_JS: &str = r#"
(function() {
    function narrow(institutionSel, targetAttr, optionAttr) {
        var targetId = institutionSel.getAttribute(targetAttr);
        if (!targetId) return;
        var targetSel = document.getElementById(targetId);
        if (!targetSel) return;
        // Preserve every attribute on the original options, not just
        // value/label — downstream wiring (e.g. wireRegistration) reads
        // per-option data-* attributes that would otherwise be stripped
        // when the select is rebuilt below.
        var allOptions = Array.prototype.slice.call(targetSel.options).map(function(o) {
            var attrs = {};
            Array.prototype.slice.call(o.attributes).forEach(function(a) {
                attrs[a.name] = a.value;
            });
            return { value: o.value, label: o.textContent, attrs: attrs };
        });
        function refresh() {
            var opt = institutionSel.options[institutionSel.selectedIndex];
            var allowed = (opt.getAttribute(optionAttr) || '').split(',').filter(Boolean);
            var prev = targetSel.value;
            targetSel.innerHTML = '';
            allOptions.forEach(function(o) {
                if (allowed.indexOf(o.value) === -1) return;
                var node = document.createElement('option');
                Object.keys(o.attrs).forEach(function(name) {
                    node.setAttribute(name, o.attrs[name]);
                });
                node.value = o.value;
                node.textContent = o.label;
                targetSel.appendChild(node);
            });
            if (allowed.indexOf(prev) !== -1) {
                targetSel.value = prev;
            }
            targetSel.dispatchEvent(new Event('change'));
        }
        institutionSel.addEventListener('change', refresh);
        refresh();
    }
    function wireRegistration(kindSel) {
        var targetId = kindSel.getAttribute('data-registration-target');
        if (!targetId) return;
        var targetSel = document.getElementById(targetId);
        if (!targetSel) return;
        var wrapper = targetSel.closest('label') || targetSel;
        function refresh() {
            var opt = kindSel.options[kindSel.selectedIndex];
            var required = opt && opt.getAttribute('data-registration-required') === '1';
            wrapper.hidden = !required;
            targetSel.disabled = !required;
            targetSel.required = required;
        }
        kindSel.addEventListener('change', refresh);
        refresh();
    }
    Array.prototype.slice
        .call(document.querySelectorAll('select[data-kind-target], select[data-currency-target]'))
        .forEach(function(sel) {
            narrow(sel, 'data-kind-target', 'data-kinds');
            narrow(sel, 'data-currency-target', 'data-currencies');
        });
    Array.prototype.slice
        .call(document.querySelectorAll('select[data-registration-target]'))
        .forEach(wireRegistration);
})();
"#;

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
    pub ignored: Option<usize>,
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
            @if let Some(n) = flash.ignored.filter(|n| *n > 0) {
                p.flash.warning {
                    "Ignored " (n) " old statement(s) in a format the importer "
                    "can't read."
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
                        select name="institution" required
                            data-kind-target="new-account-kind"
                            data-currency-target="new-account-currency" {
                            @for inst in Institution::ALL {
                                option value=(inst.as_str())
                                    data-kinds=(supported_kinds_attr(*inst))
                                    data-currencies=(supported_currencies_attr(*inst))
                                    { (inst.as_str()) }
                            }
                        }
                    }
                    label {
                        "Kind "
                        select id="new-account-kind" name="kind" required
                            data-registration-target="new-account-registration" {
                            @for k in ALL_KINDS {
                                option value=(k)
                                    data-registration-required=(if kind_requires_registration(*k) { "1" } else { "0" })
                                    { (k) }
                            }
                        }
                    }
                    label {
                        "Currency "
                        select id="new-account-currency" name="currency" required {
                            @for c in ALL_CURRENCIES {
                                option value=(c.code()) { (c.code()) }
                            }
                        }
                    }
                    label {
                        "Registration "
                        select id="new-account-registration" name="registration" {
                            @for r in Registration::ALL {
                                option value=(r) selected[*r == Registration::NonRegistered] { (r.label()) }
                            }
                        }
                    }
                    button type="submit" { "Create" }
                }
                script { (PreEscaped(KIND_FILTER_JS)) }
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
    /// Absent / empty when `kind == CreditCard`; one of RRSP / TFSA / RESP /
    /// NonRegistered otherwise. The JS `wireRegistration()` hides (and
    /// disables) the select for CreditCard, so the browser omits it from
    /// the form submission.
    #[serde(default)]
    pub registration: Option<String>,
}

pub async fn create_account(
    State(state): State<AppState>,
    Form(form): Form<NewAccountForm>,
) -> Result<Redirect, WebError> {
    let name = form.name.trim();
    if name.is_empty() {
        return Err(WebError(anyhow::anyhow!("name is required")));
    }
    let institution: Institution = form
        .institution
        .parse()
        .map_err(|_| anyhow::anyhow!("unknown institution {:?}", form.institution))?;
    let kind: AccountKind = form
        .kind
        .parse()
        .map_err(|_| anyhow::anyhow!("unknown account kind {:?}", form.kind))?;
    if !institution.supported_kinds().contains(&kind) {
        return Err(WebError(anyhow::anyhow!(
            "{} does not issue {} accounts",
            institution.as_str(),
            kind
        )));
    }
    let currency: Currency = form
        .currency
        .parse()
        .map_err(|_| anyhow::anyhow!("unknown currency {:?}", form.currency))?;
    if !institution.supported_currencies().contains(&currency) {
        return Err(WebError(anyhow::anyhow!(
            "{} does not offer {} accounts",
            institution.as_str(),
            currency.code()
        )));
    }
    let registration = parse_registration_for(kind, form.registration.as_deref())?;

    repo::create_account(&state.pool, name, institution, kind, currency, registration).await?;

    let qs = form_urlencoded::Serializer::new(String::new())
        .append_pair("created", name)
        .finish();
    Ok(Redirect::to(&format!("/accounts?{qs}")))
}

/// Parse the form's `registration` field into the typed enum, enforcing the
/// (kind, registration) pairing. The JS hides the `<select>` for
/// `CreditCard`, so the submission either omits it or sends the empty
/// string; we accept both. For `Cash` / `Investment`, require a valid value.
fn parse_registration_for(
    kind: AccountKind,
    raw: Option<&str>,
) -> Result<Option<Registration>, WebError> {
    let trimmed = raw.map(str::trim).filter(|s| !s.is_empty());
    match (kind, trimmed) {
        (AccountKind::CreditCard, None) => Ok(None),
        (AccountKind::CreditCard, Some(_)) => Err(WebError(anyhow::anyhow!(
            "credit card accounts do not carry a registration"
        ))),
        (AccountKind::Cash | AccountKind::Investment, None) => Err(WebError(anyhow::anyhow!(
            "registration is required for {} accounts",
            kind
        ))),
        (AccountKind::Cash | AccountKind::Investment, Some(s)) => {
            Ok(Some(s.parse().map_err(|_| {
                anyhow::anyhow!("unknown registration {:?}", s)
            })?))
        }
    }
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
                    select name="institution" required
                        data-kind-target="edit-account-kind"
                        data-currency-target="edit-account-currency" {
                        @for inst in Institution::ALL {
                            option value=(inst.as_str())
                                data-kinds=(supported_kinds_attr(*inst))
                                data-currencies=(supported_currencies_attr(*inst))
                                selected[*inst == acct.institution]
                                { (inst.as_str()) }
                        }
                    }
                }
                label {
                    "Kind "
                    select id="edit-account-kind" name="kind" required
                        data-registration-target="edit-account-registration" {
                        @for k in ALL_KINDS {
                            option value=(k) selected[*k == acct.kind]
                                data-registration-required=(if kind_requires_registration(*k) { "1" } else { "0" })
                                { (k) }
                        }
                    }
                }
                label {
                    "Currency "
                    select id="edit-account-currency" name="currency" required {
                        @for c in ALL_CURRENCIES {
                            option value=(c.code()) selected[*c == acct.currency] { (c.code()) }
                        }
                    }
                }
                label {
                    "Registration "
                    select id="edit-account-registration" name="registration" {
                        @for r in Registration::ALL {
                            option value=(r) selected[Some(*r) == acct.registration] { (r.label()) }
                        }
                    }
                }
                button type="submit" { "Save" }
                a href="/accounts" { "Cancel" }
            }
            script { (PreEscaped(KIND_FILTER_JS)) }
        },
    ))
}

pub async fn update_account(
    Path(account_id): Path<i64>,
    State(state): State<AppState>,
    Form(form): Form<NewAccountForm>,
) -> Result<Redirect, WebError> {
    let name = form.name.trim();
    if name.is_empty() {
        return Err(WebError(anyhow::anyhow!("name is required")));
    }
    let institution: Institution = form
        .institution
        .parse()
        .map_err(|_| anyhow::anyhow!("unknown institution {:?}", form.institution))?;
    let kind: AccountKind = form
        .kind
        .parse()
        .map_err(|_| anyhow::anyhow!("unknown account kind {:?}", form.kind))?;
    if !institution.supported_kinds().contains(&kind) {
        return Err(WebError(anyhow::anyhow!(
            "{} does not issue {} accounts",
            institution.as_str(),
            kind
        )));
    }
    let currency: Currency = form
        .currency
        .parse()
        .map_err(|_| anyhow::anyhow!("unknown currency {:?}", form.currency))?;
    if !institution.supported_currencies().contains(&currency) {
        return Err(WebError(anyhow::anyhow!(
            "{} does not offer {} accounts",
            institution.as_str(),
            currency.code()
        )));
    }
    let registration = parse_registration_for(kind, form.registration.as_deref())?;

    let found = repo::update_account(
        &state.pool,
        AccountId(account_id),
        name,
        institution,
        kind,
        currency,
        registration,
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
    // Auto-detect is scoped to the account's institution, so we need the
    // account row before dispatching any file. Loading it once up-front
    // also catches the "account deleted mid-upload" case before any byte is
    // spent parsing.
    let Some(account) = repo::get_account(&state.pool, acct).await? else {
        return Ok(import_error_redirect(&format!(
            "account {account_id} not found"
        )));
    };
    let mut totals = crate::import::ImportSummary::default();
    let mut errors: Vec<String> = Vec::new();
    let mut successes: usize = 0;
    for (label, bytes) in &files {
        // "auto" picks the importer per-file by content-sniffing among the
        // institution's own importers — so a mixed batch (e.g. one PDF +
        // one CSV on a CIBC account) imports without the user having to
        // split it up, and a foreign shape is rejected before any write.
        // An explicit `source` still overrides.
        let kind = match source.as_str() {
            "auto" => {
                match crate::import::detect_source_within(bytes, account.institution, account.kind)
                {
                    Some(k) => k,
                    None => {
                        let name = label.as_deref().unwrap_or("file");
                        errors.push(format!(
                            "{name}: {}",
                            crate::import::ImportError::DetectionFailed
                        ));
                        continue;
                    }
                }
            }
            other => match other.parse::<crate::import::ImportKind>() {
                Ok(k) => k,
                Err(_) => return Ok(import_error_redirect(&format!("unknown source {other:?}"))),
            },
        };
        // Each importer owns its own tx, so a mid-batch failure doesn't
        // roll back the files that succeeded earlier. Per-row dedup makes
        // it safe for the user to re-upload the full set after fixing a
        // bad file.
        let result =
            crate::import::import_bytes_as(&state.pool, acct, kind, bytes, label.as_deref()).await;
        match result {
            Ok(s) => {
                totals.total += s.total;
                totals.inserted += s.inserted;
                totals.skipped_duplicates += s.skipped_duplicates;
                totals.ignored += s.ignored;
                successes += 1;
            }
            Err(e) => {
                let name = label.as_deref().unwrap_or("file");
                errors.push(format!("{name}: {e}"));
            }
        }
    }

    // If every file failed, suppress the success banner and show just the
    // error list — otherwise the user sees "Imported into X from 0 file(s)"
    // which reads like a silent no-op.
    if successes == 0 {
        return Ok(import_error_redirect(&errors.join("; ")));
    }

    let mut qs = form_urlencoded::Serializer::new(String::new());
    qs.append_pair("imported", &account.name)
        .append_pair("files", &successes.to_string())
        .append_pair("total", &totals.total.to_string())
        .append_pair("inserted", &totals.inserted.to_string())
        .append_pair("skipped", &totals.skipped_duplicates.to_string())
        .append_pair("ignored", &totals.ignored.to_string());
    if !errors.is_empty() {
        // Both banners render — success summary plus a red failure list.
        qs.append_pair("error", &errors.join("; "));
    }
    Ok(Redirect::to(&format!("/accounts?{}", qs.finish())))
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

fn account_row(a: &Account, balances: &HashMap<i64, AccountBalance>) -> Markup {
    let balance_cell = render_balance_cell(a, balances.get(&a.id.0));
    let tx_href = format!("/transactions?account_id={}", a.id.0);
    let import_action = format!("/accounts/{}/import", a.id.0);
    let edit_href = format!("/accounts/{}/edit", a.id.0);
    let delete_action = format!("/accounts/{}/delete", a.id.0);
    let confirm = format!(
        "Delete {} and all its transactions? This cannot be undone.",
        a.name
    );
    let importers = a.institution.supported_importers(a.kind);
    let accept = import_accept_for(importers);
    html! {
        tr {
            td { (a.name) }
            td { (a.institution.as_str()) }
            td { (a.kind) }
            td { (a.currency.code()) }
            (balance_cell)
            td.num { a href=(tx_href) { "View" } }
            td.import-cell {
                form method="post" action=(import_action) enctype="multipart/form-data" {
                    select name="source" required {
                        option value="auto" selected { "Auto-detect" }
                        @for k in importers {
                            option value=(k.as_str()) { (k.label()) }
                        }
                    }
                    input type="file" name="file" accept=(accept) multiple required;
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

/// Render the balance `<td>` for an account row. Single-currency accounts
/// get one value (sign-flipped for credit cards); multi-currency accounts
/// get one line per currency with its own sign class. Absence of a key in
/// `balances` is treated as zero.
fn render_balance_cell(a: &Account, balance: Option<&AccountBalance>) -> Markup {
    match balance {
        None => html! {
            td class="num" { (format_money(Decimal::ZERO, a.currency.code())) }
        },
        Some(AccountBalance::Single(raw)) => {
            // Show the balance from the account holder's perspective:
            // positive = "you have this much", negative = "you owe". A
            // CreditCard sum runs positive when you owe money, so flip.
            let display = match a.kind {
                AccountKind::CreditCard => -*raw,
                AccountKind::Cash | AccountKind::Investment => *raw,
            };
            let class = sign_class(display);
            html! { td class=(class) { (format_money(display, a.currency.code())) } }
        }
        Some(AccountBalance::MultiCurrency(entries)) => html! {
            td class="num multi" {
                @for (i, (currency, amount)) in entries.iter().enumerate() {
                    @if i > 0 { br; }
                    span class=(sign_class(*amount)) {
                        (format_money(*amount, currency.code()))
                    }
                }
            }
        },
    }
}

fn sign_class(amount: Decimal) -> &'static str {
    if amount.is_zero() {
        "num"
    } else if amount.is_sign_negative() {
        "num neg"
    } else {
        "num pos"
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

#[derive(Debug, Deserialize, Default)]
pub struct CashflowQuery {
    /// `day` | `week` | `month` | `year`. Defaults to `month`.
    #[serde(default)]
    pub g: Option<String>,
    /// Inclusive window start, `YYYY-MM-DD`. Empty / missing / invalid falls
    /// back to the per-granularity default.
    #[serde(default)]
    pub from: Option<String>,
    /// Inclusive window end. Empty / missing / invalid falls back to today.
    #[serde(default)]
    pub to: Option<String>,
}

/// Stacked-bar spending chart. Granularity picks the bucket width (day /
/// week / month / year); the time range is either a preset (see the preset
/// links in the UI) or a free-form from/to pair.
///
/// Amounts are rendered in CAD — non-CAD transactions are converted using
/// the cached Bank of Canada rate for the posted date (forward-filled).
/// `fx_rates` must be populated up through today; see `fx::ensure_rates_through`.
pub async fn spending_page(
    Query(q): Query<CashflowQuery>,
    State(state): State<AppState>,
) -> Result<Markup, WebError> {
    cashflow_page(state, q, Cashflow::Spending).await
}

/// Stacked-bar income chart. Mirror of `spending_page` but sums inflows on
/// Cash/Investment accounts; CC refunds are not counted (they reverse
/// spending, not income). Cross-account transfers are filtered out the
/// same way as in /spending.
pub async fn income_page(
    Query(q): Query<CashflowQuery>,
    State(state): State<AppState>,
) -> Result<Markup, WebError> {
    cashflow_page(state, q, Cashflow::Income).await
}

async fn cashflow_page(
    state: AppState,
    q: CashflowQuery,
    direction: Cashflow,
) -> Result<Markup, WebError> {
    let granularity =
        q.g.as_deref()
            .and_then(Granularity::parse)
            .unwrap_or(Granularity::Month);

    // UTC date per the product decision: every transaction's posted_at is
    // already stored with an explicit offset, and bucketing by the UTC
    // date keeps the series stable regardless of where the user runs the
    // server from.
    let today = OffsetDateTime::now_utc().date();
    let window_end = parse_ymd(q.to.as_deref()).unwrap_or(today);
    let default_start = granularity.window_start(window_end);
    let window_start = parse_ymd(q.from.as_deref()).unwrap_or(default_start);
    // Tolerate a reversed range by swapping rather than returning empty — it's
    // the gentler UX when someone fat-fingers the date inputs.
    let (window_start, window_end) = if window_start > window_end {
        (window_end, window_start)
    } else {
        (window_start, window_end)
    };

    // Best-effort: top up the FX cache for any non-CAD currencies that show
    // up in the window. On first run this does one small HTTP call per
    // currency; thereafter `ensure_rates_through` is a no-op because the
    // cache already covers `window_end`. If BoC is unreachable we log and
    // press on — the chart renders with whatever's cached, and any uncached
    // days get dropped (with a warning) inside `cashflow_by_bucket_cad`.
    if let Err(e) = refresh_fx_for_window(&state.pool, window_start, window_end).await {
        tracing::warn!(error = %e, "fx refresh failed; rendering with cached rates");
    }

    let data = repo::cashflow_by_bucket_cad(
        &state.pool,
        direction,
        granularity,
        window_start,
        window_end,
    )
    .await?;

    let labels = CashflowLabels::for_direction(direction);

    // Pre-serialize the Chart.js payload on the server. Decimal → string so
    // we don't silently round cents, then Chart.js parses the string as a
    // number. Account IDs / names are safe JSON.
    let labels_json = serde_json::to_string(&data.buckets).unwrap_or_else(|_| "[]".into());
    let datasets: Vec<_> = data
        .series
        .iter()
        .map(|s| {
            let color = palette_color(s.account_id);
            let values: Vec<String> = s.data.iter().map(|v: &Decimal| v.to_string()).collect();
            serde_json::json!({
                "label": s.account_name,
                "data": values,
                "backgroundColor": color,
                "stack": "s",
            })
        })
        .collect();
    let datasets_json = serde_json::to_string(&datasets).unwrap_or_else(|_| "[]".into());

    let canvas_id = labels.canvas_id;
    let chart_js = format!(
        r#"
        const ctx = document.getElementById('{canvas_id}');
        new Chart(ctx, {{
            type: 'bar',
            data: {{ labels: {labels_json}, datasets: {datasets_json} }},
            options: {{
                responsive: true,
                datasets: {{ bar: {{ barPercentage: 1.0, categoryPercentage: 0.98 }} }},
                scales: {{
                    x: {{ stacked: true }},
                    y: {{ stacked: true, beginAtZero: true,
                          ticks: {{ callback: (v) => v.toLocaleString() + ' CAD' }} }}
                }},
                plugins: {{
                    tooltip: {{
                        callbacks: {{
                            label: (c) => c.dataset.label + ': ' +
                                Number(c.parsed.y).toFixed(2) + ' CAD'
                        }}
                    }}
                }}
            }}
        }});
        "#
    );

    let empty = data.series.is_empty();
    let from_value = window_start.to_string();
    let to_value = window_end.to_string();
    let route = labels.route;
    let title = labels.title;
    let empty_msg = labels.empty_msg;
    Ok(layout(
        title,
        html! {
            h1 { (title) }
            form.filters method="get" action=(route) {
                label {
                    "Granularity "
                    select name="g" onchange="this.form.submit()" {
                        @for g in [Granularity::Day, Granularity::Week, Granularity::Month, Granularity::Year] {
                            option value=(g.as_str()) selected[g == granularity] {
                                (granularity_label(g))
                            }
                        }
                    }
                }
                label {
                    "From "
                    input type="date" name="from" value=(from_value);
                }
                label {
                    "To "
                    input type="date" name="to" value=(to_value);
                }
                button type="submit" { "Update" }
            }
            div.presets {
                "Presets: "
                @for p in RANGE_PRESETS {
                    a href=(preset_href(route, granularity, p, today)) { (p.label) }
                }
            }
            @if empty {
                p.empty { (empty_msg) }
            } @else {
                div.chart-wrap {
                    canvas id=(canvas_id) {}
                }
                script src="https://cdn.jsdelivr.net/npm/chart.js@4.4.4/dist/chart.umd.min.js" {}
                script { (PreEscaped(chart_js)) }
            }
        },
    ))
}

struct CashflowLabels {
    title: &'static str,
    route: &'static str,
    canvas_id: &'static str,
    empty_msg: &'static str,
}

impl CashflowLabels {
    fn for_direction(direction: Cashflow) -> Self {
        match direction {
            Cashflow::Spending => CashflowLabels {
                title: "Spending",
                route: "/spending",
                canvas_id: "spending-chart",
                empty_msg: "No spending in this window. Import some statements first, \
                            or widen the granularity.",
            },
            Cashflow::Income => CashflowLabels {
                title: "Income",
                route: "/income",
                canvas_id: "income-chart",
                empty_msg: "No income in this window. Income counts inflows on \
                            chequing/investment accounts (excluding transfers between \
                            your own accounts).",
            },
        }
    }
}

/// For each non-CAD currency that appears in `[start, today]`, ensure the
/// cache has rates up to `today`. Called best-effort from `spending_page`.
async fn refresh_fx_for_window(
    pool: &sqlx::SqlitePool,
    start: time::Date,
    today: time::Date,
) -> Result<(), anyhow::Error> {
    use sqlx::Row;
    let rows = sqlx::query(
        "SELECT DISTINCT t.currency
         FROM transactions t
         WHERE t.currency != 'CAD'
           AND substr(t.posted_at, 1, 10) >= ?1
           AND substr(t.posted_at, 1, 10) <= ?2",
    )
    .bind(start.to_string())
    .bind(today.to_string())
    .fetch_all(pool)
    .await?;

    if rows.is_empty() {
        return Ok(());
    }
    let client = crate::fx::ValetClient::new();
    for row in rows {
        let ccy_s: String = row.get("currency");
        let Ok(currency) = ccy_s.parse::<Currency>() else {
            continue;
        };
        crate::fx::ensure_rates_through(pool, &client, currency, today, start).await?;
    }
    Ok(())
}

/// One preset time range. `months` is the nominal window length; `None`
/// means "all time" (rendered by leaving `from` blank so the server-side
/// default logic goes as far back as it needs to cover all transactions).
struct RangePreset {
    label: &'static str,
    months: Option<u32>,
}

const RANGE_PRESETS: &[RangePreset] = &[
    RangePreset {
        label: "1m",
        months: Some(1),
    },
    RangePreset {
        label: "3m",
        months: Some(3),
    },
    RangePreset {
        label: "6m",
        months: Some(6),
    },
    RangePreset {
        label: "1y",
        months: Some(12),
    },
    RangePreset {
        label: "2y",
        months: Some(24),
    },
    RangePreset {
        label: "5y",
        months: Some(60),
    },
    RangePreset {
        label: "All",
        months: None,
    },
];

/// Build a `<route>?g=…&from=…&to=…` URL for a preset click. Preserves the
/// current granularity so the user doesn't lose their bucket width when
/// changing windows. "All" emits no `from` — the server falls back to the
/// per-granularity default, which is wide enough for a personal ledger.
fn preset_href(route: &str, g: Granularity, preset: &RangePreset, today: time::Date) -> String {
    let mut s = form_urlencoded::Serializer::new(String::new());
    s.append_pair("g", g.as_str());
    s.append_pair("to", &today.to_string());
    if let Some(months) = preset.months {
        let from = subtract_months(today, months);
        s.append_pair("from", &from.to_string());
    }
    format!("{route}?{}", s.finish())
}

/// Subtract `months` calendar months from `d`. Clamps the day-of-month to
/// the target month's last day (so "Mar 31 - 1 month" → Feb 28/29).
fn subtract_months(d: time::Date, months: u32) -> time::Date {
    let total = i32::from(u8::from(d.month())) - 1 - months as i32;
    let years = total.div_euclid(12);
    let month_idx = total.rem_euclid(12) as u8;
    let year = d.year() + years;
    let month = time::Month::try_from(month_idx + 1).unwrap();
    let last_day = month.length(year);
    let day = d.day().min(last_day);
    time::Date::from_calendar_date(year, month, day).unwrap()
}

/// Parse a `YYYY-MM-DD` string from a query param. Empty / missing / invalid
/// all return `None` so the caller can fall back to a default.
fn parse_ymd(s: Option<&str>) -> Option<time::Date> {
    let s = s?.trim();
    if s.is_empty() {
        return None;
    }
    let fmt = time::macros::format_description!("[year]-[month]-[day]");
    time::Date::parse(s, fmt).ok()
}

fn granularity_label(g: Granularity) -> &'static str {
    match g {
        Granularity::Day => "Daily (30 days)",
        Granularity::Week => "Weekly (12 weeks)",
        Granularity::Month => "Monthly (12 months)",
        Granularity::Year => "Yearly (5 years)",
    }
}

/// Deterministic per-account colour so the same card lands on the same hue
/// across page loads. Chart.js doesn't pick palettes by default; any stable
/// mapping will do. 12 hand-picked hues, indexed modulo.
fn palette_color(account_id: i64) -> &'static str {
    const PALETTE: &[&str] = &[
        "#4269d0", "#6cc5b0", "#3ca951", "#a463f2", "#97bbf5", "#efb118", "#ff8ab7", "#9c6b4e",
        "#9498a0", "#ff725c",
    ];
    PALETTE[(account_id.unsigned_abs() as usize) % PALETTE.len()]
}

fn transaction_row(t: &TransactionListItem) -> Markup {
    let date = t.posted_at.date();
    // For asset accounts (Cash, Investment) a positive amount means money in →
    // green. For liability accounts (CreditCard) the CSVs store charges as
    // positive (new debt, red) and payments/refunds as negative (money back,
    // green) — so the sign-to-color mapping is inverted.
    let inflow = match t.account_kind {
        AccountKind::CreditCard => t.amount.is_sign_negative(),
        AccountKind::Cash | AccountKind::Investment => !t.amount.is_sign_negative(),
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
                    a href="/spending" { "Spending" }
                    a href="/income" { "Income" }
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
.flash.warning { background: color-mix(in srgb, #e69500 15%, transparent); border-color: #e69500; }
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
.chart-wrap { max-width: 56rem; }
.presets { margin: 0 0 1rem; font-size: .85rem; display: flex; gap: .5rem; align-items: center; flex-wrap: wrap; color: color-mix(in srgb, CanvasText 60%, transparent); }
.presets a { padding: .15rem .4rem; border: 1px solid color-mix(in srgb, CanvasText 25%, transparent); border-radius: .25rem; text-decoration: none; color: inherit; }
.presets a:hover { background: color-mix(in srgb, CanvasText 8%, transparent); }
"#;
