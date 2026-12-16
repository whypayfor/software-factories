//! Inbox queries and dismissal storage.

use sf_core::{
    ids::{ApprovalId, ProjectId, SessionId, UserId},
    store::{StoreError, StoreResult},
};
use sqlx::Row;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::pool::{Db, store_error};

const MAX_ITEMS: usize = 100;

trait StoreExt<T> {
    fn store(self) -> StoreResult<T>;
}

impl<T> StoreExt<T> for Result<T, sqlx::Error> {
    fn store(self) -> StoreResult<T> {
        self.map_err(store_error)
    }
}

#[derive(Debug, thiserror::Error)]
#[error("unknown inbox kind: {0}")]
struct UnknownInboxKind(String);

fn to_u64(value: i64) -> StoreResult<u64> {
    u64::try_from(value).map_err(|err| StoreError::Backend(Box::new(err)))
}

fn to_i64(value: u64) -> StoreResult<i64> {
    i64::try_from(value).map_err(|err| StoreError::Backend(Box::new(err)))
}

fn hidden(upto_seq: Option<i64>, seq: u64) -> bool {
    let Some(upto_seq) = upto_seq else {
        return false;
    };
    i64::try_from(seq).is_ok_and(|seq| seq <= upto_seq)
}

/// The kind of an inbox item.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InboxKind {
    /// A pending approval that needs a decision.
    Approval,
    /// A failed run or an exhausted budget.
    Failed,
    /// A run that finished normally.
    Done,
}

impl InboxKind {
    /// Whether the item blocks progress and counts towards the badge.
    #[must_use]
    pub const fn is_blocking(self) -> bool {
        matches!(self, Self::Approval | Self::Failed)
    }
}

/// One row in the inbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InboxItem {
    /// What kind of item this is.
    pub kind: InboxKind,
    /// Session the item belongs to.
    pub session_id: SessionId,
    /// Session title.
    pub title: String,
    /// Short text for the row.
    pub summary: String,
    /// Sequence number of the event that produced the item.
    pub seq: u64,
    /// Time of the event that produced the item.
    pub ts: OffsetDateTime,
    /// Approval id, present for approval items.
    pub approval_id: Option<ApprovalId>,
}

/// The inbox for one user in one project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InboxListing {
    /// Number of blocking items before the item cap is applied.
    pub blocking: usize,
    /// Blocking items first, then newest first, capped at 100.
    pub items: Vec<InboxItem>,
}

/// Lists inbox items for `user` in `project`.
pub(crate) async fn list(db: &Db, project: ProjectId, user: UserId) -> StoreResult<InboxListing> {
    let session_rows = sqlx::query(
        "SELECT s.id, s.title, s.status, s.last_seq, s.created_at, s.ended_at,
                s.inbox_kind, s.inbox_seq, s.inbox_ts, s.inbox_summary,
                s.last_assistant_line, d.upto_seq
         FROM sessions s
         LEFT JOIN inbox_dismissals d
           ON d.session_id = s.id AND d.user_id = $2
         WHERE s.project_id = $1
           AND s.created_by_user_id = $2",
    )
    .bind(project.as_uuid())
    .bind(user.as_uuid())
    .fetch_all(db.pool())
    .await
    .store()?;

    let mut items = Vec::new();
    for row in &session_rows {
        let id = SessionId::from_uuid(row.try_get::<Uuid, _>("id").store()?);
        let title: String = row.try_get("title").store()?;
        let status: String = row.try_get("status").store()?;
        let last_seq = to_u64(row.try_get::<i64, _>("last_seq").store()?)?;
        let created_at: OffsetDateTime = row.try_get("created_at").store()?;
        let ended_at: Option<OffsetDateTime> = row.try_get("ended_at").store()?;
        let inbox_kind: Option<String> = row.try_get("inbox_kind").store()?;
        let inbox_seq = to_u64(row.try_get::<i64, _>("inbox_seq").store()?)?;
        let inbox_ts: Option<OffsetDateTime> = row.try_get("inbox_ts").store()?;
        let inbox_summary: Option<String> = row.try_get("inbox_summary").store()?;
        let last_assistant_line: Option<String> = row.try_get("last_assistant_line").store()?;
        let upto_seq: Option<i64> = row.try_get("upto_seq").store()?;

        let item = match inbox_kind.as_deref() {
            Some("failed") => Some((
                InboxKind::Failed,
                inbox_seq,
                inbox_ts.unwrap_or(created_at),
                inbox_summary.unwrap_or_default(),
            )),
            Some("done") => Some((
                InboxKind::Done,
                inbox_seq,
                inbox_ts.unwrap_or(created_at),
                inbox_summary.or(last_assistant_line).unwrap_or_default(),
            )),
            Some(other) => {
                return Err(StoreError::Backend(Box::new(UnknownInboxKind(
                    other.to_owned(),
                ))));
            }
            None if status == "completed" => Some((
                InboxKind::Done,
                last_seq,
                ended_at.unwrap_or(created_at),
                last_assistant_line.unwrap_or_default(),
            )),
            None => None,
        };
        if let Some((kind, seq, ts, summary)) = item
            && !hidden(upto_seq, seq)
        {
            items.push(InboxItem {
                kind,
                session_id: id,
                title,
                summary,
                seq,
                ts,
                approval_id: None,
            });
        }
    }

    let approval_rows = sqlx::query(
        "SELECT a.id, a.session_id, a.summary, a.event_seq, a.created_at,
                s.title, d.upto_seq
         FROM approvals a
         JOIN sessions s ON s.id = a.session_id
         LEFT JOIN inbox_dismissals d
           ON d.session_id = s.id AND d.user_id = $2
         WHERE a.allowed IS NULL
           AND s.project_id = $1
           AND s.created_by_user_id = $2
         ORDER BY a.created_at ASC, a.id ASC",
    )
    .bind(project.as_uuid())
    .bind(user.as_uuid())
    .fetch_all(db.pool())
    .await
    .store()?;

    for row in &approval_rows {
        let approval_id = ApprovalId::from_uuid(row.try_get::<Uuid, _>("id").store()?);
        let session_id = SessionId::from_uuid(row.try_get::<Uuid, _>("session_id").store()?);
        let summary: String = row.try_get("summary").store()?;
        let seq = to_u64(row.try_get::<i64, _>("event_seq").store()?)?;
        let ts: OffsetDateTime = row.try_get("created_at").store()?;
        let title: String = row.try_get("title").store()?;
        let upto_seq: Option<i64> = row.try_get("upto_seq").store()?;
        if hidden(upto_seq, seq) {
            continue;
        }
        items.push(InboxItem {
            kind: InboxKind::Approval,
            session_id,
            title,
            summary,
            seq,
            ts,
            approval_id: Some(approval_id),
        });
    }

    let blocking = items.iter().filter(|item| item.kind.is_blocking()).count();
    items.sort_by(|a, b| {
        b.kind
            .is_blocking()
            .cmp(&a.kind.is_blocking())
            .then_with(|| b.ts.cmp(&a.ts))
            .then_with(|| b.seq.cmp(&a.seq))
            .then_with(|| a.session_id.cmp(&b.session_id))
            .then_with(|| a.approval_id.cmp(&b.approval_id))
    });
    items.truncate(MAX_ITEMS);

    Ok(InboxListing { blocking, items })
}

/// Records that `user` dismissed inbox items for `session` up to `upto_seq`.
pub(crate) async fn dismiss(
    db: &Db,
    user: UserId,
    session: SessionId,
    upto_seq: u64,
) -> StoreResult<()> {
    let upto_seq = to_i64(upto_seq)?;
    sqlx::query(
        "INSERT INTO inbox_dismissals (user_id, session_id, upto_seq, updated_at)
         VALUES ($1, $2, $3, now())
         ON CONFLICT (user_id, session_id)
         DO UPDATE SET
             upto_seq = GREATEST(inbox_dismissals.upto_seq, EXCLUDED.upto_seq),
             updated_at = now()
         WHERE EXCLUDED.upto_seq > inbox_dismissals.upto_seq",
    )
    .bind(user.as_uuid())
    .bind(session.as_uuid())
    .bind(upto_seq)
    .execute(db.pool())
    .await
    .store()?;
    Ok(())
}
