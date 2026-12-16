CREATE TABLE inbox_dismissals (
    user_id    uuid NOT NULL REFERENCES users ON DELETE CASCADE,
    session_id uuid NOT NULL REFERENCES sessions ON DELETE CASCADE,
    upto_seq   bigint NOT NULL,
    updated_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (user_id, session_id)
);

ALTER TABLE approvals
    ADD COLUMN event_seq bigint NOT NULL DEFAULT 0;

ALTER TABLE sessions
    ADD COLUMN inbox_kind text CHECK (inbox_kind IN ('failed', 'done')),
    ADD COLUMN inbox_seq bigint NOT NULL DEFAULT 0,
    ADD COLUMN inbox_ts timestamptz,
    ADD COLUMN inbox_summary text,
    ADD COLUMN last_assistant_line text;
