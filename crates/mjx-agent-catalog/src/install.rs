//! Download, verify, and extract a registry binary distribution.
//!
//! Opt-in only: the catalog never fetches an archive until the operator asks.
//! Layout under `cache_dir`:
//!
//! ```text
//! binaries/<agent-id>/<os-arch>/
//!   archive.tar.gz   (or .zip) — kept so a digest can be re-checked
//!   <extracted…>     — whatever the archive contained
//! ```

use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use futures::StreamExt;
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::registry::{host_target, BinaryDistribution};
use crate::AgentCommand;

/// How far an install has got, streamed to the browser.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct InstallProgress {
    /// `download` | `verify` | `extract` | `done` | `error`.
    pub phase: String,
    /// Bytes received so far, during download.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bytes_downloaded: Option<u64>,
    /// Content-Length when the server sent one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_bytes: Option<u64>,
    /// Human-readable detail — an error message, or "ready".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

impl InstallProgress {
    fn download(bytes_downloaded: u64, total_bytes: Option<u64>) -> Self {
        Self {
            phase: "download".into(),
            bytes_downloaded: Some(bytes_downloaded),
            total_bytes,
            message: None,
        }
    }

    fn verify() -> Self {
        Self {
            phase: "verify".into(),
            bytes_downloaded: None,
            total_bytes: None,
            message: None,
        }
    }

    fn extract() -> Self {
        Self {
            phase: "extract".into(),
            bytes_downloaded: None,
            total_bytes: None,
            message: None,
        }
    }

    fn done(message: impl Into<String>) -> Self {
        Self {
            phase: "done".into(),
            bytes_downloaded: None,
            total_bytes: None,
            message: Some(message.into()),
        }
    }

    fn error(message: impl Into<String>) -> Self {
        Self {
            phase: "error".into(),
            bytes_downloaded: None,
            total_bytes: None,
            message: Some(message.into()),
        }
    }
}

impl InstallProgress {
    /// An install that failed after the progress channel was already open.
    pub fn failed(message: impl Into<String>) -> Self {
        Self::error(message)
    }
}

/// Where a given agent's host binary lives under `cache_dir`.
pub fn binary_install_dir(cache_dir: &Path, agent_id: &str) -> PathBuf {
    cache_dir
        .join("binaries")
        .join(agent_id)
        .join(host_target())
}

/// Absolute path to the extracted command, if it is already on disk.
pub fn installed_command_path(cache_dir: &Path, agent_id: &str, dist: &BinaryDistribution) -> Option<PathBuf> {
    let path = resolve_cmd_path(&binary_install_dir(cache_dir, agent_id), &dist.cmd);
    path.is_file().then_some(path)
}

/// The runnable command for an already-extracted binary.
pub fn installed_command(cache_dir: &Path, agent_id: &str, dist: &BinaryDistribution) -> Option<AgentCommand> {
    let program = installed_command_path(cache_dir, agent_id, dist)?;
    Some(AgentCommand {
        program: program.display().to_string(),
        args: dist.args.clone(),
        env: dist.env.clone(),
    })
}

/// Downloads, verifies, and extracts `dist` for `agent_id`.
///
/// `progress` is called on every meaningful step so a picker can show that a
/// multi-megabyte fetch is still moving.
pub async fn install_binary(
    cache_dir: &Path,
    agent_id: &str,
    dist: &BinaryDistribution,
    mut progress: impl FnMut(InstallProgress),
) -> Result<AgentCommand> {
    let dest = binary_install_dir(cache_dir, agent_id);
    tokio::fs::create_dir_all(&dest)
        .await
        .with_context(|| format!("could not create {}", dest.display()))?;

    let archive_name = archive_file_name(&dist.archive);
    let archive_path = dest.join(&archive_name);

    match download_archive(&dist.archive, &archive_path, &mut progress).await {
        Ok(()) => {}
        Err(err) => {
            progress(InstallProgress::error(format!("{err:#}")));
            return Err(err);
        }
    }

    progress(InstallProgress::verify());
    if let Err(err) = verify_sha256(&archive_path, dist.sha256.as_deref()).await {
        progress(InstallProgress::error(format!("{err:#}")));
        return Err(err);
    }

    progress(InstallProgress::extract());
    if let Err(err) = extract_archive(&archive_path, &dest).await {
        progress(InstallProgress::error(format!("{err:#}")));
        return Err(err);
    }

    let cmd_path = resolve_cmd_path(&dest, &dist.cmd);
    if !cmd_path.is_file() {
        let err = anyhow::anyhow!(
            "archive extracted but `{}` was not found under {}",
            dist.cmd,
            dest.display()
        );
        progress(InstallProgress::error(format!("{err:#}")));
        return Err(err);
    }
    mark_executable(&cmd_path)?;

    let command = AgentCommand {
        program: cmd_path.display().to_string(),
        args: dist.args.clone(),
        env: dist.env.clone(),
    };
    progress(InstallProgress::done(command.program.clone()));
    Ok(command)
}

fn archive_file_name(url: &str) -> String {
    url.rsplit('/')
        .next()
        .and_then(|name| {
            let name = name.split('?').next().unwrap_or(name);
            (!name.is_empty()).then(|| name.to_string())
        })
        .unwrap_or_else(|| "archive.bin".into())
}

fn resolve_cmd_path(dest: &Path, cmd: &str) -> PathBuf {
    let trimmed = cmd.trim_start_matches("./");
    dest.join(trimmed)
}

async fn download_archive(
    url: &str,
    dest: &Path,
    progress: &mut impl FnMut(InstallProgress),
) -> Result<()> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(600))
        .build()?;
    let response = client
        .get(url)
        .send()
        .await
        .with_context(|| format!("could not fetch {url}"))?
        .error_for_status()
        .with_context(|| format!("download of {url} failed"))?;

    let total = response.content_length();
    let tmp = dest.with_extension("partial");
    let mut file = tokio::fs::File::create(&tmp)
        .await
        .with_context(|| format!("could not create {}", tmp.display()))?;

    let mut stream = response.bytes_stream();
    let mut downloaded = 0u64;
    use tokio::io::AsyncWriteExt;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.context("download stream failed")?;
        file.write_all(&chunk).await?;
        downloaded += chunk.len() as u64;
        progress(InstallProgress::download(downloaded, total));
    }
    file.flush().await?;
    drop(file);
    tokio::fs::rename(&tmp, dest)
        .await
        .with_context(|| format!("could not finalise {}", dest.display()))?;
    Ok(())
}

async fn verify_sha256(path: &Path, expected: Option<&str>) -> Result<()> {
    let Some(expected) = expected else {
        tracing::warn!(
            path = %path.display(),
            "registry binary has no sha256; installing without a digest check"
        );
        return Ok(());
    };
    let expected = expected.trim().to_ascii_lowercase();
    let bytes = tokio::fs::read(path)
        .await
        .with_context(|| format!("could not read {}", path.display()))?;
    let actual = hex::encode(Sha256::digest(&bytes));
    if actual != expected {
        bail!(
            "sha256 mismatch for {}: expected {expected}, got {actual}",
            path.display()
        );
    }
    Ok(())
}

async fn extract_archive(archive: &Path, dest: &Path) -> Result<()> {
    let archive = archive.to_path_buf();
    let dest = dest.to_path_buf();
    tokio::task::spawn_blocking(move || extract_archive_blocking(&archive, &dest))
        .await
        .context("extract task panicked")?
}

fn extract_archive_blocking(archive: &Path, dest: &Path) -> Result<()> {
    let name = archive
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();

    if name.ends_with(".zip") {
        extract_zip(archive, dest)
    } else if name.ends_with(".tar.gz") || name.ends_with(".tgz") {
        extract_tar_gz(archive, dest)
    } else if name.ends_with(".tar") {
        extract_tar(archive, dest)
    } else {
        // Many registry entries use a bare `.gz` or an odd extension; try
        // tar.gz first, then zip, so a wrong guess still has a second chance.
        extract_tar_gz(archive, dest).or_else(|_| extract_zip(archive, dest))
    }
}

fn extract_tar_gz(archive: &Path, dest: &Path) -> Result<()> {
    let file = std::fs::File::open(archive)
        .with_context(|| format!("could not open {}", archive.display()))?;
    let decoder = flate2::read::GzDecoder::new(file);
    let mut tar = tar::Archive::new(decoder);
    tar.unpack(dest)
        .with_context(|| format!("could not unpack {}", archive.display()))?;
    Ok(())
}

fn extract_tar(archive: &Path, dest: &Path) -> Result<()> {
    let file = std::fs::File::open(archive)
        .with_context(|| format!("could not open {}", archive.display()))?;
    let mut tar = tar::Archive::new(file);
    tar.unpack(dest)
        .with_context(|| format!("could not unpack {}", archive.display()))?;
    Ok(())
}

fn extract_zip(archive: &Path, dest: &Path) -> Result<()> {
    let file = std::fs::File::open(archive)
        .with_context(|| format!("could not open {}", archive.display()))?;
    let mut zip = zip::ZipArchive::new(file)
        .with_context(|| format!("could not read zip {}", archive.display()))?;
    for i in 0..zip.len() {
        let mut entry = zip
            .by_index(i)
            .with_context(|| format!("zip entry {i} in {}", archive.display()))?;
        let Some(rel) = entry.enclosed_name().map(|p| p.to_path_buf()) else {
            continue;
        };
        let out = dest.join(&rel);
        if entry.is_dir() {
            std::fs::create_dir_all(&out)?;
            continue;
        }
        if let Some(parent) = out.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut outfile = std::fs::File::create(&out)?;
        io::copy(&mut entry, &mut outfile)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Some(mode) = entry.unix_mode() {
                std::fs::set_permissions(&out, std::fs::Permissions::from_mode(mode))?;
            }
        }
    }
    Ok(())
}

fn mark_executable(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let meta = std::fs::metadata(path)?;
        let mut perms = meta.permissions();
        perms.set_mode(perms.mode() | 0o111);
        std::fs::set_permissions(path, perms)?;
    }
    let _ = path;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::io::Write;

    fn make_tar_gz(dir: &Path, cmd_name: &str, body: &[u8]) -> (PathBuf, String) {
        let tar_path = dir.join("agent.tar");
        {
            let file = std::fs::File::create(&tar_path).unwrap();
            let mut builder = tar::Builder::new(file);
            let mut header = tar::Header::new_gnu();
            header.set_size(body.len() as u64);
            header.set_mode(0o755);
            header.set_cksum();
            builder.append_data(&mut header, cmd_name, body).unwrap();
            builder.finish().unwrap();
        }
        let gz_path = dir.join("agent.tar.gz");
        {
            let tar_bytes = std::fs::read(&tar_path).unwrap();
            let mut encoder =
                flate2::write::GzEncoder::new(std::fs::File::create(&gz_path).unwrap(), flate2::Compression::default());
            encoder.write_all(&tar_bytes).unwrap();
            encoder.finish().unwrap();
        }
        let digest = hex::encode(Sha256::digest(std::fs::read(&gz_path).unwrap()));
        (gz_path, digest)
    }

    #[tokio::test]
    async fn a_matching_digest_installs_and_a_mismatch_refuses() {
        let root = tempfile::tempdir().unwrap();
        let (archive, digest) = make_tar_gz(root.path(), "tool", b"#!/bin/sh\necho ok\n");

        // Serve via a tiny in-process HTTP so the download path matches production.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let archive_bytes = std::fs::read(&archive).unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let mut buf = [0u8; 1024];
            let _ = socket.read(&mut buf).await;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                archive_bytes.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
            socket.write_all(&archive_bytes).await.unwrap();
        });

        let dist = BinaryDistribution {
            archive: format!("http://{addr}/agent.tar.gz"),
            cmd: "./tool".into(),
            args: vec!["acp".into()],
            env: BTreeMap::new(),
            sha256: Some(digest.clone()),
        };

        let cache = root.path().join("cache");
        let mut phases = Vec::new();
        let command = install_binary(&cache, "demo", &dist, |p| phases.push(p.phase.clone()))
            .await
            .unwrap();
        assert!(command.program.ends_with("/tool"), "{}", command.program);
        assert_eq!(command.args, ["acp"]);
        assert!(phases.iter().any(|p| p == "download"));
        assert!(phases.iter().any(|p| p == "verify"));
        assert!(phases.iter().any(|p| p == "extract"));
        assert_eq!(phases.last().map(String::as_str), Some("done"));
        assert!(installed_command_path(&cache, "demo", &dist).is_some());

        // Same URL, wrong digest.
        let bad = BinaryDistribution {
            sha256: Some("0".repeat(64)),
            ..dist.clone()
        };
        // Need a fresh listener for a second download.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let archive_bytes = std::fs::read(&archive).unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let mut buf = [0u8; 1024];
            let _ = socket.read(&mut buf).await;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                archive_bytes.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
            socket.write_all(&archive_bytes).await.unwrap();
        });
        let bad = BinaryDistribution {
            archive: format!("http://{addr}/agent.tar.gz"),
            ..bad
        };
        let err = install_binary(&cache, "bad", &bad, |_| {}).await.unwrap_err();
        assert!(
            format!("{err:#}").contains("sha256 mismatch"),
            "{err:#}"
        );
    }

    #[test]
    fn cmd_paths_strip_a_leading_dot_slash() {
        let dest = Path::new("/cache/binaries/a/linux-x86_64");
        assert_eq!(resolve_cmd_path(dest, "./opencode"), dest.join("opencode"));
        assert_eq!(resolve_cmd_path(dest, "bin/tool"), dest.join("bin/tool"));
    }
}
