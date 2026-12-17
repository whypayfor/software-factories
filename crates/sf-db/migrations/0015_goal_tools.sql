ALTER TABLE sessions
    ADD COLUMN idle_since timestamptz;

CREATE TABLE goal_wakeups (
    id           bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    goal_id      uuid NOT NULL REFERENCES goals ON DELETE CASCADE,
    kind         text NOT NULL CHECK (kind IN
                 ('agent_idle', 'agent_ended', 'task_report', 'question',
                  'task_changed', 'goal_changed')),
    agent_id     uuid REFERENCES sessions ON DELETE SET NULL,
    task_id      uuid REFERENCES goal_tasks ON DELETE SET NULL,
    text         text NOT NULL,
    created_at   timestamptz NOT NULL DEFAULT now(),
    delivered_at timestamptz
);

CREATE INDEX goal_wakeups_undelivered ON goal_wakeups (goal_id, created_at ASC, id ASC)
    WHERE delivered_at IS NULL;

CREATE INDEX sessions_goal_idle ON sessions (idle_since)
    WHERE goal_id IS NOT NULL AND goal_role = 'agent' AND status = 'idle';
