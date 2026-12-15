//! Reaper: destroys ephemeral computers whose sessions ended or whose TTL passed.

use std::{sync::Arc, time::Duration};

use sf_core::{
    compute::{ComputerState, Retention},
    ids::ComputerId,
    session::{EventBody, NewSessionEvent, SessionStatus},
    store::{BusMessage, EventBus, EventStore, StoreResult},
};
use sf_db::{Computers, Sessions};
use sf_proto::node::{Command, CommandOutcome};
use time::OffsetDateTime;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use crate::nodes::NodeHub;

const DESTROY_TIMEOUT: Duration = Duration::from_secs(30);
const REAP_INTERVAL: Duration = Duration::from_secs(5);

/// Destroys ephemeral computers that are idle or past their TTL.
pub struct Reaper {
    computers: Arc<Computers>,
    sessions: Arc<Sessions>,
    event_store: Arc<dyn EventStore>,
    event_bus: Arc<dyn EventBus>,
    hub: NodeHub,
}

impl Reaper {
    /// Creates a reaper from storage handles and the node hub.
    pub fn new(
        computers: Computers,
        sessions: Sessions,
        event_store: Arc<dyn EventStore>,
        event_bus: Arc<dyn EventBus>,
        hub: NodeHub,
    ) -> Self {
        Self {
            computers: Arc::new(computers),
            sessions: Arc::new(sessions),
            event_store,
            event_bus,
            hub,
        }
    }

    /// Reaps eligible ephemeral computers and returns how many were destroyed.
    pub async fn run_once(&self) -> StoreResult<usize> {
        let computers = self.computers.list_live_ephemeral().await?;
        let now = OffsetDateTime::now_utc();
        let mut reaped = 0;

        for computer in computers {
            let ttl_expired = match computer.spec.retention {
                Retention::Ephemeral { ttl_secs } => {
                    let ttl = i64::try_from(ttl_secs).unwrap_or(i64::MAX);
                    now - computer.created_at > time::Duration::seconds(ttl)
                }
                Retention::Persistent { .. } => false,
            };
            let sessions = self.sessions.list_on_computer(computer.id).await?;
            let all_terminal =
                !sessions.is_empty() && sessions.iter().all(|session| session.status.is_terminal());
            if !ttl_expired && !all_terminal {
                continue;
            }
            if ttl_expired {
                self.end_active_sessions(computer.id, "computer ttl expired")
                    .await?;
            }
            if let Some(node) = computer.node_id
                && self.hub.is_connected(node)
            {
                match self
                    .hub
                    .send_command(
                        node,
                        Command::DestroyComputer {
                            computer_id: computer.id,
                        },
                        DESTROY_TIMEOUT,
                    )
                    .await
                {
                    Ok(CommandOutcome::Ok | CommandOutcome::Snapshot(_)) => {}
                    Ok(CommandOutcome::Error { message, .. }) => {
                        warn!(
                            computer_id = %computer.id,
                            node_id = %node,
                            message = %message,
                            "node failed to destroy reaped computer"
                        );
                    }
                    Err(error) => {
                        warn!(
                            computer_id = %computer.id,
                            node_id = %node,
                            error = %error,
                            "failed to send destroy command to node"
                        );
                    }
                }
            }
            self.computers
                .set_state(computer.id, &ComputerState::Destroyed)
                .await?;
            reaped += 1;
        }
        Ok(reaped)
    }

    /// Reaps ephemeral computers every 5 seconds until `shutdown` is cancelled.
    pub async fn run(&self, shutdown: CancellationToken) {
        loop {
            if shutdown.is_cancelled() {
                break;
            }
            match self.run_once().await {
                Ok(0) => {}
                Ok(count) => info!(count, "reaped ephemeral computers"),
                Err(error) => warn!(error = %error, "reaper pass failed"),
            }
            tokio::select! {
                _ = shutdown.cancelled() => break,
                _ = tokio::time::sleep(REAP_INTERVAL) => {}
            }
        }
    }

    async fn end_active_sessions(&self, computer_id: ComputerId, reason: &str) -> StoreResult<()> {
        let active = self.sessions.list_active_on_computer(computer_id).await?;
        for session in active {
            let event = NewSessionEvent {
                run_id: None,
                ts: OffsetDateTime::now_utc(),
                body: EventBody::SessionEnded {
                    status: SessionStatus::Failed,
                    reason: Some(reason.to_owned()),
                },
            };
            let stored = self.event_store.append(session.id, vec![event]).await?;
            if let Some(last) = stored.last()
                && let Err(error) = self
                    .event_bus
                    .publish(session.id, BusMessage::Appended { last_seq: last.seq })
                    .await
            {
                warn!(
                    computer_id = %computer_id,
                    session_id = %session.id,
                    error = %error,
                    "failed to publish session end"
                );
            }
            if let Err(error) = self
                .sessions
                .set_status(session.id, SessionStatus::Failed)
                .await
            {
                warn!(
                    computer_id = %computer_id,
                    session_id = %session.id,
                    error = %error,
                    "failed to mark session failed"
                );
            }
        }
        Ok(())
    }
}
