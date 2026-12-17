ALTER TABLE goals
    ADD COLUMN orchestrator_model text;

ALTER TABLE goal_wakeups
    DROP CONSTRAINT goal_wakeups_kind_check;
ALTER TABLE goal_wakeups
    ADD CONSTRAINT goal_wakeups_kind_check CHECK (kind IN
        ('agent_idle', 'agent_ended', 'task_report', 'question',
         'task_changed', 'goal_changed', 'message'));
ALTER TABLE goal_wakeups
    ADD COLUMN author_user_id uuid REFERENCES users ON DELETE SET NULL;

CREATE TABLE session_prompt_meta (
    session_id uuid NOT NULL REFERENCES sessions ON DELETE CASCADE,
    run_id     uuid NOT NULL,
    parts      jsonb NOT NULL,
    PRIMARY KEY (session_id, run_id)
);
