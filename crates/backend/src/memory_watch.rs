//! Low-memory alert: when macOS reports memory pressure, list what Agent Superviser itself
//! is using memory on (model servers, the safety judge, agent harnesses, helper processes and
//! the app), largest first, so the user can unload or stop the biggest ones.
//!
//! The UI calls [`App::refresh_memory_watch`] every few seconds; reading the pressure level is a
//! single system call, and processes are only measured while pressure is raised. Dismissing the
//! alert keeps it hidden until pressure has been back to normal for a while and rises again.
//!
//! For trying the alert out, `SUPERVISER_FAKE_MEMORY_PRESSURE=2` (warning) or `=4` (critical)
//! overrides the level the kernel reports.

use std::collections::{BTreeMap, HashSet};
use std::sync::Mutex;

use superviser_core::memory_pressure::{self, PressureLevel, format_memory};

use crate::acp::EngineProcess;
use crate::state::App;

/// Polls of normal pressure, in a row, before a dismissed alert may show again. With the UI's
/// 5 s poll this is 15 s, so pressure flickering around the threshold doesn't re-show it.
const NORMAL_POLLS_TO_REARM: u32 = 3;
/// Helpers and the like smaller than this are left out of the list (they still count in the total).
const MIN_LISTED_BYTES: u64 = 48 * 1024 * 1024;

/// What freeing an item's memory takes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MemoryAction {
    /// Unload a loaded (or loading) model.
    Unload { model_id: String },
    /// Stop an agent harness process, ending any turn it is running.
    StopEngine { engine_id: u64 },
}

/// One thing Agent Superviser runs, and the memory it takes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryConsumer {
    pub label: String,
    /// What kind of thing it is, shown after the name ("Model", "Agent · working").
    pub detail: Option<String>,
    pub bytes: u64,
    pub action: Option<MemoryAction>,
}

/// What Agent Superviser uses memory on while pressure is raised.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemorySnapshot {
    pub level: PressureLevel,
    /// Largest first; small items are left out.
    pub items: Vec<MemoryConsumer>,
    /// Everything measured, listed or not.
    pub total: u64,
}

impl MemorySnapshot {
    /// One calm sentence for the top of the alert.
    pub fn headline(&self) -> String {
        let low = match self.level {
            PressureLevel::Critical => "very low",
            _ => "low",
        };
        if self.total > 0 {
            format!(
                "Your Mac is {low} on memory. Superviser is using {}.",
                format_memory(self.total)
            )
        } else {
            format!("Your Mac is {low} on memory.")
        }
    }

    /// What decides whether the UI needs to redraw: what it shows, at the precision it shows it.
    fn signature(&self) -> (PressureLevel, String, Vec<(String, String, bool)>) {
        (
            self.level,
            format_memory(self.total),
            self.items
                .iter()
                .map(|i| (i.label.clone(), format_memory(i.bytes), i.action.is_some()))
                .collect(),
        )
    }
}

/// Whether the alert shows, given pressure readings and the user dismissing it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AlertGate {
    dismissed: bool,
    normal_streak: u32,
}

impl AlertGate {
    /// Takes a new pressure reading; returns whether the alert should show.
    pub fn observe(&mut self, level: PressureLevel) -> bool {
        if level.is_elevated() {
            self.normal_streak = 0;
            !self.dismissed
        } else {
            self.normal_streak = self.normal_streak.saturating_add(1);
            if self.normal_streak >= NORMAL_POLLS_TO_REARM {
                self.dismissed = false;
            }
            false
        }
    }

    /// Hides the alert until pressure returns to normal and rises again.
    pub fn dismiss(&mut self) {
        self.dismissed = true;
    }

    pub fn is_dismissed(&self) -> bool {
        self.dismissed
    }
}

/// Sorts largest first (ties by name) and leaves out small items nothing can be done about.
pub fn rank_consumers(mut items: Vec<MemoryConsumer>) -> Vec<MemoryConsumer> {
    items.retain(|i| i.bytes >= MIN_LISTED_BYTES || (i.action.is_some() && i.bytes > 0));
    items.sort_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.label.cmp(&b.label)));
    items
}

#[derive(Default)]
struct WatchInner {
    gate: AlertGate,
    /// Set while pressure is raised, dismissed or not.
    snapshot: Option<MemorySnapshot>,
    visible: bool,
    revision: u64,
}

/// Shared low-memory alert state (see the module docs).
#[derive(Default)]
pub struct MemoryWatch {
    inner: Mutex<WatchInner>,
}

impl MemoryWatch {
    fn lock(&self) -> std::sync::MutexGuard<'_, WatchInner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The alert to show, unless pressure is normal or the user dismissed it.
    pub fn alert(&self) -> Option<MemorySnapshot> {
        let inner = self.lock();
        inner.visible.then(|| inner.snapshot.clone()).flatten()
    }

    /// What Superviser uses while pressure is raised, even if the alert was dismissed (the tray
    /// menu still lists it).
    pub fn pressure_snapshot(&self) -> Option<MemorySnapshot> {
        self.lock().snapshot.clone()
    }

    /// Bumped whenever what the alert or tray would show changes.
    pub fn revision(&self) -> u64 {
        self.lock().revision
    }

    /// Hides the alert until pressure returns to normal and rises again.
    pub fn dismiss(&self) {
        let mut inner = self.lock();
        inner.gate.dismiss();
        if inner.visible {
            inner.visible = false;
            inner.revision = inner.revision.wrapping_add(1);
        }
    }

    /// Drops an item right away after the user unloads or stops it, so the list doesn't show
    /// it until the next poll.
    pub fn forget(&self, action: &MemoryAction) {
        let mut inner = self.lock();
        let mut changed = false;
        if let Some(snap) = inner.snapshot.as_mut() {
            let before = snap.items.len();
            if let Some(ix) = snap.items.iter().position(|i| i.action.as_ref() == Some(action)) {
                let removed = snap.items.remove(ix);
                snap.total = snap.total.saturating_sub(removed.bytes);
            }
            changed = snap.items.len() != before;
        }
        if changed {
            inner.revision = inner.revision.wrapping_add(1);
        }
    }

    /// Applies a reading; returns whether anything shown changed.
    fn apply(&self, level: PressureLevel, snapshot: Option<MemorySnapshot>) -> bool {
        let mut inner = self.lock();
        let visible = inner.gate.observe(level) && snapshot.is_some();
        let changed = visible != inner.visible
            || inner.snapshot.as_ref().map(MemorySnapshot::signature)
                != snapshot.as_ref().map(MemorySnapshot::signature);
        inner.visible = visible;
        inner.snapshot = snapshot;
        if changed {
            inner.revision = inner.revision.wrapping_add(1);
        }
        changed
    }
}

/// The pressure level, or the `SUPERVISER_FAKE_MEMORY_PRESSURE` override.
fn current_level() -> PressureLevel {
    if let Some(raw) = std::env::var("SUPERVISER_FAKE_MEMORY_PRESSURE")
        .ok()
        .and_then(|v| v.trim().parse::<u32>().ok())
    {
        return PressureLevel::from_raw(raw);
    }
    memory_pressure::pressure_level().unwrap_or_default()
}

impl App {
    /// Reads the pressure level and, while it is raised, measures what this app uses. Returns
    /// whether the alert (or the tray's copy of it) needs redrawing.
    pub async fn refresh_memory_watch(&self) -> bool {
        let level = current_level();
        let snapshot = if level.is_elevated() {
            let items = self.memory_consumers().await;
            let total = items.iter().map(|i| i.bytes).sum::<u64>();
            Some(MemorySnapshot {
                level,
                items: rank_consumers(items),
                total,
            })
        } else {
            None
        };
        self.memory_watch.apply(level, snapshot)
    }

    /// Everything this app runs that takes memory, measured now (unranked, including small items).
    pub async fn memory_consumers(&self) -> Vec<MemoryConsumer> {
        let servers = self.tracked_server_processes().await;
        let engines: Vec<(EngineProcess, String)> = self
            .engines
            .processes()
            .into_iter()
            .map(|e| {
                let project = self
                    .project(&e.project)
                    .map(|p| p.name)
                    .unwrap_or_else(|| e.project.clone());
                (e, project)
            })
            .collect();
        tokio::task::spawn_blocking(move || measure(servers, engines))
            .await
            .unwrap_or_default()
    }

    /// Unloads or stops an item from the alert.
    pub async fn free_memory(&self, action: MemoryAction) {
        self.memory_watch.forget(&action);
        match action {
            MemoryAction::Unload { model_id } => {
                self.unload_model(Some(&model_id)).await;
            }
            MemoryAction::StopEngine { engine_id } => {
                self.engines.stop_engine(engine_id);
            }
        }
    }
}

/// Measures each tracked process with its children, then this app's other helpers, then the
/// app itself, counting every process once.
fn measure(
    servers: Vec<(Option<String>, String, u32)>,
    engines: Vec<(EngineProcess, String)>,
) -> Vec<MemoryConsumer> {
    let me = std::process::id();
    let mut seen = HashSet::from([me]);
    let mut items = Vec::new();

    for (model_id, name, pid) in servers {
        let Some(bytes) = memory_pressure::tree_footprint(pid, &mut seen) else {
            continue;
        };
        items.push(MemoryConsumer {
            label: name,
            detail: Some(if model_id.is_some() { "Model" } else { "Safety check" }.into()),
            bytes,
            action: model_id.map(|model_id| MemoryAction::Unload { model_id }),
        });
    }

    for (engine, project) in engines {
        let Some(bytes) = memory_pressure::tree_footprint(engine.pid, &mut seen) else {
            continue;
        };
        items.push(MemoryConsumer {
            label: format!("{} in {project}", engine.backend.label()),
            detail: Some(if engine.busy { "Agent · working" } else { "Agent" }.into()),
            bytes,
            action: Some(MemoryAction::StopEngine {
                engine_id: engine.engine_id,
            }),
        });
    }

    // Everything else this app started (offline docs server, speech, terminals, tool runs),
    // grouped by program name.
    let mut helpers: BTreeMap<String, u64> = BTreeMap::new();
    for child in memory_pressure::child_pids(me) {
        let name = memory_pressure::process_name(child);
        if let Some(bytes) = memory_pressure::tree_footprint(child, &mut seen) {
            let entry = helpers
                .entry(name.unwrap_or_else(|| "Helper process".into()))
                .or_default();
            *entry = entry.saturating_add(bytes);
        }
    }
    items.extend(helpers.into_iter().map(|(label, bytes)| MemoryConsumer {
        label,
        detail: Some("Helper".into()),
        bytes,
        action: None,
    }));

    if let Some(bytes) = memory_pressure::physical_footprint(me) {
        items.push(MemoryConsumer {
            label: "Agent Superviser".into(),
            detail: Some("This app".into()),
            bytes,
            action: None,
        });
    }
    items
}

#[cfg(test)]
mod tests {
    use super::*;

    const MB: u64 = 1024 * 1024;
    const GB: u64 = 1024 * MB;

    fn item(label: &str, bytes: u64, action: Option<MemoryAction>) -> MemoryConsumer {
        MemoryConsumer {
            label: label.into(),
            detail: None,
            bytes,
            action,
        }
    }

    #[test]
    fn ranks_largest_first_and_drops_small_helpers() {
        let unload = |id: &str| {
            Some(MemoryAction::Unload {
                model_id: id.into(),
            })
        };
        let ranked = rank_consumers(vec![
            item("tiny helper", 4 * MB, None),
            item("small model", 20 * MB, unload("small")),
            item("app", 900 * MB, None),
            item("big model", 18 * GB, unload("big")),
            item("b same", GB, None),
            item("a same", GB, None),
        ]);
        let labels: Vec<&str> = ranked.iter().map(|i| i.label.as_str()).collect();
        assert_eq!(
            labels,
            ["big model", "a same", "b same", "app", "small model"],
            "small items with an action stay; small helpers go"
        );
    }

    #[test]
    fn dismissal_holds_until_pressure_settles_then_rises_again() {
        let mut gate = AlertGate::default();
        assert!(!gate.observe(PressureLevel::Normal));
        assert!(gate.observe(PressureLevel::Warning));
        gate.dismiss();
        assert!(!gate.observe(PressureLevel::Warning));
        assert!(!gate.observe(PressureLevel::Critical), "escalating keeps it dismissed");
        // A brief dip to normal doesn't re-arm it.
        assert!(!gate.observe(PressureLevel::Normal));
        assert!(!gate.observe(PressureLevel::Warning));
        // Settled normal re-arms it; the next rise shows it again.
        for _ in 0..NORMAL_POLLS_TO_REARM {
            assert!(!gate.observe(PressureLevel::Normal));
        }
        assert!(!gate.is_dismissed());
        assert!(gate.observe(PressureLevel::Warning));
    }

    fn snapshot(level: PressureLevel, items: Vec<MemoryConsumer>) -> MemorySnapshot {
        let total = items.iter().map(|i| i.bytes).sum();
        MemorySnapshot { level, items, total }
    }

    #[test]
    fn watch_reports_changes_only_when_what_it_shows_changes() {
        let watch = MemoryWatch::default();
        assert!(!watch.apply(PressureLevel::Normal, None));
        assert!(watch.alert().is_none());

        let a = snapshot(PressureLevel::Warning, vec![item("model", 8 * GB, None)]);
        assert!(watch.apply(PressureLevel::Warning, Some(a.clone())));
        assert_eq!(watch.alert(), Some(a.clone()));

        // A few KB of drift doesn't change the shown "8.0 GB".
        let drift = snapshot(PressureLevel::Warning, vec![item("model", 8 * GB + 4096, None)]);
        assert!(!watch.apply(PressureLevel::Warning, Some(drift)));

        let rev = watch.revision();
        watch.dismiss();
        assert!(watch.revision() != rev);
        assert!(watch.alert().is_none());
        assert!(watch.pressure_snapshot().is_some(), "tray still sees it");
        assert!(!watch.apply(PressureLevel::Warning, Some(a.clone())));

        assert!(watch.apply(PressureLevel::Normal, None));
        assert!(watch.pressure_snapshot().is_none());
    }

    #[test]
    fn forgetting_an_unloaded_model_updates_the_total() {
        let watch = MemoryWatch::default();
        let action = MemoryAction::Unload {
            model_id: "m".into(),
        };
        watch.apply(
            PressureLevel::Critical,
            Some(snapshot(
                PressureLevel::Critical,
                vec![item("model", 10 * GB, Some(action.clone())), item("app", GB, None)],
            )),
        );
        watch.forget(&action);
        let alert = watch.alert().unwrap();
        assert_eq!(alert.items.len(), 1);
        assert_eq!(alert.total, GB);
        assert_eq!(
            alert.headline(),
            "Your Mac is very low on memory. Superviser is using 1.0 GB."
        );
    }
}
