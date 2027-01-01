//! Broadcast mode: while on, text shown on screen (transcripts, tool output, chat titles,
//! desktop notifications) has email addresses, IP addresses and credentials replaced with
//! `•••`, for screen sharing and streaming. Masking happens only where text is displayed;
//! stored chats, copies and what the model sees are unchanged. Off at each launch.

use std::borrow::Cow;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicBool, Ordering};

use regex::Regex;

static ENABLED: AtomicBool = AtomicBool::new(false);

pub fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

pub fn set_enabled(on: bool) {
    ENABLED.store(on, Ordering::Relaxed);
}

/// What a masked value is shown as.
pub const MASK: &str = "•••";

static EMAIL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b[a-z0-9][a-z0-9._%+-]*@[a-z0-9](?:[a-z0-9-]*[a-z0-9])?(?:\.[a-z0-9](?:[a-z0-9-]*[a-z0-9])?)*\.[a-z]{2,}\b").unwrap()
});
static IPV4: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b(?:\d{1,3}\.){3}\d{1,3}(?:/\d{1,2})?\b").unwrap());
/// Full or `::`-compressed IPv6 with at least four groups (so `12:30:45` stays).
static IPV6: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:\b(?:[0-9a-f]{1,4}:){7}[0-9a-f]{1,4}\b|(?:\b[0-9a-f]{1,4})?(?::[0-9a-f]{1,4}){0,6}::(?:[0-9a-f]{1,4}(?::[0-9a-f]{1,4}){0,6}\b)?)").unwrap()
});

/// `text` as broadcast mode shows it: unchanged (borrowed) when off or nothing matches.
pub fn shown(text: &str) -> Cow<'_, str> {
    if enabled() { mask(text) } else { Cow::Borrowed(text) }
}

/// `text` with emails, IP addresses and credentials replaced by [`MASK`].
pub fn mask(text: &str) -> Cow<'_, str> {
    let mut spans: Vec<(usize, usize)> = Vec::new();
    for found in superviser_scan::credentials::find(text) {
        // Named secrets (`API_KEY=…`, `Authorization: Bearer …`) keep their name.
        spans.push(found.value);
    }
    spans.extend(EMAIL.find_iter(text).map(|m| (m.start(), m.end())));
    spans.extend(IPV4.find_iter(text).filter(|m| is_address_v4(text, m.start(), m.as_str())).map(|m| (m.start(), m.end())));
    spans.extend(
        IPV6.find_iter(text)
            .map(|m| {
                // The pattern may start on a separator colon (`host:2001:db8::1`); leave it out.
                let s = m.as_str();
                let start = if s.starts_with(':') && !s.starts_with("::") { m.start() + 1 } else { m.start() };
                (start, m.end())
            })
            .filter(|&(start, end)| is_address_v6(text, start, end)),
    );
    if spans.is_empty() {
        return Cow::Borrowed(text);
    }
    spans.sort_unstable();
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;
    for (start, end) in spans {
        if end <= cursor || start >= end || !text.is_char_boundary(start) || !text.is_char_boundary(end) {
            continue;
        }
        let start = start.max(cursor);
        out.push_str(&text[cursor..start]);
        out.push_str(MASK);
        cursor = end;
    }
    out.push_str(&text[cursor..]);
    Cow::Owned(out)
}

/// A dotted quad that's an address worth hiding: octets ≤ 255, not loopback / unspecified,
/// and not part of a version string (`v1.2.3.4`, `1.2.3.4.5`).
fn is_address_v4(text: &str, start: usize, quad: &str) -> bool {
    let before = text[..start].chars().next_back();
    if matches!(before, Some('v' | 'V' | '.')) {
        return false;
    }
    let after = &text[start + quad.len()..];
    if after.starts_with('.') && after[1..].starts_with(|c: char| c.is_ascii_digit()) {
        return false;
    }
    let addr = quad.split('/').next().unwrap_or(quad);
    let octets: Vec<u16> = addr.split('.').filter_map(|o| o.parse().ok()).collect();
    octets.len() == 4
        && octets.iter().all(|&o| o <= 255)
        && octets[0] != 127
        && octets != [0, 0, 0, 0]
}

fn is_address_v6(text: &str, start: usize, end: usize) -> bool {
    let s = &text[start..end];
    // Rust paths (`a::b`) and C++ scopes are words around `::`; require hex groups on both
    // sides of a compressed form, or a full eight-group address.
    let groups = s.split(':').filter(|g| !g.is_empty()).count();
    // A single neighbouring `:` is common in logs (`fe80::1: no route`, `host:2001:db8::1`);
    // only a neighbouring `::` marks a path segment.
    let before = &text[..start];
    let after = &text[end..];
    let around_ok = !before.ends_with(|c: char| c.is_alphanumeric() || c == '_')
        && !before.ends_with("::")
        && !after.starts_with(|c: char| c.is_alphanumeric() || c == '_')
        && !after.starts_with("::");
    if !around_ok || s == "::" || s == "::1" {
        return false;
    }
    if s.contains("::") {
        groups >= 2 && s.split("::").all(|side| !side.is_empty() || groups >= 3) && s.chars().any(|c| c.is_ascii_digit())
    } else {
        groups == 8
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks_emails_ips_and_credentials() {
        assert_eq!(mask("mail jane.doe@example.co.uk now"), "mail ••• now");
        assert_eq!(mask("ssh 192.168.1.20 and 10.0.0.0/8"), "ssh ••• and •••");
        assert_eq!(mask("host 2001:db8:85a3::8a2e:370:7334 up"), "host ••• up");
        assert_eq!(mask("fe80:0:0:0:202:b3ff:fe1e:8329"), "•••");
        assert_eq!(mask("fe80::1: No route to host"), "•••: No route to host");
        assert_eq!(mask("host:2001:db8::1"), "host:•••");
        assert_eq!(mask("key sk-proj-abc123def456ghi789jkl"), "key •••");
        assert_eq!(mask("token ghp_abcdefghijklmnopqrstuvwxyz0123"), "token •••");
        assert_eq!(mask("AKIAABCDEFGHIJKLMNOP"), "•••");
        assert_eq!(mask("export OPENAI_API_KEY=Zx81kq0PlmW7v2Lr"), "export OPENAI_API_KEY=•••");
        assert_eq!(mask("Authorization: Bearer abcdefgh12345678"), "Authorization: Bearer •••");
    }

    #[test]
    fn leaves_ordinary_text_alone() {
        for text in [
            "version v1.2.3.4 and 1.2.3.4.5",
            "at 12:30:45 on 2026-12-30",
            "listening on 127.0.0.1:8080 and 0.0.0.0",
            "std::fs::read and Foo::bar::baz",
            "commit 3f2a9c1e8b7d6a5f4e3d2c1b0a9f8e7d6c5b4a39",
            "300.1.2.3 is not an address",
            "a::b, ::1 and a lone ::",
        ] {
            assert_eq!(mask(text), text, "{text}");
            assert!(matches!(mask(text), Cow::Borrowed(_)));
        }
    }

    #[test]
    fn shown_follows_the_switch() {
        let text = "me@example.com";
        set_enabled(false);
        assert_eq!(shown(text), text);
        set_enabled(true);
        assert_eq!(shown(text), MASK);
        set_enabled(false);
    }
}
