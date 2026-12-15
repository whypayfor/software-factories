//! Postgres-backed event bus using `LISTEN`/`NOTIFY`.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

use async_trait::async_trait;
use futures::stream::{self, BoxStream, StreamExt};
use sf_core::{
    ids::SessionId,
    store::{BusMessage, EventBus, StoreResult},
};
use sqlx::postgres::PgListener;
use tokio::sync::broadcast;

use crate::pool::{Db, DbError, store_error};

const CHANNEL: &str = "sf_session_events";
const MAX_PAYLOAD_BYTES: usize = 8000;
const CHANNEL_CAPACITY: usize = 1024;

type Senders = Arc<Mutex<HashMap<SessionId, broadcast::Sender<BusMessage>>>>;

/// A Postgres implementation of [`EventBus`].
pub struct PgEventBus {
    db: Db,
    senders: Senders,
}

impl PgEventBus {
    /// Connects a listener and starts the background fan-out task.
    pub async fn start(db: Db) -> Result<Self, DbError> {
        let mut listener = PgListener::connect_with(db.pool()).await?;
        listener.listen(CHANNEL).await?;

        let senders: Senders = Arc::new(Mutex::new(HashMap::new()));
        tokio::spawn(listen_loop(listener, db.clone(), senders.clone()));

        Ok(Self { db, senders })
    }
}

async fn connect_listener(db: &Db) -> Result<PgListener, sqlx::Error> {
    let mut listener = PgListener::connect_with(db.pool()).await?;
    listener.listen(CHANNEL).await?;
    Ok(listener)
}

async fn listen_loop(mut listener: PgListener, db: Db, senders: Senders) {
    loop {
        match listener.recv().await {
            Ok(notification) => dispatch(&senders, notification.payload()),
            Err(err) => {
                tracing::warn!(error = %err, "event bus listener failed");
                loop {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    match connect_listener(&db).await {
                        Ok(next) => {
                            listener = next;
                            break;
                        }
                        Err(err) => {
                            tracing::warn!(error = %err, "event bus listener reconnect failed");
                        }
                    }
                }
            }
        }
    }
}

fn lock_senders(
    senders: &Mutex<HashMap<SessionId, broadcast::Sender<BusMessage>>>,
) -> MutexGuard<'_, HashMap<SessionId, broadcast::Sender<BusMessage>>> {
    senders
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn parse_notification(payload: &str) -> Result<(SessionId, BusMessage), String> {
    let value: serde_json::Value = serde_json::from_str(payload).map_err(|err| err.to_string())?;
    let session_value = value
        .get("s")
        .ok_or_else(|| "missing session id".to_owned())?;
    let session: SessionId =
        serde_json::from_value(session_value.clone()).map_err(|err| err.to_string())?;
    let message_value = value.get("m").ok_or_else(|| "missing message".to_owned())?;
    let message: BusMessage =
        serde_json::from_value(message_value.clone()).map_err(|err| err.to_string())?;
    Ok((session, message))
}

fn dispatch(senders: &Senders, payload: &str) {
    let (session, message) = match parse_notification(payload) {
        Ok(parsed) => parsed,
        Err(err) => {
            tracing::debug!(error = %err, "ignoring malformed event bus payload");
            return;
        }
    };
    let mut guard = lock_senders(senders);
    if let Some(sender) = guard.get(&session) {
        if sender.receiver_count() == 0 {
            guard.remove(&session);
        } else {
            let _ = sender.send(message);
        }
    }
}

#[async_trait]
impl EventBus for PgEventBus {
    async fn publish(&self, session: SessionId, message: BusMessage) -> StoreResult<()> {
        let payload = serde_json::json!({ "s": session, "m": message }).to_string();
        if payload.len() > MAX_PAYLOAD_BYTES {
            tracing::debug!(
                session_id = %session,
                size = payload.len(),
                "dropping oversized event bus payload"
            );
            return Ok(());
        }
        sqlx::query("SELECT pg_notify($1, $2)")
            .bind(CHANNEL)
            .bind(payload)
            .execute(self.db.pool())
            .await
            .map_err(store_error)?;
        Ok(())
    }

    async fn subscribe(&self, session: SessionId) -> StoreResult<BoxStream<'static, BusMessage>> {
        let mut guard = lock_senders(&self.senders);
        if guard
            .get(&session)
            .is_some_and(|sender| sender.receiver_count() == 0)
        {
            guard.remove(&session);
        }
        let sender = guard
            .entry(session)
            .or_insert_with(|| broadcast::channel(CHANNEL_CAPACITY).0);
        let receiver = sender.subscribe();
        drop(guard);

        let stream: BoxStream<'static, BusMessage> =
            stream::unfold(receiver, |mut receiver| async move {
                loop {
                    match receiver.recv().await {
                        Ok(message) => return Some((message, receiver)),
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(broadcast::error::RecvError::Closed) => return None,
                    }
                }
            })
            .boxed();
        Ok(stream)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{insert_test_session, test_db};

    #[tokio::test]
    async fn subscriber_receives_appended_from_second_bus() {
        let Some(db) = test_db().await else { return };
        let session = insert_test_session(&db).await;
        let first = PgEventBus::start(db.clone())
            .await
            .expect("starts first bus");
        let second = PgEventBus::start(db).await.expect("starts second bus");

        let mut stream = first.subscribe(session).await.expect("subscribes");
        second
            .publish(session, BusMessage::Appended { last_seq: 5 })
            .await
            .expect("publishes");

        let message = tokio::time::timeout(Duration::from_secs(5), stream.next())
            .await
            .expect("receives before timeout")
            .expect("stream yields a message");
        assert_eq!(message, BusMessage::Appended { last_seq: 5 });
    }
}
