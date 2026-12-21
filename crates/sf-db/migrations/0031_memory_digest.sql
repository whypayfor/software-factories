ALTER TABLE memories
    ADD COLUMN kind text NOT NULL DEFAULT 'manual' CHECK (kind IN ('manual', 'generated')),
    ADD CONSTRAINT memories_generated_scope_check CHECK (kind = 'manual' OR scope = 'org');

ALTER TABLE orgs
    ADD COLUMN memories_digest_enabled boolean NOT NULL DEFAULT false,
    ADD COLUMN memories_digest_model text;

CREATE TABLE memory_digest_runs (
    id               uuid PRIMARY KEY,
    org_id           uuid NOT NULL REFERENCES orgs ON DELETE CASCADE,
    started_at       timestamptz NOT NULL,
    finished_at      timestamptz,
    status           text NOT NULL CHECK (status IN ('running', 'completed', 'failed', 'skipped')),
    session_id       uuid REFERENCES sessions(id) ON DELETE SET NULL,
    detail           text,
    memories_written integer NOT NULL DEFAULT 0
);

CREATE INDEX memory_digest_runs_org_started
    ON memory_digest_runs (org_id, started_at DESC);

CREATE UNIQUE INDEX memory_digest_runs_one_running
    ON memory_digest_runs (org_id)
    WHERE status = 'running';
