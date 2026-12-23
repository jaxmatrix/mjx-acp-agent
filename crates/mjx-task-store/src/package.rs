//! Data-only local interchange. No archive paths, executable entries or runtime state.
//! A digest detects edits, not publisher trust. Require human review before installing.
use crate::{BotDefinition, BotRevision, BoundTask, StoreError};
use mjx_skills::Catalog;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const FORMAT: &str = "mjx.bot.v1";
pub const MAX_BYTES: usize = 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum PackageError {
    #[error("unsupported or malformed bot package")]
    Invalid,
    #[error("package exceeds the size limit")]
    Oversize,
    #[error("review and remove possible private references before sharing")]
    Private,
    #[error("package content differs from its digest")]
    Changed,
    #[error("skill documents do not match the dependency lock")]
    Lock,
    #[error("could not install the bot in the recipient profile")]
    Storage(#[from] StoreError),
}

impl BoundTask {
    /// The supplied catalog must come from the recipient's trusted root, never
    /// from the package. Imported Markdown is not written into that directory.
    pub async fn install_package(
        &self,
        package: BotPackage,
        reviewed_digest: &str,
        local: Option<&Catalog>,
    ) -> Result<BotRevision, PackageError> {
        if package.digest() != reviewed_digest {
            return Err(PackageError::Changed);
        }
        package.check_catalog(local)?;
        Ok(self.fresh_bot().save_bot(0, package.0.definition).await?)
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Envelope<T, D> {
    format: String,
    definition: T,
    documents: D,
    digest: String,
}

pub struct BotPackage(Envelope<BotDefinition, Vec<String>>);

// A conservative preflight, not a substitute for inspecting the full preview.
fn sensitive(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    [
        "viking://",
        "file://",
        "/users/",
        "/home/",
        "~/",
        "authorization:",
        "bearer ",
        "api_key=",
        "api-key:",
        "password=",
        "private key-----",
    ]
    .iter()
    .any(|s| lower.contains(s))
        || text
            .as_bytes()
            .windows(3)
            .any(|s| s[0].is_ascii_alphabetic() && s[1] == b':' && s[2] == b'\\')
}

fn validate(definition: &BotDefinition, docs: &[String]) -> Result<String, PackageError> {
    if docs.len() > 64 || docs.iter().map(String::len).sum::<usize>() > MAX_BYTES {
        return Err(PackageError::Oversize);
    }
    if !definition.valid() {
        return Err(PackageError::Invalid);
    }
    if sensitive(&definition.name)
        || sensitive(&definition.instructions)
        || docs.iter().any(|s| sensitive(s))
    {
        return Err(PackageError::Private);
    }
    match &definition.skills {
        None if !docs.is_empty() => return Err(PackageError::Lock),
        None => (),
        Some(lock) => {
            if lock.pins.len() != docs.len() || !(1..=64).contains(&lock.requested.len()) {
                return Err(PackageError::Lock);
            }
            let mut catalog = Catalog::default();
            for (pin, document) in lock.pins.iter().zip(docs) {
                catalog
                    .add(&pin.name, document)
                    .map_err(|_| PackageError::Lock)?;
            }
            let roots: Vec<_> = lock.requested.iter().map(String::as_str).collect();
            if catalog.resolve(&roots).map_err(|_| PackageError::Lock)? != lock.pins {
                return Err(PackageError::Lock);
            }
        }
    }
    let payload =
        serde_json::to_vec(&(FORMAT, definition, docs)).map_err(|_| PackageError::Invalid)?;
    Ok(format!("{:x}", Sha256::digest(payload)))
}

impl BotPackage {
    pub fn export(source: &BotRevision, documents: &[String]) -> Result<Vec<u8>, PackageError> {
        let definition = &source.definition;
        let digest = validate(definition, documents)?;
        let bytes = serde_json::to_vec(&Envelope {
            format: FORMAT.into(),
            definition,
            documents,
            digest,
        })
        .map_err(|_| PackageError::Invalid)?;
        if bytes.len() > MAX_BYTES {
            return Err(PackageError::Oversize);
        }
        Ok(bytes)
    }

    pub fn inspect(bytes: &[u8]) -> Result<Self, PackageError> {
        if bytes.len() > MAX_BYTES {
            return Err(PackageError::Oversize);
        }
        let package: Envelope<BotDefinition, Vec<String>> =
            serde_json::from_slice(bytes).map_err(|_| PackageError::Invalid)?;
        if package.format != FORMAT {
            return Err(PackageError::Invalid);
        }
        if validate(&package.definition, &package.documents)? != package.digest {
            return Err(PackageError::Changed);
        }
        Ok(Self(package))
    }

    /// Preview compatibility without creating an instance or granting access.
    pub fn check_catalog(&self, local: Option<&Catalog>) -> Result<(), PackageError> {
        if let Some(lock) = &self.definition().skills {
            let roots: Vec<_> = lock.requested.iter().map(String::as_str).collect();
            let pins = local
                .ok_or(PackageError::Lock)?
                .resolve(&roots)
                .map_err(|_| PackageError::Lock)?;
            if pins != lock.pins {
                return Err(PackageError::Lock);
            }
        }
        Ok(())
    }

    pub fn definition(&self) -> &BotDefinition {
        &self.0.definition
    }
    pub fn documents(&self) -> &[String] {
        &self.0.documents
    }
    pub fn digest(&self) -> &str {
        &self.0.digest
    }
}
