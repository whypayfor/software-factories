//! Periodic garbage collection for released goal file objects and stale uploads.

use std::time::Duration;

use sf_db::{GoalFileError, GoalFileGcStats, GoalFileStore};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

const GC_INTERVAL: Duration = Duration::from_secs(3600);

/// Deletes old released goal file objects and never-committed uploads.
pub struct GoalFileGc {
    store: GoalFileStore,
}

impl GoalFileGc {
    /// Creates a garbage collector over `store`.
    #[must_use]
    pub fn new(store: GoalFileStore) -> Self {
        Self { store }
    }

    /// Runs one garbage collection pass.
    pub async fn run_once(&self) -> Result<GoalFileGcStats, GoalFileError> {
        self.store.gc_once().await
    }

    /// Runs garbage collection every hour until `shutdown` is cancelled.
    pub async fn run(&self, shutdown: CancellationToken) {
        loop {
            if shutdown.is_cancelled() {
                break;
            }
            match self.run_once().await {
                Ok(stats) if stats.objects == 0 && stats.uploads == 0 => {}
                Ok(stats) => info!(
                    objects = stats.objects,
                    uploads = stats.uploads,
                    "collected goal file garbage"
                ),
                Err(error) => warn!(error = %error, "goal file garbage collection pass failed"),
            }
            tokio::select! {
                _ = shutdown.cancelled() => break,
                _ = tokio::time::sleep(GC_INTERVAL) => {}
            }
        }
    }
}
