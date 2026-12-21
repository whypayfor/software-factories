ALTER TABLE pools
    ADD COLUMN owner_user_id uuid REFERENCES users(id) ON DELETE CASCADE,
    ADD COLUMN preferred boolean NOT NULL DEFAULT true;

CREATE UNIQUE INDEX pools_personal_owner_key
    ON pools (org_id, owner_user_id)
    WHERE owner_user_id IS NOT NULL;

ALTER TABLE instance_settings
    ADD COLUMN personal_nodes_enabled boolean NOT NULL DEFAULT true;
