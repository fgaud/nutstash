# nutstash — project guide

## Test data must be anonymized

All test fixtures, test code, and test assertions MUST use synthesized data.
Never commit the user's real transactions, merchants, card numbers, or names
to this repo.

**Rules:**
- CSV fixtures under `tests/fixtures/` use placeholder merchants (`TEST CAFE`,
  `TEST GROCER`), placeholder cardholder names (`TESTER ONE`, `TESTER TWO`),
  and placeholder last-4 digits (`1111`, `2222`).
- Never copy rows from files under `~/Documents/` (or any real statement) into
  a fixture or a test assertion, even when debugging. Synthesize a row that
  matches the *shape* you need.
- Amounts in fixtures should be obviously fake round numbers (`$12.34`,
  `$100.00`, `-$500.00`) that could not plausibly be real charges.
- If you need to inspect the shape of a real file to understand the format,
  read it, learn the shape, then write fixtures from scratch. Do not
  copy-paste.

**Why:** real financial data is sensitive (PII + transaction history). The
repo is intended to be open-source-able and shareable. Leaking real rows into
git history is effectively permanent.
