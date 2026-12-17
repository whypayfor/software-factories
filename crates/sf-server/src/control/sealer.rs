//! Periodic sealing of the append-only audit hash chain.

use std::time::Duration;

use sf_core::store::StoreResult;
use sf_db::AuditLog;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

const SEAL_INTERVAL: Duration = Duration::from_secs(1);

/// Seals pending audit events into each organisation's hash chain.
#[derive(Clone)]
pub struct AuditSealer {
    audit: AuditLog,
}

impl AuditSealer {
    /// Creates a sealer over `audit`.
    #[must_use]
    pub fn new(audit: AuditLog) -> Self {
        Self { audit }
    }

    /// Seals every pending audit event whose inserting transaction has finished.
    pub async fn run_once(&self) -> StoreResult<usize> {
        self.audit.seal_pending().await
    }

    /// Runs a sealing pass every second until `shutdown` is cancelled.
    pub async fn run(&self, shutdown: CancellationToken) {
        loop {
            if shutdown.is_cancelled() {
                break;
            }
            match self.run_once().await {
                Ok(0) => {}
                Ok(count) => info!(count, "sealed audit events"),
                Err(error) => warn!(error = %error, "audit sealing pass failed"),
            }
            tokio::select! {
                _ = shutdown.cancelled() => break,
                _ = tokio::time::sleep(SEAL_INTERVAL) => {}
            }
        }
    }
}
