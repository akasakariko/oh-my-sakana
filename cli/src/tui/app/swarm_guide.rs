//! Local setup only. Nothing here discovers or opens a project path, resolves
//! a profile, dispatches work, or grants consent. Only a complete, explicitly
//! selected manifest may leave the guide for the existing native scope review.
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use sakanacode_core::swarm::{BuiltinProjectCheck, ProjectSelection, SwarmRunOverrides};

use super::{
    composer::{Composer, Edit},
    modal::Panel,
    App, Request,
};

const MAX_FIELD: usize = 4096;
const MAX_NATIVE_FIELD: usize = 16 * 1024;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Step {
    Files,
    Check,
    Vectors,
    NativeSpec,
    Review,
    Unsupported,
}

pub(super) struct Guide {
    prompt: String,
    overrides: SwarmRunOverrides,
    session: String,
    /// If launched by Submit, the original draft remains exactly as entered
    /// under the modal until a successful transition to a project scope.
    pub(super) composer_command: Option<String>,
    selection: Option<ProjectSelection>,
    checks: Vec<BuiltinProjectCheck>,
    index: usize,
    step: Step,
    field: Composer,
    error: Option<String>,
    rejected_paste: bool,
}

enum Action {
    Stay,
    Cancel,
    Review(ProjectSelection),
}

impl Guide {
    pub(super) fn new(prompt: String, overrides: SwarmRunOverrides, session: String) -> Self {
        Self {
            prompt,
            overrides,
            session,
            composer_command: None,
            selection: None,
            checks: Vec::new(),
            index: 0,
            step: Step::Files,
            field: Composer::new(),
            error: None,
            rejected_paste: false,
        }
    }

    fn file(&self) -> &str {
        // Check and Vectors are entered only with an admitted, nonempty list.
        &self
            .selection
            .as_ref()
            .expect("guide file selection")
            .files()[self.index]
    }

    fn field_open(&self) -> bool {
        matches!(self.step, Step::Files | Step::Vectors | Step::NativeSpec)
    }

    /// Purely a choice based on typed scope. Do not open the project, read
    /// system settings or contact the worker just to render the menu.
    fn offers_login(&self) -> bool {
        cfg!(target_os = "linux")
            && self
                .selection
                .as_ref()
                .is_some_and(ProjectSelection::supports_oms_login_manifest)
    }

    pub(super) fn insert(&mut self, text: &str) {
        // A paste is only data, never menu navigation, an Enter or approval.
        if !self.field_open() || self.rejected_paste || text.is_empty() {
            return;
        }
        let max = if self.step == Step::NativeSpec {
            MAX_NATIVE_FIELD
        } else {
            MAX_FIELD
        };
        if text.len() > max.saturating_sub(self.field.text.len())
            || text.chars().any(char::is_control)
        {
            self.error = Some(format!(
                "Use one line, at most {} KiB. Ctrl+U clears the rejected field.",
                max / 1024
            ));
            self.rejected_paste = true;
            return;
        }
        self.error = None;
        self.field.insert(text);
    }

    fn next_file(&mut self) {
        self.index += 1;
        self.step = if self.index
            < self
                .selection
                .as_ref()
                .expect("selected files")
                .files()
                .len()
        {
            Step::Check
        } else if self.checks.is_empty() {
            Step::Unsupported
        } else {
            Step::Review
        };
        self.field = Composer::new();
    }

    fn select(&mut self, key: KeyCode) -> anyhow::Result<Action> {
        match (self.step, key) {
            (Step::Files, KeyCode::Enter) => {
                let paths = self
                    .field
                    .text
                    .split_ascii_whitespace()
                    .map(str::to_owned)
                    .collect();
                self.selection = Some(ProjectSelection::new(paths)?);
                self.field = Composer::new();
                self.step = Step::Check;
            }
            (Step::Check, KeyCode::Char('j')) => {
                self.checks
                    .push(BuiltinProjectCheck::json(self.file().to_owned())?);
                self.next_file();
            }
            (Step::Check, KeyCode::Char('l')) if self.offers_login() => {
                self.checks.push(BuiltinProjectCheck::oms_login());
                self.next_file();
            }
            (Step::Check, KeyCode::Char('s')) => {
                anyhow::ensure!(
                    self.file().ends_with(".js"),
                    "The pure JS check needs a selected .js file."
                );
                self.step = Step::Vectors;
            }
            (Step::Vectors, KeyCode::Enter) => {
                self.checks.push(BuiltinProjectCheck::javascript(
                    self.file().to_owned(),
                    &self.field.text,
                )?);
                self.next_file();
            }
            (Step::Check, KeyCode::Char('c')) if self.checks.is_empty() => {
                self.step = Step::NativeSpec;
            }
            (Step::NativeSpec, KeyCode::Enter) => {
                let recipe =
                    BuiltinProjectCheck::approved_native(self.file().to_owned(), &self.field.text)?;
                let selected = self.selection.as_ref().expect("guide selection");
                // Validate every declared input against the already selected
                // paths; accept no second recipe or implicit file selection.
                selected.clone().with_builtin_checks(vec![recipe.clone()])?;
                self.checks.push(recipe);
                self.index = selected.files().len();
                self.field = Composer::new();
                self.step = Step::Review;
            }
            (Step::Check, KeyCode::Char('n')) => self.next_file(),
            (Step::Check | Step::Review, KeyCode::Char('x')) => self.step = Step::Unsupported,
            (Step::Review, KeyCode::Char('r')) => {
                // Same core validator as the explicit flags, including the
                // per-run oracle budget, uniqueness and selected path bounds.
                let selection = self
                    .selection
                    .as_ref()
                    .expect("selected files")
                    .clone()
                    .with_builtin_checks(self.checks.clone())?;
                return Ok(Action::Review(selection));
            }
            _ => {}
        }
        Ok(Action::Stay)
    }

    fn key(&mut self, key: KeyEvent) -> Action {
        if key.code == KeyCode::Esc
            || (key.modifiers == KeyModifiers::CONTROL && key.code == KeyCode::Char('c'))
        {
            return Action::Cancel;
        }
        if self.field_open() {
            if key.modifiers == KeyModifiers::CONTROL && key.code == KeyCode::Char('u') {
                self.field = Composer::new();
                self.error = None;
                self.rejected_paste = false;
                return Action::Stay;
            }
            if self.rejected_paste {
                return Action::Stay;
            }
            if key.code != KeyCode::Enter {
                if let Some(edit) = Edit::from_key(&key) {
                    if let Edit::Insert(ch) = edit {
                        self.insert(ch.encode_utf8(&mut [0u8; 4]));
                    } else {
                        self.error = None;
                        self.field.apply(edit);
                    }
                }
                return Action::Stay;
            }
        }
        if !key.modifiers.is_empty() {
            return Action::Stay;
        }
        self.error = None;
        self.select(key.code).unwrap_or_else(|err| {
            self.error = Some(err.to_string());
            Action::Stay
        })
    }

    pub(super) fn rows(&self) -> Vec<String> {
        let mut rows = Vec::new();
        if let Some(err) = &self.error {
            rows.push(format!("Not accepted: {err}"));
        }
        match self.step {
            Step::Files => {
                rows.push("Which existing files may the swarm read and edit privately?".into());
                rows.push(
                    "Type project-relative paths separated by spaces. Enter continues.".into(),
                );
                rows.push("Example: src/state.js settings.json. No files are opened here.".into());
            }
            Step::Check => {
                rows.push(format!("Required check for {}:", self.file()));
                rows.push(
                    "[j] JSON syntax only    [s] Standalone JS function + your test cases".into(),
                );
                if self.offers_login() {
                    rows.push("[l] Fixed OMS login regression (synthetic account, offline)".into());
                    rows.push("Needs a locally enrolled OMS checkout and verifier; not checked by this guide.".into());
                }
                if self.checks.is_empty() {
                    rows.push(
                        "[c] Offline native cases (your exact JSON manifest; one recipe per run)"
                            .into(),
                    );
                }
                rows.push(
                    "[n] No check on this file (still editable)    [x] Need another kind of check"
                        .into(),
                );
            }
            Step::Vectors => {
                rows.push(format!("Your JS cases for {}:", self.file()));
                rows.push(
                    "Enter a JSON array of 1-8 input/expected pairs, then press Enter.".into(),
                );
                rows.push(
                    r#"Example: [{"input":2,"expected":4}]   Use your own expected results."#
                        .into(),
                );
                rows.push("Tests a standalone JSON-string -> JSON-string function, not Node or browser behavior.".into());
            }
            Step::NativeSpec => {
                rows.push(format!(
                    "Offline native check. Primary file: {}",
                    self.file()
                ));
                rows.push("Enter one JSON_SPEC as for --check-native FILE JSON_SPEC. Include every explicitly selected input needed for the check.".into());
                rows.push("Declare the pinned program and runtime hashes, literal argv, cwd=/work, cases with stdin/expected_stdout and total timeout_ms. Nothing runs here.".into());
            }
            Step::Review => {
                rows.push(format!(
                    "{} selected file(s); {} required check(s).",
                    self.index,
                    self.checks.len()
                ));
                if let Some(recipe) = self.checks.iter().find(|r| r.is_oms_login()) {
                    rows.extend(
                        sakanacode_core::swarm::native_disclosure::builtin_recipe_lines(recipe),
                    );
                }
                rows.push("Do these checks cover the task? If not, press [x] to stop.".into());
                rows.push("[r] Review project scope (separate approval; nothing sent yet).".into());
            }
            Step::Unsupported => {
                rows.push("Stopped: a required check is missing or unsupported.".into());
                rows.push(
                    "Arbitrary Cargo, shell, app-login and browser checks are not supported."
                        .into(),
                );
                rows.push(
                    "No files staged or model request sent. Esc returns to your draft.".into(),
                );
            }
        }
        if self.field_open() {
            // Display a bounded window around the insertion point. Literal
            // terminal/invisible formatting is escaped; the actual oracle is
            // never transformed, and the exact canonical scope is reviewed later.
            let (left, right) = self.field.text.split_at(self.field.cursor);
            let excerpt = |s: &str| -> String {
                s.chars().fold(String::new(), |mut out, c| {
                    if matches!(c, '"' | '\\' | '\'') {
                        out.push(c);
                    } else {
                        out.extend(c.escape_debug());
                    }
                    out
                })
            };
            let from = left
                .char_indices()
                .rev()
                .nth(36)
                .map_or(0, |(i, c)| i + c.len_utf8());
            let to = right.char_indices().nth(24).map_or(right.len(), |(i, _)| i);
            rows.push(format!(
                "> {}{}|{}{}",
                if from == 0 { "" } else { "…" },
                excerpt(&left[from..]),
                excerpt(&right[..to]),
                if to == right.len() { "" } else { "…" }
            ));
        }
        rows
    }
}

impl App {
    pub(in crate::tui) fn accept_swarm_guide_draft(&mut self, submitted: Option<&str>) {
        if submitted.is_some_and(|command| self.composer.expanded().trim() == command) {
            self.composer.clear_submitted();
        }
    }

    pub(super) fn on_swarm_guide_key(&mut self, key: KeyEvent) {
        let Some(modal) = self.modal.as_mut() else {
            return;
        };
        if matches!(
            key.code,
            KeyCode::Up | KeyCode::Down | KeyCode::PageUp | KeyCode::PageDown
        ) {
            modal.scroll(match key.code {
                KeyCode::Up => -1,
                KeyCode::Down => 1,
                KeyCode::PageUp => -6,
                _ => 6,
            });
            return;
        }
        let Panel::SwarmGuide(guide) = &mut modal.panel else {
            return;
        };
        if self.session_id != guide.session {
            self.modal = None;
            return;
        }
        match guide.key(key) {
            Action::Stay => {}
            Action::Cancel => self.modal = None,
            Action::Review(selection) => {
                let Panel::SwarmGuide(guide) = self.modal.take().expect("guide").panel else {
                    return;
                };
                if self.mode() != crate::cli::PermissionMode::WorkspaceWrite {
                    self.note("· Workspace-write is no longer active; no swarm started.".into());
                    return;
                }
                self.request_swarm_scope(guide.prompt, guide.overrides, Some(selection));
                if let Some(Request::StartSwarm { guide_command, .. }) = &mut self.request {
                    *guide_command = guide.composer_command;
                }
            }
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::tui::app::test_support::{k, mk};
    use crossterm::event::Event;

    fn key(app: &mut App, ch: char) {
        app.on_term_event(k(KeyCode::Char(ch)));
    }
    fn enter(app: &mut App) {
        app.on_term_event(k(KeyCode::Enter));
    }
    fn paste(app: &mut App, s: &str) {
        app.on_term_event(Event::Paste(s.into()));
    }

    #[tokio::test]
    async fn approved_native_guide_and_explicit_tui_command_only_request_scope_and_keep_oracle_out_of_history(
    ) {
        let spec = serde_json::json!({
            "program":{"path":"/usr/bin/mawk","sha256":"0".repeat(64)},
            "argv":["-f","/work/rules.awk"],"cwd":"/work","inputs":["rules.awk"],
            "runtime":[],"cases":[{"stdin":"input","expected_stdout":"PRIVATE_GUIDE_CASE"}],"timeout_ms":750
        }).to_string();
        let mut guided = mk();
        guided.composer.set("/swarm fix behavior".into());
        guided.submit();
        paste(&mut guided, "rules.awk");
        enter(&mut guided);
        key(&mut guided, 'c');
        paste(&mut guided, &spec);
        enter(&mut guided);
        assert!(guided.take_request().is_none());
        key(&mut guided, 'r');
        let Some(Request::StartSwarm {
            project_selection: Some(first),
            prompt,
            ..
        }) = guided.take_request()
        else {
            panic!("guide should request project scope, not launch")
        };
        assert_eq!(prompt, "fix behavior");
        let mut direct = mk();
        direct.composer.set(format!(
            "/swarm --project-file rules.awk --check-native rules.awk {spec} fix behavior"
        ));
        direct.submit();
        let Some(Request::StartSwarm {
            project_selection: Some(second),
            prompt,
            ..
        }) = direct.take_request()
        else {
            panic!("explicit flag should request the same scope")
        };
        assert_eq!(prompt, "fix behavior");
        assert_eq!(first, second);
        for app in [&guided, &direct] {
            assert!(!app
                .history
                .entries()
                .iter()
                .any(|entry| entry.contains("PRIVATE_GUIDE_CASE")));
        }
    }

    fn guide_rows(app: &App) -> String {
        let Some(Panel::SwarmGuide(guide)) = app.modal.as_ref().map(|m| &m.panel) else {
            panic!("expected local guide");
        };
        guide.rows().join("\n")
    }

    #[tokio::test]
    async fn guided_fixed_login_is_one_explicit_choice_and_never_an_approval() {
        let mut app = mk();
        let command = "/swarm --budget 731 fix login";
        app.composer.set(command.into());
        app.submit();
        assert!(!guide_rows(&app).contains("[l]"));
        paste(&mut app, BuiltinProjectCheck::OMS_LOGIN_PATH);
        enter(&mut app);
        let choices = guide_rows(&app);
        for option in ["[j]", "[s]", "[l]", "[n]", "[x]"] {
            assert_eq!(choices.matches(option).count(), 1);
        }
        paste(&mut app, "l");
        enter(&mut app);
        assert_eq!(guide_rows(&app), choices, "no implicit or pasted selection");
        key(&mut app, 'l');
        let summary = guide_rows(&app);
        assert!(summary.contains("1 selected file(s); 1 required check(s)."));
        assert!(summary.contains(BuiltinProjectCheck::OMS_LOGIN_BASE));
        assert!(summary.contains("120 seconds") && summary.contains("48 minutes"));
        assert!(app.take_request().is_none());
        assert_eq!(app.composer.expanded(), command);
        key(&mut app, 'r');
        let Some(Request::StartSwarm {
            project_selection: Some(selection),
            guide_command,
            ..
        }) = app.take_request()
        else {
            panic!("expected only separate project scope review");
        };
        assert_eq!(selection.files(), &[BuiltinProjectCheck::OMS_LOGIN_PATH]);
        assert_eq!(
            selection.builtin_checks(),
            &[BuiltinProjectCheck::oms_login()]
        );
        assert_eq!(guide_command.as_deref(), Some(command));
        assert_eq!(app.composer.expanded(), command);
    }

    #[tokio::test]
    async fn guide_never_offers_or_accepts_fixed_login_on_lookalike_or_wider_scopes() {
        for paths in ["login.rs", "cli/src/PREFS.rs", "a.js cli/src/prefs.rs"] {
            let mut app = mk();
            app.composer.set("/swarm fix login".into());
            app.submit();
            paste(&mut app, paths);
            enter(&mut app);
            for file in paths.split_ascii_whitespace() {
                let choices = guide_rows(&app);
                assert!(choices.contains(&format!("Required check for {file}:")));
                assert!(!choices.contains("[l]"));
                key(&mut app, 'l');
                assert_eq!(guide_rows(&app), choices);
                key(&mut app, 'n');
            }
            assert!(guide_rows(&app).contains("Stopped:"));
            key(&mut app, 'r');
            assert!(app.take_request().is_none());
            app.on_term_event(k(KeyCode::Esc));
            assert_eq!(app.composer.expanded(), "/swarm fix login");
        }
    }

    #[tokio::test]
    async fn bare_swarm_guides_without_dispatch_and_preserves_exact_task_options_and_draft() {
        let mut app = mk();
        let command = "/swarm --budget 18000 --agents 2 --rounds 3 --worker-model openai/gpt-6.1-terra Fix login's state --keep verbatim";
        app.composer.set(command.into());
        app.submit();
        assert!(matches!(
            app.modal.as_ref().map(|m| &m.panel),
            Some(Panel::SwarmGuide(_))
        ));
        assert!(app.take_request().is_none());
        paste(&mut app, "a.js info.json");
        enter(&mut app);
        key(&mut app, 's');
        paste(&mut app, r#"[{"input":2,"expected":4}]"#);
        enter(&mut app);
        key(&mut app, 'j');
        enter(&mut app);
        paste(&mut app, "r");
        assert!(
            app.take_request().is_none(),
            "nothing is sent by default or via paste"
        );
        key(&mut app, 'r');
        let Some(Request::StartSwarm {
            prompt,
            overrides,
            project_selection: Some(selection),
            guide_command,
        }) = app.take_request()
        else {
            panic!("expected only project scope review");
        };
        assert_eq!(guide_command.as_deref(), Some(command));
        assert_eq!(
            app.composer.expanded(),
            command,
            "keep until native confirmation"
        );
        assert_eq!(prompt, "Fix login's state --keep verbatim");
        assert_eq!(
            (
                overrides.token_budget,
                overrides.max_agents,
                overrides.max_rounds
            ),
            (Some(18000), Some(2), Some(3))
        );
        assert_eq!(
            overrides
                .role_models
                .get(sakanacode_core::swarm::SwarmRole::Worker),
            Some("openai/gpt-6.1-terra")
        );
        assert_eq!(selection.files(), &["a.js", "info.json"]);
        assert_eq!(selection.builtin_checks().len(), 2);
        assert_eq!(
            selection.builtin_checks()[0].javascript_oracle().unwrap().2,
            1
        );
        app.composer.set("a separate unsent draft".into());
        app.accept_swarm_guide_draft(guide_command.as_deref());
        assert_eq!(app.composer.expanded(), "a separate unsent draft");
    }

    #[tokio::test]
    async fn bare_swarm_rejects_missing_oracle_unsafe_paths_and_unenrolled_checks() {
        let mut app = mk();
        app.composer.set("/swarm fix login".into());
        app.submit();
        paste(&mut app, "../private");
        enter(&mut app);
        let error = |app: &App, needle: &str| {
            let Some(Panel::SwarmGuide(guide)) = app.modal.as_ref().map(|m| &m.panel) else {
                panic!("guide");
            };
            assert!(guide.rows().iter().any(|row| row.contains(needle)));
        };
        error(&app, "invalid or duplicate");
        app.on_term_event(Event::Key(KeyEvent::new(
            KeyCode::Char('u'),
            KeyModifiers::CONTROL,
        )));
        paste(&mut app, "logic.js");
        enter(&mut app);
        key(&mut app, 's');
        paste(&mut app, "[]");
        enter(&mut app);
        error(&app, "1 to 8 JS test vectors");
        app.on_term_event(k(KeyCode::Esc));
        assert_eq!(app.composer.expanded(), "/swarm fix login");
        app.submit();
        paste(&mut app, "login.rs");
        enter(&mut app);
        key(&mut app, 'n');
        key(&mut app, 'r');
        error(&app, "Stopped:");
        assert!(app.take_request().is_none());
        app.on_term_event(k(KeyCode::Esc));
        app.run_swarm_slash("--scratch --project-file login.rs fix login");
        assert!(app.take_request().is_none());
        app.run_swarm_slash("--scratch preview");
        assert!(matches!(
            app.take_request(),
            Some(Request::StartSwarm {
                project_selection: None,
                guide_command: None,
                ..
            })
        ));
    }
}
