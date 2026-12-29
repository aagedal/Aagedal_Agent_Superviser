//! Skydive-style local directedness ("addressee") gating for hands-free Voice Live mode.
//!
//! Distinguishes utterances intended for the AI assistant from thinking out loud, filler sounds,
//! or side conversations — completely locally, with zero cloud calls:
//! 1. **Stage 1 (0 ms deterministic):** filters pure filler/noise, binds recent multimodal drops
//!    (e.g., dragging an image onto chat/slides while saying *"put this into the presentation"*),
//!    recognizes explicit direct address (*"hey agent …"*) and quick voice commands (*"undo that"*).
//! 2. **Stage 2 (fast local LLM micro-classifier):** for ambiguous natural speech in Smart Listen
//!    mode, asks the lightest loaded local model (`max_tokens: 8`, `temperature: 0.0`, thinking
//!    disabled) strictly `YES`/`NO` whether the utterance was directed at the assistant given
//!    current workspace/presentation/conversation context.

use serde_json::json;

use crate::explain::{LocalChatRequest, complete_local_chat};
use crate::state::App;

/// Snapshot of live workspace & UI cues used to decide whether overheard speech is directed
/// at the assistant.
#[derive(Debug, Clone, Default)]
pub struct VoiceGateContext {
    /// Whether the user currently has unsent images attached in the composer.
    pub has_pending_images: bool,
    /// Whether the user dragged/pasted an image or file within the last few seconds.
    pub dropped_attachment_recently: bool,
    /// Currently open Presentation Mode deck: `(rel_path, 1-based slide_number, total_slides)`.
    pub active_presentation: Option<(String, usize, usize)>,
    /// True when the agent is currently waiting on an `ask_user` prompt or its last reply ended
    /// with a direct question (`?`).
    pub assistant_expecting_reply: bool,
    /// True when a "Was this for me?" confirmation card is currently open for a previous utterance
    /// so saying "yes" / "send it" / "no" confirms or dismisses it hands-free.
    pub pending_uncertain_prompt: bool,
    /// Short excerpt of the assistant's most recent message (for conversational continuity).
    pub last_assistant_snippet: Option<String>,
    /// Whether the agent is currently busy running a turn.
    pub agent_busy: bool,
    /// When `true` (default), ambiguous utterances go through Smart Listen addressee detection.
    /// When `false`, all non-filler speech is dispatched directly.
    pub smart_listen: bool,
}

/// Special instant local actions recognized directly from voice before invoking the LLM.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VoiceQuickAction {
    UndoLastChange,
    StopGeneration,
    /// Confirm and dispatch the held utterance shown in the "Was this for me?" card.
    ConfirmUncertain,
    /// Dismiss the held utterance shown in the "Was this for me?" card.
    DismissUncertain,
}

/// Outcome of the fast Stage 1 (0 ms) deterministic check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stage1Gate {
    /// Pure filler, noise, or empty transcript — ignore quietly.
    Ignore { reason: &'static str },
    /// Instant local UI command (e.g. `"undo that"` / `"stop"` while busy).
    QuickAction { action: VoiceQuickAction },
    /// Clearly directed at the assistant — send straight to the agent (no extra LLM check).
    Direct { cleaned_text: String, reason: &'static str },
    /// Natural speech that could be addressed to the assistant *or* thinking out loud / talking
    /// to someone else — ask the local micro-classifier.
    NeedsModelCheck { text: String },
}

/// Final addressee decision after Stage 1 (and optional Stage 2 local model check).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VoiceGateDecision {
    QuickAction { action: VoiceQuickAction },
    Direct { text: String, reason: &'static str },
    /// The classifier wasn't sure whether the utterance was directed at the assistant —
    /// play the inquisitive uncertain chime and ask "Was this for me?".
    Uncertain { text: String, reason: &'static str },
    /// Utterance was judged not addressed to the assistant. When `offer_confirm` is `true`
    /// (substantive Stage 2 speech rather than pure filler), the UI still offers a clear
    /// "Was this for me?" prompt without chiming.
    Ignored {
        text: String,
        reason: &'static str,
        offer_confirm: bool,
    },
}

const PURE_FILLERS: &[&str] = &[
    "um", "uh", "uhh", "umm", "hmm", "hm", "mm", "mhm", "mm-hmm", "mmhmm", "ah", "ahh", "oh",
    "er", "erm", "huh", "heh", "ha", "haha", "sigh", "cough", "blank", "music", "applause",
];

const SHORT_BACKCHANNELS: &[&str] = &[
    "okay", "ok", "yeah", "yep", "yup", "nope", "no", "yes", "sure", "right", "cool", "nice",
    "alright", "all right", "got it", "thanks", "thank you", "interesting", "great", "fine",
    "wait", "hold on", "one sec", "one second",
];

const WAKE_PREFIXES: &[&str] = &[
    "hey agent",
    "ok agent",
    "okay agent",
    "agent",
    "hey assistant",
    "ok assistant",
    "okay assistant",
    "assistant",
    "hey superviser",
    "hey supervisor",
    "superviser",
    "supervisor",
    "hey entropy",
    "entropy",
    "hey computer",
    "computer",
];

fn normalize_for_match(raw: &str) -> String {
    raw.trim()
        .to_lowercase()
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c.is_whitespace() {
                c
            } else {
                ' '
            }
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn strip_wake_prefix(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let lower = trimmed.to_lowercase();
    for prefix in WAKE_PREFIXES {
        if let Some(rest) = lower.strip_prefix(prefix) {
            let boundary_ok = rest.is_empty()
                || rest.starts_with(|c: char| c.is_whitespace() || matches!(c, ',' | ':' | '.' | '!' | '?'));
            if boundary_ok {
                // Slice original string to preserve casing of the remaining instruction.
                let orig_rest = trimmed[prefix.len()..]
                    .trim_start_matches(|c: char| c.is_whitespace() || matches!(c, ',' | ':' | '.'));
                if !orig_rest.is_empty() {
                    return Some(orig_rest.to_string());
                }
            }
        }
    }
    None
}

/// Evaluates Stage 1 deterministic rules (0 ms) on a locally transcribed utterance.
pub fn evaluate_stage1(raw_text: &str, ctx: &VoiceGateContext) -> Stage1Gate {
    let trimmed = raw_text.trim();
    if trimmed.is_empty() {
        return Stage1Gate::Ignore { reason: "empty" };
    }

    let norm = normalize_for_match(trimmed);
    if norm.is_empty() {
        return Stage1Gate::Ignore {
            reason: "punctuation only",
        };
    }

    // 1. Always ignore pure filler/non-speech sounds even in Always Send mode.
    if PURE_FILLERS.contains(&norm.as_str()) {
        return Stage1Gate::Ignore { reason: "filler" };
    }

    // 2. Instant local voice commands.
    if ctx.pending_uncertain_prompt {
        if matches!(
            norm.as_str(),
            "yes"
                | "yeah"
                | "yep"
                | "yup"
                | "yes send it"
                | "yeah send it"
                | "send it"
                | "yes please"
                | "yes do it"
                | "do it"
                | "that was for you"
                | "yes that was for you"
                | "for you"
                | "yes for you"
                | "sure"
                | "correct"
                | "right"
                | "go ahead"
                | "yes go ahead"
                | "send"
                | "yes send"
                | "yes it was"
                | "it was for you"
                | "yes it was for you"
                | "i was talking to you"
                | "yes i was talking to you"
                | "talking to you"
        ) {
            return Stage1Gate::QuickAction {
                action: VoiceQuickAction::ConfirmUncertain,
            };
        }
        if matches!(
            norm.as_str(),
            "no" | "nope" | "nah" | "not for you" | "no not for you" | "not you" | "no not you" | "ignore" | "dismiss" | "never mind" | "nevermind"
        ) {
            return Stage1Gate::QuickAction {
                action: VoiceQuickAction::DismissUncertain,
            };
        }
    }
    if matches!(
        norm.as_str(),
        "undo that" | "undo last change" | "undo the last change" | "revert that"
    ) {
        return Stage1Gate::QuickAction {
            action: VoiceQuickAction::UndoLastChange,
        };
    }
    if ctx.agent_busy
        && matches!(
            norm.as_str(),
            "stop" | "stop that" | "cancel" | "abort" | "never mind" | "nevermind"
        )
    {
        return Stage1Gate::QuickAction {
            action: VoiceQuickAction::StopGeneration,
        };
    }

    // 3. Explicit direct address ("hey agent, ...", "assistant, ...").
    if let Some(rest) = strip_wake_prefix(trimmed) {
        return Stage1Gate::Direct {
            cleaned_text: rest,
            reason: "direct address",
        };
    }

    // 4. Multimodal gesture binding: if the user just dropped/pasted an image/file (or has
    // pending images waiting) and spoke a real phrase, treat it as directly addressed!
    let word_count = norm.split_whitespace().count();
    if ctx.dropped_attachment_recently && word_count >= 2 {
        return Stage1Gate::Direct {
            cleaned_text: trimmed.to_string(),
            reason: "paired with dropped attachment",
        };
    }
    if ctx.has_pending_images && word_count >= 2 {
        let lower_words: Vec<&str> = norm.split_whitespace().collect();
        let references_attachment = lower_words.iter().any(|w| {
            matches!(
                *w,
                "this"
                    | "these"
                    | "image"
                    | "images"
                    | "picture"
                    | "photo"
                    | "screenshot"
                    | "chart"
                    | "slide"
                    | "slides"
                    | "presentation"
                    | "deck"
                    | "put"
                    | "add"
                    | "insert"
                    | "include"
                    | "place"
                    | "use"
                    | "attach"
                    | "replace"
            )
        });
        if references_attachment {
            return Stage1Gate::Direct {
                cleaned_text: trimmed.to_string(),
                reason: "references attached image",
            };
        }
    }

    // 5. Short backchannels ("okay", "yeah", "thanks", "hmm") are ignored unless the assistant
    // just asked a question or Always Send is on.
    if SHORT_BACKCHANNELS.contains(&norm.as_str()) {
        if ctx.assistant_expecting_reply
            && matches!(
                norm.as_str(),
                "yes" | "yeah" | "yep" | "yup" | "no" | "nope" | "sure" | "okay" | "ok"
            )
        {
            return Stage1Gate::Direct {
                cleaned_text: trimmed.to_string(),
                reason: "replying to assistant question",
            };
        }
        return Stage1Gate::Ignore {
            reason: "backchannel",
        };
    }

    // 6. If Smart Listen is turned off, dispatch every remaining non-filler utterance directly.
    if !ctx.smart_listen {
        return Stage1Gate::Direct {
            cleaned_text: trimmed.to_string(),
            reason: "always-send mode",
        };
    }

    // Single isolated words without an active question or dropped image are almost always
    // background noise or thinking aloud.
    if word_count < 2 && !ctx.assistant_expecting_reply {
        return Stage1Gate::Ignore {
            reason: "single word",
        };
    }

    Stage1Gate::NeedsModelCheck {
        text: trimmed.to_string(),
    }
}

/// Picks the lightest currently running local model (by smallest active parameter / RAM footprint)
/// when multiple models are loaded so micro-classification doesn't disturb the primary model's
/// KV cache; falls back to `preferred_model_id` / latest loaded model.
fn pick_classifier_model_id(app: &App, preferred_model_id: Option<&str>) -> Option<String> {
    let running: Vec<_> = app
        .models()
        .into_iter()
        .filter(|m| matches!(m.state, crate::state::LoadState::Running { .. }))
        .collect();
    if running.len() > 1 {
        // Prefer a secondary running model that is NOT the primary chat model (avoids evicting
        // the primary model's single-slot KV cache).
        if let Some(secondary) = running
            .iter()
            .filter(|m| Some(m.id.as_str()) != preferred_model_id)
            .min_by_key(|m| m.memory)
        {
            return Some(secondary.id.clone());
        }
    }
    preferred_model_id
        .map(str::to_string)
        .or_else(|| running.first().map(|m| m.id.clone()))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClassifierVerdict {
    Yes,
    Unsure,
    No,
}

fn parse_verdict(raw: &str) -> ClassifierVerdict {
    let cleaned = raw
        .trim()
        .to_lowercase()
        .trim_matches(|c: char| !c.is_alphanumeric())
        .to_string();
    let first = cleaned.split_whitespace().next().unwrap_or("");
    match first {
        "yes" | "y" | "true" | "addressed" | "direct" => ClassifierVerdict::Yes,
        "no" | "n" | "false" | "ignore" | "ignored" => ClassifierVerdict::No,
        _ => ClassifierVerdict::Unsure,
    }
}

/// Runs the complete two-stage local addressee check on a transcribed Voice Live utterance.
pub async fn classify_voice_utterance(
    app: &App,
    raw_text: &str,
    ctx: &VoiceGateContext,
    preferred_model_id: Option<&str>,
) -> VoiceGateDecision {
    match evaluate_stage1(raw_text, ctx) {
        Stage1Gate::Ignore { reason } => VoiceGateDecision::Ignored {
            text: raw_text.trim().to_string(),
            reason,
            offer_confirm: false,
        },
        Stage1Gate::QuickAction { action } => VoiceGateDecision::QuickAction { action },
        Stage1Gate::Direct {
            cleaned_text,
            reason,
        } => VoiceGateDecision::Direct {
            text: cleaned_text,
            reason,
        },
        Stage1Gate::NeedsModelCheck { text } => {
            let classifier_model = pick_classifier_model_id(app, preferred_model_id);
            let mut ctx_lines = Vec::new();
            if let Some((deck, slide_num, total)) = &ctx.active_presentation {
                ctx_lines.push(format!(
                    "- User is viewing presentation `{deck}` (slide {slide_num} of {total})."
                ));
            }
            if ctx.has_pending_images {
                ctx_lines.push("- User has an unsent image attached in the composer.".to_string());
            }
            if ctx.agent_busy {
                ctx_lines.push("- Assistant is currently mid-task.".to_string());
            }
            if ctx.assistant_expecting_reply {
                ctx_lines.push("- Assistant's last message asked the user a question.".to_string());
            }
            if let Some(snippet) = ctx
                .last_assistant_snippet
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let clipped: String = snippet.chars().take(180).collect();
                ctx_lines.push(format!("- Last assistant message: \"{clipped}\""));
            }
            let context_block = if ctx_lines.is_empty() {
                "- User has the coding/office AI workspace open.".to_string()
            } else {
                ctx_lines.join("\n")
            };

            let messages = vec![
                json!({
                    "role": "system",
                    "content": "You are an addressee filter for a hands-free local AI workspace assistant.\n\
Classify an overheard microphone utterance into ONE of three labels:\n\
- YES: clearly directed AT the AI assistant (a command, request, question, correction, or reply to the assistant).\n\
- UNSURE: borderline or ambiguous — might be for the assistant, mentions work/slides/code/files/tasks without clear addressee, or sounds like an incomplete request.\n\
- NO: clearly NOT for the assistant (talking to another human in the room, phone call, or unrelated personal chatter).\n\
When in doubt between UNSURE and NO, choose UNSURE.\n\
Reply with ONLY one word: YES, UNSURE, or NO."
                }),
                json!({
                    "role": "user",
                    "content": format!("Context:\n{context_block}\n\nOverheard utterance:\n\"{text}\"\n\nLabel (YES, UNSURE, or NO):")
                }),
            ];

            match complete_local_chat(
                app,
                LocalChatRequest {
                    preferred_model_id: classifier_model.as_deref(),
                    missing_model_msg: "No local model loaded for Smart Listen classification.",
                    messages,
                    temperature: 0.0,
                    max_tokens: 8,
                    timeout: std::time::Duration::from_secs(6),
                    empty_reply_msg: "Empty classifier reply.",
                },
            )
            .await
            {
                Ok(reply) => match parse_verdict(&reply) {
                    ClassifierVerdict::Yes => VoiceGateDecision::Direct {
                        text,
                        reason: "smart listen matched",
                    },
                    ClassifierVerdict::Unsure => VoiceGateDecision::Uncertain {
                        text,
                        reason: "not sure if addressed to assistant",
                    },
                    ClassifierVerdict::No => VoiceGateDecision::Ignored {
                        text,
                        reason: "not directed at assistant",
                        offer_confirm: true,
                    },
                },
                Err(e) => {
                    tracing::debug!("Smart Listen classifier unavailable ({e:#}); falling back to direct");
                    VoiceGateDecision::Direct {
                        text,
                        reason: "classifier unavailable",
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stage1_filters_fillers_and_backchannels_unless_question_pending() {
        let base = VoiceGateContext {
            smart_listen: true,
            ..Default::default()
        };
        assert!(matches!(
            evaluate_stage1("um", &base),
            Stage1Gate::Ignore { .. }
        ));
        assert!(matches!(
            evaluate_stage1("okay", &base),
            Stage1Gate::Ignore { .. }
        ));
        assert!(matches!(
            evaluate_stage1("hmm...", &base),
            Stage1Gate::Ignore { .. }
        ));

        let expecting = VoiceGateContext {
            smart_listen: true,
            assistant_expecting_reply: true,
            ..Default::default()
        };
        assert!(matches!(
            evaluate_stage1("yes", &expecting),
            Stage1Gate::Direct { .. }
        ));
    }

    #[test]
    fn stage1_binds_dropped_image_immediately() {
        let ctx = VoiceGateContext {
            dropped_attachment_recently: true,
            has_pending_images: true,
            smart_listen: true,
            ..Default::default()
        };
        assert_eq!(
            evaluate_stage1("Put this into the presentation", &ctx),
            Stage1Gate::Direct {
                cleaned_text: "Put this into the presentation".to_string(),
                reason: "paired with dropped attachment",
            }
        );
    }

    #[test]
    fn stage1_strips_wake_prefix_and_handles_quick_actions() {
        let ctx = VoiceGateContext {
            smart_listen: true,
            agent_busy: true,
            ..Default::default()
        };
        assert_eq!(
            evaluate_stage1("Hey agent, tighten slide 2", &ctx),
            Stage1Gate::Direct {
                cleaned_text: "tighten slide 2".to_string(),
                reason: "direct address",
            }
        );
        assert_eq!(
            evaluate_stage1("undo that", &ctx),
            Stage1Gate::QuickAction {
                action: VoiceQuickAction::UndoLastChange
            }
        );
        assert_eq!(
            evaluate_stage1("stop", &ctx),
            Stage1Gate::QuickAction {
                action: VoiceQuickAction::StopGeneration
            }
        );
    }

    #[test]
    fn stage1_routes_ambiguous_speech_to_model_check_in_smart_listen() {
        let smart = VoiceGateContext {
            smart_listen: true,
            ..Default::default()
        };
        assert!(matches!(
            evaluate_stage1("I wonder if I should grab coffee", &smart),
            Stage1Gate::NeedsModelCheck { .. }
        ));

        let always = VoiceGateContext {
            smart_listen: false,
            ..Default::default()
        };
        assert!(matches!(
            evaluate_stage1("Put this on slide 3", &always),
            Stage1Gate::Direct { .. }
        ));
    }

    #[test]
    fn stage1_confirms_or_dismisses_pending_uncertain_prompt_by_voice() {
        let ctx = VoiceGateContext {
            smart_listen: true,
            pending_uncertain_prompt: true,
            ..Default::default()
        };
        assert_eq!(
            evaluate_stage1("Yes", &ctx),
            Stage1Gate::QuickAction {
                action: VoiceQuickAction::ConfirmUncertain
            }
        );
        assert_eq!(
            evaluate_stage1("That was for you", &ctx),
            Stage1Gate::QuickAction {
                action: VoiceQuickAction::ConfirmUncertain
            }
        );
        assert_eq!(
            evaluate_stage1("no, not for you", &ctx),
            Stage1Gate::QuickAction {
                action: VoiceQuickAction::DismissUncertain
            }
        );
    }

    #[test]
    fn stage1_accepts_extra_confirm_phrases_only_while_prompt_is_pending() {
        let pending = VoiceGateContext {
            smart_listen: true,
            pending_uncertain_prompt: true,
            ..Default::default()
        };
        for phrase in ["Sure", "Go ahead", "Yes, it was for you", "I was talking to you"] {
            assert_eq!(
                evaluate_stage1(phrase, &pending),
                Stage1Gate::QuickAction {
                    action: VoiceQuickAction::ConfirmUncertain
                },
                "{phrase}"
            );
        }
        assert_eq!(
            evaluate_stage1("Not you", &pending),
            Stage1Gate::QuickAction {
                action: VoiceQuickAction::DismissUncertain
            }
        );
        let idle = VoiceGateContext {
            smart_listen: true,
            ..Default::default()
        };
        assert!(!matches!(
            evaluate_stage1("Go ahead", &idle),
            Stage1Gate::QuickAction { .. }
        ));
    }

    #[test]
    fn parse_verdict_handles_three_way_variations() {
        assert_eq!(parse_verdict("YES"), ClassifierVerdict::Yes);
        assert_eq!(parse_verdict("Yes."), ClassifierVerdict::Yes);
        assert_eq!(parse_verdict("UNSURE"), ClassifierVerdict::Unsure);
        assert_eq!(parse_verdict("maybe"), ClassifierVerdict::Unsure);
        assert_eq!(parse_verdict("no"), ClassifierVerdict::No);
        assert_eq!(parse_verdict("NO!"), ClassifierVerdict::No);
    }
}
