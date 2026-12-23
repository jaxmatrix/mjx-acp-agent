//! Project-local recall exclusions. Never store source text or raw URIs here.
use crate::{BoundTask, StoreError};
use rusqlite::params;
use sha2::{Digest, Sha256};

pub(crate) const MIGRATION: &str = "CREATE TABLE recall_exclusions (
    owner TEXT NOT NULL, project TEXT NOT NULL, digest BLOB NOT NULL,
    subtree INTEGER NOT NULL CHECK(subtree IN (0,1)),
    PRIMARY KEY (owner, project, digest)
) STRICT;
PRAGMA user_version = 5;";

// The provider adapter validates canonical URIs before calling either operation.
fn lineage(uri: &str) -> impl Iterator<Item = (&str, bool)> {
    let uri = uri
        .strip_suffix("/.overview.md")
        .or_else(|| uri.strip_suffix("/.abstract.md"))
        .unwrap_or(uri);
    uri.match_indices('/')
        .filter(|(i, _)| *i > "viking://".len())
        .map(|(i, _)| (&uri[..i], false))
        .chain(std::iter::once((uri, true)))
}

impl BoundTask {
    /// Exclude the source and descendants. Also suppress ancestor summaries
    /// without suppressing unrelated siblings under those ancestors.
    pub async fn forget_source(&self, uri: &str) -> Result<(), StoreError> {
        let uri = uri.to_owned();
        self.submit(move |store, key| {
            let tx = store.0.transaction()?;
            for (path, exact) in lineage(&uri) {
                let digest = Sha256::digest(path.as_bytes());
                tx.execute("INSERT INTO recall_exclusions(owner,project,digest,subtree) VALUES (?1,?2,?3,?4)
                    ON CONFLICT(owner,project,digest) DO UPDATE SET subtree=max(subtree,excluded.subtree)",
                    params![key.owner,key.project,&digest[..],exact])?;
            }
            tx.commit()?;
            Ok(())
        }).await
    }

    pub async fn visible_sources(&self, uris: Vec<String>) -> Result<Vec<String>, StoreError> {
        self.submit(move |store, key| {
            let mut check = store.0.prepare(
                "SELECT 1 FROM recall_exclusions
                WHERE owner=?1 AND project=?2 AND digest=?3 AND (subtree=1 OR ?4)",
            )?;
            let mut visible = Vec::new();
            'source: for uri in uris {
                for (path, exact) in lineage(&uri) {
                    let digest = Sha256::digest(path.as_bytes());
                    if check.exists(params![key.owner, key.project, &digest[..], exact])? {
                        continue 'source;
                    }
                }
                visible.push(uri);
            }
            Ok(visible)
        })
        .await
    }
}
