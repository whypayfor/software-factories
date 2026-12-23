//! Postgres connection pool, errors and migrations.

use sf_core::store::StoreError;
use sqlx::{PgPool, migrate::Migrator, postgres::PgPoolOptions};

/// The schema migrations, embedded at build time.
pub(crate) static MIGRATOR: Migrator = sqlx::migrate!("./migrations");

/// A Postgres connection pool shared by the storage implementations.
#[derive(Clone)]
pub struct Db {
    pool: PgPool,
}

impl Db {
    /// Connects to Postgres at `url` with at most `max_connections` connections.
    pub async fn connect(url: &str, max_connections: u32) -> Result<Self, DbError> {
        let pool = PgPoolOptions::new()
            .max_connections(max_connections)
            .connect(url)
            .await?;
        Ok(Self { pool })
    }

    /// Runs all pending schema migrations.
    pub async fn migrate(&self) -> Result<(), DbError> {
        MIGRATOR.run(&self.pool).await?;
        Ok(())
    }

    /// Returns the underlying connection pool.
    #[must_use]
    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    pub(crate) fn from_pool(pool: PgPool) -> Self {
        Self { pool }
    }
}

/// Error from connecting to, migrating or querying Postgres.
#[derive(Debug, thiserror::Error)]
pub enum DbError {
    /// A query or connection failed.
    #[error(transparent)]
    Sqlx(#[from] sqlx::Error),
    /// A migration failed.
    #[error(transparent)]
    Migrate(#[from] sqlx::migrate::MigrateError),
}

/// Maps a `sqlx` error to a [`StoreError`].
pub fn store_error(err: sqlx::Error) -> StoreError {
    if matches!(&err, sqlx::Error::RowNotFound) {
        return StoreError::NotFound;
    }
    let is_unique = err.as_database_error().and_then(|db| db.code()).as_deref() == Some("23505");
    if is_unique {
        return StoreError::Conflict(err.to_string());
    }
    StoreError::Backend(Box::new(err))
}

#[cfg(test)]
mod tests {
    use crate::testing::test_db;

    #[tokio::test]
    async fn migrate_twice_is_a_no_op() {
        let Some(db) = test_db().await else { return };
        db.migrate().await.expect("second migrate succeeds");
        db.migrate().await.expect("third migrate succeeds");
    }
}
