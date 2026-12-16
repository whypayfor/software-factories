CREATE TABLE invites (
    id            uuid PRIMARY KEY,
    org_id        uuid NOT NULL REFERENCES orgs ON DELETE CASCADE,
    email         text NOT NULL,
    role          text NOT NULL CHECK (role IN ('owner', 'admin', 'member', 'viewer')),
    token_sha256  bytea NOT NULL UNIQUE,
    created_at    timestamptz NOT NULL DEFAULT now(),
    expires_at    timestamptz NOT NULL,
    accepted_at   timestamptz,
    revoked_at    timestamptz
);
CREATE INDEX invites_org ON invites (org_id);

CREATE TABLE invite_teams (
    invite_id uuid NOT NULL REFERENCES invites ON DELETE CASCADE,
    team_id   uuid NOT NULL REFERENCES teams ON DELETE CASCADE,
    PRIMARY KEY (invite_id, team_id)
);

ALTER TABLE projects
    ADD COLUMN archived_at timestamptz;
