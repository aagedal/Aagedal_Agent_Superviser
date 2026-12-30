//! One-key reasoning effort stepping (⌃⇧, lower / ⌃⇧. raise) without opening the popover.

use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum EffortStep {
    /// Moved to this level.
    Changed(ReasoningLevel),
    /// Already at the lowest or highest level the model offers.
    AtLimit(ReasoningLevel),
}

fn rank(level: ReasoningLevel) -> usize {
    ReasoningLevel::CONCRETE_ORDER
        .iter()
        .position(|&l| l == level)
        // `Default` never reaches here (callers pass the effective level), but treat it as High.
        .unwrap_or(3)
}

/// Picks the next concrete level below (`delta < 0`) or above (`delta > 0`) the current one.
///
/// `saved` is the stored choice (`Default` = Auto); `effective` is what Auto resolves to, so
/// stepping from Auto starts at the level the model actually uses. Returns `None` when the
/// model offers no levels.
pub(super) fn step_effort(
    levels: &[ReasoningLevel],
    saved: ReasoningLevel,
    effective: ReasoningLevel,
    delta: isize,
) -> Option<EffortStep> {
    let concrete: Vec<ReasoningLevel> = levels
        .iter()
        .copied()
        .filter(|&l| l != ReasoningLevel::Default)
        .collect();
    if concrete.is_empty() {
        return None;
    }
    let current = if saved == ReasoningLevel::Default {
        effective
    } else {
        saved
    };
    let cur = rank(current);
    let next = if delta > 0 {
        concrete.iter().copied().filter(|&l| rank(l) > cur).min_by_key(|&l| rank(l))
    } else {
        concrete.iter().copied().filter(|&l| rank(l) < cur).max_by_key(|&l| rank(l))
    };
    Some(match next {
        Some(level) => EffortStep::Changed(level),
        None => EffortStep::AtLimit(current),
    })
}

impl ChatWindow {
    /// Lowers (`delta < 0`) or raises (`delta > 0`) the current model's reasoning effort by one
    /// level and confirms it with a toast.
    pub(super) fn step_reasoning_effort(&mut self, delta: isize, cx: &mut Context<Self>) {
        let (levels, saved, effective, cloud_target) = if let Some(provider) = self.engine.subscription() {
            match self.resolved_cloud_model(provider) {
                Some(res) if !res.supported_reasoning.is_empty() => {
                    let saved = self.backend.app.subscription_reasoning(provider, &res.family_id);
                    (
                        res.supported_reasoning.clone(),
                        saved,
                        res.effective_reasoning,
                        Some((provider, res.family_id.clone())),
                    )
                }
                _ => {
                    self.show_toast("This model has no reasoning levels to change.".into(), None, cx);
                    return;
                }
            }
        } else if let Some(mid) = self.selected_model.clone() {
            // Same levels and Auto fallback as the reasoning popover for local models.
            (
                ReasoningLevel::CONCRETE_ORDER.to_vec(),
                self.backend.app.model_reasoning(&mid),
                ReasoningLevel::High,
                None,
            )
        } else {
            self.show_toast("Pick a model first to change reasoning.".into(), None, cx);
            return;
        };
        match step_effort(&levels, saved, effective, delta) {
            Some(EffortStep::Changed(level)) => {
                if let Some((provider, family_id)) = cloud_target {
                    self.set_cloud_reasoning_level(provider, family_id, level, cx);
                } else {
                    self.set_reasoning_level(level, cx);
                }
                self.show_toast(format!("Reasoning: {}", level.label()), None, cx);
            }
            Some(EffortStep::AtLimit(level)) => {
                let edge = if delta > 0 { "highest" } else { "lowest" };
                self.show_toast(
                    format!("Reasoning is already at its {edge} level ({}).", level.label()),
                    None,
                    cx,
                );
            }
            None => {
                self.show_toast("This model has no reasoning levels to change.".into(), None, cx);
            }
        }
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ReasoningLevel::*;

    const LOCAL: &[ReasoningLevel] = ReasoningLevel::CONCRETE_ORDER;

    #[test]
    fn steps_one_level_from_saved_choice() {
        assert_eq!(step_effort(LOCAL, Medium, High, 1), Some(EffortStep::Changed(High)));
        assert_eq!(step_effort(LOCAL, Medium, High, -1), Some(EffortStep::Changed(Low)));
        assert_eq!(step_effort(LOCAL, Low, High, -1), Some(EffortStep::Changed(Off)));
    }

    #[test]
    fn auto_starts_from_effective_level() {
        assert_eq!(step_effort(LOCAL, Default, High, -1), Some(EffortStep::Changed(Medium)));
        assert_eq!(step_effort(LOCAL, Default, High, 1), Some(EffortStep::Changed(Max)));
    }

    #[test]
    fn stops_at_the_ends() {
        assert_eq!(step_effort(LOCAL, Max, High, 1), Some(EffortStep::AtLimit(Max)));
        assert_eq!(step_effort(LOCAL, Off, High, -1), Some(EffortStep::AtLimit(Off)));
    }

    #[test]
    fn skips_levels_the_model_lacks() {
        let cloud = [Low, High];
        assert_eq!(step_effort(&cloud, Low, High, 1), Some(EffortStep::Changed(High)));
        assert_eq!(step_effort(&cloud, High, High, -1), Some(EffortStep::Changed(Low)));
        // Effective level outside the offered set still moves to the nearest one in that direction.
        assert_eq!(step_effort(&cloud, Default, Medium, 1), Some(EffortStep::Changed(High)));
        assert_eq!(step_effort(&cloud, Default, Medium, -1), Some(EffortStep::Changed(Low)));
    }

    #[test]
    fn no_levels_means_no_step() {
        assert_eq!(step_effort(&[], Default, High, 1), None);
        assert_eq!(step_effort(&[Default], Default, High, -1), None);
    }
}
