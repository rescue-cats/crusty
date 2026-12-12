use std::sync::Arc;
use std::time::Duration;

use crusty_storage::{
    HistoryCursor, LogSink, NewMessage, ReadMarker, RetentionPolicy, SearchFilter, StorageBackend,
    StoredMessage, TargetSummary,
};
use tokio::sync::{mpsc, oneshot, RwLock};
use tokio::task::JoinHandle;

use crate::error::DaemonError;
use crate::event_bus::now_unix_ms;

const DEFAULT_QUEUE_CAPACITY: usize = 4096;

enum WorkerCmd {
    Persist(Box<NewMessage>),
    Flush(oneshot::Sender<Result<(), DaemonError>>),
    Shutdown(oneshot::Sender<Result<(), DaemonError>>),
}

/// Handle to the ordered background persistence worker (`SqliteStorage` + optional `LogSink`s).
#[derive(Clone)]
pub struct StorageWorkerHandle {
    backend: Arc<dyn StorageBackend>,
    sinks: Arc<RwLock<Vec<Arc<dyn LogSink>>>>,
    tx: mpsc::Sender<WorkerCmd>,
}

/// Running storage worker task wrapper so `DaemonRuntime` can await clean shutdown.
pub struct StorageWorker {
    handle: StorageWorkerHandle,
    join: JoinHandle<()>,
    prune_join: Option<JoinHandle<()>>,
}

impl StorageWorker {
    /// Spawns the ordered persistence worker and optional periodic retention pruner.
    #[must_use]
    pub fn spawn(
        backend: Arc<dyn StorageBackend>,
        initial_sinks: Vec<Arc<dyn LogSink>>,
        batch_size: usize,
        flush_interval: Duration,
        retention: Option<RetentionPolicy>,
    ) -> Self {
        let sinks = Arc::new(RwLock::new(initial_sinks));
        let (tx, rx) = mpsc::channel(DEFAULT_QUEUE_CAPACITY);

        let worker_backend = Arc::clone(&backend);
        let worker_sinks = Arc::clone(&sinks);
        let batch_size = batch_size.max(1);
        let flush_interval = flush_interval.max(Duration::from_millis(10));

        let join = tokio::spawn(run_worker_loop(
            rx,
            worker_backend,
            worker_sinks,
            batch_size,
            flush_interval,
        ));

        let prune_join = retention
            .filter(|p| p.max_age_days.is_some() || p.max_messages_per_target.is_some())
            .map(|policy| {
                let prune_backend = Arc::clone(&backend);
                tokio::spawn(async move {
                    let mut interval = tokio::time::interval(Duration::from_secs(3600));
                    // Skip immediate tick at startup; prune hourly.
                    interval.tick().await;
                    loop {
                        interval.tick().await;
                        match prune_backend.prune(&policy, now_unix_ms()).await {
                            Ok(deleted) if deleted > 0 => {
                                tracing::info!(deleted, "retention pruning removed old messages");
                            }
                            Ok(_) => {}
                            Err(e) => {
                                tracing::warn!(error = %e, "retention pruning failed");
                            }
                        }
                    }
                })
            });

        Self {
            handle: StorageWorkerHandle { backend, sinks, tx },
            join,
            prune_join,
        }
    }

    #[must_use]
    pub fn handle(&self) -> StorageWorkerHandle {
        self.handle.clone()
    }

    /// Drains pending messages, flushes all `LogSink`s, and awaits task completion.
    pub async fn shutdown(mut self) -> Result<(), DaemonError> {
        if let Some(pj) = self.prune_join.take() {
            pj.abort();
        }
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .handle
            .tx
            .send(WorkerCmd::Shutdown(reply_tx))
            .await
            .is_ok()
        {
            let _ = reply_rx.await;
        }
        let _ = self.join.await;
        Ok(())
    }
}

impl StorageWorkerHandle {
    /// Enqueues a [`NewMessage`] in strict arrival order.
    pub fn enqueue(&self, msg: NewMessage) {
        if let Err(e) = self.tx.try_send(WorkerCmd::Persist(Box::new(msg))) {
            tracing::warn!(error = %e, "storage worker queue full or closed; dropping message");
        }
    }

    /// Flushes all pending batched messages to SQLite and all active [`LogSink`]s.
    pub async fn flush(&self) -> Result<(), DaemonError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(WorkerCmd::Flush(reply_tx))
            .await
            .map_err(|_| DaemonError::Config("storage worker stopped".into()))?;
        reply_rx
            .await
            .map_err(|_| DaemonError::Config("storage worker dropped flush reply".into()))?
    }

    /// Replaces the active flat-file [`LogSink`]s (used during `SIGHUP` / `daemon.reload`).
    pub async fn reload_sinks(&self, new_sinks: Vec<Arc<dyn LogSink>>) {
        let old = {
            let mut guard = self.sinks.write().await;
            std::mem::replace(&mut *guard, new_sinks)
        };
        for sink in old {
            if let Err(e) = sink.flush().await {
                tracing::warn!(error = %e, "failed to flush previous log sink on reload");
            }
        }
    }

    pub async fn fetch_history(
        &self,
        network: &str,
        target: &str,
        cursor: HistoryCursor,
        limit: usize,
    ) -> Result<Vec<StoredMessage>, DaemonError> {
        self.backend
            .fetch_history(network, target, cursor, limit)
            .await
            .map_err(DaemonError::Storage)
    }

    pub async fn search_messages(
        &self,
        query: &str,
        filter: SearchFilter,
        limit: usize,
    ) -> Result<Vec<StoredMessage>, DaemonError> {
        self.backend
            .search_messages(query, filter, limit)
            .await
            .map_err(DaemonError::Storage)
    }

    pub async fn set_read_marker(&self, marker: ReadMarker) -> Result<(), DaemonError> {
        self.backend
            .set_read_marker(marker)
            .await
            .map_err(DaemonError::Storage)
    }

    pub async fn get_read_marker(
        &self,
        network: &str,
        target: &str,
    ) -> Result<Option<ReadMarker>, DaemonError> {
        self.backend
            .get_read_marker(network, target)
            .await
            .map_err(DaemonError::Storage)
    }

    pub async fn list_targets(
        &self,
        network: &str,
        since_ts_ms: Option<i64>,
    ) -> Result<Vec<TargetSummary>, DaemonError> {
        self.backend
            .list_targets(network, since_ts_ms)
            .await
            .map_err(DaemonError::Storage)
    }
}

async fn run_worker_loop(
    mut rx: mpsc::Receiver<WorkerCmd>,
    backend: Arc<dyn StorageBackend>,
    sinks: Arc<RwLock<Vec<Arc<dyn LogSink>>>>,
    batch_size: usize,
    flush_interval: Duration,
) {
    let mut pending: Vec<NewMessage> = Vec::with_capacity(batch_size);
    let mut ticker = tokio::time::interval(flush_interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            maybe_cmd = rx.recv() => {
                match maybe_cmd {
                    Some(WorkerCmd::Persist(msg)) => {
                        pending.push(*msg);
                        if pending.len() >= batch_size {
                            if let Err(e) = flush_batch(&mut pending, &backend, &sinks, false).await
                            {
                                tracing::error!(error = %e, "storage worker batch flush failed");
                            }
                        }
                    }
                    Some(WorkerCmd::Flush(reply)) => {
                        let res = flush_batch(&mut pending, &backend, &sinks, true).await;
                        let _ = reply.send(res);
                    }
                    Some(WorkerCmd::Shutdown(reply)) => {
                        // Drain any messages already queued before exiting.
                        while let Ok(cmd) = rx.try_recv() {
                            if let WorkerCmd::Persist(msg) = cmd {
                                pending.push(*msg);
                            }
                        }
                        let res = flush_batch(&mut pending, &backend, &sinks, true).await;
                        let _ = reply.send(res);
                        return;
                    }
                    None => {
                        let _ = flush_batch(&mut pending, &backend, &sinks, true).await;
                        return;
                    }
                }
            }
            _ = ticker.tick() => {
                if !pending.is_empty() {
                    if let Err(e) = flush_batch(&mut pending, &backend, &sinks, true).await {
                        tracing::error!(error = %e, "storage worker periodic flush failed");
                    }
                }
            }
        }
    }
}

async fn flush_batch(
    pending: &mut Vec<NewMessage>,
    backend: &Arc<dyn StorageBackend>,
    sinks: &Arc<RwLock<Vec<Arc<dyn LogSink>>>>,
    flush_sinks: bool,
) -> Result<(), DaemonError> {
    if !pending.is_empty() {
        let active_sinks = sinks.read().await.clone();
        if active_sinks.is_empty() {
            let batch = std::mem::take(pending);
            backend
                .insert_batch(batch)
                .await
                .map_err(DaemonError::Storage)?;
        } else {
            let batch = std::mem::take(pending);
            let ids = backend
                .insert_batch(batch.clone())
                .await
                .map_err(DaemonError::Storage)?;

            for (msg, id) in batch.into_iter().zip(ids.into_iter()) {
                let stored = StoredMessage {
                    id,
                    network: msg.network,
                    target: msg.target,
                    target_display: msg.target_display,
                    target_kind: msg.target_kind,
                    ts_ms: msg.ts_ms,
                    msgid: msg.msgid,
                    kind: msg.kind,
                    sender_nick: msg.sender_nick,
                    sender_mask: msg.sender_mask,
                    account: msg.account,
                    body: msg.body,
                    tags: msg.tags,
                    is_highlight: msg.is_highlight,
                };
                for sink in &active_sinks {
                    if let Err(e) = sink.write(&stored).await {
                        tracing::warn!(error = %e, "log sink write failed");
                    }
                }
            }
        }
    }

    if flush_sinks {
        let active_sinks = sinks.read().await.clone();
        for sink in active_sinks {
            sink.flush().await.map_err(DaemonError::Storage)?;
        }
    }

    Ok(())
}
