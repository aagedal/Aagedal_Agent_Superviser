//! Restarts into a downloaded update once nothing runs, when an update was asked for (Settings →
//! Machines → Update, or a paired machine with the updates grant). See
//! `superviser_backend::peer_updates`.

use std::sync::Arc;
use std::time::Duration;

use gpui_kit::App;

use crate::backend::Backend;

/// How often to look whether the app is idle enough to restart.
const POLL_INTERVAL: Duration = Duration::from_secs(15);

pub fn start(backend: &Arc<Backend>, cx: &mut App) {
    let backend = backend.clone();
    cx.spawn(async move |cx| {
        loop {
            cx.background_executor().timer(POLL_INTERVAL).await;
            let Some(staged) = backend.app.update_ready_to_restart() else {
                continue;
            };
            tracing::info!("nothing is running; restarting into v{}", staged.version());
            match superviser_core::app_update::launch_staged_update_and_relaunch(&staged) {
                Ok(()) => {
                    cx.update(|cx| cx.quit());
                    break;
                }
                Err(e) => {
                    tracing::warn!("restarting into the update failed: {e:#}");
                    backend.app.cancel_restart_when_idle();
                }
            }
        }
    })
    .detach();
}
