ALTER TABLE providers
    ADD COLUMN all_orgs boolean NOT NULL DEFAULT false;

CREATE TABLE provider_org_access (
    provider_id uuid NOT NULL REFERENCES providers ON DELETE CASCADE,
    org_id      uuid NOT NULL REFERENCES orgs ON DELETE CASCADE,
    models      text[] NULL,
    PRIMARY KEY (provider_id, org_id)
);

CREATE INDEX provider_org_access_org_id_idx ON provider_org_access (org_id);

UPDATE providers
SET all_orgs = true
WHERE org_id IS NULL;

INSERT INTO provider_org_access (provider_id, org_id, models)
SELECT id, org_id, NULL
FROM providers
WHERE org_id IS NOT NULL;

DROP INDEX providers_name_key;

DO $$
DECLARE
    duplicate record;
    suffix text;
    base text;
    candidate text;
    counter integer;
BEGIN
    FOR duplicate IN
        SELECT id, name, org_id
        FROM (
            SELECT p.id,
                   p.name,
                   p.org_id,
                   row_number() OVER (
                       PARTITION BY p.name
                       ORDER BY p.created_at ASC, p.id ASC
                   ) AS position
            FROM providers p
        ) ranked
        WHERE position > 1
        ORDER BY name ASC, id ASC
    LOOP
        SELECT slug INTO suffix FROM orgs WHERE id = duplicate.org_id;
        suffix := left(COALESCE(suffix, 'instance'), 55);
        counter := 1;
        LOOP
            IF counter = 1 THEN
                base := left(
                    duplicate.name,
                    62 - length(suffix)
                );
                candidate := base || '-' || suffix;
            ELSE
                base := left(
                    duplicate.name,
                    62 - length(suffix) - length(counter::text) - 1
                );
                candidate := base || '-' || suffix || '-' || counter::text;
            END IF;
            EXIT WHEN NOT EXISTS (
                SELECT 1 FROM providers WHERE name = candidate
            );
            counter := counter + 1;
        END LOOP;
        RAISE NOTICE 'renamed duplicate provider % from % to %', duplicate.id, duplicate.name, candidate;
        UPDATE providers SET name = candidate WHERE id = duplicate.id;
    END LOOP;
END
$$;

UPDATE providers
SET org_id = NULL;

CREATE UNIQUE INDEX providers_name_key ON providers (name);
