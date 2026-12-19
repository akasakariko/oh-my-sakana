//! Only fixed loader paths, with no-follow reads, a bounded before-image,
//! and an atomic, policy-checked update after review.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::{ErrorKind, Read as _};
use std::path::{Path, PathBuf};

use anyhow::{ensure, Context, Result};

use super::{safe, validate, Lesson};
use crate::pathutils::{open_nofollow, open_parent_nofollow};
use crate::policy::Policy;

const RULES: &str = "AGENTS.md";
// Discovery order of @sakana/skills_loader, highest precedence first.
const DIRS: [&str; 2] = [".agents/skills", ".sakana/skills"];
const MAX_BYTES: usize = 64 * 1024;

fn valid_name(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && !matches!(id, "learn" | "goal")
        && id.split('-').all(|word| {
            !word.is_empty()
                && word
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        })
        && safe(id)
}

fn read(policy: &Policy, path: &Path) -> Result<Option<String>> {
    ensure!(
        policy.check_read(path),
        "Reading the target is not permitted."
    );
    let file = match open_nofollow(path) {
        Ok(f) => f,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(_) => anyhow::bail!("Cannot safely open the target; check for links or non-files."),
    };
    let mut text = String::new();
    file.take((MAX_BYTES + 1) as u64)
        .read_to_string(&mut text)?;
    ensure!(text.len() <= MAX_BYTES, "Target is too large for /learn.");
    Ok(Some(text))
}

pub(super) struct Scope {
    root: PathBuf,
    global: bool,
}

impl Scope {
    pub(super) fn new(cwd: &Path, global: bool) -> Result<Self> {
        let root = if global {
            dirs::home_dir().context("No home directory available.")?
        } else {
            cwd.to_owned()
        };
        ensure!(
            root.is_absolute(),
            "Expected an absolute working directory."
        );
        Ok(Self { root, global })
    }

    // Limit both work and disclosure. Do not give the model arbitrary file
    // access, directory listings outside the skill roots, or entire repos.
    pub(super) fn catalog(&self, policy: &Policy) -> BTreeMap<String, String> {
        let mut out = BTreeMap::new();
        let mut budget = 10_000;
        let mut add = |name: String, path: &Path| {
            if budget > 0 && safe(&name) {
                if let Ok(Some(text)) = read(policy, path) {
                    if safe(&text.replace("\r\n", "\n")) {
                        let excerpt = text.chars().take(budget.min(3000)).collect::<String>();
                        budget -= excerpt.chars().count();
                        out.entry(name).or_insert(excerpt);
                    }
                }
            }
        };
        if !self.global {
            add(RULES.to_owned(), &self.root.join(RULES));
        }
        for dir in DIRS {
            let base = self.root.join(dir);
            if !policy.check_read(&base) {
                continue;
            }
            let Ok((parent, _)) = open_parent_nofollow(&base, Path::new("SKILL.md"), false) else {
                continue;
            };
            let Ok(entries) = parent.entries() else {
                continue;
            };
            for entry in entries.take(64).flatten() {
                let Ok(name) = entry.file_name().into_string() else {
                    continue;
                };
                if valid_name(&name) {
                    add(name.clone(), &base.join(name).join("SKILL.md"));
                }
            }
        }
        out
    }

    fn skill(&self, policy: &Policy, name: &str) -> Result<(PathBuf, Option<String>)> {
        ensure!(valid_name(name), "Invalid skill name.");
        let skill = Path::new(name).join("SKILL.md");
        for dir in DIRS {
            let rel = Path::new(dir).join(&skill);
            if let Some(old) = read(policy, &self.root.join(&rel))? {
                return Ok((rel, Some(old)));
            }
        }
        Ok((Path::new(DIRS[0]).join(skill), None))
    }

    pub(super) fn review(self, policy: &Policy, lesson: Lesson) -> Result<Option<Proposal>> {
        let (kind, reason, rel, before, addition, replace) = match &lesson {
            Lesson::None => return Ok(None),
            Lesson::Rule {
                reason,
                text,
                replace,
            } => {
                ensure!(
                    !self.global,
                    "Sakana loads project rules only. No global rule was written."
                );
                validate(text, 1024)?;
                ensure!(!text.contains('\n'), "Expected one rule.");
                let old = read(policy, &self.root.join(RULES))?;
                let rule = text.trim().trim_start_matches("- ").trim();
                validate(rule, 1024)?;
                (
                    "Rule",
                    reason,
                    PathBuf::from(RULES),
                    old,
                    format!("- {rule}"),
                    replace,
                )
            }
            Lesson::Skill {
                name,
                description,
                reason,
                text,
                replace,
            } => {
                validate(description, 256)?;
                validate(text, 4096)?;
                ensure!(
                    !description.contains('\n'),
                    "Expected a one-line description."
                );
                let (rel, old) = self.skill(policy, name)?;
                let body = if old.is_some() {
                    text.trim().to_owned()
                } else {
                    let desc = serde_json::to_string(description)?;
                    format!(
                        "---\nname: {name}\ndescription: {desc}\n---\n\n{}",
                        text.trim()
                    )
                };
                ("Skill", reason, rel, old, body, replace)
            }
        };
        validate(reason, 512)?;
        ensure!(!reason.contains('\n'), "Expected a one-line reason.");
        let old = before.as_deref().unwrap_or_default();
        ensure!(
            safe(&old.replace("\r\n", "\n")),
            "Target contains sensitive or hidden text."
        );
        let first = if kind == "Skill" && before.is_some() {
            // Never edit metadata, including the skill's invocation policy.
            let mut lines = old.lines();
            ensure!(lines.next() == Some("---"), "Missing skill frontmatter.");
            lines
                .position(|line| line == "---")
                .context("Invalid skill frontmatter.")?
                + 2
        } else {
            0
        };
        let Some((after, diff)) = change(old, &addition, replace.as_deref(), first)? else {
            return Ok(None);
        };
        ensure!(after.len() <= MAX_BYTES, "Updated file would be too large.");
        let scope = if self.global { "global (~)" } else { "project" };
        let action = if before.is_some() { "Update" } else { "Create" };
        let summary = format!(
            "learning_proposal.md | {kind} | {scope}\nWhy: {reason}\n{action} {}",
            rel.display()
        );
        Ok(Some(Proposal {
            path: self.root.join(&rel),
            relative: rel,
            global: self.global,
            before,
            after,
            summary,
            diff,
            id: format!("{:08x}", rand::random::<u32>()),
            lesson,
        }))
    }
}

// A single append or a unique whole-line replacement. Never rewrite the
// rest of a document to make an edit; preserve CRLF and trailing whitespace.
fn change(
    old: &str,
    add: &str,
    replace: Option<&str>,
    first: usize,
) -> Result<Option<(String, String)>> {
    let nl = if old.contains("\r\n") { "\r\n" } else { "\n" };
    let added = add.replace('\n', nl);
    if old
        .lines()
        .skip(first)
        .any(|line| line.trim() == add.trim())
        || (add.contains('\n') && old.contains(&added))
    {
        return Ok(None);
    }
    let mut diff = String::new();
    let mut after = old.to_owned();
    if let Some(line) = replace {
        validate(line, 1024)?;
        ensure!(!line.contains('\n'), "Expected a single line to replace.");
        let mut matches = old
            .lines()
            .enumerate()
            .skip(first)
            .filter(|(_, s)| *s == line);
        let (idx, _) = matches
            .next()
            .context("No matching line. Ask for a new proposal.")?;
        ensure!(
            matches.next().is_none(),
            "Ambiguous line. Ask for a new proposal."
        );
        let start: usize = old.split_inclusive('\n').take(idx).map(str::len).sum();
        after.replace_range(start..start + line.len(), &added);
        writeln!(diff, "@@ line {} @@\n-{line}", idx + 1)?;
    } else {
        writeln!(diff, "@@ append at line {} @@", old.lines().count() + 1)?;
        if !old.is_empty() && !old.ends_with('\n') {
            after.push_str(nl);
            writeln!(diff, "(terminate previous line)")?;
        }
        after.push_str(&added);
        after.push_str(nl);
    }
    for line in add.lines() {
        writeln!(diff, "+{line}")?;
    }
    Ok(Some((after, diff)))
}

/// A single proposed, immutable edit, never serialized into session history.
pub struct Proposal {
    path: PathBuf,
    relative: PathBuf,
    global: bool,
    before: Option<String>,
    after: String,
    summary: String,
    diff: String,
    id: String,
    pub(super) lesson: Lesson,
}

impl Proposal {
    pub fn global(&self) -> bool {
        self.global
    }

    pub fn preview(&self, policy: &Policy) -> String {
        let next = if policy.check_write(&self.path) {
            format!("Apply: /learn approve {}", self.id)
        } else {
            "Preview only: this session cannot write the target. Apply manually if wanted."
                .to_owned()
        };
        format!(
            "{}\n{}{next}\nRevise: /learn revise <feedback> | Discard: /learn reject",
            self.summary, self.diff
        )
    }

    /// Consume the draft, rechecking the *current* policy and the exact base
    /// text. Nothing the model returns can trigger this call.
    pub fn approve(self, id: &str, policy: &Policy) -> Result<()> {
        self.apply(id, policy)
    }

    /// Use exactly the same approval gate, then retain the already reviewed
    /// images in memory. Never checkpoint global files or failed writes.
    pub fn approve_with_checkpoint(
        self,
        id: &str,
        policy: &Policy,
    ) -> Result<Option<ProjectCheckpoint>> {
        self.apply(id, policy)?;
        if self.global {
            return Ok(None);
        }
        Ok(Some(ProjectCheckpoint {
            path: self.path,
            relative: self.relative,
            before: self.before,
            after: self.after,
            diff: self.diff,
        }))
    }

    fn apply(&self, id: &str, policy: &Policy) -> Result<()> {
        ensure!(
            id == self.id,
            "Approval ID does not match; request a new proposal."
        );
        ensure!(
            policy.check_write(&self.path),
            "This session cannot write the target."
        );
        ensure!(
            read(policy, &self.path)? == self.before,
            "Target changed; request a new proposal."
        );
        policy
            .confined_write_nofollow(&self.path, self.after.as_bytes())
            .map_err(|_| anyhow::anyhow!("The approved edit could not be safely applied."))
    }
}

/// An approved local /learn edit. Checkpoint capture adds no provider
/// request or persisted record. There is no restore API.
pub struct ProjectCheckpoint {
    path: PathBuf,
    relative: PathBuf,
    before: Option<String>,
    after: String,
    diff: String,
}

impl ProjectCheckpoint {
    /// Report byte equality, not authorship, metadata changes or whether
    /// intermediate changes occurred. Never print newly encountered content.
    pub fn preview(&self, cwd: &Path, policy: &Policy) -> String {
        if cwd.join(&self.relative) != self.path || !policy.check_read(&self.path) {
            return "Checkpoint unavailable in this workspace or permission mode.".into();
        }

        let status = match read(policy, &self.path) {
            Ok(Some(current)) if current == self.after => "Current bytes match the approved edit.",
            Ok(Some(_)) => "Current bytes differ from the approved edit; leave them untouched.",
            Ok(None) => "The target is now missing.",
            Err(_) => {
                return "Cannot safely compare the checkpoint target; nothing was changed.".into()
            }
        };
        let original = self.before.as_ref().map_or_else(
            || "did not exist".to_owned(),
            |text| format!("{} bytes", text.len()),
        );
        format!(
            "Last approved project /learn edit: {}\n{status}\nReviewed base: {original}; written: {} bytes.\nRecorded change (read only):\n{}",
            self.relative.display(), self.after.len(), self.diff.trim_end_matches('\n')
        )
    }
}

#[cfg(test)]
mod checkpoint_scope_tests {
    use super::*;

    #[test]
    fn an_approved_global_lesson_is_never_checkpointed() {
        // A throwaway scope, never the real home directory.
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let policy = Policy::full_access();
        let proposal = Scope {
            root: root.clone(),
            global: true,
        }
        .review(
            &policy,
            Lesson::Skill {
                name: "test-guide".into(),
                description: "Review the test steps".into(),
                reason: "Keep the steps consistent".into(),
                text: "Use the example runner".into(),
                replace: None,
            },
        )
        .unwrap()
        .unwrap();
        let code = proposal.id.clone();
        assert!(proposal
            .approve_with_checkpoint(&code, &policy)
            .unwrap()
            .is_none());
        assert!(root.join(".agents/skills/test-guide/SKILL.md").is_file());
    }
}
