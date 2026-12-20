CREATE TABLE goal_schedules (
    id                 uuid PRIMARY KEY,
    goal_id            uuid NOT NULL REFERENCES goals(id) ON DELETE CASCADE,
    title              text NOT NULL,
    prompt             text NOT NULL,
    cron               text NOT NULL,
    enabled            boolean NOT NULL DEFAULT true,
    disabled_reason    text CHECK (disabled_reason IN
                        ('user', 'goal_archived', 'repeated_failures', 'owner_inactive')),
    created_by         uuid NOT NULL REFERENCES users(id),
    created_via        text NOT NULL CHECK (created_via IN ('person', 'orchestrator')),
    next_run_at        timestamptz,
    consecutive_misses integer NOT NULL DEFAULT 0,
    created_at         timestamptz NOT NULL DEFAULT now(),
    updated_at         timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX goal_schedules_goal ON goal_schedules (goal_id, created_at ASC, id ASC);
CREATE INDEX goal_schedules_due ON goal_schedules (next_run_at)
    WHERE enabled AND next_run_at IS NOT NULL;

CREATE TABLE goal_schedule_runs (
    id          bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    schedule_id uuid NOT NULL REFERENCES goal_schedules(id) ON DELETE CASCADE,
    fired_at    timestamptz NOT NULL,
    trigger     text NOT NULL CHECK (trigger IN ('schedule', 'manual')),
    outcome     text NOT NULL CHECK (outcome IN
                ('delivered', 'skipped_pending', 'skipped_budget',
                 'skipped_goal_inactive', 'failed')),
    wakeup_id   bigint REFERENCES goal_wakeups(id) ON DELETE SET NULL,
    detail      text
);
CREATE INDEX goal_schedule_runs_schedule ON goal_schedule_runs (schedule_id, fired_at DESC, id DESC);

ALTER TABLE goal_wakeups
    DROP CONSTRAINT goal_wakeups_kind_check;
ALTER TABLE goal_wakeups
    ADD CONSTRAINT goal_wakeups_kind_check CHECK (kind IN
        ('agent_idle', 'agent_ended', 'task_report', 'question',
         'task_changed', 'goal_changed', 'message', 'pull_request_changed',
         'schedule'));
ALTER TABLE goal_wakeups
    ADD COLUMN schedule_id uuid REFERENCES goal_schedules(id) ON DELETE SET NULL;
CREATE INDEX goal_wakeups_schedule_undelivered ON goal_wakeups (schedule_id)
    WHERE schedule_id IS NOT NULL AND delivered_at IS NULL;
