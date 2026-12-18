//! `/model` and `/effort` — pick the session's model and reasoning effort.

use sakanacode_core::model_catalog;

use super::super::modal::{Modal, Panel};
use super::super::picker::{self, ModelPicker};
use super::super::Request;
use super::{App, Block};

/// Open the two-step picker (model, then effort).
///
/// Needs an idle session: applying a pick respawns it (the client binds at
/// spawn, like the policy), which would kill the running turn.
pub(super) fn run(app: &mut App, args: &str) {
    if !args.is_empty() {
        match sakanacode_core::providers::resolve_input(args) {
            Ok((provider, slug)) => {
                let model = provider.reference(slug);
                let offered = model_catalog::reasoning_efforts(&model);
                let effort = app
                    .effort
                    .clone()
                    .filter(|e| offered.contains(e))
                    .or_else(|| model_catalog::default_reasoning_effort(&model));
                app.apply_model_pick(model, effort);
            }
            Err(err) => app.note(format!("· {err}")),
        }
        return;
    }
    app.modal = Some(Modal::new(Panel::Model(ModelPicker::new(
        &app.model,
        app.effort.as_deref(),
        app.known_models.as_deref(),
    ))));
}

/// `/effort`: bare opens the picker on the effort step for the live model;
/// `/effort <level>` applies the level without a picker.
pub(super) fn effort(app: &mut App, args: &str) {
    if args.is_empty() {
        app.modal = Some(Modal::new(Panel::Model(ModelPicker::for_effort(
            &app.model,
            app.effort.as_deref(),
        ))));
        return;
    }
    let level = args.to_ascii_lowercase();
    let offered = model_catalog::reasoning_efforts(&app.model);
    if !offered.contains(&level) {
        app.note(format!(
            "· {} doesn't take reasoning effort {level} — try {}",
            app.model,
            offered.join(", "),
        ));
        return;
    }
    let effort = Some(level);
    // An unchanged pick applies silently, which would read as a dropped command.
    if effort == app.effort {
        app.note(format!(
            "· Reasoning effort is already {}",
            picker::effort_label(effort.as_deref()),
        ));
        return;
    }
    app.apply_model_pick(app.model.clone(), effort);
}

impl App {
    /// Run the session on `model` and `effort`. The client binds at session
    /// spawn, so this asks for a respawn — the same dance as a mode change.
    pub(in crate::tui::app) fn switch_model(&mut self, model: String, effort: Option<String>) {
        if self.model != model {
            self.measured_context = None;
        }
        self.model = model;
        self.effort = effort;
        self.model_due = None;
        self.request = Some(Request::Restart);
        self.commit(Block::Raw(format!(
            "· Model → {} · effort {}",
            self.model,
            picker::effort_label(self.effort.as_deref()),
        )));
    }

    /// Apply a `/model` or `/effort` pick and save it.
    pub(in crate::tui::app) fn apply_model_pick(&mut self, model: String, effort: Option<String>) {
        if sakanacode_core::providers::configured().len() > 1
            || self.provider_blocked.is_some()
            || self.signed_out()
        {
            let mut next = self.client_settings();
            next.model.clone_from(&model);
            if let Err(err) = crate::tui::client(&next) {
                self.note(format!("· Cannot select {model}: {err}"));
                return;
            }
        }
        let blocked = self.provider_blocked.is_some() || self.signed_out();
        self.provider_blocked = None;
        self.pending_login = None;
        self.model_named = true;
        if model != self.model || effort != self.effort || blocked {
            self.switch_model(model, effort);
        }
        // Selecting the current model is still an explicit default choice,
        // e.g. when it was initially selected by a one-run flag.
        // Also the default for future runs; a save failure degrades to
        // this-run-only.
        if let Err(e) = crate::prefs::save(&self.model, self.effort.as_deref()) {
            self.commit(Block::Raw(format!(
                "· The pick applies to this run only — saving the default failed: {e:#}"
            )));
        }
    }
}
