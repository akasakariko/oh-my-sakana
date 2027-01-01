//! Offers from successful, live, host-observed edits. The offer never owns
//! normal editing keys. Opening the instructions is a local display action.
use std::collections::{HashMap, VecDeque};

use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers, MouseEventKind};
use ratatui::text::Line;
use sakanacode_core::session::client::MissingDiagnosticServers;

use super::modal::{Modal, Panel};
use super::App;
use crate::tui::markdown;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Page {
    Offer,
    Instructions,
}

pub(super) struct Guide {
    id: &'static str,
    language: &'static str,
    component: &'static str,
    provision: &'static str,
    location: &'static str,
    reference: &'static str,
}

const CLANG_PROVISION: &str = "Use the Debian/Ubuntu clangd and matching C development packages. C++ also requires the matching libstdc++ development package. OMS verifies installed package inventories; see tools/diagnostics/cpp/README.md.";
const CLANG_LOCATION: &str = "/usr/bin/clangd or the distribution's versioned /usr/bin/clangd-N";
const CLANG_REFERENCE: &str = "https://clangd.llvm.org/installation";

// Compiled UI copy only: the live signal carries server IDs, never a label,
// URL, command or project-provided text to display or open.
const GUIDES: &[Guide] = &[
    Guide {
        id: "clangd",
        language: "C / C++",
        component: "clangd",
        provision: CLANG_PROVISION,
        location: CLANG_LOCATION,
        reference: CLANG_REFERENCE,
    },
    Guide {
        id: "ty",
        language: "Python",
        component: "ty",
        provision: "Use Astral's native ty release for this platform. A project-local Python package is not a system installation.",
        location: "/opt/oms/diagnostics/ty/1.5.0/bin/ty",
        reference: "https://docs.astral.sh/ty/installation/",
    },
    Guide {
        id: "rust-analyzer",
        language: "Rust",
        component: "rust-analyzer",
        provision: "Use the OMS rust-analyzer pack, not a standalone download or rustup proxy. Its staging helper installs the native binary and the required empty, single-link standalone/lib.rs anchor together.",
        location: "/opt/oms/diagnostics/rust-analyzer/2026-12-21/bin/rust-analyzer",
        reference: "tools/diagnostics/rust/README.md",
    },
    Guide {
        id: "typescript",
        language: "JavaScript / TypeScript",
        component: "the native TypeScript server",
        provision: "Use Microsoft's matching native TypeScript platform package. Keep its bundled standard library files beside tsc; the Node launcher is not supported.",
        location: "/opt/oms/diagnostics/typescript/7.1.2/lib/tsc",
        reference: "https://github.com/microsoft/typescript-go",
    },
    Guide {
        id: "go",
        language: "Go",
        component: "the OMS Go diagnostics helper",
        provision: "Build the standalone helper from the OMS source tree. A gopls installation is not a substitute.",
        location: "/opt/oms/diagnostics/oms-go-diagnostics/1/bin/oms-go-diagnostics",
        reference: "OMS source: tools/diagnostics/go/",
    },
    Guide {
        id: "java",
        language: "Java",
        component: "the OMS Java diagnostics helper",
        provision: "Install the OMS JavacTask helper with its matching private JVM resources. OMS doesn't start a java executable on PATH or run your project build.",
        location: "/opt/oms/diagnostics/java/1/oms-javac",
        reference: "OMS source: tools/diagnostics/java/",
    },
    Guide {
        id: "csharp",
        language: "C#",
        component: "the OMS Roslyn diagnostics helper",
        provision: "Provision the OMS Roslyn helper with its pinned runtime and reference assemblies. Do not substitute OmniSharp or csharp-ls.",
        location: "/opt/oms/diagnostics/csharp/1/oms-roslyn",
        reference: "OMS source: tools/diagnostics/csharp/",
    },
    Guide {
        id: "mago",
        language: "PHP",
        component: "Mago",
        provision: "Use the pinned native Mago release for this platform, not a project-installed script.",
        location: "/opt/oms/diagnostics/mago/1.74.0/mago",
        reference: "https://github.com/carthage-software/mago/releases/tag/1.74.0",
    },
    Guide {
        id: "ruby",
        language: "Ruby",
        component: "the OMS Prism diagnostics helper",
        provision: "Build the OMS standalone parser helper with Prism. Installing a gem, Bundler or ruby-lsp alone does not install this helper.",
        location: "/opt/oms/diagnostics/ruby-prism/1.4.0/oms-ruby-prism",
        reference: "OMS source: tools/diagnostics/ruby/",
    },
    Guide {
        id: "shuck",
        language: "Shell",
        component: "Shuck",
        provision: "Use the pinned standalone Shuck release for this platform. OMS does not run a shell to start the diagnostics service.",
        location: "/opt/oms/diagnostics/shuck/0.2.13/shuck",
        reference: "https://github.com/ewhauser/shuck/releases/tag/v0.2.13",
    },
    Guide {
        id: "kotlin",
        language: "Kotlin",
        component: "the OMS Kotlin diagnostics helper",
        provision: "Provision the OMS standalone Kotlin compiler pack and its pinned private runtime together. Do not run Gradle or a project launcher.",
        location: "/opt/oms/diagnostics/kotlin/1/oms-k2",
        reference: "OMS source: tools/diagnostics/kotlin/",
    },
    Guide {
        id: "swift",
        language: "Swift",
        component: "the OMS Swift diagnostics toolchain",
        provision: "Build the OMS SourceKit diagnostics helper with the matching Swift compiler resources. OMS does not launch SwiftPM or run a project build.",
        location: "/opt/oms/diagnostics/swift/1",
        reference: "OMS source: tools/diagnostics/swift/",
    },
];

impl Guide {
    pub(super) fn title(&self, page: Page) -> String {
        format!(
            "{} {}",
            self.language,
            match page {
                Page::Offer => "diagnostics",
                Page::Instructions => "installation guide",
            }
        )
    }

    pub(super) fn lines(&self, page: Page, width: usize) -> Vec<Line<'static>> {
        let paragraphs = match page {
            Page::Offer => vec![format!("OMS couldn't find {} in a supported system location.", self.component)],
            Page::Instructions => vec![
                self.provision.into(),
                format!("System location: {}", self.location),
                format!("Reference: {}", self.reference),
                "Use an administrator-controlled installation outside your project. Restart OMS afterward; diagnostics run automatically after an eligible edit.".into(),
                "These are instructions only. OMS hasn't opened a link or installed anything.".into(),
            ],
        };
        paragraphs
            .into_iter()
            .flat_map(|p| markdown::wrap_plain(&p, width.max(1)))
            .map(Line::from)
            .collect()
    }
}

#[derive(Default)]
pub(super) struct Offers {
    // Both collections are bounded by the static set within each session.
    pending: VecDeque<&'static Guide>,
    seen: HashMap<String, MissingDiagnosticServers>,
}

impl Offers {
    pub(super) fn queue(&mut self, session: &str, missing: MissingDiagnosticServers) {
        if !cfg!(target_os = "linux") || missing.is_empty() {
            return;
        }
        for id in missing.iter() {
            let Some(guide) = GUIDES.iter().find(|g| g.id == id) else {
                continue;
            };
            if !self
                .seen
                .get(session)
                .is_some_and(|set| set.iter().any(|seen| seen == guide.id))
                && !self.pending.iter().any(|queued| queued.id == guide.id)
            {
                self.pending.push_back(guide);
            }
        }
    }
}

impl App {
    pub(super) fn clear_pending_diagnostic_offers(&mut self) {
        self.diagnostic_offers.pending.clear();
        if matches!(
            self.modal.as_ref().map(|m| &m.panel),
            Some(Panel::DiagnosticInstall(..))
        ) {
            self.modal = None;
        }
    }

    /// Called only at an actual chat paint, after input/core event draining and
    /// any resize hold. Never take keys for a not-yet-visible asynchronous offer.
    pub(in crate::tui) fn present_diagnostic_offer(&mut self, (width, height): (u16, u16)) {
        if self.is_busy()
            && matches!(
                self.modal.as_ref().map(|m| &m.panel),
                Some(Panel::DiagnosticInstall(..))
            )
        {
            self.modal = None;
        }
        let Some(&guide) = self.diagnostic_offers.pending.front() else {
            return;
        };
        if !cfg!(target_os = "linux")
            || !self.can_show_trusted_approval()
            || self.is_busy()
            || !self.composer.is_empty()
            || self.composer.images().next().is_some()
            || self.draft_stash.is_some()
            || self.history.walking()
            || self.history_search.is_some()
            || self.mentions.height() != 0
            || self.fullscreen.as_ref().is_some_and(|view| view.detached())
            || self.selection.active()
            || self.shell_confirmation.is_some()
            || self.request.is_some()
            || self.exit_armed
            || self.ctrl_d_armed
            || self.rewind_armed.is_some()
            || self.advisor_running()
            || self.swarm_attached.is_some()
            || self.swarm.approval_pending
        {
            return;
        }
        let offer = Modal::new(Panel::DiagnosticInstall(guide, Page::Offer));
        if !offer.offer_fits(width, height.saturating_sub(Self::ACTIVITY_ROWS)) {
            return; // A resize may make it readable.
        }
        self.diagnostic_offers.pending.pop_front();
        self.diagnostic_offers
            .seen
            .entry(self.session_id.clone())
            .or_default()
            .insert(guide.id);
        self.modal = Some(offer);
    }

    /// Only the two labeled keys belong to the offer. Ordinary editing, paste,
    /// history, navigation and shortcuts dismiss it and continue unchanged.
    pub(super) fn route_diagnostic_input(&mut self, event: &Event) -> bool {
        let Some(Panel::DiagnosticInstall(guide, page)) = self.modal.as_ref().map(|m| &m.panel)
        else {
            return false;
        };
        let (guide, page) = (*guide, *page);
        match event {
            Event::Key(key) if key.kind == KeyEventKind::Press => {
                let key = super::keys::control_key(*key);
                if key.modifiers == KeyModifiers::NONE {
                    match (page, key.code) {
                        (Page::Offer, KeyCode::F(2)) => {
                            self.modal = Some(Modal::new(Panel::DiagnosticInstall(
                                guide,
                                Page::Instructions,
                            )));
                            return true;
                        }
                        (_, KeyCode::Esc) | (Page::Instructions, KeyCode::Enter) => {
                            self.modal = None;
                            return true;
                        }
                        (
                            Page::Instructions,
                            KeyCode::Up | KeyCode::Down | KeyCode::PageUp | KeyCode::PageDown,
                        ) => {
                            return false; // Ordinary read-only modal scrolling.
                        }
                        _ => {}
                    }
                }
            }
            Event::Mouse(mouse) if matches!(mouse.kind, MouseEventKind::Moved) => return false,
            Event::Mouse(mouse)
                if page == Page::Instructions
                    && matches!(
                        mouse.kind,
                        MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
                    ) =>
            {
                return false
            }
            Event::Paste(_) | Event::Mouse(_) => {}
            _ => return false,
        }
        self.modal = None;
        false
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::tui::app::test_support::{ev, k, mk};
    use crate::tui::render::{draw_frame_at, Screen};
    use sakanacode_core::protocol::{EventMsg, ToolInterruption};
    use sakanacode_core::session::client::LiveEventAnnotations;

    const SIZE: (u16, u16) = (100, 32);
    const BAD_DOC: &str = "https://untrusted.invalid/should-never-be-shown";
    fn details(server: &str) -> LiveEventAnnotations {
        let mut annotations = LiveEventAnnotations::default();
        annotations.diagnostic_servers_missing.insert(server);
        annotations
    }
    fn begin(app: &mut App, id: &str, tool: &str) {
        app.on_core_event(ev(
            id,
            EventMsg::ToolCallBegin {
                call_id: "edit-1".into(),
                tool: tool.into(),
                args: "{}".into(),
            },
        ));
    }
    fn end(app: &mut App, id: &str, code: Option<i32>, annotations: LiveEventAnnotations) {
        app.on_live_core_event(
            ev(
                id,
                EventMsg::ToolCallEnd {
                    call_id: "edit-1".into(),
                    output: format!("missing clangd; see {BAD_DOC}"),
                    exit_code: code,
                    images: vec![],
                },
            ),
            annotations,
            None,
        );
    }
    fn notice(app: &mut App, server: &str) {
        begin(app, "t1", "edit_file");
        end(app, "t1", None, details(server));
    }
    fn page(app: &App) -> Option<Page> {
        match app.modal.as_ref().map(|m| &m.panel) {
            Some(Panel::DiagnosticInstall(_, page)) => Some(*page),
            _ => None,
        }
    }
    fn finish_and_paint(app: &mut App) {
        app.on_core_event(ev("t1", EventMsg::TurnComplete));
        frame(app);
    }
    fn frame(app: &mut App) -> String {
        let mut bytes = vec![];
        draw_frame_at(app, &mut Screen::new(), &mut bytes, SIZE).unwrap();
        String::from_utf8(bytes).unwrap()
    }

    #[tokio::test]
    async fn live_missing_peer_offers_once_and_opens_only_its_static_guide() {
        let mut app = mk();
        app.on_core_event(ev("t1", EventMsg::TurnStarted));
        notice(&mut app, "clangd");
        notice(&mut app, "clangd");
        app.present_diagnostic_offer(SIZE);
        assert!(app.modal.is_none(), "do not interrupt live work");
        finish_and_paint(&mut app);
        assert_eq!(page(&app), Some(Page::Offer));
        let visible = frame(&mut app);
        assert!(
            visible.contains("C / C++ diagnostics")
                && visible.contains("View installation instructions")
                && visible.contains("Not now")
        );
        app.on_term_event(k(KeyCode::F(2)));
        assert_eq!(page(&app), Some(Page::Instructions));
        let guide = app
            .modal
            .as_ref()
            .unwrap()
            .lines(100, 32)
            .into_iter()
            .map(|l| l.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            guide.contains(CLANG_LOCATION.split_whitespace().next().unwrap())
                && guide.contains(CLANG_REFERENCE)
        );
        assert!(!guide.contains(BAD_DOC));
        assert!(
            app.take_request().is_none(),
            "instructions never dispatch an action"
        );
        app.on_term_event(k(KeyCode::Esc));
        app.on_core_event(ev("t1", EventMsg::TurnStarted));
        notice(&mut app, "clangd");
        finish_and_paint(&mut app);
        assert!(app.modal.is_none());
        app.on_core_event(ev("t1", EventMsg::TurnStarted));
        notice(&mut app, "ty");
        finish_and_paint(&mut app);
        assert!(frame(&mut app).contains("Python diagnostics"));
        app.on_term_event(k(KeyCode::Esc)); // Not now.
        app.present_diagnostic_offer(SIZE);
        assert!(app.modal.is_none());
    }

    #[tokio::test]
    async fn fullscreen_shows_two_choices_and_one_offer_per_server_in_multi_file_edits() {
        use crate::tui::render::draw_fullscreen;
        use ratatui::{backend::TestBackend, Terminal};

        let mut app = mk();
        app.set_fullscreen(true);
        app.on_core_event(ev("t1", EventMsg::TurnStarted));
        begin(&mut app, "t1", "apply_patch");
        let mut annotations = LiveEventAnnotations::default();
        annotations.diagnostic_servers_missing =
            ["typescript", "ty", "typescript"].into_iter().collect();
        end(&mut app, "t1", Some(0), annotations);
        app.on_core_event(ev("t1", EventMsg::TurnComplete));
        let mut terminal = Terminal::new(TestBackend::new(SIZE.0, SIZE.1)).unwrap();
        let draw = |app: &mut App, terminal: &mut Terminal<TestBackend>| {
            terminal.draw(|frame| draw_fullscreen(app, frame)).unwrap();
            terminal
                .backend()
                .buffer()
                .content
                .chunks(usize::from(SIZE.0))
                .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
                .collect::<Vec<_>>()
                .join("\n")
        };
        for language in ["Python", "JavaScript / TypeScript"] {
            let shown = draw(&mut app, &mut terminal);
            assert!(
                shown.contains(&format!("{language} diagnostics")),
                "{shown}"
            );
            assert!(
                shown.contains("F2 View installation instructions")
                    && shown.contains("esc Not now")
            );
            app.on_term_event(k(KeyCode::Esc));
        }
        draw(&mut app, &mut terminal);
        assert!(app.modal.is_none());
    }

    #[tokio::test]
    async fn draft_other_modal_small_screen_and_typing_keep_their_input() {
        let mut app = mk();
        app.on_core_event(ev("t1", EventMsg::TurnStarted));
        notice(&mut app, "ty");
        app.composer.set("my draft".into());
        finish_and_paint(&mut app);
        assert!(app.modal.is_none());
        app.on_term_event(k(KeyCode::Left));
        app.on_term_event(k(KeyCode::Char('!')));
        assert_eq!(app.composer.text, "my draf!t");
        app.composer.set(String::new());
        app.modal = Some(Modal::new(Panel::Mcp(vec!["existing".into()])));
        app.present_diagnostic_offer(SIZE);
        assert!(matches!(
            app.modal.as_ref().map(|m| &m.panel),
            Some(Panel::Mcp(_))
        ));
        app.on_term_event(k(KeyCode::Esc));
        app.present_diagnostic_offer((18, 5));
        assert!(app.modal.is_none());
        app.present_diagnostic_offer(SIZE);
        assert_eq!(page(&app), Some(Page::Offer));
        app.on_term_event(Event::Paste("ordinary paste".into()));
        assert!(app.modal.is_none());
        assert_eq!(app.composer.expanded(), "ordinary paste");
        app.composer.set(String::new());
        app.present_diagnostic_offer(SIZE);
        assert!(
            app.modal.is_none(),
            "typing dismissed this offer for the session"
        );
    }

    #[tokio::test]
    async fn every_supported_server_has_its_own_static_manual_setup_page() {
        let mut app = mk();
        let all: MissingDiagnosticServers = GUIDES.iter().map(|guide| guide.id).collect();
        assert_eq!(
            all.iter().count(),
            12,
            "all supported server identities are unique"
        );
        for guide in GUIDES {
            app.on_core_event(ev("t1", EventMsg::TurnStarted));
            notice(&mut app, guide.id);
            finish_and_paint(&mut app);
            app.on_term_event(k(KeyCode::F(2)));
            assert_eq!(page(&app), Some(Page::Instructions), "{}", guide.id);
            let displayed = app
                .modal
                .as_ref()
                .unwrap()
                .lines(240, 50)
                .into_iter()
                .map(|line| line.to_string())
                .collect::<Vec<_>>()
                .join("\n");
            assert!(
                displayed.contains(guide.location) && displayed.contains(guide.reference),
                "{}",
                guide.id
            );
            if guide.id == "rust-analyzer" {
                assert!(displayed.contains("standalone/lib.rs"));
                assert!(displayed.contains("tools/diagnostics/rust/README.md"));
                assert!(displayed.contains("empty, single-link"));
            }
            assert!(app.take_request().is_none());
            app.on_term_event(k(KeyCode::Esc));
        }
    }

    #[tokio::test]
    async fn image_draft_and_up_arrow_still_belong_to_the_editor() {
        let workspace = tempfile::tempdir().unwrap();
        let mut app = crate::tui::app::test_support::mk_in(workspace.path().to_owned());
        assert!(app.history.remember("previous prompt").is_none());
        app.on_core_event(ev("t1", EventMsg::TurnStarted));
        notice(&mut app, "mago");
        app.composer.paste_image(vec![1, 2, 3]);
        finish_and_paint(&mut app);
        assert!(app.modal.is_none());
        assert_eq!(app.composer.images().count(), 1);
        app.composer.clear_submitted();
        frame(&mut app);
        assert_eq!(page(&app), Some(Page::Offer));
        app.on_term_event(k(KeyCode::Up));
        assert!(app.modal.is_none());
        assert_eq!(app.composer.expanded(), "previous prompt");
    }

    #[tokio::test]
    async fn ignores_unknown_replayed_failed_cancelled_unmatched_and_unannotated_completions() {
        let mut app = mk();
        app.on_core_event(ev("t1", EventMsg::TurnStarted));
        notice(&mut app, "clangd\x1b[2J");
        // Unmatched end, non-edit, wrong turn, failure, cancellation, ordinary/replayed output.
        end(&mut app, "t1", None, details("ty"));
        begin(&mut app, "t1", "read_file");
        end(&mut app, "t1", None, details("ty"));
        begin(&mut app, "t1", "edit_file");
        end(&mut app, "other", None, details("ty"));
        begin(&mut app, "t1", "edit_file");
        end(&mut app, "t1", Some(2), details("ty"));
        begin(&mut app, "t1", "edit_file");
        let mut cancelled = details("ty");
        cancelled.details.interruption = Some(ToolInterruption::Cancelled);
        end(&mut app, "t1", None, cancelled);
        begin(&mut app, "t1", "edit_file");
        end(&mut app, "t1", None, LiveEventAnnotations::default());
        finish_and_paint(&mut app);
        assert!(app.modal.is_none() && app.diagnostic_offers.pending.is_empty());
    }

    #[tokio::test]
    async fn unpainted_keys_work_and_session_switch_never_shows_stale_queued_offers() {
        let mut app = mk();
        app.on_core_event(ev("t1", EventMsg::TurnStarted));
        notice(&mut app, "ty");
        app.on_core_event(ev("t1", EventMsg::TurnComplete));
        app.on_term_event(k(KeyCode::F(2)));
        assert!(app.modal.is_none(), "an unseen offer must not receive F2");
        app.on_term_event(k(KeyCode::Char('z')));
        app.present_diagnostic_offer(SIZE);
        assert!(app.modal.is_none());
        assert_eq!(app.composer.expanded(), "z");
        app.composer.set(String::new());
        app.present_diagnostic_offer(SIZE);
        assert_eq!(page(&app), Some(Page::Offer));
        // The offer does not handle arrows, shortcuts, or consume text.
        app.on_term_event(k(KeyCode::F(6)));
        assert!(matches!(
            app.modal.as_ref().map(|m| &m.panel),
            Some(Panel::Side(_))
        ));
        app.on_term_event(k(KeyCode::Esc));
        let old = app.session_id.clone();
        app.on_core_event(ev("t1", EventMsg::TurnStarted));
        notice(&mut app, "clangd");
        app.on_core_event(ev("t1", EventMsg::TurnComplete));
        app.set_session_id("other-session".into());
        app.present_diagnostic_offer(SIZE);
        assert!(app.modal.is_none());
        app.on_core_event(ev("t1", EventMsg::TurnStarted));
        notice(&mut app, "ty");
        finish_and_paint(&mut app);
        assert_eq!(page(&app), Some(Page::Offer));
        app.set_session_id(old);
        app.on_core_event(ev("t1", EventMsg::TurnStarted));
        notice(&mut app, "ty");
        finish_and_paint(&mut app);
        assert!(
            app.modal.is_none(),
            "a session switch is not permission to repeat the offer"
        );
    }
    #[tokio::test]
    async fn diagnostic_input_never_accepts_a_replaced_advisor_offer() {
        use sakanacode_core::session::advisor::verification::CheckCommand;
        let mut app = mk();
        for dismissal in [KeyCode::Esc, KeyCode::F(8)] {
            app.modal = Some(Modal::new(Panel::AdvisorVerify(
                10,
                CheckCommand::parse("cargo test").unwrap(),
            )));
            app.modal.as_ref().unwrap().check_frame_complete.set(true);
            app.mark_advisor_frame(Some(SIZE), 0);
            // Even an externally replaced frame cannot leave latent consent.
            app.modal = Some(Modal::new(Panel::DiagnosticInstall(
                &GUIDES[0],
                Page::Offer,
            )));
            app.on_term_event_with_size(k(dismissal), || Some(SIZE));
            app.on_term_event_with_size(k(KeyCode::F(8)), || Some(SIZE));
            assert!(app.take_request().is_none());
        }
        app.modal = Some(Modal::new(Panel::AdvisorVerify(
            11,
            CheckCommand::parse("cargo test").unwrap(),
        )));
        let id = app.session_id.clone();
        let missing = ["ty"].into_iter().collect();
        app.diagnostic_offers.queue(&id, missing);
        app.present_diagnostic_offer(SIZE);
        assert!(matches!(
            app.modal.as_ref().map(|m| &m.panel),
            Some(Panel::AdvisorVerify(11, _))
        ));
        app.on_term_event_with_size(k(KeyCode::Esc), || Some(SIZE));
        app.present_diagnostic_offer(SIZE);
        assert_eq!(page(&app), Some(Page::Offer));
    }
}

#[cfg(all(test, not(target_os = "linux")))]
mod unsupported_tests {
    use super::*;

    #[test]
    fn unsupported_host_never_queues_an_install_offer_even_for_a_typed_notice() {
        let mut missing = MissingDiagnosticServers::default();
        missing.insert("clangd");
        missing.insert("ty");
        let mut offers = Offers::default();
        offers.queue("trusted-session", missing);
        assert!(offers.pending.is_empty() && offers.seen.is_empty());
    }
}
