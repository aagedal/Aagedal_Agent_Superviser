//! Render-time side of broadcast mode (see `superviser_backend::broadcast`): text passes
//! through [`shown`] just before it's put on screen. Masked results are memoized, since the
//! same transcript text is drawn on every frame.

use std::cell::RefCell;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};

use gpui_kit::SharedString;

pub fn on() -> bool {
    superviser_backend::broadcast::enabled()
}

/// Turns broadcast mode on or off and redraws every window.
pub fn set(on: bool, cx: &mut gpui_kit::App) {
    superviser_backend::broadcast::set_enabled(on);
    if cx.has_global::<crate::windows::AppGlobals>() {
        cx.global::<crate::windows::AppGlobals>().refresh_tray();
    }
    cx.refresh_windows();
}

const MAX_CACHED: usize = 4096;

thread_local! {
    static CACHE: RefCell<HashMap<(u64, usize), SharedString>> = RefCell::new(HashMap::new());
}

/// `text` as it should be drawn: masked while broadcast mode is on.
pub fn shown(text: &str) -> SharedString {
    if !on() {
        return SharedString::from(text.to_string());
    }
    masked(text)
}

/// Like [`shown`], as an owned `String` (for APIs that take one).
pub fn shown_string(text: &str) -> String {
    if !on() {
        return text.to_string();
    }
    masked(text).to_string()
}

fn masked(text: &str) -> SharedString {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut hasher);
    let key = (hasher.finish(), text.len());
    CACHE.with(|cache| {
        if let Some(hit) = cache.borrow().get(&key) {
            return hit.clone();
        }
        let value = SharedString::from(superviser_backend::broadcast::mask(text).into_owned());
        let mut cache = cache.borrow_mut();
        if cache.len() >= MAX_CACHED {
            cache.clear();
        }
        cache.insert(key, value.clone());
        value
    })
}
