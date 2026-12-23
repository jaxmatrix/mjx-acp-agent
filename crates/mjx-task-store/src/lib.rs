//! Local task state. A harness connection is not a durable task identity.

mod bots;
mod handoffs;
pub mod learning;
pub mod package;
mod retirement;
mod revocation;
mod worker;
pub mod workflow;
pub use bots::{BotDefinition, BotRevision, PromptMode, SkillLock};
pub use handoffs::{Handoff, Outcome, Receipt};
pub use worker::{BoundTask, TaskWorker};

use std::path::Path;

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};

/// The caller must resolve these identifiers from authorised local state.
#[derive(Clone, Copy)]
pub struct TaskKey<'a> {
    pub owner: &'a str,
    pub bot: &'a str,
    pub project: &'a str,
    pub task: &'a str,
}

#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Checkpoint {
    pub objective: String,
    pub constraints: Vec<String>,
    pub next_step: String,
    pub outstanding_checks: Vec<String>,
    pub unresolved_effects: Vec<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("could not start task storage worker: {0}")]
    Start(#[source] std::io::Error),
    #[error("task storage worker stopped")]
    Stopped,
    #[error(transparent)]
    Database(#[from] rusqlite::Error),
    #[error(transparent)]
    Encoding(#[from] serde_json::Error),
    #[error("unsupported task database version {0}")]
    Version(i64),
    #[error("task revision changed; reload before saving")]
    Conflict,
    #[error("event id was already used for a different checkpoint operation")]
    EventMismatch,
    #[error("invalid bot name or instructions for the selected prompt mode")]
    InvalidBot,
    #[error("invalid handoff metadata or outcome")]
    InvalidHandoff,
}

/// Synchronous handle for a dedicated local database, owned by one worker.
pub struct TaskStore(Connection);

impl TaskStore {
    pub fn open(path: &Path) -> Result<Self, StoreError> {
        let supported_version = |db: &Connection| -> Result<i64, StoreError> {
            let version = db.query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0))?;
            if !(0..=12).contains(&version) {
                return Err(StoreError::Version(version));
            }
            Ok(version)
        };
        let mut db = Connection::open(path)?;
        // WAL is a persistent change. Reject incompatible files before setting it,
        // then recheck under the write lock in case another process migrated first.
        supported_version(&db)?;
        db.pragma_update(None, "journal_mode", "WAL")?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let version = supported_version(&tx)?;
        if version == 0 {
            tx.execute_batch(
                "CREATE TABLE checkpoints (
                    owner TEXT NOT NULL, bot TEXT NOT NULL,
                    project TEXT NOT NULL, task TEXT NOT NULL,
                    revision INTEGER NOT NULL CHECK (revision > 0),
                    body TEXT NOT NULL,
                    PRIMARY KEY (owner, bot, project, task)
                ) STRICT;
                PRAGMA user_version = 1;",
            )?;
        }
        if version < 2 {
            tx.execute_batch(
                "CREATE TABLE checkpoint_events (
                    owner TEXT NOT NULL, bot TEXT NOT NULL,
                    project TEXT NOT NULL, task TEXT NOT NULL,
                    event TEXT NOT NULL CHECK(length(trim(event)) > 0),
                    turn TEXT NOT NULL CHECK(length(trim(turn)) > 0),
                    revision INTEGER NOT NULL CHECK(revision > 0),
                    digest BLOB NOT NULL,
                    recorded_at INTEGER NOT NULL DEFAULT (unixepoch()),
                    PRIMARY KEY (owner, bot, project, task, event),
                    UNIQUE (owner, bot, project, task, revision)
                ) STRICT;
                PRAGMA user_version = 2;",
            )?;
        }
        if version < 3 {
            tx.execute_batch(bots::MIGRATION)?;
        }
        if version < 4 {
            tx.execute_batch(handoffs::MIGRATION)?;
        }
        if version < 5 {
            tx.execute_batch(revocation::MIGRATION)?;
        }
        if version < 6 {
            tx.execute_batch(workflow::MIGRATION)?;
        }
        if version < 7 {
            tx.execute_batch(
                "CREATE TABLE recall_counts (
                owner TEXT NOT NULL, bot TEXT NOT NULL, project TEXT NOT NULL, task TEXT NOT NULL,
                failures INTEGER NOT NULL CHECK(failures >= 0),
                timeouts INTEGER NOT NULL CHECK(timeouts BETWEEN 0 AND failures),
                PRIMARY KEY(owner,bot,project,task)
            ) STRICT; PRAGMA user_version=7;",
            )?;
        }
        if version < 8 {
            tx.execute_batch("ALTER TABLE checkpoint_events ADD COLUMN correction INTEGER NOT NULL DEFAULT 0 CHECK(correction IN (0,1)); PRAGMA user_version=8;")?;
        }
        if version < 9 {
            tx.execute_batch(learning::MIGRATION)?;
        }
        if version < 10 {
            tx.execute_batch(
                "CREATE TABLE lesson_approvals (
                owner TEXT NOT NULL, bot TEXT NOT NULL, project TEXT NOT NULL, task TEXT NOT NULL,
                proposal TEXT NOT NULL, review_digest TEXT NOT NULL CHECK(length(review_digest)=64),
                approved_at INTEGER NOT NULL DEFAULT (unixepoch()),
                PRIMARY KEY(owner,bot,project,task,proposal)
            ) STRICT; PRAGMA user_version=10;",
            )?;
        }
        if version < 11 {
            tx.execute_batch(learning::ACTIVATION)?;
        }
        if version < 12 {
            tx.execute_batch(retirement::MIGRATION)?;
        }
        tx.commit()?;
        Ok(Self(db))
    }

    pub fn load(&self, key: TaskKey<'_>) -> Result<Option<(i64, Checkpoint)>, StoreError> {
        let row = self
            .0
            .query_row(
                "SELECT revision, body FROM checkpoints
                 WHERE owner=?1 AND bot=?2 AND project=?3 AND task=?4",
                [key.owner, key.bot, key.project, key.task],
                |row| Ok((row.get(0)?, row.get::<_, String>(1)?)),
            )
            .optional()?;
        row.map(|(revision, body)| Ok((revision, serde_json::from_str(&body)?)))
            .transpose()
    }

    /// Record a checkpoint once per scoped event. A retry returns the original
    /// receipt revision, which can be older than the current checkpoint.
    pub fn record(
        &mut self,
        key: TaskKey<'_>,
        event: &str,
        turn: &str,
        expected: i64,
        state: &Checkpoint,
    ) -> Result<i64, StoreError> {
        self.record_edit(key, event, turn, expected, state, false)
    }

    fn record_edit(
        &mut self,
        key: TaskKey<'_>,
        event: &str,
        turn: &str,
        expected: i64,
        state: &Checkpoint,
        correction: bool,
    ) -> Result<i64, StoreError> {
        use sha2::{Digest, Sha256};
        if correction && expected <= 0 {
            return Err(StoreError::Conflict);
        }
        let body = serde_json::to_string(state)?;
        let digest = Sha256::digest(body.as_bytes());
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        retirement::ensure_live(&tx, key)?;
        let existing = tx
            .query_row(
                "SELECT revision, turn=?6 AND digest=?7 AND correction=?8 FROM checkpoint_events
                 WHERE owner=?1 AND bot=?2 AND project=?3 AND task=?4 AND event=?5",
                params![
                    key.owner,
                    key.bot,
                    key.project,
                    key.task,
                    event,
                    turn,
                    &digest[..],
                    correction
                ],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, bool>(1)?)),
            )
            .optional()?;
        if let Some((revision, matches)) = existing {
            if !matches || revision - 1 != expected {
                return Err(StoreError::EventMismatch);
            }
            return Ok(revision);
        }
        let sql = if expected == 0 {
            "INSERT INTO checkpoints (owner, bot, project, task, body, revision)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6 + 1)
             ON CONFLICT DO NOTHING RETURNING revision"
        } else {
            "UPDATE checkpoints SET body=?5, revision=revision+1
             WHERE owner=?1 AND bot=?2 AND project=?3 AND task=?4 AND revision=?6
             RETURNING revision"
        };
        let revision = tx
            .query_row(
                sql,
                params![key.owner, key.bot, key.project, key.task, body, expected],
                |row| row.get(0),
            )
            .optional()?
            .ok_or(StoreError::Conflict)?;
        tx.execute(
            "INSERT INTO checkpoint_events
             (owner, bot, project, task, event, turn, revision, digest, correction)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                key.owner,
                key.bot,
                key.project,
                key.task,
                event,
                turn,
                revision,
                &digest[..],
                correction
            ],
        )?;
        tx.commit()?;
        Ok(revision)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: TaskKey<'static> = TaskKey {
        owner: "alice",
        bot: "reviewer",
        project: "reports",
        task: "audit",
    };

    #[test]
    fn replay_returns_the_original_revision_without_restoring_old_state() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tasks.sqlite");
        let mut store = TaskStore::open(&path).unwrap();
        let initial = Checkpoint::default();
        let corrected = Checkpoint {
            constraints: vec!["Only the approved copy".into()],
            ..Default::default()
        };
        assert_eq!(store.record(KEY, "e1", "t1", 0, &initial).unwrap(), 1);
        assert_eq!(store.record(KEY, "e2", "t2", 1, &corrected).unwrap(), 2);
        drop(store);
        let mut store = TaskStore::open(&path).unwrap();
        assert_eq!(store.record(KEY, "e1", "t1", 0, &initial).unwrap(), 1);
        for (turn, base, state) in [
            ("t2", 0, &initial),
            ("t1", 1, &initial),
            ("t1", 0, &corrected),
        ] {
            assert!(matches!(
                store.record(KEY, "e1", turn, base, state),
                Err(StoreError::EventMismatch)
            ));
        }
        let other = TaskKey {
            owner: "bob",
            ..KEY
        };
        assert_eq!(store.record(other, "e1", "t1", 0, &initial).unwrap(), 1);
        assert_eq!(store.load(KEY).unwrap(), Some((2, corrected)));
    }

    #[test]
    fn a_failed_receipt_rolls_back_the_checkpoint() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = TaskStore::open(&dir.path().join("tasks.sqlite")).unwrap();
        store
            .0
            .execute_batch(
                "CREATE TEMP TRIGGER fail_receipt BEFORE INSERT ON checkpoint_events
             BEGIN SELECT RAISE(ABORT, 'forced failure'); END;",
            )
            .unwrap();
        let state = Checkpoint::default();
        assert!(store.record(KEY, "e1", "t1", 0, &state).is_err());
        assert_eq!(store.load(KEY).unwrap(), None);
        store.0.execute_batch("DROP TRIGGER fail_receipt").unwrap();
        assert_eq!(store.record(KEY, "e1", "t1", 0, &state).unwrap(), 1);
    }

    #[test]
    fn stale_writes_cannot_replace_a_newer_checkpoint() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tasks.sqlite");
        let mut first = TaskStore::open(&path).unwrap();
        let mut second = TaskStore::open(&path).unwrap();
        let old = Checkpoint::default();
        let new = Checkpoint {
            next_step: "Review".into(),
            ..Default::default()
        };
        assert!(matches!(
            first.record(KEY, "early", "t1", 1, &old),
            Err(StoreError::Conflict)
        ));
        assert_eq!(first.record(KEY, "create", "t1", 0, &old).unwrap(), 1);
        assert_eq!(second.record(KEY, "update", "t2", 1, &new).unwrap(), 2);
        for stale in [0, 1] {
            assert!(matches!(
                first.record(KEY, "late", "t3", stale, &old),
                Err(StoreError::Conflict)
            ));
        }
        assert_eq!(first.load(KEY).unwrap(), Some((2, new)));
    }

    #[test]
    fn migration_keeps_existing_pins_without_inventing_receipts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tasks.sqlite");
        let mut store = TaskStore::open(&path).unwrap();
        let state = Checkpoint {
            constraints: vec!["Read only".into()],
            ..Default::default()
        };
        store.record(KEY, "original", "t1", 0, &state).unwrap();
        store
            .0
            .execute_batch(
                "DROP TABLE retired_tasks; DROP TABLE lesson_versions; DROP TABLE lesson_approvals; DROP TABLE lesson_proposals; DROP TABLE recall_counts; DROP TABLE workflow_events; DROP TABLE recall_exclusions; DROP TABLE handoffs; DROP TABLE bot_revisions; DROP TABLE checkpoint_events; PRAGMA user_version = 1;",
            )
            .unwrap();
        drop(store);
        let mut migrated = TaskStore::open(&path).unwrap();
        assert_eq!(migrated.load(KEY).unwrap().unwrap().1, state);
        assert_eq!(
            migrated.record(KEY, "original", "t2", 1, &state).unwrap(),
            2
        );
    }

    #[test]
    fn full_database_preserves_previous_revision_and_allows_one_retry() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tasks.sqlite");
        let mut store = TaskStore::open(&path).unwrap();
        let original = Checkpoint {
            constraints: vec!["Read only".into()],
            ..Default::default()
        };
        store.record(KEY, "first", "t1", 0, &original).unwrap();
        // Limit only the disposable SQLite file, not the host filesystem.
        let pages: i64 = store
            .0
            .query_row("PRAGMA page_count", [], |r| r.get(0))
            .unwrap();
        store
            .0
            .pragma_update(None, "max_page_count", pages)
            .unwrap();
        let changed = Checkpoint {
            objective: "x".repeat(48 * 1024),
            ..Default::default()
        };
        let error = store.record(KEY, "next", "t2", 1, &changed).unwrap_err();
        assert!(
            matches!(error, StoreError::Database(ref e) if e.sqlite_error_code() == Some(rusqlite::ErrorCode::DiskFull))
        );
        drop(store);
        let mut reopened = TaskStore::open(&path).unwrap();
        assert_eq!(reopened.load(KEY).unwrap(), Some((1, original)));
        for _ in 0..2 {
            assert_eq!(reopened.record(KEY, "next", "t2", 1, &changed).unwrap(), 2);
        }
        assert_eq!(reopened.load(KEY).unwrap(), Some((2, changed)));
    }

    #[test]
    fn failed_upgrade_is_atomic_and_a_separate_snapshot_can_be_restored() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tasks.sqlite");
        let backup = dir.path().join("before.sqlite");
        let restored = dir.path().join("restored.sqlite");
        let state = Checkpoint {
            next_step: "Verify source".into(),
            ..Default::default()
        };
        let mut store = TaskStore::open(&path).unwrap();
        store.record(KEY, "initial", "t1", 0, &state).unwrap();
        // Model the v3 profile before handoff receipts and local exclusions existed.
        store
            .0
            .execute_batch(
                "DROP TABLE retired_tasks; DROP TABLE lesson_versions; DROP TABLE lesson_approvals; DROP TABLE lesson_proposals; DROP TABLE recall_counts; DROP TABLE workflow_events; DROP TABLE recall_exclusions; DROP TABLE handoffs; ALTER TABLE checkpoint_events DROP COLUMN correction; PRAGMA user_version=3;",
            )
            .unwrap();
        store
            .0
            .execute("VACUUM INTO ?1", [backup.to_str().unwrap()])
            .unwrap();
        // Make the second migration fail after the first has run.
        store
            .0
            .execute_batch("CREATE TABLE recall_exclusions (sentinel TEXT);")
            .unwrap();
        drop(store);
        assert!(matches!(
            TaskStore::open(&path),
            Err(StoreError::Database(_))
        ));
        let original = Connection::open(&path).unwrap();
        let version = |db: &Connection| {
            db.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
                .unwrap()
        };
        assert_eq!(version(&original), 3);
        assert!(
            !original
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='handoffs')",
                    [],
                    |r| r.get::<_, bool>(0)
                )
                .unwrap()
        );
        std::fs::copy(&backup, &restored).unwrap();
        let mut recovered = TaskStore::open(&restored).unwrap();
        assert_eq!(recovered.load(KEY).unwrap().unwrap().1, state);
        assert_eq!(
            recovered.record(KEY, "initial", "t1", 0, &state).unwrap(),
            1
        );
        assert_eq!(
            recovered
                .0
                .query_row("PRAGMA integrity_check", [], |r| r.get::<_, String>(0))
                .unwrap(),
            "ok"
        );
        assert_eq!(version(&Connection::open(backup).unwrap()), 3);
        assert_eq!(version(&original), 3);
    }

    #[test]
    fn refuses_an_unknown_schema() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tasks.sqlite");
        Connection::open(&path)
            .unwrap()
            .pragma_update(None, "user_version", 999)
            .unwrap();
        assert!(matches!(
            TaskStore::open(&path),
            Err(StoreError::Version(999))
        ));
        let db = Connection::open(&path).unwrap();
        assert_eq!(
            db.query_row("PRAGMA journal_mode", [], |row| row.get::<_, String>(0))
                .unwrap(),
            "delete",
            "refusing a future schema must not change its journal mode"
        );
    }

    #[test]
    fn pinned_constraints_survive_reopening_only_in_the_original_scope() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tasks.sqlite");
        let state = Checkpoint {
            objective: "Review the approved copy".into(),
            constraints: vec!["Never modify the original".into()],
            next_step: "Verify totals".into(),
            ..Default::default()
        };
        let mut store = TaskStore::open(&path).unwrap();
        assert_eq!(store.record(KEY, "create", "t1", 0, &state).unwrap(), 1);
        drop(store);
        let store = TaskStore::open(&path).unwrap();
        assert_eq!(store.load(KEY).unwrap(), Some((1, state)));
        for other in [
            TaskKey {
                owner: "bob",
                ..KEY
            },
            TaskKey {
                bot: "writer",
                ..KEY
            },
            TaskKey {
                project: "other",
                ..KEY
            },
            TaskKey {
                task: "other",
                ..KEY
            },
        ] {
            assert_eq!(store.load(other).unwrap(), None);
        }
    }
}
