use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use crusty_ipc::{EventEnvelope, IpcEvent};
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;
use tokio::sync::broadcast;

use crate::error::DaemonError;

/// Default capacity for the internal `EventBus` broadcast channel.
pub const DEFAULT_EVENT_BUS_CAPACITY: usize = 4096;

/// Extension hook point for future in-process consumers (e.g., M5 bouncer or M6 scripting per ADR-0001).
#[async_trait]
pub trait EventConsumer: Send + Sync {
    async fn on_event(&self, envelope: &EventEnvelope);
}

/// Extension hook point for future custom command handlers (ADR-0001).
#[async_trait]
pub trait CommandHandler: Send + Sync {
    async fn handle_command(
        &self,
        method: &str,
        params: &serde_json::Value,
    ) -> Result<Option<serde_json::Value>, DaemonError>;
}

/// Internal fan-out event bus assigning monotonically increasing sequence numbers
/// and UTC RFC 3339 timestamps to every [`IpcEvent`].
#[derive(Debug, Clone)]
pub struct EventBus {
    tx: broadcast::Sender<EventEnvelope>,
    seq: Arc<AtomicU64>,
}

impl EventBus {
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        let (tx, _rx) = broadcast::channel(capacity.max(16));
        Self {
            tx,
            seq: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Publishes an [`IpcEvent`], returning the stamped [`EventEnvelope`].
    pub fn publish(&self, event: IpcEvent) -> EventEnvelope {
        let seq = self.seq.fetch_add(1, Ordering::Relaxed) + 1;
        let ts = now_rfc3339();
        let envelope = EventEnvelope { seq, ts, event };
        let _ = self.tx.send(envelope.clone());
        envelope
    }

    /// Subscribes to live events published after this call.
    #[must_use]
    pub fn subscribe(&self) -> broadcast::Receiver<EventEnvelope> {
        self.tx.subscribe()
    }

    /// Returns the most recently assigned sequence number (`0` if no events published yet).
    #[must_use]
    pub fn last_seq(&self) -> u64 {
        self.seq.load(Ordering::Relaxed)
    }
}

impl Default for EventBus {
    fn default() -> Self {
        Self::new(DEFAULT_EVENT_BUS_CAPACITY)
    }
}

/// Formats the current UTC wall-clock time as RFC 3339.
#[must_use]
pub fn now_rfc3339() -> String {
    OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .unwrap_or_else(|_| "1970-01-01T00:00:00Z".into())
}

/// Returns current UTC timestamp in milliseconds since Unix epoch.
#[must_use]
pub fn now_unix_ms() -> i64 {
    (OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000) as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn monotonic_sequence_and_broadcast_delivery() {
        let bus = EventBus::new(32);
        let mut rx1 = bus.subscribe();
        let mut rx2 = bus.subscribe();

        let e1 = bus.publish(IpcEvent::StreamLagged { dropped_count: 1 });
        let e2 = bus.publish(IpcEvent::StreamLagged { dropped_count: 2 });

        assert_eq!(e1.seq, 1);
        assert_eq!(e2.seq, 2);
        assert_eq!(bus.last_seq(), 2);

        assert_eq!(rx1.recv().await.unwrap().seq, 1);
        assert_eq!(rx1.recv().await.unwrap().seq, 2);
        assert_eq!(rx2.recv().await.unwrap().seq, 1);
        assert_eq!(rx2.recv().await.unwrap().seq, 2);
    }
}
