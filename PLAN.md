# nutstash — Plan

A local-first, all-in-one personal banking app written in Rust. It aggregates
income, spending, and investments from heterogeneous sources (CSV, PDF, online),
lets the user categorize and explore the data, exports aggregated state to
Excel/CSV/PDF, and — eventually — produces Canadian tax artifacts (T1135, ACB).

## 1. Goals & non-goals

**Goals**

- Single source of truth across banking, credit cards, and brokerages.
- Ingest data from CSV, PDF statements, and (later) online sources.
- Normalize transactions into a consistent internal model.
- Categorize transactions (rule-based + manual override).
- Visualize cash flow, category breakdowns, net worth, and investment positions.
- Export the aggregated state to Excel, CSV, and PDF.
- Long-term: compute tax artifacts (T1135 foreign property, ACB for capital
  gains, RSU/ESPP cost basis).

**Non-goals (for now)**

- Multi-user accounts, collaboration, sharing.
- Cloud hosting, mobile apps.
- Automated bill-pay or outbound money movement.
- Real-time market data feeds beyond end-of-day prices.

## 2. Tech choices

| Layer           | Choice                                    | Why |
|-----------------|-------------------------------------------|-----|
| Language        | Rust (workspace, multiple crates)         | Strong typing for money and dates; single language across stack. |
| Backend         | `axum` HTTP server                        | Well-maintained, integrates with `tokio` and Leptos server fns. |
| Frontend        | Leptos (SSR + WASM hydration)             | Rust end-to-end; server functions remove manual REST plumbing. |
| Storage         | SQLite via `sqlx` (compile-time checked)  | Local file, zero-admin, good enough for a single user. |
| Migrations      | `sqlx::migrate!`                          | Versioned, repeatable schema changes. |
| PDF parsing     | `pdf-extract` / `lopdf` + per-issuer rules | PDFs vary by bank; plan for pluggable parsers. |
| CSV parsing     | `csv` + `serde`                           | Standard. |
| Excel export    | `rust_xlsxwriter`                         | Pure-Rust, supports formatting and formulas. |
| PDF export      | `genpdf` or `printpdf`                    | For statement/report generation. |
| Charts          | `plotters` → SVG for static; JS interop   | Chart.js/ECharts via interop if interactivity needed. |
| Money           | `rust_decimal` in `NUMERIC` columns       | Exact decimal arithmetic; never `f64` for money. Handles non-decimal-2 currencies without per-site scaling. |
| Dates           | `time`                                    | Modern, smaller API, aligns with `sqlx` defaults. |
| At-rest         | FileVault + `0600` perms                  | Rely on macOS full-disk encryption for MVP; revisit if the DB leaves the machine (backups, sync). |

## 3. Data model (initial sketch)

Core tables. All amounts stored in `NUMERIC` columns and deserialized as
`rust_decimal::Decimal`. Every monetary value carries an explicit currency.

- **accounts** — `id, name, institution, kind (checking/savings/credit/brokerage/cash), currency, opened_at, closed_at, metadata`
- **transactions** — `id, account_id, posted_at, amount, currency, description_raw, merchant, category_id, memo, source_id, source_row_hash, created_at`
  - Immutable ledger. Edits produce *correction* rows, not in-place mutation.
  - `source_row_hash` dedupes re-imports of the same file.
- **categories** — `id, parent_id, name, kind (income/expense/transfer/investment)`
- **rules** — `id, priority, match (jsonb-ish), action (set category, tag, split)`
- **transfers** — pair two transactions across accounts into one logical transfer.
- **instruments** — `id, symbol, exchange, currency, kind (stock/etf/cash/bond)`
- **positions_lots** — `id, account_id, instrument_id, acquired_at, quantity, cost_basis_per_unit, fx_rate, source_transaction_id` (needed for ACB).
- **prices** — `instrument_id, date, close` (end-of-day).
- **fx_rates** — `from_ccy, to_ccy, date, rate` (Bank of Canada feed eventually).
- **imports** — `id, source_kind, file_path, imported_at, row_count, status` (audit trail).

All monetary values carry an explicit currency. The native reporting currency
is configurable (default CAD) but never assumed.

## 4. Architecture

```
+------------------+        +--------------------+        +--------------+
|  Leptos WASM UI  | <----> |  axum HTTP server  | <----> |   SQLite     |
|  (browser)       |  RPC   |  + Leptos SSR      |  sqlx  |   (file)     |
+------------------+        +--------------------+        +--------------+
                                    |
                                    | spawn
                                    v
                            +----------------+
                            | import workers |
                            | (CSV/PDF/API)  |
                            +----------------+
```

**Workspace layout**

```
nutstash/
├── Cargo.toml                # workspace
├── crates/
│   ├── core/                 # domain types: Money, Transaction, Category, ...
│   ├── storage/              # sqlx models, migrations, repositories
│   ├── importers/            # trait Importer + per-source implementations
│   │   ├── csv_generic/
│   │   ├── pdf_*/            # one per bank/issuer
│   │   └── ...
│   ├── categorize/           # rule engine + classifier
│   ├── reports/              # aggregations, exports (xlsx/csv/pdf)
│   ├── tax/                  # T1135, ACB (phase 4)
│   ├── server/               # axum + leptos SSR entrypoint
│   └── ui/                   # leptos components & pages
└── PLAN.md
```

Boundaries: `core` has no I/O. `storage` depends on `core`. `importers`,
`categorize`, `reports`, `tax` depend on `core` and optionally `storage`.
`server` wires everything. `ui` depends on `core` types only (shared via
feature flag for WASM target).

## 5. Importer design

A single trait, many implementations:

```rust
trait Importer {
    fn can_handle(&self, input: &ImportInput) -> bool;
    fn parse(&self, input: &ImportInput) -> Result<Vec<StagedTransaction>>;
}
```

- **Staged** transactions are reviewed by the user before commit (preview UI).
- Each row is hashed (`source_row_hash`) so re-imports are idempotent.
- PDF importers are per-issuer (TD, RBC, Amex, etc.); start with a generic CSV
  importer and add PDF parsers as real statements are thrown at it.
- Online sources (Plaid/Flinks/direct broker APIs) are deferred; the trait is
  designed so they slot in later.

## 6. Categorization

- **Rule engine** (first): match on merchant regex / amount / account /
  description / date range → assign category (+tags). Rules are ordered by
  priority and editable in the UI.
- **Manual override**: always wins. Stored as an explicit `rule_override`
  linked to the transaction.
- **ML classifier** (later): only if rules become unwieldy. Out of scope for
  MVP.

## 7. Reporting & exports

- Cash-flow summary (month / quarter / year).
- Category breakdown with drill-down into transactions.
- Net worth over time (requires valuations for investments).
- Investment positions and unrealized P/L.
- Exports: Excel (formatted, multi-sheet), CSV (raw tables), PDF (formatted
  report).

## 8. Security & privacy

- Local-only: bind to `127.0.0.1` by default; no remote exposure.
- SQLite file under `~/.nutstash/` with `0600` perms. Decide on SQLCipher
  encryption in Phase 1.
- Secrets (future API tokens for online sources) in the OS keychain, not the DB.
- No telemetry, no network calls by default; egress only for opt-in features
  (FX rates, prices).
- Imported source files are stored alongside the DB for audit; user can purge.

## 9. Phased roadmap

### Phase 0 — Scaffolding
- Workspace, CI (fmt, clippy, test), CLAUDE.md, license, basic README.
- `core` crate with `Money`, `Currency`, `Amount`, `TransactionId` types.
- SQLite + `sqlx` migrations for accounts, transactions, categories.
- Minimal axum server with a health endpoint.
- Minimal Leptos page that lists accounts.

### Phase 1 — Ingest & categorize (MVP)
- Generic CSV importer with mapping UI (pick date / amount / description columns).
- PDF importer for **CIBC** bank statements (primary bank).
- PDF importer for **Rogers Bank** credit card statements.
- Staging + review + commit workflow.
- Rule-based categorizer with manual override.
- Transaction list with filters (date, account, category, search).
- Basic dashboards: monthly spend, category breakdown.

### Phase 2 — Reports & exports
- Cash-flow and category reports.
- Excel/CSV/PDF export of the current aggregated state.
- Transfer detection between accounts (pair matching).
- Net worth chart (cash accounts first; investments come in Phase 3).

### Phase 3 — Investments
- Brokerage statement importers: **Questrade** and **Wealthsimple** (CSV first,
  PDF if/when needed).
- `instruments`, `positions_lots`, `prices` tables.
- End-of-day price ingest (manual CSV or one API, opt-in).
- Unrealized P/L, allocation, position history.

### Phase 4 — Tax artifacts
- Historical FX rates (Bank of Canada valet API).
- ACB per instrument (superficial loss rules to be investigated).
- T1135 report: foreign property above threshold, maxima during the year.
- RSU/ESPP cost basis helpers.
- PDF/Excel exports suitable for filing support docs.

### Phase 5 — Nice-to-haves
- Online source integrations (Plaid/Flinks or direct broker APIs).
- Budgets and alerts.
- Mobile-friendly UI pass.

## 10. Decisions & open questions

**Decided (2026-04-25):**

- Monetary storage: `rust_decimal` in `NUMERIC` columns.
- Date/time crate: `time`.
- At-rest protection: FileVault + `0600` perms; no SQLCipher for MVP.
- MVP importer targets: generic CSV, CIBC PDF (bank), Rogers Bank PDF (card).
- Phase 3 brokerage targets: Questrade, Wealthsimple.

**Still open:**

1. **FX source** — Bank of Canada valet is free and authoritative for CAD;
   confirm coverage for required currencies when Phase 4 lands.
2. **PDF parsing strategy** — heuristic text extraction vs. per-template
   parsers; will likely need both. Decide per issuer as statements arrive.
3. **Backup story** — simple "copy the SQLite file" + documented restore, or
   something fancier? Revisit once real data is in.
4. **Revisit encryption** if/when the DB file ever leaves the machine
   (cloud-sync, off-box backups).

## 11. Milestones & definition of done

- **M0 (Scaffolding done):** `cargo run` launches the server, Leptos page shows
  an empty accounts list, CI green.
- **M1 (MVP):** user can import a CSV, categorize transactions, and see a
  monthly spend dashboard — end to end, on their real data.
- **M2 (Exports):** user can export a styled Excel/PDF report of the current
  state.
- **M3 (Investments):** brokerage positions visible with up-to-date valuations.
- **M4 (Tax):** T1135 and ACB reports produced from the ledger for a full tax
  year.
