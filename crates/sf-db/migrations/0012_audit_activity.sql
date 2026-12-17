CREATE INDEX audit_events_org_target_ts ON audit_events (org_id, target, ts DESC, id DESC);
CREATE INDEX audit_events_org_actor_user_ts ON audit_events (org_id, actor_user_id, ts DESC, id DESC)
    WHERE actor_user_id IS NOT NULL;
CREATE INDEX audit_events_org_actor_service_account_ts
    ON audit_events (org_id, actor_service_account_id, ts DESC, id DESC)
    WHERE actor_service_account_id IS NOT NULL;
CREATE INDEX audit_events_org_computer_ts ON audit_events (org_id, computer_id, ts DESC, id DESC)
    WHERE computer_id IS NOT NULL;
