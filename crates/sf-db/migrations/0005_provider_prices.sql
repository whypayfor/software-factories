ALTER TABLE model_prices
    ADD COLUMN provider_id uuid REFERENCES providers ON DELETE CASCADE;

ALTER TABLE model_prices
    DROP CONSTRAINT model_prices_pkey;

CREATE UNIQUE INDEX model_prices_default_key
    ON model_prices (provider_kind, model)
    WHERE provider_id IS NULL;

CREATE UNIQUE INDEX model_prices_provider_key
    ON model_prices (provider_id, model)
    WHERE provider_id IS NOT NULL;
