//! Declarative skill discovery and dependency locks. Never executes package code.
mod directory;

const MAX_DOCUMENT: usize = 256 * 1024;
use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Debug, thiserror::Error)]
pub enum SkillError {
    #[error("could not read skill directory: {0}")]
    Io(#[from] std::io::Error),
    #[error("unsafe skill path or file type")]
    UnsafePath,
    #[error("skill catalog size limit exceeded")]
    Limit,
    #[error("skill dependency graph differs from approved lock")]
    LockMismatch,
    #[error("invalid SKILL.md for {0}")]
    Invalid(String),
    #[error("duplicate skill: {0}")]
    Duplicate(String),
    #[error("required skill missing: {0}")]
    Missing(String),
    #[error("dependency cycle at {0}")]
    Cycle(String),
    #[error("skill differs from the pinned revision: {0}")]
    Changed(String),
    #[error("skill dependency depth exceeds 64")]
    Depth,
}

#[derive(Deserialize)]
struct Header {
    name: String,
    description: String,
    #[serde(default)]
    metadata: BTreeMap<String, String>,
}

#[derive(Serialize)]
pub struct Summary {
    pub name: String,
    pub description: String,
    pub version: Option<String>,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Pin {
    pub name: String,
    pub version: Option<String>,
    pub digest: String,
    /// None for an explicit selection, otherwise the first requiring skill.
    pub required_by: Option<String>,
}

struct Skill {
    summary: Summary,
    requires: BTreeSet<String>,
    digest: String,
    body: String,
}

#[derive(Default)]
pub struct Catalog(BTreeMap<String, Skill>);

fn valid_name(value: &str) -> bool {
    (1..=64).contains(&value.chars().count())
        && value.split('-').all(|part| {
            !part.is_empty() && part.chars().all(|c| c.is_lowercase() || c.is_ascii_digit())
        })
}

impl Catalog {
    /// `directory` is the package basename, not a filesystem path. Digest the
    /// exact bytes, including metadata, so edited dependencies invalidate pins.
    pub fn add(&mut self, directory: &str, document: &str) -> Result<(), SkillError> {
        let invalid = || SkillError::Invalid(directory.into());
        if !valid_name(directory) || document.len() > MAX_DOCUMENT {
            return Err(invalid());
        }
        if self.0.contains_key(directory) {
            return Err(SkillError::Duplicate(directory.into()));
        }
        let normalized = document.replace("\r\n", "\n");
        let (yaml, body) = normalized
            .strip_prefix("---\n")
            .and_then(|s| s.split_once("\n---\n"))
            .ok_or_else(invalid)?;
        if yaml.len() > 16 * 1024 || body.trim().is_empty() {
            return Err(invalid());
        }
        let Header {
            name,
            description,
            mut metadata,
        } = serde_yaml_ng::from_str(yaml).map_err(|_| invalid())?;
        if name != directory || description.trim().is_empty() || description.chars().count() > 1024
        {
            return Err(invalid());
        }
        let version = metadata.remove("version");
        if version
            .as_ref()
            .is_some_and(|v| v.trim().is_empty() || v.len() > 128)
        {
            return Err(invalid());
        }
        let mut requires = BTreeSet::new();
        if let Some(list) = metadata.get("mjx-requires").filter(|s| !s.is_empty()) {
            for dependency in list.split(',').map(str::trim) {
                if !valid_name(dependency) {
                    return Err(invalid());
                }
                requires.insert(dependency.to_owned());
            }
        }
        self.0.insert(
            directory.into(),
            Skill {
                summary: Summary {
                    name,
                    description,
                    version,
                },
                requires,
                digest: hex::encode(Sha256::digest(document.as_bytes())),
                body: body.to_owned(),
            },
        );
        Ok(())
    }

    pub fn index(&self) -> Vec<&Summary> {
        self.0.values().map(|s| &s.summary).collect()
    }

    /// Resolve in stable dependency-first order. A failed traversal returns no partial lock.
    pub fn resolve(&self, requested: &[&str]) -> Result<Vec<Pin>, SkillError> {
        let roots: BTreeSet<_> = requested.iter().copied().collect();
        let mut pins = Vec::new();
        let mut done = BTreeSet::new();
        let mut path = Vec::new();
        for name in &roots {
            self.visit(name, &roots, &mut path, &mut done, &mut pins)?;
        }
        Ok(pins)
    }

    fn visit<'a>(
        &'a self,
        name: &'a str,
        roots: &BTreeSet<&str>,
        path: &mut Vec<&'a str>,
        done: &mut BTreeSet<&'a str>,
        pins: &mut Vec<Pin>,
    ) -> Result<(), SkillError> {
        if done.contains(name) {
            return Ok(());
        }
        if path.contains(&name) {
            return Err(SkillError::Cycle(name.into()));
        }
        if path.len() >= 64 {
            return Err(SkillError::Depth);
        }
        let skill = self
            .0
            .get(name)
            .ok_or_else(|| SkillError::Missing(name.into()))?;
        path.push(name);
        for dependency in &skill.requires {
            self.visit(dependency, roots, path, done, pins)?;
        }
        path.pop();
        done.insert(name);
        pins.push(Pin {
            name: name.into(),
            version: skill.summary.version.clone(),
            digest: skill.digest.clone(),
            required_by: path
                .last()
                .filter(|_| !roots.contains(name))
                .map(|p| (*p).to_owned()),
        });
        Ok(())
    }

    pub fn instructions(&self, pin: &Pin) -> Result<&str, SkillError> {
        let skill = self
            .0
            .get(&pin.name)
            .ok_or_else(|| SkillError::Missing(pin.name.clone()))?;
        if skill.digest != pin.digest || skill.summary.version != pin.version {
            return Err(SkillError::Changed(pin.name.clone()));
        }
        Ok(&skill.body)
    }
}
