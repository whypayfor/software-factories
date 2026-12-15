-- Sessions can end themselves once their current run completes.
ALTER TABLE sessions
    ADD COLUMN end_when_idle boolean NOT NULL DEFAULT false;
