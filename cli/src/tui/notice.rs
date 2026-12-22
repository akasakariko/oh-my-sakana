//! Notices: what we tell the user unasked, such as a sandbox this host
//! cannot fully give.
//!
//! A notice is data: how serious it is, a badge label, what is the case, and
//! what that means for the user. Every notice is built in this file, so the
//! wording lives in one place; the drawing knows nothing of where one came
//! from.

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use sakanacode_core::sandbox::Warning;

use super::theme::{self, glyph};
use super::{banner, markdown, ui};

/// How serious a notice is: its mark and color.
enum Level {
    /// Something is weaker than asked for, and still runs.
    Warn,
    /// Something asked for does not run.
    Error,
}

impl Level {
    fn mark(&self) -> (&'static str, Color) {
        match self {
            Self::Warn => (glyph::WARN, theme::warn()),
            Self::Error => (glyph::FAIL, theme::error()),
        }
    }
}

pub struct Notice {
    level: Level,
    /// The badge: a few words, in capitals.
    label: &'static str,
    /// What is the case.
    text: String,
    /// What that means for the user.
    detail: &'static str,
}

impl Notice {
    /// What the sandbox does not give on this host. It is about the host, so
    /// it holds in any permission mode.
    pub fn sandbox(warning: Warning) -> Self {
        match warning {
            Warning::Weak(why) => Self {
                level: Level::Warn,
                label: "WEAK SANDBOX",
                text: why,
                detail: "workspace-write protection is close to full-access",
            },
            Warning::NoShell(why) => Self {
                level: Level::Error,
                label: "NO SANDBOX",
                text: why,
                detail: "shell commands are refused outside full-access",
            },
        }
    }

    /// Active user-configured host-execution exceptions in `workspace-write`.
    pub fn host_exec(commands: &[&str], deny_network: bool) -> Self {
        let has_docker = commands
            .iter()
            .any(|name| name.eq_ignore_ascii_case("docker"));
        let detail = match (has_docker, deny_network) {
            (true, true) => {
                "bypasses OS sandbox and --deny-network; docker can amount to full host control"
            }
            (true, false) => {
                "bypasses OS sandbox and network limits; docker can amount to full host control"
            }
            (false, true) => "bypasses OS sandbox and --deny-network for matched invocations",
            (false, false) => "bypasses OS sandbox and network limits for matched invocations",
        };
        Self {
            level: Level::Warn,
            label: "HOST EXEC",
            text: format!(
                "Host exceptions active in workspace-write: {}",
                commands.join(", ")
            ),
            detail,
        }
    }

    /// A filled badge, then the text over the detail. The badge is reversed,
    /// so it reads under `NO_COLOR` too.
    pub(super) fn render(&self, width: usize) -> Vec<Line<'static>> {
        let (mark, color) = self.level.mark();
        let badge = Span::styled(
            format!(" {mark} {} ", self.label),
            Style::default()
                .fg(color)
                .add_modifier(Modifier::BOLD | Modifier::REVERSED),
        );
        // The text sits beside the badge, or under it where the banner
        // stacks too.
        let beside = width >= banner::COMPACT_BELOW;
        let indent = if beside {
            ui::MARGIN.len() + badge.width() + ui::MARGIN.len()
        } else {
            ui::MARGIN.len()
        };
        let mut lines = vec![Line::from(vec![Span::raw(ui::MARGIN), badge])];
        for (i, (text, color)) in [
            (self.text.as_str(), theme::ink()),
            (self.detail, theme::muted()),
        ]
        .into_iter()
        .enumerate()
        {
            for (j, text) in markdown::wrap_words(text, width.saturating_sub(indent))
                .into_iter()
                .enumerate()
            {
                let words = Span::styled(text, Style::default().fg(color));
                if beside && i == 0 && j == 0 {
                    lines[0].spans.extend([Span::raw(ui::MARGIN), words]);
                } else {
                    lines.push(Line::from(vec![Span::raw(" ".repeat(indent)), words]));
                }
            }
        }
        lines
    }
}

// ── tests ─────────────────────────────────────────────────────────────────
// Covers the badge beside and over its text, and that no row overflows.
#[cfg(test)]
mod tests {
    use unicode_width::UnicodeWidthStr;

    use super::*;

    fn rows(width: usize, notice: &Notice) -> Vec<String> {
        let plain = |line: &Line| line.spans.iter().map(|s| s.content.as_ref()).collect();
        notice.render(width).iter().map(plain).collect()
    }

    #[test]
    fn the_notice_is_a_badge_beside_the_text_or_over_it_when_narrow() {
        let why = "/usr/bin/bwrap is not installed (install bubblewrap)";
        let weak = Notice::sandbox(Warning::Weak(why.into()));
        assert_eq!(
            rows(96, &weak),
            [
                format!("   ▲ WEAK SANDBOX   {why}"),
                "                    workspace-write protection is close to full-access".into(),
            ]
        );
        let narrow = rows(40, &weak);
        assert_eq!(narrow[0], "   ▲ WEAK SANDBOX ");

        let host = Notice::host_exec(&["docker", "gh"], true);
        let rendered = rows(120, &host);
        assert!(rendered[0].contains("HOST EXEC"), "{rendered:?}");
        assert!(rendered[0].contains("docker, gh"), "{rendered:?}");
        assert!(rendered[1].contains("--deny-network"), "{rendered:?}");
        assert!(rendered[1].contains("full host control"), "{rendered:?}");
        assert_eq!(narrow[1], "  /usr/bin/bwrap is not installed");
        assert!(narrow.iter().all(|row| row.width() <= 40), "{narrow:?}");

        let off = Notice::sandbox(Warning::NoShell("this kernel lacks Landlock".into()));
        let off = rows(96, &off);
        assert_eq!(off[0], "   ✗ NO SANDBOX   this kernel lacks Landlock");
        assert_eq!(
            off[1],
            "                  shell commands are refused outside full-access"
        );
    }
}
