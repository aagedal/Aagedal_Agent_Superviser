//! Clickable desktop notifications.
//!
//! In the signed macOS app bundle, notifications go through `UNUserNotificationCenter`, and
//! clicking one about a chat thread opens that thread. `cargo run` and other unbundled builds
//! (where the notification center needs a bundle identifier and would throw) keep the AppleScript
//! sender in `superviser_backend::notify`, which can't handle clicks.

use gpui_kit::App;
use superviser_backend::notify::NotifyTarget;

/// Whether macOS refused notifications for the app (the user turned them off in System Settings).
pub fn permission_denied() -> bool {
    #[cfg(target_os = "macos")]
    {
        mac::permission_denied()
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

/// Asks for notification permission now, if it hasn't been asked yet: call when the user turns
/// a kind of notification on, so the prompt comes with that action.
pub fn request_permission() {
    #[cfg(target_os = "macos")]
    mac::request_permission(None);
}

/// Opens the system's notification settings for the app.
pub fn open_system_settings(cx: &mut App) {
    #[cfg(target_os = "macos")]
    cx.open_url("x-apple.systempreferences:com.apple.Notifications-Settings.extension");
    #[cfg(not(target_os = "macos"))]
    let _ = cx;
}

/// Installs the native sender and the click handler. Call once at startup, on the main thread.
pub fn install(cx: &mut App) {
    #[cfg(target_os = "macos")]
    {
        let Some(mut clicks) = mac::install() else {
            return;
        };
        cx.spawn(async move |cx| {
            while let Some(target) = clicks.recv().await {
                cx.update(|cx| open_target(target, cx));
            }
        })
        .detach();
    }
    #[cfg(not(target_os = "macos"))]
    let _ = cx;
}

/// A click on a notification: bring the app forward, and open the thread it was about.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn open_target(target: Option<NotifyTarget>, cx: &mut App) {
    cx.activate(true);
    crate::windows::open_chat_then(cx, move |handle, entity, cx| {
        let _ = handle.update(cx, |_, window, cx| {
            if let Some(target) = target {
                entity.update(cx, |view, cx| {
                    view.open_thread_from_notification(target.session_id, window, cx)
                });
            }
            window.activate_window();
        });
    });
}

/// Notification request identifiers carry the thread, so a click needs no other state.
const THREAD_PREFIX: &str = "superviser.thread";
const NOTE_PREFIX: &str = "superviser.note";
const SEP: char = '\u{1f}';

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn request_identifier(target: Option<&NotifyTarget>, nonce: u64) -> String {
    match target {
        Some(t) => format!(
            "{THREAD_PREFIX}{SEP}{}{SEP}{}{SEP}{nonce}",
            t.project_id.as_deref().unwrap_or_default(),
            t.session_id
        ),
        None => format!("{NOTE_PREFIX}{SEP}{nonce}"),
    }
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn target_from_identifier(id: &str) -> Option<NotifyTarget> {
    let mut parts = id.split(SEP);
    if parts.next()? != THREAD_PREFIX {
        return None;
    }
    let project = parts.next()?;
    let session = parts.next()?;
    parts.next()?;
    (!session.is_empty()).then(|| NotifyTarget {
        project_id: (!project.is_empty()).then(|| project.to_string()),
        session_id: session.to_string(),
    })
}

#[cfg(target_os = "macos")]
mod mac {
    use std::ptr::NonNull;
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicI8, AtomicU64, Ordering};

    use block2::RcBlock;
    use objc2::rc::Retained;
    use objc2::runtime::{Bool, NSObject, NSObjectProtocol, ProtocolObject};
    use objc2::{AllocAnyThread, define_class, msg_send};
    use objc2_foundation::{NSError, NSString};
    use objc2_user_notifications::{
        UNAuthorizationOptions, UNAuthorizationStatus, UNMutableNotificationContent,
        UNNotification, UNNotificationPresentationOptions, UNNotificationRequest,
        UNNotificationResponse, UNNotificationSettings, UNNotificationSound,
        UNUserNotificationCenter, UNUserNotificationCenterDelegate,
    };
    use superviser_backend::notify::{NativeNotification, NotifyTarget, set_native_notifier};
    use tokio::sync::mpsc;

    const UNKNOWN: i8 = -1;
    const NOT_DETERMINED: i8 = 0;
    const DENIED: i8 = 1;
    const AUTHORIZED: i8 = 2;

    static AUTH: AtomicI8 = AtomicI8::new(UNKNOWN);
    static NONCE: AtomicU64 = AtomicU64::new(0);
    static CLICKS: OnceLock<mpsc::UnboundedSender<Option<NotifyTarget>>> = OnceLock::new();

    pub(super) fn permission_denied() -> bool {
        AUTH.load(Ordering::Acquire) == DENIED
    }

    /// The notification center throws without a bundle identifier, so only use it from an app
    /// bundle: `<name>.app/Contents/MacOS/<exe>` beside `Contents/Info.plist`.
    fn in_app_bundle() -> bool {
        let Ok(exe) = std::env::current_exe() else {
            return false;
        };
        let Some(contents) = exe.parent().and_then(|macos| macos.parent()) else {
            return false;
        };
        contents.join("Info.plist").is_file()
            && contents
                .parent()
                .and_then(|app| app.extension())
                .is_some_and(|ext| ext == "app")
    }

    fn center() -> Retained<UNUserNotificationCenter> {
        UNUserNotificationCenter::currentNotificationCenter()
    }

    fn store_status(status: UNAuthorizationStatus) {
        let value = if status == UNAuthorizationStatus::NotDetermined {
            NOT_DETERMINED
        } else if status == UNAuthorizationStatus::Denied {
            DENIED
        } else {
            AUTHORIZED
        };
        AUTH.store(value, Ordering::Release);
    }

    define_class!(
        #[unsafe(super(NSObject))]
        #[name = "SuperviserNotificationDelegate"]
        struct Delegate;

        unsafe impl NSObjectProtocol for Delegate {}

        unsafe impl UNUserNotificationCenterDelegate for Delegate {
            #[unsafe(method(userNotificationCenter:didReceiveNotificationResponse:withCompletionHandler:))]
            fn did_receive(
                &self,
                _center: &UNUserNotificationCenter,
                response: &UNNotificationResponse,
                completion_handler: &block2::DynBlock<dyn Fn()>,
            ) {
                let id = response.notification().request().identifier().to_string();
                if let Some(tx) = CLICKS.get() {
                    let _ = tx.send(super::target_from_identifier(&id));
                }
                completion_handler.call(());
            }

            #[unsafe(method(userNotificationCenter:willPresentNotification:withCompletionHandler:))]
            fn will_present(
                &self,
                _center: &UNUserNotificationCenter,
                _notification: &UNNotification,
                completion_handler: &block2::DynBlock<dyn Fn(UNNotificationPresentationOptions)>,
            ) {
                // The callers already decided this is worth showing while the app is in front
                // (another thread, or nobody looking at the window).
                completion_handler.call((UNNotificationPresentationOptions::Banner
                    | UNNotificationPresentationOptions::List
                    | UNNotificationPresentationOptions::Sound,));
            }
        }
    );

    impl Delegate {
        fn new() -> Retained<Self> {
            unsafe { msg_send![Self::alloc(), init] }
        }
    }

    fn post(n: &NativeNotification) {
        let content = UNMutableNotificationContent::new();
        content.setTitle(&NSString::from_str(&n.title));
        if let Some(subtitle) = &n.subtitle {
            content.setSubtitle(&NSString::from_str(subtitle));
        }
        content.setBody(&NSString::from_str(&n.body));
        content.setSound(Some(&UNNotificationSound::defaultSound()));
        let nonce = NONCE.fetch_add(1, Ordering::Relaxed);
        let id = super::request_identifier(n.target.as_ref(), nonce);
        let request = UNNotificationRequest::requestWithIdentifier_content_trigger(
            &NSString::from_str(&id),
            &content,
            None,
        );
        let done = RcBlock::new(|error: *mut NSError| {
            if let Some(error) = unsafe { error.as_ref() } {
                tracing::debug!("notification not delivered: {}", error.localizedDescription());
            }
        });
        center().addNotificationRequest_withCompletionHandler(&request, Some(&done));
    }

    /// Asks for permission, then posts `then` if it was granted.
    pub(super) fn request_permission(then: Option<NativeNotification>) {
        if !in_app_bundle() || AUTH.load(Ordering::Acquire) == AUTHORIZED {
            if let Some(n) = then.filter(|_| in_app_bundle()) {
                post(&n);
            }
            return;
        }
        let handler = RcBlock::new(move |granted: Bool, _error: *mut NSError| {
            AUTH.store(
                if granted.as_bool() { AUTHORIZED } else { DENIED },
                Ordering::Release,
            );
            if granted.as_bool()
                && let Some(n) = &then
            {
                post(n);
            }
        });
        center().requestAuthorizationWithOptions_completionHandler(
            UNAuthorizationOptions::Alert | UNAuthorizationOptions::Sound,
            &handler,
        );
    }

    fn send(n: NativeNotification) -> bool {
        match AUTH.load(Ordering::Acquire) {
            AUTHORIZED => post(&n),
            // The user turned notifications off for the app; don't route around that.
            DENIED => tracing::debug!("notifications are turned off for the app"),
            _ => request_permission(Some(n)),
        }
        true
    }

    /// Sets up the notification center in the app bundle; `None` elsewhere (AppleScript stays).
    pub(super) fn install() -> Option<mpsc::UnboundedReceiver<Option<NotifyTarget>>> {
        if !in_app_bundle() {
            return None;
        }
        let (tx, rx) = mpsc::unbounded_channel();
        CLICKS.set(tx).ok()?;
        let delegate = Delegate::new();
        center().setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
        // The center holds its delegate weakly; it lives as long as the app.
        std::mem::forget(delegate);
        let settings = RcBlock::new(|settings: NonNull<UNNotificationSettings>| {
            store_status(unsafe { settings.as_ref() }.authorizationStatus());
        });
        center().getNotificationSettingsWithCompletionHandler(&settings);
        set_native_notifier(Box::new(send));
        Some(rx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifiers_round_trip_the_thread() {
        let target = NotifyTarget {
            project_id: Some("proj".into()),
            session_id: "ses_1".into(),
        };
        let id = request_identifier(Some(&target), 7);
        assert_eq!(target_from_identifier(&id), Some(target));
        let no_project = NotifyTarget {
            project_id: None,
            session_id: "ses_2".into(),
        };
        let id = request_identifier(Some(&no_project), 8);
        assert_eq!(target_from_identifier(&id), Some(no_project));
        assert_eq!(target_from_identifier(&request_identifier(None, 9)), None);
        assert_eq!(target_from_identifier("something else"), None);
    }
}
