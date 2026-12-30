//! Delivers prompt links to the Chat window: from the OS open-URL callback (macOS registers the
//! `superviser` scheme in `Info.plist`) and from command-line arguments (Linux/Windows
//! registrations and testing). Links that arrive before the app is ready are queued and handled
//! once it is.

use gpui_kit::App;
use tokio::sync::mpsc;

use crate::windows::AppGlobals;

pub type LinkReceiver = mpsc::UnboundedReceiver<String>;

/// Registers the OS open-URL handler and queues prompt links found among the command-line
/// arguments. Call before `Application::run`, then hand the receiver to [`listen`].
pub fn register(app: &gpui_kit::Application) -> LinkReceiver {
    let (tx, rx) = mpsc::unbounded_channel();
    for link in super::links_in_args(std::env::args().skip(1)) {
        let _ = tx.send(link);
    }
    app.on_open_urls(move |urls| {
        for url in urls {
            // Other URLs (e.g. files dropped on the Dock icon) aren't ours.
            if super::is_prompt_link(&url) {
                let _ = tx.send(url);
            }
        }
    });
    rx
}

/// Handles queued and future prompt links. Call once `AppGlobals` is set.
pub fn listen(mut rx: LinkReceiver, cx: &mut App) {
    cx.spawn(async move |cx| {
        while let Some(url) = rx.recv().await {
            cx.update(|cx| deliver(&url, cx));
        }
    })
    .detach();
}

fn deliver(url: &str, cx: &mut App) {
    let link = super::parse(url);
    // Never log the prompt itself; it may be private.
    match &link {
        Ok(l) => tracing::info!(
            target = match l.target {
                super::PromptLinkTarget::New { .. } => "new",
                super::PromptLinkTarget::Thread { .. } => "thread",
            },
            hidden_removed = l.hidden_removed,
            "opening prompt link"
        ),
        Err(e) => tracing::warn!("refusing prompt link: {e:?}"),
    }
    let backend = cx.global::<AppGlobals>().backend.clone();
    if backend.app.needs_setup() {
        tracing::warn!("ignoring prompt link until setup is finished");
        crate::windows::open_setup(cx);
        return;
    }
    crate::windows::open_chat_then(cx, move |handle, entity, cx| {
        let _ = handle.update(cx, |_, window, cx| {
            entity.update(cx, |view, cx| view.open_prompt_link(link, window, cx));
            window.activate_window();
        });
    });
}
