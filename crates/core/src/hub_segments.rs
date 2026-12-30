//! Parallel (segmented) downloads of large files over several HTTP range requests.
//!
//! A single stream from the Hugging Face CDN often runs well below the connection's speed;
//! fetching a few ranges at once fills it. The `.part` file is sized up front and each range is
//! written at its offset. A sidecar `<file>.part.segments` lists the byte ranges written so far,
//! so a pause, crash or failed range resumes where each range stopped. Servers that ignore
//! `Range` make the caller fall back to the single-stream download.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context, bail};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncSeekExt, AsyncWriteExt};

/// Files at least this large download over several connections.
pub const PARALLEL_MIN_BYTES: u64 = 256 << 20;
/// Bytes per range request.
pub const SEGMENT_BYTES: u64 = 64 << 20;
/// Connections used by default, and the most allowed.
pub const DEFAULT_CONNECTIONS: usize = 4;
pub const MAX_CONNECTIONS: usize = 8;

const MAX_ATTEMPTS: usize = 4;
const STALL: Duration = Duration::from_secs(60);
const PROGRESS_EVERY: Duration = Duration::from_millis(250);

/// Where the written ranges of `part` are recorded.
pub fn segments_path(part: &Path) -> PathBuf {
    let mut name = part.as_os_str().to_os_string();
    name.push(".segments");
    PathBuf::from(name)
}

/// Sorted, non-overlapping, non-adjacent half-open byte ranges written to the `.part` file.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SegmentMap {
    /// Total file size the ranges belong to.
    size: u64,
    ranges: Vec<(u64, u64)>,
}

impl SegmentMap {
    pub fn new(size: u64) -> Self {
        Self {
            size,
            ranges: Vec::new(),
        }
    }

    /// A map for a single-stream `.part` file holding the first `len` bytes.
    pub fn from_prefix(size: u64, len: u64) -> Self {
        let mut map = Self::new(size);
        map.insert(0, len.min(size));
        map
    }

    /// Records `start..end` as written.
    pub fn insert(&mut self, start: u64, end: u64) {
        let end = end.min(self.size);
        if start >= end {
            return;
        }
        self.ranges.push((start, end));
        self.ranges.sort_unstable();
        let mut merged: Vec<(u64, u64)> = Vec::with_capacity(self.ranges.len());
        for &(s, e) in &self.ranges {
            match merged.last_mut() {
                Some(last) if s <= last.1 => last.1 = last.1.max(e),
                _ => merged.push((s, e)),
            }
        }
        self.ranges = merged;
    }

    /// Bytes written.
    pub fn covered(&self) -> u64 {
        self.ranges.iter().map(|(s, e)| e - s).sum()
    }

    pub fn is_complete(&self) -> bool {
        self.ranges.first() == Some(&(0, self.size)) || self.size == 0
    }

    /// Length of the written run starting at byte 0.
    pub fn prefix_len(&self) -> u64 {
        match self.ranges.first() {
            Some(&(0, e)) => e,
            _ => 0,
        }
    }

    /// The unwritten ranges, split into requests of at most `chunk` bytes.
    pub fn gaps(&self, chunk: u64) -> Vec<(u64, u64)> {
        let chunk = chunk.max(1);
        let mut out = Vec::new();
        let mut cursor = 0;
        let mut push = |from: u64, to: u64| {
            let mut s = from;
            while s < to {
                let e = (s + chunk).min(to);
                out.push((s, e));
                s = e;
            }
        };
        for &(s, e) in &self.ranges {
            push(cursor, s);
            cursor = e;
        }
        push(cursor, self.size);
        out
    }

    fn load(path: &Path, size: u64) -> Option<Self> {
        let map: Self = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
        let valid = map.size == size
            && map.ranges.iter().all(|&(s, e)| s < e && e <= size)
            && map.ranges.windows(2).all(|w| w[0].1 < w[1].0);
        valid.then_some(map)
    }

    async fn save(&self, path: &Path) -> anyhow::Result<()> {
        tokio::fs::write(path, serde_json::to_vec(self)?)
            .await
            .with_context(|| format!("saving {}", path.display()))
    }
}

/// Bytes of a `size`-byte download already in `part`: the recorded ranges of a segmented
/// `.part` (which is pre-sized, so its length says nothing), else the file's length.
pub fn written_bytes(part: &Path, size: u64) -> u64 {
    let sidecar = segments_path(part);
    match SegmentMap::load(&sidecar, size) {
        Some(map) => map.covered(),
        None if sidecar.exists() => 0,
        None => std::fs::metadata(part).map_or(0, |m| m.len()),
    }
}

/// Turns a segmented `.part` back into a single-stream one (its written prefix), for when the
/// download continues over one connection. Returns the prefix length.
pub async fn convert_to_single_stream(part: &Path, size: u64) -> anyhow::Result<u64> {
    let sidecar = segments_path(part);
    let Some(map) = SegmentMap::load(&sidecar, size) else {
        // No valid map: the `.part` content can't be trusted past what's known.
        if tokio::fs::try_exists(&sidecar).await.unwrap_or(false) {
            let _ = tokio::fs::remove_file(part).await;
            let _ = tokio::fs::remove_file(&sidecar).await;
            return Ok(0);
        }
        return Ok(tokio::fs::metadata(part).await.map(|m| m.len()).unwrap_or(0));
    };
    let prefix = map.prefix_len();
    if let Ok(file) = tokio::fs::OpenOptions::new().write(true).open(part).await {
        file.set_len(prefix).await?;
    }
    tokio::fs::remove_file(&sidecar).await?;
    Ok(prefix)
}

/// How a segmented download ended.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Every byte is in the `.part` file (not yet checksummed).
    Complete,
    /// The server doesn't serve byte ranges; nothing was changed beyond the sidecar.
    RangesUnsupported,
}

struct RangeResult {
    start: u64,
    /// End of the bytes written from `start` (may fall short of the range on error).
    written_to: u64,
    error: Option<anyhow::Error>,
}

/// Checks a `206` reply covers exactly `start..=last` of a `size`-byte file.
fn range_reply_matches(
    status: reqwest::StatusCode,
    content_range: Option<&str>,
    start: u64,
    last: u64,
    size: u64,
) -> bool {
    status == reqwest::StatusCode::PARTIAL_CONTENT
        && content_range.is_some_and(|v| v.trim() == format!("bytes {start}-{last}/{size}"))
}

/// Fetches `start..end` into `part`, retrying transient failures from where it stopped.
#[allow(clippy::too_many_arguments)]
async fn fetch_range<G>(
    get: G,
    url: Arc<str>,
    part: Arc<Path>,
    start: u64,
    end: u64,
    size: u64,
    cancel: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    written: Arc<AtomicU64>,
) -> RangeResult
where
    G: Fn(&str) -> reqwest::RequestBuilder,
{
    let mut pos = start;
    let result: anyhow::Result<()> = async {
        let mut attempt = 0usize;
        loop {
            attempt += 1;
            if cancel.load(Ordering::Relaxed) {
                bail!("download cancelled");
            }
            if stop.load(Ordering::Relaxed) {
                bail!("stopped after another range failed");
            }
            let backoff = Duration::from_secs(1u64 << (attempt - 1).min(4));
            let response = match get(&url)
                .header(reqwest::header::RANGE, format!("bytes={pos}-{}", end - 1))
                .send()
                .await
            {
                Ok(r) => r,
                Err(e) if attempt < MAX_ATTEMPTS && (e.is_timeout() || e.is_connect() || e.is_body()) => {
                    tokio::time::sleep(backoff).await;
                    continue;
                }
                Err(e) => return Err(e.into()),
            };
            if response.status().is_server_error() && attempt < MAX_ATTEMPTS {
                tokio::time::sleep(backoff).await;
                continue;
            }
            let content_range = response
                .headers()
                .get(reqwest::header::CONTENT_RANGE)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string);
            if !range_reply_matches(response.status(), content_range.as_deref(), pos, end - 1, size) {
                bail!(
                    "unexpected reply to a range request: HTTP {} {:?}",
                    response.status(),
                    content_range
                );
            }
            let mut out = tokio::fs::OpenOptions::new().write(true).open(&*part).await?;
            out.seek(std::io::SeekFrom::Start(pos)).await?;
            let mut stream = response.bytes_stream();
            let mut last_chunk = tokio::time::Instant::now();
            let mut retry = false;
            loop {
                if cancel.load(Ordering::Relaxed) || stop.load(Ordering::Relaxed) {
                    out.flush().await?;
                    bail!("download cancelled");
                }
                let next = match tokio::time::timeout(Duration::from_millis(500), stream.next()).await {
                    Ok(item) => item,
                    Err(_) if last_chunk.elapsed() >= STALL => {
                        if attempt < MAX_ATTEMPTS {
                            retry = true;
                            break;
                        }
                        out.flush().await?;
                        bail!("range {pos}-{end} stalled for {}s", STALL.as_secs());
                    }
                    Err(_) => continue,
                };
                let Some(chunk) = next else { break };
                last_chunk = tokio::time::Instant::now();
                let chunk = match chunk {
                    Ok(c) => c,
                    Err(_) if attempt < MAX_ATTEMPTS => {
                        retry = true;
                        break;
                    }
                    Err(e) => {
                        out.flush().await?;
                        return Err(e.into());
                    }
                };
                let len = chunk.len() as u64;
                if pos + len > end {
                    out.flush().await?;
                    bail!("server sent more than the requested range");
                }
                out.write_all(&chunk).await?;
                pos += len;
                written.fetch_add(len, Ordering::Relaxed);
            }
            out.flush().await?;
            if pos >= end {
                return Ok(());
            }
            // The stream ended early or stalled: continue from `pos`.
            if retry || attempt < MAX_ATTEMPTS {
                tokio::time::sleep(backoff).await;
                continue;
            }
            bail!("range {start}-{end} ended after {} bytes", pos - start);
        }
    }
    .await;
    RangeResult {
        start,
        written_to: pos,
        error: result.err(),
    }
}

/// Downloads `url` (a `size`-byte file) into `part` over up to `connections` range requests,
/// continuing from the ranges recorded beside it. `get` builds an authenticated GET request.
pub async fn download<G>(
    get: G,
    url: &str,
    part: &Path,
    size: u64,
    connections: usize,
    cancel: &Arc<AtomicBool>,
    progress: &mut impl FnMut(u64),
) -> anyhow::Result<Outcome>
where
    G: Fn(&str) -> reqwest::RequestBuilder + Clone,
{
    download_in_segments(get, url, part, size, connections, SEGMENT_BYTES, cancel, progress).await
}

#[allow(clippy::too_many_arguments)]
async fn download_in_segments<G>(
    get: G,
    url: &str,
    part: &Path,
    size: u64,
    connections: usize,
    segment: u64,
    cancel: &Arc<AtomicBool>,
    progress: &mut impl FnMut(u64),
) -> anyhow::Result<Outcome>
where
    G: Fn(&str) -> reqwest::RequestBuilder + Clone,
{
    let sidecar = segments_path(part);
    let mut map = match SegmentMap::load(&sidecar, size) {
        Some(map) => map,
        None => {
            // A single-stream `.part` (or none): its bytes are the written prefix.
            let len = tokio::fs::metadata(part).await.map(|m| m.len()).unwrap_or(0);
            let had_sidecar = tokio::fs::try_exists(&sidecar).await.unwrap_or(false);
            SegmentMap::from_prefix(size, if had_sidecar { 0 } else { len })
        }
    };
    progress(map.covered());
    if map.is_complete() {
        let _ = tokio::fs::remove_file(&sidecar).await;
        return Ok(Outcome::Complete);
    }

    // Does the server serve ranges? Ask for one byte of the first gap before touching the file.
    let first = map.gaps(segment)[0].0;
    let probe = get(url)
        .header(reqwest::header::RANGE, format!("bytes={first}-{first}"))
        .send()
        .await?;
    let probe_range = probe
        .headers()
        .get(reqwest::header::CONTENT_RANGE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    if !range_reply_matches(probe.status(), probe_range.as_deref(), first, first, size) {
        if probe.status().is_client_error() || probe.status().is_server_error() {
            probe.error_for_status()?;
        }
        return Ok(Outcome::RangesUnsupported);
    }
    drop(probe);

    {
        let file = tokio::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(part)
            .await?;
        if file.metadata().await?.len() != size {
            file.set_len(size).await?;
        }
    }
    map.save(&sidecar).await?;

    let url: Arc<str> = Arc::from(url);
    let part_arc: Arc<Path> = Arc::from(part);
    let stop = Arc::new(AtomicBool::new(false));
    let written = Arc::new(AtomicU64::new(map.covered()));
    let ranges = map.gaps(segment);
    let mut results = futures_util::stream::iter(ranges.into_iter().map(|(s, e)| {
        fetch_range(
            get.clone(),
            url.clone(),
            part_arc.clone(),
            s,
            e,
            size,
            cancel.clone(),
            stop.clone(),
            written.clone(),
        )
    }))
    .buffer_unordered(connections.clamp(1, MAX_CONNECTIONS));

    let mut tick = tokio::time::interval(PROGRESS_EVERY);
    let mut first_error: Option<anyhow::Error> = None;
    loop {
        tokio::select! {
            next = results.next() => {
                let Some(r) = next else { break };
                map.insert(r.start, r.written_to);
                map.save(&sidecar).await?;
                if let Some(e) = r.error {
                    stop.store(true, Ordering::Relaxed);
                    first_error.get_or_insert(e);
                }
            }
            _ = tick.tick() => progress(written.load(Ordering::Relaxed)),
        }
    }
    progress(map.covered());
    if cancel.load(Ordering::Relaxed) {
        bail!("download cancelled");
    }
    if let Some(e) = first_error {
        return Err(e);
    }
    if !map.is_complete() {
        bail!("download ended with {} of {size} bytes", map.covered());
    }
    let _ = tokio::fs::remove_file(&sidecar).await;
    Ok(Outcome::Complete)
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// Serves `body` over HTTP/1.1, honoring single `Range: bytes=a-b` requests unless
    /// `ranges` is false. Each connection serves one request.
    pub(crate) async fn serve(body: Arc<Vec<u8>>, ranges: bool) -> (String, Arc<AtomicU64>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let requests = Arc::new(AtomicU64::new(0));
        let counter = requests.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { break };
                let body = body.clone();
                counter.fetch_add(1, Ordering::Relaxed);
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).to_lowercase();
                    let range = req
                        .lines()
                        .find_map(|l| l.strip_prefix("range: bytes="))
                        .and_then(|r| {
                            let (a, b) = r.trim().split_once('-')?;
                            Some((a.parse::<usize>().ok()?, b.parse::<usize>().ok()?))
                        });
                    let (head, slice) = match range.filter(|_| ranges) {
                        Some((a, b)) => (
                            format!(
                                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {a}-{b}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                body.len(),
                                b - a + 1
                            ),
                            body[a..=b].to_vec(),
                        ),
                        None => (
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                body.len()
                            ),
                            body.to_vec(),
                        ),
                    };
                    let _ = sock.write_all(head.as_bytes()).await;
                    let _ = sock.write_all(&slice).await;
                    let _ = sock.shutdown().await;
                });
            }
        });
        (format!("http://{addr}/file.bin"), requests)
    }

    pub(crate) fn payload(len: usize) -> Arc<Vec<u8>> {
        Arc::new((0..len).map(|i| (i * 31 % 251) as u8).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{payload, serve};
    use super::*;

    #[test]
    fn segment_map_merges_and_finds_gaps() {
        let mut m = SegmentMap::new(100);
        m.insert(10, 20);
        m.insert(30, 40);
        m.insert(20, 30);
        assert_eq!(m.ranges, vec![(10, 40)]);
        assert_eq!(m.covered(), 30);
        assert_eq!(m.prefix_len(), 0);
        assert_eq!(m.gaps(25), vec![(0, 10), (40, 65), (65, 90), (90, 100)]);
        m.insert(0, 10);
        m.insert(90, 200);
        assert_eq!(m.prefix_len(), 40);
        assert_eq!(m.gaps(100), vec![(40, 90)]);
        m.insert(40, 90);
        assert!(m.is_complete());
        assert!(m.gaps(10).is_empty());
        assert_eq!(SegmentMap::from_prefix(10, 4).gaps(100), vec![(4, 10)]);
    }

    fn temp_part(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("sv-segments-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("file.bin.part")
    }

    #[tokio::test]
    async fn downloads_in_parallel_ranges_and_resumes_from_the_sidecar() {
        // Many small ranges over four connections.
        let body = payload(64 * 1024 + 123);
        let (url, requests) = serve(body.clone(), true).await;
        let client = reqwest::Client::new();
        let get = move |u: &str| client.get(u);
        let part = temp_part("parallel");
        // Pretend an earlier run wrote one range in the middle and the start.
        let size = body.len() as u64;
        std::fs::write(&part, vec![0u8; body.len()]).unwrap();
        {
            use std::io::{Seek, SeekFrom, Write};
            let mut f = std::fs::OpenOptions::new().write(true).open(&part).unwrap();
            f.write_all(&body[..1000]).unwrap();
            f.seek(SeekFrom::Start(5000)).unwrap();
            f.write_all(&body[5000..9000]).unwrap();
        }
        let mut map = SegmentMap::new(size);
        map.insert(0, 1000);
        map.insert(5000, 9000);
        std::fs::write(segments_path(&part), serde_json::to_vec(&map).unwrap()).unwrap();

        let cancel = Arc::new(AtomicBool::new(false));
        let mut last = 0;
        let outcome =
            download_in_segments(get, &url, &part, size, 4, 4096, &cancel, &mut |n| last = n)
                .await
                .unwrap();
        assert_eq!(outcome, Outcome::Complete);
        // The probe plus one request per missing 4 KiB range (written ranges aren't refetched).
        let missing = SegmentMap {
            size,
            ranges: vec![(0, 1000), (5000, 9000)],
        }
        .gaps(4096)
        .len() as u64;
        assert_eq!(requests.load(Ordering::Relaxed), missing + 1);
        assert_eq!(last, size);
        assert_eq!(std::fs::read(&part).unwrap(), *body);
        assert!(!segments_path(&part).exists());
        let _ = std::fs::remove_dir_all(part.parent().unwrap());
    }

    #[tokio::test]
    async fn reports_servers_that_ignore_ranges_without_touching_the_part() {
        let body = payload(10_000);
        let (url, _) = serve(body.clone(), false).await;
        let client = reqwest::Client::new();
        let part = temp_part("noranges");
        std::fs::write(&part, &body[..100]).unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let outcome = download(
            move |u: &str| client.get(u),
            &url,
            &part,
            body.len() as u64,
            4,
            &cancel,
            &mut |_| {},
        )
        .await
        .unwrap();
        assert_eq!(outcome, Outcome::RangesUnsupported);
        assert_eq!(std::fs::read(&part).unwrap(), body[..100].to_vec());
        let _ = std::fs::remove_dir_all(part.parent().unwrap());
    }

    #[tokio::test]
    async fn converts_a_segmented_part_back_to_its_prefix() {
        let part = temp_part("convert");
        std::fs::write(&part, vec![7u8; 100]).unwrap();
        let mut map = SegmentMap::new(100);
        map.insert(0, 30);
        map.insert(50, 60);
        std::fs::write(segments_path(&part), serde_json::to_vec(&map).unwrap()).unwrap();
        assert_eq!(convert_to_single_stream(&part, 100).await.unwrap(), 30);
        assert_eq!(std::fs::metadata(&part).unwrap().len(), 30);
        assert!(!segments_path(&part).exists());
        // A sidecar that doesn't match the file drops the untrusted part.
        std::fs::write(segments_path(&part), b"{\"size\":5,\"ranges\":[]}").unwrap();
        assert_eq!(convert_to_single_stream(&part, 100).await.unwrap(), 0);
        assert!(!part.exists());
        let _ = std::fs::remove_dir_all(part.parent().unwrap());
    }
}
