//! Consent lives on the trusted terminal surface, not in chat or a model
//! message. It authorizes one displayed, memory-only scratch destination.

use std::time::Duration;

use anyhow::Result;
use crossterm::event::{Event as TermEvent, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::text::Line;
use ratatui::widgets::Paragraph;
use sakanacode_core::protocol::Event;
use sakanacode_core::session::client::{Conversation, LiveEventAnnotations};
use sakanacode_core::swarm::{
    BuiltinCheckOffer, NativeApprovalRetirement, NativeApprovalWatch, NativeBuiltinCheckerOffer,
    NativeCheckOffer, NativeCheckRegistrationOffer, NativeCheckerBrokerOffer,
    NativeDecisionBrokerOffer, NativeProjectDecisionOffer, NativeProjectWorkerOffer,
    NativeWorkerBrokerOffer, PrivateProjectOffer, PrivateScratchOffer, PrivateSourceImportOffer,
    ProviderRoleOffer,
};
use tokio::sync::mpsc;
use tokio::time::Instant;

use super::terminal::AltScreen;
mod project_patch;
pub(super) use project_patch::review_patch;

const TITLE: &str = "Swarm private scratch approval";
const NO_FIT: &str = "Private scope was not approved: enlarge the terminal and retry.";

pub(super) enum Decision {
    Confirmed {
        code: String,
        geometry: (u16, u16),
        expires: Instant,
    },
    Cancelled,
    /// Existing ordinary input has not been consumed by this view.
    PendingInput,
    NativeRetired(NativeApprovalRetirement),
    TooSmall,
    HeaderTooSmall,
    ScopeTooLarge,
    AbsoluteScopeTooLarge,
    Unrepresentable,
    Resumed,
    CoreChanged(Event, LiveEventAnnotations),
}

pub trait ApprovalView {
    fn lines(&self) -> Vec<String>;
    fn code(&self) -> &str;
    fn paged(&self) -> bool {
        false
    }
    fn native_watch(&self) -> Option<NativeApprovalWatch> {
        None
    }
}

impl ApprovalView for PrivateScratchOffer {
    fn lines(&self) -> Vec<String> {
        vec![
            TITLE.to_owned(),
            "One-time approval - not a task execution".to_owned(),
            format!("Session: {}", self.session_id()),
            format!("Destination: {}", self.destination()),
            format!("Scope: {} - virtual slot 1", self.virtual_file()),
            "Initial contents (revision 0, no final newline):".to_owned(),
            self.initial_contents().to_owned(),
            "Memory only. No project files, provider, or workers.".to_owned(),
            "No changes will be applied to your checkout.".to_owned(),
        ]
    }

    fn code(&self) -> &str {
        self.code()
    }
}

pub use sakanacode_core::swarm::native_disclosure::quoted_path_text;

pub enum WorktreeOffer {
    Scratch(PrivateScratchOffer),
    Project(Box<PrivateProjectOffer>, Option<String>),
}

impl ApprovalView for WorktreeOffer {
    fn lines(&self) -> Vec<String> {
        match self {
            Self::Scratch(offer) => offer.lines(),
            Self::Project(offer, assignments) => {
                sakanacode_core::swarm::native_disclosure::project_scope(
                    offer,
                    assignments.as_deref(),
                )
            }
        }
    }

    fn code(&self) -> &str {
        match self {
            Self::Scratch(offer) => offer.code(),
            Self::Project(offer, _) => offer.code(),
        }
    }
    fn paged(&self) -> bool {
        matches!(self, Self::Project(..))
    }
}

impl ApprovalView for ProviderRoleOffer {
    fn lines(&self) -> Vec<String> {
        sakanacode_core::swarm::native_disclosure::provider_role(self)
    }
    fn code(&self) -> &str {
        self.code()
    }

    fn paged(&self) -> bool {
        true
    }
}

/// Reversible fixed native checker identity and argv, kept separate from
/// any model-proposed command string. The current release still cannot
/// issue a real native checker approval; these views are ready for a
/// genuinely enrolled host executor only.
fn fixed_checker_rows(
    session: &str,
    run: &str,
    name: &str,
    path: &str,
    arguments: &[String],
) -> Vec<String> {
    let mut rows = vec![
        format!("Session: {}", quoted_path_text(session)),
        format!("Private run: {}", quoted_path_text(run)),
        format!("Fixed required checker: {}", quoted_path_text(name)),
        format!("Executable: {}", quoted_path_text(path)),
        format!("Exact arguments ({}):", arguments.len()),
    ];
    for (index, arg) in arguments.iter().enumerate() {
        rows.push(format!("  argv[{}]: {}", index + 1, quoted_path_text(arg)));
    }
    rows
}

impl ApprovalView for NativeCheckRegistrationOffer {
    fn lines(&self) -> Vec<String> {
        let mut rows = vec![
            "Register fixed native checker identity".into(),
            "Separate one-use identity read; this approval does not execute a command.".into(),
        ];
        rows.extend(fixed_checker_rows(
            self.session_id(),
            self.run_id(),
            self.name(),
            self.executable()
                .to_str()
                .expect("native recipe has exact display path"),
            self.arguments(),
        ));
        rows.extend([
            "Only the host may verify this fixed executable's identity.".into(),
            "No network, provider request, check output or original project changes.".into(),
        ]);
        rows
    }
    fn code(&self) -> &str {
        self.code()
    }
    fn paged(&self) -> bool {
        true
    }
}
impl ApprovalView for NativeCheckOffer {
    fn lines(&self) -> Vec<String> {
        let mut rows = vec!["Approve exact private revision for fixed native checker".into()];
        rows.extend(fixed_checker_rows(
            self.session_id(),
            self.run_id(),
            self.name(),
            self.executable()
                .to_str()
                .expect("native recipe has exact display path"),
            self.arguments(),
        ));
        rows.push(format!("Executable SHA-256: {}", self.executable_sha256()));
        rows.push(format!(
            "Private revision: {} / {}",
            self.revision(),
            self.tree_sha256()
        ));
        rows.push("Read-only source scope (exact selected private paths):".into());
        rows.extend(
            self.source_files()
                .iter()
                .map(|name| format!("  {}", quoted_path_text(name))),
        );
        rows.push(format!(
            "Only private output destination: {}",
            quoted_path_text(
                self.output_directory()
                    .to_str()
                    .expect("private placement has exact display path")
            )
        ));
        rows.push(format!(
            "Output limits: {} files / {} bytes",
            self.max_output_files(),
            self.max_output_bytes()
        ));
        rows.push(format!(
            "Network allowed: {}",
            if self.network_allowed() { "yes" } else { "no" }
        ));
        rows.extend(["Separate one-use approval, not proof of checking.".into(),
            "A supported narrow native executor must still be available; no fallback to ordinary shell.".into(),
            "No provider request or original checkout modification.".into()]);
        rows
    }
    fn code(&self) -> &str {
        self.code()
    }
    fn paged(&self) -> bool {
        true
    }
}
impl ApprovalView for BuiltinCheckOffer {
    fn lines(&self) -> Vec<String> {
        sakanacode_core::swarm::native_disclosure::builtin_check(self)
    }
    fn code(&self) -> &str {
        self.code()
    }
    fn paged(&self) -> bool {
        true
    }
}
impl ApprovalView for NativeBuiltinCheckerOffer {
    fn lines(&self) -> Vec<String> {
        self.approval().lines()
    }
    fn code(&self) -> &str {
        self.approval().code()
    }
    fn paged(&self) -> bool {
        true
    }
}

impl ApprovalView for NativeCheckerBrokerOffer {
    fn lines(&self) -> Vec<String> {
        self.approval().lines()
    }
    fn code(&self) -> &str {
        self.approval().code()
    }
    fn paged(&self) -> bool {
        true
    }
}

impl ApprovalView for NativeProjectDecisionOffer {
    fn lines(&self) -> Vec<String> {
        self.approval().lines()
    }
    fn code(&self) -> &str {
        self.approval().code()
    }
    fn paged(&self) -> bool {
        true
    }
}

impl ApprovalView for NativeDecisionBrokerOffer {
    fn lines(&self) -> Vec<String> {
        self.approval().lines()
    }
    fn code(&self) -> &str {
        self.approval().code()
    }
    fn paged(&self) -> bool {
        true
    }
}

impl ApprovalView for NativeWorkerBrokerOffer {
    fn lines(&self) -> Vec<String> {
        self.approval().lines()
    }
    fn code(&self) -> &str {
        self.approval().code()
    }
    fn paged(&self) -> bool {
        true
    }
}

impl ApprovalView for NativeProjectWorkerOffer {
    fn lines(&self) -> Vec<String> {
        self.approval().lines()
    }

    fn code(&self) -> &str {
        self.approval().code()
    }

    fn paged(&self) -> bool {
        true
    }
}

impl ApprovalView for PrivateSourceImportOffer {
    fn lines(&self) -> Vec<String> {
        let mut rows = vec![
            "Swarm private committed-source approval".to_owned(),
            "Separate approval - read-only import, not task execution".to_owned(),
            format!("Session: {}", self.session_id()),
            format!("Destination: {}", self.destination()),
            format!("Current private revision: {}", self.revision()),
            format!("Pinned source commit: {}", self.commit()),
        ];
        for (name, oid) in self.files() {
            rows.push(format!("Read only: {name}"));
            rows.push(format!("     Blob: {oid}"));
        }
        rows.extend([
            "Host-owned private snapshot. No workers or provider.".to_owned(),
            "No changes will be applied to your checkout.".to_owned(),
        ]);
        rows
    }

    fn code(&self) -> &str {
        self.code()
    }
}

pub(super) fn layout(
    offer: &impl ApprovalView,
    size: (u16, u16),
    entered: &str,
) -> Option<Vec<Line<'static>>> {
    let mut lines = offer.lines();
    lines.extend([
        String::new(),
        format!("Type {} and press Enter to approve once.", offer.code()),
        format!("Entered: {entered}_     Esc cancels"),
    ]);
    // The entire immutable scope, warning, and code must fit, exactly.
    // Do not approve a clipped, wrapped, or terminal-controlled view.
    (lines.len() <= usize::from(size.1)
        && lines.iter().all(|line| {
            line.len() <= usize::from(size.0) && line.bytes().all(|b| (b' '..=b'~').contains(&b))
        }))
    .then(|| lines.into_iter().map(Line::raw).collect())
}

#[derive(PartialEq, Eq)]
enum Input {
    Changed,
    Confirmed,
    Cancelled,
    Ignore,
}

fn route_key(event: &TermEvent, expected: &str, entered: &mut String) -> Input {
    let TermEvent::Key(key) = event else {
        return match event {
            TermEvent::Resize(..) | TermEvent::FocusLost | TermEvent::Paste(_) => Input::Cancelled,
            _ => Input::Ignore,
        };
    };
    if key.kind != KeyEventKind::Press {
        return Input::Ignore;
    }
    match (key.code, key.modifiers) {
        (KeyCode::Char(c), KeyModifiers::NONE)
            if c.is_ascii_digit() && entered.len() < expected.len() =>
        {
            entered.push(c);
            Input::Changed
        }
        (KeyCode::Backspace, KeyModifiers::NONE) => {
            entered.pop();
            Input::Changed
        }
        (KeyCode::Enter, KeyModifiers::NONE) if entered == expected => Input::Confirmed,
        // An empty/wrong/modified Enter, Esc, shortcuts, and unrecognized
        // presses all deny; no empty/default selection approves anything.
        _ => Input::Cancelled,
    }
}

fn paint(
    guard: &mut AltScreen,
    offer: &impl ApprovalView,
    entered: &str,
) -> Result<Option<(u16, u16)>> {
    let mut painted = None;
    guard.draw_approval(|frame| {
        let area = frame.area();
        let geometry = (area.width, area.height);
        if let Some(rows) = layout(offer, geometry, entered) {
            frame.render_widget(Paragraph::new(rows), area);
            painted = Some(geometry);
        }
    })?;
    Ok(painted)
}

/// A late press/paste/resize before ownership returns to chat is not allowed
/// to either commit consent or leak into the normal composer.
pub(super) fn invalidates_confirmation(event: &TermEvent) -> bool {
    matches!(
        event,
        TermEvent::Resize(..) | TermEvent::FocusLost | TermEvent::Paste(_)
    ) || matches!(event, TermEvent::Key(key) if key.kind == KeyEventKind::Press)
}

/// Recheck after restoring terminal ownership and before the single-use
/// grant is minted. The painted frame's validity must survive that handoff.
pub(super) fn confirmation_is_current(
    geometry: (u16, u16),
    actual: Option<(u16, u16)>,
    expires: Instant,
    now: Instant,
    invalidated: bool,
) -> bool {
    !invalidated && actual == Some(geometry) && now < expires
}

pub(super) fn cancellation_note(decision: &Decision) -> &'static str {
    match decision {
        Decision::PendingInput => "Private scope was not approved; ordinary input kept. Review your draft before retrying.",
        Decision::TooSmall => NO_FIT,
        Decision::HeaderTooSmall => "Private approval header cannot fit completely. Increase the available columns or rows within supported terminal limits.",
        Decision::ScopeTooLarge => "Private worktree was not approved: exact scope exceeds review limits. Use a larger supported terminal or choose fewer files.",
        Decision::AbsoluteScopeTooLarge => "Private worktree was not approved: exact scope exceeds this version's absolute review limit.",
        Decision::Unrepresentable => "Private worktree was not approved: exact scope cannot be represented.",
        _ => "Private scope was not approved; no workers started.",
    }
}

/// Do not consume prior ordinary input before the native modal begins.
/// A caller may defer this offer and let the main composer receive it.
pub(super) fn pending_ordinary_input(
    input: &mpsc::UnboundedReceiver<TermEvent>,
) -> Option<Decision> {
    (!input.is_empty()).then_some(Decision::PendingInput)
}

/// Await raw terminal input only after all fields were flushed successfully.
/// Concurrent ordinary conversation events win and are returned for normal
/// transcript folding; no transcript event can provide a confirmation.
pub(super) async fn review(
    guard: &mut AltScreen,
    offer: &impl ApprovalView,
    conversation: &mut Conversation,
    input: &mut mpsc::UnboundedReceiver<TermEvent>,
    continued: &mut Option<mpsc::Receiver<()>>,
) -> Result<Decision> {
    if let Some(pending) = pending_ordinary_input(input) {
        return Ok(pending);
    }
    guard.clear()?;
    if offer.paged() {
        return project_patch::review_manifest(guard, offer, conversation, input, continued).await;
    }
    let mut entered = String::new();
    let geometry = paint(guard, offer, &entered)?;
    if let Some(pending) = pending_ordinary_input(input) {
        return Ok(pending);
    }
    let Some(geometry) = geometry else {
        return Ok(Decision::TooSmall);
    };
    let expires = Instant::now() + Duration::from_secs(60);
    loop {
        tokio::select! {
            biased;
            () = tokio::time::sleep_until(expires) => return Ok(Decision::Cancelled),
            signal = async { continued.as_mut().expect("guarded").recv().await },
                if continued.is_some() => {
                if signal.is_some() {
                    return Ok(Decision::Resumed);
                }
                *continued = None;
            }
            core = conversation.next_event_with_annotations() => {
                return Ok(match core {
                    Some((event, details)) => Decision::CoreChanged(event, details),
                    None => Decision::Cancelled,
                });
            }
            event = input.recv() => {
                let Some(event) = event else {
                    return Ok(Decision::Cancelled);
                };
                if crossterm::terminal::size().ok() != Some(geometry) {
                    return Ok(Decision::Cancelled);
                }
                match route_key(&event, offer.code(), &mut entered) {
                    Input::Changed if paint(guard, offer, &entered)? != Some(geometry) => {
                        return Ok(Decision::Cancelled);
                    }
                    Input::Changed | Input::Ignore => {}
                    Input::Confirmed => return Ok(Decision::Confirmed {
                        code: entered,
                        geometry,
                        expires,
                    }),
                    Input::Cancelled => return Ok(Decision::Cancelled),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crossterm::event::KeyEvent;

    use super::*;

    fn key(code: KeyCode) -> TermEvent {
        TermEvent::Key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    #[test]
    fn checker_identity_rows_distinguish_exact_empty_and_space_ending_arguments() {
        let args = vec![
            "".to_owned(),
            "alpha".to_owned(),
            "alpha ".to_owned(),
            "a \"b".to_owned(),
        ];
        let rows = fixed_checker_rows("test", "run", "check", "/fixture path/check ", &args);
        assert!(rows.contains(&format!(
            "Executable: {}",
            quoted_path_text("/fixture path/check ")
        )));
        assert_eq!(rows[5], "  argv[1]: \"\"");
        assert_ne!(rows[6], rows[7]);
        assert!(rows[7].contains("\\x20"));
        assert_eq!(
            rows[8],
            format!("  argv[4]: {}", quoted_path_text(&args[3]))
        );
        assert!(rows
            .iter()
            .all(|row| row.bytes().all(|b| (b' '..=b'~').contains(&b))));
    }

    #[test]
    fn swarm_consent_handoff_rechecks_size_deadline_and_late_revocation() {
        let now = Instant::now();
        let deadline = now + Duration::from_secs(1);
        let size = (100, 30);
        assert!(confirmation_is_current(
            size,
            Some(size),
            deadline,
            now,
            false
        ));
        assert!(!confirmation_is_current(
            size,
            Some(size),
            deadline,
            deadline,
            false
        ));
        assert!(!confirmation_is_current(
            size,
            Some((50, 20)),
            deadline,
            now,
            false
        ));
        assert!(!confirmation_is_current(size, None, deadline, now, false));
        assert!(!confirmation_is_current(
            size,
            Some(size),
            deadline,
            now,
            true
        ));
    }

    #[test]
    fn swarm_consent_keys_have_no_default_approval_and_reject_stale_input() {
        let mut typed = String::new();
        assert!(route_key(&key(KeyCode::Enter), "314159", &mut typed) == Input::Cancelled);
        for c in "314159".chars() {
            assert!(route_key(&key(KeyCode::Char(c)), "314159", &mut typed) == Input::Changed);
        }
        assert!(route_key(&key(KeyCode::Enter), "314159", &mut typed) == Input::Confirmed);
        assert!(route_key(&key(KeyCode::Enter), "406128", &mut typed) == Input::Cancelled);
        for event in [
            key(KeyCode::Esc),
            TermEvent::FocusLost,
            TermEvent::Resize(10, 10),
            TermEvent::Paste("314159\n".to_owned()),
            TermEvent::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT)),
        ] {
            assert!(route_key(&event, "314159", &mut typed) == Input::Cancelled);
            assert!(invalidates_confirmation(&event));
        }
        let release = TermEvent::Key(KeyEvent::new_with_kind(
            KeyCode::Enter,
            KeyModifiers::NONE,
            KeyEventKind::Release,
        ));
        assert!(route_key(&release, "314159", &mut typed) == Input::Ignore);
        assert!(!invalidates_confirmation(&release));
    }

    #[test]
    fn old_composer_keys_never_consumed_to_open_deferred_native_approval() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        assert!(pending_ordinary_input(&rx).is_none());
        let original_key = TermEvent::Key(crossterm::event::KeyEvent::new(
            KeyCode::Char('x'),
            KeyModifiers::NONE,
        ));
        tx.send(original_key.clone()).unwrap();
        tx.send(TermEvent::Paste("ordinary draft".into())).unwrap();
        assert!(matches!(
            pending_ordinary_input(&rx),
            Some(Decision::PendingInput)
        ));
        assert!(matches!(
            pending_ordinary_input(&rx),
            Some(Decision::PendingInput)
        ));
        assert_eq!(rx.try_recv().unwrap(), original_key);
        assert_eq!(
            rx.try_recv().unwrap(),
            TermEvent::Paste("ordinary draft".into())
        );
        assert!(pending_ordinary_input(&rx).is_none());
    }
}
