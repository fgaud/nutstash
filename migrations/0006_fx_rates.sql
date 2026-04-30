-- Cached Bank of Canada daily FX rates, keyed by (date, currency).
-- `rate_to_cad` is the multiplier that converts an amount denominated in
-- `currency` into CAD (so for USD on a day when USD/CAD = 1.37, one USD
-- equals 1.37 CAD). Stored as TEXT to preserve `Decimal` precision,
-- matching how transaction amounts are stored.
--
-- BoC only publishes on business days; callers are expected to
-- forward-fill from the most recent cached date for weekends/holidays.

CREATE TABLE fx_rates (
    date        TEXT NOT NULL CHECK (date GLOB '[0-9][0-9][0-9][0-9]-[0-9][0-9]-[0-9][0-9]'),
    currency    TEXT NOT NULL CHECK (currency IN ('USD','EUR')),
    rate_to_cad TEXT NOT NULL,
    PRIMARY KEY (date, currency)
);

CREATE INDEX idx_fx_rates_currency_date ON fx_rates(currency, date);
