//! Downloads an available app update in the background after the update check, so About and
//! the tray can offer "Restart to update" right away. Never restarts by itself.

use std::collections::HashSet;
use std::sync::Mutex;

use superviser_core::app_update::{self, AppUpdateStatus};

use crate::state::App;

/// Versions whose background download failed or was cancelled in this session: they wait for a
/// manual download (or the next launch) instead of retrying every hour.
static DECLINED: Mutex<Option<HashSet<String>>> = Mutex::new(None);

fn is_declined(version: &str) -> bool {
    DECLINED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .is_some_and(|set| set.contains(version))
}

fn decline(version: &str) {
    DECLINED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_or_insert_with(HashSet::new)
        .insert(version.to_string());
}

/// Whether the update status leaves room for starting a download (nothing is checking,
/// downloading, verifying, or already staged).
pub fn status_allows_background_download(status: &AppUpdateStatus) -> bool {
    matches!(status, AppUpdateStatus::Idle | AppUpdateStatus::Error(_))
}

impl App {
    /// Downloads and verifies the available update, if automatic updates are on and this copy
    /// can replace itself with enough free disk space. Returns whether an update is now staged.
    pub async fn download_app_update_in_background(&self) -> bool {
        if !self
            .settings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .auto_check_app_updates
        {
            return false;
        }
        let Some(release) = self.available_app_update() else {
            return false;
        };
        if !status_allows_background_download(&self.app_update_status())
            || is_declined(&release.version)
        {
            return false;
        }
        if let Some(why) = app_update::background_download_blocker(&self.paths, &release) {
            tracing::info!("not downloading v{} in the background: {why}", release.version);
            return false;
        }
        tracing::info!("downloading v{} in the background", release.version);
        match self.download_and_stage_app_update().await {
            Ok(_) => true,
            Err(e) => {
                decline(&release.version);
                tracing::warn!("background download of v{} failed: {e:#}", release.version);
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_idle_or_failed_status_starts_a_download() {
        assert!(status_allows_background_download(&AppUpdateStatus::Idle));
        assert!(status_allows_background_download(&AppUpdateStatus::Error("offline".into())));
        assert!(!status_allows_background_download(&AppUpdateStatus::Checking));
        assert!(!status_allows_background_download(&AppUpdateStatus::Verifying {
            version: "1.0.0".into()
        }));
    }

    #[test]
    fn declined_versions_are_remembered_per_version() {
        decline("9.9.9-test");
        assert!(is_declined("9.9.9-test"));
        assert!(!is_declined("9.9.10-test"));
    }
}
