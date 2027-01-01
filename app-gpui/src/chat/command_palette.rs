//! Keyboard-first Command Palette (`⌘K`) for jumping to threads, projects, models, and actions.

use gpui_kit::assets::IconName;
use gpui_kit::component::input::Input;
use gpui_kit::component::theme::{ActiveTheme, ThemeMode};
use gpui_kit::component::{Icon, Sizable, h_flex, v_flex};
use gpui_kit::{
    App, Context, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, Window, div, px,
};
use superviser_backend::{AppMode, LoadState};

use super::*;

#[derive(Clone)]
pub(super) enum PaletteAction {
    NewChatQuick,
    NewChatPickProject,
    ToggleSidebar,
    ToggleDiffDrawer,
    ToggleFilesViewer,
    ToggleTerminal,
    ToggleSplitThread,
    OpenPreviewPanel,
    ToggleInfoPanel,
    ToggleDeskDrawer,
    CycleChatMode,
    OpenModelPicker,
    OpenReasoningPicker,
    StepReasoning(isize),
    OpenProjectFilter,
    ToggleGitCommit,
    ToggleSkills,
    ToggleMemory,
    CopyLastReply,
    PinCurrentChat,
    SnoozeCurrentChat,
    ArchiveCurrentChat,
    FinishCleanupWorktree,
    RenameCurrentChat,
    UndoCheckpoint,
    RedoCheckpoint,
    CompactContext,
    ExportTranscriptMarkdown,
    ExportTranscriptJson,
    HandoffThread,
    ContinueOnMachine(String),
    FreshReview,
    RunDoctor,
    ToggleEditMode,
    ShowToolsStatus,
    SetToolPreset(ToolPreset),
    OpenTranscriptFind,
    PreviousTurn,
    NextTurn,
    CycleToolVisibility,
    ToggleTurnStats,
    ToggleBroadcast,
    ToggleSideChat,
    ClearSessionDivider,
    PopOutCurrentThread,
    EnhancePromptImprove,
    EnhancePromptRephrase,
    CopyPromptLink,
    CopyPromptLinkWithContext,
    CopyThreadPromptLink,
    NewThreadGroup,
    CycleThemePreset,
    ToggleSidebarDensity,
    CycleMonoFont,
    ToggleSidebarFilters,
    ToggleAllTools,
    ToggleAllThinking,
    ToggleShortcutsHelp,
    OpenSettings,
    OpenAutomations,
    OpenLearn,
    SwitchToServerMode,
    OpenThread {
        project_id: String,
        session_id: String,
        engine: ChatEngine,
    },
    MoveThreadToProject(String),
    FilterProject(String),
    SelectModel(String),
}

#[derive(Clone)]
pub(super) struct PaletteEntry {
    pub(super) category: &'static str,
    pub(super) title: String,
    pub(super) subtitle: Option<String>,
    pub(super) shortcut: Option<&'static str>,
    pub(super) icon: IconName,
    pub(super) badge: Option<(&'static str, bool)>,
    pub(super) action: PaletteAction,
    pub(super) score: i32,
}

pub(super) fn palette_section_label(entry: &PaletteEntry) -> &'static str {
    if entry.badge.is_some_and(|(_, warn)| warn) {
        "NEEDS ATTENTION"
    } else {
        match entry.category {
            "Thread" => "THREADS",
            "Action" => "COMMANDS",
            "Project" => "PROJECTS",
            "Model" => "MODELS",
            _ => "OTHER",
        }
    }
}

/// Maps a logical `PaletteEntry` index to its visual child index inside `command-palette-list`,
/// accounting for the section header rows rendered whenever `palette_section_label` changes.
pub(super) fn command_palette_visual_row_index(
    entries: &[PaletteEntry],
    entry_idx: usize,
) -> usize {
    if entries.is_empty() || entry_idx == 0 {
        return 0;
    }
    let mut visual_idx = 0usize;
    let mut last_section: Option<&'static str> = None;
    for (idx, entry) in entries.iter().enumerate() {
        let section = palette_section_label(entry);
        if last_section != Some(section) {
            last_section = Some(section);
            visual_idx += 1;
        }
        if idx == entry_idx {
            return visual_idx;
        }
        visual_idx += 1;
    }
    visual_idx.saturating_sub(1)
}

/// The session id of the highlighted row when it is a thread.
pub(super) fn highlighted_thread(entries: &[PaletteEntry], selected: usize) -> Option<String> {
    if entries.is_empty() {
        return None;
    }
    match &entries.get(selected.min(entries.len() - 1))?.action {
        PaletteAction::OpenThread { session_id, .. } => Some(session_id.clone()),
        _ => None,
    }
}

/// `⌘C` on macOS, `Ctrl+C` elsewhere.
fn copy_shortcut_label() -> &'static str {
    if cfg!(target_os = "macos") { "⌘C" } else { "Ctrl+C" }
}

fn fuzzy_score(haystack: &str, query: &str) -> Option<i32> {
    if query.is_empty() {
        return Some(0);
    }
    let h = haystack.to_ascii_lowercase();
    let q = query.to_ascii_lowercase();
    if h == q {
        return Some(1000);
    }
    if h.starts_with(&q) {
        return Some(700 - (h.len() as i32).min(200));
    }
    if let Some(pos) = h.find(&q) {
        let word_bonus = if pos == 0 || !h.as_bytes()[pos - 1].is_ascii_alphanumeric() {
            150
        } else {
            0
        };
        return Some(450 + word_bonus - (pos as i32).min(150));
    }
    // Subsequence match
    let mut hi = h.chars();
    let mut matched = 0i32;
    for qc in q.chars() {
        if hi.any(|c| c == qc) {
            matched += 1;
        } else {
            return None;
        }
    }
    Some(100 + matched * 8 - (h.len() as i32).min(120))
}

impl ChatWindow {
    pub(super) fn open_command_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.close_all_header_popovers();
        self.active_modal = Some(ActiveModal::CommandPalette);
        self.command_palette_selected = 0;
        self.command_palette_scroll.scroll_to_item(0);
        self.command_palette_search.update(cx, |s, cx| {
            s.set_value("", window, cx);
            s.focus(window, cx);
        });
        cx.notify();
    }

    /// Whether text is selected in the palette's search field.
    pub(super) fn command_palette_search_has_selection(&self, cx: &App) -> bool {
        !self.command_palette_search.read(cx).selected_range().is_empty()
    }

    pub(super) fn close_command_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.active_modal, Some(ActiveModal::CommandPalette)) {
            self.active_modal = None;
        }
        self.focus_composer(window, cx);
        cx.notify();
    }

    pub(super) fn command_palette_entries(&self, cx: &App) -> Vec<PaletteEntry> {
        let raw_query = self.command_palette_search.read(cx).value().trim().to_string();
        let (scope_filter, query) = if let Some(rest) = raw_query.strip_prefix('>') {
            (Some("Action"), rest.trim().to_string())
        } else if let Some(rest) = raw_query.strip_prefix('#') {
            (Some("Thread"), rest.trim().to_string())
        } else if let Some(rest) = raw_query.strip_prefix('@') {
            (Some("Project"), rest.trim().to_string())
        } else if let Some(rest) = raw_query.strip_prefix('!') {
            (Some("Model"), rest.trim().to_string())
        } else {
            (None, raw_query)
        };
        let include_cat = |cat: &'static str| scope_filter.is_none_or(|s| s == cat);
        let mut entries: Vec<PaletteEntry> = Vec::new();

        let mut push_action = |title: &str,
                               subtitle: Option<&str>,
                               shortcut: Option<&'static str>,
                               icon: IconName,
                               keywords: &str,
                               action: PaletteAction,
                               base_priority: i32| {
            if !include_cat("Action") {
                return;
            }
            let search_text = format!("{title} {} {keywords}", subtitle.unwrap_or(""));
            if let Some(s) = fuzzy_score(&search_text, &query) {
                entries.push(PaletteEntry {
                    category: "Action",
                    title: title.to_string(),
                    subtitle: subtitle.map(str::to_string),
                    shortcut,
                    icon,
                    badge: None,
                    action,
                    score: if query.is_empty() { base_priority } else { s + 120 },
                });
            }
        };

        push_action(
            "New chat (pick or create project)…",
            Some("Choose an existing project or create a new one"),
            Some("⌘N"),
            IconName::FolderOpen,
            "new thread project picker create",
            PaletteAction::NewChatPickProject,
            950,
        );
        push_action(
            "New chat in current project",
            Some("Start a fresh draft thread immediately"),
            Some("⌘⇧N"),
            IconName::Plus,
            "new thread draft create quick",
            PaletteAction::NewChatQuick,
            940,
        );
        push_action(
            if self.sidebar_collapsed { "Show sidebar" } else { "Hide sidebar" },
            Some("Toggle the left thread & project sidebar"),
            Some("⌘B"),
            IconName::PanelLeft,
            "sidebar panel collapse",
            PaletteAction::ToggleSidebar,
            930,
        );
        if !self.chat_mode.is_desk() {
            push_action(
                if self.show_diff_drawer { "Close Diff Review Drawer" } else { "Open Diff Review Drawer" },
                Some("Inspect working tree and chat diffs"),
                Some("⌘⇧D"),
                IconName::GitCompare,
                "diff review changes git",
                PaletteAction::ToggleDiffDrawer,
                920,
            );
        }
        push_action(
            if self.is_right_dock_visible()
                && self.active_right_dock_tab() == file_viewer::RightDockTab::Files
            {
                "Close Files & Code Viewer"
            } else {
                "Open Files & Code Viewer"
            },
            Some("Browse and read workspace files with syntax highlighting inside the right dock"),
            Some("⌘O"),
            IconName::FileCode,
            "files code viewer browse tree inspect open",
            PaletteAction::ToggleFilesViewer,
            923,
        );
        push_action(
            if self.show_terminal_drawer {
                "Hide integrated Terminal"
            } else {
                "Open integrated Terminal"
            },
            Some("Toggle the per-thread bottom terminal drawer bound to the active project/worktree"),
            Some("⌘J"),
            IconName::Terminal,
            "terminal shell console run command script pty",
            PaletteAction::ToggleTerminal,
            924,
        );
        push_action(
            if self.split_thread_pane.is_some() {
                "Close Split Thread View"
            } else {
                "Open Split Thread View (side-by-side)"
            },
            Some("View a second thread side-by-side in the same window"),
            Some("⌘\\"),
            IconName::PanelLeft,
            "split pane side by side multi thread compare",
            PaletteAction::ToggleSplitThread,
            923,
        );
        push_action(
            "Open Live Preview tab",
            Some("Inspect detected localhost dev servers and HTML/SVG/Markdown files"),
            None,
            IconName::Globe,
            "preview browser localhost html live dev server",
            PaletteAction::OpenPreviewPanel,
            922,
        );
        push_action(
            if self.show_info_panel { "Hide Workspace Dock" } else { "Show Workspace Dock" },
            Some("Toggle workspace status, Git, tasks & context inspector"),
            Some("⌘I"),
            IconName::PanelRight,
            "inspector info panel right",
            PaletteAction::ToggleInfoPanel,
            910,
        );
        if self.engine == ChatEngine::Builtin {
            let next_mode = match self.chat_mode {
                ChatMode::Build => "Plan (read-only)",
                ChatMode::Plan => "Desk (meetings & docs)",
                ChatMode::Desk => "Build (edit & run)",
            };
            push_action(
                &format!("Switch chat mode → {next_mode}"),
                Some("Cycle Build / Plan / Desk modes"),
                Some("⇧Tab"),
                IconName::Sparkles,
                "mode build plan desk toggle",
                PaletteAction::CycleChatMode,
                905,
            );
            push_action(
                if self.show_desk_drawer { "Close Desk Drawer" } else { "Open Desk Drawer" },
                Some("Meetings, audio transcription, documents & slides"),
                Some("⌘⇧J"),
                IconName::FileText,
                "desk meetings audio docs slides",
                PaletteAction::ToggleDeskDrawer,
                900,
            );
        }
        push_action(
            "Switch model / harness",
            Some("Open local models and cloud subscription selector"),
            Some("⌘⇧M"),
            IconName::Bot,
            "model harness provider claude codex",
            PaletteAction::OpenModelPicker,
            890,
        );
        push_action(
            "Change reasoning effort",
            Some("Adjust thinking / reasoning depth"),
            Some("⌘⇧R"),
            IconName::Sparkles,
            "reasoning thinking effort",
            PaletteAction::OpenReasoningPicker,
            885,
        );
        push_action(
            "Lower reasoning effort",
            Some("Step thinking depth down one level"),
            Some("⌃⇧,"),
            IconName::Sparkles,
            "reasoning thinking effort decrease less faster down step",
            PaletteAction::StepReasoning(-1),
            884,
        );
        push_action(
            "Raise reasoning effort",
            Some("Step thinking depth up one level"),
            Some("⌃⇧."),
            IconName::Sparkles,
            "reasoning thinking effort increase more deeper up step",
            PaletteAction::StepReasoning(1),
            883,
        );
        push_action(
            "Filter sidebar by project",
            Some("Open project filter popout"),
            Some("⌘⇧P"),
            IconName::Folder,
            "project filter switch",
            PaletteAction::OpenProjectFilter,
            880,
        );
        if self.selected_project.is_some() {
            let can_git_commit = !self.chat_mode.is_desk()
                && self
                    .git_status
                    .as_ref()
                    .is_some_and(|s| s.is_repo && s.dirty_count() > 0);
            if can_git_commit {
                push_action(
                    "Git commit changes",
                    Some("Stage, draft commit message, and commit or push"),
                    Some("⌘⇧G"),
                    IconName::GitCommitHorizontal,
                    "git commit push stage",
                    PaletteAction::ToggleGitCommit,
                    875,
                );
            }
            push_action(
                "Find in current transcript",
                Some("Search messages in the active conversation"),
                Some("⌘⌥F"),
                IconName::Search,
                "find search transcript",
                PaletteAction::OpenTranscriptFind,
                860,
            );
            let has_assistant_reply = self.blocks.iter().any(|b| {
                matches!(b, ChatBlock::Assistant { text, .. } if !text.trim().is_empty())
            });
            if has_assistant_reply {
                push_action(
                    "Copy last assistant reply",
                    Some("Copy the latest response markdown to clipboard"),
                    Some("⌘⇧C"),
                    IconName::Copy,
                    "copy clipboard reply answer",
                    PaletteAction::CopyLastReply,
                    855,
                );
            }
        }
        if let (Some(pid), Some(sid)) = (self.selected_project.as_deref(), self.active_session.as_deref()) {
            let pinned_now = self.is_pinned(pid, sid);
            push_action(
                if pinned_now { "Unpin current thread" } else { "Pin current thread" },
                Some("Keep this thread pinned at the top of the sidebar"),
                None,
                if pinned_now { IconName::PinOff } else { IconName::Pin },
                "pin unpin star favorite sidebar",
                PaletteAction::PinCurrentChat,
                853,
            );
            push_action(
                "Rename current thread",
                Some("Give this conversation a custom title"),
                Some("⌘⇧U"),
                IconName::Pencil,
                "rename title thread chat",
                PaletteAction::RenameCurrentChat,
                852,
            );
            let snoozed_now = self.is_snoozed(pid, sid);
            push_action(
                if snoozed_now {
                    "Wake snoozed thread"
                } else {
                    "Snooze current thread…"
                },
                Some(if snoozed_now {
                    "Unsnooze this thread and return it to Active"
                } else {
                    "Hide this thread until later (30m, 1h, 3h, tomorrow morning, or next week)"
                }),
                Some("h"),
                IconName::Clock,
                "snooze later remind wake sleep hide thread",
                PaletteAction::SnoozeCurrentChat,
                851,
            );
            let archived_now = self.is_archived(pid, sid);
            push_action(
                if archived_now {
                    "Restore archived thread"
                } else {
                    "Archive current thread"
                },
                Some(if archived_now {
                    "Move this thread back to Active"
                } else {
                    "Move this thread to Archived (undoable, stays searchable, reopens on new messages)"
                }),
                Some("⌘⇧A"),
                if archived_now {
                    IconName::ArchiveRestore
                } else {
                    IconName::Archive
                },
                "archive settle done hide restore thread",
                PaletteAction::ArchiveCurrentChat,
                850,
            );
            if self.active_chat_worktree().is_some() {
                push_action(
                    "Finish & clean up worktree",
                    Some("Archive this thread and remove its linked Git worktree"),
                    None,
                    IconName::GitBranch,
                    "worktree cleanup finish archive remove branch",
                    PaletteAction::FinishCleanupWorktree,
                    848,
                );
            }
        }
        if self.engine == ChatEngine::Builtin && self.selected_project.is_some() {
            push_action(
                "Manage Skills",
                Some("Browse, create, or edit SKILL.md workflows"),
                None,
                IconName::Sparkles,
                "skills slash",
                PaletteAction::ToggleSkills,
                840,
            );
            push_action(
                "Project Memory",
                Some("View or edit .entropy/MEMORY.md"),
                None,
                IconName::BookOpen,
                "memory notes context",
                PaletteAction::ToggleMemory,
                835,
            );
            push_action(
                "Fresh diff review (/review)",
                Some("Run an independent read-only sub-agent review with author bias stripped"),
                None,
                IconName::Eye,
                "review diff audit fresh subagent pr",
                PaletteAction::FreshReview,
                833,
            );
            push_action(
                "Audit setup & prompts (/doctor)",
                Some("Check CLAUDE.md/AGENTS.md bloat, MEMORY.md, hidden paths, Stop gate & Auto+Judge"),
                None,
                IconName::ShieldCheck,
                "doctor audit prompt memory safety setup",
                PaletteAction::RunDoctor,
                832,
            );
            if !self.checkpoints.is_empty() && !self.busy {
                push_action(
                    "Undo last workspace checkpoint",
                    Some("Restore files from the previous turn checkpoint"),
                    None,
                    IconName::Undo2,
                    "undo checkpoint rewind",
                    PaletteAction::UndoCheckpoint,
                    830,
                );
            }
            if self.can_redo && !self.busy {
                push_action(
                    "Redo workspace checkpoint",
                    Some("Re-apply the undone checkpoint"),
                    None,
                    IconName::Redo2,
                    "redo checkpoint",
                    PaletteAction::RedoCheckpoint,
                    828,
                );
            }
            if self.active_session.is_some() && !self.blocks.is_empty() {
                push_action(
                    if self.busy {
                        "Queue context compaction"
                    } else {
                        "Compact conversation context"
                    },
                    Some("Summarize older turns to free context window (/compact [focus])"),
                    None,
                    IconName::Minimize2,
                    "compact context tokens summarize",
                    PaletteAction::CompactContext,
                    825,
                );
                push_action(
                    "Export transcript as Markdown",
                    Some("Save secret-masked Markdown transcript into exports/ (/export md)"),
                    None,
                    IconName::Download,
                    "export markdown md transcript save",
                    PaletteAction::ExportTranscriptMarkdown,
                    823,
                );
                push_action(
                    "Export transcript as JSON",
                    Some("Save secret-masked JSON transcript into exports/ (/export json)"),
                    None,
                    IconName::Download,
                    "export json transcript save",
                    PaletteAction::ExportTranscriptJson,
                    823,
                );
            }
            if self.active_session.is_some() && !self.busy && !self.blocks.is_empty() {
                push_action(
                    "Handoff to clean linked thread",
                    Some("Distill a crisp brief into a fresh child thread (/handoff)"),
                    None,
                    IconName::GitBranch,
                    "handoff clean child context kv cache",
                    PaletteAction::HandoffThread,
                    824,
                );
            }
            if self.active_session.is_some() && !self.blocks.is_empty() && self.backend.app.peers.is_running() {
                for v in self.backend.app.peers.views() {
                    let takes = v.live.online
                        && v.live.info.as_ref().is_some_and(|i| i.grants.tasks != superviser_backend::peers::TaskGrant::Off);
                    if takes {
                        push_action(
                            &format!("Continue on {}", v.peer.name),
                            Some("Send this thread, its commits and uncommitted changes to carry on there"),
                            None,
                            IconName::Monitor,
                            "continue handoff machine move another computer delegate",
                            PaletteAction::ContinueOnMachine(v.peer.id.clone()),
                            823,
                        );
                    }
                }
            }
            let next_edit_lbl = match self.effective_edit_mode() {
                EditMode::Replace => "Switch edit mode → Hashline",
                EditMode::Hashline => "Switch edit mode → Replace (default)",
            };
            push_action(
                next_edit_lbl,
                Some("Toggle content-hashed line-anchored editing (/edit-mode)"),
                None,
                IconName::FilePen,
                "edit-mode hashline replace anchor",
                PaletteAction::ToggleEditMode,
                822,
            );
            let active_ts = self.effective_toolset();
            push_action(
                &format!("Inspect active toolset ({})", active_ts.preset_label()),
                Some("Show enabled Entropy tools and schema budget (/tools)"),
                None,
                IconName::Wrench,
                "tools toolset preset apply_patch git_read memory board swarm",
                PaletteAction::ShowToolsStatus,
                821,
            );
            for (preset, idx) in [
                (ToolPreset::Default, 820),
                (ToolPreset::Lean, 819),
                (ToolPreset::ReadOnly, 818),
                (ToolPreset::ChatOnly, 817),
                (ToolPreset::All, 816),
            ] {
                if active_ts.matching_preset() != Some(preset) {
                    push_action(
                        &format!("Toolset → {}", preset.label()),
                        Some(preset.description()),
                        None,
                        IconName::Wrench,
                        &format!("tools toolset preset {}", preset.config_value()),
                        PaletteAction::SetToolPreset(preset),
                        idx,
                    );
                }
            }
        }
        if !self.blocks.is_empty() {
            push_action(
                "Jump to previous turn",
                Some("Step up to the previous user prompt chapter"),
                Some("⌘⇧["),
                IconName::ChevronsUpDown,
                "previous turn chapter minimap jump",
                PaletteAction::PreviousTurn,
                821,
            );
            push_action(
                "Jump to next turn",
                Some("Step down to the next user prompt chapter"),
                Some("⌘⇧]"),
                IconName::ChevronsUpDown,
                "next turn chapter minimap jump",
                PaletteAction::NextTurn,
                820,
            );
        }
        let next_vis = self.tool_visibility.next();
        push_action(
            &format!("Tool calls in chat → {}", next_vis.label()),
            Some(next_vis.description()),
            None,
            IconName::Eye,
            "tool calls visibility zen hide successful quiet clean",
            PaletteAction::CycleToolVisibility,
            819,
        );
        push_action(
            if self.show_turn_stats {
                "Hide token stats under replies"
            } else {
                "Show token stats under replies"
            },
            Some("Input and output tokens, speed and time for each finished turn"),
            None,
            IconName::Eye,
            "turn stats tokens input output prompt completion cached tok/s speed footer usage",
            PaletteAction::ToggleTurnStats,
            818,
        );
        push_action(
            if crate::broadcast::on() {
                "Turn off broadcast mode"
            } else {
                "Turn on broadcast mode"
            },
            Some("Hide emails, IP addresses and keys on screen while sharing or streaming"),
            None,
            IconName::EyeOff,
            "broadcast streaming screen share sharing presentation privacy hide mask redact secrets emails ip",
            PaletteAction::ToggleBroadcast,
            818,
        );
        push_action(
            if self.show_side_chat {
                "Close Side chat (/btw)"
            } else {
                "Open Side chat (/btw)"
            },
            Some("Ask a quick tangential question without polluting this thread"),
            None,
            IconName::MessagesSquare,
            "side chat btw tangent question",
            PaletteAction::ToggleSideChat,
            818,
        );
        if !self.blocks.is_empty() && !self.busy {
            push_action(
                "Clear context (New session divider)",
                Some("Start a fresh model context while keeping earlier messages visible (/clear)"),
                None,
                IconName::Sparkles,
                "clear reset new session divider context",
                PaletteAction::ClearSessionDivider,
                817,
            );
        }
        if self.selected_project.is_some() && self.active_session.is_some() {
            push_action(
                "Pop out thread in new window",
                Some("Open this thread in its own dedicated desktop window"),
                None,
                IconName::ExternalLink,
                "pop out window detach thread multi monitor",
                PaletteAction::PopOutCurrentThread,
                816,
            );
        }
        push_action(
            "Enhance prompt: Improve",
            Some("Rewrite your current draft for clarity and structure using the loaded local model"),
            None,
            IconName::Sparkles,
            "enhance improve prompt rewrite polish",
            PaletteAction::EnhancePromptImprove,
            816,
        );
        push_action(
            "Enhance prompt: Rephrase",
            Some("Rephrase your draft to be concise and direct (great after voice dictation)"),
            None,
            IconName::Sparkles,
            "rephrase prompt clean dictation rewrite",
            PaletteAction::EnhancePromptRephrase,
            815,
        );
        if !self.composer.read(cx).value().trim().is_empty() {
            push_action(
                "Copy prompt link",
                Some("Copy a superviser:// link that opens your draft as a new prompt"),
                None,
                IconName::Link2,
                "share url deep link superviser draft prompt copy clipboard",
                PaletteAction::CopyPromptLink,
                814,
            );
            if self.selected_project.is_some() {
                push_action(
                    "Copy prompt link with project and model",
                    Some("Copy a link that opens your draft in this project with this model"),
                    None,
                    IconName::Link2,
                    "share url deep link superviser draft prompt copy clipboard project model",
                    PaletteAction::CopyPromptLinkWithContext,
                    813,
                );
            }
            if self.active_session.is_some() {
                push_action(
                    "Copy prompt link to this thread",
                    Some("Copy a link that puts your draft in this thread's composer"),
                    None,
                    IconName::Link2,
                    "share url deep link superviser draft prompt copy clipboard thread",
                    PaletteAction::CopyThreadPromptLink,
                    812,
                );
            }
        }
        push_action(
            "New sidebar thread group",
            Some("Group related threads across projects in the sidebar"),
            None,
            IconName::Folder,
            "thread group folder sidebar organize pin",
            PaletteAction::NewThreadGroup,
            815,
        );
        if self.engine == ChatEngine::Builtin
            && self.active_session.is_some()
            && !self.busy
            && self.active_chat_worktree().is_none()
            && let Some(cur_pid) = self.selected_project.as_deref()
        {
            for proj in self.ordered_projects("") {
                if proj.id == cur_pid {
                    continue;
                }
                push_action(
                    &format!("Move thread to {}", proj.name),
                    Some("Relocate this built-in thread and its history to another project"),
                    None,
                    IconName::FolderOpen,
                    &format!("move relocate transfer thread project {}", proj.name),
                    PaletteAction::MoveThreadToProject(proj.id.clone()),
                    814,
                );
            }
        }
        let next_preset = crate::theme::current_theme_config().preset.next();
        push_action(
            &format!("Accent theme → {}", next_preset.label()),
            Some("Cycle curated WCAG-AA accent themes (Forest, Ocean, Amber, Violet, Rose, Mono)"),
            None,
            IconName::Sparkles,
            "theme accent color palette appearance",
            PaletteAction::CycleThemePreset,
            814,
        );
        let cur_theme_cfg = crate::theme::current_theme_config();
        let next_density = cur_theme_cfg.sidebar_density.toggle();
        push_action(
            &format!("Sidebar rows → {}", next_density.label()),
            Some("Switch between quiet 1-line compact rows and comfortable multi-line cards"),
            None,
            IconName::List,
            "sidebar density compact comfortable quiet rows layout",
            PaletteAction::ToggleSidebarDensity,
            813,
        );
        let next_mono = cur_theme_cfg.mono_font.next();
        push_action(
            &format!("Code font → {}", next_mono.label()),
            Some("Cycle monospace font used in code blocks, diffs, and terminal"),
            None,
            IconName::FileCode,
            "font mono typography code sf mono jetbrains menlo",
            PaletteAction::CycleMonoFont,
            812,
        );
        push_action(
            if self.sidebar_filters_open {
                "Hide sidebar filters"
            } else {
                "Show sidebar filters"
            },
            Some("Toggle project & status filter strip in the sidebar"),
            None,
            IconName::Settings2,
            "sidebar filter project active attention",
            PaletteAction::ToggleSidebarFilters,
            811,
        );
        push_action(
            "Expand / collapse all tool cards",
            None,
            Some("⌘⇧E"),
            IconName::ChevronsUpDown,
            "tools expand collapse",
            PaletteAction::ToggleAllTools,
            815,
        );
        push_action(
            "Expand / collapse all thinking blocks",
            None,
            Some("⌘⌥T"),
            IconName::ChevronsUpDown,
            "thinking reasoning expand collapse",
            PaletteAction::ToggleAllThinking,
            810,
        );
        push_action(
            "Keyboard Shortcuts",
            Some("View full keyboard shortcut reference"),
            Some("⌘/"),
            IconName::Keyboard,
            "shortcuts help keys hotkeys",
            PaletteAction::ToggleShortcutsHelp,
            805,
        );
        push_action(
            "Open Settings",
            Some("Models, Projects, Knowledge, Speech & Safety"),
            Some("⌘,"),
            IconName::Settings,
            "settings preferences models safety",
            PaletteAction::OpenSettings,
            800,
        );
        push_action(
            "Open Automations",
            Some("Scheduled tasks & recurring agent runs"),
            Some("⌘⇧T"),
            IconName::Clock,
            "automations schedule cron tasks recurring timer",
            PaletteAction::OpenAutomations,
            798,
        );
        push_action(
            "Open Learn",
            Some("Interactive concept map & shell command explainer"),
            Some("⌘⌥L"),
            IconName::BookOpen,
            "learn docs concepts explain",
            PaletteAction::OpenLearn,
            795,
        );
        push_action(
            "Switch to Server Mode",
            Some("Guarded local API for external harnesses"),
            None,
            IconName::Globe,
            "server api mode external",
            PaletteAction::SwitchToServerMode,
            790,
        );

        // Threads across all projects (active first; archived included when searching).
        // When showing the default cap (empty query, no scope), always include every thread that
        // needs approval or is actively running even if it sits beyond the first `max_threads` rows.
        let max_threads = if query.is_empty() && scope_filter.is_none() { 10 } else { 24 };
        if include_cat("Thread") {
            let cap_unfiltered = query.is_empty() && scope_filter.is_none();
            let mut normal_count = 0usize;
            for s in &self.sessions {
                let archived = self.is_archived(&s.project_id, &s.id);
                if archived && query.is_empty() {
                    continue;
                }
                let needs_approval = self
                    .pending_approvals_by_session
                    .get(&s.id)
                    .is_some_and(|v| !v.is_empty());
                let is_busy = self.working_since_by_session.contains_key(&s.id);
                let is_priority = needs_approval || is_busy;
                if cap_unfiltered && !is_priority && normal_count >= max_threads {
                    continue;
                }
                let display_title = self.display_session_title(s);
                let search_haystack = format!(
                    "{} {} {}",
                    display_title,
                    s.project_name,
                    s.worktree_branch.as_deref().unwrap_or("")
                );
                let Some(score) = fuzzy_score(&search_haystack, &query) else {
                    continue;
                };
                let badge = if needs_approval {
                    Some(("Approval", true))
                } else if is_busy {
                    Some(("Running", false))
                } else if archived {
                    Some(("Archived", false))
                } else {
                    None
                };
                let mut sub = s.project_name.clone();
                if let Some(br) = s.worktree_branch.as_deref() {
                    sub.push_str(" · ");
                    sub.push_str(br);
                }
                entries.push(PaletteEntry {
                    category: "Thread",
                    title: display_title,
                    subtitle: Some(sub),
                    shortcut: None,
                    icon: IconName::MessageSquare,
                    badge,
                    action: PaletteAction::OpenThread {
                        project_id: s.project_id.clone(),
                        session_id: s.id.clone(),
                        engine: s.engine,
                    },
                    score: if query.is_empty() {
                        if needs_approval {
                            990
                        } else if is_busy {
                            960
                        } else {
                            760 - (normal_count as i32)
                        }
                    } else {
                        score + if needs_approval { 180 } else { 90 }
                    },
                });
                if !is_priority {
                    normal_count += 1;
                }
            }
        }

        // Projects (always searchable, shown when querying or scoped with `@`).
        if include_cat("Project") && (!query.is_empty() || scope_filter == Some("Project")) {
            let projects = self.ordered_projects("");
            for pr in projects {
                let hay = format!("{} {}", pr.name, pr.main().display());
                if let Some(score) = fuzzy_score(&hay, &query) {
                    let path_str = pr.main().display().to_string();
                    entries.push(PaletteEntry {
                        category: "Project",
                        title: pr.name,
                        subtitle: Some(path_str),
                        shortcut: None,
                        icon: IconName::Folder,
                        badge: None,
                        action: PaletteAction::FilterProject(pr.id),
                        score: score + 40,
                    });
                }
            }
        }

        // Installed local models (shown when querying or scoped with `!`).
        if include_cat("Model") && (!query.is_empty() || scope_filter == Some("Model")) {
            let loaded = self.backend.app.models();
            for m in self.backend.app.installed() {
                if self.backend.app.fit(&m.model).is_none() {
                    continue;
                }
                if let Some(score) = fuzzy_score(&m.model.name, &query) {
                    let running = loaded
                        .iter()
                        .any(|l| l.id == m.id && matches!(l.state, LoadState::Running { .. }));
                    entries.push(PaletteEntry {
                        category: "Model",
                        title: m.model.name,
                        subtitle: Some(m.model.quant.label),
                        shortcut: None,
                        icon: IconName::Cpu,
                        badge: running.then_some(("Running", false)),
                        action: PaletteAction::SelectModel(m.id),
                        score: score + 20,
                    });
                }
            }
        }

        // Group visually by category when browsing without a query so section headers stay clean.
        if query.is_empty() && scope_filter.is_none() {
            entries.sort_by(|a, b| {
                let cat_rank = |e: &PaletteEntry| -> u8 {
                    if e.badge.is_some_and(|(_, warn)| warn) {
                        0
                    } else {
                        match e.category {
                            "Thread" => 1,
                            "Action" => 2,
                            "Project" => 3,
                            _ => 4,
                        }
                    }
                };
                cat_rank(a)
                    .cmp(&cat_rank(b))
                    .then_with(|| b.score.cmp(&a.score))
            });
        } else {
            entries.sort_by_key(|a| std::cmp::Reverse(a.score));
        }
        entries.truncate(30);
        entries
    }

    pub(super) fn execute_command_palette_action(
        &mut self,
        action: PaletteAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if matches!(self.active_modal, Some(ActiveModal::CommandPalette)) {
            self.active_modal = None;
        }
        match action {
            PaletteAction::NewChatQuick => self.start_quick_new_chat(window, cx),
            PaletteAction::NewChatPickProject => self.open_new_chat_modal(window, cx),
            PaletteAction::ToggleSidebar => {
                self.sidebar_collapsed = !self.sidebar_collapsed;
                self.focus_composer(window, cx);
                cx.notify();
            }
            PaletteAction::ToggleDiffDrawer => {
                self.toggle_diff_drawer(None, cx);
                self.focus_composer(window, cx);
            }
            PaletteAction::ToggleFilesViewer => {
                self.toggle_files_viewer(window, cx);
            }
            PaletteAction::ToggleTerminal => {
                self.toggle_terminal_drawer(window, cx);
            }
            PaletteAction::ToggleSplitThread => {
                self.toggle_split_thread_view(cx);
            }
            PaletteAction::OpenPreviewPanel => {
                self.select_right_dock_tab(file_viewer::RightDockTab::Preview, cx);
            }
            PaletteAction::ToggleInfoPanel => {
                self.toggle_info_panel_drawer(cx);
                self.focus_composer(window, cx);
            }
            PaletteAction::ToggleDeskDrawer => {
                if !self.chat_mode.is_desk() && self.engine == ChatEngine::Builtin {
                    self.set_chat_mode(ChatMode::Desk, cx);
                } else {
                    self.toggle_desk_drawer(cx);
                }
                self.focus_composer(window, cx);
            }
            PaletteAction::CycleChatMode => {
                self.cycle_chat_mode(cx);
                self.focus_composer(window, cx);
            }
            PaletteAction::OpenModelPicker => {
                self.close_all_header_popovers();
                self.show_model_popover = true;
                self.refresh_enabled_provider_usage(false, cx);
                cx.notify();
            }
            PaletteAction::OpenReasoningPicker => {
                self.close_all_header_popovers();
                self.show_reasoning_popover = true;
                cx.notify();
            }
            PaletteAction::StepReasoning(delta) => {
                self.step_reasoning_effort(delta, cx);
                self.focus_composer(window, cx);
            }
            PaletteAction::OpenProjectFilter => self.open_projects_popout(window, cx),
            PaletteAction::ToggleGitCommit => self.toggle_commit_panel(window, cx),
            PaletteAction::ToggleSkills => {
                self.show_skills_panel = !self.show_skills_panel;
                if self.show_skills_panel {
                    self.refresh_skills();
                    self.show_memory_panel = false;
                    self.skill_editor = None;
                } else {
                    self.focus_composer(window, cx);
                }
                cx.notify();
            }
            PaletteAction::ToggleMemory => {
                self.toggle_memory_panel(window, cx);
            }
            PaletteAction::CopyLastReply => {
                self.copy_last_assistant_reply(window, cx);
            }
            PaletteAction::PinCurrentChat => {
                if let (Some(pid), Some(sid)) =
                    (self.selected_project.clone(), self.active_session.clone())
                {
                    self.toggle_pin_chat(pid, sid, cx);
                }
            }
            PaletteAction::SnoozeCurrentChat => {
                if let (Some(pid), Some(sid)) =
                    (self.selected_project.clone(), self.active_session.clone())
                {
                    if self.is_snoozed(&pid, &sid) {
                        self.snooze_chat(pid, sid, None, window, cx);
                    } else {
                        self.open_snooze_picker(pid, sid, cx);
                    }
                }
            }
            PaletteAction::ArchiveCurrentChat => {
                if let (Some(pid), Some(sid)) =
                    (self.selected_project.clone(), self.active_session.clone())
                {
                    let archived_now = self.is_archived(&pid, &sid);
                    self.archive_chat(pid, sid, !archived_now, window, cx);
                }
            }
            PaletteAction::FinishCleanupWorktree => {
                self.finish_and_cleanup_worktree_thread(window, cx);
            }
            PaletteAction::RenameCurrentChat => {
                if let (Some(pid), Some(sid)) =
                    (self.selected_project.clone(), self.active_session.clone())
                {
                    self.begin_rename_session(pid, sid, window, cx);
                }
            }
            PaletteAction::UndoCheckpoint => {
                self.undo_latest_checkpoint(cx);
                self.focus_composer(window, cx);
            }
            PaletteAction::RedoCheckpoint => {
                self.redo_checkpoint(cx);
                self.focus_composer(window, cx);
            }
            PaletteAction::CompactContext => {
                self.compact_current_chat(window, cx);
                self.focus_composer(window, cx);
            }
            PaletteAction::ExportTranscriptMarkdown => {
                self.export_current_chat(superviser_backend::agent::ChatExportFormat::Markdown, None, cx);
                self.focus_composer(window, cx);
            }
            PaletteAction::ExportTranscriptJson => {
                self.export_current_chat(superviser_backend::agent::ChatExportFormat::Json, None, cx);
                self.focus_composer(window, cx);
            }
            PaletteAction::ContinueOnMachine(peer_id) => {
                self.continue_on_machine(peer_id.clone(), cx);
            }
            PaletteAction::HandoffThread => {
                self.handoff_current_chat("", window, cx);
                self.focus_composer(window, cx);
            }
            PaletteAction::FreshReview => {
                self.handle_review_command("", window, cx);
                self.focus_composer(window, cx);
            }
            PaletteAction::RunDoctor => {
                self.handle_doctor_command(window, cx);
                self.focus_composer(window, cx);
            }
            PaletteAction::ToggleEditMode => {
                self.toggle_edit_mode(cx);
                self.focus_composer(window, cx);
            }
            PaletteAction::ShowToolsStatus => {
                self.handle_tools_command("status", cx);
                self.focus_composer(window, cx);
            }
            PaletteAction::SetToolPreset(preset) => {
                self.handle_tools_command(preset.config_value(), cx);
                self.focus_composer(window, cx);
            }
            PaletteAction::OpenTranscriptFind => self.toggle_transcript_find(window, cx),
            PaletteAction::PreviousTurn => {
                self.step_chapter(-1, cx);
                self.focus_composer(window, cx);
            }
            PaletteAction::NextTurn => {
                self.step_chapter(1, cx);
                self.focus_composer(window, cx);
            }
            PaletteAction::CycleToolVisibility => {
                self.cycle_tool_visibility(cx);
                self.focus_composer(window, cx);
            }
            PaletteAction::ToggleTurnStats => {
                self.toggle_turn_stats(cx);
                self.focus_composer(window, cx);
            }
            PaletteAction::ToggleBroadcast => {
                let on = !crate::broadcast::on();
                crate::broadcast::set(on, cx);
                self.show_toast(
                    if on {
                        "Broadcast mode on: emails, IP addresses and keys are hidden on screen.".into()
                    } else {
                        "Broadcast mode off".into()
                    },
                    None,
                    cx,
                );
                self.focus_composer(window, cx);
            }
            PaletteAction::ToggleSideChat => {
                if self.show_side_chat {
                    self.close_side_chat(window, cx);
                } else {
                    self.open_side_chat(None, None, window, cx);
                }
            }
            PaletteAction::ClearSessionDivider => {
                self.handle_clear_session_divider(cx);
                self.focus_composer(window, cx);
            }
            PaletteAction::PopOutCurrentThread => {
                self.pop_out_current_thread(cx);
            }
            PaletteAction::CopyPromptLink => {
                self.copy_prompt_link_from_draft(false, cx);
            }
            PaletteAction::CopyPromptLinkWithContext => {
                self.copy_prompt_link_from_draft(true, cx);
            }
            PaletteAction::CopyThreadPromptLink => {
                self.copy_thread_prompt_link_from_draft(cx);
            }
            PaletteAction::EnhancePromptImprove => {
                self.enhance_composer_prompt(
                    superviser_backend::explain::PromptEnhanceMode::Improve,
                    window,
                    cx,
                );
            }
            PaletteAction::EnhancePromptRephrase => {
                self.enhance_composer_prompt(
                    superviser_backend::explain::PromptEnhanceMode::Rephrase,
                    window,
                    cx,
                );
            }
            PaletteAction::NewThreadGroup => {
                self.sidebar_collapsed = false;
                self.show_new_group_input = true;
                self.new_group_input.update(cx, |s, cx| s.focus(window, cx));
                cx.notify();
            }
            PaletteAction::CycleThemePreset => {
                let mut cfg = crate::theme::current_theme_config();
                let next = cfg.preset.next();
                cfg.preset = next;
                cfg.accent_dark = None;
                cfg.accent_light = None;
                if let Err(e) = crate::theme::set_theme_config(cfg, cx) {
                    self.show_toast(format!("Could not switch theme: {e:#}"), None, cx);
                } else {
                    self.show_toast(format!("Switched accent theme to {}.", next.label()), None, cx);
                }
            }
            PaletteAction::ToggleSidebarDensity => {
                let mut cfg = crate::theme::current_theme_config();
                cfg.sidebar_density = cfg.sidebar_density.toggle();
                let label = cfg.sidebar_density.label();
                if let Err(e) = crate::theme::set_theme_config(cfg, cx) {
                    self.show_toast(format!("Could not update sidebar density: {e:#}"), None, cx);
                } else {
                    self.show_toast(format!("Sidebar rows set to {label}."), None, cx);
                }
            }
            PaletteAction::CycleMonoFont => {
                let mut cfg = crate::theme::current_theme_config();
                cfg.mono_font = cfg.mono_font.next();
                let label = cfg.mono_font.label();
                if let Err(e) = crate::theme::set_theme_config(cfg, cx) {
                    self.show_toast(format!("Could not update code font: {e:#}"), None, cx);
                } else {
                    self.show_toast(format!("Code font set to {label}."), None, cx);
                }
            }
            PaletteAction::ToggleSidebarFilters => {
                self.sidebar_collapsed = false;
                self.sidebar_filters_open = !self.sidebar_filters_open;
                cx.notify();
            }
            PaletteAction::ToggleAllTools => {
                self.toggle_all_tools(cx);
                self.focus_composer(window, cx);
            }
            PaletteAction::ToggleAllThinking => {
                self.toggle_all_thinking(cx);
                self.focus_composer(window, cx);
            }
            PaletteAction::ToggleShortcutsHelp => {
                self.active_modal = Some(ActiveModal::ShortcutsHelp);
                cx.notify();
            }
            PaletteAction::OpenSettings => {
                crate::windows::open_settings(None, cx);
            }
            PaletteAction::OpenAutomations => {
                crate::windows::open_automations(cx);
            }
            PaletteAction::OpenLearn => {
                crate::windows::open_learn(cx);
            }
            PaletteAction::SwitchToServerMode => {
                crate::windows::switch_mode(AppMode::Server, false, cx);
            }
            PaletteAction::OpenThread {
                project_id,
                session_id,
                engine,
            } => {
                self.open_session(project_id, session_id, engine, window, cx);
            }
            PaletteAction::MoveThreadToProject(target_pid) => {
                self.move_active_thread_to_project(target_pid, window, cx);
            }
            PaletteAction::FilterProject(pid) => {
                self.filter_project = Some(pid);
                self.refresh_sidebar_search(cx);
                self.focus_composer(window, cx);
                cx.notify();
            }
            PaletteAction::SelectModel(mid) => {
                if self.engine.is_subscription() {
                    self.request_switch_engine_with_model(ChatEngine::Builtin, Some(mid), window, cx);
                } else {
                    self.select_model(mid, cx);
                }
                if self.pending_harness_switch.is_none() {
                    self.focus_composer(window, cx);
                }
            }
        }
    }

    pub(super) fn render_command_palette(
        &self,
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let is_dark = cx.theme().mode == ThemeMode::Dark;
        let entries = self.command_palette_entries(cx);
        let selected = if entries.is_empty() {
            0
        } else {
            self.command_palette_selected.min(entries.len() - 1)
        };
        let view_close = cx.entity().downgrade();
        let copy_hint = (highlighted_thread(&entries, selected).is_some()
            && !self.command_palette_search_has_selection(cx))
        .then(|| format!("{} copy thread", copy_shortcut_label()));

        crate::ui::modal_backdrop("command-palette-backdrop", is_dark, move |window, cx| {
            if let Some(view) = view_close.upgrade() {
                view.update(cx, |this, cx| this.close_command_palette(window, cx));
            }
        })
        .items_start()
        .pt(px(72.0))
        .child(
            v_flex()
                .id("command-palette-card")
                .w(px(560.0))
                .max_w(px(620.0))
                .max_h(px(460.0))
                .rounded(crate::design::radius::XL)
                .bg(p.panel)
                .shadow(crate::design::shadow::dialog(is_dark))
                .overflow_hidden()
                .on_mouse_down(MouseButton::Left, |_, window, cx| {
                    window.prevent_default();
                    cx.stop_propagation();
                })
                .on_click(|_, _, cx| {
                    cx.stop_propagation();
                })
                // Search header
                .child(
                    h_flex()
                        .flex_shrink_0()
                        .px_3()
                        .py_2p5()
                        .gap_2()
                        .items_center()
                        .border_b_1()
                        .border_color(p.line)
                        .child(Icon::new(IconName::Search).size(px(14.0)).text_color(p.muted))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .child(Input::new(&self.command_palette_search).small()),
                        )
                        .child(crate::ui::kbd_badge("Esc", p)),
                )
                // Result rows
                .child(
                    v_flex()
                        .id("command-palette-list")
                        .flex_1()
                        .min_h_0()
                        .w_full()
                        .gap(px(2.0))
                        .overflow_y_scroll()
                        .track_scroll(&self.command_palette_scroll)
                        .p_1p5()
                        .when(entries.is_empty(), |col| {
                            col.child(
                                div()
                                    .py_6()
                                    .px_3()
                                    .text_center()
                                    .text_xs()
                                    .text_color(p.muted)
                                    .child("No matching commands, threads, projects, or models."),
                            )
                        })
                        .children({
                            let mut rendered_rows: Vec<gpui_kit::AnyElement> = Vec::new();
                            let mut last_section: Option<&'static str> = None;
                            for (idx, entry) in entries.into_iter().enumerate() {
                                let section_lbl = palette_section_label(&entry);
                                if last_section != Some(section_lbl) {
                                    last_section = Some(section_lbl);
                                    rendered_rows.push(
                                        div()
                                            .px_2p5()
                                            .pt(if idx == 0 { px(2.0) } else { px(8.0) })
                                            .pb(px(2.0))
                                            .text_size(px(10.0))
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .text_color(p.muted.opacity(0.85))
                                            .child(section_lbl)
                                            .into_any_element(),
                                    );
                                }
                                let is_sel = idx == selected;
                                let action = entry.action.clone();
                                let title: SharedString = entry.title.into();
                                let cat: SharedString = entry.category.into();
                                rendered_rows.push(
                                    h_flex()
                                        .id(("cmd-palette-row", idx))
                                        .w_full()
                                        .px_2p5()
                                        .py_2()
                                        .gap_2p5()
                                        .items_center()
                                        .rounded(crate::design::radius::MD)
                                        .cursor_pointer()
                                        .bg(if is_sel {
                                            p.selected
                                        } else {
                                            hsla(0.0, 0.0, 0.0, 0.0)
                                        })
                                        .hover(|d| d.bg(p.hover))
                                        .on_mouse_move(cx.listener(move |this, ev: &gpui_kit::MouseMoveEvent, _, cx| {
                                            let moved = this.command_palette_last_mouse.is_none_or(|prev| {
                                                let dx = (f32::from(ev.position.x) - f32::from(prev.x)).abs();
                                                let dy = (f32::from(ev.position.y) - f32::from(prev.y)).abs();
                                                dx > 2.0 || dy > 2.0
                                            });
                                            if moved {
                                                this.command_palette_last_mouse = Some(ev.position);
                                                if this.command_palette_selected != idx {
                                                    this.command_palette_selected = idx;
                                                    cx.notify();
                                                }
                                            }
                                        }))
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            cx.stop_propagation();
                                            this.execute_command_palette_action(
                                                action.clone(),
                                                window,
                                                cx,
                                            );
                                        }))
                                        .child(
                                            Icon::new(entry.icon)
                                                .size(px(14.0))
                                                .flex_shrink_0()
                                                .text_color(if is_sel { p.accent } else { p.muted }),
                                        )
                                        .child(
                                            v_flex()
                                                .flex_1()
                                                .min_w_0()
                                                .gap(px(1.0))
                                                .child(
                                                    div()
                                                        .text_sm()
                                                        .font_weight(if is_sel {
                                                            gpui_kit::FontWeight::MEDIUM
                                                        } else {
                                                            gpui_kit::FontWeight::NORMAL
                                                        })
                                                        .text_color(p.text)
                                                        .truncate()
                                                        .child(title),
                                                )
                                                .when_some(entry.subtitle, |col, sub| {
                                                    col.child(
                                                        div()
                                                            .text_size(px(11.0))
                                                            .text_color(p.muted)
                                                            .truncate()
                                                            .child(sub),
                                                    )
                                                }),
                                        )
                                        .when_some(entry.badge, |row, (label, is_warn)| {
                                            row.child(
                                                div()
                                                    .flex_shrink_0()
                                                    .px_1p5()
                                                    .py(px(1.0))
                                                    .rounded(crate::design::radius::XS)
                                                    .bg(if is_warn {
                                                        p.warn.opacity(0.18)
                                                    } else {
                                                        p.accent.opacity(0.14)
                                                    })
                                                    .text_size(px(10.0))
                                                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                    .text_color(if is_warn { p.warn } else { p.accent })
                                                    .child(label),
                                            )
                                        })
                                        .child(
                                            div()
                                                .flex_shrink_0()
                                                .text_size(px(10.0))
                                                .text_color(p.muted.opacity(0.8))
                                                .child(cat),
                                        )
                                        .when_some(entry.shortcut, |row, keys| {
                                            row.child(crate::ui::kbd_badge(keys, p))
                                        })
                                        .into_any_element(),
                                );
                            }
                            rendered_rows
                        }),
                )
                // Footer hint
                .child(
                    h_flex()
                        .flex_shrink_0()
                        .px_3()
                        .py_1p5()
                        .gap_3()
                        .items_center()
                        .justify_between()
                        .border_t_1()
                        .border_color(p.line.opacity(0.75))
                        .bg(p.bg.opacity(0.45))
                        .text_size(px(10.5))
                        .text_color(p.muted)
                        .child(match copy_hint {
                            Some(hint) => format!("↑↓ navigate · ↵ run · {hint} · Esc close"),
                            None => "↑↓ navigate · ↵ run · Esc close".to_string(),
                        })
                        .child("> commands · # threads · @ projects · ! models"),
                ),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_entry(category: &'static str, warn: bool) -> PaletteEntry {
        PaletteEntry {
            category,
            title: "Item".into(),
            subtitle: None,
            shortcut: None,
            icon: IconName::MessageSquare,
            badge: warn.then_some(("Approval", true)),
            action: PaletteAction::ToggleSidebar,
            score: 100,
        }
    }

    #[test]
    fn copy_targets_only_a_highlighted_thread_row() {
        let thread = PaletteEntry {
            action: PaletteAction::OpenThread {
                project_id: "p".into(),
                session_id: "s1".into(),
                engine: ChatEngine::Builtin,
            },
            ..mk_entry("Thread", false)
        };
        let entries = vec![mk_entry("Action", false), thread];
        assert_eq!(highlighted_thread(&entries, 1).as_deref(), Some("s1"));
        // Past the end clamps to the last row, like Enter.
        assert_eq!(highlighted_thread(&entries, 9).as_deref(), Some("s1"));
        assert_eq!(highlighted_thread(&entries, 0), None);
        assert_eq!(highlighted_thread(&[], 0), None);
    }

    #[test]
    fn visual_row_index_accounts_for_section_headers() {
        // Rendered children:
        // 0: header "NEEDS ATTENTION"
        // 1: entry 0 (warn)
        // 2: header "THREADS"
        // 3: entry 1 (Thread)
        // 4: entry 2 (Thread)
        // 5: header "COMMANDS"
        // 6: entry 3 (Action)
        let entries = vec![
            mk_entry("Thread", true),
            mk_entry("Thread", false),
            mk_entry("Thread", false),
            mk_entry("Action", false),
        ];
        assert_eq!(command_palette_visual_row_index(&entries, 0), 0);
        assert_eq!(command_palette_visual_row_index(&entries, 1), 3);
        assert_eq!(command_palette_visual_row_index(&entries, 2), 4);
        assert_eq!(command_palette_visual_row_index(&entries, 3), 6);
    }
}
