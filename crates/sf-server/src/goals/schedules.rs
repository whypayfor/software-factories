//! Due-time runner for goal schedules.

use std::time::Duration;

use sf_core::ids::{GoalId, OrgId};
use sf_db::{
    AuditActor, AuditContext, Db, GithubScheduleEvent, GoalError, GoalRole, GoalScheduleRunRecord,
    GoalScheduleStore, GoalStatus, ScheduleId, ScheduleTrigger,
    goal_schedules::ScheduleFireAttempt,
};
use time::OffsetDateTime;
use tokio_util::sync::CancellationToken;
use tracing::warn;

use super::orchestrator::{cancel_turn, launch_orchestrator, prepare_orchestrator_start};
use crate::http::AppState;

const TICK_INTERVAL: Duration = Duration::from_secs(15);

/// Source used to construct a [`ScheduleRunner`].
pub enum ScheduleRunnerSource {
    /// Full control-plane state, allowing the runner to start orchestrators.
    State(Box<AppState>),
    /// Database only, for tests that already have a live orchestrator.
    Db(Db),
}

impl From<AppState> for ScheduleRunnerSource {
    fn from(state: AppState) -> Self {
        Self::State(Box::new(state))
    }
}

impl From<Db> for ScheduleRunnerSource {
    fn from(db: Db) -> Self {
        Self::Db(db)
    }
}

/// Fires due goal schedules and starts their orchestrators when needed.
#[derive(Clone)]
pub struct ScheduleRunner {
    state: Option<AppState>,
    db: Db,
}

impl ScheduleRunner {
    /// Creates a schedule runner from control-plane state or a database handle.
    pub fn new(source: impl Into<ScheduleRunnerSource>) -> Self {
        match source.into() {
            ScheduleRunnerSource::State(state) => Self {
                db: state.db.clone(),
                state: Some(*state),
            },
            ScheduleRunnerSource::Db(db) => Self { state: None, db },
        }
    }

    fn store(&self) -> GoalScheduleStore {
        GoalScheduleStore::new(self.db.clone())
    }

    #[allow(clippy::too_many_arguments)]
    async fn fire_one(
        &self,
        org: OrgId,
        goal_id: GoalId,
        schedule_id: ScheduleId,
        trigger: ScheduleTrigger,
        webhook_payload: Option<&[u8]>,
        github_event: Option<&GithubScheduleEvent>,
        now: OffsetDateTime,
    ) -> Result<ScheduleFireAttempt, GoalError> {
        let Some(schedule) = self.store().get(org, goal_id, schedule_id).await? else {
            return Ok(match trigger {
                ScheduleTrigger::Schedule => ScheduleFireAttempt::NotDue,
                ScheduleTrigger::Manual | ScheduleTrigger::Webhook | ScheduleTrigger::Github => {
                    ScheduleFireAttempt::NotFound
                }
            });
        };
        if trigger == ScheduleTrigger::Schedule
            && (!schedule.enabled || schedule.next_run_at.is_none_or(|at| at > now))
        {
            return Ok(ScheduleFireAttempt::NotDue);
        }
        if trigger == ScheduleTrigger::Webhook {
            if !schedule.webhook_enabled {
                return Ok(ScheduleFireAttempt::NotFound);
            }
            if !schedule.enabled {
                return Ok(ScheduleFireAttempt::Disabled);
            }
            if let Some(retry_after_seconds) =
                self.store().webhook_retry_after(schedule_id, now).await?
            {
                return Ok(ScheduleFireAttempt::RateLimited {
                    retry_after_seconds,
                });
            }
        }
        if trigger == ScheduleTrigger::Github {
            if schedule.github.is_none() {
                return Ok(ScheduleFireAttempt::NotFound);
            }
            if !schedule.enabled {
                return Ok(ScheduleFireAttempt::Disabled);
            }
        }
        let actor = AuditActor::User(schedule.created_by);
        let context = AuditContext::default();
        let (orchestrator_start, start_error) = if let Some(state) = &self.state {
            let live = state
                .goal_store()
                .live_orchestrator_id(org, goal_id)
                .await?;
            if live.is_some() {
                (None, None)
            } else {
                match state.goal_store().get(org, goal_id).await? {
                    Some(goal) if goal.status == GoalStatus::Active => {
                        match prepare_orchestrator_start(
                            state,
                            org,
                            &goal,
                            schedule.created_by,
                            actor,
                            &context,
                        )
                        .await
                        {
                            Ok(start) => (Some(start), None),
                            Err(error) => (None, Some(error.to_string())),
                        }
                    }
                    _ => (None, None),
                }
            }
        } else {
            (None, None)
        };
        let attempt = self
            .store()
            .fire_at(
                org,
                goal_id,
                schedule_id,
                trigger,
                webhook_payload,
                github_event,
                now,
                orchestrator_start,
                start_error,
            )
            .await?;
        let ScheduleFireAttempt::Fired(mut fire) = attempt else {
            return Ok(attempt);
        };
        if let Some(started) = fire.orchestrator.take() {
            let launch = match &self.state {
                Some(state) => {
                    launch_orchestrator(state, org, goal_id, started, actor, &context).await
                }
                None => Err(super::start::GoalStartError::Conflict(
                    "the schedule runner has no app state to start an orchestrator".to_owned(),
                )),
            };
            if let Err(error) = launch {
                let reason = error.to_string();
                fire.run = self
                    .store()
                    .fail_run(fire.run.id, &reason, fire.run.wakeup_id)
                    .await?;
            }
        }
        Ok(ScheduleFireAttempt::Fired(fire))
    }

    /// Fires due schedules using the current time and returns how many fired.
    pub async fn run_once(&self) -> Result<usize, GoalError> {
        self.run_once_at(OffsetDateTime::now_utc()).await
    }

    async fn enforce_run_limits(&self, now: OffsetDateTime) -> Result<usize, GoalError> {
        let over_limit = self.store().over_limit_runs().await?;
        let mut closed = 0;
        for entry in over_limit {
            if let Some(state) = &self.state {
                let agents = state
                    .goal_store()
                    .list_agents(entry.org_id, entry.goal_id)
                    .await?;
                for agent in agents
                    .into_iter()
                    .filter(|agent| agent.role == GoalRole::Agent && !agent.status.is_terminal())
                {
                    if let Err(error) = state
                        .orchestrator
                        .cancel_audited(agent.id, AuditActor::System, &AuditContext::default())
                        .await
                    {
                        warn!(
                            goal_id = %entry.goal_id,
                            session_id = %agent.id,
                            error = %error,
                            "failed to stop goal agent at run limit"
                        );
                    }
                }
                match cancel_turn(
                    state,
                    entry.org_id,
                    entry.goal_id,
                    AuditActor::System,
                    &AuditContext::default(),
                )
                .await
                {
                    Ok(()) => {}
                    Err(super::start::GoalStartError::Conflict(message))
                        if message == "no orchestrator is running" => {}
                    Err(error) => warn!(
                        goal_id = %entry.goal_id,
                        error = %error,
                        "failed to cancel goal orchestrator at run limit"
                    ),
                }
            }
            if self
                .store()
                .close_limit_reached_run(
                    entry.org_id,
                    entry.goal_id,
                    entry.run_id,
                    entry.limit_micros,
                    now,
                )
                .await?
                .is_some()
            {
                closed += 1;
            }
        }
        Ok(closed)
    }

    /// Fires due schedules at `now` and returns how many fired.
    pub async fn run_once_at(&self, now: OffsetDateTime) -> Result<usize, GoalError> {
        if let Err(error) = self.enforce_run_limits(now).await {
            warn!(error = %error, "failed to enforce goal run limits");
        }
        let due = self.store().due_schedules(now).await?;
        let mut fired = 0;
        for entry in due {
            match self
                .fire_one(
                    entry.org_id,
                    entry.goal_id,
                    entry.schedule_id,
                    ScheduleTrigger::Schedule,
                    None,
                    None,
                    now,
                )
                .await
            {
                Ok(ScheduleFireAttempt::Fired(_)) => fired += 1,
                Ok(
                    ScheduleFireAttempt::NotDue
                    | ScheduleFireAttempt::NotFound
                    | ScheduleFireAttempt::Disabled
                    | ScheduleFireAttempt::RateLimited { .. },
                )
                | Err(GoalError::NotFound) => {}
                Err(error) => warn!(
                    schedule_id = %entry.schedule_id,
                    goal_id = %entry.goal_id,
                    error = %error,
                    "schedule firing failed"
                ),
            }
        }
        Ok(fired)
    }

    /// Runs one schedule immediately and returns its recorded run.
    pub async fn run_now(
        &self,
        org: OrgId,
        goal_id: GoalId,
        schedule_id: ScheduleId,
    ) -> Result<GoalScheduleRunRecord, GoalError> {
        match self
            .fire_one(
                org,
                goal_id,
                schedule_id,
                ScheduleTrigger::Manual,
                None,
                None,
                OffsetDateTime::now_utc(),
            )
            .await?
        {
            ScheduleFireAttempt::Fired(fire) => Ok(fire.run),
            ScheduleFireAttempt::NotDue
            | ScheduleFireAttempt::NotFound
            | ScheduleFireAttempt::Disabled
            | ScheduleFireAttempt::RateLimited { .. } => Err(GoalError::NotFound),
        }
    }

    /// Fires one schedule from its webhook token.
    pub async fn run_webhook(
        &self,
        org: OrgId,
        goal_id: GoalId,
        schedule_id: ScheduleId,
        payload: &[u8],
    ) -> Result<ScheduleFireAttempt, GoalError> {
        self.fire_one(
            org,
            goal_id,
            schedule_id,
            ScheduleTrigger::Webhook,
            Some(payload),
            None,
            OffsetDateTime::now_utc(),
        )
        .await
    }

    /// Fires one schedule from a GitHub repository event.
    pub async fn run_github(
        &self,
        org: OrgId,
        goal_id: GoalId,
        schedule_id: ScheduleId,
        event: &GithubScheduleEvent,
    ) -> Result<ScheduleFireAttempt, GoalError> {
        self.fire_one(
            org,
            goal_id,
            schedule_id,
            ScheduleTrigger::Github,
            None,
            Some(event),
            OffsetDateTime::now_utc(),
        )
        .await
    }

    /// Fires due schedules every 15 seconds until `shutdown` is cancelled.
    pub async fn run(&self, shutdown: CancellationToken) {
        loop {
            if shutdown.is_cancelled() {
                break;
            }
            match self.run_once().await {
                Ok(_) => {}
                Err(error) => warn!(error = %error, "goal schedule pass failed"),
            }
            tokio::select! {
                _ = shutdown.cancelled() => break,
                _ = tokio::time::sleep(TICK_INTERVAL) => {}
            }
        }
    }
}
