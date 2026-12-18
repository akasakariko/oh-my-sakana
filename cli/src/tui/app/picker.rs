//! The `/model` picker: a two-step selector (model, then reasoning effort)
//! shown in the bottom modal. The modal owns the frame and the keys; this
//! type owns the steps, the selections, and the list rows.

use std::borrow::Cow;

use ratatui::text::{Line, Span};
use sakanacode_core::{model_catalog, providers};

use super::super::ui;

/// Fallback models when discovery hasn't answered.
const FALLBACK_MODELS: &[&str] = &["fugu", "fugu-ultra"];

/// Which list the arrows currently drive.
enum Step {
    Model,
    Effort,
}

/// One-line explanation shown beside each effort row.
fn effort_desc(effort: Option<&str>) -> &'static str {
    match effort {
        None => "",
        Some("high") => "thorough reasoning",
        Some("xhigh") => "deeper reasoning",
        Some(_) => "",
    }
}

/// The label an effort renders as (`None` is a model that offers no efforts).
pub(super) fn effort_label(effort: Option<&str>) -> &str {
    effort.unwrap_or("provider default")
}

/// The effort rows for `model`: its own efforts, or one `None` row when it
/// offers none.
fn effort_rows(model: &str) -> Vec<Option<String>> {
    let efforts = model_catalog::reasoning_efforts(model);
    if efforts.is_empty() {
        return vec![None];
    }
    efforts.into_iter().map(Some).collect()
}

/// The models `/model` lists: preferred ones first, then representative ones
/// and the session's own, each in endpoint order.
fn listed_models(
    known: &[String],
    is_current: impl Fn(&str) -> bool,
    preferred: impl Fn(&str) -> bool,
    representative: impl Fn(&str) -> bool,
) -> Vec<String> {
    let (mut models, rest): (Vec<String>, Vec<String>) = known
        .iter()
        .filter(|m| preferred(m) || representative(m) || is_current(m))
        .cloned()
        .partition(|m| preferred(m));
    models.extend(rest);
    models
}

/// Keep model identity stable if signing in registers another provider and
/// formerly bare picker references get qualified. A wire ID can itself contain
/// slashes; only the initial configured provider prefix is special.
fn full_reference(reference: &str) -> Cow<'_, str> {
    let reference = reference.trim();
    match providers::selection(reference) {
        Ok((provider, slug)) if slug == reference => Cow::Owned(format!("{}/{slug}", provider.id)),
        _ => Cow::Borrowed(reference),
    }
}

pub(super) fn same_model(a: &str, b: &str) -> bool {
    a == b || full_reference(a) == full_reference(b)
}

/// One searchable row. Keep the reference used for persistence separate from
/// the qualified name: even a single-provider setup can search `provider/slug`.
struct ModelRow {
    reference: String,
    qualified: String,
    name: String,
    search_key: String,
}

impl ModelRow {
    fn new(reference: String) -> Self {
        let qualified = full_reference(&reference).into_owned();
        let name = model_catalog::display_name(&reference).unwrap_or_default();
        Self {
            search_key: format!("{qualified}\n{name}").to_lowercase(),
            reference,
            qualified,
            name,
        }
    }
}

fn choices(current_model: &str, known_models: Option<&[String]>) -> Vec<ModelRow> {
    let ids = match known_models {
        Some(known) if !known.is_empty() => {
            let current = full_reference(current_model);
            let mut listed = listed_models(
                known,
                |id| full_reference(id) == current,
                model_catalog::is_preferred,
                model_catalog::is_representative,
            );
            if providers::configured().len() > 1 {
                // Stable sort retains each provider's preferred-first order.
                listed.sort_by_key(|id| providers::selection(id).ok().map(|(p, _)| &p.id));
            }
            // Preserve the legacy fallback for catalogs without representatives.
            if listed.is_empty() {
                known.to_vec()
            } else {
                listed
            }
        }
        _ => fallback_models(current_model, providers::configured()),
    };
    ids.into_iter().map(ModelRow::new).collect()
}

/// Only the bundled Sakana endpoint gets its historical static list. Other
/// cold providers may offer the current wire ID, but never Sakana's slugs.
fn fallback_models(current: &str, providers: &[providers::Provider]) -> Vec<String> {
    if !matches!(providers, [only] if only == providers::bundled()) {
        return vec![current.to_owned()];
    }
    let mut models: Vec<String> = FALLBACK_MODELS.iter().map(|m| (*m).to_owned()).collect();
    if !models.iter().any(|m| m == current) {
        models.insert(0, current.to_owned());
    }
    models
}

/// The filtered indices point into the full, provider-ordered list.
pub(super) struct ModelPicker {
    step: Step,
    models: Vec<ModelRow>,
    visible: Vec<usize>,
    filter: String,
    model_idx: usize,
    efforts: Vec<Option<String>>,
    effort_idx: usize,
}

impl ModelPicker {
    pub(super) fn new(
        current_model: &str,
        current_effort: Option<&str>,
        known: Option<&[String]>,
    ) -> Self {
        let models = choices(current_model, known);
        let visible = (0..models.len()).collect();
        let current = full_reference(current_model);
        let model_idx = models
            .iter()
            .position(|m| m.qualified == current)
            .unwrap_or(0);
        let efforts = effort_rows(current_model);
        let effort_idx = efforts
            .iter()
            .position(|e| e.as_deref() == current_effort)
            .unwrap_or(0);
        Self {
            step: Step::Model,
            models,
            visible,
            filter: String::new(),
            model_idx,
            efforts,
            effort_idx,
        }
    }

    fn row(&self) -> Option<&ModelRow> {
        self.visible.get(self.model_idx).map(|&i| &self.models[i])
    }

    fn model(&self) -> Option<&str> {
        self.row().map(|row| row.reference.as_str())
    }

    pub(super) fn is_model_step(&self) -> bool {
        matches!(self.step, Step::Model)
    }

    fn refilter(&mut self, selected: Option<&str>) {
        let needle = self.filter.to_lowercase();
        self.visible = self
            .models
            .iter()
            .enumerate()
            .filter(|(_, m)| m.search_key.contains(&needle))
            .map(|(i, _)| i)
            .collect();
        self.model_idx = self
            .visible
            .iter()
            .position(|&i| Some(self.models[i].qualified.as_str()) == selected)
            .unwrap_or(0);
    }

    pub(super) fn edit_filter(&mut self, edit: impl FnOnce(&mut String)) {
        if self.is_model_step() {
            let selected = self.row().map(|row| row.qualified.clone());
            edit(&mut self.filter);
            self.refilter(selected.as_deref());
        }
    }

    /// Discovery can finish while either step is open. Never silently apply
    /// a removed model or a removed effort on the next Enter.
    pub(super) fn refresh(&mut self, current: &str, known: &[String]) {
        let selected = self.row().map(|row| row.qualified.clone());
        self.models = choices(current, Some(known));
        self.refilter(selected.as_deref());
        if self.is_model_step() {
            return;
        }
        let current = self
            .row()
            .filter(|row| Some(row.qualified.as_str()) == selected.as_deref())
            .map(|row| row.reference.clone());
        if let Some(model) = current {
            if self.set_efforts(&model) && self.efforts.len() > 1 {
                return;
            }
        }
        self.step = Step::Model;
    }

    /// Whether the previously selected effort is still present.
    fn set_efforts(&mut self, model: &str) -> bool {
        let selected = self.efforts[self.effort_idx].take();
        self.efforts = effort_rows(model);
        let retained = self.efforts.iter().position(|e| *e == selected);
        self.effort_idx = retained
            .or_else(|| {
                let default = model_catalog::default_reasoning_effort(model);
                self.efforts.iter().position(|e| *e == default)
            })
            .unwrap_or(0);
        retained.is_some()
    }

    /// A picker opened on the effort step for the live model, for `/effort`.
    pub(super) fn for_effort(current_model: &str, current_effort: Option<&str>) -> Self {
        Self {
            step: Step::Effort,
            ..Self::new(current_model, current_effort, None)
        }
    }

    /// Move the current list's selection by `delta`, wrapping.
    pub(super) fn move_sel(&mut self, delta: isize) {
        let (idx, len) = match self.step {
            Step::Model => (&mut self.model_idx, self.visible.len()),
            Step::Effort => (&mut self.effort_idx, self.efforts.len()),
        };
        if len > 0 {
            *idx = (*idx as isize + delta).rem_euclid(len as isize) as usize;
        }
    }

    /// Enter: step from the model list to the effort list, then finish.
    /// With no choice of effort, confirm from the model step itself.
    pub(super) fn advance(&mut self) -> Option<(String, Option<String>)> {
        match self.step {
            Step::Model => {
                let model = self.model()?.to_owned();
                self.set_efforts(&model);
                if self.efforts.len() == 1 {
                    return Some((model, self.efforts[0].clone()));
                }
                self.step = Step::Effort;
                None
            }
            Step::Effort => Some((
                self.model()?.to_owned(),
                self.efforts[self.effort_idx].clone(),
            )),
        }
    }

    /// The step's name, which titles the modal.
    pub(super) fn title(&self) -> String {
        match self.step {
            Step::Model if self.filter.is_empty() => "Model".to_string(),
            Step::Model => format!("Model · filter: {}", self.filter),
            Step::Effort => format!("Reasoning effort for {}", self.model().unwrap_or_default()),
        }
    }

    /// What Enter does on this step, for the key hints.
    pub(super) fn enter_verb(&self) -> &'static str {
        match self.step {
            Step::Model => "next",
            Step::Effort => "apply",
        }
    }

    /// The selected row's index in [`ModelPicker::rows`].
    pub(super) fn selected(&self) -> usize {
        match self.step {
            Step::Model => self.model_idx,
            Step::Effort => self.effort_idx,
        }
    }

    /// The current step's list, one marked row per choice.
    pub(super) fn rows(&self) -> Vec<Line<'static>> {
        let rows: Vec<(String, String)> = match self.step {
            Step::Model if self.visible.is_empty() => {
                return vec![Line::raw("  No matching models")]
            }
            Step::Model => self
                .visible
                .iter()
                .map(|&i| {
                    let model = &self.models[i];
                    (model.reference.clone(), model.name.clone())
                })
                .collect(),
            Step::Effort => self
                .efforts
                .iter()
                .map(|e| {
                    (
                        effort_label(e.as_deref()).to_string(),
                        effort_desc(e.as_deref()).to_string(),
                    )
                })
                .collect(),
        };
        let selected = self.selected();
        let name_w = rows.iter().map(|(name, _)| name.len()).max().unwrap_or(6);

        rows.into_iter()
            .enumerate()
            .map(|(i, (name, desc))| {
                // The marked, bold, bright row is the selection even without
                // color; the rest sink a step.
                let on = i == selected;
                Line::from(vec![
                    ui::marker(on),
                    Span::styled(
                        format!("{name:<width$}", width = name_w + 1),
                        ui::name_style(on),
                    ),
                    Span::styled(format!("  {desc}"), ui::desc_style(on)),
                ])
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flat(lines: &[Line]) -> Vec<String> {
        lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect()
    }

    #[test]
    fn only_the_bundled_provider_gets_the_fugu_fallback() {
        let sakana = providers::bundled();
        assert_eq!(
            fallback_models("fugu", std::slice::from_ref(sakana)),
            ["fugu", "fugu-ultra"]
        );
        let mut other = sakana.clone();
        other.id = "opencode-go".to_owned();
        assert_eq!(fallback_models("kimi-k3", &[other]), ["kimi-k3"]);
    }

    #[test]
    fn a_filtered_selection_survives_refresh_by_id_not_by_index() {
        let known = ["alpha", "old-pro", "beta-pro"].map(String::from);
        let mut picker = ModelPicker::new("alpha", None, Some(&known));
        picker.edit_filter(|q| q.push_str("-PrO"));
        picker.move_sel(1);
        assert_eq!(picker.model(), Some("beta-pro"));
        picker.refresh("alpha", &["beta-pro".into(), "new-pro".into()]);
        assert_eq!(picker.model(), Some("beta-pro"));
        assert_eq!(picker.selected(), 0);
        assert_eq!(picker.rows().len(), 2);

        picker.advance();
        assert!(!picker.is_model_step());
        picker.refresh("alpha", &["new-pro".into()]);
        assert!(picker.is_model_step(), "removed model cannot be confirmed");
        assert_eq!(picker.model(), Some("new-pro"));
        assert!(picker.title().contains("-PrO"));
        picker.edit_filter(|q| q.push('魚'));
        picker.refresh("alpha", &["new-pro".into()]);
        picker.move_sel(-1);
        assert_eq!(picker.advance(), None);
        assert!(flat(&picker.rows())[0].contains("No matching models"));
        picker.edit_filter(|q| {
            q.pop();
        });
        assert_eq!(picker.model(), Some("new-pro"));
    }

    #[test]
    fn a_model_keeps_its_selection_when_its_reference_becomes_qualified() {
        let live = "nested/flash";
        let qualified = format!("{}/{live}", providers::bundled().id);
        let other = "other-flash".to_string();
        let mut picker = ModelPicker::new(live, None, Some(&[other.clone(), live.into()]));
        picker.edit_filter(|q| q.push_str("FLASH"));
        assert_eq!(picker.model(), Some(live));
        picker.refresh(live, &[other, qualified.clone()]);
        assert!(same_model(live, &qualified));
        assert_eq!(picker.model(), Some(qualified.as_str()));

        let mut qualified_pick =
            ModelPicker::new(live, None, Some(&["fugu".into(), qualified.clone()]));
        assert_eq!(qualified_pick.model(), Some(qualified.as_str()));
        qualified_pick.edit_filter(|q| *q = qualified.to_uppercase());
        assert_eq!(qualified_pick.model(), Some(qualified.as_str()));
        assert_eq!(qualified_pick.rows().len(), 1);
    }

    #[test]
    fn preselects_the_live_model_and_effort() {
        let offered = model_catalog::reasoning_efforts("fugu-ultra");
        let last = offered.last().unwrap();
        let mut picker = ModelPicker::new("fugu-ultra", Some(last), None);
        assert!(picker.advance().is_none(), "first Enter steps to effort");
        let (model, effort) = picker.advance().expect("second Enter finishes");
        assert_eq!(model, "fugu-ultra");
        assert_eq!(effort.as_ref(), Some(last));
    }

    #[test]
    fn unknown_live_model_is_added_and_selected() {
        let mut picker = ModelPicker::new("fugu-pro", None, None);
        picker.advance();
        let (model, effort) = picker.advance().unwrap();
        assert_eq!(model, "fugu-pro", "the live model leads the list");
        let offered = model_catalog::reasoning_efforts("fugu-pro");
        assert_eq!(effort.as_ref(), offered.first(), "first effort preselected");
    }

    /// A discovered list replaces the fallback pair; an empty one does not.
    #[test]
    fn discovered_models_replace_the_fallback() {
        // Ids no model list has, so the machine's cached metadata can't hide them.
        let discovered = vec!["test-model-a".to_string(), "test-model-b".to_string()];
        let picker = ModelPicker::new("test-model-b", None, Some(&discovered));
        let rows = flat(&picker.rows());
        assert!(rows.iter().any(|r| r.contains("test-model-a")));
        assert!(!rows.iter().any(|r| r.contains("fugu-ultra")));

        let picker = ModelPicker::new("fugu", None, Some(&[]));
        let rows = flat(&picker.rows());
        assert!(rows.iter().any(|r| r.contains("fugu-ultra")), "fallback");
    }

    /// A discovered list without the live model drops it and selects the first
    /// listed one.
    #[test]
    fn a_model_the_discovered_list_lacks_is_not_offered() {
        let discovered = vec!["test-model-a".to_string(), "test-model-b".to_string()];
        let mut picker = ModelPicker::new("retired", None, Some(&discovered));
        assert!(!flat(&picker.rows()).iter().any(|r| r.contains("retired")));
        picker.advance();
        assert!(discovered.contains(&picker.advance().unwrap().0));
    }

    #[test]
    fn lists_preferred_models_first_and_hides_the_other_pinned_versions() {
        let known = ["fugu", "fugu-v1", "fugu-v2", "fugu-ultra", "fugu-ultra-v1"].map(String::from);
        let listed = |current| {
            listed_models(
                &known,
                |m| m == current,
                |m| m == "fugu-v2",
                |m| !m.contains("-v"),
            )
        };
        assert_eq!(listed("fugu"), ["fugu-v2", "fugu", "fugu-ultra"]);
        // The session's own pinned version stays listed, in endpoint order.
        assert_eq!(
            listed("fugu-ultra-v1"),
            ["fugu-v2", "fugu", "fugu-ultra", "fugu-ultra-v1"]
        );
    }

    /// `/effort` skips the model list: the first Enter already finishes.
    #[test]
    fn for_effort_opens_on_the_live_models_efforts() {
        let offered = model_catalog::reasoning_efforts("fugu");
        let mut picker = ModelPicker::for_effort("fugu", offered.last().map(String::as_str));
        assert_eq!(picker.title(), "Reasoning effort for fugu");
        assert_eq!(
            picker.selected(),
            offered.len() - 1,
            "live effort preselected"
        );
        // Down from the last row wraps to the first effort.
        picker.move_sel(1);
        assert_eq!(
            picker.advance(),
            Some(("fugu".to_string(), offered.first().cloned()))
        );
    }

    #[test]
    fn selection_moves_and_wraps_per_step() {
        let mut picker = ModelPicker::new("fugu", None, None);
        // Model list: fugu, fugu-ultra. Up from the top wraps to the bottom.
        picker.move_sel(-1);
        picker.advance();
        // Effort list: only the model's efforts; Down selects the second.
        picker.move_sel(1);
        let (model, effort) = picker.advance().unwrap();
        assert_eq!(model, "fugu-ultra");
        let offered = model_catalog::reasoning_efforts("fugu-ultra");
        assert_eq!(effort.as_ref(), offered.get(1));
    }

    #[test]
    fn render_shows_the_step_and_marks_the_selection() {
        let mut picker = ModelPicker::new("fugu", None, None);
        let rows = flat(&picker.rows());
        assert_eq!(picker.title(), "Model");
        assert!(rows
            .iter()
            .any(|r| r.contains(ui::MARKER) && r.contains("fugu")));

        picker.advance();
        let rows = flat(&picker.rows());
        assert_eq!(picker.title(), "Reasoning effort for fugu");
        assert_eq!(picker.enter_verb(), "apply");
        let offered = model_catalog::reasoning_efforts("fugu");
        assert!(rows
            .iter()
            .any(|r| r.contains(ui::MARKER) && r.contains(&offered[0])));
        // Only the efforts the model accepts are offered, with no "default".
        assert_eq!(rows.len(), offered.len());
        assert!(!rows.iter().any(|r| r.contains("default")));
        for effort in offered {
            assert!(rows.iter().any(|r| r.contains(&effort)), "missing {effort}");
        }
    }
}
