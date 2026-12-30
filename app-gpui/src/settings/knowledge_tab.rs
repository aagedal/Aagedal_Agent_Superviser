//! Settings → Knowledge tab: split into Wiki & Docs (offline Kiwix ZIM libraries & Markdown
//! reference guide packs), Live Data (RSS news & weather), and Skills (`SKILL.md` workflows).

use superviser_core::knowledge::{
    CURATED_GUIDE_PACKS, CURATED_LIBRARIES, CuratedCategory, DiskSwapPlan, LibraryUpdateStatus,
    PackUpdateStatus, RemoteGuidePack, RemoteLibrary, STALE_THRESHOLD_PRESETS_DAYS, now_unix_secs,
    release_tag_from_iso,
};

use gpui_kit::component::switch::Switch;

use super::kit;
use super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum KnowledgeSubTab {
    #[default]
    WikiDocs,
    LiveData,
    Skills,
}

impl KnowledgeSubTab {
    pub(super) const ALL: &'static [Self] = &[Self::WikiDocs, Self::LiveData, Self::Skills];
}

pub(super) struct PendingDeleteFirstUpdate {
    pub(super) remote: RemoteLibrary,
    pub(super) old_bytes: u64,
    pub(super) free_bytes: u64,
    pub(super) needed_bytes: u64,
}

impl SettingsWindow {
    pub(super) fn start_kiwix_install(&mut self, cx: &mut Context<Self>) {
        if self.kiwix_installing {
            return;
        }
        self.kiwix_installing = true;
        self.kiwix_install_error = None;
        cx.notify();

        let app = self.backend.app.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = app
                .knowledge
                .install_kiwix_serve()
                .await
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(res);
        });
        cx.spawn(async move |this, cx| {
            if let Ok(res) = rx.await {
                let _ = this.update(cx, |this, cx| {
                    this.kiwix_installing = false;
                    match res {
                        Ok(info) => {
                            this.kiwix_info = Some(info);
                            this.kiwix_probed = true;
                            this.kiwix_install_error = None;
                        }
                        Err(err) => {
                            this.kiwix_install_error = Some(err);
                        }
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    pub(super) fn run_knowledge_search(&mut self, cx: &mut Context<Self>) {
        self.knowledge_search_gen = self.knowledge_search_gen.wrapping_add(1);
        let my_gen = self.knowledge_search_gen;
        let query = self.knowledge_search_input.read(cx).value().trim().to_string();
        if query.is_empty() {
            self.knowledge_searching = false;
            self.knowledge_search_results.clear();
            self.knowledge_search_error = None;
            self.last_knowledge_query = None;
            cx.notify();
            return;
        }
        self.knowledge_searching = true;
        self.knowledge_search_error = None;
        let query_done = query.clone();
        let rx = self.backend.search_kiwix_catalog(query);
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = rx
                .await
                .unwrap_or_else(|_| Err("Catalog search cancelled.".to_string()));
            let _ = this.update(cx, |this, cx| {
                if this.knowledge_search_gen != my_gen {
                    return;
                }
                this.knowledge_searching = false;
                match result {
                    Ok(entries) => {
                        this.knowledge_search_results = entries;
                        this.knowledge_search_error = None;
                        this.last_knowledge_query = Some(query_done);
                    }
                    Err(err) => {
                        this.knowledge_search_results.clear();
                        this.knowledge_search_error = Some(err);
                        this.last_knowledge_query = None;
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn run_knowledge_update_check(&mut self, silent: bool, cx: &mut Context<Self>) {
        if self.knowledge_checking_updates {
            return;
        }
        if self.backend.app.knowledge.libraries().is_empty()
            && self.backend.app.knowledge.packs().is_empty()
        {
            if !silent {
                self.set_notice(
                    "Install an offline library or guide pack first to check for updates.",
                    false,
                    cx,
                );
            }
            return;
        }
        self.knowledge_checking_updates = true;
        let rx = self.backend.check_knowledge_updates();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let outcome = rx.await;
            let _ = this.update(cx, |this, cx| {
                this.knowledge_checking_updates = false;
                if let Ok((statuses, pack_statuses)) = outcome
                    && !silent
                {
                    let available = statuses
                        .iter()
                        .filter(|s| matches!(s, LibraryUpdateStatus::UpdateAvailable { .. }))
                        .count()
                        + pack_statuses
                            .iter()
                            .filter(|s| matches!(s, PackUpdateStatus::UpdateAvailable { .. }))
                            .count();
                    let aging = statuses
                        .iter()
                        .filter(|s| matches!(s, LibraryUpdateStatus::AgingOffline { .. }))
                        .count()
                        + pack_statuses
                            .iter()
                            .filter(|s| matches!(s, PackUpdateStatus::AgingOffline { .. }))
                            .count();
                    let msg = if available > 0 {
                        format!(
                            "{available} offline {} {} a newer release available.",
                            if available == 1 { "source" } else { "sources" },
                            if available == 1 { "has" } else { "have" }
                        )
                    } else if aging > 0 {
                        format!(
                            "Offline: {aging} {} past your age threshold.",
                            if aging == 1 { "source is" } else { "sources are" }
                        )
                    } else {
                        "All installed offline libraries and guide packs are up to date.".into()
                    };
                    this.set_notice(msg, false, cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn trigger_knowledge_update(
        &mut self,
        key: String,
        remote: RemoteLibrary,
        cx: &mut Context<Self>,
    ) {
        let paths = self.backend.app.paths.clone();
        let app = self.backend.app.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let free_bytes =
                tokio::task::spawn_blocking(move || superviser_core::knowledge::available_disk_space(&paths))
                    .await
                    .ok()
                    .flatten();
            let _ = tx.send((free_bytes, app));
        });
        cx.spawn(async move |this, cx| {
            let Ok((free_bytes, _app)) = rx.await else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                this.finish_trigger_knowledge_update(key, remote, free_bytes, cx);
            });
        })
        .detach();
    }

    fn finish_trigger_knowledge_update(
        &mut self,
        key: String,
        remote: RemoteLibrary,
        free_bytes: Option<u64>,
        cx: &mut Context<Self>,
    ) {
        if let Some(free) = free_bytes
            && remote.size_bytes > 0
        {
            match self
                .backend
                .app
                .knowledge
                .plan_update_disk_space(&key, remote.size_bytes, free)
            {
                DiskSwapPlan::FitsAlongside { .. } => {}
                DiskSwapPlan::NeedsDeleteFirst {
                    old_bytes,
                    free_bytes,
                    needed_bytes,
                } => {
                    self.pending_knowledge_swap = Some(PendingDeleteFirstUpdate {
                        remote,
                        old_bytes,
                        free_bytes,
                        needed_bytes,
                    });
                    cx.notify();
                    return;
                }
                DiskSwapPlan::InsufficientSpace {
                    free_bytes,
                    needed_bytes,
                } => {
                    self.set_notice(
                        format!(
                            "Not enough free disk space for {} (needs {}, {} available).",
                            remote.title,
                            format_bytes(needed_bytes),
                            format_bytes(free_bytes)
                        ),
                        true,
                        cx,
                    );
                    return;
                }
            }
        }
        if let Err(err) = self.backend.start_download_knowledge(remote, false) {
            self.set_notice(err, true, cx);
        } else {
            cx.notify();
        }
    }

    pub(super) fn render_knowledge_tab(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let is_dark = cx.theme().mode == ThemeMode::Dark;
        let p = palette(is_dark);
        let libraries = self.backend.app.knowledge.libraries();
        let packs = self.backend.app.knowledge.packs();
        let updates = self.backend.app.knowledge.cached_updates();
        let pack_updates = self.backend.app.knowledge.cached_pack_updates();
        let now_secs = now_unix_secs();
        let knowledge_query_blank = self.knowledge_search_input.read(cx).value().trim().is_empty();
        let show_knowledge_clear = !self.knowledge_search_results.is_empty()
            || self.last_knowledge_query.is_some()
            || self.knowledge_search_error.is_some();

        let update_by_key: HashMap<String, LibraryUpdateStatus> = updates
            .into_iter()
            .map(|u| {
                let k = match &u {
                    LibraryUpdateStatus::UpToDate { key, .. } => key.clone(),
                    LibraryUpdateStatus::UpdateAvailable { key, .. } => key.clone(),
                    LibraryUpdateStatus::AgingOffline { key, .. } => key.clone(),
                };
                (k, u)
            })
            .collect();
        let pack_update_by_key: HashMap<String, PackUpdateStatus> = pack_updates
            .into_iter()
            .map(|u| {
                let k = match &u {
                    PackUpdateStatus::UpToDate { key, .. } => key.clone(),
                    PackUpdateStatus::UpdateAvailable { key, .. } => key.clone(),
                    PackUpdateStatus::AgingOffline { key, .. } => key.clone(),
                };
                (k, u)
            })
            .collect();

        let installed_keys: HashSet<String> = libraries.iter().map(|l| l.key.clone()).collect();
        let installed_pack_keys: HashSet<String> = packs.iter().map(|pk| pk.key.clone()).collect();

        let kiwix_missing = self.kiwix_probed && self.kiwix_info.is_none();
        let has_installed = !libraries.is_empty() || !packs.is_empty();
        let active_sub = self.knowledge_sub_tab;
        let wiki_count = libraries.len() + packs.len();
        let active_feeds = self
            .backend
            .app
            .feeds
            .settings()
            .feeds
            .iter()
            .filter(|f| f.enabled)
            .count();
        let skills_count = self.global_skills.len();

        let wiki_label = if wiki_count > 0 {
            format!("Wiki & docs ({wiki_count})")
        } else {
            "Wiki & docs".to_string()
        };
        let live_label = if active_feeds > 0 {
            format!("Live data ({active_feeds})")
        } else {
            "Live data".to_string()
        };
        let skills_label = if skills_count > 0 {
            format!("Skills ({skills_count})")
        } else {
            "Skills".to_string()
        };
        let sub_ix = KnowledgeSubTab::ALL
            .iter()
            .position(|&t| t == active_sub)
            .unwrap_or(0);
        let subtitle = match active_sub {
            KnowledgeSubTab::WikiDocs => {
                "Let your AI search offline docs (Wikipedia, MDN, coding guides, and more) with no internet and zero extra GPU memory."
            }
            KnowledgeSubTab::LiveData => {
                "Optional live RSS news and Open-Meteo weather tools for projects with Internet and Web tools enabled."
            }
            KnowledgeSubTab::Skills => {
                "Reusable `/skill-name` playbooks (`SKILL.md`) available across projects — create your own, import from other harnesses, or install curated packs."
            }
        };

        let wiki_picks: Vec<_> = CURATED_LIBRARIES
            .iter()
            .filter(|c| c.category == CuratedCategory::GeneralKnowledge)
            .collect();
        let dev_picks: Vec<_> = CURATED_LIBRARIES
            .iter()
            .filter(|c| c.category == CuratedCategory::DeveloperDocs)
            .collect();

        v_flex()
            .gap_4()
            // Header + sub-group switcher
            .child(
                v_flex()
                    .gap_2()
                    .child(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .gap_2()
                            .flex_wrap()
                            .child(
                                div()
                                    .text_lg()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .child("Knowledge"),
                            )
                            .child(
                                h_flex()
                                    .gap_2()
                                    .items_center()
                                    .flex_wrap()
                                    .when(active_sub == KnowledgeSubTab::WikiDocs, |row| {
                                        row.child(
                                            Button::new("knowledge-import-pack")
                                                .small()
                                                .label("Import guides…")
                                                .tooltip("Link a local folder of Markdown (.md) agent guides")
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    let entity = cx.entity().downgrade();
                                                    let backend = this.backend.clone();
                                                    choose_folder(
                                                        "Choose a folder of Markdown guides",
                                                        move |path, cx| {
                                                            let (tx, rx) = tokio::sync::oneshot::channel();
                                                            let app = backend.app.clone();
                                                            backend.tokio.spawn(async move {
                                                                let res = tokio::task::spawn_blocking(move || {
                                                                    app.knowledge
                                                                        .import_local_pack(&path, None)
                                                                        .map_err(|e| format!("{e:#}"))
                                                                })
                                                                .await
                                                                .unwrap_or_else(|e| Err(format!("{e}")));
                                                                let _ = tx.send(res);
                                                            });
                                                            cx.spawn(async move |cx| {
                                                                if let Ok(res) = rx.await {
                                                                    let _ = entity.update(cx, |this, cx| {
                                                                        match res {
                                                                            Ok(pack) => this.set_notice(
                                                                                format!(
                                                                                    "Added guide pack {} ({} guides).",
                                                                                    pack.title, pack.guide_count
                                                                                ),
                                                                                false,
                                                                                cx,
                                                                            ),
                                                                            Err(err) => this.set_notice(err, true, cx),
                                                                        }
                                                                        cx.notify();
                                                                    });
                                                                }
                                                            })
                                                            .detach();
                                                        },
                                                        cx,
                                                    );
                                                })),
                                        )
                                        .child(
                                            Button::new("knowledge-import-zim")
                                                .small()
                                                .label("Import .zim…")
                                                .tooltip("Link an existing Kiwix .zim archive from disk")
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    let entity = cx.entity().downgrade();
                                                    let backend = this.backend.clone();
                                                    choose_file(
                                                        "Choose a Kiwix .zim archive",
                                                        move |path, cx| {
                                                            let (tx, rx) = tokio::sync::oneshot::channel();
                                                            let app = backend.app.clone();
                                                            backend.tokio.spawn(async move {
                                                                let res = app
                                                                    .knowledge
                                                                    .import_local_zim(&path, false, None)
                                                                    .await
                                                                    .map_err(|e| format!("{e:#}"));
                                                                let _ = tx.send(res);
                                                            });
                                                            cx.spawn(async move |cx| {
                                                                if let Ok(res) = rx.await {
                                                                    let _ = entity.update(cx, |this, cx| {
                                                                        match res {
                                                                            Ok(out) => this.set_notice(
                                                                                format!(
                                                                                    "Added offline library {} ({}).",
                                                                                    out.key,
                                                                                    out.snapshot.filename
                                                                                ),
                                                                                false,
                                                                                cx,
                                                                            ),
                                                                            Err(err) => this.set_notice(err, true, cx),
                                                                        }
                                                                        cx.notify();
                                                                    });
                                                                }
                                                            })
                                                            .detach();
                                                        },
                                                        cx,
                                                    );
                                                })),
                                        )
                                        .when(has_installed, |row| {
                                            row.child(
                                                Button::new("knowledge-check-updates")
                                                    .small()
                                                    .disabled(self.knowledge_checking_updates)
                                                    .label(if self.knowledge_checking_updates {
                                                        "Checking…"
                                                    } else {
                                                        "Check updates"
                                                    })
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.run_knowledge_update_check(false, cx);
                                                    })),
                                            )
                                        })
                                    })
                                    .when(active_sub == KnowledgeSubTab::Skills, |row| {
                                        row.child(
                                            Button::new("knowledge-skill-import-folder")
                                                .small()
                                                .ghost()
                                                .label("Import folder…")
                                                .tooltip("Import a local folder containing SKILL.md skill(s)")
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.choose_local_skill_folder_to_import(cx);
                                                })),
                                        )
                                        .child(
                                            Button::new("knowledge-skill-new")
                                                .primary()
                                                .small()
                                                .icon(IconName::Plus)
                                                .label("New skill")
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.open_new_custom_skill_editor(window, cx);
                                                })),
                                        )
                                    }),
                            ),
                    )
                    .child(
                        h_flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .flex_wrap()
                            .child(
                                TabBar::new("knowledge-sub-tabs")
                                    .segmented()
                                    .selected_index(sub_ix)
                                    .on_click(cx.listener(|this, ix, _, cx| {
                                        if let Some(&next) = KnowledgeSubTab::ALL.get(*ix) {
                                            this.knowledge_sub_tab = next;
                                            if next == KnowledgeSubTab::Skills {
                                                this.refresh_global_skills(cx);
                                            }
                                            this.scroll_handle
                                                .set_offset(gpui_kit::point(px(0.0), px(0.0)));
                                            cx.notify();
                                        }
                                    }))
                                    .child(Tab::new().label(wiki_label))
                                    .child(Tab::new().label(live_label))
                                    .child(Tab::new().label(skills_label)),
                            ),
                    )
                    .child(div().text_sm().text_color(p.muted).child(subtitle))
                    .when(
                        active_sub == KnowledgeSubTab::WikiDocs && kiwix_missing,
                        |col| {
                            let can_auto_install =
                                superviser_core::knowledge::kiwix_auto_install_supported();
                            let installing = self.kiwix_installing;
                            let install_err = self.kiwix_install_error.clone();
                            let tone = if can_auto_install { p.warn } else { p.bad };
                            col.child(
                                v_flex()
                                    .px_3()
                                    .py_2p5()
                                    .gap_1p5()
                                    .rounded(px(10.0))
                                    .bg(tone.opacity(0.08))
                                    .border_1()
                                    .border_color(tone.opacity(0.35))
                                    .child(
                                        h_flex()
                                            .gap_x_3()
                                            .gap_y_2()
                                            .items_center()
                                            .flex_wrap()
                                            .child(
                                                Icon::new(IconName::TriangleAlert)
                                                    .size(px(14.0))
                                                    .text_color(tone),
                                            )
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .min_w(px(220.0))
                                                    .text_xs()
                                                    .text_color(p.text)
                                                    .child(if can_auto_install {
                                                        "The offline reader (kiwix-serve) isn't installed yet. It downloads on its own the first time it's needed, or you can get it now."
                                                    } else {
                                                        "The offline reader (kiwix-serve) isn't installed, so Wikipedia and docs archives can't be searched. Install kiwix-serve, or set SUPERVISER_KIWIX_SERVE to its path."
                                                    }),
                                            )
                                            .when(can_auto_install, |row| {
                                                row.child(
                                                    Button::new("knowledge-install-kiwix")
                                                        .xsmall()
                                                        .primary()
                                                        .disabled(installing)
                                                        .label(if installing {
                                                            "Downloading kiwix-serve…"
                                                        } else {
                                                            "Download kiwix-serve"
                                                        })
                                                        .on_click(cx.listener(|this, _, _, cx| {
                                                            this.start_kiwix_install(cx);
                                                        })),
                                                )
                                            }),
                                    )
                                    .when_some(install_err, |box_col, err| {
                                        box_col.child(
                                            div()
                                                .text_xs()
                                                .text_color(p.bad)
                                                .child(format!("Download failed: {err}")),
                                        )
                                    }),
                            )
                        },
                    ),
            )
            // Live Data sub-tab
            .when(active_sub == KnowledgeSubTab::LiveData, |col| {
                col.child(self.render_live_feeds_and_weather_card(p, cx))
            })
            // Skills sub-tab
            .when(active_sub == KnowledgeSubTab::Skills, |col| {
                col.child(self.render_knowledge_skills_subtab(p, cx))
            })
            // Wiki & Docs sub-tab
            .when(active_sub == KnowledgeSubTab::WikiDocs, |col| {
                col.child(
                    v_flex()
                        .gap_4()
            // Tight-disk update confirmation banner
            .when_some(self.pending_knowledge_swap.as_ref(), |col, swap| {
                let remote_for_confirm = swap.remote.clone();
                col.child(
                    v_flex()
                        .p_3()
                        .gap_2()
                        .rounded(px(10.0))
                        .bg(p.panel)
                        .border_1()
                        .border_color(p.warn)
                        .child(
                            div()
                                .text_sm()
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .text_color(p.warn)
                                .child(format!(
                                    "Not enough free space to keep both copies of {}",
                                    swap.remote.title
                                )),
                        )
                        .child(div().text_xs().text_color(p.muted).child(format!(
                            "The new copy needs {} ({} free). Removing your existing {} copy first frees enough room to download the update.",
                            format_bytes(swap.needed_bytes),
                            format_bytes(swap.free_bytes),
                            format_bytes(swap.old_bytes),
                        )))
                        .child(
                            h_flex()
                                .gap_2()
                                .child(
                                    Button::new("knowledge-swap-confirm")
                                        .primary()
                                        .small()
                                        .label("Remove old copy & update")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.pending_knowledge_swap = None;
                                            if let Err(err) = this
                                                .backend
                                                .start_download_knowledge(remote_for_confirm.clone(), true)
                                            {
                                                this.set_notice(err, true, cx);
                                            }
                                            cx.notify();
                                        })),
                                )
                                .child(
                                    Button::new("knowledge-swap-cancel")
                                        .ghost()
                                        .small()
                                        .label("Cancel")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.pending_knowledge_swap = None;
                                            cx.notify();
                                        })),
                                ),
                        ),
                )
            })
            // Installed Agent Guide Packs
            .when(!packs.is_empty(), |col| {
                col.child(
                    v_flex()
                        .gap_2()
                        .child(
                            div()
                                .text_sm()
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .child(format!("Installed Agent Guide Packs ({})", packs.len())),
                        )
                        .children(packs.iter().enumerate().map(|(idx, pack)| {
                            let dl_key = format!("pack:{}", pack.key);
                            let is_downloading = self.downloads.contains_key(&dl_key);
                            let confirming_delete =
                                self.confirm_delete_pack.as_deref() == Some(pack.key.as_str());
                            let pack_age = pack.age_days(now_secs);
                            let pack_date = pack
                                .released_at
                                .as_deref()
                                .map(release_tag_from_iso)
                                .filter(|d| d != "unknown");

                            let update_banner: Option<(String, gpui_kit::Hsla, Option<RemoteGuidePack>)> =
                                match pack_update_by_key.get(&pack.key) {
                                    Some(PackUpdateStatus::UpdateAvailable {
                                        past_threshold,
                                        latest,
                                        ..
                                    }) => {
                                        let label = format!(
                                            "{} ({})",
                                            if *past_threshold {
                                                "Update suggested"
                                            } else {
                                                "Newer release"
                                            },
                                            latest.version
                                        );
                                        let color = if *past_threshold { p.warn } else { p.accent };
                                        Some((label, color, Some((**latest).clone())))
                                    }
                                    Some(PackUpdateStatus::AgingOffline { age_days, .. }) => Some((
                                        format!("Offline copy is {} old", format_age_days(*age_days)),
                                        p.warn,
                                        None,
                                    )),
                                    _ => None,
                                };

                            let mut meta_parts = vec![format!(
                                "{} {}",
                                pack.guide_count,
                                if pack.guide_count == 1 { "guide" } else { "guides" }
                            )];
                            if pack.size_bytes > 0 {
                                meta_parts.push(format_bytes(pack.size_bytes));
                            }
                            if let Some(ver) = pack.version.as_deref().filter(|s| !s.is_empty()) {
                                meta_parts.push(ver.to_string());
                            } else if let Some(d) = pack_date {
                                meta_parts.push(format!("Updated {d}"));
                            }
                            if let Some(days) = pack_age {
                                meta_parts.push(format!("{} old", format_age_days(days)));
                            }
                            if !pack.managed {
                                meta_parts.push("Linked folder".into());
                            }

                            let key_toggle = pack.key.clone();
                            let key_del = pack.key.clone();
                            let key_del_confirm = pack.key.clone();

                            v_flex()
                                .p_3()
                                .gap_2()
                                .rounded(px(10.0))
                                .bg(p.panel)
                                .border_1()
                                .border_color(p.line)
                                .child(
                                    h_flex()
                                        .justify_between()
                                        .items_center()
                                        .gap_2()
                                        .child(
                                            h_flex()
                                                .flex_1()
                                                .min_w_0()
                                                .gap_2()
                                                .items_center()
                                                .child(
                                                    div()
                                                        .id(("kpack-en-tip", idx))
                                                        .flex_shrink_0()
                                                        .tooltip(|w, cx| {
                                                            Tooltip::new("Uncheck to pause offline search for this guide pack without deleting its files")
                                                                .build(w, cx)
                                                        })
                                                        .child(
                                                            Checkbox::new(("kpack-en", idx))
                                                                .checked(pack.enabled)
                                                                .on_click(cx.listener(
                                                                    move |this, checked, _, cx| {
                                                                        if let Err(e) = this
                                                                            .backend
                                                                            .app
                                                                            .knowledge
                                                                            .set_pack_enabled(
                                                                                &key_toggle,
                                                                                *checked,
                                                                            )
                                                                        {
                                                                            this.set_notice(
                                                                                format!("{e:#}"),
                                                                                true,
                                                                                cx,
                                                                            );
                                                                        }
                                                                        cx.notify();
                                                                    },
                                                                )),
                                                        ),
                                                )
                                                .child(
                                                    v_flex()
                                                        .flex_1()
                                                        .min_w_0()
                                                        .child(
                                                            h_flex()
                                                                .gap_1p5()
                                                                .items_center()
                                                                .min_w_0()
                                                                .child(
                                                                    div()
                                                                        .min_w_0()
                                                                        .truncate()
                                                                        .text_sm()
                                                                        .font_weight(
                                                                            gpui_kit::FontWeight::MEDIUM,
                                                                        )
                                                                        .child(pack.title.clone()),
                                                                )
                                                                .child(
                                                                    Tag::secondary()
                                                                        .small()
                                                                        .child("Guide pack"),
                                                                ),
                                                        )
                                                        .child(
                                                            div()
                                                                .truncate()
                                                                .text_xs()
                                                                .text_color(p.muted)
                                                                .child(meta_parts.join(" · ")),
                                                        ),
                                                ),
                                        )
                                        .child(
                                            h_flex()
                                                .flex_shrink_0()
                                                .gap_1p5()
                                                .items_center()
                                                .when_some(
                                                    update_banner
                                                        .as_ref()
                                                        .and_then(|(_, _, r)| r.clone()),
                                                    |row, remote| {
                                                        row.child(
                                                            Button::new(("kpack-upd", idx))
                                                                .primary()
                                                                .xsmall()
                                                                .disabled(is_downloading)
                                                                .label(if is_downloading {
                                                                    "Updating…"
                                                                } else {
                                                                    "Update"
                                                                })
                                                                .on_click(cx.listener(
                                                                    move |this, _, _, cx| {
                                                                        if let Err(err) = this
                                                                            .backend
                                                                            .start_download_guide_pack(
                                                                                remote.clone(),
                                                                            )
                                                                        {
                                                                            this.set_notice(err, true, cx);
                                                                        } else {
                                                                            cx.notify();
                                                                        }
                                                                    },
                                                                )),
                                                        )
                                                    },
                                                )
                                                .when(!confirming_delete, |row| {
                                                    row.child(
                                                        Button::new(("kpack-del", idx))
                                                            .ghost()
                                                            .xsmall()
                                                            .label("Remove")
                                                            .on_click(cx.listener(
                                                                move |this, _, _, cx| {
                                                                    this.confirm_delete_pack =
                                                                        Some(key_del.clone());
                                                                    cx.notify();
                                                                },
                                                            )),
                                                    )
                                                })
                                                .when(confirming_delete, |row| {
                                                    row.child(
                                                        Button::new(("kpack-del-yes", idx))
                                                            .danger()
                                                            .xsmall()
                                                            .label("Confirm remove")
                                                            .on_click(cx.listener(
                                                                move |this, _, _, cx| {
                                                                    this.confirm_delete_pack = None;
                                                                    let app = this.backend.app.clone();
                                                                    let k = key_del_confirm.clone();
                                                                    let (tx, rx) = tokio::sync::oneshot::channel();
                                                                    this.backend.tokio.spawn(async move {
                                                                        let res = tokio::task::spawn_blocking(move || {
                                                                            app.knowledge
                                                                                .delete_pack(&k)
                                                                                .map_err(|e| format!("{e:#}"))
                                                                        })
                                                                        .await
                                                                        .unwrap_or_else(|e| Err(format!("{e}")));
                                                                        let _ = tx.send(res);
                                                                    });
                                                                    cx.spawn(async move |this, cx| {
                                                                        if let Ok(Err(err)) = rx.await {
                                                                            let _ = this.update(cx, |this, cx| {
                                                                                this.set_notice(err, true, cx);
                                                                            });
                                                                        }
                                                                    })
                                                                    .detach();
                                                                    cx.notify();
                                                                },
                                                            )),
                                                    )
                                                    .child(
                                                        Button::new(("kpack-del-no", idx))
                                                            .ghost()
                                                            .xsmall()
                                                            .label("Cancel")
                                                            .on_click(cx.listener(
                                                                |this, _, _, cx| {
                                                                    this.confirm_delete_pack = None;
                                                                    cx.notify();
                                                                },
                                                            )),
                                                    )
                                                }),
                                        ),
                                )
                                .when_some(update_banner, |card, (msg, color, _)| {
                                    card.child(div().text_xs().text_color(color).child(msg))
                                })
                        })),
                )
            })
            // Installed libraries
            .when(!libraries.is_empty(), |col| {
                col.child(
                    v_flex()
                        .gap_2()
                        .child(
                            div()
                                .text_sm()
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .child(format!("Installed ({})", libraries.len())),
                        )
                        .children(libraries.iter().enumerate().map(|(idx, lib)| {
                            let active = lib.active_snapshot();
                            let active_date = active
                                .and_then(|s| s.released_at.as_deref())
                                .map(release_tag_from_iso)
                                .filter(|d| d != "unknown");
                            let active_age_days = active.and_then(|s| s.age_days(now_secs));
                            let active_size = active.map_or(0, |s| s.size_bytes);
                            let archived = lib.archived_snapshots();
                            let archived_bytes = lib.archived_bytes();
                            let dl_key = format!("knowledge:{}", lib.key);
                            let is_downloading = self.downloads.contains_key(&dl_key);
                            let confirming_delete =
                                self.confirm_delete_knowledge.as_deref() == Some(lib.key.as_str());

                            let update_status = update_by_key.get(&lib.key);
                            let update_banner: Option<(String, gpui_kit::Hsla, Option<RemoteLibrary>)> =
                                match update_status {
                                    Some(LibraryUpdateStatus::UpdateAvailable {
                                        past_threshold,
                                        latest,
                                        ..
                                    }) => {
                                        let label = format!(
                                            "{} ({} · {})",
                                            if *past_threshold {
                                                "Update suggested"
                                            } else {
                                                "Newer release"
                                            },
                                            latest.release_tag(),
                                            format_bytes(latest.size_bytes)
                                        );
                                        let color = if *past_threshold { p.warn } else { p.accent };
                                        Some((label, color, Some((**latest).clone())))
                                    }
                                    Some(LibraryUpdateStatus::AgingOffline { age_days, .. }) => Some((
                                        format!("Offline copy is {} old", format_age_days(*age_days)),
                                        p.warn,
                                        None,
                                    )),
                                    _ => None,
                                };

                            let mut meta_parts = Vec::new();
                            if active_size > 0 {
                                meta_parts.push(format_bytes(active_size));
                            }
                            if let Some(d) = active_date {
                                meta_parts.push(format!("Released {d}"));
                            }
                            if let Some(days) = active_age_days {
                                meta_parts.push(format!("{} old", format_age_days(days)));
                            }
                            if let Some(s) = active
                                && !s.managed
                            {
                                meta_parts.push("Linked file".into());
                            }

                            let key_toggle = lib.key.clone();
                            let key_del = lib.key.clone();
                            let key_del_confirm = lib.key.clone();
                            let key_clean = lib.key.clone();

                            v_flex()
                                .p_3()
                                .gap_2()
                                .rounded(px(10.0))
                                .bg(p.panel)
                                .border_1()
                                .border_color(p.line)
                                .child(
                                    h_flex()
                                        .justify_between()
                                        .items_center()
                                        .gap_2()
                                        .child(
                                            h_flex()
                                                .flex_1()
                                                .min_w_0()
                                                .gap_2()
                                                .items_center()
                                                .child(
                                                    div()
                                                        .id(("klib-en-tip", idx))
                                                        .flex_shrink_0()
                                                        .tooltip(|w, cx| {
                                                            Tooltip::new("Uncheck to pause offline search for this library without deleting its files")
                                                                .build(w, cx)
                                                        })
                                                        .child(
                                                            Checkbox::new(("klib-en", idx))
                                                                .checked(lib.enabled)
                                                                .on_click(cx.listener(
                                                                    move |this, checked, _, cx| {
                                                                        let app =
                                                                            this.backend.app.clone();
                                                                        let k = key_toggle.clone();
                                                                        let on = *checked;
                                                                        let (tx, rx) =
                                                                            tokio::sync::oneshot::channel();
                                                                        this.backend.tokio.spawn(
                                                                            async move {
                                                                                let res = app
                                                                                    .knowledge
                                                                                    .set_enabled(
                                                                                        &k, on,
                                                                                    )
                                                                                    .await
                                                                                    .map_err(|e| {
                                                                                        format!(
                                                                                            "{e:#}"
                                                                                        )
                                                                                    });
                                                                                let _ = tx.send(res);
                                                                            },
                                                                        );
                                                                        cx.spawn(
                                                                            async move |this, cx| {
                                                                                if let Ok(Err(err)) =
                                                                                    rx.await
                                                                                {
                                                                                    let _ = this.update(
                                                                                        cx,
                                                                                        |this, cx| {
                                                                                            this.set_notice(
                                                                                                err,
                                                                                                true,
                                                                                                cx,
                                                                                            );
                                                                                        },
                                                                                    );
                                                                                }
                                                                            },
                                                                        )
                                                                        .detach();
                                                                        cx.notify();
                                                                    },
                                                                )),
                                                        ),
                                                )
                                                .child(
                                                    v_flex()
                                                        .flex_1()
                                                        .min_w_0()
                                                        .child(
                                                            div()
                                                                .truncate()
                                                                .text_sm()
                                                                .font_weight(
                                                                    gpui_kit::FontWeight::MEDIUM,
                                                                )
                                                                .child(lib.title.clone()),
                                                        )
                                                        .child(
                                                            div()
                                                                .truncate()
                                                                .text_xs()
                                                                .text_color(p.muted)
                                                                .child(meta_parts.join(" · ")),
                                                        ),
                                                ),
                                        )
                                        .child(
                                            h_flex()
                                                .flex_shrink_0()
                                                .gap_1p5()
                                                .items_center()
                                                .when_some(
                                                    update_banner
                                                        .as_ref()
                                                        .and_then(|(_, _, r)| r.clone()),
                                                    |row, remote| {
                                                        let k_upd = lib.key.clone();
                                                        row.child(
                                                            Button::new(("klib-upd", idx))
                                                                .primary()
                                                                .xsmall()
                                                                .disabled(is_downloading)
                                                                .label(if is_downloading {
                                                                    "Updating…"
                                                                } else {
                                                                    "Update"
                                                                })
                                                                .on_click(cx.listener(
                                                                    move |this, _, _, cx| {
                                                                        this.trigger_knowledge_update(
                                                                            k_upd.clone(),
                                                                            remote.clone(),
                                                                            cx,
                                                                        );
                                                                    },
                                                                )),
                                                        )
                                                    },
                                                )
                                                .when(!confirming_delete, |row| {
                                                    row.child(
                                                        Button::new(("klib-del", idx))
                                                            .ghost()
                                                            .xsmall()
                                                            .label("Remove")
                                                            .on_click(cx.listener(
                                                                move |this, _, _, cx| {
                                                                    this.confirm_delete_knowledge =
                                                                        Some(key_del.clone());
                                                                    cx.notify();
                                                                },
                                                            )),
                                                    )
                                                })
                                                .when(confirming_delete, |row| {
                                                    row.child(
                                                        Button::new(("klib-del-yes", idx))
                                                            .danger()
                                                            .xsmall()
                                                            .label("Confirm remove")
                                                            .on_click(cx.listener(
                                                                move |this, _, _, cx| {
                                                                    this.confirm_delete_knowledge =
                                                                        None;
                                                                    let app =
                                                                        this.backend.app.clone();
                                                                    let k =
                                                                        key_del_confirm.clone();
                                                                    let (tx, rx) = tokio::sync::oneshot::channel();
                                                                    this.backend.tokio.spawn(
                                                                        async move {
                                                                            let res = app
                                                                                .knowledge
                                                                                .delete_library(&k)
                                                                                .await
                                                                                .map_err(|e| format!("{e:#}"));
                                                                            let _ = tx.send(res);
                                                                        },
                                                                    );
                                                                    cx.spawn(async move |this, cx| {
                                                                        if let Ok(Err(err)) = rx.await {
                                                                            let _ = this.update(cx, |this, cx| {
                                                                                this.set_notice(err, true, cx);
                                                                            });
                                                                        }
                                                                    })
                                                                    .detach();
                                                                    cx.notify();
                                                                },
                                                            )),
                                                    )
                                                    .child(
                                                        Button::new(("klib-del-no", idx))
                                                            .ghost()
                                                            .xsmall()
                                                            .label("Cancel")
                                                            .on_click(cx.listener(
                                                                |this, _, _, cx| {
                                                                    this.confirm_delete_knowledge =
                                                                        None;
                                                                    cx.notify();
                                                                },
                                                            )),
                                                    )
                                                }),
                                        ),
                                )
                                .when_some(update_banner, |card, (msg, color, _)| {
                                    card.child(div().text_xs().text_color(color).child(msg))
                                })
                                // Archived older snapshots (when keep_old_versions was used)
                                .when(!archived.is_empty(), |card| {
                                    let confirming_clean =
                                        self.confirm_clean_old_knowledge.as_deref()
                                            == Some(lib.key.as_str());
                                    let key_clean_confirm = key_clean.clone();
                                    card.child(
                                        v_flex()
                                            .mt_1()
                                            .pt_2()
                                            .gap_1()
                                            .border_t_1()
                                            .border_color(p.line)
                                            .child(
                                                h_flex()
                                                    .justify_between()
                                                    .items_center()
                                                    .gap_2()
                                                    .child(
                                                        div()
                                                            .flex_1()
                                                            .min_w_0()
                                                            .truncate()
                                                            .text_xs()
                                                            .text_color(p.muted)
                                                            .child(format!(
                                                                "Older versions kept on disk ({} · {})",
                                                                archived.len(),
                                                                format_bytes(archived_bytes)
                                                            )),
                                                    )
                                                    .child(if confirming_clean {
                                                        h_flex()
                                                            .flex_shrink_0()
                                                            .gap_1()
                                                            .items_center()
                                                            .child(
                                                                Button::new((
                                                                    "klib-clean-old-yes",
                                                                    idx,
                                                                ))
                                                                .danger()
                                                                .xsmall()
                                                                .label("Confirm clean up")
                                                                .on_click(cx.listener(
                                                                    move |this, _, _, cx| {
                                                                        this.confirm_clean_old_knowledge =
                                                                            None;
                                                                        let app = this
                                                                            .backend
                                                                            .app
                                                                            .clone();
                                                                        let k = key_clean_confirm
                                                                            .clone();
                                                                        let (tx, rx) =
                                                                            tokio::sync::oneshot::channel();
                                                                        this.backend.tokio.spawn(
                                                                            async move {
                                                                                let res = app
                                                                                    .knowledge
                                                                                    .delete_old_versions(&k)
                                                                                    .await
                                                                                    .map_err(|e| {
                                                                                        format!(
                                                                                            "{e:#}"
                                                                                        )
                                                                                    });
                                                                                let _ =
                                                                                    tx.send(res);
                                                                            },
                                                                        );
                                                                        cx.spawn(
                                                                            async move |this, cx| {
                                                                                if let Ok(Err(
                                                                                    err,
                                                                                )) = rx.await
                                                                                {
                                                                                    let _ = this.update(
                                                                                        cx,
                                                                                        |this, cx| {
                                                                                            this.set_notice(
                                                                                                err,
                                                                                                true,
                                                                                                cx,
                                                                                            );
                                                                                        },
                                                                                    );
                                                                                }
                                                                            },
                                                                        )
                                                                        .detach();
                                                                        cx.notify();
                                                                    },
                                                                )),
                                                            )
                                                            .child(
                                                                Button::new((
                                                                    "klib-clean-old-no",
                                                                    idx,
                                                                ))
                                                                .ghost()
                                                                .xsmall()
                                                                .label("Cancel")
                                                                .on_click(cx.listener(
                                                                    |this, _, _, cx| {
                                                                        this.confirm_clean_old_knowledge =
                                                                            None;
                                                                        cx.notify();
                                                                    },
                                                                )),
                                                            )
                                                            .into_any_element()
                                                    } else {
                                                        div()
                                                            .flex_shrink_0()
                                                            .child(
                                                                Button::new(("klib-clean-old", idx))
                                                                    .ghost()
                                                                    .xsmall()
                                                                    .label("Clean up old versions")
                                                                    .on_click(cx.listener(
                                                                        move |this, _, _, cx| {
                                                                            this.confirm_clean_old_knowledge =
                                                                                Some(key_clean.clone());
                                                                            cx.notify();
                                                                        },
                                                                    )),
                                                            )
                                                            .into_any_element()
                                                    }),
                                            )
                                            .children(archived.into_iter().enumerate().map(
                                                |(s_idx, snap)| {
                                                    let snap_id_use = snap.id.clone();
                                                    let snap_id_del = snap.id.clone();
                                                    let snap_id_del_confirm = snap.id.clone();
                                                    let key_use = lib.key.clone();
                                                    let key_sdel = lib.key.clone();
                                                    let key_sdel_confirm = lib.key.clone();
                                                    let bid = (idx << 16) | s_idx;
                                                    let confirming_snap = self
                                                        .confirm_delete_knowledge_snapshot
                                                        .as_ref()
                                                        .is_some_and(|(k, sid)| {
                                                            k == &lib.key && sid == &snap.id
                                                        });
                                                    h_flex()
                                                        .justify_between()
                                                        .items_center()
                                                        .gap_2()
                                                        .text_xs()
                                                        .text_color(p.muted)
                                                        .child(
                                                            div()
                                                                .flex_1()
                                                                .min_w_0()
                                                                .truncate()
                                                                .child(format!(
                                                                    "{} · {}",
                                                                    snap.id,
                                                                    format_bytes(snap.size_bytes)
                                                                )),
                                                        )
                                                        .child(
                                                            h_flex()
                                                                .flex_shrink_0()
                                                                .gap_1()
                                                                .items_center()
                                                                .child(
                                                                    Button::new(("ksnap-use", bid))
                                                                        .ghost()
                                                                        .xsmall()
                                                                        .label("Use")
                                                                        .on_click(cx.listener(
                                                                            move |this, _, _, cx| {
                                                                                let app = this
                                                                                    .backend
                                                                                    .app
                                                                                    .clone();
                                                                                let k =
                                                                                    key_use.clone();
                                                                                let sid =
                                                                                    snap_id_use
                                                                                        .clone();
                                                                                let (tx, rx) = tokio::sync::oneshot::channel();
                                                                                this.backend
                                                                                    .tokio
                                                                                    .spawn(async move {
                                                                                        let res = app
                                                                                            .knowledge
                                                                                            .activate_snapshot(
                                                                                                &k, &sid,
                                                                                            )
                                                                                            .await
                                                                                            .map_err(|e| format!("{e:#}"));
                                                                                        let _ = tx.send(res);
                                                                                    });
                                                                                cx.spawn(async move |this, cx| {
                                                                                    if let Ok(Err(err)) = rx.await {
                                                                                        let _ = this.update(cx, |this, cx| {
                                                                                            this.set_notice(err, true, cx);
                                                                                        });
                                                                                    }
                                                                                })
                                                                                .detach();
                                                                                cx.notify();
                                                                            },
                                                                        )),
                                                                )
                                                                .when(!confirming_snap, |row| {
                                                                    row.child(
                                                                        Button::new((
                                                                            "ksnap-del",
                                                                            bid,
                                                                        ))
                                                                        .ghost()
                                                                        .xsmall()
                                                                        .label("Delete")
                                                                        .on_click(cx.listener(
                                                                            move |this, _, _, cx| {
                                                                                this.confirm_delete_knowledge_snapshot =
                                                                                    Some((
                                                                                        key_sdel.clone(),
                                                                                        snap_id_del.clone(),
                                                                                    ));
                                                                                cx.notify();
                                                                            },
                                                                        )),
                                                                    )
                                                                })
                                                                .when(confirming_snap, |row| {
                                                                    row.child(
                                                                        Button::new((
                                                                            "ksnap-del-yes",
                                                                            bid,
                                                                        ))
                                                                        .danger()
                                                                        .xsmall()
                                                                        .label("Confirm")
                                                                        .on_click(cx.listener(
                                                                            move |this, _, _, cx| {
                                                                                this.confirm_delete_knowledge_snapshot =
                                                                                    None;
                                                                                let app = this
                                                                                    .backend
                                                                                    .app
                                                                                    .clone();
                                                                                let k =
                                                                                    key_sdel_confirm
                                                                                        .clone();
                                                                                let sid =
                                                                                    snap_id_del_confirm
                                                                                        .clone();
                                                                                let (tx, rx) = tokio::sync::oneshot::channel();
                                                                                this.backend
                                                                                    .tokio
                                                                                    .spawn(async move {
                                                                                        let res = app
                                                                                            .knowledge
                                                                                            .delete_snapshot(
                                                                                                &k, &sid,
                                                                                            )
                                                                                            .await
                                                                                            .map_err(|e| format!("{e:#}"));
                                                                                        let _ = tx.send(res);
                                                                                    });
                                                                                cx.spawn(async move |this, cx| {
                                                                                    if let Ok(Err(err)) = rx.await {
                                                                                        let _ = this.update(cx, |this, cx| {
                                                                                            this.set_notice(err, true, cx);
                                                                                        });
                                                                                    }
                                                                                })
                                                                                .detach();
                                                                                cx.notify();
                                                                            },
                                                                        )),
                                                                    )
                                                                    .child(
                                                                        Button::new((
                                                                            "ksnap-del-no",
                                                                            bid,
                                                                        ))
                                                                        .ghost()
                                                                        .xsmall()
                                                                        .label("Cancel")
                                                                        .on_click(cx.listener(
                                                                            |this, _, _, cx| {
                                                                                this.confirm_delete_knowledge_snapshot =
                                                                                    None;
                                                                                cx.notify();
                                                                            },
                                                                        )),
                                                                    )
                                                                }),
                                                        )
                                                },
                                            )),
                                    )
                                })
                        })),
                )
            })
            // Update & retention settings card (above starter picks when libraries are installed)
            .when(!libraries.is_empty(), |col| {
                col.child(self.render_knowledge_settings_card(p, cx))
            })
            // Curated Agent Guide Packs & Starter Libraries
            .child(self.render_curated_packs_section(&installed_pack_keys, cx))
            .child(self.render_curated_section(
                "General knowledge (Wikipedia)",
                &wiki_picks,
                &installed_keys,
                0,
                cx,
            ))
            .child(self.render_curated_section(
                "Developer docs",
                &dev_picks,
                &installed_keys,
                100,
                cx,
            ))
            // Update & retention settings card (below starter picks on first run when 0 libraries installed)
            .when(libraries.is_empty(), |col| {
                col.child(self.render_knowledge_settings_card(p, cx))
            })
            // Live Kiwix OPDS search
            .child(
                v_flex()
                    .p_3()
                    .gap_2()
                    .rounded(px(10.0))
                    .bg(p.panel)
                    .border_1()
                    .border_color(p.line)
                    .child(
                        div()
                            .text_sm()
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .child("Search all Kiwix libraries"),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(div().flex_1().child(Input::new(&self.knowledge_search_input)))
                            .child(
                                Button::new("knowledge-opds-search")
                                    .primary()
                                    .small()
                                    .disabled(self.knowledge_searching || knowledge_query_blank)
                                    .label(if self.knowledge_searching {
                                        "Searching…"
                                    } else {
                                        "Search"
                                    })
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.run_knowledge_search(cx);
                                    })),
                            )
                            .when(show_knowledge_clear, |row| {
                                row.child(
                                    Button::new("knowledge-opds-clear")
                                        .ghost()
                                        .small()
                                        .label("Clear")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.knowledge_search_gen =
                                                this.knowledge_search_gen.wrapping_add(1);
                                            this.knowledge_searching = false;
                                            this.knowledge_search_results.clear();
                                            this.knowledge_search_error = None;
                                            this.last_knowledge_query = None;
                                            this.knowledge_search_input.update(cx, |s, cx| {
                                                s.set_value("", window, cx);
                                            });
                                            cx.notify();
                                        })),
                                )
                            }),
                    )
                    .when_some(self.knowledge_search_error.as_ref(), |card, err| {
                        card.child(div().text_xs().text_color(p.bad).child(err.clone()))
                    })
                    .when(
                        self.knowledge_search_results.is_empty()
                            && !self.knowledge_searching
                            && self.knowledge_search_error.is_none()
                            && self.last_knowledge_query.is_some(),
                        |card| {
                            let q = self.last_knowledge_query.as_deref().unwrap_or("");
                            card.child(
                                div()
                                    .text_xs()
                                    .text_color(p.muted)
                                    .child(format!("No libraries found for '{q}'.")),
                            )
                        },
                    )
                    .when(!self.knowledge_search_results.is_empty(), |card| {
                        card.child(v_flex().gap_1p5().children(
                            self.knowledge_search_results
                                .iter()
                                .enumerate()
                                .map(|(idx, entry)| {
                                    let key = entry.key();
                                    let already = installed_keys.contains(&key);
                                    let dl_id = format!("knowledge:{key}");
                                    let downloading = self.downloads.contains_key(&dl_id);
                                    let remote = entry.clone();
                                    h_flex()
                                        .p_2()
                                        .justify_between()
                                        .items_center()
                                        .gap_2()
                                        .rounded(px(8.0))
                                        .bg(p.bg)
                                        .border_1()
                                        .border_color(p.line)
                                        .child(
                                            v_flex()
                                                .flex_1()
                                                .min_w_0()
                                                .child(
                                                    div()
                                                        .text_sm()
                                                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                                                        .child(entry.title.clone()),
                                                )
                                                .child(div().text_xs().text_color(p.muted).child(
                                                    if entry.summary.trim().is_empty() {
                                                        format!(
                                                            "{} · {}",
                                                            format_bytes(entry.size_bytes),
                                                            entry.release_tag(),
                                                        )
                                                    } else {
                                                        format!(
                                                            "{} · {} · {}",
                                                            format_bytes(entry.size_bytes),
                                                            entry.release_tag(),
                                                            entry.summary.trim()
                                                        )
                                                    },
                                                )),
                                        )
                                        .child(
                                            div().flex_shrink_0().child(
                                                Button::new(("kopds-dl", idx))
                                                    .small()
                                                    .disabled(
                                                        downloading
                                                            || entry.acquisition_url.is_none(),
                                                    )
                                                    .when(entry.acquisition_url.is_none(), |b| {
                                                        b.tooltip("This catalog entry has no download link")
                                                    })
                                                    .label(if downloading {
                                                        "Downloading…"
                                                    } else if already {
                                                        "Update"
                                                    } else {
                                                        "Download"
                                                    })
                                                    .on_click(cx.listener(
                                                        move |this, _, _, cx| {
                                                            if already {
                                                                this.trigger_knowledge_update(
                                                                    key.clone(),
                                                                    remote.clone(),
                                                                    cx,
                                                                );
                                                            } else if let Err(err) = this
                                                                .backend
                                                                .start_download_knowledge(
                                                                    remote.clone(),
                                                                    false,
                                                                )
                                                            {
                                                                this.set_notice(err, true, cx);
                                                            } else {
                                                                cx.notify();
                                                            }
                                                        },
                                                    )),
                                            ),
                                        )
                                }),
                        ))
                    }),
            )
                )
            })
    }

    fn update_feeds_settings_async(
        &mut self,
        f: impl FnOnce(&mut superviser_backend::feeds::FeedsSettings) + Send + 'static,
        cx: &mut Context<Self>,
    ) {
        let app = self.backend.app.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = tokio::task::spawn_blocking(move || app.feeds.update_settings(f))
                .await
                .map_err(|e| anyhow::anyhow!("updating feed settings failed: {e}"))
                .and_then(|r| r);
            let _ = tx.send(res.map_err(|e| format!("{e:#}")));
        });
        cx.spawn(async move |this, cx| {
            let Ok(res) = rx.await else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                if let Err(err) = res {
                    this.set_notice(err, true, cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn update_knowledge_settings_async(
        &mut self,
        f: impl FnOnce(&mut superviser_core::knowledge::KnowledgeSettings) + Send + 'static,
        cx: &mut Context<Self>,
    ) {
        let app = self.backend.app.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = tokio::task::spawn_blocking(move || {
                let mut next = app.knowledge.settings();
                f(&mut next);
                app.knowledge.update_settings(next)
            })
            .await
            .map_err(|e| anyhow::anyhow!("updating knowledge settings failed: {e}"))
            .and_then(|r| r);
            let _ = tx.send(res.map_err(|e| format!("{e:#}")));
        });
        cx.spawn(async move |this, cx| {
            let Ok(res) = rx.await else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                if let Err(err) = res {
                    this.set_notice(err, true, cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn save_weather_location(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let loc = self.weather_location_input.read(cx).value().trim().to_string();
        let app = self.backend.app.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = tokio::task::spawn_blocking(move || {
                app.feeds.update_settings(|s| {
                    s.default_location = loc;
                })
            })
            .await
            .map_err(|e| anyhow::anyhow!("saving weather city failed: {e}"))
            .and_then(|r| r);
            let _ = tx.send(res.map_err(|e| format!("{e:#}")));
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(res) = rx.await else {
                return;
            };
            let _ = this.update_in(cx, |this, window, cx| {
                match res {
                    Ok(updated) => {
                        let normalized = updated.default_location;
                        this.weather_location_input.update(cx, |s, cx| {
                            s.set_value(normalized.clone(), window, cx);
                        });
                        let msg = if normalized.is_empty() {
                            "Cleared default weather city.".to_string()
                        } else {
                            format!("Default weather city set to {normalized}.")
                        };
                        this.set_notice(msg, false, cx);
                    }
                    Err(err) => {
                        this.set_notice(format!("Could not save weather city: {err}"), true, cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn add_custom_rss_feed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name = self.custom_feed_name_input.read(cx).value().trim().to_string();
        let url = self.custom_feed_url_input.read(cx).value().trim().to_string();
        let app = self.backend.app.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = tokio::task::spawn_blocking(move || app.feeds.add_custom_feed(&name, &url))
                .await
                .map_err(|e| anyhow::anyhow!("adding custom feed failed: {e}"))
                .and_then(|r| r);
            let _ = tx.send(res.map_err(|e| format!("{e:#}")));
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(res) = rx.await else {
                return;
            };
            let _ = this.update_in(cx, |this, window, cx| {
                match res {
                    Ok(entry) => {
                        this.custom_feed_name_input
                            .update(cx, |s, cx| s.set_value("", window, cx));
                        this.custom_feed_url_input
                            .update(cx, |s, cx| s.set_value("", window, cx));
                        this.set_notice(
                            format!("Added RSS feed \"{}\".", entry.name),
                            false,
                            cx,
                        );
                    }
                    Err(err) => this.set_notice(err, true, cx),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn render_live_feeds_and_weather_card(
        &self,
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let settings = self.backend.app.feeds.settings();
        let enabled_count = settings.feeds.iter().filter(|f| f.enabled).count();
        let fahrenheit = settings.is_fahrenheit();
        let loc_draft = self.weather_location_input.read(cx).value().trim().to_string();
        let loc_dirty = loc_draft != settings.default_location.trim();
        let feed_ready = !self.custom_feed_name_input.read(cx).value().trim().is_empty()
            && !self.custom_feed_url_input.read(cx).value().trim().is_empty();

        v_flex()
            .p_3()
            .gap_3()
            .rounded(px(10.0))
            .bg(p.panel)
            .border_1()
            .border_color(p.line)
            .child(
                v_flex()
                    .gap_1()
                    .child(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                    .child("Live news & weather"),
                            )
                            .child(
                                Tag::secondary()
                                    .small()
                                    .child(format!(
                                "{enabled_count} feed{} active",
                                if enabled_count == 1 { "" } else { "s" }
                            )),
                            ),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(p.muted)
                            .child(
                                "Lets local models safely check recent news from neutral RSS/Atom feeds \
                                 and current forecasts via Open-Meteo (zero API keys). Only exposed to \
                                 projects with Internet access and Web tools enabled.",
                            ),
                    ),
            )
            // Master toggles
            .child(
                h_flex()
                    .gap_4()
                    .flex_wrap()
                    .items_center()
                    .child(
                        Checkbox::new("feeds-news-toggle")
                            .label("News headlines (news_headlines)")
                            .checked(settings.news_enabled)
                            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                let enabled = *checked;
                                this.update_feeds_settings_async(
                                    move |s| {
                                        s.news_enabled = enabled;
                                    },
                                    cx,
                                );
                            })),
                    )
                    .child(
                        Checkbox::new("feeds-weather-toggle")
                            .label("Weather forecast (get_weather)")
                            .checked(settings.weather_enabled)
                            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                let enabled = *checked;
                                this.update_feeds_settings_async(
                                    move |s| {
                                        s.weather_enabled = enabled;
                                    },
                                    cx,
                                );
                            })),
                    ),
            )
            // Weather settings row
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .flex_wrap()
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(200.0))
                            .child(Input::new(&self.weather_location_input)),
                    )
                    .child(
                        Button::new("weather-loc-save")
                            .small()
                            .disabled(!loc_dirty)
                            .label("Save city")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.save_weather_location(window, cx);
                            })),
                    )
                    .child(
                        h_flex()
                            .gap_1()
                            .child({
                                let mut b = Button::new("weather-unit-c").xsmall().label("°C");
                                if !fahrenheit {
                                    b = b.primary();
                                }
                                b.on_click(cx.listener(|this, _, _, cx| {
                                    this.update_feeds_settings_async(
                                        |s| {
                                            s.temperature_unit = "celsius".into();
                                        },
                                        cx,
                                    );
                                }))
                            })
                            .child({
                                let mut b = Button::new("weather-unit-f").xsmall().label("°F");
                                if fahrenheit {
                                    b = b.primary();
                                }
                                b.on_click(cx.listener(|this, _, _, cx| {
                                    this.update_feeds_settings_async(
                                        |s| {
                                            s.temperature_unit = "fahrenheit".into();
                                        },
                                        cx,
                                    );
                                }))
                            }),
                    ),
            )
            // Curated + custom RSS feeds list
            .child(
                v_flex()
                    .gap_1p5()
                    .children(settings.feeds.iter().enumerate().map(|(idx, feed)| {
                        let feed_id_toggle = feed.id.clone();
                        let feed_id_remove = feed.id.clone();
                        let feed_id_confirm = feed.id.clone();
                        let confirming_remove =
                            self.confirm_remove_feed.as_deref() == Some(feed.id.as_str());
                        let feed_name_remove = feed.name.clone();
                        let host = feed
                            .url
                            .strip_prefix("https://")
                            .or_else(|| feed.url.strip_prefix("http://"))
                            .and_then(|s| s.split('/').next())
                            .filter(|s| !s.is_empty())
                            .unwrap_or(&feed.url)
                            .to_string();
                        h_flex()
                            .px_2p5()
                            .py_1p5()
                            .justify_between()
                            .items_center()
                            .gap_2()
                            .rounded(crate::design::radius::SM)
                            .bg(p.bg)
                            .border_1()
                            .border_color(p.line)
                            .child(
                                h_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .gap_2()
                                    .items_center()
                                    .child(
                                        Checkbox::new(("rss-feed-cb", idx))
                                            .label(feed.name.clone())
                                            .checked(feed.enabled)
                                            .on_click(cx.listener(move |this, checked: &bool, _, cx| {
                                                let enabled = *checked;
                                                let feed_id = feed_id_toggle.clone();
                                                let app = this.backend.app.clone();
                                                let (tx, rx) = tokio::sync::oneshot::channel();
                                                this.backend.tokio.spawn(async move {
                                                    let res = tokio::task::spawn_blocking(move || {
                                                        app.feeds.set_feed_enabled(&feed_id, enabled)
                                                    })
                                                    .await
                                                    .map_err(|e| anyhow::anyhow!("updating feed failed: {e}"))
                                                    .and_then(|r| r);
                                                    let _ = tx.send(res.map_err(|e| format!("{e:#}")));
                                                });
                                                cx.spawn(async move |this, cx| {
                                                    if let Ok(Err(err)) = rx.await {
                                                        let _ = this.update(cx, |this, cx| {
                                                            this.set_notice(err, true, cx);
                                                            cx.notify();
                                                        });
                                                    } else {
                                                        let _ = this.update(cx, |_, cx| cx.notify());
                                                    }
                                                })
                                                .detach();
                                            })),
                                    )
                                    .child(Tag::secondary().small().child(feed.category.clone()))
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(p.muted)
                                            .truncate()
                                            .child(host),
                                    ),
                            )
                            .when(feed.custom && !confirming_remove, |row| {
                                row.child(
                                    Button::new(("rss-feed-rm", idx))
                                        .ghost()
                                        .xsmall()
                                        .label("Remove")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.confirm_remove_feed = Some(feed_id_confirm.clone());
                                            cx.notify();
                                        })),
                                )
                            })
                            .when(feed.custom && confirming_remove, |row| {
                                row.child(
                                    Button::new(("rss-feed-rm-yes", idx))
                                        .danger()
                                        .xsmall()
                                        .label("Confirm remove")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.confirm_remove_feed = None;
                                            let feed_id = feed_id_remove.clone();
                                            let feed_name = feed_name_remove.clone();
                                            let app = this.backend.app.clone();
                                            let (tx, rx) = tokio::sync::oneshot::channel();
                                            this.backend.tokio.spawn(async move {
                                                let res = tokio::task::spawn_blocking(move || {
                                                    app.feeds.remove_custom_feed(&feed_id)
                                                })
                                                .await
                                                .map_err(|e| anyhow::anyhow!("removing feed failed: {e}"))
                                                .and_then(|r| r);
                                                let _ = tx.send(res.map_err(|e| format!("{e:#}")));
                                            });
                                            cx.spawn(async move |this, cx| {
                                                let Ok(res) = rx.await else {
                                                    return;
                                                };
                                                let _ = this.update(cx, |this, cx| {
                                                    match res {
                                                        Ok(true) => this.set_notice(
                                                            format!("Removed feed \"{feed_name}\"."),
                                                            false,
                                                            cx,
                                                        ),
                                                        Ok(false) => {}
                                                        Err(err) => {
                                                            this.set_notice(err, true, cx);
                                                        }
                                                    }
                                                    cx.notify();
                                                });
                                            })
                                            .detach();
                                        })),
                                )
                                .child(
                                    Button::new(("rss-feed-rm-no", idx))
                                        .ghost()
                                        .xsmall()
                                        .label("Cancel")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.confirm_remove_feed = None;
                                            cx.notify();
                                        })),
                                )
                            })
                    })),
            )
            // Add custom HTTPS RSS/Atom feed
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .flex_wrap()
                    .child(
                        div()
                            .w(px(160.0))
                            .child(Input::new(&self.custom_feed_name_input)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(200.0))
                            .child(Input::new(&self.custom_feed_url_input)),
                    )
                    .child(
                        Button::new("rss-feed-add")
                            .primary()
                            .small()
                            .disabled(!feed_ready)
                            .label("Add feed")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.add_custom_rss_feed(window, cx);
                            })),
                    ),
            )
    }

    fn render_knowledge_settings_card(
        &self,
        p: crate::theme::Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let settings = self.backend.app.knowledge.settings();
        let view = cx.entity().downgrade();
        kit::section(
            "Updates & storage",
            [
                kit::row(
                    "Suggest updates after",
                    Some("When a library gets older than this, Knowledge offers a newer copy.".into()),
                    kit::segmented(
                        "knowledge-stale-after",
                        STALE_THRESHOLD_PRESETS_DAYS
                            .iter()
                            .map(|&preset| (preset, stale_preset_label(preset).into(), None)),
                        settings.stale_after_days,
                        move |preset, _, cx| {
                            let _ = view.update(cx, |this, cx| {
                                this.update_knowledge_settings_async(
                                    move |next| next.stale_after_days = preset,
                                    cx,
                                );
                            });
                        },
                        p,
                    ),
                    p,
                ),
                kit::row(
                    "Keep older versions",
                    Some(
                        "Off by default, so updating a large archive like full Wikipedia doesn't double its disk use. Only the newest copy is searched."
                            .into(),
                    ),
                    Switch::new("knowledge-keep-old")
                        .checked(settings.keep_old_versions)
                        .on_click(cx.listener(|this, checked: &bool, _, cx| {
                            let keep = *checked;
                            this.update_knowledge_settings_async(
                                move |next| next.keep_old_versions = keep,
                                cx,
                            );
                        })),
                    p,
                ),
                kit::row(
                    "Check for updates automatically",
                    Some("Looks for newer libraries and guide packs while you're online.".into()),
                    Switch::new("knowledge-auto-check")
                        .checked(settings.auto_check_updates)
                        .on_click(cx.listener(|this, checked: &bool, _, cx| {
                            let auto_check = *checked;
                            this.update_knowledge_settings_async(
                                move |next| next.auto_check_updates = auto_check,
                                cx,
                            );
                        })),
                    p,
                ),
            ],
            p,
        )
    }

    fn render_curated_packs_section(
        &self,
        installed_pack_keys: &HashSet<String>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let is_dark = cx.theme().mode == ThemeMode::Dark;
        let p = palette(is_dark);

        v_flex()
            .gap_2()
            .child(
                div()
                    .px_1()
                    .text_xs()
                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                    .text_color(p.muted)
                    .child("Agent guides & skill packs"),
            )
            .child(kit::card(CURATED_GUIDE_PACKS.iter().enumerate().map(|(i, pack)| {
                let installed = installed_pack_keys.contains(pack.key);
                let dl_id = format!("pack:{}", pack.key);
                let downloading = self.downloads.contains_key(&dl_id);
                let pack_key = pack.key.to_string();
                let approx_bytes = pack.approx_size_mb.saturating_mul(1_000_000);

                h_flex()
                    .w_full()
                    .px_4()
                    .py_3()
                    .justify_between()
                    .items_center()
                    .gap_3()
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_0p5()
                            .child(
                                h_flex()
                                    .gap_2()
                                    .items_center()
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                                            .child(pack.title),
                                    )
                                    .when(pack.recommended, |r| {
                                        r.child(Tag::secondary().small().child("Recommended"))
                                    })
                                    .when(installed, |r| {
                                        r.child(Tag::success().small().child("Installed"))
                                    }),
                            )
                            .child(div().text_xs().text_color(p.muted).child(pack.tagline))
                            .child(div().text_xs().text_color(p.muted).child(format!(
                                "{} · {} · Works with the built-in agent and ACP harnesses",
                                format_bytes(approx_bytes),
                                pack.license
                            ))),
                    )
                    .child(
                        Button::new(("kpack-cur-dl", i))
                            .small()
                            .disabled(downloading)
                            .when(!installed && !downloading, |b| b.icon(IconName::Download))
                            .label(if downloading {
                                "Downloading…"
                            } else if installed {
                                "Update"
                            } else {
                                "Download"
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Err(err) = this
                                    .backend
                                    .start_download_curated_guide_pack(pack_key.clone())
                                {
                                    this.set_notice(err, true, cx);
                                } else {
                                    cx.notify();
                                }
                            })),
                    )
                    .into_any_element()
            }), p))
    }

    fn render_curated_section(
        &self,
        heading: &'static str,
        picks: &[&superviser_core::knowledge::CuratedLibrary],
        installed_keys: &HashSet<String>,
        id_offset: usize,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let is_dark = cx.theme().mode == ThemeMode::Dark;
        let p = palette(is_dark);

        // Show what most people want first: recommended picks plus anything already
        // installed or downloading. The rest wait behind "Show more".
        let is_busy = |pick: &superviser_core::knowledge::CuratedLibrary| {
            let key = pick.key();
            installed_keys.contains(&key) || self.downloads.contains_key(&format!("knowledge:{key}"))
        };
        let featured: Vec<bool> = picks
            .iter()
            .map(|pick| pick.recommended || is_busy(pick))
            .collect();
        let featured = if featured.iter().any(|&f| f) {
            featured
        } else {
            (0..picks.len()).map(|i| i < 2).collect()
        };
        let hidden_count = featured.iter().filter(|&&f| !f).count();
        let expanded = self.knowledge_expanded_sections.contains(heading);

        let mut rows: Vec<gpui_kit::AnyElement> = picks
            .iter()
            .enumerate()
            .filter(|(i, _)| expanded || featured[*i])
            .map(|(i, pick)| {
                let key = pick.key();
                let installed = installed_keys.contains(&key);
                let dl_id = format!("knowledge:{key}");
                let downloading = self.downloads.contains_key(&dl_id);
                let slug = pick.name.to_string();
                let flavour = pick.flavour.to_string();
                let title = pick.title.to_string();
                let approx_bytes = pick.approx_size_mb.saturating_mul(1_000_000);

                h_flex()
                    .w_full()
                    .px_4()
                    .py_3()
                    .justify_between()
                    .items_center()
                    .gap_3()
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_0p5()
                            .child(
                                h_flex()
                                    .gap_2()
                                    .items_center()
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                                            .child(pick.title),
                                    )
                                    .when(pick.recommended, |r| {
                                        r.child(Tag::secondary().small().child("Recommended"))
                                    })
                                    .when(installed, |r| {
                                        r.child(Tag::success().small().child("Installed"))
                                    }),
                            )
                            .child(div().text_xs().text_color(p.muted).child(format!(
                                "{} · {}",
                                pick.tagline,
                                format_bytes(approx_bytes)
                            ))),
                    )
                    .child(
                        Button::new(("kcur-dl", id_offset + i))
                            .small()
                            .disabled(downloading)
                            .when(!installed && !downloading, |b| b.icon(IconName::Download))
                            .label(if downloading {
                                "Downloading…"
                            } else if installed {
                                "Re-download"
                            } else {
                                "Download"
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Err(err) = this.backend.start_download_curated_knowledge(
                                    slug.clone(),
                                    flavour.clone(),
                                    title.clone(),
                                    approx_bytes,
                                ) {
                                    this.set_notice(err, true, cx);
                                } else {
                                    cx.notify();
                                }
                            })),
                    )
                    .into_any_element()
            })
            .collect();

        if hidden_count > 0 {
            rows.push(
                h_flex()
                    .id(("kcur-more", id_offset))
                    .w_full()
                    .px_4()
                    .py_2p5()
                    .gap_1p5()
                    .items_center()
                    .cursor_pointer()
                    .rounded(px(10.0))
                    .text_xs()
                    .text_color(p.muted)
                    .hover(|d| d.bg(p.hover).text_color(p.text))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if !this.knowledge_expanded_sections.remove(heading) {
                            this.knowledge_expanded_sections.insert(heading);
                        }
                        cx.notify();
                    }))
                    .child(
                        Icon::new(if expanded {
                            IconName::ChevronUp
                        } else {
                            IconName::ChevronDown
                        })
                        .size(px(13.0)),
                    )
                    .child(if expanded {
                        "Show fewer".to_string()
                    } else {
                        format!("Show {hidden_count} more")
                    })
                    .into_any_element(),
            );
        }

        v_flex()
            .gap_2()
            .child(
                div()
                    .px_1()
                    .text_xs()
                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                    .text_color(p.muted)
                    .child(heading),
            )
            .child(kit::card(rows, p))
    }
}

fn stale_preset_label(days: Option<u32>) -> &'static str {
    match days {
        Some(30) => "1 month",
        Some(90) => "3 months",
        Some(180) => "6 months",
        Some(365) => "1 year",
        Some(_) => "Custom",
        None => "Never",
    }
}

fn format_age_days(days: u32) -> String {
    if days < 1 {
        "today".into()
    } else if days == 1 {
        "1 day".into()
    } else if days < 45 {
        format!("{days} days")
    } else if days < 365 {
        let months = (days + 15) / 30;
        format!("{months} {}", if months == 1 { "month" } else { "months" })
    } else {
        let years = days / 365;
        format!("{years} {}", if years == 1 { "year" } else { "years" })
    }
}

fn format_bytes(bytes: u64) -> String {
    crate::format::format_bytes_compact(bytes)
}
