//! Drives the low-memory alert: polls the backend's memory watch every few seconds and redraws
//! the chat windows and tray menu when what they show changes. The chat strip itself lives in
//! `chat/alerts.rs`; the tray lists the same items.

use std::sync::Arc;
use std::time::Duration;

use gpui_kit::App;
use superviser_backend::memory_watch::MemoryAction;

use crate::backend::Backend;
use crate::windows::AppGlobals;

/// How often the pressure level is read. One system call; processes are only measured while
/// pressure is raised.
const POLL_INTERVAL: Duration = Duration::from_secs(5);

/// Starts polling for the app's lifetime.
pub fn start(backend: &Arc<Backend>, cx: &mut App) {
    let backend = backend.clone();
    cx.spawn(async move |cx| {
        loop {
            cx.background_executor().timer(POLL_INTERVAL).await;
            let (tx, rx) = tokio::sync::oneshot::channel();
            let app = backend.app.clone();
            backend.tokio.spawn(async move {
                let _ = tx.send(app.refresh_memory_watch().await);
            });
            if let Ok(true) = rx.await {
                cx.update(refresh_views);
            }
        }
    })
    .detach();
}

/// Redraws every chat window and the tray menu (deferred, so it's safe to call from a chat
/// window's own click handler).
pub fn refresh_views(cx: &mut App) {
    cx.defer(|cx| {
        let Some(globals) = cx.try_global::<AppGlobals>() else {
            return;
        };
        globals.refresh_tray();
        let mut chats = Vec::new();
        if let Some((_, main)) = &globals.main_window {
            chats.push(main.read(cx).chat_view().clone());
        }
        chats.extend(globals.popout_windows.iter().map(|(_, chat)| chat.clone()));
        for chat in chats {
            chat.update(cx, |_, cx| cx.notify());
        }
    });
}

/// Unloads or stops an item from the alert, then redraws.
pub fn free_memory(backend: &Arc<Backend>, action: MemoryAction, cx: &mut App) {
    backend.app.memory_watch.forget(&action);
    let app = backend.app.clone();
    backend.tokio.spawn(async move {
        app.free_memory(action).await;
    });
    refresh_views(cx);
}
