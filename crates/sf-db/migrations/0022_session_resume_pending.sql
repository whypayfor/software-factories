ALTER TABLE sessions
    ADD COLUMN resume_pending boolean NOT NULL DEFAULT false;
