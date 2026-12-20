//! `/model` and `/effort` — pick the session's model and reasoning effort.

use sakanacode_core::{model_catalog, providers};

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
        match sakanacode_core::providers::resolve_session_input(&app.model, args) {
            Ok((provider, slug)) => {
                app.apply_model_choice(provider.reference(slug));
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

/// An omitted field leaves reasoning to the provider; it does not disable it.
fn fixed_effort(model: &str, current: Option<&str>, offered: &[String]) -> Option<String> {
    if offered.len() <= 1 && crate::spawn::pending_effort(model, None).is_some() {
        return Some(current.map_or_else(
            || "provider default (current effort options not verified)".to_owned(),
            |level| format!("{level} (current effort options not verified)"),
        ));
    }
    match offered {
        [] => Some("provider default (no adjustable level advertised)".to_owned()),
        [only] => Some(format!("{only} (only available level)")),
        _ => None,
    }
}

/// `/effort`: bare opens the picker on the effort step for the live model;
/// `/effort <level>` applies the level without a picker.
pub(super) fn effort(app: &mut App, args: &str) {
    let offered = model_catalog::reasoning_efforts(&app.model);
    let level = args.to_ascii_lowercase();
    let requested = if args.is_empty() {
        app.effort.as_deref()
    } else {
        Some(level.as_str())
    };
    if let Some(detail) = crate::spawn::pending_effort(&app.model, requested)
        .filter(|_| requested.is_some() || offered.len() <= 1)
    {
        if args.is_empty() {
            app.note(format!("· {} · effort {detail}", app.model));
        } else {
            app.note(format!("· Cannot verify reasoning effort {args} for {}; leaving the current setting unchanged", app.model));
        }
        return;
    }
    if args.is_empty() {
        if let Some(detail) = fixed_effort(&app.model, app.effort.as_deref(), &offered) {
            if app.effort.as_ref() == offered.first()
                || crate::spawn::pending_effort(&app.model, None).is_some()
            {
                app.note(format!("· {} · effort {detail}", app.model));
            } else {
                app.apply_model_pick(app.model.clone(), offered.first().cloned());
            }
            return;
        }
        app.modal = Some(Modal::new(Panel::Model(ModelPicker::for_effort(
            &app.model,
            app.effort.as_deref(),
        ))));
        return;
    }
    if !offered.contains(&level) {
        if let Some(detail) = fixed_effort(&app.model, app.effort.as_deref(), &offered) {
            app.note(format!("· {} · effort {detail}", app.model));
            return;
        }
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
        if !picker::same_model(&self.model, &model) {
            self.context_status = None;
            self.footer_totals = None;
        }
        self.model = model;
        self.effort = effort;
        self.model_due = None;
        self.request = Some(Request::Restart);
        self.commit(Block::Raw(format!(
            "· Model → {} · effort {}",
            self.model,
            crate::spawn::pending_effort(&self.model, self.effort.as_deref())
                .or_else(|| fixed_effort(
                    &self.model,
                    self.effort.as_deref(),
                    &model_catalog::reasoning_efforts(&self.model)
                ))
                .unwrap_or_else(|| picker::effort_label(self.effort.as_deref()).to_owned()),
        )));
    }

    /// Choosing a model is not an explicit effort choice. In particular,
    /// reselecting it must not replace a pending preference with a stale
    /// cached singleton. A different model can inherit a supported level
    /// only when a singleton wasn't inferred from an old catalog.
    pub(in crate::tui::app) fn apply_model_choice(&mut self, model: String) {
        let offered = model_catalog::reasoning_efforts(&model);
        let same = picker::same_model(&self.model, &model);
        let effort = self
            .effort
            .as_ref()
            .filter(|old| {
                (same && crate::spawn::pending_effort(&model, Some(old)).is_some())
                    || (offered.contains(*old)
                        && (same
                            || offered.len() > 1
                            || crate::spawn::pending_effort(&model, None).is_none()))
            })
            .cloned()
            .or_else(|| model_catalog::default_reasoning_effort(&model));
        self.apply_model_pick(model, effort);
    }

    /// Apply an explicitly chosen level or the result of a model-only pick.
    pub(in crate::tui::app) fn apply_model_pick(&mut self, model: String, effort: Option<String>) {
        let next_provider = providers::selection(&model).ok();
        if next_provider.is_some_and(|(p, slug)| p.excludes_model(slug)) {
            self.note(format!("· Cannot select {model}: it is not in this key's current tool-capable model catalog. Choose another model from /model."));
            return;
        }
        // A native Messages conversation may not carry its history into
        // another model. Keep an existing chat on its model rather than
        // rebinding it and discovering that only at the next turn.
        if self.has_turns
            && next_provider.is_some_and(|(next, next_slug)| {
                next.is_anthropic()
                    && providers::selection(&self.model).is_ok_and(|(current, current_slug)| {
                        current.is_anthropic() && current.id == next.id && current_slug != next_slug
                    })
            })
        {
            self.note("· This chat stays on its current Anthropic model. To switch, start a new chat with /clear, then use /model.".to_owned());
            return;
        }
        if providers::configured().len() > 1 || self.provider_blocked.is_some() || self.signed_out()
        {
            let mut next = self.client_settings();
            next.model.clone_from(&model);
            if let Err(err) = crate::tui::client(&next) {
                self.note(format!("· Cannot select {model}: {err}"));
                return;
            }
        }
        let offered = model_catalog::reasoning_efforts(&model);
        let pending = crate::spawn::pending_effort(&model, effort.as_deref());
        if pending.is_none() && effort.as_ref().is_some_and(|e| !offered.contains(e)) {
            self.note(format!(
                "· Available reasoning efforts for {model} changed; open /model again"
            ));
            return;
        }
        let blocked = self.provider_blocked.is_some() || self.signed_out();
        self.provider_blocked = None;
        self.pending_login = None;
        self.model_named = true;
        if model != self.model || effort != self.effort || blocked {
            self.switch_model(model, effort);
        } else if let Some(detail) =
            pending.or_else(|| fixed_effort(&model, effort.as_deref(), &offered))
        {
            self.note(format!("· {model} · effort {detail}"));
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
