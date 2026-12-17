//! `/rename` — give this session a name you can actually remember.

use super::App;

/// Set the name, clear it with an empty pair of quotes, or report the current
/// one when called bare.
///
/// Bare reports rather than clears, so a mistyped command cannot silently
/// erase a name; `/rename ""` is the deliberate way to remove one, and needs
/// the quote-stripping below to reach an empty string at all.
///
/// Unlike the commands that need an idle session this one is fine mid-turn:
/// a name is metadata beside the transcript, not part of the conversation, so
/// nothing about a running turn is disturbed by writing it.
pub(super) fn run(app: &mut App, args: &str) {
    let note = match args.trim() {
        "" => match crate::sessions::read_name(&app.store, &app.session_id) {
            Some(name) => format!("· Named {name:?}"),
            // An empty state earns its second clause: it says what to press,
            // which is the only thing missing.
            None => "· No name yet — /rename <name> sets one".to_string(),
        },
        arg => rename(app, unquote(arg)),
    };
    app.note(note);
}

/// Name the session in the shared index so `/resume` and
/// `oms resume <name>` can find this conversation by it. The note reads
/// the row back, so a session the index never got says so instead of passing
/// for renamed.
fn rename(app: &App, name: &str) -> String {
    let saved = app
        .store
        .rename(&app.session_id, name)
        .and_then(|()| app.store.get(&app.session_id));
    match saved {
        Ok(Some(row)) => match row.name {
            Some(name) => format!("· Renamed to {name:?}"),
            None => "· Name cleared".to_string(),
        },
        Ok(None) => "· Could not save the name: this session is not in the index".to_string(),
        Err(e) => format!("· Could not save the name: {e}"),
    }
}

/// Drop one matching pair of surrounding quotes.
///
/// People quote names with spaces in them because every other command line
/// they type works that way, and they expect the quotes to be the shell's
/// rather than part of the name. It also gives `/rename ""` an empty string to
/// mean by — without this the argument is two literal quote characters, and
/// there is no way to clear a name at all.
fn unquote(arg: &str) -> &str {
    for quote in ['"', '\''] {
        if let Some(inner) = arg.strip_prefix(quote).and_then(|a| a.strip_suffix(quote)) {
            return inner;
        }
    }
    arg
}

#[cfg(test)]
mod tests {
    use sakanacode_core::agent::UiKind;

    use super::super::super::op::{Operation, TurnState};
    use super::super::super::test_support::mk;
    use super::super::Block;
    use super::*;

    /// An app whose session the index knows, as a spawned one is.
    fn indexed() -> App {
        let app = mk();
        app.store
            .opened(&app.session_id, &app.cwd, &UiKind::Cli, None, None)
            .unwrap();
        app
    }

    fn name(app: &App) -> Option<String> {
        crate::sessions::read_name(&app.store, &app.session_id)
    }

    fn last_note(app: &App) -> &str {
        match app.transcript.blocks().last() {
            Some(Block::Raw(text)) => text,
            _ => "",
        }
    }

    #[tokio::test]
    async fn a_name_is_taken_verbatim() {
        let mut app = indexed();
        run(&mut app, "the flaky wasm hunt");
        assert_eq!(name(&app).as_deref(), Some("the flaky wasm hunt"));
        assert!(last_note(&app).contains("Renamed to \"the flaky wasm hunt\""));
        // Surrounding whitespace is not part of the name.
        run(&mut app, "  spaced  ");
        assert_eq!(name(&app).as_deref(), Some("spaced"));
    }

    /// Bare `/rename` reports rather than clearing: losing a name to a
    /// mistyped command would be a silent, unrecoverable edit.
    #[tokio::test]
    async fn bare_rename_reports_the_current_name() {
        let mut app = indexed();
        run(&mut app, "");
        assert!(last_note(&app).contains("No name yet"));
        run(&mut app, "kept");
        run(&mut app, "");
        assert_eq!(last_note(&app), "· Named \"kept\"");
        assert_eq!(name(&app).as_deref(), Some("kept"));
    }

    /// An empty pair of quotes clears the name — the one deliberate way to
    /// remove one. Taken verbatim it would set a two-character name instead,
    /// leaving no clearing path at all.
    #[tokio::test]
    async fn quoted_empty_clears_the_name() {
        for arg in [r#""""#, "''"] {
            let mut app = indexed();
            run(&mut app, "named");
            run(&mut app, arg);
            assert_eq!(name(&app), None, "{arg} should clear");
            assert_eq!(last_note(&app), "· Name cleared");
        }
    }

    /// Quotes around a name are the shell habit, not part of the name.
    #[test]
    fn surrounding_quotes_are_not_part_of_the_name() {
        assert_eq!(unquote(r#""the flaky hunt""#), "the flaky hunt");
        assert_eq!(unquote("'the flaky hunt'"), "the flaky hunt");
        // Only a MATCHING pair, and only one layer.
        assert_eq!(unquote(r#""unbalanced"#), r#""unbalanced"#);
        assert_eq!(unquote(r#"say "hi""#), r#"say "hi""#);
        assert_eq!(unquote("\"\"quoted\"\""), "\"quoted\"");
        // A name that is genuinely one quote character survives.
        assert_eq!(unquote("\""), "\"");
    }

    /// A name is metadata, not conversation — writing one mid-turn disturbs
    /// nothing, so it is not refused like `/model` or `/resume`.
    #[tokio::test]
    async fn renaming_works_mid_turn() {
        let mut app = indexed();
        app.op = Operation::Turn(TurnState::new("t".into()));
        app.run_slash("rename", "still fine");
        assert_eq!(name(&app).as_deref(), Some("still fine"));
    }

    /// A session the index never got says so instead of passing for renamed.
    #[tokio::test]
    async fn an_unindexed_session_reports_the_failed_save() {
        let mut app = mk();
        run(&mut app, "lost");
        assert!(last_note(&app).contains("not in the index"));
    }
}
