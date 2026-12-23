//! Only operator-controlled roots that cannot be modified by untrusted writers.
//! These checks detect static links; they are not a sandbox against concurrent swaps.
use super::{Catalog, MAX_DOCUMENT, Pin, SkillError, valid_name};
use std::{fs, io::Read, path::Path};

const MAX_ENTRIES: usize = 512;
const MAX_TOTAL: usize = 16 * 1024 * 1024;

fn metadata(path: &Path) -> Result<fs::Metadata, SkillError> {
    let meta = path.symlink_metadata()?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const REPARSE_POINT: u32 = 0x400;
        if meta.file_attributes() & REPARSE_POINT != 0 {
            return Err(SkillError::UnsafePath);
        }
    }
    if meta.is_symlink() {
        return Err(SkillError::UnsafePath);
    }
    Ok(meta)
}

fn read_package(root: &Path, name: &str, remaining: &mut usize) -> Result<String, SkillError> {
    if !valid_name(name) {
        return Err(SkillError::UnsafePath);
    }
    let dir = root.join(name);
    let path = dir.join("SKILL.md");
    if !metadata(&dir)?.is_dir() || !metadata(&path)?.is_file() {
        return Err(SkillError::UnsafePath);
    }
    let limit = MAX_DOCUMENT.min(*remaining);
    let mut text = String::new();
    fs::File::open(path)?
        .take((limit + 1) as u64)
        .read_to_string(&mut text)?;
    if text.len() > limit {
        return Err(SkillError::Limit);
    }
    *remaining -= text.len();
    Ok(text)
}

impl Catalog {
    /// Inspect immediate package directories only. Never enumerate scripts or references.
    pub fn discover(root: &Path) -> Result<Self, SkillError> {
        if !metadata(root)?.is_dir() {
            return Err(SkillError::UnsafePath);
        }
        let mut catalog = Self::default();
        let mut remaining = MAX_TOTAL;
        for (index, entry) in fs::read_dir(root)?.enumerate() {
            if index >= MAX_ENTRIES {
                return Err(SkillError::Limit);
            }
            let entry = entry?;
            let name = entry
                .file_name()
                .into_string()
                .map_err(|_| SkillError::UnsafePath)?;
            if name.starts_with('.') || !metadata(&entry.path())?.is_dir() {
                continue;
            }
            catalog.add(&name, &read_package(root, &name, &mut remaining)?)?;
        }
        Ok(catalog)
    }

    /// Rebuild the exact graph from disk, including transitive dependencies. The caller
    /// must provide trusted roots and approved pins, not a package's self-declared lock.
    /// Return the checked bytes from this read, never reopen the files for execution.
    pub fn load_locked(
        root: &Path,
        requested: &[&str],
        approved: &[Pin],
    ) -> Result<Vec<String>, SkillError> {
        Self::read_locked(root, requested, approved, false)
    }

    /// Export only the exact SKILL.md bytes verified in this read, including
    /// frontmatter and original line endings. No adjacent files are included.
    pub fn documents_locked(
        root: &Path,
        requested: &[&str],
        approved: &[Pin],
    ) -> Result<Vec<String>, SkillError> {
        Self::read_locked(root, requested, approved, true)
    }

    fn read_locked(
        root: &Path,
        requested: &[&str],
        approved: &[Pin],
        full_documents: bool,
    ) -> Result<Vec<String>, SkillError> {
        if approved.len() > MAX_ENTRIES || requested.len() > MAX_ENTRIES {
            return Err(SkillError::Limit);
        }
        if !metadata(root)?.is_dir() {
            return Err(SkillError::UnsafePath);
        }
        let mut current = Self::default();
        let mut remaining = MAX_TOTAL;
        let mut documents = Vec::with_capacity(approved.len());
        for pin in approved {
            let document = read_package(root, &pin.name, &mut remaining)?;
            current.add(&pin.name, &document)?;
            let body = current.instructions(pin)?;
            documents.push(if full_documents {
                document
            } else {
                body.to_owned()
            });
        }
        if current.resolve(requested)? != approved {
            return Err(SkillError::LockMismatch);
        }
        Ok(documents)
    }
}
