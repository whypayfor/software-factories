//! In-memory GitHub App installation access token cache and minting.

use std::{
    collections::HashMap,
    fmt,
    sync::{Mutex, MutexGuard, PoisonError},
};

use sf_core::store::StoreError;
use sf_db::{AuditAction, AuditActor, AuditContext, GithubStore};
use time::{Duration, OffsetDateTime, format_description::well_known::Rfc3339};
use tokio::sync::watch;
use tracing::warn;

use crate::github::{
    client::{GithubClient, GithubError, goal_token_permissions},
    jwt::sign_app_jwt,
};

/// A cached installation token. Its debug form hides the token value.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct CachedInstallationToken {
    token: String,
    expires_at: OffsetDateTime,
}

impl CachedInstallationToken {
    /// Returns the token value for attaching to a request rule.
    pub(crate) fn token(&self) -> &str {
        &self.token
    }

    /// When GitHub expires the token.
    #[cfg(test)]
    pub(crate) fn expires_at(&self) -> OffsetDateTime {
        self.expires_at
    }

    fn needs_refresh(&self, now: OffsetDateTime) -> bool {
        self.expires_at - now < REFRESH_MARGIN
    }
}

impl fmt::Debug for CachedInstallationToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CachedInstallationToken")
            .field("token", &"<redacted>")
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

const REFRESH_MARGIN: Duration = Duration::minutes(15);
const MIN_BACKOFF: Duration = Duration::seconds(30);
const MAX_BACKOFF: Duration = Duration::minutes(15);

/// The outcome of asking for a token to deliver to a computer.
pub(crate) struct DeliveryToken {
    /// The token to attach, when one is available.
    pub(crate) token: Option<CachedInstallationToken>,
    /// Whether an outdated cached token was replaced by this call.
    pub(crate) replaced_outdated: bool,
}

/// The outcome of refreshing one installation's token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RefreshTokenOutcome {
    /// A new token was minted and cached.
    Refreshed,
    /// The cached token is still valid for more than fifteen minutes.
    NotDue,
    /// The App or installation is missing or the installation is suspended.
    Missing,
    /// Minting failed and is waiting for its next backoff attempt.
    Failed,
    /// Minting is waiting for its next backoff attempt.
    Backoff,
}

enum FlightResult {
    Minted(Option<CachedInstallationToken>),
    Failed,
}

impl Clone for FlightResult {
    fn clone(&self) -> Self {
        match self {
            Self::Minted(token) => Self::Minted(token.clone()),
            Self::Failed => Self::Failed,
        }
    }
}

enum MintJoinedOutcome {
    AlreadyFresh(CachedInstallationToken),
    Minted {
        token: CachedInstallationToken,
        had_previous: bool,
        leader: bool,
    },
    Missing,
    Failed,
    Backoff,
}

struct Backoff {
    failures: u32,
    next_attempt: OffsetDateTime,
}

#[derive(Default)]
struct TokenState {
    cached: HashMap<i64, CachedInstallationToken>,
    inflight: HashMap<i64, watch::Receiver<Option<FlightResult>>>,
    backoff: HashMap<i64, Backoff>,
    epochs: HashMap<i64, u64>,
}

#[derive(Debug, thiserror::Error)]
enum GithubTokenError {
    #[error(transparent)]
    Github(#[from] GithubError),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error("invalid github token expiry")]
    InvalidExpiry,
}

/// Holds one installation token per linked installation in memory only.
pub(crate) struct GithubTokens {
    store: GithubStore,
    audit: sf_db::AuditLog,
    clock: Mutex<Option<OffsetDateTime>>,
    state: Mutex<TokenState>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn backoff_delay(failures: u32) -> Duration {
    let shift = failures.saturating_sub(1).min(5);
    let base = u64::try_from(MIN_BACKOFF.whole_seconds()).unwrap_or(30);
    let seconds = base
        .saturating_mul(1_u64 << shift)
        .min(u64::try_from(MAX_BACKOFF.whole_seconds()).unwrap_or(900));
    Duration::seconds(i64::try_from(seconds).unwrap_or(900))
}

impl GithubTokens {
    /// Creates a token cache backed by the given GitHub store and audit log.
    pub(crate) fn new(store: GithubStore, audit: sf_db::AuditLog) -> Self {
        Self {
            store,
            audit,
            clock: Mutex::new(None),
            state: Mutex::new(TokenState::default()),
        }
    }

    /// Freezes the clock for tests.
    #[cfg(test)]
    pub(crate) fn set_time(&self, now: OffsetDateTime) {
        *lock(&self.clock) = Some(now);
    }

    fn now(&self) -> OffsetDateTime {
        match *lock(&self.clock) {
            Some(now) => now,
            None => OffsetDateTime::now_utc(),
        }
    }

    /// Returns the cached token for an installation, without minting.
    pub(crate) fn cached(&self, installation_id: i64) -> Option<CachedInstallationToken> {
        lock(&self.state).cached.get(&installation_id).cloned()
    }

    /// Whether the cache has a token or pending backoff for an installation.
    pub(crate) fn is_tracked(&self, installation_id: i64) -> bool {
        let state = lock(&self.state);
        state.cached.contains_key(&installation_id) || state.backoff.contains_key(&installation_id)
    }

    /// Drops cached and backoff state for an installation, returning whether a token was cached.
    pub(crate) fn invalidate(&self, installation_id: i64) -> bool {
        let mut state = lock(&self.state);
        let had_token = state.cached.remove(&installation_id).is_some();
        state.backoff.remove(&installation_id);
        let epoch = state.epochs.entry(installation_id).or_insert(0);
        *epoch = epoch.wrapping_add(1);
        had_token
    }

    /// Returns a token for delivering secrets to a goal computer.
    pub(crate) async fn token_for_delivery(&self, installation_id: i64) -> DeliveryToken {
        let now = self.now();
        let outcome = self.mint_joined(installation_id, now).await;
        match outcome {
            MintJoinedOutcome::AlreadyFresh(token) => DeliveryToken {
                token: Some(token),
                replaced_outdated: false,
            },
            MintJoinedOutcome::Minted {
                token,
                had_previous,
                leader,
            } => DeliveryToken {
                token: Some(token),
                replaced_outdated: leader && had_previous,
            },
            MintJoinedOutcome::Missing => DeliveryToken {
                token: None,
                replaced_outdated: false,
            },
            MintJoinedOutcome::Failed | MintJoinedOutcome::Backoff => DeliveryToken {
                token: self.cached(installation_id),
                replaced_outdated: false,
            },
        }
    }

    /// Refreshes an installation's token when it is missing or close to expiry.
    pub(crate) async fn refresh_token(&self, installation_id: i64) -> RefreshTokenOutcome {
        let now = self.now();
        match self.mint_joined(installation_id, now).await {
            MintJoinedOutcome::AlreadyFresh(_) => RefreshTokenOutcome::NotDue,
            MintJoinedOutcome::Minted { .. } => RefreshTokenOutcome::Refreshed,
            MintJoinedOutcome::Missing => RefreshTokenOutcome::Missing,
            MintJoinedOutcome::Failed => RefreshTokenOutcome::Failed,
            MintJoinedOutcome::Backoff => RefreshTokenOutcome::Backoff,
        }
    }

    async fn mint_joined(&self, installation_id: i64, now: OffsetDateTime) -> MintJoinedOutcome {
        enum Role {
            Leader {
                tx: watch::Sender<Option<FlightResult>>,
                epoch: u64,
                previous: Option<CachedInstallationToken>,
            },
            Follower(watch::Receiver<Option<FlightResult>>),
        }

        let role = {
            let mut state = lock(&self.state);
            if let Some(cached) = state.cached.get(&installation_id)
                && !cached.needs_refresh(now)
            {
                return MintJoinedOutcome::AlreadyFresh(cached.clone());
            }
            if let Some(rx) = state.inflight.get(&installation_id).cloned() {
                Role::Follower(rx)
            } else {
                if let Some(backoff) = state.backoff.get(&installation_id)
                    && backoff.next_attempt > now
                {
                    return MintJoinedOutcome::Backoff;
                }
                let (tx, rx) = watch::channel(None);
                state.inflight.insert(installation_id, rx);
                let epoch = state.epochs.get(&installation_id).copied().unwrap_or(0);
                let previous = state.cached.get(&installation_id).cloned();
                Role::Leader {
                    tx,
                    epoch,
                    previous,
                }
            }
        };

        match role {
            Role::Follower(mut rx) => loop {
                if let Some(result) = rx.borrow().clone() {
                    return match result {
                        FlightResult::Minted(Some(token)) => MintJoinedOutcome::Minted {
                            token,
                            had_previous: false,
                            leader: false,
                        },
                        FlightResult::Minted(None) => MintJoinedOutcome::Missing,
                        FlightResult::Failed => MintJoinedOutcome::Failed,
                    };
                }
                if rx.changed().await.is_err() {
                    return MintJoinedOutcome::Failed;
                }
            },
            Role::Leader {
                tx,
                epoch,
                previous,
            } => {
                let result = self.mint_installation(installation_id, now).await;
                let mut log_failure = None;
                let (outcome, flight) = {
                    let mut state = lock(&self.state);
                    state.inflight.remove(&installation_id);
                    let current_epoch = state.epochs.get(&installation_id).copied().unwrap_or(0);
                    if current_epoch != epoch {
                        (MintJoinedOutcome::Missing, FlightResult::Minted(None))
                    } else {
                        match result {
                            Ok(Some(token)) => {
                                state.cached.insert(installation_id, token.clone());
                                state.backoff.remove(&installation_id);
                                (
                                    MintJoinedOutcome::Minted {
                                        token: token.clone(),
                                        had_previous: previous.is_some(),
                                        leader: true,
                                    },
                                    FlightResult::Minted(Some(token)),
                                )
                            }
                            Ok(None) => {
                                state.cached.remove(&installation_id);
                                state.backoff.remove(&installation_id);
                                (MintJoinedOutcome::Missing, FlightResult::Minted(None))
                            }
                            Err(error) => {
                                let message = error.to_string();
                                let failures = state
                                    .backoff
                                    .get(&installation_id)
                                    .map_or(0, |backoff| backoff.failures);
                                let attempts = failures.saturating_add(1);
                                let next_attempt = now + backoff_delay(attempts);
                                state.backoff.insert(
                                    installation_id,
                                    Backoff {
                                        failures: attempts,
                                        next_attempt,
                                    },
                                );
                                log_failure = Some(message);
                                (MintJoinedOutcome::Failed, FlightResult::Failed)
                            }
                        }
                    }
                };
                let _ = tx.send(Some(flight));
                if let Some(message) = log_failure {
                    warn!(
                        installation_id,
                        error = %message,
                        "failed to mint github installation token"
                    );
                }
                outcome
            }
        }
    }

    async fn mint_installation(
        &self,
        installation_id: i64,
        now: OffsetDateTime,
    ) -> Result<Option<CachedInstallationToken>, GithubTokenError> {
        let Some(installation) = self.store.installation_by_id(installation_id).await? else {
            return Ok(None);
        };
        if installation.suspended_at.is_some() {
            return Ok(None);
        }
        let Some(credentials) = self.store.credentials().await? else {
            return Ok(None);
        };
        let client = GithubClient::new(&credentials.app.web_url, &credentials.app.api_url)?;
        let app_jwt = sign_app_jwt(&credentials.private_key, &credentials.app.client_id, now)?;
        let minted = client
            .create_goal_installation_token(&app_jwt, installation_id)
            .await?;
        let expires_at = minted
            .expires_at
            .format(&Rfc3339)
            .map_err(|_| GithubTokenError::InvalidExpiry)?;
        crate::audit::record_now(
            &self.audit,
            Some(installation.org_id),
            AuditActor::System,
            AuditAction::GithubTokenIssued,
            &installation_id.to_string(),
            serde_json::json!({
                "installation_id": installation_id,
                "permissions": goal_token_permissions(),
                "expires_at": expires_at,
            }),
            &AuditContext::default(),
        )
        .await?;
        Ok(Some(CachedInstallationToken {
            token: minted.token,
            expires_at: minted.expires_at,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_doubles_and_caps() {
        assert_eq!(backoff_delay(1), Duration::seconds(30));
        assert_eq!(backoff_delay(2), Duration::seconds(60));
        assert_eq!(backoff_delay(3), Duration::seconds(120));
        assert_eq!(backoff_delay(20), MAX_BACKOFF);
    }

    #[test]
    fn cached_token_debug_redacts_the_token() {
        let token = CachedInstallationToken {
            token: "ghs-secret-marker".to_owned(),
            expires_at: OffsetDateTime::UNIX_EPOCH,
        };
        let debug = format!("{token:?}");
        assert!(!debug.contains("ghs-secret-marker"));
        assert!(debug.contains("<redacted>"));
    }
}
