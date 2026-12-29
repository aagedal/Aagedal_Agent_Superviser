//! Offline Kiwix ZIM knowledge libraries: curated catalog, OPDS discovery, resumable
//! SHA-256-verified downloads, version management, staleness/update notifications, and
//! supervised `kiwix-serve` search + Markdown article reading.

pub mod download;
pub mod html;
pub mod opds;
pub mod packs;
pub mod server;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};

pub use download::{DownloadProgress, download_zim};
pub use html::{DEFAULT_MAX_CHARS, ExtractedArticle, html_to_markdown};
pub use opds::{
    DEFAULT_OPDS_ENDPOINT, KiwixCatalogClient, Metalink, RemoteLibrary, SearchHit, SearchResponse,
    library_key, release_tag_from_iso, sanitize_key, validate_zim_filename,
};
pub use packs::{
    CURATED_GUIDE_PACKS, CuratedGuidePack, ExtractStats, GuidePackIndex, IndexedGuide,
    InstalledGuidePack, PACK_BOOK_PREFIX, PackSearchHit, PackUpdateStatus, RemoteGuidePack,
    check_pack_update, curated_guide_pack, download_and_extract_pack, extract_markdown_tar_gz,
    extract_skill_repo_tar_gz, github_http_client, pack_book_id, resolve_github_pack,
    strip_pack_book_id,
};
pub use server::{
    ArticleContent, KIWIX_BINARY_ENV, KIWIX_BUNDLED_FOLDER, KiwixClient, KiwixRuntimeInfo,
    KiwixServer, KiwixServerConfig, bundled_kiwix_serve, ensure_kiwix_serve, find_kiwix_serve,
    kiwix_auto_install_supported, managed_kiwix_serve, resolve_kiwix_serve,
    resolve_kiwix_serve_with_paths,
};

use crate::paths::{self, Paths};

/// Default staleness threshold: suggest updates when an installed library is older than 90 days
/// (~3 months).
pub const DEFAULT_STALE_AFTER_DAYS: u32 = 90;

/// Suggested UI presets for the staleness notification threshold (`None` = Never).
pub const STALE_THRESHOLD_PRESETS_DAYS: &[Option<u32>] = &[
    Some(30),
    Some(90),
    Some(180),
    Some(365),
    None,
];

/// Grouping for curated starter libraries shown in Settings → Knowledge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CuratedCategory {
    GeneralKnowledge,
    DeveloperDocs,
}

/// A starter offline knowledge library resolved dynamically against Kiwix's OPDS v2 catalog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CuratedLibrary {
    pub name: &'static str,
    pub flavour: &'static str,
    pub title: &'static str,
    pub tagline: &'static str,
    pub category: CuratedCategory,
    /// Approximate download size in MB (used as a UI hint before live OPDS metadata is fetched).
    pub approx_size_mb: u64,
    /// Highlighted as a good default pick for most Macs.
    pub recommended: bool,
}

impl CuratedLibrary {
    pub fn key(&self) -> String {
        library_key(self.name, self.flavour)
    }
}

/// Hand-picked starter libraries verified against `library.kiwix.org/catalog/v2/entries`.
pub const CURATED_LIBRARIES: &[CuratedLibrary] = &[
    CuratedLibrary {
        name: "wikipedia_en_top",
        flavour: "mini",
        title: "Best of Wikipedia (Mini)",
        tagline: "Top 50,000 English Wikipedia articles (intro sections only) — fast, compact starter",
        category: CuratedCategory::GeneralKnowledge,
        approx_size_mb: 300,
        recommended: true,
    },
    CuratedLibrary {
        name: "wikipedia_en-simple_all",
        flavour: "nopic",
        title: "Simple English Wikipedia",
        tagline: "Complete Simple English Wikipedia, full text without images",
        category: CuratedCategory::GeneralKnowledge,
        approx_size_mb: 1_100,
        recommended: false,
    },
    CuratedLibrary {
        name: "wikipedia_en_top",
        flavour: "nopic",
        title: "Best of Wikipedia (Full text)",
        tagline: "Top 50,000 English Wikipedia articles, full text without images",
        category: CuratedCategory::GeneralKnowledge,
        approx_size_mb: 2_750,
        recommended: true,
    },
    CuratedLibrary {
        name: "wikipedia_en_all",
        flavour: "mini",
        title: "English Wikipedia (Mini)",
        tagline: "All English Wikipedia articles (lead/summary sections)",
        category: CuratedCategory::GeneralKnowledge,
        approx_size_mb: 14_400,
        recommended: false,
    },
    CuratedLibrary {
        name: "wikipedia_en_all",
        flavour: "nopic",
        title: "English Wikipedia (Full text)",
        tagline: "Complete English Wikipedia, full text without images",
        category: CuratedCategory::GeneralKnowledge,
        approx_size_mb: 52_700,
        recommended: false,
    },
    CuratedLibrary {
        name: "developer.mozilla.org_en_all",
        flavour: "",
        title: "MDN Web Docs",
        tagline: "HTML, CSS, JavaScript, and Web APIs reference",
        category: CuratedCategory::DeveloperDocs,
        approx_size_mb: 590,
        recommended: true,
    },
    CuratedLibrary {
        name: "devdocs_en_rust",
        flavour: "",
        title: "Rust Docs (DevDocs)",
        tagline: "Rust standard library and language reference",
        category: CuratedCategory::DeveloperDocs,
        approx_size_mb: 6,
        recommended: true,
    },
    CuratedLibrary {
        name: "devdocs_en_python",
        flavour: "",
        title: "Python Docs (DevDocs)",
        tagline: "Python standard library and language reference",
        category: CuratedCategory::DeveloperDocs,
        approx_size_mb: 5,
        recommended: true,
    },
    CuratedLibrary {
        name: "devdocs_en_javascript",
        flavour: "",
        title: "JavaScript Docs (DevDocs)",
        tagline: "ECMAScript and JavaScript API reference",
        category: CuratedCategory::DeveloperDocs,
        approx_size_mb: 3,
        recommended: false,
    },
    CuratedLibrary {
        name: "archlinux_en_all",
        flavour: "maxi",
        title: "ArchWiki",
        tagline: "Deep Linux administration, networking, and tooling reference",
        category: CuratedCategory::DeveloperDocs,
        approx_size_mb: 38,
        recommended: false,
    },
];

/// User-configurable preferences for offline knowledge library updates and retention.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct KnowledgeSettings {
    /// Suggest an update when an installed library's release date is older than this many days.
    /// `None` disables staleness notifications.
    pub stale_after_days: Option<u32>,
    /// Keep older downloaded `.zim` snapshots on disk when updating a library instead of
    /// deleting the superseded snapshot after verification. Off by default to avoid silently
    /// doubling disk usage on large archives such as full Wikipedia.
    pub keep_old_versions: bool,
    /// Periodically check Kiwix OPDS for newer releases when online.
    pub auto_check_updates: bool,
}

impl Default for KnowledgeSettings {
    fn default() -> Self {
        Self {
            stale_after_days: Some(DEFAULT_STALE_AFTER_DAYS),
            keep_old_versions: false,
            auto_check_updates: true,
        }
    }
}

/// One downloaded or imported `.zim` snapshot of a library.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotRecord {
    /// Unique identifier for this snapshot within its library (typically its release tag such as
    /// `"2026-09-14"`, disambiguated if two snapshots share the same date).
    pub id: String,
    pub filename: String,
    pub path: PathBuf,
    /// Content release timestamp from Kiwix OPDS / ZIM metadata (ISO 8601 UTC).
    pub released_at: Option<String>,
    /// Unix timestamp (seconds) when this snapshot was downloaded or imported.
    pub downloaded_at_secs: u64,
    pub size_bytes: u64,
    pub sha256: Option<String>,
    /// Only one snapshot per library is active at a time so `kiwix-serve` never returns duplicate
    /// hits across snapshots of the same encyclopedia.
    pub active: bool,
    /// `true` for app-managed files inside `<data>/knowledge/`; `false` for externally linked
    /// `.zim` files (which are never deleted from disk by the app).
    #[serde(default = "default_true")]
    pub managed: bool,
}

fn default_true() -> bool {
    true
}

impl SnapshotRecord {
    /// Age of this snapshot in whole days relative to `now_secs`, preferring `released_at`
    /// (actual content date) and falling back to `downloaded_at_secs`.
    pub fn age_days(&self, now_secs: u64) -> Option<u32> {
        let origin = self
            .released_at
            .as_deref()
            .and_then(parse_iso_date_secs)
            .or((self.downloaded_at_secs > 0).then_some(self.downloaded_at_secs))?;
        let elapsed_secs = now_secs.saturating_sub(origin);
        Some((elapsed_secs / 86_400) as u32)
    }

    /// Returns `true` if this snapshot exceeds the user's configured staleness threshold.
    pub fn is_stale(&self, settings: &KnowledgeSettings, now_secs: u64) -> bool {
        let Some(limit_days) = settings.stale_after_days else {
            return false;
        };
        self.age_days(now_secs).is_some_and(|days| days >= limit_days)
    }
}

/// An installed offline knowledge library (which may hold one active snapshot and optional
/// archived older snapshots when `keep_old_versions` is enabled).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstalledLibrary {
    pub key: String,
    pub name: String,
    pub flavour: String,
    pub title: String,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub language: String,
    #[serde(default)]
    pub category: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub snapshots: Vec<SnapshotRecord>,
}

impl InstalledLibrary {
    pub fn active_snapshot(&self) -> Option<&SnapshotRecord> {
        self.snapshots.iter().find(|s| s.active)
    }

    pub fn archived_snapshots(&self) -> Vec<&SnapshotRecord> {
        self.snapshots.iter().filter(|s| !s.active).collect()
    }

    /// Total disk bytes occupied by non-active archived snapshots of this library.
    pub fn archived_bytes(&self) -> u64 {
        self.snapshots
            .iter()
            .filter(|s| !s.active && s.managed)
            .map(|s| s.size_bytes)
            .sum()
    }

    /// Total disk bytes across all managed snapshots of this library.
    pub fn total_bytes(&self) -> u64 {
        self.snapshots
            .iter()
            .filter(|s| s.managed)
            .map(|s| s.size_bytes)
            .sum()
    }
}

/// Staging payload produced by [`KnowledgeStore::prepare_local_zim_import`] outside any store lock.
#[derive(Debug, Clone)]
pub struct PreparedLocalZimImport {
    key: String,
    inferred_name: String,
    title: String,
    release_tag: String,
    filename: String,
    final_path: PathBuf,
    released_at: Option<String>,
    size_bytes: u64,
    managed: bool,
}

/// Persisted contents of `<data>/knowledge/state.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct KnowledgeState {
    pub settings: KnowledgeSettings,
    pub libraries: Vec<InstalledLibrary>,
    /// Installed offline Agent Guide / Skill Packs (curated GitHub Markdown packs or linked folders).
    pub packs: Vec<InstalledGuidePack>,
    pub last_update_check_secs: u64,
}

/// Result of checking whether a library update fits on disk alongside the existing copy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DiskSwapPlan {
    /// Enough free space to download the new copy alongside the old one, verify it, swap, and
    /// then remove the old copy if `keep_old_versions` is false.
    FitsAlongside { free_bytes: u64, needed_bytes: u64 },
    /// Not enough space to hold both copies simultaneously, but removing the old managed copy
    /// first frees enough space to download the update (relevant for large 50+ GB ZIMs).
    NeedsDeleteFirst {
        old_bytes: u64,
        free_bytes: u64,
        needed_bytes: u64,
    },
    /// Even removing the existing copy would not free enough disk space.
    InsufficientSpace { free_bytes: u64, needed_bytes: u64 },
}

/// Per-library outcome of an update/staleness check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum LibraryUpdateStatus {
    UpToDate {
        key: String,
        age_days: Option<u32>,
    },
    UpdateAvailable {
        key: String,
        title: String,
        installed_released_at: Option<String>,
        age_days: Option<u32>,
        /// `true` when the installed snapshot is also past `settings.stale_after_days`.
        past_threshold: bool,
        latest: Box<RemoteLibrary>,
    },
    /// Could not reach Kiwix OPDS (e.g. offline), but the installed snapshot is past the user's
    /// configured staleness threshold.
    AgingOffline {
        key: String,
        title: String,
        installed_released_at: Option<String>,
        age_days: u32,
    },
}

/// A downloaded and verified remote ZIM archive ready to be committed into [`KnowledgeStore`].
///
/// Split from [`KnowledgeStore::commit_downloaded_remote`] so callers can perform multi-GB
/// downloads without holding a store lock or stale in-memory snapshot across the download.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadedRemote {
    pub remote: RemoteLibrary,
    pub key: String,
    pub release_tag: String,
    pub filename: String,
    pub path: PathBuf,
    pub size_bytes: u64,
    pub sha256: Option<String>,
    pub downloaded_at_secs: u64,
}

/// Result of installing or updating a snapshot via [`KnowledgeStore`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallOutcome {
    pub key: String,
    pub snapshot: SnapshotRecord,
    /// Number of superseded managed snapshots deleted (0 when `keep_old_versions` is true).
    pub removed_old_count: usize,
    pub reclaimed_bytes: u64,
}

/// Manages persisted offline ZIM libraries, version retention, disk-space planning, and updates.
pub struct KnowledgeStore {
    paths: Paths,
    pub state: KnowledgeState,
}

impl KnowledgeStore {
    pub fn load(paths: &Paths) -> Self {
        let state = std::fs::read_to_string(paths.knowledge_state())
            .ok()
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default();
        Self {
            paths: paths.clone(),
            state,
        }
    }

    pub fn save(&self) -> anyhow::Result<()> {
        let json = serde_json::to_vec_pretty(&self.state)?;
        paths::write_private(&self.paths.knowledge_state(), &json)
            .context("saving knowledge/state.json")
    }

    pub fn settings(&self) -> &KnowledgeSettings {
        &self.state.settings
    }

    pub fn settings_mut(&mut self) -> &mut KnowledgeSettings {
        &mut self.state.settings
    }

    pub fn libraries(&self) -> &[InstalledLibrary] {
        &self.state.libraries
    }

    pub fn library(&self, key: &str) -> Option<&InstalledLibrary> {
        self.state.libraries.iter().find(|l| l.key == key)
    }

    pub fn packs(&self) -> &[InstalledGuidePack] {
        &self.state.packs
    }

    pub fn pack(&self, key: &str) -> Option<&InstalledGuidePack> {
        self.state.packs.iter().find(|p| p.key == key)
    }

    /// Enabled guide packs whose on-disk directory still exists.
    pub fn active_packs(&self) -> Vec<InstalledGuidePack> {
        self.state
            .packs
            .iter()
            .filter(|p| p.enabled && p.path.is_dir())
            .cloned()
            .collect()
    }

    /// Registers or replaces an installed guide pack and persists `knowledge/state.json`.
    pub fn register_pack(&mut self, pack: InstalledGuidePack) -> anyhow::Result<InstalledGuidePack> {
        let key = pack.key.clone();
        if let Some(existing) = self.state.packs.iter_mut().find(|p| p.key == key) {
            let preserve_enabled = existing.enabled;
            *existing = pack.clone();
            existing.enabled = preserve_enabled;
        } else {
            self.state.packs.push(pack.clone());
        }
        self.save()?;
        Ok(self.pack(&key).cloned().unwrap_or(pack))
    }

    /// Links a local directory of Markdown guides as an offline Agent Guide Pack (`managed = false`).
    pub fn import_local_pack(
        &mut self,
        source_dir: &Path,
        title_override: Option<&str>,
    ) -> anyhow::Result<InstalledGuidePack> {
        if !source_dir.is_dir() {
            bail!("Guide folder does not exist: {}", source_dir.display());
        }
        let canon = std::fs::canonicalize(source_dir).unwrap_or_else(|_| source_dir.to_path_buf());
        let folder_name = canon
            .file_name()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("local-guides");
        let base_key = sanitize_key(folder_name);
        let key = self.unique_local_pack_key(&base_key, &canon);
        let title = title_override
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .unwrap_or_else(|| folder_name.replace(['-', '_'], " "));

        let index = GuidePackIndex::load_dir(&key, &title, &canon)?;
        if index.is_empty() {
            bail!(
                "No Markdown (.md) guides found in {}",
                canon.display()
            );
        }
        let pack = InstalledGuidePack {
            key,
            title,
            summary: format!("Local Markdown folder ({})", canon.display()),
            topic_hint: String::new(),
            source_repo: None,
            version: None,
            released_at: None,
            downloaded_at_secs: now_unix_secs(),
            path: canon,
            guide_count: index.len(),
            size_bytes: index.total_bytes(),
            sha256: None,
            enabled: true,
            managed: false,
        };
        self.register_pack(pack)
    }

    /// Enables or disables an installed guide pack without removing its files.
    pub fn set_pack_enabled(&mut self, key: &str, enabled: bool) -> anyhow::Result<()> {
        let pack = self
            .state
            .packs
            .iter_mut()
            .find(|p| p.key == key)
            .with_context(|| format!("guide pack not found: {key}"))?;
        pack.enabled = enabled;
        self.save()
    }

    /// Removes a guide pack from the store's metadata and persists state, returning
    /// `(reclaimed_bytes, dir_to_delete_if_managed)` so callers can perform directory deletion
    /// without holding any store mutex.
    pub fn detach_pack(&mut self, key: &str) -> anyhow::Result<(u64, Option<PathBuf>)> {
        let idx = self
            .state
            .packs
            .iter()
            .position(|p| p.key == key)
            .with_context(|| format!("guide pack not found: {key}"))?;
        let pack = self.state.packs.remove(idx);
        let mut dir_to_remove = None;
        let reclaimed = if pack.managed {
            let root = self.paths.knowledge_packs_dir();
            if let (Ok(canon_root), Ok(canon_pack)) = (
                std::fs::canonicalize(&root),
                std::fs::canonicalize(&pack.path),
            ) && canon_pack.starts_with(&canon_root)
                && canon_pack != canon_root
            {
                dir_to_remove = Some(canon_pack);
            }
            pack.size_bytes
        } else {
            0
        };
        self.save()?;
        Ok((reclaimed, dir_to_remove))
    }

    /// Removes a guide pack from the store; deletes its directory on disk only if `managed == true`
    /// and strictly inside `<data>/knowledge/packs/`.
    pub fn delete_pack(&mut self, key: &str) -> anyhow::Result<u64> {
        let (reclaimed, dir_to_remove) = self.detach_pack(key)?;
        if let Some(dir) = dir_to_remove {
            let _ = std::fs::remove_dir_all(&dir);
        }
        Ok(reclaimed)
    }

    /// Destination path for a managed snapshot: `<data>/knowledge/<key>/<release_tag>/<filename>`.
    pub fn snapshot_dest_path(&self, key: &str, release_tag: &str, filename: &str) -> PathBuf {
        snapshot_dest_path_for(&self.paths, key, release_tag, filename)
    }

    /// Returns existing `.zim` file paths for every enabled library's single active snapshot,
    /// ready to pass to [`KiwixServer`].
    pub fn active_zim_paths(&self) -> Vec<PathBuf> {
        let mut out = Vec::new();
        for lib in &self.state.libraries {
            if !lib.enabled {
                continue;
            }
            if let Some(snap) = lib.active_snapshot()
                && snap.path.is_file()
            {
                out.push(snap.path.clone());
            }
        }
        out
    }

    /// Plans whether an update of `incoming_bytes` for `key` fits alongside the existing copy or
    /// requires removing old managed snapshots first.
    ///
    /// `needed_bytes` includes the same spare margin `download_zim` insists on, so a
    /// delete-first plan never removes the old copy only for the download to refuse to start.
    pub fn plan_update_disk_space(
        &self,
        key: &str,
        incoming_bytes: u64,
        free_bytes: u64,
    ) -> DiskSwapPlan {
        let needed_bytes = incoming_bytes.saturating_add(download::SPARE_DISK_BYTES);
        if needed_bytes <= free_bytes {
            return DiskSwapPlan::FitsAlongside {
                free_bytes,
                needed_bytes,
            };
        }
        if self.state.settings.keep_old_versions {
            return DiskSwapPlan::InsufficientSpace {
                free_bytes,
                needed_bytes,
            };
        }
        let old_bytes = self.library(key).map_or(0, InstalledLibrary::total_bytes);
        if free_bytes.saturating_add(old_bytes) >= needed_bytes && old_bytes > 0 {
            DiskSwapPlan::NeedsDeleteFirst {
                old_bytes,
                free_bytes,
                needed_bytes,
            }
        } else {
            DiskSwapPlan::InsufficientSpace {
                free_bytes,
                needed_bytes,
            }
        }
    }

    /// Downloads and verifies a [`RemoteLibrary`] to disk without mutating [`KnowledgeStore`] state.
    /// Pair with [`KnowledgeStore::commit_downloaded_remote`] to register the snapshot once the
    /// download finishes.
    pub async fn download_remote(
        paths: &Paths,
        client: &KiwixCatalogClient,
        remote: &RemoteLibrary,
        cancel: &Arc<AtomicBool>,
        on_progress: impl FnMut(DownloadProgress),
    ) -> anyhow::Result<DownloadedRemote> {
        let acquisition_url = remote
            .acquisition_url
            .as_deref()
            .with_context(|| format!("OPDS entry {} has no download URL", remote.key()))?;
        let metalink = client
            .resolve_metalink(acquisition_url, remote.size_bytes)
            .await?;
        let filename = validate_zim_filename(&metalink.filename)?;
        let key = remote.key();
        let release_tag = remote.release_tag();
        let dest = snapshot_dest_path_for(paths, &key, &release_tag, &filename);

        let actual_size = download_zim(
            client.http(),
            &metalink,
            &dest,
            true,
            cancel,
            on_progress,
        )
        .await?;

        Ok(DownloadedRemote {
            remote: remote.clone(),
            key,
            release_tag,
            filename,
            path: dest,
            size_bytes: actual_size,
            sha256: metalink.sha256,
            downloaded_at_secs: now_unix_secs(),
        })
    }

    /// Commits a previously downloaded [`DownloadedRemote`] into this store as the active
    /// snapshot, cleaning up superseded versions when `settings.keep_old_versions` is `false`,
    /// and persists `knowledge/state.json`.
    pub fn commit_downloaded_remote(
        &mut self,
        downloaded: DownloadedRemote,
    ) -> anyhow::Result<InstallOutcome> {
        let DownloadedRemote {
            remote,
            key,
            release_tag,
            filename,
            path,
            size_bytes,
            sha256,
            downloaded_at_secs,
        } = downloaded;
        let snapshot = SnapshotRecord {
            id: self.unique_snapshot_id(&key, &release_tag),
            filename,
            path,
            released_at: Some(remote.release_date().to_string()),
            downloaded_at_secs,
            size_bytes,
            sha256,
            active: true,
            managed: true,
        };

        let outcome = self.register_snapshot(
            InstalledLibrary {
                key: key.clone(),
                name: remote.name,
                flavour: remote.flavour,
                title: if remote.title.is_empty() {
                    key
                } else {
                    remote.title
                },
                summary: remote.summary,
                language: remote.language,
                category: remote.category,
                enabled: true,
                snapshots: Vec::new(),
            },
            snapshot,
        )?;
        self.save()?;
        Ok(outcome)
    }

    /// Downloads a [`RemoteLibrary`] from Kiwix (resolving its `.meta4` Metalink for mirrors and
    /// SHA-256 verification), registers it as the active snapshot, and cleans up superseded
    /// versions when `settings.keep_old_versions` is `false`.
    pub async fn install_from_remote(
        &mut self,
        client: &KiwixCatalogClient,
        remote: &RemoteLibrary,
        cancel: &Arc<AtomicBool>,
        on_progress: impl FnMut(DownloadProgress),
    ) -> anyhow::Result<InstallOutcome> {
        let downloaded = Self::download_remote(&self.paths, client, remote, cancel, on_progress).await?;
        self.commit_downloaded_remote(downloaded)
    }

    /// Registers an already-downloaded or imported snapshot as active, and prunes superseded
    /// managed snapshots when `settings.keep_old_versions` is `false`.
    pub fn register_snapshot(
        &mut self,
        metadata: InstalledLibrary,
        mut snapshot: SnapshotRecord,
    ) -> anyhow::Result<InstallOutcome> {
        snapshot.active = true;
        let key = metadata.key.clone();
        let keep_old = self.state.settings.keep_old_versions;

        let lib = if let Some(existing) = self.state.libraries.iter_mut().find(|l| l.key == key) {
            existing.title = metadata.title;
            if !metadata.summary.is_empty() {
                existing.summary = metadata.summary;
            }
            if !metadata.language.is_empty() {
                existing.language = metadata.language;
            }
            if !metadata.category.is_empty() {
                existing.category = metadata.category;
            }
            existing
        } else {
            self.state.libraries.push(metadata);
            self.state.libraries.last_mut().unwrap()
        };

        for old in &mut lib.snapshots {
            old.active = false;
        }
        let installed_snap = snapshot.clone();
        // Replace any existing record pointing at the exact same file (including case-insensitive
        // APFS aliases or symlinks) so the `!keep_old` cleanup never deletes the active snapshot.
        let active_canon = std::fs::canonicalize(&installed_snap.path).ok();
        let same_as_active = |p: &Path| -> bool {
            if p == installed_snap.path {
                return true;
            }
            match (&active_canon, std::fs::canonicalize(p).ok()) {
                (Some(a), Some(b)) => a == &b,
                _ => false,
            }
        };
        lib.snapshots.retain(|s| !same_as_active(&s.path));
        lib.snapshots.push(snapshot);

        let mut removed_old_count = 0usize;
        let mut reclaimed_bytes = 0u64;
        if !keep_old {
            let mut to_remove = Vec::new();
            lib.snapshots.retain(|s| {
                if s.active {
                    true
                } else {
                    to_remove.push(s.clone());
                    false
                }
            });
            for old in to_remove {
                if old.managed && !same_as_active(&old.path) {
                    reclaimed_bytes = reclaimed_bytes.saturating_add(old.size_bytes);
                    remove_managed_file(&old.path, &self.paths.knowledge());
                }
                removed_old_count += 1;
            }
        }

        Ok(InstallOutcome {
            key,
            snapshot: installed_snap,
            removed_old_count,
            reclaimed_bytes,
        })
    }

    /// Prepares a local `.zim` import (validating filename and optionally copying the file into
    /// `<data>/knowledge/`) WITHOUT requiring `&mut KnowledgeStore`, so callers can run multi-GB
    /// copies outside any mutex lock and then call [`Self::commit_local_zim_import`].
    pub fn prepare_local_zim_import(
        paths: &Paths,
        source: &Path,
        copy_into_store: bool,
        title_override: Option<&str>,
    ) -> anyhow::Result<PreparedLocalZimImport> {
        if !source.is_file() {
            bail!("ZIM file does not exist: {}", source.display());
        }
        let raw_name = source
            .file_name()
            .and_then(|s| s.to_str())
            .context("invalid ZIM file path")?;
        let filename = validate_zim_filename(raw_name)?;
        let stem = &filename[..filename.len() - 4];
        let (inferred_name, inferred_date) = infer_name_and_date_from_filename(stem);
        let key = sanitize_key(&inferred_name);
        let release_tag = inferred_date
            .clone()
            .unwrap_or_else(|| "imported".to_string());
        let size_bytes = std::fs::metadata(source)?.len();

        let (final_path, managed) = if copy_into_store {
            let dest = snapshot_dest_path_for(paths, &key, &release_tag, &filename);
            if let Some(parent) = dest.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let same_file = match (std::fs::canonicalize(source), std::fs::canonicalize(&dest)) {
                (Ok(a), Ok(b)) => a == b,
                _ => false,
            };
            if !same_file {
                static IMPORT_TMP_SEQ: std::sync::atomic::AtomicU64 =
                    std::sync::atomic::AtomicU64::new(0);
                let seq = IMPORT_TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let tmp = dest.with_extension(format!(
                    "zim.importing-{}-{seq}",
                    std::process::id()
                ));
                if let Err(err) = std::fs::copy(source, &tmp)
                    .with_context(|| format!("copying {} to {}", source.display(), dest.display()))
                {
                    let _ = std::fs::remove_file(&tmp);
                    return Err(err);
                }
                if let Err(err) = std::fs::rename(&tmp, &dest)
                    .with_context(|| format!("moving imported ZIM into {}", dest.display()))
                {
                    let _ = std::fs::remove_file(&tmp);
                    return Err(err);
                }
            }
            (dest, true)
        } else {
            let canon = std::fs::canonicalize(source).unwrap_or_else(|_| source.to_path_buf());
            (canon, false)
        };

        let title = title_override
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .unwrap_or_else(|| inferred_name.replace('_', " "));

        Ok(PreparedLocalZimImport {
            key,
            inferred_name,
            title,
            release_tag,
            filename,
            final_path,
            released_at: inferred_date.map(|d| format!("{d}-01T00:00:00Z")),
            size_bytes,
            managed,
        })
    }

    /// Commits a previously prepared local `.zim` import into store metadata and saves state.
    pub fn commit_local_zim_import(
        &mut self,
        prepared: PreparedLocalZimImport,
    ) -> anyhow::Result<InstallOutcome> {
        let snapshot = SnapshotRecord {
            id: self.unique_snapshot_id(&prepared.key, &prepared.release_tag),
            filename: prepared.filename,
            path: prepared.final_path,
            released_at: prepared.released_at,
            downloaded_at_secs: now_unix_secs(),
            size_bytes: prepared.size_bytes,
            sha256: None,
            active: true,
            managed: prepared.managed,
        };
        let outcome = self.register_snapshot(
            InstalledLibrary {
                key: prepared.key,
                name: prepared.inferred_name,
                flavour: String::new(),
                title: prepared.title,
                summary: String::new(),
                language: String::new(),
                category: "imported".into(),
                enabled: true,
                snapshots: Vec::new(),
            },
            snapshot,
        )?;
        self.save()?;
        Ok(outcome)
    }

    /// Imports an existing `.zim` file from disk. When `copy_into_store` is `true`, copies it
    /// into `<data>/knowledge/` as a managed snapshot; otherwise references it in place
    /// (`managed = false`) without moving or deleting the user's original file.
    pub fn import_local_zim(
        &mut self,
        source: &Path,
        copy_into_store: bool,
        title_override: Option<&str>,
    ) -> anyhow::Result<InstallOutcome> {
        let prepared =
            Self::prepare_local_zim_import(&self.paths, source, copy_into_store, title_override)?;
        self.commit_local_zim_import(prepared)
    }

    /// Switches which snapshot is active for `key`.
    pub fn activate_snapshot(&mut self, key: &str, snapshot_id: &str) -> anyhow::Result<()> {
        let lib = self
            .state
            .libraries
            .iter_mut()
            .find(|l| l.key == key)
            .with_context(|| format!("library not found: {key}"))?;
        if !lib.snapshots.iter().any(|s| s.id == snapshot_id) {
            bail!("snapshot {snapshot_id} not found in library {key}");
        }
        for snap in &mut lib.snapshots {
            snap.active = snap.id == snapshot_id;
        }
        self.save()
    }

    /// Enables or disables a library without deleting its files.
    pub fn set_enabled(&mut self, key: &str, enabled: bool) -> anyhow::Result<()> {
        let lib = self
            .state
            .libraries
            .iter_mut()
            .find(|l| l.key == key)
            .with_context(|| format!("library not found: {key}"))?;
        lib.enabled = enabled;
        self.save()
    }

    /// Detaches one snapshot from `key`, persists state, and returns `(reclaimed_bytes, files_to_delete)`
    /// so callers can remove multi-GB `.zim` files after dropping any store lock.
    pub fn detach_snapshot(
        &mut self,
        key: &str,
        snapshot_id: &str,
    ) -> anyhow::Result<(u64, Vec<PathBuf>)> {
        let lib_idx = self
            .state
            .libraries
            .iter()
            .position(|l| l.key == key)
            .with_context(|| format!("library not found: {key}"))?;
        let lib = &mut self.state.libraries[lib_idx];
        let snap_idx = lib
            .snapshots
            .iter()
            .position(|s| s.id == snapshot_id)
            .with_context(|| format!("snapshot {snapshot_id} not found in library {key}"))?;
        let removed = lib.snapshots.remove(snap_idx);
        let mut to_remove = Vec::new();
        let reclaimed = if removed.managed {
            to_remove.push(removed.path);
            removed.size_bytes
        } else {
            0
        };

        if lib.snapshots.is_empty() {
            self.state.libraries.remove(lib_idx);
        } else if removed.active
            && let Some(newest) = lib
                .snapshots
                .iter_mut()
                .max_by_key(|s| s.downloaded_at_secs)
        {
            newest.active = true;
        }
        self.save()?;
        Ok((reclaimed, to_remove))
    }

    /// Deletes one snapshot from `key`. Removes the file on disk only if `managed == true`.
    /// If the active snapshot is deleted, promotes the most recently downloaded remaining
    /// snapshot (or removes the library entry if none remain).
    pub fn delete_snapshot(&mut self, key: &str, snapshot_id: &str) -> anyhow::Result<u64> {
        let root = self.paths.knowledge();
        let (reclaimed, files) = self.detach_snapshot(key, snapshot_id)?;
        Self::remove_managed_files_under(&root, &files);
        Ok(reclaimed)
    }

    /// Detaches all archived (non-active) snapshots for `key` and returns `(reclaimed_bytes, files_to_delete)`.
    pub fn detach_old_versions(&mut self, key: &str) -> anyhow::Result<(u64, Vec<PathBuf>)> {
        let lib = self
            .state
            .libraries
            .iter_mut()
            .find(|l| l.key == key)
            .with_context(|| format!("library not found: {key}"))?;
        let mut reclaimed = 0u64;
        let mut archived = Vec::new();
        lib.snapshots.retain(|s| {
            if s.active {
                true
            } else {
                archived.push(s.clone());
                false
            }
        });
        let mut to_remove = Vec::new();
        for snap in archived {
            if snap.managed {
                reclaimed = reclaimed.saturating_add(snap.size_bytes);
                to_remove.push(snap.path);
            }
        }
        self.save()?;
        Ok((reclaimed, to_remove))
    }

    /// Deletes all archived (non-active) snapshots for `key`, returning reclaimed bytes.
    pub fn delete_old_versions(&mut self, key: &str) -> anyhow::Result<u64> {
        let root = self.paths.knowledge();
        let (reclaimed, files) = self.detach_old_versions(key)?;
        Self::remove_managed_files_under(&root, &files);
        Ok(reclaimed)
    }

    /// Detaches an entire library from metadata and returns `(reclaimed_bytes, files_to_delete)`.
    pub fn detach_library(&mut self, key: &str) -> anyhow::Result<(u64, Vec<PathBuf>)> {
        let idx = self
            .state
            .libraries
            .iter()
            .position(|l| l.key == key)
            .with_context(|| format!("library not found: {key}"))?;
        let lib = self.state.libraries.remove(idx);
        let mut reclaimed = 0u64;
        let mut to_remove = Vec::new();
        for snap in lib.snapshots {
            if snap.managed {
                reclaimed = reclaimed.saturating_add(snap.size_bytes);
                to_remove.push(snap.path);
            }
        }
        self.save()?;
        Ok((reclaimed, to_remove))
    }

    /// Removes an entire library and all of its managed snapshots from disk.
    pub fn delete_library(&mut self, key: &str) -> anyhow::Result<u64> {
        let root = self.paths.knowledge();
        let (reclaimed, files) = self.detach_library(key)?;
        Self::remove_managed_files_under(&root, &files);
        Ok(reclaimed)
    }

    /// Safely unlinks managed `.zim` files strictly under `knowledge_root` without holding any store lock.
    pub fn remove_managed_files_under(knowledge_root: &Path, files: &[PathBuf]) {
        for path in files {
            remove_managed_file(path, knowledge_root);
        }
    }

    /// Checks all installed libraries for newer releases on Kiwix OPDS and evaluates staleness
    /// against `settings.stale_after_days`. Gracefully reports [`LibraryUpdateStatus::AgingOffline`]
    /// Checks installed libraries against the Kiwix OPDS catalog (gracefully degrading to
    /// [`LibraryUpdateStatus::AgingOffline`] when offline) without modifying disk state.
    pub async fn check_libraries_updates(
        libraries: &[InstalledLibrary],
        settings: &KnowledgeSettings,
        client: &KiwixCatalogClient,
        now_secs: u64,
    ) -> (Vec<LibraryUpdateStatus>, bool) {
        let mut statuses = Vec::with_capacity(libraries.len());
        let mut any_online_success = false;

        for lib in libraries {
            let Some(active) = lib.active_snapshot() else {
                continue;
            };
            let age_days = active.age_days(now_secs);
            let past_threshold = active.is_stale(settings, now_secs);

            match client.lookup_by_name(&lib.name, &lib.flavour).await {
                Ok(Some(latest)) => {
                    any_online_success = true;
                    let is_newer = is_remote_newer(active, &latest);
                    if is_newer {
                        statuses.push(LibraryUpdateStatus::UpdateAvailable {
                            key: lib.key.clone(),
                            title: lib.title.clone(),
                            installed_released_at: active.released_at.clone(),
                            age_days,
                            past_threshold,
                            latest: Box::new(latest),
                        });
                    } else {
                        statuses.push(LibraryUpdateStatus::UpToDate {
                            key: lib.key.clone(),
                            age_days,
                        });
                    }
                }
                Ok(None) => {
                    any_online_success = true;
                    statuses.push(LibraryUpdateStatus::UpToDate {
                        key: lib.key.clone(),
                        age_days,
                    });
                }
                Err(err) => {
                    tracing::debug!("update check for {} failed (likely offline): {err:#}", lib.key);
                    if past_threshold && let Some(days) = age_days {
                        statuses.push(LibraryUpdateStatus::AgingOffline {
                            key: lib.key.clone(),
                            title: lib.title.clone(),
                            installed_released_at: active.released_at.clone(),
                            age_days: days,
                        });
                    } else {
                        statuses.push(LibraryUpdateStatus::UpToDate {
                            key: lib.key.clone(),
                            age_days,
                        });
                    }
                }
            }
        }

        (statuses, any_online_success)
    }

    /// Checks every installed library against the Kiwix OPDS catalog, degrading gracefully to
    /// [`LibraryUpdateStatus::AgingOffline`] when a lookup fails offline for a snapshot past the
    /// configured threshold.
    pub async fn check_updates(
        &mut self,
        client: &KiwixCatalogClient,
        now_secs: u64,
    ) -> Vec<LibraryUpdateStatus> {
        let (statuses, any_online_success) = Self::check_libraries_updates(
            &self.state.libraries,
            &self.state.settings,
            client,
            now_secs,
        )
        .await;
        if any_online_success {
            self.state.last_update_check_secs = now_secs;
            let _ = self.save();
        }
        statuses
    }

    fn unique_local_pack_key(&self, base: &str, canon_path: &Path) -> String {
        if let Some(existing) = self.state.packs.iter().find(|p| !p.managed && p.path == canon_path)
        {
            return existing.key.clone();
        }
        if !self.state.packs.iter().any(|p| p.key == base) {
            return base.to_string();
        }
        for n in 2..=999 {
            let candidate = format!("{base}-{n}");
            if !self.state.packs.iter().any(|p| p.key == candidate) {
                return candidate;
            }
        }
        format!("{base}-{}", now_unix_secs())
    }

    fn unique_snapshot_id(&self, key: &str, base: &str) -> String {
        let Some(lib) = self.library(key) else {
            return base.to_string();
        };
        if !lib.snapshots.iter().any(|s| s.id == base) {
            return base.to_string();
        }
        for n in 2..=999 {
            let candidate = format!("{base}-{n}");
            if !lib.snapshots.iter().any(|s| s.id == candidate) {
                return candidate;
            }
        }
        format!("{base}-{}", now_unix_secs())
    }
}

fn snapshot_dest_path_for(paths: &Paths, key: &str, release_tag: &str, filename: &str) -> PathBuf {
    paths
        .knowledge()
        .join(sanitize_key(key))
        .join(sanitize_key(release_tag))
        .join(filename)
}

fn is_remote_newer(installed: &SnapshotRecord, remote: &RemoteLibrary) -> bool {
    let remote_date = remote.release_date();
    match (
        installed.released_at.as_deref().and_then(parse_iso_date_secs),
        parse_iso_date_secs(remote_date),
    ) {
        (Some(local_ts), Some(remote_ts)) => remote_ts > local_ts,
        (None, Some(_)) => true,
        (Some(_), None) => false,
        (None, None) => !remote_date.is_empty() && installed.released_at.as_deref() != Some(remote_date),
    }
}

/// Removes a managed `.zim` file and prunes empty parent directories up to `knowledge_root`.
/// Refuses to unlink anything outside `knowledge_root` (even if `state.json` was tampered with).
fn remove_managed_file(path: &Path, knowledge_root: &Path) {
    let Ok(canon_root) = std::fs::canonicalize(knowledge_root) else {
        return;
    };
    let contained = if let Ok(canon_path) = std::fs::canonicalize(path) {
        canon_path.starts_with(&canon_root)
    } else if let (Some(parent), Some(name)) = (path.parent(), path.file_name())
        && let Ok(canon_parent) = std::fs::canonicalize(parent)
    {
        canon_parent.join(name).starts_with(&canon_root)
    } else {
        false
    };
    if !contained {
        tracing::warn!(
            "refusing to delete managed knowledge file outside {}: {}",
            canon_root.display(),
            path.display()
        );
        return;
    }
    let _ = std::fs::remove_file(path);
    let _ = download::remove_partial(path);
    let mut cur = path.parent();
    while let Some(dir) = cur {
        let dir_canon = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
        if dir_canon == canon_root || !dir_canon.starts_with(&canon_root) {
            break;
        }
        if std::fs::remove_dir(dir).is_err() {
            break;
        }
        cur = dir.parent();
    }
}

/// Extracts `(name, Some("YYYY-MM"))` from standard Kiwix filenames like
/// `"wikipedia_en_top_nopic_2026-09"`.
fn infer_name_and_date_from_filename(stem: &str) -> (String, Option<String>) {
    if let Some((prefix, suffix)) = stem.rsplit_once('_')
        && suffix.len() == 7
        && suffix.as_bytes()[4] == b'-'
        && suffix[..4].bytes().all(|b| b.is_ascii_digit())
        && suffix[5..7].bytes().all(|b| b.is_ascii_digit())
        && !prefix.is_empty()
    {
        return (prefix.to_string(), Some(suffix.to_string()));
    }
    (stem.to_string(), None)
}

/// Available disk bytes on the volume storing offline knowledge libraries (counting macOS
/// purgeable space, matching Finder and model downloads).
pub fn available_disk_space(paths: &Paths) -> Option<u64> {
    let dir = paths.knowledge();
    let _ = std::fs::create_dir_all(&dir);
    crate::installed::available_space(&dir)
}

/// Current Unix timestamp in seconds.
pub fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Parses an ISO 8601 date (`YYYY-MM-DD`, `YYYY-MM-DDTHH:MM:SSZ`, or `YYYY-MM`) into Unix
/// seconds (UTC midnight).
pub fn parse_iso_date_secs(iso: &str) -> Option<u64> {
    let date = iso.trim().split('T').next()?.trim();
    let mut parts = date.split('-');
    let year: i64 = parts.next()?.parse().ok()?;
    let month: u32 = parts.next()?.parse().ok()?;
    let day: u32 = parts.next().and_then(|d| d.parse().ok()).unwrap_or(1);
    if !(1970..=9999).contains(&year) || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let days = days_from_civil(year, month, day);
    if days < 0 {
        return None;
    }
    Some((days as u64) * 86_400)
}

/// Days since 1970-01-01 (Howard Hinnant's civil-to-days algorithm).
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = year - if month <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = month as u64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + (day as u64) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + (doe as i64) - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_paths(tag: &str) -> Paths {
        let dir = std::env::temp_dir().join(format!(
            "superviser-knowledge-{tag}-{}-{}",
            std::process::id(),
            now_unix_secs()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Paths::at(dir)
    }

    fn make_meta(key: &str) -> InstalledLibrary {
        InstalledLibrary {
            key: key.into(),
            name: key.into(),
            flavour: String::new(),
            title: key.into(),
            summary: String::new(),
            language: "eng".into(),
            category: "wikipedia".into(),
            enabled: true,
            snapshots: Vec::new(),
        }
    }

    #[test]
    fn parses_iso_dates_and_computes_staleness() {
        let jan1 = parse_iso_date_secs("2026-01-01T00:00:00Z").unwrap();
        let apr1 = parse_iso_date_secs("2026-04-01T00:00:00Z").unwrap();
        assert_eq!((apr1 - jan1) / 86_400, 90);

        let snap = SnapshotRecord {
            id: "2026-01-01".into(),
            filename: "wiki.zim".into(),
            path: PathBuf::from("/tmp/wiki.zim"),
            released_at: Some("2026-01-01T00:00:00Z".into()),
            downloaded_at_secs: jan1,
            size_bytes: 100,
            sha256: None,
            active: true,
            managed: true,
        };

        let default_settings = KnowledgeSettings::default(); // 90 days
        assert!(!snap.is_stale(&default_settings, jan1 + 89 * 86_400));
        assert!(snap.is_stale(&default_settings, apr1));

        let never = KnowledgeSettings {
            stale_after_days: None,
            ..Default::default()
        };
        assert!(!snap.is_stale(&never, apr1 + 500 * 86_400));
    }

    #[test]
    fn version_retention_and_switching_work_cleanly() {
        let paths = temp_paths("versions");
        let mut store = KnowledgeStore::load(&paths);
        store.settings_mut().keep_old_versions = true;

        let p1 = store.snapshot_dest_path("wiki_top", "2026-06-01", "wiki_2026-06.zim");
        std::fs::create_dir_all(p1.parent().unwrap()).unwrap();
        std::fs::write(&p1, b"old-zim").unwrap();

        let p2 = store.snapshot_dest_path("wiki_top", "2026-10-01", "wiki_2026-10.zim");
        std::fs::create_dir_all(p2.parent().unwrap()).unwrap();
        std::fs::write(&p2, b"new-zim-data").unwrap();

        store
            .register_snapshot(
                make_meta("wiki_top"),
                SnapshotRecord {
                    id: "2026-06-01".into(),
                    filename: "wiki_2026-06.zim".into(),
                    path: p1.clone(),
                    released_at: Some("2026-06-01T00:00:00Z".into()),
                    downloaded_at_secs: 100,
                    size_bytes: 7,
                    sha256: None,
                    active: true,
                    managed: true,
                },
            )
            .unwrap();

        let outcome = store
            .register_snapshot(
                make_meta("wiki_top"),
                SnapshotRecord {
                    id: "2026-10-01".into(),
                    filename: "wiki_2026-10.zim".into(),
                    path: p2.clone(),
                    released_at: Some("2026-10-01T00:00:00Z".into()),
                    downloaded_at_secs: 200,
                    size_bytes: 12,
                    sha256: None,
                    active: true,
                    managed: true,
                },
            )
            .unwrap();
        assert_eq!(outcome.removed_old_count, 0);
        assert!(p1.is_file() && p2.is_file());
        // Only the active snapshot is passed to kiwix-serve.
        assert_eq!(store.active_zim_paths(), vec![p2.clone()]);

        // User switches back to archived snapshot.
        store.activate_snapshot("wiki_top", "2026-06-01").unwrap();
        assert_eq!(store.active_zim_paths(), vec![p1.clone()]);

        // Reclaim archived snapshots.
        let reclaimed = store.delete_old_versions("wiki_top").unwrap();
        assert_eq!(reclaimed, 12);
        assert!(!p2.exists());
        assert!(p1.is_file());

        let _ = std::fs::remove_dir_all(&paths.data);
    }

    #[test]
    fn prunes_old_snapshot_by_default_when_updating() {
        let paths = temp_paths("prune");
        let mut store = KnowledgeStore::load(&paths);
        assert!(!store.settings().keep_old_versions);

        let p1 = store.snapshot_dest_path("mdn", "2026-05-01", "mdn_2026-05.zim");
        std::fs::create_dir_all(p1.parent().unwrap()).unwrap();
        std::fs::write(&p1, b"old-mdn").unwrap();

        let p2 = store.snapshot_dest_path("mdn", "2026-11-01", "mdn_2026-11.zim");
        std::fs::create_dir_all(p2.parent().unwrap()).unwrap();
        std::fs::write(&p2, b"new-mdn").unwrap();

        store
            .register_snapshot(
                make_meta("mdn"),
                SnapshotRecord {
                    id: "2026-05-01".into(),
                    filename: "mdn_2026-05.zim".into(),
                    path: p1.clone(),
                    released_at: Some("2026-05-01T00:00:00Z".into()),
                    downloaded_at_secs: 100,
                    size_bytes: 7,
                    sha256: None,
                    active: true,
                    managed: true,
                },
            )
            .unwrap();

        let outcome = store
            .register_snapshot(
                make_meta("mdn"),
                SnapshotRecord {
                    id: "2026-11-01".into(),
                    filename: "mdn_2026-11.zim".into(),
                    path: p2.clone(),
                    released_at: Some("2026-11-01T00:00:00Z".into()),
                    downloaded_at_secs: 200,
                    size_bytes: 7,
                    sha256: None,
                    active: true,
                    managed: true,
                },
            )
            .unwrap();

        assert_eq!(outcome.removed_old_count, 1);
        assert_eq!(outcome.reclaimed_bytes, 7);
        assert!(!p1.exists());
        assert!(p2.is_file());

        let _ = std::fs::remove_dir_all(&paths.data);
    }

    #[test]
    fn plans_disk_swap_for_large_archives() {
        let paths = temp_paths("diskplan");
        let mut store = KnowledgeStore::load(&paths);
        let gb = 1_000_000_000u64;
        store
            .register_snapshot(
                make_meta("wiki_all"),
                SnapshotRecord {
                    id: "2026-06".into(),
                    filename: "wiki.zim".into(),
                    path: PathBuf::from("/tmp/wiki.zim"),
                    released_at: None,
                    downloaded_at_secs: 100,
                    size_bytes: 52 * gb,
                    sha256: None,
                    active: true,
                    managed: true,
                },
            )
            .unwrap();

        let needed = 55 * gb + download::SPARE_DISK_BYTES;
        assert_eq!(
            store.plan_update_disk_space("wiki_all", 55 * gb, 80 * gb),
            DiskSwapPlan::FitsAlongside {
                free_bytes: 80 * gb,
                needed_bytes: needed,
            }
        );
        assert_eq!(
            store.plan_update_disk_space("wiki_all", 55 * gb, 20 * gb),
            DiskSwapPlan::NeedsDeleteFirst {
                old_bytes: 52 * gb,
                free_bytes: 20 * gb,
                needed_bytes: needed,
            }
        );
        // Free space that covers the archive but not the download's spare margin is not enough
        // to fit alongside, and deleting the old copy (52 GB + 3.2 GB free) would still fall short.
        assert_eq!(
            store.plan_update_disk_space("wiki_all", 55 * gb, 55 * gb + 1),
            DiskSwapPlan::NeedsDeleteFirst {
                old_bytes: 52 * gb,
                free_bytes: 55 * gb + 1,
                needed_bytes: needed,
            }
        );
        let free = 3 * gb + gb / 5;
        assert_eq!(
            store.plan_update_disk_space("wiki_all", 55 * gb, free),
            DiskSwapPlan::InsufficientSpace {
                free_bytes: free,
                needed_bytes: needed,
            }
        );
        // When keep_old_versions is true, we never suggest deleting the old copy.
        store.settings_mut().keep_old_versions = true;
        assert_eq!(
            store.plan_update_disk_space("wiki_all", 55 * gb, 20 * gb),
            DiskSwapPlan::InsufficientSpace {
                free_bytes: 20 * gb,
                needed_bytes: needed,
            }
        );

        let _ = std::fs::remove_dir_all(&paths.data);
    }

    #[test]
    fn imports_local_zim_without_deleting_unmanaged_original() {
        let paths = temp_paths("import");
        let ext = paths.data.join("external_wikipedia_en_top_2026-09.zim");
        std::fs::write(&ext, b"zim-bytes").unwrap();

        let mut store = KnowledgeStore::load(&paths);
        let outcome = store.import_local_zim(&ext, false, None).unwrap();
        assert!(!outcome.snapshot.managed);
        assert_eq!(outcome.snapshot.released_at.as_deref(), Some("2026-09-01T00:00:00Z"));
        assert_eq!(store.active_zim_paths().len(), 1);

        let reclaimed = store.delete_library(&outcome.key).unwrap();
        assert_eq!(reclaimed, 0);
        // External file must remain untouched.
        assert!(ext.is_file());

        // Uppercase `.ZIM` extension is stripped case-insensitively when inferring name and date.
        let upper = paths.data.join("devdocs_en_rust_2026-10.ZIM");
        std::fs::write(&upper, b"zim-upper").unwrap();
        let upper_outcome = store.import_local_zim(&upper, false, None).unwrap();
        assert_eq!(upper_outcome.key, "devdocs_en_rust");
        assert_eq!(
            upper_outcome.snapshot.released_at.as_deref(),
            Some("2026-10-01T00:00:00Z")
        );

        let _ = std::fs::remove_dir_all(&paths.data);
    }

    #[test]
    fn commit_downloaded_remote_registers_and_saves_snapshot() {
        let paths = temp_paths("commit-remote");
        let mut store = KnowledgeStore::load(&paths);
        let dest = store.snapshot_dest_path("devdocs_en_rust", "2026-11-01", "rust.zim");
        std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
        std::fs::write(&dest, b"zim-content").unwrap();

        let remote = RemoteLibrary {
            id: "urn:uuid:1".into(),
            name: "devdocs_en_rust".into(),
            flavour: String::new(),
            title: "Rust Docs".into(),
            summary: "Rust docs".into(),
            language: "eng".into(),
            category: "devdocs".into(),
            updated: "2026-11-01T00:00:00Z".into(),
            issued: None,
            article_count: Some(100),
            media_count: Some(0),
            size_bytes: 11,
            acquisition_url: Some("https://download.kiwix.org/rust.zim.meta4".into()),
            content_href: None,
            has_fulltext_index: true,
        };
        let downloaded = DownloadedRemote {
            remote,
            key: "devdocs_en_rust".into(),
            release_tag: "2026-11-01".into(),
            filename: "rust.zim".into(),
            path: dest.clone(),
            size_bytes: 11,
            sha256: Some("a".repeat(64)),
            downloaded_at_secs: 12345,
        };
        let outcome = store.commit_downloaded_remote(downloaded).unwrap();
        assert_eq!(outcome.key, "devdocs_en_rust");
        assert_eq!(store.active_zim_paths(), vec![dest]);

        let reloaded = KnowledgeStore::load(&paths);
        assert_eq!(reloaded.libraries().len(), 1);
        assert_eq!(reloaded.libraries()[0].title, "Rust Docs");

        let _ = std::fs::remove_dir_all(&paths.data);
    }

    #[test]
    fn import_local_zim_self_copy_does_not_truncate_and_register_pack_preserves_disabled() {
        let paths = temp_paths("self-copy-and-pack-enabled");
        let mut store = KnowledgeStore::load(&paths);

        // 1. Re-importing a `.zim` already inside the store with `copy_into_store = true`
        //    must not truncate the file to 0 bytes.
        let src = store.snapshot_dest_path("wiki_mini", "2026-10", "wiki_mini_2026-10.zim");
        std::fs::create_dir_all(src.parent().unwrap()).unwrap();
        std::fs::write(&src, b"precious-zim-payload").unwrap();
        let outcome = store.import_local_zim(&src, true, None).unwrap();
        assert_eq!(outcome.snapshot.size_bytes, 20);
        assert_eq!(std::fs::read(&src).unwrap(), b"precious-zim-payload");

        // 2. Updating a disabled guide pack preserves `enabled == false`.
        let pack_dir = paths.data.join("pack-src");
        std::fs::create_dir_all(&pack_dir).unwrap();
        std::fs::write(pack_dir.join("guide.md"), "# Guide\n").unwrap();
        let pack = InstalledGuidePack {
            key: "my-pack".into(),
            title: "My Pack".into(),
            summary: String::new(),
            source_repo: None,
            topic_hint: String::new(),
            path: pack_dir.clone(),
            version: Some("v1".into()),
            released_at: None,
            downloaded_at_secs: 1,
            guide_count: 1,
            size_bytes: 8,
            sha256: None,
            enabled: true,
            managed: false,
        };
        store.register_pack(pack.clone()).unwrap();
        store.set_pack_enabled("my-pack", false).unwrap();
        assert!(!store.pack("my-pack").unwrap().enabled);

        let mut updated = pack;
        updated.version = Some("v2".into());
        updated.enabled = true;
        store.register_pack(updated).unwrap();
        assert!(!store.pack("my-pack").unwrap().enabled);
        assert_eq!(store.pack("my-pack").unwrap().version.as_deref(), Some("v2"));

        let _ = std::fs::remove_dir_all(&paths.data);
    }

    #[test]
    fn is_remote_newer_ignores_empty_or_unparseable_remote_date() {
        let installed = SnapshotRecord {
            id: "snap-1".into(),
            filename: "a.zim".into(),
            path: PathBuf::from("/tmp/a.zim"),
            released_at: Some("2026-06-17T00:00:00Z".into()),
            downloaded_at_secs: 1,
            size_bytes: 100,
            sha256: None,
            active: true,
            managed: true,
        };
        let remote_empty = RemoteLibrary {
            id: "id".into(),
            name: "wiki".into(),
            title: "Wiki".into(),
            summary: String::new(),
            language: "eng".into(),
            category: "wikipedia".into(),
            flavour: String::new(),
            updated: String::new(),
            issued: None,
            size_bytes: 100,
            article_count: None,
            media_count: None,
            acquisition_url: Some("https://example.com/a.zim".into()),
            content_href: None,
            has_fulltext_index: true,
        };
        assert!(!is_remote_newer(&installed, &remote_empty));

        let mut remote_garbage = remote_empty.clone();
        remote_garbage.updated = "not-a-date".into();
        assert!(!is_remote_newer(&installed, &remote_garbage));

        let mut remote_newer = remote_empty;
        remote_newer.updated = "2026-07-01T00:00:00Z".into();
        assert!(is_remote_newer(&installed, &remote_newer));
    }
}
