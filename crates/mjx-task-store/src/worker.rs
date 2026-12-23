//! One bounded queue per database. SQLite work never runs on the async executor.

use std::{path::Path, sync::Arc, thread};

use tokio::sync::{mpsc, oneshot};

use crate::{Checkpoint, StoreError, TaskKey, TaskStore};

const QUEUE_DEPTH: usize = 32;

enum Command {
    Run(Box<dyn FnOnce(&mut TaskStore) + Send>),
    Shutdown,
}

/// Keep this owner at the trusted server boundary. Give callers only a bound task.
pub struct TaskWorker {
    queue: mpsc::Sender<Command>,
    stopped: oneshot::Receiver<()>,
}

impl TaskWorker {
    pub async fn open(path: &Path) -> Result<Self, StoreError> {
        let path = path.to_owned();
        let (queue, mut jobs) = mpsc::channel(QUEUE_DEPTH);
        let (init, ready) = oneshot::channel();
        let (done, stopped) = oneshot::channel();
        thread::Builder::new()
            .name("mjx-task-store".into())
            .spawn(move || {
                let mut store = match TaskStore::open(&path) {
                    Ok(store) => store,
                    Err(error) => {
                        let _ = init.send(Err(error));
                        return;
                    }
                };
                if init.send(Ok(())).is_err() {
                    return;
                }
                while let Some(command) = jobs.blocking_recv() {
                    match command {
                        Command::Run(job) => job(&mut store),
                        Command::Shutdown => jobs.close(),
                    }
                }
                drop(store);
                let _ = done.send(());
            })
            .map_err(StoreError::Start)?;
        ready.await.map_err(|_| StoreError::Stopped)??;
        Ok(Self { queue, stopped })
    }

    /// Resolve the scope from trusted local configuration before binding.
    pub fn bind(&self, key: TaskKey<'_>) -> BoundTask {
        BoundTask {
            queue: self.queue.clone(),
            scope: Arc::new([key.owner, key.bot, key.project, key.task].map(str::to_owned)),
        }
    }

    /// Drain accepted work and wait for SQLite to close, even with handles alive.
    pub async fn shutdown(self) -> Result<(), StoreError> {
        self.queue
            .send(Command::Shutdown)
            .await
            .map_err(|_| StoreError::Stopped)?;
        self.stopped.await.map_err(|_| StoreError::Stopped)
    }
}

#[derive(Clone)]
pub struct BoundTask {
    queue: mpsc::Sender<Command>,
    scope: Arc<[String; 4]>,
}

impl BoundTask {
    /// Never store search text, provider responses, or session identifiers.
    pub async fn record_recall_failure(&self, timed_out: bool) -> Result<(), StoreError> {
        self.submit(move |store, key| {
            let tx = store
                .0
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            crate::retirement::ensure_live(&tx, key)?;
            tx.execute(
                "INSERT INTO recall_counts (owner,bot,project,task,failures,timeouts)
                 VALUES (?1,?2,?3,?4,1,?5) ON CONFLICT(owner,bot,project,task)
                 DO UPDATE SET failures=failures+1, timeouts=timeouts+excluded.timeouts",
                rusqlite::params![key.owner, key.bot, key.project, key.task, timed_out],
            )?;
            tx.commit()?;
            Ok(())
        })
        .await
    }

    /// Provider failures and the subset that timed out, since schema 7.
    pub async fn recall_counts(&self) -> Result<(i64, i64), StoreError> {
        self.submit(|store, key| {
            Ok(store.0.query_row(
                "SELECT coalesce(sum(failures),0), coalesce(sum(timeouts),0) FROM recall_counts
                 WHERE owner=?1 AND bot=?2 AND project=?3 AND task=?4",
                [key.owner, key.bot, key.project, key.task],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?)
        })
        .await
    }
    /// Preserve only the recipient's scope, never an imported instance ID.
    pub(crate) fn fresh_bot(&self) -> Self {
        let [owner, _, project, task] = self.scope.as_ref();
        Self {
            queue: self.queue.clone(),
            scope: Arc::new([
                owner.clone(),
                uuid::Uuid::new_v4().to_string(),
                project.clone(),
                task.clone(),
            ]),
        }
    }

    pub(crate) async fn submit<T: Send + 'static>(
        &self,
        operation: impl FnOnce(&mut TaskStore, TaskKey<'_>) -> Result<T, StoreError> + Send + 'static,
    ) -> Result<T, StoreError> {
        let (reply, result) = oneshot::channel();
        let scope = self.scope.clone();
        let job = Command::Run(Box::new(move |store| {
            let [owner, bot, project, task] = scope.as_ref();
            let key = TaskKey {
                owner,
                bot,
                project,
                task,
            };
            // Losing the caller after enqueue must not cancel a committed write.
            let _ = reply.send(operation(store, key));
        }));
        self.queue
            .send(job)
            .await
            .map_err(|_| StoreError::Stopped)?;
        result.await.map_err(|_| StoreError::Stopped)?
    }

    pub async fn load(&self) -> Result<Option<(i64, Checkpoint)>, StoreError> {
        self.submit(|store, key| store.load(key)).await
    }

    /// Retry an uncertain result with the same event id and payload.
    pub async fn record(
        &self,
        event: &str,
        turn: &str,
        expected: i64,
        state: Checkpoint,
    ) -> Result<i64, StoreError> {
        self.record_edit(event, turn, expected, state, false).await
    }

    pub async fn record_edit(
        &self,
        event: &str,
        turn: &str,
        expected: i64,
        state: Checkpoint,
        correction: bool,
    ) -> Result<i64, StoreError> {
        let event = event.to_owned();
        let turn = turn.to_owned();
        self.submit(move |store, key| {
            store.record_edit(key, &event, &turn, expected, &state, correction)
        })
        .await
    }
}
