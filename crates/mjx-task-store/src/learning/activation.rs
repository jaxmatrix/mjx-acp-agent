//! Task-local overlays. Never rewrite the shared skill directory or a bot pin.
use super::{BoundTask, LearningMode, StoreError, evaluation::Report, review};
use crate::TaskKey;
use mjx_skills::Pin;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use sha2::{Digest, Sha256};

pub(crate) const ACTIVATION: &str = "CREATE TABLE lesson_versions (
    owner TEXT NOT NULL, bot TEXT NOT NULL, project TEXT NOT NULL, task TEXT NOT NULL,
    skill TEXT NOT NULL, version INTEGER NOT NULL CHECK(version>0),
    proposal TEXT NOT NULL, pins TEXT NOT NULL, base TEXT NOT NULL,
    digest TEXT NOT NULL, addition TEXT, recorded_at INTEGER NOT NULL DEFAULT (unixepoch()),
    PRIMARY KEY(owner,bot,project,task,skill,version)
) STRICT; PRAGMA user_version=11;";

#[derive(Debug, PartialEq, Eq)]
pub struct LessonRevision {
    pub version: i64,
    pub digest: String,
    pub addition: Option<String>,
    pub pins: Vec<Pin>,
}

fn head(db: &Connection, key: TaskKey<'_>, skill: &str) -> Result<(i64, bool), StoreError> {
    Ok(db.query_row("SELECT version, addition IS NOT NULL FROM lesson_versions
        WHERE owner=?1 AND bot=?2 AND project=?3 AND task=?4 AND skill=?5 ORDER BY version DESC LIMIT 1",
        params![key.owner,key.bot,key.project,key.task,skill], |r| Ok((r.get(0)?,r.get(1)?))).optional()?.unwrap_or((0,false)))
}

impl BoundTask {
    /// Only the local operator may request this after fresh evaluation. An
    /// active overlay must first be rolled back, never silently replaced.
    pub async fn activate_lesson(
        &self,
        mode: LearningMode,
        report: &Report<'_>,
        suite: &str,
        pins: &[Pin],
        reviewed: &str,
        expected: i64,
    ) -> Result<i64, StoreError> {
        if mode != LearningMode::Suggest
            || !report.eligible()
            || report.review_digest(suite, pins)? != reviewed
        {
            return Err(StoreError::Conflict);
        }
        let version = expected.checked_add(1).ok_or(StoreError::Conflict)?;
        let skill = report.skill.to_owned();
        let proposal = report.proposal.to_owned();
        let revision = report.revision;
        let base = report.base_digest.clone();
        let digest = report.candidate_digest.clone();
        let reviewed = reviewed.to_owned();
        let lock = serde_json::to_string(pins)?;
        self.submit(move |store,key| {
            let tx = store.0.transaction_with_behavior(TransactionBehavior::Immediate)?;
            if head(&tx,key,&skill)? != (expected,false) { return Err(StoreError::Conflict); }
            let (selection, fingerprint):(u32,Vec<u8>) = tx.query_row(
                "SELECT p.selection,p.digest FROM lesson_proposals p JOIN lesson_approvals a
                 USING(owner,bot,project,task) WHERE owner=?1 AND bot=?2 AND project=?3 AND task=?4
                 AND p.id=?5 AND a.proposal=p.id AND p.revision=?6 AND a.review_digest=?7 AND p.rejected=0",
                params![key.owner,key.bot,key.project,key.task,proposal,revision,reviewed],
                |r| Ok((r.get(0)?,r.get(1)?))).optional()?.ok_or(StoreError::Conflict)?;
            let draft = review(&tx,key,revision,Some(selection as usize))?.draft.ok_or(StoreError::Conflict)?;
            if fingerprint != Sha256::digest(&draft.addition)[..] { return Err(StoreError::Conflict); }
            tx.execute("INSERT INTO lesson_versions(owner,bot,project,task,skill,version,proposal,pins,base,digest,addition)
                        VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)",
                params![key.owner,key.bot,key.project,key.task,skill,version,proposal,lock,base,digest,draft.addition])?;
            tx.commit()?;
            Ok(version)
        }).await
    }

    pub async fn rollback_lesson(&self, skill: &str, expected: i64) -> Result<i64, StoreError> {
        let skill = skill.to_owned();
        let version = expected.checked_add(1).ok_or(StoreError::Conflict)?;
        self.submit(move |store,key| {
            let tx = store.0.transaction_with_behavior(TransactionBehavior::Immediate)?;
            if head(&tx,key,&skill)? != (expected,true) {return Err(StoreError::Conflict);}
            tx.execute("INSERT INTO lesson_versions(owner,bot,project,task,skill,version,proposal,pins,base,digest,addition)
                SELECT owner,bot,project,task,skill,?7,proposal,pins,base,base,NULL FROM lesson_versions
                WHERE owner=?1 AND bot=?2 AND project=?3 AND task=?4 AND skill=?5 AND version=?6",
                params![key.owner,key.bot,key.project,key.task,skill,expected,version])?;
            tx.commit()?;
            Ok(version)
        }).await
    }

    /// Recheck after disk I/O. A rolled-back version can still serve a pinned
    /// session; a rejected or withdrawn proposal cannot serve any new reads.
    pub async fn lesson_is_current(&self, skill: &str, version: i64) -> Result<bool, StoreError> {
        let skill = skill.to_owned();
        self.submit(move |store, key| {
            store
                .0
                .query_row(
                    "SELECT v.version=(SELECT max(version) FROM lesson_versions
                   WHERE owner=?1 AND bot=?2 AND project=?3 AND task=?4 AND skill=?5)
                 FROM lesson_versions v WHERE v.owner=?1 AND v.bot=?2 AND v.project=?3
                   AND v.task=?4 AND v.skill=?5 AND v.version=?6
                   AND (v.addition IS NULL OR EXISTS (
                       SELECT 1 FROM lesson_proposals p JOIN lesson_approvals a
                       USING(owner,bot,project,task) WHERE p.owner=?1 AND p.bot=?2
                       AND p.project=?3 AND p.task=?4 AND p.id=v.proposal
                       AND p.rejected=0 AND a.proposal=p.id))",
                    params![key.owner, key.bot, key.project, key.task, skill, version],
                    |row| row.get(0),
                )
                .optional()?
                .ok_or(StoreError::Conflict)
        })
        .await
    }

    /// Historical read only. Callers must revalidate the graph before use.
    pub async fn lesson_revision(
        &self,
        skill: &str,
        version: Option<i64>,
    ) -> Result<Option<LessonRevision>, StoreError> {
        let skill = skill.to_owned();
        self.submit(move |store,key| {
            let row = store.0.query_row("SELECT version,digest,addition,pins FROM lesson_versions
                WHERE owner=?1 AND bot=?2 AND project=?3 AND task=?4 AND skill=?5 AND (?6 IS NULL OR version=?6)
                ORDER BY version DESC LIMIT 1",params![key.owner,key.bot,key.project,key.task,skill,version],
                |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get::<_,String>(3)?))).optional()?;
            row.map(|(version,digest,addition,pins)| Ok(LessonRevision {version,digest,addition,pins:serde_json::from_str(&pins)?})).transpose()
        }).await
    }
}
