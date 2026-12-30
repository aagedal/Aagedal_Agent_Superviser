//! `:skill` text expander: typing `:` at the start of a word opens a skill picker; accepting a
//! skill replaces the `:query` token with the skill's instructions (no YAML frontmatter) so the
//! user can edit them before sending. Unlike `/skill` or `@skill`, nothing is attached: the text
//! simply becomes part of the draft.
//!
//! The trigger stays quiet inside fenced code blocks, inline code spans, quoted (`>`) lines and
//! shell-prompt (`$ `) lines, and after non-space characters (`http://`, `12:30`, `:)`).

use super::*;

/// Most skills shown in the picker at once.
const MAX_COLON_SKILL_MATCHES: usize = 8;

/// Picker selection and the token the user dismissed with Esc.
#[derive(Default)]
pub(super) struct ColonSkillState {
    pub(super) selected: usize,
    pub(super) dismissed_token: Option<String>,
}

/// Finds a trailing `:query` token at the end of the draft. Returns `(start_byte_of_colon, query)`.
pub(super) fn extract_colon_skill_token(input: &str) -> Option<(usize, String)> {
    let text = input.trim_end_matches('\r');
    if text.is_empty() || text.ends_with(char::is_whitespace) {
        return None;
    }
    let token_start = text
        .rfind(char::is_whitespace)
        .map(|idx| idx + text[idx..].chars().next().map_or(1, char::len_utf8))
        .unwrap_or(0);
    let query = text[token_start..].strip_prefix(':')?;
    // `:` alone, or followed by a letter, digit, `_` or `-` (so `:)`, `::` and `:...` stay text).
    if let Some(first) = query.chars().next()
        && !(first.is_alphanumeric() || first == '_' || first == '-')
    {
        return None;
    }
    if in_code_or_quote(&text[..token_start]) {
        return None;
    }
    Some((token_start, query.to_string()))
}

/// True when text typed right after `prefix` would sit inside a fenced code block, an inline code
/// span, a quoted line or a shell-prompt line.
fn in_code_or_quote(prefix: &str) -> bool {
    let fence_lines = prefix
        .lines()
        .filter(|line| {
            let t = line.trim_start();
            t.starts_with("```") || t.starts_with("~~~")
        })
        .count();
    if fence_lines % 2 == 1 {
        return true;
    }
    let line = prefix.rsplit('\n').next().unwrap_or(prefix);
    if line.matches('`').count() % 2 == 1 {
        return true;
    }
    let lead = line.trim_start();
    lead.starts_with('>') || lead.starts_with("$ ")
}

/// Removes a leading YAML frontmatter block (`---` … `---`) if present.
pub(super) fn strip_frontmatter(text: &str) -> &str {
    let body = text.strip_prefix('\u{feff}').unwrap_or(text);
    let Some(rest) = body
        .strip_prefix("---\n")
        .or_else(|| body.strip_prefix("---\r\n"))
    else {
        return text;
    };
    let mut offset = 0;
    for line in rest.split_inclusive('\n') {
        if line.trim_end() == "---" {
            return &rest[offset + line.len()..];
        }
        offset += line.len();
    }
    text
}

/// The text a skill expands into.
pub(super) fn skill_expansion_text(skill: &Skill) -> String {
    strip_frontmatter(&skill.instructions).trim().to_string()
}

/// Skills matching `query`: name prefix first, then name contains, then description contains.
pub(super) fn colon_skill_matches(skills: &[Skill], query: &str) -> Vec<Skill> {
    let q = query.to_lowercase();
    let mut ranked: Vec<(u8, &Skill)> = skills
        .iter()
        .filter_map(|skill| {
            let name = skill.name.to_lowercase();
            let rank = if q.is_empty() || name.starts_with(&q) {
                0
            } else if name.contains(&q) {
                1
            } else if skill.description.to_lowercase().contains(&q) {
                2
            } else {
                return None;
            };
            Some((rank, skill))
        })
        .collect();
    ranked.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.name.cmp(&b.1.name)));
    ranked
        .into_iter()
        .take(MAX_COLON_SKILL_MATCHES)
        .map(|(_, skill)| skill.clone())
        .collect()
}

impl ChatWindow {
    /// The open `:query` token, when the picker should show.
    pub(super) fn active_colon_skill_query(&self, cx: &App) -> Option<(usize, String)> {
        if self.skills.is_empty()
            || self.skill_editor.is_some()
            || self.show_skills_panel
            || self.active_slash_query(cx).is_some()
        {
            return None;
        }
        let text = self.composer.read(cx).value().to_string();
        let (start, query) = extract_colon_skill_token(&text)?;
        if self.colon_skill.dismissed_token.as_deref() == Some(&text[start..]) {
            return None;
        }
        Some((start, query))
    }

    /// Resets the selection after an edit and forgets a dismissal once the token changes.
    pub(super) fn colon_skill_on_change(&mut self, draft: &str) {
        self.colon_skill.selected = 0;
        let token = extract_colon_skill_token(draft).map(|(start, _)| &draft[start..]);
        if token != self.colon_skill.dismissed_token.as_deref() {
            self.colon_skill.dismissed_token = None;
        }
    }

    /// Replaces the `:query` token starting at `start_byte` with the skill's instructions.
    pub(super) fn apply_colon_skill(
        &mut self,
        start_byte: usize,
        skill: &Skill,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let body = skill_expansion_text(skill);
        if body.is_empty() {
            self.show_toast(format!("The {} skill has no instructions to insert.", skill.name), None, cx);
            return;
        }
        let current = self.composer.read(cx).value().to_string();
        if start_byte > current.len() || !current.is_char_boundary(start_byte) {
            return;
        }
        let next = format!("{}{body}", &current[..start_byte]);
        self.composer.update(cx, |s, cx| s.set_value(next, window, cx));
        self.colon_skill = ColonSkillState::default();
        self.focus_composer(window, cx);
        cx.notify();
    }

    /// Enter while the picker is open inserts the selected skill. Returns `true` when handled.
    pub(super) fn accept_colon_skill(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some((start, query)) = self.active_colon_skill_query(cx) else {
            return false;
        };
        let matches = colon_skill_matches(&self.skills, &query);
        let Some(skill) = matches.get(self.colon_skill.selected.min(matches.len().saturating_sub(1))) else {
            return false;
        };
        let skill = skill.clone();
        self.apply_colon_skill(start, &skill, window, cx);
        true
    }

    /// ↑/↓/Tab/Enter/Esc while the picker is open. Returns `true` when the key was handled.
    pub(super) fn handle_colon_skill_key(
        &mut self,
        key: &str,
        mods: &gpui_kit::Modifiers,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if mods.platform || mods.control || mods.alt {
            return false;
        }
        let Some((_, query)) = self.active_colon_skill_query(cx) else {
            return false;
        };
        let count = colon_skill_matches(&self.skills, &query).len();
        if count == 0 {
            return false;
        }
        match key {
            "down" => {
                self.colon_skill.selected = (self.colon_skill.selected + 1) % count;
                cx.notify();
                true
            }
            "up" => {
                self.colon_skill.selected = (self.colon_skill.selected + count - 1) % count;
                cx.notify();
                true
            }
            "tab" | "enter" if !mods.shift => self.accept_colon_skill(window, cx),
            "escape" => self.dismiss_colon_skill(cx),
            _ => false,
        }
    }

    /// Hides the picker for the current token. Returns `true` when it was open.
    pub(super) fn dismiss_colon_skill(&mut self, cx: &mut Context<Self>) -> bool {
        if self.active_colon_skill_query(cx).is_none() {
            return false;
        }
        let text = self.composer.read(cx).value().to_string();
        self.colon_skill.dismissed_token =
            extract_colon_skill_token(&text).map(|(start, _)| text[start..].to_string());
        cx.notify();
        true
    }

    pub(super) fn render_colon_skill_menu(
        &self,
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        let (start_byte, query) = self.active_colon_skill_query(cx)?;
        let matches = colon_skill_matches(&self.skills, &query);
        if matches.is_empty() {
            return None;
        }
        let is_dark = cx.theme().mode == ThemeMode::Dark;
        let selected = self.colon_skill.selected.min(matches.len() - 1);
        Some(
            v_flex()
                .flex_shrink_0()
                .mx_4()
                .mb_1()
                .p_1p5()
                .gap_0p5()
                .rounded(crate::design::radius::LG)
                .bg(p.panel)
                .shadow(crate::design::shadow::popover(is_dark))
                .child(
                    h_flex()
                        .px_2()
                        .py_0p5()
                        .justify_between()
                        .child(
                            div()
                                .text_xs()
                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                .text_color(p.muted)
                                .child("Insert a skill's instructions to edit"),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(p.muted)
                                .child("↑/↓ select · Tab/↵ insert · Esc dismiss"),
                        ),
                )
                .children(matches.into_iter().enumerate().map(|(i, skill)| {
                    let is_sel = i == selected;
                    let desc = (!skill.description.is_empty()).then(|| skill.description.clone());
                    let name = format!(":{}", skill.name);
                    h_flex()
                        .id(("colon-skill-item", i))
                        .cursor_pointer()
                        .px_2()
                        .py_1()
                        .gap_2()
                        .items_center()
                        .rounded(crate::design::radius::SM)
                        .bg(if is_sel { p.accent.opacity(0.14) } else { p.panel })
                        .hover(move |d| d.bg(p.hover))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.apply_colon_skill(start_byte, &skill, window, cx);
                        }))
                        .child(
                            div()
                                .min_w_0()
                                .when(desc.is_none(), |d| d.flex_1())
                                .text_xs()
                                .font_family(crate::design::font::MONO)
                                .font_weight(if is_sel {
                                    gpui_kit::FontWeight::SEMIBOLD
                                } else {
                                    gpui_kit::FontWeight::MEDIUM
                                })
                                .text_color(if is_sel { p.accent } else { p.text })
                                .truncate()
                                .child(name),
                        )
                        .when_some(desc, |row, desc| {
                            row.child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_xs()
                                    .text_color(p.muted)
                                    .truncate()
                                    .child(desc),
                            )
                        })
                })),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn skill(name: &str, description: &str, instructions: &str) -> Skill {
        Skill {
            name: name.into(),
            description: description.into(),
            instructions: instructions.into(),
            scope: SkillScope::Project,
            path: PathBuf::from(format!("/tmp/{name}/SKILL.md")),
        }
    }

    #[test]
    fn detects_colon_at_word_start() {
        assert_eq!(extract_colon_skill_token(":"), Some((0, String::new())));
        assert_eq!(extract_colon_skill_token("Use :rev"), Some((4, "rev".into())));
        assert_eq!(extract_colon_skill_token("line one\n:2fa"), Some((9, "2fa".into())));
        assert_eq!(extract_colon_skill_token("x :-dash"), Some((2, "-dash".into())));
    }

    #[test]
    fn ignores_colons_after_text_or_before_punctuation() {
        for text in ["http://", "at 12:30", "smile :)", "pause :...", "a ::b", "word:", "end : "] {
            assert_eq!(extract_colon_skill_token(text), None, "{text:?}");
        }
    }

    #[test]
    fn ignores_code_quotes_and_shell_lines() {
        for text in [
            "```\n:review",
            "~~~sh\necho\n:review",
            "see `:review",
            "> quoted :review",
            "$ run :review",
        ] {
            assert_eq!(extract_colon_skill_token(text), None, "{text:?}");
        }
        // A closed fence or span no longer blocks the trigger.
        assert!(extract_colon_skill_token("```\ncode\n```\n:review").is_some());
        assert!(extract_colon_skill_token("run `x` then :review").is_some());
    }

    #[test]
    fn strips_frontmatter_only_when_closed() {
        assert_eq!(strip_frontmatter("---\nname: a\n---\nDo it.\n"), "Do it.\n");
        assert_eq!(strip_frontmatter("\u{feff}---\r\nname: a\r\n---\r\nBody"), "Body");
        assert_eq!(strip_frontmatter("Plain body"), "Plain body");
        assert_eq!(strip_frontmatter("---\nnever closed"), "---\nnever closed");
        let s = skill("x", "", "---\nname: x\n---\n\n  Steps here.  \n");
        assert_eq!(skill_expansion_text(&s), "Steps here.");
    }

    #[test]
    fn ranks_name_prefix_before_contains_and_description() {
        let skills = vec![
            skill("deploy", "Ship to review env", "a"),
            skill("code-review", "Review a diff", "b"),
            skill("review", "Review changes", "c"),
        ];
        let names: Vec<String> = colon_skill_matches(&skills, "rev").into_iter().map(|s| s.name).collect();
        assert_eq!(names, ["review", "code-review", "deploy"]);
        assert_eq!(colon_skill_matches(&skills, "").len(), 3);
        assert!(colon_skill_matches(&skills, "zzz").is_empty());
    }
}
