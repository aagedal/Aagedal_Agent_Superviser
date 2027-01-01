//! Settings search: a small index of the settings people look for, matched against the
//! words typed into the sidebar's search box. Choosing a result opens its page and
//! unfolds the group it sits in.

use super::SettingsTab;

/// The folded group, or panel, a setting sits in, opened when the result is chosen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Reveal {
    None,
    GeneralMoreAppearance,
    SafetyAdvanced,
    SpeechAdvanced,
    /// Models → Engine & roles.
    Engine,
    /// Models → Engine & roles → Advanced.
    EngineAdvanced,
}

/// Which mode a setting shows up in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Shown {
    Always,
    ChatOnly,
    /// Only where launch at login is supported.
    AutostartOnly,
    /// Chat mode on Linux and Windows, where Settings registers the link handler.
    LinkRegistrationOnly,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct SearchItem {
    pub title: &'static str,
    /// Other words people might type for it.
    pub keywords: &'static str,
    pub tab: SettingsTab,
    pub reveal: Reveal,
    pub shown: Shown,
}

const fn item(
    title: &'static str,
    keywords: &'static str,
    tab: SettingsTab,
    reveal: Reveal,
    shown: Shown,
) -> SearchItem {
    SearchItem {
        title,
        keywords,
        tab,
        reveal,
        shown,
    }
}

use Reveal as R;
use SettingsTab as T;
use Shown as S;

#[rustfmt::skip]
pub(super) const SEARCH_ITEMS: &[SearchItem] = &[
    // General
    item("Theme", "dark mode light mode night appearance color scheme system", T::General, R::None, S::Always),
    item("Accent color", "colour theme preset palette green blue amber violet rose mono", T::General, R::None, S::Always),
    item("Code font", "monospace typeface font jetbrains menlo fira", T::General, R::GeneralMoreAppearance, S::Always),
    item("Chat list rows", "sidebar density compact comfortable", T::General, R::GeneralMoreAppearance, S::Always),
    item("Share a theme", "theme json export import copy paste", T::General, R::GeneralMoreAppearance, S::Always),
    item("Restore appearance defaults", "reset theme default", T::General, R::GeneralMoreAppearance, S::Always),
    item("Share image file paths", "images exif attachments drag drop path", T::General, R::None, S::ChatOnly),
    item("Shrink large images", "resize screenshots image size downscale", T::General, R::None, S::ChatOnly),
    item("Turn notifications", "notifications notify desktop alert approval question failed finished done only when a thread needs you", T::General, R::None, S::ChatOnly),
    item("Pull request alerts", "notifications notify pr ci github merge", T::General, R::None, S::ChatOnly),
    item("When a usage limit is reached", "subscription usage limit 5-hour five hour weekly quota rate limit reset resume snooze claude codex antigravity", T::General, R::None, S::ChatOnly),
    item("Agents see usage limits", "agents usage limits subscription 5-hour weekly quota tool mcp read share", T::General, R::None, S::ChatOnly),
    item("Delete old tool-call output", "storage disk space cleanup clean up free space shrink chats sessions transcripts tool output", T::General, R::None, S::ChatOnly),
    item("Parallel connections", "download speed faster model downloads connections segments slow", T::General, R::None, S::Always),
    item("Open superviser:// links", "prompt links url scheme protocol handler register xdg browser", T::General, R::None, S::LinkRegistrationOnly),
    item("Open at login", "startup launch boot autostart login menu bar", T::General, R::None, S::AutostartOnly),
    item("Setup guide", "onboarding getting started wizard first run help", T::General, R::None, S::Always),
    // Models
    item("Download a model", "models catalog discover hugging face llm install local", T::Models, R::None, S::Always),
    item("Cloud subscriptions", "claude codex gemini antigravity subscription cloud provider", T::Models, R::None, S::ChatOnly),
    item("Memory reserve", "ram vram reserve memory budget other apps", T::Models, R::None, S::Always),
    item("Save conversations to disk", "resume cache conversation restore", T::Models, R::Engine, S::Always),
    item("Auto-unload idle models", "idle unload timeout free memory", T::Models, R::Engine, S::Always),
    item("Use models from other apps", "lm studio ollama omlx hugging face cache reuse", T::Models, R::Engine, S::Always),
    item("Default agents by role", "code review plan agent roles harness", T::Models, R::EngineAdvanced, S::Always),
    item("Runtime updates", "llama.cpp entropy mlx update runtime engine", T::Models, R::EngineAdvanced, S::Always),
    item("Context window limit", "context length tokens size", T::Models, R::EngineAdvanced, S::Always),
    item("KV cache", "kv cache precision quantization placement offload", T::Models, R::EngineAdvanced, S::Always),
    item("Thermal mode", "fan heat noise quiet cool speed limit temperature", T::Models, R::EngineAdvanced, S::Always),
    item("Hugging Face token", "hf token login gated faster downloads", T::Models, R::EngineAdvanced, S::Always),
    // Projects
    item("Projects", "project folders new project workspace", T::Projects, R::None, S::Always),
    item("Sandbox and isolation", "sandbox isolation linux vm container seatbelt", T::Projects, R::None, S::Always),
    item("Internet access", "network allowed hosts websites internet per project", T::Projects, R::None, S::Always),
    item("Approvals and blocked programs", "approval rules commands blocked programs permissions hidden paths", T::Projects, R::None, S::Always),
    // Safety
    item("Decision judge", "d3-mini judge second opinion warn review", T::Safety, R::None, S::Always),
    item("Harness telemetry", "telemetry privacy auto-update crash reports", T::Safety, R::SafetyAdvanced, S::Always),
    item("Network filtering for harnesses", "egress proxy allowlist registries traffic known sites", T::Safety, R::SafetyAdvanced, S::Always),
    item("Tool call log", "guard feed blocked calls history", T::Safety, R::None, S::Always),
    // Knowledge
    item("Offline Wikipedia and docs", "wikipedia mdn zim kiwix offline docs devdocs library", T::Knowledge, R::None, S::Always),
    item("Skills", "skills import skill packs guides", T::Knowledge, R::None, S::Always),
    item("News and weather", "rss feeds news weather live data", T::Knowledge, R::None, S::Always),
    // Memory
    item("Global memory", "remember preferences facts notes memory.md", T::Memory, R::None, S::Always),
    // Speech
    item("Speech models", "whisper parakeet transcription dictation voice model", T::Speech, R::None, S::Always),
    item("Transcription language", "language norwegian swedish english auto-detect", T::Speech, R::None, S::Always),
    item("Silence removal", "vad silero silence pauses", T::Speech, R::SpeechAdvanced, S::Always),
    item("Speaker labels", "diarization speakers who said", T::Speech, R::SpeechAdvanced, S::Always),
    item("Custom vocabulary", "vocabulary words terms names spelling", T::Speech, R::SpeechAdvanced, S::Always),
    item("Meeting capture", "meetings record calls system audio microphone", T::Speech, R::SpeechAdvanced, S::Always),
    // MCP tools
    item("MCP servers", "mcp tools servers integrations plugins connect", T::Mcp, R::None, S::Always),
    // Machines
    item("Machines on this network", "machines network lan pair pairing other computers peers discovery tailscale remote models delegate", T::Machines, R::None, S::Always),
    item("Tasks from and to other machines", "tasks delegate approve decline apply changes machines continue handoff", T::Machines, R::None, S::Always),
    // Help
    item("Logs", "logs troubleshooting errors debug llama-server crash", T::Logs, R::None, S::Always),
    item("Version and updates", "version update about check for updates release download restart automatic", T::About, R::None, S::Always),
];

/// Items matching `query`, best first: every typed word must start a word in the title,
/// keywords or page name; title matches rank above keyword matches.
pub(super) fn search(query: &str, chat_mode: bool, autostart: bool) -> Vec<&'static SearchItem> {
    let query = query.trim().to_lowercase();
    let words: Vec<&str> = query.split_whitespace().collect();
    if words.is_empty() {
        return Vec::new();
    }
    let mut hits: Vec<(u8, usize, &'static SearchItem)> = SEARCH_ITEMS
        .iter()
        .enumerate()
        .filter(|(_, it)| match it.shown {
            Shown::Always => true,
            Shown::ChatOnly => chat_mode,
            Shown::AutostartOnly => autostart,
            Shown::LinkRegistrationOnly => chat_mode && crate::link_registration::supported(),
        })
        .filter_map(|(ix, it)| {
            let title = it.title.to_lowercase();
            let haystack = format!("{title} {} {}", it.keywords, it.tab.label().to_lowercase());
            if !words.iter().all(|w| starts_a_word(&haystack, w)) {
                return None;
            }
            let rank = if title.starts_with(&query) {
                0
            } else if words.iter().all(|w| starts_a_word(&title, w)) {
                1
            } else {
                2
            };
            Some((rank, ix, it))
        })
        .collect();
    hits.sort_by_key(|(rank, ix, _)| (*rank, *ix));
    hits.into_iter().map(|(_, _, it)| it).collect()
}

/// Whether `word` starts one of the words in `text`, so "mem" finds "memory" but not "theme".
fn starts_a_word(text: &str, word: &str) -> bool {
    text.split(|c: char| !c.is_alphanumeric())
        .any(|token| token.starts_with(word))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_dark_mode_under_theme() {
        let hits = search("dark mode", true, true);
        assert_eq!(hits.first().map(|h| h.title), Some("Theme"));
    }

    #[test]
    fn title_prefix_ranks_first() {
        let hits = search("kv", true, true);
        assert_eq!(hits.first().map(|h| h.title), Some("KV cache"));
    }

    #[test]
    fn hides_chat_only_items_in_server_mode() {
        assert!(search("pull request", false, true).is_empty());
        assert!(!search("pull request", true, true).is_empty());
    }

    #[test]
    fn matches_word_starts_only() {
        let titles: Vec<_> = search("mem", true, true).iter().map(|h| h.title).collect();
        assert!(titles.contains(&"Global memory"));
        assert!(!titles.contains(&"Theme"));
    }

    #[test]
    fn every_word_must_match() {
        assert!(search("wikipedia xyzzy", true, true).is_empty());
        assert!(search("", true, true).is_empty());
    }

    #[test]
    fn every_item_points_at_a_settings_page() {
        let tabs = SettingsTab::for_surface(super::super::SettingsSurface::Settings);
        assert!(SEARCH_ITEMS.iter().all(|it| tabs.contains(&it.tab)));
    }
}
