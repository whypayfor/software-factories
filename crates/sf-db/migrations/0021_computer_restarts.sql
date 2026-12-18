ALTER TABLE computers
    DROP CONSTRAINT computers_state_check;

ALTER TABLE computers
    ADD CONSTRAINT computers_state_check CHECK (state IN
        ('pending', 'creating', 'running', 'paused', 'suspended',
         'stopped', 'destroyed', 'failed', 'crashed')),
    ADD COLUMN restart_count integer NOT NULL DEFAULT 0,
    ADD COLUMN restart_window_started_at timestamptz;
