ALTER TABLE goal_schedules
    ALTER COLUMN cron DROP NOT NULL;
ALTER TABLE goal_schedules
    ADD COLUMN webhook_token_hash bytea UNIQUE;
ALTER TABLE goal_schedules
    ADD CONSTRAINT goal_schedules_trigger_check
    CHECK (cron IS NOT NULL OR webhook_token_hash IS NOT NULL);

ALTER TABLE goal_schedule_runs
    DROP CONSTRAINT goal_schedule_runs_trigger_check;
ALTER TABLE goal_schedule_runs
    ADD CONSTRAINT goal_schedule_runs_trigger_check
    CHECK (trigger IN ('schedule', 'manual', 'webhook'));
