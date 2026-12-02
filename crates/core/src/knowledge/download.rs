//! Resumable, SHA-256-verified, mirror-fallback downloader for Kiwix `.zim` archives.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, bail};
use futures_util::StreamExt;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::opds::Metalink;
use crate::hub;
use crate::installed;

/// Progress snapshot emitted while downloading a ZIM file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DownloadProgress {
    pub bytes_done: u64,
    pub bytes_total: u64,
}

/// Downloads a ZIM archive described by `metalink` into `dest`, resuming an existing `.part`
/// file if present, trying mirrors in priority order, verifying size + SHA-256 when provided,
/// and atomically renaming `.part` → `dest`.
///
/// If `check_disk_space` is `true`, refuses to start when the destination volume has fewer
/// available bytes than the remaining download size (plus a small safety margin).
pub async fn download_zim(
    client: &reqwest::Client,
    metalink: &Metalink,
    dest: &Path,
    check_disk_space: bool,
    cancel: &Arc<AtomicBool>,
    mut on_progress: impl FnMut(DownloadProgress),
) -> anyhow::Result<u64> {
    if metalink.urls.is_empty() {
        bail!("metalink for {} has no download URLs", metalink.filename);
    }

    if let Some(parent) = dest.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .with_context(|| format!("creating {}", parent.display()))?;
    }

    let part = hub::part_path(dest);
    let mut have = tokio::fs::metadata(&part).await.map(|m| m.len()).unwrap_or(0);
    if metalink.size_bytes > 0 && have > metalink.size_bytes {
        tokio::fs::remove_file(&part).await.ok();
        have = 0;
    }

    if check_disk_space && metalink.size_bytes > 0 {
        let needed = metalink.size_bytes.saturating_sub(have);
        if let Some(parent) = dest.parent()
            && let Some(free) = installed::available_space(parent)
            && needed > free
        {
            bail!(
                "not enough free disk space for {} (need {} bytes, {} bytes available)",
                metalink.filename,
                needed,
                free
            );
        }
    }

    on_progress(DownloadProgress {
        bytes_done: have,
        bytes_total: metalink.size_bytes,
    });

    if metalink.size_bytes == 0 || have < metalink.size_bytes {
        let mut last_err: Option<anyhow::Error> = None;
        let mut completed = false;

        for (idx, url) in metalink.urls.iter().enumerate() {
            if cancel.load(Ordering::Relaxed) {
                bail!("download cancelled");
            }
            match download_from_mirror(
                client,
                url,
                &metalink.filename,
                metalink.size_bytes,
                &part,
                &mut have,
                cancel,
                &mut on_progress,
            )
            .await
            {
                Ok(()) => {
                    completed = true;
                    break;
                }
                Err(err) => {
                    if cancel.load(Ordering::Relaxed) {
                        return Err(err);
                    }
                    tracing::warn!(
                        "kiwix mirror {}/{} ({url}) failed for {}: {err:#}",
                        idx + 1,
                        metalink.urls.len(),
                        metalink.filename
                    );
                    last_err = Some(err);
                }
            }
        }

        if !completed {
            return Err(last_err.unwrap_or_else(|| {
                anyhow::anyhow!("all download mirrors failed for {}", metalink.filename)
            }));
        }
    }

    let on_disk = tokio::fs::metadata(&part).await?.len();
    if metalink.size_bytes > 0 && on_disk != metalink.size_bytes {
        bail!(
            "{} ended after {on_disk} of {} bytes",
            metalink.filename,
            metalink.size_bytes
        );
    }

    if let Some(expected_sha) = &metalink.sha256 {
        let actual = sha256_file(&part, cancel).await?;
        if !actual.eq_ignore_ascii_case(expected_sha) {
            tokio::fs::remove_file(&part).await.ok();
            bail!(
                "{} failed its SHA-256 check (got {actual}, expected {expected_sha})",
                metalink.filename
            );
        }
    }

    tokio::fs::rename(&part, dest)
        .await
        .with_context(|| format!("moving completed ZIM into {}", dest.display()))?;
    Ok(on_disk)
}

#[allow(clippy::too_many_arguments)]
async fn download_from_mirror(
    client: &reqwest::Client,
    url: &str,
    label: &str,
    expected_size: u64,
    part: &Path,
    have: &mut u64,
    cancel: &Arc<AtomicBool>,
    on_progress: &mut impl FnMut(DownloadProgress),
) -> anyhow::Result<()> {
    let mut request = client.get(url);
    if *have > 0 {
        request = request.header(reqwest::header::RANGE, format!("bytes={}-", *have));
    }
    let response = request
        .send()
        .await?
        .error_for_status()
        .with_context(|| format!("GET {url}"))?;

    let expected_prefix = format!("bytes {}-", *have);
    let range_matches = response.status() == reqwest::StatusCode::PARTIAL_CONTENT
        && response
            .headers()
            .get(reqwest::header::CONTENT_RANGE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.trim().starts_with(&expected_prefix));

    if *have > 0 && !range_matches {
        *have = 0;
    }

    let total = if expected_size > 0 {
        expected_size
    } else if range_matches {
        response
            .content_length()
            .map_or(0, |rem| have.saturating_add(rem))
    } else {
        response.content_length().unwrap_or(0)
    };

    let mut out = tokio::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .append(*have > 0)
        .truncate(*have == 0)
        .open(part)
        .await?;

    let mut stream = response.bytes_stream();
    let mut last_chunk = tokio::time::Instant::now();
    loop {
        if cancel.load(Ordering::Relaxed) {
            out.flush().await?;
            bail!("download cancelled");
        }
        let next = match tokio::time::timeout(std::time::Duration::from_millis(500), stream.next()).await {
            Ok(item) => item,
            Err(_) => {
                if last_chunk.elapsed() >= std::time::Duration::from_secs(60) {
                    out.flush().await?;
                    bail!("{label} stalled for 60s on {url}");
                }
                continue;
            }
        };
        let Some(chunk) = next else { break };
        last_chunk = tokio::time::Instant::now();
        let chunk = chunk?;
        let next_have = have.saturating_add(chunk.len() as u64);
        if expected_size > 0 && next_have > expected_size {
            out.flush().await?;
            tokio::fs::remove_file(part).await.ok();
            bail!("{label} exceeded expected size ({expected_size} bytes)");
        }
        out.write_all(&chunk).await?;
        *have = next_have;
        on_progress(DownloadProgress {
            bytes_done: *have,
            bytes_total: total,
        });
    }
    out.flush().await?;
    Ok(())
}

/// Computes lowercase hex SHA-256 of a file asynchronously, aborting early if `cancel` flips.
pub async fn sha256_file(path: &Path, cancel: &Arc<AtomicBool>) -> anyhow::Result<String> {
    let mut file = tokio::fs::File::open(path)
        .await
        .with_context(|| format!("opening {} for SHA-256 check", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        if cancel.load(Ordering::Relaxed) {
            bail!("download cancelled");
        }
        let n = file.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// Removes any orphaned `.part` file for `dest`.
pub fn remove_partial(dest: &Path) -> PathBuf {
    let part = hub::part_path(dest);
    let _ = std::fs::remove_file(&part);
    part
}
