//! Postgres-backed personal and organisation memories.

use serde_json::json;
use sf_core::{
    ids::{MemoryId, OrgId, SessionId, UserId},
    store::StoreError,
};
use sqlx::{Row, postgres::PgRow};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::{
    audit::{AuditAction, AuditActor, AuditContext, AuditLog},
    pool::{Db, store_error},
};

/// Maximum length of a memory in characters after trimming.
pub const MAX_MEMORY_TEXT_CHARS: usize = 2000;
/// Maximum number of personal memories one person may keep per organisation.
pub const MAX_USER_MEMORIES: i64 = 500;
/// Maximum number of organisation memories one organisation may keep.
pub const MAX_ORG_MEMORIES: i64 = 2000;
/// Maximum number of memories returned by one list request.
pub const MAX_MEMORY_LIST_LIMIT: u32 = 200;
/// Maximum number of memories an agent may save in one session in a rolling hour.
pub const MAX_SESSION_SAVES_PER_HOUR: i64 = 30;

/// Which audience a memory belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MemoryScope {
    /// Private to one person inside one organisation.
    User,
    /// Shared by every member of an organisation.
    Org,
}

/// Which memories a search may return.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MemorySearchScope {
    /// Organisation memories and, when present, the owner's personal memories.
    All,
    /// Only the owner's personal memories.
    User,
    /// Only organisation memories.
    Org,
}

impl MemorySearchScope {
    /// Stored filter string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::User => "user",
            Self::Org => "org",
        }
    }
}

impl MemoryScope {
    /// Stored string form.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Org => "org",
        }
    }

    /// Parses a stored string.
    pub fn from_db(value: &str) -> Result<Self, MemoryError> {
        match value {
            "user" => Ok(Self::User),
            "org" => Ok(Self::Org),
            other => Err(MemoryError::Store(StoreError::Backend(Box::new(
                InvalidMemoryValue(format!("unknown memory scope: {other}")),
            )))),
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct InvalidMemoryValue(String);

#[derive(Debug, thiserror::Error)]
#[error("deleted memory count does not fit in i64: {0}")]
struct InvalidMemoryCount(String);

/// The person shown as a memory's author.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryAuthor {
    /// The author's user id.
    pub id: UserId,
    /// The author's display name.
    pub name: String,
}

/// One stored memory with its author and provenance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryRecord {
    /// Memory identifier.
    pub id: MemoryId,
    /// Owning organisation.
    pub org_id: OrgId,
    /// Whether the memory is personal or organisation-wide.
    pub scope: MemoryScope,
    /// Owner of a personal memory; `None` for an organisation memory.
    pub owner_user_id: Option<UserId>,
    /// Trimmed plain-text memory content.
    pub text: String,
    /// The user who created the memory, if that account still exists.
    pub author: Option<MemoryAuthor>,
    /// Optional session that caused the write.
    pub source_session_id: Option<SessionId>,
    /// When the memory was created.
    pub created_at: OffsetDateTime,
    /// When the memory was last edited.
    pub updated_at: OffsetDateTime,
}

/// Errors from memory storage and validation.
#[derive(Debug, thiserror::Error)]
pub enum MemoryError {
    /// The memory does not exist for this scope and owner.
    #[error("not found")]
    NotFound,
    /// A memory with the same normalised text already exists.
    #[error("memory already exists")]
    Duplicate,
    /// The scope's memory limit has been reached.
    #[error("memory limit reached")]
    LimitReached,
    /// The text looks like a credential.
    #[error("memory looks like a secret")]
    LooksLikeSecret,
    /// The request is invalid.
    #[error("bad request: {0}")]
    BadRequest(String),
    /// The storage backend failed.
    #[error(transparent)]
    Store(StoreError),
}

impl From<StoreError> for MemoryError {
    fn from(error: StoreError) -> Self {
        match error {
            StoreError::NotFound => Self::NotFound,
            other => Self::Store(other),
        }
    }
}

fn from_sql(error: sqlx::Error) -> MemoryError {
    MemoryError::from(store_error(error))
}

/// Trims and validates memory text, returning the trimmed string.
pub fn validate_memory_text(text: &str) -> Result<String, MemoryError> {
    let trimmed = text.trim();
    let length = trimmed.chars().count();
    if !(1..=MAX_MEMORY_TEXT_CHARS).contains(&length) {
        return Err(MemoryError::BadRequest(format!(
            "memory text must be between 1 and {MAX_MEMORY_TEXT_CHARS} characters"
        )));
    }
    if looks_like_secret(trimmed) {
        return Err(MemoryError::LooksLikeSecret);
    }
    Ok(trimmed.to_owned())
}

/// Normalises memory text for duplicate detection.
#[must_use]
pub fn normalize_memory_text(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// Returns whether `text` contains a recognisable credential shape.
#[must_use]
pub fn looks_like_secret(text: &str) -> bool {
    contains_private_key_marker(text)
        || [
            "sk-",
            "ghp_",
            "gho_",
            "ghs_",
            "github_pat_",
            "xoxb-",
            "xoxp-",
        ]
        .iter()
        .any(|prefix| contains_prefixed_token(text, prefix))
        || contains_aws_access_key(text)
        || contains_credential_assignment(text)
}

/// Fewest characters after a known token prefix for it to count as a credential.
const MIN_TOKEN_TAIL: usize = 16;

fn contains_private_key_marker(text: &str) -> bool {
    let Some(begin) = text.find("-----BEGIN ") else {
        return false;
    };
    text[begin..].contains("PRIVATE KEY-----")
}

fn token_boundary_before(text: &str, index: usize) -> bool {
    text[..index]
        .chars()
        .next_back()
        .is_none_or(|ch| !(ch.is_ascii_alphanumeric() || ch == '_' || ch == '-'))
}

fn contains_prefixed_token(text: &str, prefix: &str) -> bool {
    text.match_indices(prefix).any(|(index, _)| {
        if !token_boundary_before(text, index) {
            return false;
        }
        let rest = &text[index + prefix.len()..];
        rest.chars()
            .take_while(|ch| ch.is_ascii_alphanumeric() || *ch == '_' || *ch == '-')
            .count()
            >= MIN_TOKEN_TAIL
    })
}

fn contains_aws_access_key(text: &str) -> bool {
    text.match_indices("AKIA").any(|(index, _)| {
        if !token_boundary_before(text, index) {
            return false;
        }
        let rest = &text[index + 4..];
        let mut chars = rest.chars();
        for _ in 0..16 {
            let Some(ch) = chars.next() else {
                return false;
            };
            if !(ch.is_ascii_uppercase() || ch.is_ascii_digit()) {
                return false;
            }
        }
        chars
            .next()
            .is_none_or(|ch| !(ch.is_ascii_uppercase() || ch.is_ascii_digit()))
    })
}

fn contains_credential_assignment(text: &str) -> bool {
    let lowered = text.to_ascii_lowercase();
    for keyword in ["password", "passwd", "secret", "token", "api_key"] {
        for (index, _) in lowered.match_indices(keyword) {
            if !token_boundary_before(&lowered, index) {
                continue;
            }
            let mut chars = lowered[index + keyword.len()..].chars().peekable();
            while matches!(chars.peek(), Some(' ' | '\t')) {
                chars.next();
            }
            if !matches!(chars.next(), Some('=' | ':')) {
                continue;
            }
            while chars.peek().is_some_and(|ch| ch.is_whitespace()) {
                chars.next();
            }
            let mut value_chars = 0usize;
            while let Some(ch) = chars.peek().copied() {
                if ch.is_whitespace() {
                    break;
                }
                value_chars += 1;
                chars.next();
            }
            if value_chars >= 8 {
                return true;
            }
        }
    }
    false
}

fn memory_from_row(row: &PgRow) -> Result<MemoryRecord, MemoryError> {
    let scope = MemoryScope::from_db(&row.try_get::<String, _>("scope").map_err(from_sql)?)?;
    let owner_user_id = row
        .try_get::<Option<Uuid>, _>("owner_user_id")
        .map_err(from_sql)?
        .map(UserId::from_uuid);
    let created_by_user_id = row
        .try_get::<Option<Uuid>, _>("created_by_user_id")
        .map_err(from_sql)?
        .map(UserId::from_uuid);
    let author_name: Option<String> = row.try_get("author_name").map_err(from_sql)?;
    let author = match (created_by_user_id, author_name) {
        (Some(id), Some(name)) => Some(MemoryAuthor { id, name }),
        _ => None,
    };
    Ok(MemoryRecord {
        id: MemoryId::from_uuid(row.try_get::<Uuid, _>("id").map_err(from_sql)?),
        org_id: OrgId::from_uuid(row.try_get::<Uuid, _>("org_id").map_err(from_sql)?),
        scope,
        owner_user_id,
        text: row.try_get("text").map_err(from_sql)?,
        author,
        source_session_id: row
            .try_get::<Option<Uuid>, _>("source_session_id")
            .map_err(from_sql)?
            .map(SessionId::from_uuid),
        created_at: row.try_get("created_at").map_err(from_sql)?,
        updated_at: row.try_get("updated_at").map_err(from_sql)?,
    })
}

fn duplicate_exists_sql(excluding: bool) -> &'static str {
    if excluding {
        "SELECT EXISTS (
             SELECT 1 FROM memories
             WHERE org_id = $1
               AND scope = $2
               AND owner_user_id IS NOT DISTINCT FROM $3::uuid
               AND id <> $4
               AND lower(regexp_replace(
                       regexp_replace(text, '^[[:space:]]+|[[:space:]]+$', '', 'g'),
                       '[[:space:]]+', ' ', 'g')) = $5
         )"
    } else {
        "SELECT EXISTS (
             SELECT 1 FROM memories
             WHERE org_id = $1
               AND scope = $2
               AND owner_user_id IS NOT DISTINCT FROM $3::uuid
               AND lower(regexp_replace(
                       regexp_replace(text, '^[[:space:]]+|[[:space:]]+$', '', 'g'),
                       '[[:space:]]+', ' ', 'g')) = $4
         )"
    }
}

/// A store for personal and organisation agent memories.
#[derive(Clone)]
pub struct MemoryStore {
    db: Db,
}

impl MemoryStore {
    /// Creates a store backed by `db`.
    #[must_use]
    pub fn new(db: Db) -> Self {
        Self { db }
    }

    /// Lists memories for a scope and owner, newest first.
    pub async fn list(
        &self,
        org: OrgId,
        scope: MemoryScope,
        owner: Option<UserId>,
        query: Option<&str>,
        limit: u32,
        before: Option<OffsetDateTime>,
    ) -> Result<Vec<MemoryRecord>, MemoryError> {
        let limit = i64::from(limit.min(MAX_MEMORY_LIST_LIMIT));
        let rows = sqlx::query(
            "SELECT m.id, m.org_id, m.scope, m.owner_user_id, m.text,
                    m.created_by_user_id, u.display_name AS author_name,
                    m.source_session_id, m.created_at, m.updated_at
             FROM memories m
             LEFT JOIN users u ON u.id = m.created_by_user_id
             WHERE m.org_id = $1
               AND m.scope = $2
               AND m.owner_user_id IS NOT DISTINCT FROM $3::uuid
               AND ($4::timestamptz IS NULL OR m.created_at < $4)
               AND ($5::text IS NULL OR m.search @@ plainto_tsquery('simple', $5))
             ORDER BY m.created_at DESC, m.id DESC
             LIMIT $6",
        )
        .bind(org.as_uuid())
        .bind(scope.as_str())
        .bind(owner.map(|id| id.as_uuid()))
        .bind(before)
        .bind(query)
        .bind(limit)
        .fetch_all(self.db.pool())
        .await
        .map_err(from_sql)?;
        rows.iter().map(memory_from_row).collect()
    }

    /// Lists all memories for a scope and owner, oldest first.
    pub async fn list_all(
        &self,
        org: OrgId,
        scope: MemoryScope,
        owner: Option<UserId>,
    ) -> Result<Vec<MemoryRecord>, MemoryError> {
        let rows = sqlx::query(
            "SELECT m.id, m.org_id, m.scope, m.owner_user_id, m.text,
                    m.created_by_user_id, u.display_name AS author_name,
                    m.source_session_id, m.created_at, m.updated_at
             FROM memories m
             LEFT JOIN users u ON u.id = m.created_by_user_id
             WHERE m.org_id = $1
               AND m.scope = $2
               AND m.owner_user_id IS NOT DISTINCT FROM $3::uuid
             ORDER BY m.created_at ASC, m.id ASC",
        )
        .bind(org.as_uuid())
        .bind(scope.as_str())
        .bind(owner.map(|id| id.as_uuid()))
        .fetch_all(self.db.pool())
        .await
        .map_err(from_sql)?;
        rows.iter().map(memory_from_row).collect()
    }

    /// Searches memories visible to a session, best rank first and newest first on ties.
    pub async fn search(
        &self,
        org: OrgId,
        owner: Option<UserId>,
        query: &str,
        scope: MemorySearchScope,
        limit: u32,
    ) -> Result<Vec<MemoryRecord>, MemoryError> {
        let trimmed = query.trim();
        let no_query = trimmed.is_empty();
        let limit = i64::from(limit);
        let rows = sqlx::query(
            "SELECT m.id, m.org_id, m.scope, m.owner_user_id, m.text,
                    m.created_by_user_id, u.display_name AS author_name,
                    m.source_session_id, m.created_at, m.updated_at
             FROM memories m
             LEFT JOIN users u ON u.id = m.created_by_user_id
             WHERE m.org_id = $1
               AND (
                   ($4 = 'all' AND (m.scope = 'org'
                        OR (m.scope = 'user' AND m.owner_user_id = $2::uuid)))
                   OR ($4 = 'org' AND m.scope = 'org')
                   OR ($4 = 'user' AND m.scope = 'user'
                       AND m.owner_user_id = $2::uuid)
               )
               AND ($5::boolean OR m.search @@ replace(plainto_tsquery('simple', $3)::text, '&', '|')::tsquery)
             ORDER BY
               CASE WHEN $5::boolean THEN 0::real
                    ELSE ts_rank(m.search, replace(plainto_tsquery('simple', $3)::text, '&', '|')::tsquery)
               END DESC,
               m.created_at DESC,
               m.id DESC
             LIMIT $6",
        )
        .bind(org.as_uuid())
        .bind(owner.map(|id| id.as_uuid()))
        .bind(trimmed)
        .bind(scope.as_str())
        .bind(no_query)
        .bind(limit)
        .fetch_all(self.db.pool())
        .await
        .map_err(from_sql)?;
        rows.iter().map(memory_from_row).collect()
    }

    /// Counts memories saved by one session in the last rolling hour.
    pub async fn count_session_saves(&self, session: SessionId) -> Result<i64, MemoryError> {
        sqlx::query_scalar(
            "SELECT count(*)
             FROM memories
             WHERE source_session_id = $1
               AND created_at > now() - interval '1 hour'",
        )
        .bind(session.as_uuid())
        .fetch_one(self.db.pool())
        .await
        .map_err(from_sql)
    }

    /// Saves a personal memory for `owner` with `source_session` and `actor` recorded.
    #[allow(clippy::too_many_arguments)]
    pub async fn create_from_session_audited(
        &self,
        org: OrgId,
        owner: UserId,
        text: &str,
        source_session: SessionId,
        actor: AuditActor,
        context: &AuditContext,
    ) -> Result<MemoryRecord, MemoryError> {
        self.create_audited(
            org,
            MemoryScope::User,
            Some(owner),
            Some(owner),
            text,
            Some(source_session),
            actor,
            context,
        )
        .await
    }

    /// Returns whether memories are enabled by both the instance and the organisation.
    pub async fn memories_enabled(&self, org: OrgId) -> Result<bool, MemoryError> {
        let enabled: Option<bool> = sqlx::query_scalar(
            "SELECT o.memories_enabled AND s.memories_enabled
             FROM orgs o
             CROSS JOIN instance_settings s
             WHERE o.id = $1 AND s.singleton",
        )
        .bind(org.as_uuid())
        .fetch_optional(self.db.pool())
        .await
        .map_err(from_sql)?;
        enabled.ok_or(MemoryError::NotFound)
    }

    /// Creates one memory and records who changed it in the same transaction.
    #[allow(clippy::too_many_arguments)]
    pub async fn create_audited(
        &self,
        org: OrgId,
        scope: MemoryScope,
        owner: Option<UserId>,
        created_by: Option<UserId>,
        text: &str,
        source_session: Option<SessionId>,
        actor: AuditActor,
        context: &AuditContext,
    ) -> Result<MemoryRecord, MemoryError> {
        let text = validate_memory_text(text)?;
        let normalized = normalize_memory_text(&text);
        let mut tx = self.db.pool().begin().await.map_err(from_sql)?;
        let locked: Option<Uuid> =
            sqlx::query_scalar("SELECT id FROM orgs WHERE id = $1 FOR UPDATE")
                .bind(org.as_uuid())
                .fetch_optional(&mut *tx)
                .await
                .map_err(from_sql)?;
        if locked.is_none() {
            return Err(MemoryError::NotFound);
        }
        let duplicate: bool = sqlx::query_scalar(duplicate_exists_sql(false))
            .bind(org.as_uuid())
            .bind(scope.as_str())
            .bind(owner.map(|id| id.as_uuid()))
            .bind(&normalized)
            .fetch_one(&mut *tx)
            .await
            .map_err(from_sql)?;
        if duplicate {
            return Err(MemoryError::Duplicate);
        }
        let count: i64 = sqlx::query_scalar(
            "SELECT count(*)
             FROM memories
             WHERE org_id = $1
               AND scope = $2
               AND owner_user_id IS NOT DISTINCT FROM $3::uuid",
        )
        .bind(org.as_uuid())
        .bind(scope.as_str())
        .bind(owner.map(|id| id.as_uuid()))
        .fetch_one(&mut *tx)
        .await
        .map_err(from_sql)?;
        let limit = match scope {
            MemoryScope::User => MAX_USER_MEMORIES,
            MemoryScope::Org => MAX_ORG_MEMORIES,
        };
        if count >= limit {
            return Err(MemoryError::LimitReached);
        }
        let id = MemoryId::new();
        let row = sqlx::query(
            "WITH inserted AS (
                 INSERT INTO memories
                 (id, org_id, scope, owner_user_id, text, created_by_user_id,
                  source_session_id)
                 VALUES ($1, $2, $3, $4::uuid, $5, $6, $7)
                 RETURNING id, org_id, scope, owner_user_id, text,
                           created_by_user_id, source_session_id,
                           created_at, updated_at
             )
             SELECT i.id, i.org_id, i.scope, i.owner_user_id, i.text,
                    i.created_by_user_id, u.display_name AS author_name,
                    i.source_session_id, i.created_at, i.updated_at
             FROM inserted i
             LEFT JOIN users u ON u.id = i.created_by_user_id",
        )
        .bind(id.as_uuid())
        .bind(org.as_uuid())
        .bind(scope.as_str())
        .bind(owner.map(|id| id.as_uuid()))
        .bind(&text)
        .bind(created_by.map(|id| id.as_uuid()))
        .bind(source_session.map(|id| id.as_uuid()))
        .fetch_one(&mut *tx)
        .await
        .map_err(from_sql)?;
        let record = memory_from_row(&row)?;
        AuditLog::new(self.db.clone())
            .record(
                &mut tx,
                Some(org),
                actor,
                AuditAction::MemoryCreated,
                &id.to_string(),
                json!({"memory_id": id.to_string(), "scope": scope.as_str()}),
                context,
            )
            .await?;
        tx.commit().await.map_err(from_sql)?;
        Ok(record)
    }

    /// Updates one memory's text and records who changed it in the same transaction.
    #[allow(clippy::too_many_arguments)]
    pub async fn update_audited(
        &self,
        org: OrgId,
        scope: MemoryScope,
        owner: Option<UserId>,
        id: MemoryId,
        text: &str,
        actor: AuditActor,
        context: &AuditContext,
    ) -> Result<MemoryRecord, MemoryError> {
        let text = validate_memory_text(text)?;
        let normalized = normalize_memory_text(&text);
        let mut tx = self.db.pool().begin().await.map_err(from_sql)?;
        let locked: Option<Uuid> =
            sqlx::query_scalar("SELECT id FROM orgs WHERE id = $1 FOR UPDATE")
                .bind(org.as_uuid())
                .fetch_optional(&mut *tx)
                .await
                .map_err(from_sql)?;
        if locked.is_none() {
            return Err(MemoryError::NotFound);
        }
        let existing: Option<Uuid> = sqlx::query_scalar(
            "SELECT id
             FROM memories
             WHERE id = $1
               AND org_id = $2
               AND scope = $3
               AND owner_user_id IS NOT DISTINCT FROM $4::uuid
             FOR UPDATE",
        )
        .bind(id.as_uuid())
        .bind(org.as_uuid())
        .bind(scope.as_str())
        .bind(owner.map(|id| id.as_uuid()))
        .fetch_optional(&mut *tx)
        .await
        .map_err(from_sql)?;
        if existing.is_none() {
            return Err(MemoryError::NotFound);
        }
        let duplicate: bool = sqlx::query_scalar(duplicate_exists_sql(true))
            .bind(org.as_uuid())
            .bind(scope.as_str())
            .bind(owner.map(|id| id.as_uuid()))
            .bind(id.as_uuid())
            .bind(&normalized)
            .fetch_one(&mut *tx)
            .await
            .map_err(from_sql)?;
        if duplicate {
            return Err(MemoryError::Duplicate);
        }
        let row = sqlx::query(
            "WITH updated AS (
                 UPDATE memories
                 SET text = $1, updated_at = now()
                 WHERE id = $2
                   AND org_id = $3
                   AND scope = $4
                   AND owner_user_id IS NOT DISTINCT FROM $5::uuid
                 RETURNING id, org_id, scope, owner_user_id, text,
                           created_by_user_id, source_session_id,
                           created_at, updated_at
             )
             SELECT m.id, m.org_id, m.scope, m.owner_user_id, m.text,
                    m.created_by_user_id, u.display_name AS author_name,
                    m.source_session_id, m.created_at, m.updated_at
             FROM updated m
             LEFT JOIN users u ON u.id = m.created_by_user_id",
        )
        .bind(&text)
        .bind(id.as_uuid())
        .bind(org.as_uuid())
        .bind(scope.as_str())
        .bind(owner.map(|id| id.as_uuid()))
        .fetch_one(&mut *tx)
        .await
        .map_err(from_sql)?;
        let record = memory_from_row(&row)?;
        AuditLog::new(self.db.clone())
            .record(
                &mut tx,
                Some(org),
                actor,
                AuditAction::MemoryUpdated,
                &id.to_string(),
                json!({"memory_id": id.to_string(), "scope": scope.as_str()}),
                context,
            )
            .await?;
        tx.commit().await.map_err(from_sql)?;
        Ok(record)
    }

    /// Hard-deletes one memory and records who deleted it in the same transaction.
    pub async fn delete_audited(
        &self,
        org: OrgId,
        scope: MemoryScope,
        owner: Option<UserId>,
        id: MemoryId,
        actor: AuditActor,
        context: &AuditContext,
    ) -> Result<(), MemoryError> {
        let mut tx = self.db.pool().begin().await.map_err(from_sql)?;
        let deleted: Option<Uuid> = sqlx::query_scalar(
            "DELETE FROM memories
             WHERE id = $1
               AND org_id = $2
               AND scope = $3
               AND owner_user_id IS NOT DISTINCT FROM $4::uuid
             RETURNING id",
        )
        .bind(id.as_uuid())
        .bind(org.as_uuid())
        .bind(scope.as_str())
        .bind(owner.map(|id| id.as_uuid()))
        .fetch_optional(&mut *tx)
        .await
        .map_err(from_sql)?;
        if deleted.is_none() {
            return Err(MemoryError::NotFound);
        }
        AuditLog::new(self.db.clone())
            .record(
                &mut tx,
                Some(org),
                actor,
                AuditAction::MemoryDeleted,
                &id.to_string(),
                json!({"memory_id": id.to_string(), "scope": scope.as_str()}),
                context,
            )
            .await?;
        tx.commit().await.map_err(from_sql)?;
        Ok(())
    }

    /// Hard-deletes every memory in a scope and owner and records one audit row.
    pub async fn delete_all_audited(
        &self,
        org: OrgId,
        scope: MemoryScope,
        owner: Option<UserId>,
        actor: AuditActor,
        context: &AuditContext,
    ) -> Result<i64, MemoryError> {
        let mut tx = self.db.pool().begin().await.map_err(from_sql)?;
        let locked: Option<Uuid> =
            sqlx::query_scalar("SELECT id FROM orgs WHERE id = $1 FOR UPDATE")
                .bind(org.as_uuid())
                .fetch_optional(&mut *tx)
                .await
                .map_err(from_sql)?;
        if locked.is_none() {
            return Err(MemoryError::NotFound);
        }
        let deleted = sqlx::query(
            "DELETE FROM memories
             WHERE org_id = $1
               AND scope = $2
               AND owner_user_id IS NOT DISTINCT FROM $3::uuid",
        )
        .bind(org.as_uuid())
        .bind(scope.as_str())
        .bind(owner.map(|id| id.as_uuid()))
        .execute(&mut *tx)
        .await
        .map_err(from_sql)?
        .rows_affected();
        let deleted = i64::try_from(deleted).map_err(|error| {
            MemoryError::Store(StoreError::Backend(Box::new(InvalidMemoryCount(
                error.to_string(),
            ))))
        })?;
        let target = owner.map_or_else(|| org.to_string(), |id| id.to_string());
        let scope_label = match scope {
            MemoryScope::User => "user",
            MemoryScope::Org => "organisation",
        };
        AuditLog::new(self.db.clone())
            .record(
                &mut tx,
                Some(org),
                actor,
                AuditAction::MemoriesDeletedAll,
                &target,
                json!({"scope": scope_label, "count": deleted}),
                context,
            )
            .await?;
        tx.commit().await.map_err(from_sql)?;
        Ok(deleted)
    }

    /// Returns whether an organisation has memories enabled.
    pub async fn org_memories_enabled(&self, org: OrgId) -> Result<bool, MemoryError> {
        let enabled: Option<bool> =
            sqlx::query_scalar("SELECT memories_enabled FROM orgs WHERE id = $1")
                .bind(org.as_uuid())
                .fetch_optional(self.db.pool())
                .await
                .map_err(from_sql)?;
        enabled.ok_or(MemoryError::NotFound)
    }

    /// Sets an organisation's memories switch and audits a change.
    ///
    /// Writes no audit row when the stored value already matches.
    pub async fn set_org_memories_enabled_audited(
        &self,
        org: OrgId,
        enabled: bool,
        actor: AuditActor,
        context: &AuditContext,
    ) -> Result<bool, MemoryError> {
        let mut tx = self.db.pool().begin().await.map_err(from_sql)?;
        let current: Option<bool> =
            sqlx::query_scalar("SELECT memories_enabled FROM orgs WHERE id = $1 FOR UPDATE")
                .bind(org.as_uuid())
                .fetch_optional(&mut *tx)
                .await
                .map_err(from_sql)?;
        let Some(current) = current else {
            return Err(MemoryError::NotFound);
        };
        if current == enabled {
            tx.commit().await.map_err(from_sql)?;
            return Ok(enabled);
        }
        sqlx::query("UPDATE orgs SET memories_enabled = $1 WHERE id = $2")
            .bind(enabled)
            .bind(org.as_uuid())
            .execute(&mut *tx)
            .await
            .map_err(from_sql)?;
        AuditLog::new(self.db.clone())
            .record(
                &mut tx,
                Some(org),
                actor,
                AuditAction::MemoriesOrganisationSettingUpdated,
                &org.to_string(),
                json!({"enabled": enabled}),
                context,
            )
            .await?;
        tx.commit().await.map_err(from_sql)?;
        Ok(enabled)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_common_secret_shapes() {
        for text in [
            "-----BEGIN RSA PRIVATE KEY-----\nMIIEow",
            "-----BEGIN PRIVATE KEY-----\nabc",
            "use sk-1234567890abcdef for api access",
            "ghp_1234567890abcdef",
            "gho_1234567890abcdef",
            "ghs_1234567890abcdef",
            "github_pat_1234567890abcdef",
            "xoxb-1234567890-abcdef",
            "xoxp-1234567890-abcdef",
            "AKIAIOSFODNN7EXAMPLE",
            "password=supersecret123",
            "passwd: supersecret123",
            "secret = supersecret123",
            "TOKEN: supersecret123",
            "api_key=supersecret123",
        ] {
            assert!(looks_like_secret(text), "expected secret shape: {text}");
        }
    }

    #[test]
    fn allows_ordinary_sentences_mentioning_credentials() {
        for text in [
            "Remember that the password for staging rotates monthly.",
            "The agent should ask for a token before calling the API.",
            "We keep the secret in the vault, not in code.",
            "The token expires after one hour.",
            "Passwords are managed by the identity provider.",
            "Use the task-oriented workflow for release checks.",
            "We use sk-learn pipelines for the ranking model.",
            "Tokens that start with ghp_ belong to GitHub.",
        ] {
            assert!(!looks_like_secret(text), "false positive: {text}");
        }
    }

    #[test]
    fn normalizes_whitespace_and_case_for_duplicates() {
        assert_eq!(
            normalize_memory_text("  Hello\t\n  WORLD  again "),
            "hello world again"
        );
        assert_eq!(
            normalize_memory_text("Hello World Again"),
            "hello world again"
        );
    }

    #[test]
    fn validates_trimmed_text_length_bounds() {
        let text = "a".repeat(MAX_MEMORY_TEXT_CHARS);
        assert_eq!(
            validate_memory_text(&format!("  {text}  ")).expect("valid at max"),
            text
        );
        let too_long = "a".repeat(MAX_MEMORY_TEXT_CHARS + 1);
        assert!(matches!(
            validate_memory_text(&too_long),
            Err(MemoryError::BadRequest(_))
        ));
        assert!(matches!(
            validate_memory_text("   \n\t"),
            Err(MemoryError::BadRequest(_))
        ));
        assert!(matches!(
            validate_memory_text("api_key=supersecret123"),
            Err(MemoryError::LooksLikeSecret)
        ));
    }
}
