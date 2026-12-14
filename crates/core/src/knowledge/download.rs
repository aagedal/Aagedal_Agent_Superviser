//! Resumable, SHA-256-verified, mirror-fallback downloader for Kiwix `.zim` archives.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, bail};
use futures_util::StreamExt;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::opds::{self, Metalink};
use crate::hub;
use crate::installed;

const SPARE_DISK_BYTES: u64 = 512 * 1024 * 1024;

fn download_lock(dest: &Path) -> Arc<tokio::sync::Mutex<()>> {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock, Weak};
    static LOCKS: OnceLock<Mutex<HashMap<PathBuf, Weak<tokio::sync::Mutex<()>>>>> = OnceLock::new();
    let map = LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    guard.retain(|_, v| v.strong_count() > 0);
    if let Some(existing) = guard.get(dest).and_then(Weak::upgrade) {
        return existing;
    }
    let lock = Arc::new(tokio::sync::Mutex::new(()));
    guard.insert(dest.to_path_buf(), Arc::downgrade(&lock));
    lock
}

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
    on_progress: impl FnMut(DownloadProgress),
) -> anyhow::Result<u64> {
    download_zim_inner(client, metalink, dest, check_disk_space, cancel, on_progress, false).await
}

async fn download_zim_inner(
    client: &reqwest::Client,
    metalink: &Metalink,
    dest: &Path,
    check_disk_space: bool,
    cancel: &Arc<AtomicBool>,
    mut on_progress: impl FnMut(DownloadProgress),
    allow_loopback: bool,
) -> anyhow::Result<u64> {
    if metalink.urls.is_empty() {
        bail!("metalink for {} has no download URLs", metalink.filename);
    }
    let expected_sha = metalink
        .sha256
        .as_deref()
        .map(str::trim)
        .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or_else(|| {
            anyhow::anyhow!(
                "refusing unverified download for {}: missing valid SHA-256 checksum",
                metalink.filename
            )
        })?;

    let lock = download_lock(dest);
    let _guard = lock.lock().await;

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
        let needed = metalink
            .size_bytes
            .saturating_sub(have)
            .saturating_add(SPARE_DISK_BYTES);
        if let Some(parent) = dest.parent()
            && let Some(free) = installed::available_space(parent)
            && needed > free
        {
            bail!(
                "not enough free disk space for {} (need {} bytes including safety margin, {} bytes available)",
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

    let mut last_err: Option<anyhow::Error> = None;
    let mut verified_size: Option<u64> = None;

    // Fast path: an already-complete `.part` on disk that matches size and SHA-256.
    if metalink.size_bytes > 0 && have == metalink.size_bytes {
        let actual = sha256_file(&part, cancel).await?;
        if actual.eq_ignore_ascii_case(expected_sha) {
            verified_size = Some(have);
        } else {
            tracing::warn!(
                "existing partial download for {} failed SHA-256 (got {actual}, expected {expected_sha}); restarting",
                metalink.filename
            );
            tokio::fs::remove_file(&part).await.ok();
            have = 0;
        }
    }

    if verified_size.is_none() {
        for (idx, url) in metalink.urls.iter().enumerate() {
            if cancel.load(Ordering::Relaxed) {
                bail!("download cancelled");
            }
            match download_from_mirror(
                client,
                url,
                &metalink.filename,
                metalink.size_bytes,
                expected_sha,
                &part,
                &mut have,
                cancel,
                &mut on_progress,
                allow_loopback,
                check_disk_space,
            )
            .await
            {
                Ok(()) => {
                    let on_disk = tokio::fs::metadata(&part).await?.len();
                    if metalink.size_bytes > 0 && on_disk != metalink.size_bytes {
                        let err = anyhow::anyhow!(
                            "{} ended after {on_disk} of {} bytes",
                            metalink.filename,
                            metalink.size_bytes
                        );
                        tracing::warn!(
                            "kiwix mirror {}/{} ({url}) size mismatch for {}: {err:#}",
                            idx + 1,
                            metalink.urls.len(),
                            metalink.filename
                        );
                        tokio::fs::remove_file(&part).await.ok();
                        have = 0;
                        last_err = Some(err);
                        continue;
                    }
                    let actual = sha256_file(&part, cancel).await?;
                    if !actual.eq_ignore_ascii_case(expected_sha) {
                        let err = anyhow::anyhow!(
                            "{} failed its SHA-256 check (got {actual}, expected {expected_sha})",
                            metalink.filename
                        );
                        tracing::warn!(
                            "kiwix mirror {}/{} ({url}) checksum mismatch for {}: {err:#}",
                            idx + 1,
                            metalink.urls.len(),
                            metalink.filename
                        );
                        tokio::fs::remove_file(&part).await.ok();
                        have = 0;
                        last_err = Some(err);
                        continue;
                    }
                    verified_size = Some(on_disk);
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
    }

    let on_disk = verified_size.ok_or_else(|| {
        last_err.unwrap_or_else(|| {
            anyhow::anyhow!("all download mirrors failed for {}", metalink.filename)
        })
    })?;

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
    expected_sha: &str,
    part: &Path,
    have: &mut u64,
    cancel: &Arc<AtomicBool>,
    on_progress: &mut impl FnMut(DownloadProgress),
    allow_loopback: bool,
    check_disk_space: bool,
) -> anyhow::Result<()> {
    // Re-sync `*have` from actual on-disk `.part` size before issuing a Range request so a
    // partial write failure on an earlier mirror cannot desynchronize `*have` from OS EOF.
    *have = tokio::fs::metadata(part)
        .await
        .map(|m| m.len())
        .unwrap_or(0);
    if expected_size > 0 && *have > expected_size {
        tokio::fs::remove_file(part).await.ok();
        *have = 0;
    }

    let parsed_url = opds::validate_remote_url(url, false, allow_loopback)?;
    let started_https = parsed_url.scheme().eq_ignore_ascii_case("https");
    let mut request = client.get(parsed_url.clone());
    if *have > 0 {
        request = request.header(reqwest::header::RANGE, format!("bytes={}-", *have));
    }
    let mut response = request.send().await?;
    if response.status() == reqwest::StatusCode::RANGE_NOT_SATISFIABLE && *have > 0 {
        if expected_size == 0
            && let Ok(actual) = sha256_file(part, cancel).await
            && actual.eq_ignore_ascii_case(expected_sha)
        {
            return Ok(());
        }
        tokio::fs::remove_file(part).await.ok();
        *have = 0;
        response = client.get(parsed_url).send().await?;
    }
    let response = response
        .error_for_status()
        .with_context(|| format!("GET {url}"))?;
    opds::validate_remote_url_parsed(response.url(), started_https, allow_loopback)
        .with_context(|| format!("mirror {url} redirected to disallowed URL"))?;

    let expected_prefix = format!("bytes {}-", *have);
    let range_matches = response.status() == reqwest::StatusCode::PARTIAL_CONTENT
        && response
            .headers()
            .get(reqwest::header::CONTENT_RANGE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.trim().starts_with(&expected_prefix));

    let truncate_part = if *have > 0 && !range_matches {
        if response.status() == reqwest::StatusCode::PARTIAL_CONTENT {
            bail!(
                "mirror {url} returned unexpected Content-Range for {label} (expected prefix `{expected_prefix}`)"
            );
        }
        true
    } else {
        *have == 0
    };
    let effective_have = if truncate_part { 0 } else { *have };

    let total = if expected_size > 0 {
        expected_size
    } else if range_matches {
        response
            .content_length()
            .map_or(0, |rem| effective_have.saturating_add(rem))
    } else {
        response.content_length().unwrap_or(0)
    };
    let effective_limit = if expected_size > 0 {
        expected_size
    } else {
        total
    };

    if check_disk_space && expected_size == 0 && total > 0 {
        let needed = total
            .saturating_sub(effective_have)
            .saturating_add(SPARE_DISK_BYTES);
        if let Some(parent) = part.parent()
            && let Some(free) = installed::available_space(parent)
            && needed > free
        {
            bail!(
                "not enough free disk space for {label} (need {needed} bytes including safety margin, {free} bytes available)"
            );
        }
    }

    let mut out = tokio::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .append(!truncate_part)
        .truncate(truncate_part)
        .open(part)
        .await?;
    if truncate_part {
        *have = 0;
    }

    let mut stream = response.bytes_stream();
    let mut last_chunk = tokio::time::Instant::now();
    let mut bytes_since_space_check: u64 = 0;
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
        if effective_limit > 0 && next_have > effective_limit {
            out.flush().await?;
            drop(out);
            tokio::fs::remove_file(part).await.ok();
            *have = 0;
            bail!("{label} exceeded expected size ({effective_limit} bytes)");
        }
        if check_disk_space && effective_limit == 0 {
            bytes_since_space_check = bytes_since_space_check.saturating_add(chunk.len() as u64);
            if bytes_since_space_check >= 32 * 1024 * 1024 {
                bytes_since_space_check = 0;
                if let Some(parent) = part.parent()
                    && let Some(free) = installed::available_space(parent)
                    && free < 256 * 1024 * 1024
                {
                    out.flush().await?;
                    bail!("not enough free disk space to continue downloading {label}");
                }
            }
        }
        out.write_all(&chunk).await?;
        *have = next_have;
        on_progress(DownloadProgress {
            bytes_done: *have,
            bytes_total: total,
        });
    }
    out.flush().await?;
    if effective_limit > 0 && *have < effective_limit {
        bail!(
            "{label} ended early after {} of {effective_limit} bytes on {url}",
            *have
        );
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn spawn_mock_http(
        responses: Vec<(String, Vec<u8>)>,
    ) -> (String, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            for (head, body) in responses {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let mut req_buf = [0u8; 2048];
                let _ = stream.read(&mut req_buf).await;
                let _ = stream.write_all(head.as_bytes()).await;
                let _ = stream.write_all(&body).await;
                let _ = stream.shutdown().await;
            }
        });
        (format!("http://127.0.0.1:{}", addr.port()), handle)
    }

    #[tokio::test]
    async fn download_zim_refuses_missing_sha256_and_ssrf_hosts() {
        let dir = std::env::temp_dir().join(format!("superviser-zim-ssrf-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let dest = dir.join("test.zim");
        let client = reqwest::Client::new();
        let cancel = Arc::new(AtomicBool::new(false));

        let no_sha = Metalink {
            filename: "test.zim".into(),
            size_bytes: 10,
            sha256: None,
            urls: vec!["https://mirror.example.org/test.zim".into()],
        };
        let err = download_zim(&client, &no_sha, &dest, false, &cancel, |_| {})
            .await
            .unwrap_err();
        assert!(err.to_string().contains("SHA-256"), "{err:#}");

        let ssrf = Metalink {
            filename: "test.zim".into(),
            size_bytes: 10,
            sha256: Some("0".repeat(64)),
            urls: vec!["http://127.0.0.1:9999/test.zim".into()],
        };
        let err = download_zim(&client, &ssrf, &dest, false, &cancel, |_| {})
            .await
            .unwrap_err();
        assert!(err.to_string().contains("disallowed"), "{err:#}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn truncated_eof_fails_over_and_resumes_on_next_mirror() {
        let payload = b"hello world from mirror two!".to_vec();
        let sha = hex::encode(Sha256::digest(&payload));
        let split = 11usize;

        // Mirror 1 sends only the first 11 bytes then closes the connection (truncated EOF).
        let (m1, h1) = spawn_mock_http(vec![(
            "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n".to_string(),
            payload[..split].to_vec(),
        )])
        .await;

        // Mirror 2 honors Range and sends the remaining bytes.
        let (m2, h2) = spawn_mock_http(vec![(
            format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {split}-{}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                payload.len() - 1,
                payload.len(),
                payload.len() - split
            ),
            payload[split..].to_vec(),
        )])
        .await;

        let dir = std::env::temp_dir().join(format!("superviser-zim-trunc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let dest = dir.join("wiki.zim");
        let client = reqwest::Client::new();
        let cancel = Arc::new(AtomicBool::new(false));
        let meta = Metalink {
            filename: "wiki.zim".into(),
            size_bytes: payload.len() as u64,
            sha256: Some(sha),
            urls: vec![format!("{m1}/wiki.zim"), format!("{m2}/wiki.zim")],
        };

        let size = download_zim_inner(&client, &meta, &dest, false, &cancel, |_| {}, true)
            .await
            .unwrap();
        assert_eq!(size, payload.len() as u64);
        assert_eq!(std::fs::read(&dest).unwrap(), payload);

        let _ = h1.await;
        let _ = h2.await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn oversize_mirror_resets_have_and_succeeds_on_next_mirror() {
        let payload = b"exact-size-zim".to_vec();
        let sha = hex::encode(Sha256::digest(&payload));

        // Mirror 1 returns more bytes than expected_size.
        let (m1, h1) = spawn_mock_http(vec![(
            "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n".to_string(),
            b"way too many bytes compared to expected size".to_vec(),
        )])
        .await;

        // Mirror 2 returns the full exact payload (only works cleanly if `*have` was reset to 0).
        let (m2, h2) = spawn_mock_http(vec![(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                payload.len()
            ),
            payload.clone(),
        )])
        .await;

        let dir = std::env::temp_dir().join(format!("superviser-zim-over-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let dest = dir.join("exact.zim");
        let client = reqwest::Client::new();
        let cancel = Arc::new(AtomicBool::new(false));
        let meta = Metalink {
            filename: "exact.zim".into(),
            size_bytes: payload.len() as u64,
            sha256: Some(sha),
            urls: vec![format!("{m1}/exact.zim"), format!("{m2}/exact.zim")],
        };

        let size = download_zim_inner(&client, &meta, &dest, false, &cancel, |_| {}, true)
            .await
            .unwrap();
        assert_eq!(size, payload.len() as u64);
        assert_eq!(std::fs::read(&dest).unwrap(), payload);

        let _ = h1.await;
        let _ = h2.await;
        let _ = std::fs::remove_dir_all(&dir);
    }
}
