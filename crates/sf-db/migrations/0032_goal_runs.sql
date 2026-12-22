CREATE TABLE goal_runs (
    id                uuid PRIMARY KEY,
    goal_id           uuid NOT NULL REFERENCES goals(id) ON DELETE CASCADE,
    number            integer NOT NULL,
    schedule_id       uuid REFERENCES goal_schedules(id) ON DELETE SET NULL,
    title             text NOT NULL,
    trigger           text NOT NULL CHECK (trigger IN ('schedule', 'manual', 'webhook', 'github')),
    status            text NOT NULL CHECK (status IN
                          ('running', 'done', 'needs_person', 'unfinished', 'limit_reached')),
    summary           text NOT NULL DEFAULT '',
    report            text NOT NULL DEFAULT '',
    cost_start_micros bigint NOT NULL,
    cost_end_micros   bigint,
    started_at        timestamptz NOT NULL DEFAULT now(),
    ended_at          timestamptz,
    UNIQUE (goal_id, number)
);
CREATE UNIQUE INDEX goal_runs_one_running ON goal_runs (goal_id) WHERE status = 'running';
CREATE INDEX goal_runs_goal_number ON goal_runs (goal_id, number DESC);

ALTER TABLE goal_tasks
    ADD COLUMN run_id uuid REFERENCES goal_runs(id) ON DELETE SET NULL;
CREATE INDEX goal_tasks_run ON goal_tasks (run_id) WHERE run_id IS NOT NULL;

ALTER TABLE goals
    ADD COLUMN max_run_cost_micros bigint
        CHECK (max_run_cost_micros IS NULL OR max_run_cost_micros >= 0);

ALTER TABLE goal_schedule_runs
    DROP CONSTRAINT goal_schedule_runs_outcome_check;
ALTER TABLE goal_schedule_runs
    ADD CONSTRAINT goal_schedule_runs_outcome_check CHECK (outcome IN
        ('delivered', 'skipped_pending', 'skipped_budget',
         'skipped_goal_inactive', 'skipped_running', 'failed'));
