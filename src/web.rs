//! Server-rendered HTML views. `maud` templates are type-checked at compile
//! time and emit into `axum` `Response`s directly (via the `axum` feature).

use std::collections::HashMap;

use axum::extract::{Query, State};
use axum::response::Redirect;
use maud::{html, Markup, DOCTYPE};
use rust_decimal::Decimal;
use serde::Deserialize;

use crate::http::{AppState, WebError};
use crate::storage::repo::{self, TransactionListItem};
use crate::{Account, AccountId};

pub async fn index() -> Redirect {
    Redirect::to("/accounts")
}

pub async fn accounts_page(State(state): State<AppState>) -> Result<Markup, WebError> {
    let accounts = repo::list_accounts(&state.pool).await?;
    let balances = repo::account_balances(&state.pool).await?;
    Ok(layout(
        "Accounts",
        html! {
            h1 { "Accounts" }
            @if accounts.is_empty() {
                p.empty { "No accounts yet. Create one with a SQL insert or via import." }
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
                        }
                    }
                    tbody {
                        @for a in &accounts {
                            (account_row(a, &balances))
                        }
                    }
                }
            }
        },
    ))
}

fn account_row(a: &Account, balances: &HashMap<i64, Decimal>) -> Markup {
    let balance = balances.get(&a.id.0).copied().unwrap_or(Decimal::ZERO);
    let tx_href = format!("/transactions?account_id={}", a.id.0);
    html! {
        tr {
            td { (a.name) }
            td { (a.institution) }
            td { (a.kind) }
            td { (a.currency.code()) }
            td.num { (format_money(balance, a.currency.code())) }
            td.num { a href=(tx_href) { "View" } }
        }
    }
}

#[derive(Debug, Deserialize, Default)]
pub struct TransactionsQuery {
    pub account_id: Option<i64>,
    pub limit: Option<i64>,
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
    let amount_class = if t.amount.is_sign_negative() {
        "num neg"
    } else {
        "num pos"
    };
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
"#;
