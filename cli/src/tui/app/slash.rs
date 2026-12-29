//! Slash commands: local actions and middleware-published commands.
//!
//! A composer line beginning with `/<name>` is handled here instead of being
//! sent as an ordinary prompt. Built-ins run in the app, while commands
//! published by middleware are sent to the conversation as marked commands.
//! This hub owns the parse and palette; a built-in with its own logic has a
//! file under `slash/`.

mod compact;
mod copy;
mod init;
mod jobs;
pub(super) mod learn;
mod model;
mod rename;

use ratatui::text::{Line, Span};
use sakanacode_core::middleware::ExtCmd;

use super::super::ui;
use super::modal::{Modal, Panel, StatusInfo};
use super::{transcript, App, Block, Request};

/// The refusal every command that needs an idle session gives mid-response.
const BUSY: &str = "· A response is running — esc stops it first";

/// A single slash command: its spec plus its handler.
pub(super) struct SlashCmd {
    /// The command name, without the leading `/`.
    pub(super) name: &'static str,
    /// Other names that run the command and bring up its palette row. They
    /// are listed in its description rather than on rows of their own.
    aliases: &'static [&'static str],
    /// One-line description shown by `/help`.
    desc: &'static str,
    /// Refused with [`BUSY`] while a response runs: the command requires a
    /// separate turn, changes the session, or needs the complete reply.
    needs_idle: bool,
    /// The handler, given what followed the command name, trimmed.
    run: fn(&mut App, &str),
}

impl SlashCmd {
    /// Every name the command answers to: its own, then its aliases.
    fn names(&self) -> impl Iterator<Item = &'static str> {
        std::iter::once(self.name).chain(self.aliases.iter().copied())
    }

    /// The description as the palette and `/help` show it: `desc`, then the
    /// aliases, if any.
    pub(super) fn summary(&self) -> String {
        if self.aliases.is_empty() {
            return self.desc.to_string();
        }
        let aliases: Vec<_> = self.aliases.iter().map(|a| format!("/{a}")).collect();
        format!("{} (alias: {})", self.desc, aliases.join(", "))
    }
}

/// A layout's local commands and the current conversation's middleware commands.
/// Use the same catalog for completion, help, precedence and dispatch.
#[derive(Clone, Default)]
pub(super) struct Commands {
    pub(super) extensions: Vec<ExtCmd>,
    pub(super) fullscreen: bool,
}

impl Commands {
    pub(super) fn builtins(&self) -> impl Iterator<Item = &'static SlashCmd> {
        COMMANDS.iter().chain(self.fullscreen.then_some(&VERBOSITY))
    }
}

const VERBOSITY: SlashCmd = SlashCmd {
    name: "verbosity",
    aliases: &[],
    desc: "Show tool detail or set compact, default or detailed (Ctrl+O inspects)",
    needs_idle: false,
    run: App::set_verbosity,
};

/// A palette entry borrowed from the built-in or middleware command list.
enum PaletteCommand<'a> {
    Builtin(&'static SlashCmd),
    Middleware(&'a ExtCmd),
}

impl PaletteCommand<'_> {
    /// Get the name shown in the palette.
    fn name(&self) -> &str {
        match self {
            Self::Builtin(command) => command.name,
            Self::Middleware(command) => &command.name,
        }
    }

    /// Get the description shown beside the name.
    fn summary(&self) -> String {
        match self {
            Self::Builtin(command) => command.summary(),
            Self::Middleware(command) => command.descriptions.get("").cloned().unwrap_or_default(),
        }
    }

    /// Whether the command or one of its names starts with `token`.
    fn matches(&self, token: &str) -> bool {
        match self {
            Self::Builtin(command) => command.names().any(|name| name.starts_with(token)),
            Self::Middleware(command) => command.name.starts_with(token),
        }
    }
}

/// The built-in slash commands, in palette order.
///
/// Kept in one place so `/help`, the palette, and local dispatch stay in sync.
/// Middleware commands are added to the same views from the session list.
pub(super) const COMMANDS: &[SlashCmd] = &[
    SlashCmd {
        name: "help",
        aliases: &[],
        desc: "List the commands and keys",
        needs_idle: false,
        run: help,
    },
    SlashCmd {
        name: "status",
        aliases: &[],
        desc: "Show the session, model, workspace, and permissions",
        needs_idle: false,
        run: status,
    },
    SlashCmd {
        name: "mcp",
        aliases: &[],
        desc: "Show MCP session status and tools, or the offline configuration",
        needs_idle: false,
        run: |app, args| {
            if !args.is_empty() {
                app.note("Usage: /mcp".into());
                return;
            }
            app.request = Some(Request::McpStatus);
        },
    },
    SlashCmd {
        name: "jobs",
        aliases: &[],
        desc: "List foreground shells; /jobs status ID or /jobs stop ID",
        needs_idle: false,
        run: jobs::run,
    },
    SlashCmd {
        name: "advisor",
        aliases: &[],
        desc: "Review a selected task and diff without changing your model",
        needs_idle: false,
        run: App::advisor_command,
    },
    SlashCmd {
        name: "btw",
        aliases: &[],
        desc: "Ask a temporary, tool-free side question (F6 keeps a draft)",
        needs_idle: false,
        run: App::open_side_question,
    },
    SlashCmd {
        name: "diff",
        aliases: &[],
        desc: "Review local working tree changes",
        needs_idle: false,
        run: |app, _| {
            app.modal = Some(Modal::new(Panel::Diff(super::diff::Viewer::open(
                app.cwd.clone(),
            ))));
        },
    },
    SlashCmd {
        name: "login",
        aliases: &[],
        desc: "Sign in with a subscription or API key",
        needs_idle: true,
        run: login,
    },
    SlashCmd {
        name: "usage",
        aliases: &[],
        desc: "Show plan usage and when the limits reset",
        needs_idle: false,
        run: usage,
    },
    SlashCmd {
        name: "model",
        aliases: &[],
        desc: "Pick a model and effort, or use /model provider/model",
        needs_idle: true,
        run: model::run,
    },
    SlashCmd {
        name: "effort",
        aliases: &[],
        desc: "Switch the reasoning effort",
        needs_idle: true,
        run: model::effort,
    },
    SlashCmd {
        name: "plan",
        aliases: &[],
        desc: "Plan read-only before coding; /plan cancel leaves without running",
        needs_idle: true,
        run: super::plan::run,
    },
    SlashCmd {
        name: "swarm",
        aliases: &[],
        desc: "Run multi-worker swarm with review & checks; /swarm board|status|stop|preset|role",
        needs_idle: false,
        run: App::run_swarm_slash,
    },
    SlashCmd {
        name: "init",
        aliases: &[],
        desc: "Create an AGENTS.md guide for this workspace",
        needs_idle: true,
        run: init::run,
    },
    SlashCmd {
        name: "learn",
        aliases: &[],
        desc: "Review a reusable lesson before saving a rule or skill",
        needs_idle: true,
        run: learn::run,
    },
    SlashCmd {
        name: "compact",
        aliases: &[],
        desc: "Compact the conversation to free up context",
        needs_idle: true,
        run: compact::run,
    },
    SlashCmd {
        name: "copy",
        aliases: &[],
        desc: "Copy the last response to the clipboard",
        needs_idle: true,
        run: copy::run,
    },
    SlashCmd {
        name: "edit",
        aliases: &[],
        desc: "Edit the prompt in $VISUAL or $EDITOR",
        needs_idle: true,
        run: edit,
    },
    SlashCmd {
        name: "clear",
        aliases: &[],
        desc: "Clear the screen and start a new chat",
        needs_idle: true,
        run: clear,
    },
    SlashCmd {
        name: "archive",
        aliases: &[],
        desc: "Archive an idle session in this workspace",
        needs_idle: true,
        run: |app, _| app.request = Some(Request::Archive),
    },
    SlashCmd {
        name: "restore",
        aliases: &[],
        desc: "Bring an archived session back to /resume",
        needs_idle: true,
        run: |app, _| app.request = Some(Request::Restore),
    },
    SlashCmd {
        name: "resume",
        aliases: &[],
        desc: "Reopen a past session in this workspace",
        needs_idle: true,
        run: resume,
    },
    SlashCmd {
        name: "rewind",
        aliases: &[],
        desc: "Fork before a past prompt; /rewind files previews local checkpoints",
        needs_idle: true,
        run: super::rewind::open,
    },
    SlashCmd {
        name: "fork",
        aliases: &[],
        desc: "Continue in a copy of this session",
        needs_idle: true,
        run: fork,
    },
    SlashCmd {
        name: "rename",
        aliases: &[],
        desc: "Name this session so /resume can find it",
        needs_idle: false,
        run: rename::run,
    },
    SlashCmd {
        name: "exit",
        aliases: &["quit"],
        desc: "Quit Oh My Sakana",
        needs_idle: false,
        run: exit,
    },
];

impl App {
    /// Run the command called `name`, or hint when it is unknown.
    pub(super) fn run_slash(&mut self, name: &str, args: &str) {
        let Some(cmd) = self
            .commands
            .builtins()
            .find(|c| c.names().any(|n| n == name))
        else {
            self.note(format!("· Unknown command /{name} — try /help"));
            return;
        };
        if let Some(message) = &self.provider_blocked {
            let can_run = matches!(
                cmd.name,
                "login"
                    | "model"
                    | "resume"
                    | "rewind"
                    | "help"
                    | "status"
                    | "verbosity"
                    | "jobs"
                    | "diff"
                    | "mcp"
                    | "advisor"
                    | "btw"
                    | "swarm"
                    | "exit"
            ) || (cmd.name == "effort" && self.can_retry_chatgpt_effort());
            if !can_run {
                self.note(format!("· {message}"));
                return;
            }
        }
        if self.signed_out()
            && matches!(
                cmd.name,
                "usage" | "effort" | "plan" | "init" | "learn" | "compact"
            )
        {
            self.note(super::LOGIN_HINT.into());
            return;
        }
        if cmd.needs_idle && self.is_busy() {
            self.note(BUSY.to_string());
            return;
        }
        if self.guard_swarm_slash(cmd.name, args) {
            return;
        }
        if self.planning.is_some()
            && !matches!(
                cmd.name,
                "plan"
                    | "help"
                    | "status"
                    | "verbosity"
                    | "jobs"
                    | "diff"
                    | "mcp"
                    | "btw"
                    | "swarm"
                    | "copy"
                    | "exit"
            )
        {
            self.note(format!(
                "· /{name} is unavailable in Plan mode. Use /plan cancel first."
            ));
            return;
        }
        (cmd.run)(self, args);
    }
}

/// Find a middleware command unless a built-in command or alias owns its name.
pub(super) fn extension_command<'a>(name: &str, commands: &'a Commands) -> Option<&'a ExtCmd> {
    if commands
        .builtins()
        .any(|command| command.names().any(|builtin| builtin == name))
    {
        return None;
    }
    commands
        .extensions
        .iter()
        .find(|command| command.name == name)
}

/// `/help`: the rows are painted from the registry at render time.
fn help(app: &mut App, _args: &str) {
    app.modal = Some(Modal::new(Panel::Help(app.commands.clone())));
}

fn login(app: &mut App, args: &str) {
    if !matches!(args, "" | "chatgpt" | "renew") {
        app.note("Usage: /login [chatgpt|renew]".into());
    } else if args.is_empty() {
        app.request = Some(Request::LoginPicker);
    } else {
        app.request = Some(Request::Login {
            renew: args == "renew",
        });
    }
}

fn status(app: &mut App, _args: &str) {
    app.modal = Some(Modal::new(Panel::Status(StatusInfo {
        model: app.model.clone(),
        effort: app.effort.clone(),
        session: transcript::short_id(&app.session_id),
        name: crate::sessions::read_name(&app.store, &app.session_id),
        workspace: app.cwd_label.clone(),
        mode: app.display_mode(),
        allow_network: app.allow_network && app.planning.is_none(),
        web_search: app.web_search && app.planning.is_none(),
        running: app.is_busy(),
    })));
}

/// `/usage`: the quota comes from the provider, so `tui::run` fetches it and
/// the panel fills when the answer lands.
fn usage(app: &mut App, _args: &str) {
    app.modal = Some(Modal::new(Panel::Usage(None)));
    app.request = Some(Request::Usage);
}

/// `/clear`, with Codex semantics: the transcript drops to the banner, the
/// context gate resets with the conversation, and `tui::run` hard-clears the
/// terminal and spawns a new chat.
fn clear(app: &mut App, _args: &str) {
    app.reset_transcript();
    app.request = Some(Request::Clear);
}

/// `/edit`: the editor takes over the terminal, so `tui::run` suspends the
/// TUI and opens it, seeded with `args`.
fn edit(app: &mut App, args: &str) {
    app.request = Some(Request::Edit(args.to_string()));
}

/// `/resume`: the session selector owns the screen, so `tui::run` runs it.
fn resume(app: &mut App, _args: &str) {
    app.request = Some(Request::Resume);
}

/// `/fork`: the copy needs a respawn onto the new session, so `tui::run`
/// makes it.
fn fork(app: &mut App, _args: &str) {
    if app.has_turns {
        app.request = Some(Request::Fork);
    } else {
        app.note("· Nothing to fork yet".to_string());
    }
}

fn exit(app: &mut App, _args: &str) {
    app.should_quit = true;
}

/// Parse a composer line into a slash command name and its argument.
///
/// Returns the lowercased command name, plus whatever followed it with the
/// surrounding whitespace trimmed. A bare `/`, or `/` followed by a space (the
/// start of a path or a fraction the user is describing), is left as normal
/// input and yields `None`. So is a name containing `/`: that is a path, such
/// as the one a terminal pastes when a file is dropped on it.
///
/// The argument is kept VERBATIM apart from that trim: `/rename` takes a name
/// with spaces in it, and splitting it into words would be the wrong shape for
/// every command that ever wants a sentence.
pub(super) fn parse(line: &str) -> Option<(String, String)> {
    let rest = line.strip_prefix('/')?;
    let name_end = rest.find(char::is_whitespace).unwrap_or(rest.len());
    let name = &rest[..name_end];
    (!name.is_empty() && !name.contains('/')).then(|| {
        (
            name.to_ascii_lowercase(),
            rest[name_end..].trim().to_string(),
        )
    })
}

/// The command token being typed: the text after `/`, before any whitespace.
///
/// Returns `None` when `buffer` is not a slash line. An empty token (a
/// freshly-typed `/`) is `Some("")`, which matches every command.
fn token(buffer: &str) -> Option<&str> {
    let rest = buffer.strip_prefix('/')?;
    Some(rest.split_whitespace().next().unwrap_or(""))
}

/// The commands with a name or alias beginning with `token`,
/// case-insensitively.
///
/// An empty token matches everything.
fn filter<'a>(token: &str, ext_cmds: &'a Commands) -> Vec<PaletteCommand<'a>> {
    let t = token.to_ascii_lowercase();
    let mut commands: Vec<_> = ext_cmds.builtins().map(PaletteCommand::Builtin).collect();
    commands.extend(
        ext_cmds
            .extensions
            .iter()
            .filter(|command| extension_command(&command.name, ext_cmds).is_some())
            .map(PaletteCommand::Middleware),
    );
    commands
        .into_iter()
        .filter(|command| command.matches(&t))
        .collect()
}

/// Whether the palette should be shown for `buffer`.
///
/// The palette opens for a single-line slash buffer whose token still has no
/// argument and matches at least one command. Once the user types a space
/// after the command (starting an argument), it dismisses so it never sits
/// painted over the transcript while a value is typed.
pub(super) fn is_open(buffer: &str, ext_cmds: &Commands) -> bool {
    if buffer.contains('\n') {
        return false;
    }
    match buffer.strip_prefix('/') {
        Some(rest) if !rest.contains(char::is_whitespace) => !filter(rest, ext_cmds).is_empty(),
        _ => false,
    }
}

/// Render the palette rows for `buffer`, highlighting the `selected` match.
///
/// Returns one line per matching command, the selected row marked with the
/// fish and the only bright, bold one. Empty when the buffer is
/// not an open palette. Frameless — the rows sit directly above the composer.
pub(super) fn render(buffer: &str, selected: usize, ext_cmds: &Commands) -> Vec<Line<'static>> {
    if !is_open(buffer, ext_cmds) {
        return Vec::new();
    }
    let token = token(buffer).unwrap_or("");
    let matches = filter(token, ext_cmds);
    let sel = selected.min(matches.len().saturating_sub(1));
    let name_w = matches
        .iter()
        .map(|command| command.name().len())
        .max()
        .unwrap_or(6);

    matches
        .iter()
        .enumerate()
        .map(|(i, c)| {
            // A name is one color, slash included — the brand's red is for
            // the fish, not for words. The selected row is the marked, bold,
            // bright one — it reads without color — and the rest sink a step.
            let selected = i == sel;
            Line::from(vec![
                ui::marker(selected),
                Span::styled(
                    format!("/{:<width$}", c.name(), width = name_w + 1),
                    ui::name_style(selected),
                ),
                Span::styled(format!("  {}", c.summary()), ui::desc_style(selected)),
            ])
        })
        .collect()
}

/// The number of commands currently matching `buffer`'s token (0 when closed).
///
/// Used by the app to clamp the palette selection index.
pub(super) fn match_count(buffer: &str, ext_cmds: &Commands) -> usize {
    if is_open(buffer, ext_cmds) {
        filter(token(buffer).unwrap_or(""), ext_cmds).len()
    } else {
        0
    }
}

/// The name of the `selected` matching command for `buffer`, if the palette is
/// open.
pub(super) fn selected_name(buffer: &str, selected: usize, ext_cmds: &Commands) -> Option<String> {
    if !is_open(buffer, ext_cmds) {
        return None;
    }
    let matches = filter(token(buffer)?, ext_cmds);
    matches
        .get(selected.min(matches.len().saturating_sub(1)))
        .map(|command| command.name().to_string())
}

#[cfg(test)]
mod tests {
    use super::super::op::{Operation, TurnState};
    use super::super::test_support::mk;
    use super::*;

    fn middleware_command(name: &str) -> ExtCmd {
        ExtCmd {
            module_id: "@test/commands".to_string(),
            name: name.to_string(),
            descriptions: std::collections::HashMap::from([(String::new(), format!("Run {name}"))]),
        }
    }

    #[test]
    fn parses_the_command_name() {
        let name = |line: &str| parse(line).map(|(name, _)| name);
        assert_eq!(name("/help").as_deref(), Some("help"));
        assert_eq!(name("/CLEAR  ").as_deref(), Some("clear"), "lowercased");
        assert_eq!(name("/resume abc123").as_deref(), Some("resume"));

        // The argument comes back whole, spaces and all — a name is a phrase,
        // not a word.
        let args = |line: &str| parse(line).map(|(_, args)| args);
        assert_eq!(
            args("/rename the flaky hunt").as_deref(),
            Some("the flaky hunt")
        );
        assert_eq!(args("/rename   padded  ").as_deref(), Some("padded"));
        assert_eq!(args("/help").as_deref(), Some(""));
    }

    #[test]
    fn non_slash_lines_are_not_commands() {
        assert!(parse("hello").is_none());
        assert!(parse("").is_none());
        // A bare slash or slash-space is normal input (a path, a fraction).
        assert!(parse("/").is_none());
        assert!(parse("/ and/or").is_none());
        // A dropped file arrives as its absolute path.
        assert!(parse("/Users/me/notes.txt").is_none());
        assert!(parse("/Users/me/notes.txt summarize this").is_none());
    }

    /// The last notice line in the transcript.
    fn last_note(app: &App) -> &str {
        match app.transcript.blocks().last() {
            Some(Block::Raw(text)) => text,
            _ => "",
        }
    }

    #[tokio::test]
    async fn unknown_commands_hint_instead_of_running() {
        let mut app = mk();
        app.run_slash("nope", "");
        assert!(last_note(&app).contains("Unknown command /nope"));
    }

    /// Gated commands must leave an in-flight turn undisturbed.
    #[tokio::test]
    async fn gated_commands_wait_for_an_idle_session() {
        let gated: Vec<_> = COMMANDS
            .iter()
            .filter(|c| c.needs_idle)
            .map(|c| c.name)
            .collect();
        assert_eq!(
            gated,
            [
                "login", "model", "effort", "plan", "init", "learn", "compact", "copy", "edit",
                "clear", "archive", "restore", "resume", "rewind", "fork"
            ]
        );

        for name in gated {
            let mut app = mk();
            app.op = Operation::Turn(TurnState::new("t".into()));
            app.run_slash(name, "");
            assert_eq!(last_note(&app), BUSY, "/{name}");
            assert!(app.modal.is_none() && app.request.is_none(), "/{name}");
            assert!(matches!(app.op, Operation::Turn(_)), "/{name}");
        }
    }

    #[tokio::test]
    async fn an_alias_runs_its_command_and_brings_up_its_palette_row() {
        let mut app = mk();
        app.run_slash("quit", "");
        assert!(app.should_quit);
        assert_eq!(
            selected_name("/q", 0, &Commands::default()).as_deref(),
            Some("exit")
        );
        assert_eq!(
            selected_name("/quit", 0, &Commands::default()).as_deref(),
            Some("exit")
        );
        // The row is the command's own, with the alias in its description.
        let row: String = render("/q", 0, &Commands::default())[0]
            .spans
            .iter()
            .map(|s| s.content.as_ref())
            .collect();
        assert!(row.contains("/exit") && row.contains("(alias: /quit)"));
    }

    #[test]
    fn palette_opens_for_matching_slash_tokens_only() {
        // Bare `/` matches everything.
        assert!(is_open("/", &Commands::default()));
        assert_eq!(match_count("/", &Commands::default()), COMMANDS.len());
        // A prefix filters.
        assert!(is_open("/cl", &Commands::default()));
        assert_eq!(filter("cl", &Commands::default()).len(), 1);
        assert_eq!(filter("cl", &Commands::default())[0].name(), "clear");
        // Closed cases: not a slash line, has an argument, no match, multiline.
        assert!(!is_open("hello", &Commands::default()));
        assert!(!is_open("/clear ", &Commands::default()));
        assert!(!is_open("/zzz", &Commands::default()));
        assert!(!is_open("/help\nx", &Commands::default()));
    }

    #[test]
    fn middleware_commands_join_the_palette_but_do_not_shadow_builtins() {
        let commands = Commands {
            extensions: vec![middleware_command("deploy"), middleware_command("help")],
            ..Default::default()
        };
        assert!(is_open("/dep", &commands));
        assert_eq!(
            selected_name("/dep", 0, &commands).as_deref(),
            Some("deploy")
        );
        let rows = render("/dep", 0, &commands);
        let row: String = rows[0]
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect();
        assert!(row.contains("/deploy") && row.contains("Run deploy"));

        assert!(extension_command("deploy", &commands).is_some());
        assert!(extension_command("help", &commands).is_none());
        assert!(
            extension_command("quit", &commands).is_none(),
            "aliases are built-ins too"
        );
        assert_eq!(
            match_count("/hel", &commands),
            1,
            "the built-in remains the only /help row"
        );
    }

    #[test]
    fn render_marks_the_selected_row_and_selected_name_tracks_it() {
        // `/` lists all; row 1 is the second command.
        let rows = render("/", 1, &Commands::default());
        assert_eq!(rows.len(), COMMANDS.len());
        let flat: String = rows[1].spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(flat.contains(ui::MARKER), "selected row carries the fish");
        assert_eq!(
            selected_name("/", 1, &Commands::default()).as_deref(),
            Some(COMMANDS[1].name)
        );
        // Without color the selected row still stands out: its whole name,
        // slash included, is bold, and no other row's is.
        use super::super::super::theme;
        use ratatui::style::Modifier;
        let bold_name = |row: &Line| row.spans[1].style.add_modifier.contains(Modifier::BOLD);
        assert!(rows
            .iter()
            .enumerate()
            .all(|(i, row)| bold_name(row) == (i == 1)));
        // Red is the fish's alone, and only the selected row is bright: its
        // name (slash included) and description are ink; every other row
        // sinks a step — a muted name, a dim description.
        let fg = |row: &Line| -> Vec<_> { row.spans.iter().map(|s| s.style.fg).collect() };
        let ink = Some(theme::ink());
        let (muted, dim) = (Some(theme::muted()), Some(theme::dim()));
        assert_eq!(fg(&rows[1]), [Some(theme::brand()), ink, ink]);
        for (i, row) in rows.iter().enumerate().filter(|(i, _)| *i != 1) {
            assert_eq!(fg(row)[1..], [muted, dim], "row {i}");
        }
        // A closed buffer renders nothing and has no selection.
        assert!(render("hello", 0, &Commands::default()).is_empty());
        assert_eq!(selected_name("hello", 0, &Commands::default()), None);
    }

    #[test]
    fn fullscreen_catalog_offers_verbosity_without_shadowing_a_classic_extension() {
        let mut catalog = Commands::default();
        assert_eq!(match_count("/verb", &catalog), 0);
        catalog.extensions.push(middleware_command("verbosity"));
        assert!(extension_command("verbosity", &catalog).is_some());
        catalog.fullscreen = true;
        assert_eq!(
            selected_name("/verb", 0, &catalog).as_deref(),
            Some("verbosity")
        );
        assert_eq!(match_count("/verb", &catalog), 1);
        assert!(extension_command("verbosity", &catalog).is_none());
    }

    #[test]
    fn registry_names_are_unique_and_nonempty() {
        let names: Vec<_> = COMMANDS.iter().flat_map(SlashCmd::names).collect();
        for (i, a) in names.iter().enumerate() {
            assert!(!a.is_empty());
            assert!(!names[i + 1..].contains(a), "/{a} is taken twice");
        }
        assert!(COMMANDS.iter().all(|c| !c.desc.is_empty()));
    }
}
