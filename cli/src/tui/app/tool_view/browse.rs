//! Viewer navigation uses the call's start sequence, not its position in a
//! filtered list. Results, folding and screen wrapping never change the data
//! searched or sent to the clipboard.
use std::borrow::Cow;
use std::collections::HashMap;

use super::super::clipboard::Delivery;
use super::super::tool::Item;
use super::ToolView;
use crate::tui::toolcard::CardStatus;

#[derive(Default)]
pub(super) struct Filters {
    pub failed: bool,
    pub running: bool,
}

impl Filters {
    pub fn label(&self) -> &'static str {
        match (self.failed, self.running) {
            (false, false) => "",
            (true, false) => "failed",
            (false, true) => "running",
            (true, true) => "failed + running",
        }
    }

    /// Keep a prompt only if at least one of its own calls is visible.
    pub fn apply<'a>(&self, items: Vec<Item<'a>>) -> Vec<Item<'a>> {
        if !self.failed && !self.running {
            return items;
        }
        let mut kept = Vec::new();
        let mut prompt = None;
        for item in items {
            if !item.is_call() {
                prompt = Some(item);
            } else if (self.failed
                && matches!(
                    item,
                    Item::Tool {
                        status: CardStatus::Error,
                        ..
                    }
                ))
                || (self.running && item.is_running())
            {
                kept.extend(prompt.take());
                kept.push(item);
            }
        }
        kept
    }
}

impl<'a> Item<'a> {
    pub(super) fn seq(&self) -> Option<usize> {
        match self {
            Self::Prompt(_) => None,
            Self::Tool { seq, .. } => Some(*seq),
        }
    }

    fn command(&self) -> Option<Cow<'a, str>> {
        let &Self::Tool { tool, args, .. } = self else {
            return None;
        };
        if matches!(tool, "bash" | "powershell") {
            if let Ok(value) = serde_json::from_str::<serde_json::Value>(args) {
                if let Some(cmd) = value
                    .get("command")
                    .or_else(|| value.get("cmd"))
                    .and_then(|v| v.as_str())
                {
                    return Some(Cow::Owned(cmd.to_owned()));
                }
            }
        }
        Some(Cow::Owned(format!("{tool} {args}")))
    }

    fn matches(&self, query: &str) -> bool {
        let Self::Tool { tool, output, .. } = self else {
            return false;
        };
        tool.to_lowercase().contains(query)
            || output.is_some_and(|text| text.to_lowercase().contains(query))
            || self
                .command()
                .is_some_and(|cmd| cmd.to_lowercase().contains(query))
    }

    pub(super) fn truncated(&self) -> bool {
        let Self::Tool {
            tool,
            output: Some(out),
            ..
        } = self
        else {
            return false;
        };
        // The recorded result is the source of truth: an ordinary folded or
        // wrapped card isn't truncated. These are OMS's capture-limit notices.
        out.starts_with("Warning: tool output truncated (original ")
            || out.ends_with("\n[truncated]")
            || out.ends_with("\n…[truncated]")
            || (*tool == "read_file"
                && out.starts_with("[read_file: lines ")
                && out.lines().skip(1).any(|line| {
                    line.strip_suffix(" bytes total]")
                        .and_then(|s| s.rsplit_once("…[line truncated; "))
                        .is_some_and(|(_, n)| {
                            !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())
                        })
                }))
    }

    pub(super) fn copy(
        &self,
        output_only: bool,
        send: impl FnOnce(&str) -> Result<Delivery, String>,
    ) -> &'static str {
        let payload = if output_only {
            let Self::Tool {
                output: Some(output),
                ..
            } = self
            else {
                return "No recorded output yet";
            };
            if output.is_empty() {
                return "Recorded output is empty";
            }
            Cow::Borrowed(*output)
        } else if let Some(command) = self.command() {
            command
        } else {
            return "No call selected";
        };
        match send(&payload) {
            Ok(Delivery::Local) if output_only && self.truncated() => {
                "Copied available output (truncated)"
            }
            Ok(Delivery::Local) if output_only => "Copied output",
            Ok(Delivery::Local) => "Copied command",
            Ok(Delivery::Terminal) if output_only && self.truncated() => {
                "Sent available output to terminal clipboard (truncated; OSC 52)"
            }
            Ok(Delivery::Terminal) => "Sent to terminal clipboard (OSC 52)",
            Err(_) => "Clipboard unavailable",
        }
    }
}

/// For a given query, only a new call or the transition from running to
/// recorded output can change whether a call matches. Never scan an
/// unchanged output again on animation ticks or n/N navigation.
#[derive(Default)]
pub(super) struct Matches {
    query: String,
    lower: String,
    by_call: HashMap<usize, (bool, bool)>,
}

impl Matches {
    fn refresh(&mut self, items: &[Item], query: &str) -> bool {
        if self.query != query {
            self.query.clear();
            self.query.push_str(query);
            self.lower = query.to_lowercase();
            self.by_call.clear();
        }
        if query.is_empty() {
            return false;
        }
        let mut any = false;
        for item in items {
            let Some(seq) = item.seq() else { continue };
            let running = item.is_running();
            let entry = self.by_call.entry(seq);
            let hit = match entry {
                std::collections::hash_map::Entry::Occupied(cached)
                    if cached.get().0 == running =>
                {
                    cached.get().1
                }
                entry => {
                    let hit = item.matches(&self.lower);
                    entry.insert_entry((running, hit));
                    hit
                }
            };
            any |= hit;
        }
        any
    }

    fn contains(&self, item: &Item) -> bool {
        item.seq()
            .is_some_and(|id| self.by_call.get(&id).is_some_and(|&(_, hit)| hit))
    }
}

impl ToolView {
    /// Preserve an existing visible call; if it disappeared choose the next
    /// visible start, or the last one. On opening, start at the latest.
    pub(super) fn reconcile(&mut self, items: &[Item]) {
        let mut ids = items.iter().filter_map(Item::seq);
        let id = self
            .selected
            .and_then(|at| ids.clone().find(|id| *id >= at))
            .or_else(|| ids.next_back());
        if id != self.selected {
            self.select(id);
        }
    }

    pub(super) fn select(&mut self, id: Option<usize>) {
        self.selected = id;
        self.folded = None;
        self.paged = false;
        self.tail = false;
    }

    /// Refresh the indicator without moving the reader. A result may arrive
    /// (or leave a status filter) between any two keyboard events.
    pub(super) fn refresh_search(&mut self, items: &[Item]) {
        let hit = self.matches.refresh(items, &self.query);
        self.no_match = !self.query.is_empty() && !hit;
    }

    /// Only an explicit search/navigation key changes selection. Search
    /// wraps once; include the current call when editing the query.
    pub(super) fn find(&mut self, items: &[Item], backwards: bool, include: bool) {
        self.refresh_search(items);
        if self.query.is_empty() || self.no_match {
            return;
        }
        let calls: Vec<_> = items.iter().filter(|i| i.is_call()).collect();
        let pos = calls
            .iter()
            .position(|i| i.seq() == self.selected)
            .unwrap_or(0);
        for step in 0..calls.len() {
            let offset = step + usize::from(!include);
            let index = if backwards {
                pos + calls.len() - offset
            } else {
                pos + offset
            } % calls.len();
            if self.matches.contains(calls[index]) {
                self.select(calls[index].seq());
                return;
            }
        }
    }
}
