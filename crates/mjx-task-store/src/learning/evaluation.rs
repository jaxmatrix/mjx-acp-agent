//! Paired local evaluation. Results describe a snapshot, never approval to publish.
use super::{BoundTask, LearningMode, StoreError, review};
use crate::workflow::Verdict;
use mjx_skills::{Catalog, Pin};
use rusqlite::{OptionalExtension, params};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::HashSet;

#[derive(Clone, Copy, Serialize)]
pub struct Case<'a> {
    pub id: &'a str,
    pub target: bool,
}

pub struct Candidate {
    proposal: String,
    revision: i64,
    skill: String,
    base: String,
    proposed: String,
}

#[derive(Serialize)]
struct Comparison<'a> {
    case: Case<'a>,
    baseline: Verdict,
    candidate: Verdict,
}

#[derive(Serialize)]
pub struct Report<'a> {
    pub(super) proposal: &'a str,
    pub(super) revision: i64,
    pub(super) skill: &'a str,
    pub(super) base_digest: String,
    pub(super) candidate_digest: String,
    results: Vec<Comparison<'a>>,
    eligible: bool,
}

impl Report<'_> {
    pub fn review_digest(&self, suite: &str, pins: &[Pin]) -> Result<String, StoreError> {
        if suite.len() != 64
            || !suite.bytes().all(|b| b.is_ascii_hexdigit())
            || !(1..=64).contains(&pins.len())
            || !pins
                .iter()
                .any(|pin| pin.name == self.skill && pin.digest == self.base_digest)
        {
            return Err(StoreError::Conflict);
        }
        let bytes = serde_json::to_vec(&("mjx.lesson.v1", suite, pins, self))?;
        Ok(format!("{:x}", Sha256::digest(bytes)))
    }
    pub fn eligible(&self) -> bool {
        self.eligible
    }
}

impl Candidate {
    /// The trusted runner resolves each case ID to the same frozen fixture for
    /// both documents. Run outside the database worker. Every case is required.
    pub fn evaluate<'a>(
        &'a self,
        cases: &[Case<'a>],
        mut run: impl FnMut(Case<'a>, &str) -> Verdict,
    ) -> Result<Report<'a>, StoreError> {
        let mut ids = HashSet::new();
        if !(2..=64).contains(&cases.len())
            || !cases.iter().any(|c| c.target)
            || !cases.iter().any(|c| !c.target)
            || cases.iter().any(|c| {
                c.id.is_empty()
                    || c.id.len() > 128
                    || !c
                        .id
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
                    || !ids.insert(c.id)
            })
        {
            return Err(StoreError::Conflict);
        }
        let results: Vec<_> = cases
            .iter()
            .map(|&case| Comparison {
                case,
                baseline: run(case, &self.base),
                candidate: run(case, &self.proposed),
            })
            .collect();
        let eligible = results.iter().all(|result| {
            result.candidate == Verdict::Pass
                && result.baseline
                    == if result.case.target {
                        Verdict::Fail
                    } else {
                        Verdict::Pass
                    }
        });
        Ok(Report {
            proposal: &self.proposal,
            revision: self.revision,
            skill: &self.skill,
            base_digest: format!("{:x}", Sha256::digest(&self.base)),
            candidate_digest: format!("{:x}", Sha256::digest(&self.proposed)),
            results,
            eligible,
        })
    }
}

impl BoundTask {
    /// Trusted local owner path only. The caller must rerun the operator suite
    /// on freshly checked documents. No browser-provided verdict is accepted.
    pub async fn approve_lesson(
        &self,
        mode: LearningMode,
        report: &Report<'_>,
        suite: &str,
        pins: &[Pin],
        reviewed: &str,
    ) -> Result<(), StoreError> {
        if mode != LearningMode::Suggest
            || !report.eligible()
            || report.review_digest(suite, pins)? != reviewed
        {
            return Err(StoreError::Conflict);
        }
        let proposal = report.proposal.to_owned();
        let revision = report.revision;
        let digest = reviewed.to_owned();
        self.submit(move |store, key| {
            // One conditional statement closes the gap between evaluation and
            // recording a decision if a correction changed or was rejected.
            let changed = store.0.execute(
                "INSERT INTO lesson_approvals(owner,bot,project,task,proposal,review_digest)
                 SELECT owner,bot,project,task,p.id,?7 FROM lesson_proposals p
                 JOIN checkpoints USING(owner,bot,project,task,revision)
                 JOIN checkpoint_events USING(owner,bot,project,task,revision)
                 WHERE owner=?1 AND bot=?2 AND project=?3 AND task=?4 AND p.id=?5
                   AND revision=?6 AND rejected=0 AND correction=1
                 ON CONFLICT(owner,bot,project,task,proposal) DO UPDATE SET
                   review_digest=excluded.review_digest WHERE review_digest=excluded.review_digest",
                params![
                    key.owner,
                    key.bot,
                    key.project,
                    key.task,
                    proposal,
                    revision,
                    digest
                ],
            )?;
            if changed != 1 {
                return Err(StoreError::Conflict);
            }
            Ok(())
        })
        .await
    }

    /// An approval is historical evidence, not an activation capability.
    pub async fn lesson_approved(&self, id: &str, reviewed: &str) -> Result<bool, StoreError> {
        let id = id.to_owned();
        let digest = reviewed.to_owned();
        self.submit(move |store, key| {
            Ok(store.0.query_row(
                "SELECT EXISTS(SELECT 1 FROM lesson_approvals a
                 JOIN lesson_proposals p USING(owner,bot,project,task)
                 JOIN checkpoints USING(owner,bot,project,task,revision)
                 WHERE owner=?1 AND bot=?2 AND project=?3 AND task=?4 AND a.proposal=?5
                   AND p.id=a.proposal AND p.rejected=0 AND a.review_digest=?6)",
                params![key.owner, key.bot, key.project, key.task, id, digest],
                |r| r.get(0),
            )?)
        })
        .await
    }

    /// Pin and document must come from the operator's checked library. Reject
    /// a changed base, superseded correction or withdrawn proposal before use.
    pub async fn prepare_lesson(
        &self,
        mode: LearningMode,
        id: &str,
        pin: &Pin,
        base: &str,
    ) -> Result<Candidate, StoreError> {
        if mode != LearningMode::Suggest {
            return Err(StoreError::Conflict);
        }
        let mut catalog = Catalog::default();
        catalog
            .add(&pin.name, base)
            .map_err(|_| StoreError::Conflict)?;
        catalog
            .instructions(pin)
            .map_err(|_| StoreError::Conflict)?;
        let proposal = id.to_owned();
        let (revision, addition) = self
            .submit(move |store, key| {
                let tx = store.0.transaction()?;
                let (revision, selection, digest): (i64, u32, Vec<u8>) = tx
                    .query_row(
                        "SELECT revision, selection, digest FROM lesson_proposals
                 WHERE owner=?1 AND bot=?2 AND project=?3 AND task=?4 AND id=?5 AND rejected=0",
                        params![key.owner, key.bot, key.project, key.task, proposal],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )
                    .optional()?
                    .ok_or(StoreError::Conflict)?;
                let draft = review(&tx, key, revision, Some(selection as usize))?
                    .draft
                    .ok_or(StoreError::Conflict)?;
                if digest != Sha256::digest(&draft.addition)[..] {
                    return Err(StoreError::Conflict);
                }
                tx.commit()?;
                Ok((revision, draft.addition))
            })
            .await?;
        let proposed = format!("{base}\n\n{addition}\n");
        Catalog::default()
            .add(&pin.name, &proposed)
            .map_err(|_| StoreError::Conflict)?;
        Ok(Candidate {
            proposal: id.to_owned(),
            revision,
            skill: pin.name.clone(),
            base: base.to_owned(),
            proposed,
        })
    }
}
