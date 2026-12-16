//! `/init` asks the agent for a workspace guide through the normal turn path.

use std::io::ErrorKind;

use super::App;

const PROMPT: &str = include_str!("init.md");

pub(super) fn run(app: &mut App, args: &str) {
    if !args.is_empty() {
        app.note("Usage: /init (no arguments)".into());
        return;
    }

    // Do not follow links: even a dangling symlink occupies the destination.
    match app.cwd.join("AGENTS.md").symlink_metadata() {
        Ok(_) => app.note("AGENTS.md already exists in this workspace. Nothing changed.".into()),
        Err(e) if e.kind() == ErrorKind::NotFound => {
            app.send_prompt(PROMPT.trim().into(), Default::default())
        }
        Err(e) => app.note(format!("Could not check AGENTS.md: {e}. Nothing changed.")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::app::{test_support::mk_in, Block};
    use std::fs;

    #[tokio::test]
    async fn submits_a_normal_turn_but_recalls_only_the_command() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = mk_in(dir.path().to_owned());
        app.composer.set("/init".into());
        app.submit();

        assert!(app.is_busy());
        assert!(
            matches!(app.transcript.blocks().last(), Some(Block::User(text)) if text == PROMPT.trim())
        );
        assert_eq!(app.history.prev(""), Some("/init"));
        assert_eq!(app.history.prev(""), None);
        assert!(
            !dir.path().join("AGENTS.md").exists(),
            "the CLI must not write a template"
        );
    }

    #[tokio::test]
    async fn existing_guide_is_untouched_and_skips_the_model() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("AGENTS.md");
        fs::write(&path, "local instructions").unwrap();
        let mut app = mk_in(dir.path().to_owned());
        app.run_slash("init", "");
        assert!(!app.is_busy());
        assert!(
            matches!(app.transcript.blocks().last(), Some(Block::Raw(text)) if text.contains("already exists"))
        );
        assert_eq!(fs::read_to_string(path).unwrap(), "local instructions");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dangling_link_is_not_a_missing_guide() {
        let dir = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink("missing", dir.path().join("AGENTS.md")).unwrap();
        let mut app = mk_in(dir.path().to_owned());
        app.run_slash("init", "");
        assert!(!app.is_busy());
        assert!(!dir.path().join("missing").exists());
    }

    #[tokio::test]
    async fn rejects_arguments_instead_of_taking_a_destination() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = mk_in(dir.path().to_owned());
        app.run_slash("init", "other.md");
        assert!(!app.is_busy());
        assert!(
            matches!(app.transcript.blocks().last(), Some(Block::Raw(text)) if text.contains("Usage: /init"))
        );
    }
}
