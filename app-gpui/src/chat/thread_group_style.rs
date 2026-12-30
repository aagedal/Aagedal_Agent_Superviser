//! Thread group icon, colour and optional row tint: the curated icon set, the compact
//! "Icon and colour" picker popover on a group's heading, and the heading's context menu.
//! Colours come from [`crate::theme::TagColor`] so they read well in light and dark.

use gpui_kit::component::menu::{ContextMenuExt, PopupMenu, PopupMenuItem};
use gpui_kit::component::popover::Popover;
use gpui_kit::component::switch::Switch;
use gpui_kit::{ElementId, Stateful};
use serde::{Deserialize, Deserializer, Serialize};

use super::*;
use crate::theme::TagColor;

/// Icons a group can show: a small set the app already uses elsewhere.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum GroupIcon {
    Folder,
    Sparkles,
    Terminal,
    GitBranch,
    Globe,
    BookOpen,
    Bot,
    Brain,
    Wrench,
    FileText,
    MessageSquare,
    Clock,
    Zap,
    Layers,
    Cpu,
    Mic,
}

impl GroupIcon {
    pub(super) const ALL: &'static [Self] = &[
        Self::Folder,
        Self::Sparkles,
        Self::Terminal,
        Self::GitBranch,
        Self::Globe,
        Self::BookOpen,
        Self::Bot,
        Self::Brain,
        Self::Wrench,
        Self::FileText,
        Self::MessageSquare,
        Self::Clock,
        Self::Zap,
        Self::Layers,
        Self::Cpu,
        Self::Mic,
    ];

    pub(super) fn icon_name(self) -> IconName {
        match self {
            Self::Folder => IconName::Folder,
            Self::Sparkles => IconName::Sparkles,
            Self::Terminal => IconName::Terminal,
            Self::GitBranch => IconName::GitBranch,
            Self::Globe => IconName::Globe,
            Self::BookOpen => IconName::BookOpen,
            Self::Bot => IconName::Bot,
            Self::Brain => IconName::Brain,
            Self::Wrench => IconName::Wrench,
            Self::FileText => IconName::FileText,
            Self::MessageSquare => IconName::MessageSquare,
            Self::Clock => IconName::Clock,
            Self::Zap => IconName::Zap,
            Self::Layers => IconName::Layers,
            Self::Cpu => IconName::Cpu,
            Self::Mic => IconName::Mic,
        }
    }

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Folder => "Folder",
            Self::Sparkles => "Sparkles",
            Self::Terminal => "Terminal",
            Self::GitBranch => "Branch",
            Self::Globe => "Globe",
            Self::BookOpen => "Book",
            Self::Bot => "Bot",
            Self::Brain => "Brain",
            Self::Wrench => "Wrench",
            Self::FileText => "Document",
            Self::MessageSquare => "Message",
            Self::Clock => "Clock",
            Self::Zap => "Lightning",
            Self::Layers => "Layers",
            Self::Cpu => "Chip",
            Self::Mic => "Microphone",
        }
    }
}

/// Reads an optional value, treating anything unknown (e.g. an icon from a newer version) as
/// unset, so one odd field never loses the whole saved group list.
pub(super) fn lenient<'de, D, T>(d: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: serde::de::DeserializeOwned,
{
    let raw = Option::<serde_json::Value>::deserialize(d)?;
    Ok(raw.and_then(|v| serde_json::from_value(v).ok()))
}

/// What a group heading draws: the icon (folder when unset) and its colour, plus the row tint.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct GroupLook {
    pub icon: IconName,
    pub icon_color: Hsla,
    /// Background behind the heading and its rows, when the group is tinted.
    pub tint: Option<Hsla>,
}

pub(super) fn group_look(
    group: &ux_enhancements::ThreadGroup,
    p: crate::theme::Palette,
    is_dark: bool,
) -> GroupLook {
    GroupLook {
        icon: group.icon.unwrap_or(GroupIcon::Folder).icon_name(),
        icon_color: group.color.map(|c| c.fg(is_dark)).unwrap_or(p.muted),
        tint: group.color.filter(|_| group.tint).map(|c| c.tint(is_dark)),
    }
}

/// The group's icon on its heading; clicking it opens the picker.
pub(super) struct GroupIconTrigger {
    id: ElementId,
    icon: IconName,
    color: Hsla,
    hover_bg: Hsla,
    selected: bool,
}

impl Selectable for GroupIconTrigger {
    fn selected(mut self, selected: bool) -> Self {
        self.selected = selected;
        self
    }

    fn is_selected(&self) -> bool {
        self.selected
    }
}

impl IntoElement for GroupIconTrigger {
    type Element = Stateful<Div>;

    fn into_element(self) -> Self::Element {
        let hover_bg = self.hover_bg;
        div()
            .id(self.id)
            .flex_shrink_0()
            .size(px(18.0))
            .flex()
            .items_center()
            .justify_center()
            .rounded(crate::design::radius::XS)
            .cursor_pointer()
            .when(self.selected, move |d| d.bg(hover_bg))
            .hover(move |d| d.bg(hover_bg))
            .child(Icon::new(self.icon).size(px(12.0)).text_color(self.color))
    }
}

impl ChatWindow {
    fn update_thread_group(
        &mut self,
        group_id: &str,
        cx: &mut Context<Self>,
        change: impl FnOnce(&mut ux_enhancements::ThreadGroup),
    ) {
        if let Some(g) = self.thread_groups.iter_mut().find(|g| g.id == group_id) {
            change(g);
            if g.color.is_none() {
                g.tint = false;
            }
            self.persist_thread_groups();
            cx.notify();
        }
    }

    pub(super) fn open_thread_group_style_picker(
        &mut self,
        group_id: &str,
        cx: &mut Context<Self>,
    ) {
        // The picker anchors to the heading's icon, which collapsed groups show too.
        self.thread_group_style_editing = Some(group_id.to_string());
        cx.notify();
    }

    /// The heading's icon slot wrapped in the picker popover.
    pub(super) fn render_thread_group_icon_picker(
        &self,
        gi: usize,
        group: &ux_enhancements::ThreadGroup,
        p: crate::theme::Palette,
        is_dark: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let look = group_look(group, p, is_dark);
        let open = self.thread_group_style_editing.as_deref() == Some(group.id.as_str());
        let view = cx.entity().downgrade();
        let view_open = view.clone();
        let gid = group.id.clone();
        let gid_open = gid.clone();
        let current_icon = group.icon;
        let current_color = group.color;
        let tint = group.tint;

        Popover::new(("sidebar-group-style-pop", gi))
            .anchor(Anchor::TopLeft)
            .open(open)
            .on_open_change(move |open, _, cx| {
                let open = *open;
                let gid = gid_open.clone();
                let _ = view_open.update(cx, |this, cx| {
                    this.thread_group_style_editing = open.then_some(gid);
                    cx.notify();
                });
            })
            .trigger(GroupIconTrigger {
                id: ("sidebar-group-icon", gi).into(),
                icon: look.icon,
                color: look.icon_color,
                hover_bg: p.chip,
                selected: open,
            })
            .content(move |_, _, _| {
                let set = {
                    let view = view.clone();
                    let gid = gid.clone();
                    move |change: Box<dyn FnOnce(&mut ux_enhancements::ThreadGroup)>,
                          cx: &mut App| {
                        let gid = gid.clone();
                        let _ =
                            view.update(cx, |this, cx| this.update_thread_group(&gid, cx, change));
                    }
                };
                let swatch_ring = |selected: bool| {
                    if selected {
                        p.text.opacity(0.85)
                    } else {
                        gpui_kit::transparent_black()
                    }
                };

                let icons =
                    h_flex()
                        .flex_wrap()
                        .gap_1()
                        .children(GroupIcon::ALL.iter().enumerate().map(|(i, &icon)| {
                            let selected = current_icon.unwrap_or(GroupIcon::Folder) == icon;
                            let set = set.clone();
                            div()
                                .id(("group-style-icon", i))
                                .size(px(24.0))
                                .flex()
                                .items_center()
                                .justify_center()
                                .rounded(crate::design::radius::SM)
                                .cursor_pointer()
                                .border_1()
                                .border_color(if selected {
                                    p.accent
                                } else {
                                    gpui_kit::transparent_black()
                                })
                                .when(selected, |d| d.bg(p.selected))
                                .hover(move |d| d.bg(p.hover))
                                .tooltip(move |w, cx| Tooltip::new(icon.label()).build(w, cx))
                                .on_click(move |_, _, cx| {
                                    set(
                                        Box::new(move |g| {
                                            g.icon = (icon != GroupIcon::Folder).then_some(icon)
                                        }),
                                        cx,
                                    );
                                })
                                .child(Icon::new(icon.icon_name()).size(px(13.0)).text_color(
                                    current_color.map(|c| c.fg(is_dark)).unwrap_or(p.text),
                                ))
                        }));

                let none_selected = current_color.is_none();
                let set_none = set.clone();
                let colors = h_flex()
                    .flex_wrap()
                    .gap_1p5()
                    .child(
                        div()
                            .id("group-style-color-none")
                            .size(px(20.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded_full()
                            .cursor_pointer()
                            .border_2()
                            .border_color(swatch_ring(none_selected))
                            .tooltip(|w, cx| Tooltip::new("No colour").build(w, cx))
                            .on_click(move |_, _, cx| set_none(Box::new(|g| g.color = None), cx))
                            .child(
                                div()
                                    .size(px(14.0))
                                    .rounded_full()
                                    .border_1()
                                    .border_color(p.muted)
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .child(
                                        Icon::new(IconName::Close)
                                            .size(px(9.0))
                                            .text_color(p.muted),
                                    ),
                            ),
                    )
                    .children(TagColor::ALL.iter().enumerate().map(|(i, &color)| {
                        let selected = current_color == Some(color);
                        let set = set.clone();
                        div()
                            .id(("group-style-color", i))
                            .size(px(20.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded_full()
                            .cursor_pointer()
                            .border_2()
                            .border_color(swatch_ring(selected))
                            .tooltip(move |w, cx| Tooltip::new(color.label()).build(w, cx))
                            .on_click(move |_, _, cx| {
                                set(Box::new(move |g| g.color = Some(color)), cx)
                            })
                            .child(div().size(px(14.0)).rounded_full().bg(color.fg(is_dark)))
                    }));

                let set_tint = set.clone();
                let set_reset = set.clone();
                let label = |text: &'static str| {
                    div()
                        .text_xs()
                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                        .text_color(p.muted)
                        .child(text)
                };
                v_flex()
                    .w(px(236.0))
                    .gap_2()
                    .child(label("Icon"))
                    .child(icons)
                    .child(label("Colour"))
                    .child(colors)
                    .child(
                        h_flex()
                            .pt_1()
                            .justify_between()
                            .items_center()
                            .child(
                                Switch::new("group-style-tint")
                                    .small()
                                    .checked(tint && current_color.is_some())
                                    .disabled(current_color.is_none())
                                    .label("Tint rows")
                                    .on_click(move |checked: &bool, _, cx| {
                                        let on = *checked;
                                        set_tint(Box::new(move |g| g.tint = on), cx);
                                    }),
                            )
                            .child(
                                Button::new("group-style-reset")
                                    .ghost()
                                    .xsmall()
                                    .label("Reset")
                                    .disabled(current_icon.is_none() && current_color.is_none())
                                    .on_click(move |_, _, cx| {
                                        set_reset(
                                            Box::new(|g| {
                                                g.icon = None;
                                                g.color = None;
                                                g.tint = false;
                                            }),
                                            cx,
                                        );
                                    }),
                            ),
                    )
            })
    }

    /// Right-click menu on a group heading.
    pub(super) fn with_thread_group_menu(
        &self,
        header: Stateful<Div>,
        group: &ux_enhancements::ThreadGroup,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let chat_ent = cx.entity();
        let gid = group.id.clone();
        let pinned = group.pinned;
        header.context_menu(move |menu: PopupMenu, _, _| {
            let (e1, e2, e3) = (chat_ent.clone(), chat_ent.clone(), chat_ent.clone());
            let (g1, g2, g3) = (gid.clone(), gid.clone(), gid.clone());
            menu.item(
                PopupMenuItem::new("Icon and colour…")
                    .icon(IconName::Palette)
                    .on_click(move |_, _, cx| {
                        e1.update(cx, |this, cx| this.open_thread_group_style_picker(&g1, cx));
                    }),
            )
            .item(
                PopupMenuItem::new(if pinned { "Unpin group" } else { "Pin group" })
                    .icon(if pinned {
                        IconName::PinOff
                    } else {
                        IconName::Pin
                    })
                    .on_click(move |_, _, cx| {
                        e2.update(cx, |this, cx| this.toggle_thread_group_pin(&g2, cx));
                    }),
            )
            .separator()
            .item(
                PopupMenuItem::new("Delete group")
                    .icon(IconName::Trash)
                    .danger()
                    .on_click(move |_, _, cx| {
                        e3.update(cx, |this, cx| this.delete_thread_group(&g3, cx));
                    }),
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::ux_enhancements::ThreadGroup;
    use super::*;

    #[test]
    fn old_saved_groups_load_without_style() {
        let raw = r#"[{"id":"g1","name":"Release","pinned":true,"collapsed":false,"threads":[["p","s"]]}]"#;
        let groups: Vec<ThreadGroup> = serde_json::from_str(raw).unwrap();
        assert_eq!(groups[0].icon, None);
        assert_eq!(groups[0].color, None);
        assert!(!groups[0].tint);
    }

    #[test]
    fn unknown_icon_or_colour_does_not_lose_the_group() {
        let raw = r#"[{"id":"g1","name":"A","icon":"unicorn","color":"chartreuse","tint":true},
                     {"id":"g2","name":"B","icon":"bot","color":"teal","tint":true}]"#;
        let groups: Vec<ThreadGroup> = serde_json::from_str(raw).unwrap();
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].icon, None);
        assert_eq!(groups[0].color, None);
        assert_eq!(groups[1].icon, Some(GroupIcon::Bot));
        assert_eq!(groups[1].color, Some(TagColor::Teal));
        assert!(groups[1].tint);
    }

    #[test]
    fn style_round_trips_and_unset_fields_stay_out_of_the_file() {
        let g = ThreadGroup {
            id: "g".into(),
            name: "n".into(),
            pinned: false,
            collapsed: true,
            threads: Vec::new(),
            icon: Some(GroupIcon::GitBranch),
            color: Some(TagColor::Violet),
            tint: true,
        };
        let json = serde_json::to_string(&g).unwrap();
        assert!(json.contains(r#""icon":"git_branch""#));
        assert!(json.contains(r#""color":"violet""#));
        assert_eq!(serde_json::from_str::<ThreadGroup>(&json).unwrap(), g);

        let plain = ThreadGroup {
            icon: None,
            color: None,
            tint: false,
            ..g
        };
        let json = serde_json::to_string(&plain).unwrap();
        assert!(!json.contains("icon") && !json.contains("color") && !json.contains("tint"));
    }

    #[test]
    fn look_uses_folder_and_muted_by_default_and_tints_only_with_a_colour() {
        let p = crate::theme::palette(false);
        let mut g = ThreadGroup {
            id: "g".into(),
            name: "n".into(),
            pinned: false,
            collapsed: false,
            threads: Vec::new(),
            icon: None,
            color: None,
            tint: true,
        };
        let look = group_look(&g, p, false);
        assert_eq!(look.icon_color, p.muted);
        assert_eq!(look.tint, None, "tint needs a colour");
        g.color = Some(TagColor::Blue);
        let look = group_look(&g, p, false);
        assert_eq!(look.icon_color, TagColor::Blue.fg(false));
        assert_eq!(look.tint, Some(TagColor::Blue.tint(false)));
        g.tint = false;
        assert_eq!(group_look(&g, p, true).tint, None);
    }

    #[test]
    fn every_icon_and_colour_is_distinct() {
        let icons: std::collections::HashSet<_> =
            GroupIcon::ALL.iter().map(|i| i.label()).collect();
        assert_eq!(icons.len(), GroupIcon::ALL.len());
        for &c in TagColor::ALL {
            assert_ne!(c.fg(false), c.fg(true), "{c:?} adapts to dark mode");
            assert!(
                c.tint(true).a < 0.2 && c.tint(false).a < 0.2,
                "tints stay faint"
            );
        }
    }
}
