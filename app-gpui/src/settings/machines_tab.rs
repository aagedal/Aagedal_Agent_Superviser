//! Settings → Machines: find other Agent Superviser machines on the network, pair with a code,
//! and choose what each paired machine may do here (use models, load models, send tasks, update
//! this app). Off by default; nothing is shared until two machines pair, and grants are one-way.
//! Versions shows what every machine runs and updates them together.

use gpui_kit::AnyElement;
use gpui_kit::component::switch::Switch;
use superviser_backend::peer_tasks::{self, IncomingTask, OutgoingTask, TaskState};
use superviser_backend::peer_updates::{self, UpdateInfo};
use superviser_core::app_update::{AppUpdateStatus, is_newer_version};
use superviser_backend::peers::{
    DiscoveredPeer, PeerGrants, PeerPreference, PeerSettings, PeerView, TaskGrant, identity::display_fingerprint,
    pairing::display_code,
};

use super::kit;
use super::*;
use crate::theme::Palette;

/// What the code field pairs with: a machine seen on the network, or a typed address.
#[derive(Clone, PartialEq, Eq)]
pub(super) enum PairTarget {
    Discovered(String),
    Address,
}

impl SettingsWindow {
    fn save_peer_settings(&mut self, new: PeerSettings, cx: &mut Context<Self>) {
        let app = self.backend.app.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let _ = tx.send(app.set_peer_settings(new).await.map_err(|e| format!("{e:#}")));
        });
        cx.spawn(async move |this, cx| {
            if let Ok(res) = rx.await {
                let _ = this.update(cx, |this, cx| {
                    if let Err(e) = res {
                        this.set_notice(format!("Machines: {e}"), true, cx);
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn open_pairing_code(&mut self, cx: &mut Context<Self>) {
        let grants = PeerGrants {
            models: self.machines_pair_models,
            load_models: false,
            tasks: if self.machines_pair_tasks { TaskGrant::Ask } else { TaskGrant::Off },
            updates: self.machines_pair_updates,
        };
        self.backend.app.peers.open_pairing(grants);
        // Tick the countdown while the code is open.
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(std::time::Duration::from_secs(1)).await;
                let open = this
                    .update(cx, |this, cx| {
                        cx.notify();
                        this.backend.app.peers.pairing_window().is_some()
                    })
                    .unwrap_or(false);
                if !open {
                    break;
                }
            }
        })
        .detach();
        cx.notify();
    }

    fn pair_with_target(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(target) = self.machines_pair_target.clone() else { return };
        let code = self.machines_code_input.read(cx).value().to_string();
        let address = match &target {
            PairTarget::Address => self.machines_address_input.read(cx).value().trim().to_string(),
            PairTarget::Discovered(id) => match self.backend.app.peers.discovered(id).and_then(|d| d.addresses.first().copied()) {
                Some(a) => a.to_string(),
                None => {
                    self.set_notice("That machine has no reachable address right now.", true, cx);
                    return;
                }
            },
        };
        if address.is_empty() {
            self.set_notice("Type the other machine's address (name or IP, optionally :port).", true, cx);
            return;
        }
        self.machines_pairing_busy = true;
        let app = self.backend.app.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = app.peers.pair_with(&app, &address, &code).await.map_err(|e| format!("{e:#}"));
            if res.is_ok() {
                app.peers_changed().await;
            }
            let _ = tx.send(res);
        });
        self.machines_code_input.update(cx, |s, cx| s.set_value("", window, cx));
        cx.spawn(async move |this, cx| {
            if let Ok(res) = rx.await {
                let _ = this.update(cx, |this, cx| {
                    this.machines_pairing_busy = false;
                    match res {
                        Ok(peer) => {
                            this.machines_pair_target = None;
                            this.set_notice(
                                format!(
                                    "Paired with {}. It decides what this machine may use there; choose below what it may do here.",
                                    peer.name
                                ),
                                false,
                                cx,
                            );
                        }
                        Err(e) => this.set_notice(e, true, cx),
                    }
                    cx.notify();
                });
            }
        })
        .detach();
        cx.notify();
    }

    fn set_machine_grants(&mut self, id: &str, grants: PeerGrants, cx: &mut Context<Self>) {
        self.backend.app.peers.set_grants(id, grants);
        let app = self.backend.app.clone();
        self.backend.tokio.spawn(async move { app.peers_changed().await });
        cx.notify();
    }

    pub(super) fn render_machines_tab(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette(cx.theme().mode == ThemeMode::Dark);
        let app = &self.backend.app;
        let settings = app.settings.lock_or_recover().peers.clone();
        let running = app.peers.is_running();
        let fp = app.peers.identity().map(|i| display_fingerprint(&i.fingerprint)).unwrap_or_default();

        let status = if running {
            format!(
                "On · visible as {} on port {} · this machine's ID: {fp}",
                app.peer_display_name(),
                app.peers.port().unwrap_or(settings.port)
            )
        } else if let Some(err) = app.peers.error().filter(|_| settings.enabled) {
            format!("Couldn't start: {err}")
        } else {
            "Off by default. When on, machines on this network see this one's name and version, and paired machines can reach it on the port below.".into()
        };
        let enabled_settings = settings.clone();
        let master = kit::row(
            "Find and pair machines on this network",
            Some(status.into()),
            Switch::new("machines-enabled").checked(settings.enabled).on_click(cx.listener(
                move |this, checked: &bool, _, cx| {
                    let mut s = enabled_settings.clone();
                    s.enabled = *checked;
                    this.save_peer_settings(s, cx);
                },
            )),
            p,
        );
        let name_settings = settings.clone();
        let name_row = kit::row(
            "Name",
            Some(format!("What other machines call this one. Empty uses the host name ({}).", superviser_core::hardware::local_host_name()).into()),
            h_flex()
                .gap_1p5()
                .child(div().w(px(180.0)).child(Input::new(&self.machines_name_input).small()))
                .child(Button::new("machines-name-save").small().ghost().label("Save").on_click(cx.listener(
                    move |this, _, _, cx| {
                        let mut s = name_settings.clone();
                        s.name = this.machines_name_input.read(cx).value().trim().to_string();
                        this.save_peer_settings(s, cx);
                    },
                ))),
            p,
        );
        let port_settings = settings.clone();
        let port_row = kit::row(
            "Port",
            Some("Paired machines connect here over TLS. Allow it in your firewall if asked.".into()),
            h_flex()
                .gap_1p5()
                .child(div().w(px(90.0)).child(Input::new(&self.machines_port_input).small()))
                .child(Button::new("machines-port-save").small().ghost().label("Save").on_click(cx.listener(
                    move |this, _, _, cx| {
                        let text = this.machines_port_input.read(cx).value().trim().to_string();
                        match text.parse::<u16>() {
                            Ok(port) if port >= 1024 => {
                                let mut s = port_settings.clone();
                                s.port = port;
                                this.save_peer_settings(s, cx);
                            }
                            _ => this.set_notice("Use a port from 1024 to 65535.", true, cx),
                        }
                    },
                ))),
            p,
        );

        let mut this_machine = vec![master, name_row, port_row];
        if running {
            this_machine.push(self.render_pairing_code_row(p, cx));
        }

        let mut page = v_flex()
            .w_full()
            .gap_6()
            .child(kit::page_header(
                "Machines",
                "Pair your other computers running Agent Superviser to use their models and send them tasks. Nothing is shared until two machines pair, and each machine decides what the other may do.",
                p,
            ))
            .child(kit::section("This machine", this_machine, p));

        if running {
            page = page.child(kit::section("On this network", self.render_discovered_rows(p, cx), p));
        }
        let views = app.peers.views();
        if running && !views.is_empty() {
            let (trailing, rows) = self.render_versions(&views, p, cx);
            page = page.child(kit::section_with_trailing("Versions", trailing, rows, p));
        }
        let paired_rows: Vec<AnyElement> = if views.is_empty() {
            vec![kit::empty_row("No paired machines yet.", p)]
        } else {
            views.iter().enumerate().map(|(i, v)| self.render_paired_row(i, v, running, p, cx)).collect()
        };
        page = page.child(kit::section("Paired machines", paired_rows, p));
        let incoming = app.peer_tasks.incoming();
        let outgoing = app.peer_tasks.outgoing();
        if !incoming.is_empty() || !outgoing.is_empty() {
            let any_finished =
                incoming.iter().any(|t| t.state.is_final()) || outgoing.iter().any(|t| t.state.is_final());
            let mut rows: Vec<AnyElement> = Vec::new();
            rows.extend(incoming.iter().enumerate().map(|(i, t)| self.render_incoming_row(i, t, p, cx)));
            rows.extend(outgoing.iter().enumerate().map(|(i, t)| self.render_outgoing_row(i, t, p, cx)));
            let clear = Button::new("machines-tasks-clear")
                .xsmall()
                .ghost()
                .label("Clear finished")
                .disabled(!any_finished)
                .on_click(cx.listener(|this, _, _, cx| {
                    this.backend.app.peer_tasks.clear_finished();
                    cx.notify();
                }));
            page = page.child(kit::section_with_trailing("Tasks", clear, rows, p));
        }
        page
    }

    fn task_row(
        &self,
        icon: IconName,
        title: String,
        detail: String,
        state: TaskState,
        actions: gpui_kit::Div,
        p: Palette,
    ) -> AnyElement {
        let color = match state {
            TaskState::Done => p.good,
            TaskState::Failed => p.bad,
            TaskState::AwaitingApproval => p.accent,
            _ => p.muted,
        };
        h_flex()
            .w_full()
            .px_4()
            .py_3()
            .gap_3()
            .items_center()
            .justify_between()
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_2()
                    .items_center()
                    .child(Icon::new(icon).size(px(13.0)).text_color(p.muted))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_0p5()
                            .child(
                                h_flex()
                                    .gap_2()
                                    .items_center()
                                    .child(div().text_sm().text_color(p.text).truncate().child(title))
                                    .child(div().flex_shrink_0().text_xs().text_color(color).child(state.label())),
                            )
                            .child(div().text_xs().text_color(p.muted).truncate().child(detail)),
                    ),
            )
            .child(actions)
            .into_any_element()
    }

    fn render_incoming_row(&self, i: usize, t: &IncomingTask, p: Palette, cx: &mut Context<Self>) -> AnyElement {
        let mut detail = format!("From {} · {}", t.from_name, t.project_name);
        if let Some(m) = &t.model {
            detail.push_str(&format!(" · {m}"));
        }
        if let Some(line) = t.error.as_deref().or(t.summary.as_deref()).or(t.progress.as_deref()).and_then(first_line) {
            detail.push_str(&format!(" · {line}"));
        } else if t.state == TaskState::AwaitingApproval {
            detail.push_str(&format!(" · {}", first_line(&t.prompt).unwrap_or_default()));
        }
        let (from, id) = (t.from_peer.clone(), t.id.clone());
        let mut actions = h_flex().flex_shrink_0().gap_1p5().items_center();
        match t.state {
            TaskState::AwaitingApproval => {
                let (f2, id2) = (from.clone(), id.clone());
                actions = actions
                    .child(Button::new(("machines-in-approve", i)).xsmall().primary().label("Approve").on_click(cx.listener(
                        move |this, _, _, cx| {
                            let app = this.backend.app.clone();
                            let (f, id) = (from.clone(), id.clone());
                            this.backend.tokio.spawn(async move { peer_tasks::approve(&app, &f, &id) });
                            cx.notify();
                        },
                    )))
                    .child(Button::new(("machines-in-decline", i)).xsmall().ghost().label("Decline").on_click(cx.listener(
                        move |this, _, _, cx| {
                            peer_tasks::decline(&this.backend.app, &f2, &id2);
                            cx.notify();
                        },
                    )));
            }
            TaskState::Running => {
                actions = actions.child(Button::new(("machines-in-stop", i)).xsmall().ghost().label("Stop").on_click(cx.listener(
                    move |this, _, _, cx| {
                        peer_tasks::stop_incoming(&this.backend.app, &from, &id);
                        cx.notify();
                    },
                )));
            }
            _ => {}
        }
        self.task_row(IconName::ArrowDown, t.title.clone(), detail, t.state, actions, p)
    }

    fn render_outgoing_row(&self, i: usize, t: &OutgoingTask, p: Palette, cx: &mut Context<Self>) -> AnyElement {
        let mut detail = format!("To {}", t.peer_name);
        if !t.remote_project.is_empty() {
            detail.push_str(&format!(" · {}", t.remote_project));
        }
        if let Some(m) = &t.model {
            detail.push_str(&format!(" · {m}"));
        }
        if t.misses >= 3 && !t.state.is_final() {
            detail.push_str(" · can't reach it right now");
        }
        if let Some(line) = t.error.as_deref().or(t.summary.as_deref()).or(t.progress.as_deref()).and_then(first_line) {
            detail.push_str(&format!(" · {line}"));
        }
        let id = t.id.clone();
        let mut actions = h_flex().flex_shrink_0().gap_1p5().items_center();
        if !t.state.is_final() {
            actions = actions.child(Button::new(("machines-out-cancel", i)).xsmall().ghost().label("Cancel").on_click(cx.listener(
                move |this, _, _, cx| {
                    let app = this.backend.app.clone();
                    let id = id.clone();
                    this.backend.tokio.spawn(async move {
                        let _ = peer_tasks::cancel_outgoing(&app, &id).await;
                    });
                    cx.notify();
                },
            )));
        } else if t.state == TaskState::Done && t.has_patch {
            actions = actions.child(
                Button::new(("machines-out-apply", i))
                    .xsmall()
                    .when(!t.applied, |b| b.primary())
                    .when(t.applied, |b| b.ghost())
                    .label(if t.applied { "Applied" } else { "Apply changes" })
                    .disabled(t.applied)
                    .on_click(cx.listener(move |this, _, _, cx| this.apply_task(id.clone(), cx))),
            );
        } else if t.state == TaskState::Done {
            actions = actions.child(div().text_xs().text_color(p.muted).child("No file changes"));
        }
        self.task_row(IconName::ArrowUp, t.title.clone(), detail, t.state, actions, p)
    }

    fn apply_task(&mut self, id: String, cx: &mut Context<Self>) {
        let app = self.backend.app.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let _ = tx.send(peer_tasks::apply(&app, &id).await.map_err(|e| format!("{e:#}")));
        });
        cx.spawn(async move |this, cx| {
            if let Ok(res) = rx.await {
                let _ = this.update(cx, |this, cx| {
                    match res {
                        Ok(root) => this.set_notice(format!("Applied the changes in {}.", root.display()), false, cx),
                        Err(e) => this.set_notice(e, true, cx),
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn render_pairing_code_row(&self, p: Palette, cx: &mut Context<Self>) -> AnyElement {
        match self.backend.app.peers.pairing_window() {
            Some((code, secs, attempts)) => {
                let shown = display_code(&code);
                kit::row_body(
                    h_flex()
                        .w_full()
                        .gap_4()
                        .flex_wrap()
                        .items_center()
                        .justify_between()
                        .child(
                            v_flex()
                                .gap_1()
                                .child(div().text_sm().font_weight(gpui_kit::FontWeight::MEDIUM).text_color(p.text).child("Pairing code"))
                                .child(
                                    div()
                                        .text_size(px(28.0))
                                        .font_family(crate::design::font::MONO)
                                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                        .text_color(p.text)
                                        .child(shown),
                                )
                                .child(div().text_xs().text_color(p.muted).child(format!(
                                    "Enter it on the other machine. Expires in {}:{:02} · {attempts} {} left.",
                                    secs / 60,
                                    secs % 60,
                                    if attempts == 1 { "try" } else { "tries" }
                                ))),
                        )
                        .child(Button::new("machines-code-cancel").small().ghost().label("Cancel").on_click(cx.listener(
                            |this, _, _, cx| {
                                this.backend.app.peers.close_pairing();
                                cx.notify();
                            },
                        ))),
                )
            }
            None => kit::row(
                "Pair a machine",
                Some("Shows a code to enter on the other machine. Choose first what it may do here; you can change it later.".into()),
                h_flex()
                    .gap_3()
                    .flex_wrap()
                    .items_center()
                    .child(
                        h_flex()
                            .gap_1p5()
                            .items_center()
                            .child(Switch::new("machines-pair-models").checked(self.machines_pair_models).on_click(cx.listener(
                                |this, checked: &bool, _, cx| {
                                    this.machines_pair_models = *checked;
                                    cx.notify();
                                },
                            )))
                            .child(div().text_xs().text_color(p.muted).child("Use my models")),
                    )
                    .child(
                        h_flex()
                            .gap_1p5()
                            .items_center()
                            .child(Switch::new("machines-pair-tasks").checked(self.machines_pair_tasks).on_click(cx.listener(
                                |this, checked: &bool, _, cx| {
                                    this.machines_pair_tasks = *checked;
                                    cx.notify();
                                },
                            )))
                            .child(div().text_xs().text_color(p.muted).child("Send tasks (ask each time)")),
                    )
                    .child(
                        h_flex()
                            .gap_1p5()
                            .items_center()
                            .child(Switch::new("machines-pair-updates").checked(self.machines_pair_updates).on_click(cx.listener(
                                |this, checked: &bool, _, cx| {
                                    this.machines_pair_updates = *checked;
                                    cx.notify();
                                },
                            )))
                            .child(div().text_xs().text_color(p.muted).child("Update this app")),
                    )
                    .child(Button::new("machines-code-open").small().primary().label("Show code").on_click(cx.listener(
                        |this, _, _, cx| this.open_pairing_code(cx),
                    ))),
                p,
            ),
        }
    }

    fn render_code_form(&self, id: &'static str, p: Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let busy = self.machines_pairing_busy;
        h_flex()
            .gap_1p5()
            .items_center()
            .child(div().w(px(130.0)).child(Input::new(&self.machines_code_input).small()))
            .child(
                Button::new((id, 0usize))
                    .small()
                    .primary()
                    .label(if busy { "Pairing…" } else { "Pair" })
                    .disabled(busy)
                    .on_click(cx.listener(|this, _, window, cx| this.pair_with_target(window, cx))),
            )
            .child(Button::new((id, 1usize)).small().ghost().label("Cancel").on_click(cx.listener(|this, _, _, cx| {
                this.machines_pair_target = None;
                cx.notify();
            })))
            .child(div().text_xs().text_color(p.muted).child("Code shown on that machine"))
    }

    fn render_discovered_rows(&self, p: Palette, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let found: Vec<DiscoveredPeer> = self.backend.app.peers.discovered_unpaired();
        let mut rows: Vec<AnyElement> = Vec::new();
        if found.is_empty() {
            rows.push(kit::empty_row(
                "No other machines found yet. Turn on Machines there too, or add one by address below (for example over Tailscale).",
                p,
            ));
        }
        for (i, d) in found.iter().enumerate() {
            let pairing_this = self.machines_pair_target == Some(PairTarget::Discovered(d.id.clone()));
            let id = d.id.clone();
            let addr = d.addresses.first().map(|a| a.to_string()).unwrap_or_else(|| "no address".into());
            let control: AnyElement = if pairing_this {
                self.render_code_form("machines-disc-pair", p, cx).into_any_element()
            } else {
                Button::new(("machines-disc-open", i))
                    .small()
                    .ghost()
                    .label("Pair…")
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.machines_pair_target = Some(PairTarget::Discovered(id.clone()));
                        this.machines_code_input.update(cx, |s, cx| s.focus(window, cx));
                        cx.notify();
                    }))
                    .into_any_element()
            };
            let desc = format!(
                "{addr} · version {}{}",
                if d.version.is_empty() { "?" } else { &d.version },
                if d.pairable { " · pairing code open" } else { "" }
            );
            rows.push(kit::row(d.name.clone(), Some(desc.into()), control, p));
        }
        let pairing_address = self.machines_pair_target == Some(PairTarget::Address);
        let add_control: AnyElement = if pairing_address {
            self.render_code_form("machines-addr-pair", p, cx).into_any_element()
        } else {
            Button::new("machines-addr-open")
                .small()
                .ghost()
                .label("Pair…")
                .on_click(cx.listener(|this, _, window, cx| {
                    this.machines_pair_target = Some(PairTarget::Address);
                    this.machines_code_input.update(cx, |s, cx| s.focus(window, cx));
                    cx.notify();
                }))
                .into_any_element()
        };
        rows.push(kit::row(
            "Add by address",
            Some("A host name or IP, with :port if it isn't 47821. Works across networks you trust, like Tailscale.".into()),
            h_flex()
                .gap_1p5()
                .flex_wrap()
                .items_center()
                .child(div().w(px(200.0)).child(Input::new(&self.machines_address_input).small()))
                .child(add_control),
            p,
        ));
        rows
    }

    fn render_paired_row(&self, i: usize, v: &PeerView, running: bool, p: Palette, cx: &mut Context<Self>) -> AnyElement {
        let peer = &v.peer;
        let live = &v.live;
        let online = running && live.online;
        let status = if !running {
            "Machines is off".to_string()
        } else if let Some(info) = live.info.as_ref().filter(|_| live.online) {
            let shared = info.models.len();
            let mut parts = vec![format!("Online at {}", live.address.clone().unwrap_or_default())];
            parts.push(if info.grants.models {
                format!("shares {shared} {} with you", if shared == 1 { "model" } else { "models" })
            } else {
                "doesn't share its models with you".into()
            });
            if info.grants.tasks != TaskGrant::Off {
                parts.push("accepts tasks".into());
            }
            parts.push(format!("v{}", info.version));
            parts.join(" · ")
        } else if let Some(err) = &live.error {
            format!("Offline: {err}")
        } else {
            "Checking…".into()
        };
        let id = peer.id.clone();
        let confirming = self.confirm_forget_machine.as_deref() == Some(peer.id.as_str());
        let grants = peer.grants.clone();

        let (g1, id1) = (grants.clone(), id.clone());
        let (g2, id2) = (grants.clone(), id.clone());
        let (g3, id3) = (grants.clone(), id.clone());
        let (g4, id4) = (grants.clone(), id.clone());
        let id_pref = id.clone();
        let takes_tasks = live.info.as_ref().is_some_and(|i| i.grants.tasks != TaskGrant::Off);
        let id_forget = id.clone();
        let id_confirm = id.clone();
        let id_check = id.clone();

        let grants_row = h_flex()
            .id(("machines-grants", i))
            .gap_4()
            .flex_wrap()
            .items_center()
            .child(
                h_flex()
                    .gap_1p5()
                    .items_center()
                    .child(Switch::new(("machines-g-models", i)).checked(grants.models).on_click(cx.listener(
                        move |this, checked: &bool, _, cx| {
                            let mut g = g1.clone();
                            g.models = *checked;
                            if !*checked {
                                g.load_models = false;
                            }
                            this.set_machine_grants(&id1, g, cx);
                        },
                    )))
                    .child(div().text_xs().text_color(p.muted).child("Use my loaded models")),
            )
            .when(grants.models, |r| {
                r.child(
                    h_flex()
                        .gap_1p5()
                        .items_center()
                        .child(Switch::new(("machines-g-load", i)).checked(grants.load_models).on_click(cx.listener(
                            move |this, checked: &bool, _, cx| {
                                let mut g = g2.clone();
                                g.load_models = *checked;
                                this.set_machine_grants(&id2, g, cx);
                            },
                        )))
                        .child(div().text_xs().text_color(p.muted).child("Load models here when asked")),
                )
            })
            .child(
                h_flex()
                    .gap_1p5()
                    .items_center()
                    .child(div().text_xs().text_color(p.muted).child("Tasks"))
                    .child(kit::segmented(
                        "machines-g-tasks",
                        [TaskGrant::Off, TaskGrant::Ask, TaskGrant::Auto].map(|t| (t, t.label().into(), None)),
                        grants.tasks,
                        {
                            let view = cx.entity().downgrade();
                            move |t, _, cx| {
                                let mut g = g3.clone();
                                g.tasks = t;
                                let id3 = id3.clone();
                                let _ = view.update(cx, |this, cx| this.set_machine_grants(&id3, g, cx));
                            }
                        },
                        p,
                    )),
            )
            .child(
                h_flex()
                    .gap_1p5()
                    .items_center()
                    .child(Switch::new(("machines-g-updates", i)).checked(grants.updates).on_click(cx.listener(
                        move |this, checked: &bool, _, cx| {
                            let mut g = g4.clone();
                            g.updates = *checked;
                            this.set_machine_grants(&id4, g, cx);
                        },
                    )))
                    .child(div().text_xs().text_color(p.muted).child("Update this app when asked")),
            );

        let controls = h_flex()
            .gap_1p5()
            .items_center()
            .when(!confirming, |r| {
                r.when(running, |r| {
                    r.child(Button::new(("machines-check", i)).xsmall().ghost().icon(IconName::RefreshCw).tooltip("Check now").on_click(
                        cx.listener(move |this, _, _, cx| {
                            let app = this.backend.app.clone();
                            let id = id_check.clone();
                            this.backend.tokio.spawn(async move {
                                app.peers.check(&id).await;
                                app.peers_changed().await;
                            });
                            cx.notify();
                        }),
                    ))
                })
                .child(Button::new(("machines-forget", i)).xsmall().ghost().icon(IconName::Trash).tooltip("Unpair").on_click(
                    cx.listener(move |this, _, _, cx| {
                        this.confirm_forget_machine = Some(id_forget.clone());
                        cx.notify();
                    }),
                ))
            })
            .when(confirming, |r| {
                r.child(Button::new(("machines-forget-yes", i)).xsmall().danger().label("Unpair").on_click(cx.listener(
                    move |this, _, _, cx| {
                        this.confirm_forget_machine = None;
                        this.backend.app.peers.forget(&id_confirm);
                        let app = this.backend.app.clone();
                        this.backend.tokio.spawn(async move { app.peers_changed().await });
                        cx.notify();
                    },
                )))
                .child(Button::new(("machines-forget-no", i)).xsmall().ghost().label("Cancel").on_click(cx.listener(
                    |this, _, _, cx| {
                        this.confirm_forget_machine = None;
                        cx.notify();
                    },
                )))
            });

        v_flex()
            .w_full()
            .px_4()
            .py_3()
            .gap_2()
            .child(
                h_flex()
                    .w_full()
                    .gap_3()
                    .items_center()
                    .justify_between()
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_0p5()
                            .child(
                                h_flex()
                                    .gap_2()
                                    .items_center()
                                    .child(div().size(px(7.0)).flex_shrink_0().rounded_full().bg(if online {
                                        p.good
                                    } else {
                                        p.muted.opacity(0.45)
                                    }))
                                    .child(Icon::new(IconName::Monitor).size(px(13.0)).text_color(p.muted))
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_weight(gpui_kit::FontWeight::MEDIUM)
                                            .text_color(p.text)
                                            .child(peer.name.clone()),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_family(crate::design::font::MONO)
                                            .text_color(p.muted)
                                            .child(display_fingerprint(&peer.fingerprint)),
                                    ),
                            )
                            .child(div().text_xs().text_color(p.muted).truncate().child(status)),
                    )
                    .child(controls),
            )
            .child(div().text_xs().text_color(p.muted).child("May do here:"))
            .child(grants_row)
            .when(takes_tasks, |col| {
                col.child(
                    h_flex()
                        .gap_1p5()
                        .items_center()
                        .child(div().text_xs().text_color(p.muted).child("Send tasks there when no machine is named"))
                        .child(kit::segmented(
                            "machines-preference",
                            PeerPreference::ALL.map(|v| (v, v.label().into(), None)),
                            peer.preference,
                            {
                                let view = cx.entity().downgrade();
                                move |v, _, cx| {
                                    let id = id_pref.clone();
                                    let _ = view.update(cx, |this, cx| {
                                        this.backend.app.peers.set_preference(&id, v);
                                        cx.notify();
                                    });
                                }
                            },
                            p,
                        )),
                )
            })
            .into_any_element()
    }

    /// Versions: what this machine and each paired machine run, and updating them together so
    /// none gets ahead.
    fn render_versions(&self, views: &[PeerView], p: Palette, cx: &mut Context<Self>) -> (AnyElement, Vec<AnyElement>) {
        let app = &self.backend.app;
        let current = env!("CARGO_PKG_VERSION");
        let target = peer_updates::target_version(app);
        let local = app.update_info();
        let mut rows: Vec<AnyElement> = Vec::new();

        let mut versions: Vec<&str> = vec![current];
        for v in views {
            if let Some(info) = v.live.info.as_ref().filter(|_| v.live.online)
                && !versions.contains(&info.version.as_str())
            {
                versions.push(&info.version);
            }
        }
        if versions.len() > 1 {
            rows.push(kit::row_body(
                div().text_xs().text_color(p.warn).child(format!(
                    "These machines run different versions ({}), so something may work on one and not another. Update all to v{target} to line them up.",
                    versions.iter().map(|v| format!("v{v}")).collect::<Vec<_>>().join(", ")
                )),
            ));
        }

        // This machine.
        let local_behind = is_newer_version(&target, current);
        let local_busy = local.downloading.is_some() || local.ready.as_deref() == Some(target.as_str());
        let mut local_control = h_flex().gap_1p5().items_center();
        if local.restart_when_idle {
            local_control = local_control
                .child(Button::new("machines-ver-restart").xsmall().primary().label("Restart now").on_click(cx.listener(
                    |this, _, _, cx| {
                        if let AppUpdateStatus::ReadyToInstall(staged) = this.backend.app.app_update_status() {
                            this.apply_staged_app_update(staged, cx);
                        }
                    },
                )))
                .child(Button::new("machines-ver-norestart").xsmall().ghost().label("Don't restart").on_click(cx.listener(
                    |this, _, _, cx| {
                        this.backend.app.cancel_restart_when_idle();
                        cx.notify();
                    },
                )));
        } else if local_behind && !local_busy {
            let t = target.clone();
            local_control = local_control.child(Button::new("machines-ver-update-self").xsmall().ghost().label("Update").on_click(
                cx.listener(move |this, _, _, cx| this.update_machines(None, t.clone(), cx)),
            ));
        }
        rows.push(kit::row(
            format!("This machine · v{current}"),
            Some(version_status(current, Some(&local), &target, true).into()),
            local_control,
            p,
        ));

        // Paired machines.
        let mut any_behind = local_behind && !local_busy;
        for (i, v) in views.iter().enumerate() {
            let Some(info) = v.live.info.as_ref().filter(|_| v.live.online) else {
                rows.push(kit::row(v.peer.name.clone(), Some("Offline".into()), div(), p));
                continue;
            };
            let upd = info.update.as_ref();
            let behind = is_newer_version(&target, &info.version);
            let busy = upd.is_some_and(|u| u.downloading.is_some() || u.ready.as_deref() == Some(target.as_str()));
            let control: AnyElement = if !behind || busy {
                div().into_any_element()
            } else if !info.grants.updates {
                div().text_xs().text_color(p.muted).child("Update it there").into_any_element()
            } else {
                any_behind = true;
                let (id, t) = (v.peer.id.clone(), target.clone());
                Button::new(("machines-ver-update", i))
                    .xsmall()
                    .ghost()
                    .label("Update")
                    .on_click(cx.listener(move |this, _, _, cx| this.update_machines(Some(id.clone()), t.clone(), cx)))
                    .into_any_element()
            };
            let mut status = version_status(&info.version, upd, &target, false);
            if behind && !busy && !info.grants.updates {
                status.push_str(" · doesn't take updates from this machine (turn on \"Update this app when asked\" for it there)");
            } else if behind && upd.is_none() {
                status.push_str(" · too old to update from here");
            }
            rows.push(kit::row(format!("{} · v{}", v.peer.name, info.version), Some(status.into()), control, p));
        }

        let busy = self.machines_updating;
        let t = target.clone();
        let trailing = Button::new("machines-ver-update-all")
            .xsmall()
            .ghost()
            .label(if busy { "Updating…".to_string() } else { format!("Update all to v{target}") })
            .disabled(busy || !any_behind)
            .on_click(cx.listener(move |this, _, _, cx| this.update_all_machines(t.clone(), cx)))
            .into_any_element();
        (trailing, rows)
    }

    /// Updates one machine (`None`: this one) to `version`.
    fn update_machines(&mut self, peer: Option<String>, version: String, cx: &mut Context<Self>) {
        let app = self.backend.app.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.backend.tokio.spawn(async move {
            let res = match peer {
                Some(id) => peer_updates::request_peer_update(&app, &id, &version).await,
                None => app.update_to(&version).await,
            };
            let _ = tx.send(res.map_err(|e| format!("{e:#}")));
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Err(e)) = rx.await {
                let _ = this.update(cx, |this, cx| this.set_notice(e, true, cx));
            }
        })
        .detach();
        cx.notify();
    }

    fn update_all_machines(&mut self, version: String, cx: &mut Context<Self>) {
        self.machines_updating = true;
        let app = self.backend.app.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let v = version.clone();
        self.backend.tokio.spawn(async move {
            let _ = tx.send(peer_updates::update_all(&app, &v).await);
        });
        cx.spawn(async move |this, cx| {
            let problems = rx.await.unwrap_or_default();
            let _ = this.update(cx, |this, cx| {
                this.machines_updating = false;
                if problems.is_empty() {
                    this.set_notice(
                        format!("Updating to v{version}. Each machine downloads it now and restarts once nothing is running there."),
                        false,
                        cx,
                    );
                } else {
                    this.set_notice(problems.join("\n"), true, cx);
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }
}

fn first_line(text: &str) -> Option<String> {
    text.lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .map(|l| l.chars().take(140).collect())
}

/// One machine's line under Versions: where its update is, or whether it is behind `target`.
fn version_status(version: &str, upd: Option<&UpdateInfo>, target: &str, this_machine: bool) -> String {
    if let Some(u) = upd {
        if let Some(v) = &u.ready {
            return if u.restart_when_idle {
                format!("v{v} downloaded · restarts once nothing is running")
            } else if !u.can_restart && this_machine {
                format!("v{v} downloaded · install it from Settings → About")
            } else if !u.can_restart {
                format!("v{v} downloaded · install it on that machine")
            } else {
                format!("v{v} downloaded · restart to update")
            };
        }
        if let Some(v) = &u.downloading {
            return format!("Downloading v{v}…");
        }
        if let Some(e) = &u.error {
            return format!("Update failed: {}", first_line(e).unwrap_or_default());
        }
    }
    if is_newer_version(target, version) {
        format!("v{target} is available")
    } else {
        "Up to date".into()
    }
}
