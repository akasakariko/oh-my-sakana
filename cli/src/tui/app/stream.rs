//! The streaming reply: one owner for accumulation, incremental commit, and
//! finalize reconciliation.
//!
//! The state machine is small but easy to smear across event arms — a tail
//! not yet committed, a prefix already committed at block boundaries, and a
//! pause flag for retries that replay from the start. Holding all three here
//! keeps the event fold a thin translation layer, the way [`Composer`] owns
//! input and [`fish::Swim`] owns the swim.
//!
//! [`Composer`]: super::composer::Composer
//! [`fish::Swim`]: crate::tui::fish::Swim

use super::super::markdown;

/// The in-flight assistant reply.
#[derive(Default)]
pub(super) struct Streamer {
    /// Streamed text not yet committed — the live window's content.
    pub(super) live: String,
    /// Streamed text ALREADY committed to the transcript mid-stream (at
    /// blank-line boundaries). Finalize commits only what follows it, so
    /// nothing lands twice.
    prefix: String,
    // A discardable attempt may be rendered live but can never manufacture
    // a transcript paragraph or /copy result. The settled message owns both.
    rule_draft: bool,
    /// Incremental boundary scanner — each delta scans only its own bytes.
    scanner: markdown::BoundaryScanner,
}

impl Streamer {
    /// Absorb a delta. Returns a finished chunk ready to commit when a safe
    /// boundary appeared (see [`markdown::BoundaryScanner`]) — the chunk
    /// renders identically now or as part of the full text later.
    pub(super) fn push(&mut self, delta: &str) -> Option<String> {
        self.live.push_str(delta);
        let boundary = self.scanner.scan(&self.live);
        if boundary == 0 {
            return None;
        }
        let chunk: String = self.live.drain(..boundary).collect();
        self.scanner.consumed(boundary);
        self.prefix.push_str(&chunk);
        let block = chunk.trim().to_string();
        (!block.is_empty()).then_some(block)
    }

    pub(super) fn preview_rule_delta(&mut self, delta: &str) {
        self.rule_draft = true;
        self.live.push_str(delta);
    }

    pub(super) const fn is_rule_draft(&self) -> bool {
        self.rule_draft
    }

    /// Close the paragraph in flight: something that is not text (a web
    /// search) comes next in the reply. Returns the text to commit ahead of
    /// it; finalize then treats it as committed, like any earlier chunk.
    pub(super) fn seal(&mut self) -> Option<String> {
        if self.rule_draft {
            return None;
        }
        let chunk = std::mem::take(&mut self.live);
        // The scanner's offsets refer to the drained text.
        self.scanner = markdown::BoundaryScanner::default();
        self.prefix.push_str(&chunk);
        let block = chunk.trim().to_string();
        (!block.is_empty()).then_some(block)
    }

    /// The whole reply as the model wrote it: the final message's `text`, or
    /// what streamed when it carries none (the fallback
    /// [`Streamer::finalize`] takes). `/copy` reads this; committed blocks
    /// are trimmed per paragraph and split around a web search.
    pub(super) fn whole(&self, text: &str) -> String {
        if !self.rule_draft && text.trim().is_empty() {
            format!("{}{}", self.prefix, self.live)
        } else {
            text.to_owned()
        }
    }

    /// Close the segment against the canonical text and reset.
    ///
    /// An empty `text` falls back to what streamed (e.g. a middleware
    /// rewrote the reply away) so on-screen text is never silently
    /// discarded; `TurnComplete` without a final message passes empty for
    /// the same reason. Returns the not-yet-committed remainder. A rewrite
    /// that no longer starts with the committed prefix returns in full —
    /// visible duplication beats silent loss.
    pub(super) fn finalize(&mut self, text: String) -> Option<String> {
        let remainder = if self.rule_draft {
            // Including error/abort with no accepted message: never promote
            // the live tail or a complete paragraph from a rejected attempt.
            text
        } else if text.trim().is_empty() {
            // The canonical text is prefix + live, and the prefix is already
            // committed — the remainder IS the live tail, no rebuild needed.
            std::mem::take(&mut self.live)
        } else {
            text.strip_prefix(self.prefix.as_str())
                .map(str::to_string)
                .unwrap_or(text)
        };
        self.reset();
        let remainder = remainder.trim().to_string();
        (!remainder.is_empty()).then_some(remainder)
    }

    /// A stream retry replays from the start: drop the partial tail and
    /// FORGET the committed prefix — the retry is a new attempt whose text
    /// may differ, and it commits fresh from its own start. Returns whether
    /// a prefix had been committed. The transcript retains those rows, so
    /// the caller marks the discontinuity instead of retracting them.
    pub(super) fn on_retry(&mut self) -> bool {
        let abandoned = !self.prefix.is_empty();
        // Full reset: the scanner's offsets refer to the dropped tail.
        self.reset();
        abandoned
    }

    pub(super) fn reset(&mut self) {
        *self = Self::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guarded_paragraphs_are_live_but_never_copyable_or_committed_without_settlement() {
        let mut stream = Streamer::default();
        stream.preview_rule_delta("first preview\n\n");
        stream.preview_rule_delta("tail");
        assert_eq!(stream.live, "first preview\n\ntail");
        assert!(stream.seal().is_none());
        assert!(stream.whole("").is_empty());
        assert!(!stream.on_retry(), "no draft paragraph was committed");
        assert!(stream.live.is_empty());
        stream.preview_rule_delta("rejected correction\n\nmore");
        assert!(stream.finalize(String::new()).is_none());
        stream.preview_rule_delta("accepted message");
        assert_eq!(stream.whole("accepted message"), "accepted message");
        assert_eq!(
            stream.finalize("accepted message".into()).as_deref(),
            Some("accepted message")
        );
        assert!(!stream.is_rule_draft());
    }

    /// Deltas commit at boundaries; finalize returns only the remainder.
    #[test]
    fn push_commits_at_boundaries_and_finalize_reconciles() {
        let mut s = Streamer::default();
        assert_eq!(s.push("first para\n\nsecond "), Some("first para".into()));
        assert_eq!(s.push("half\n\ntail"), Some("second half".into()));
        assert_eq!(s.live, "tail");
        let full = "first para\n\nsecond half\n\ntail".to_string();
        assert_eq!(s.finalize(full), Some("tail".into()));
        assert!(s.live.is_empty() && s.prefix.is_empty());
    }

    /// A retry abandons the committed prefix (reporting it, so the caller
    /// can mark the discontinuity) and the replay commits fresh.
    #[test]
    fn retry_abandons_the_prefix_and_recommits_fresh() {
        let mut s = Streamer::default();
        assert!(!s.on_retry(), "nothing committed yet — nothing abandoned");
        s.push("first para\n\nsecond");
        assert!(s.on_retry(), "committed prefix abandoned");
        assert_eq!(
            s.push("fresh para\n\ntail"),
            Some("fresh para".into()),
            "the replay commits from its own start"
        );
        assert_eq!(s.finalize("fresh para\n\ntail".into()), Some("tail".into()));
    }

    /// A seal commits the paragraph in flight, and the text after it starts
    /// fresh: the final text joins the two with nothing between them.
    #[test]
    fn seal_commits_the_paragraph_in_flight() {
        let mut s = Streamer::default();
        assert_eq!(s.seal(), None, "nothing streamed, nothing to close");
        assert_eq!(s.push("Searching."), None);
        assert_eq!(s.seal(), Some("Searching.".into()));
        assert!(s.live.is_empty());
        assert_eq!(
            s.push("**Answer** one\n\ntwo"),
            Some("**Answer** one".into())
        );
        assert_eq!(
            s.finalize("Searching.**Answer** one\n\ntwo".into()),
            Some("two".into())
        );
    }

    /// The incremental scanner agrees with a full rescan when deltas split
    /// lines, blank separators, and fence markers at awkward points.
    #[test]
    fn split_deltas_commit_exactly_like_whole_ones() {
        let mut s = Streamer::default();
        assert_eq!(s.push("para"), None);
        assert_eq!(s.push("graph one\n"), None, "no blank line yet");
        assert_eq!(s.push("\nnext"), Some("paragraph one".into()));
        // A fence opener split across deltas still guards its blanks.
        assert_eq!(s.push(" text\n\n``"), Some("next text".into()));
        assert_eq!(s.push("`\ncode\n"), None);
        assert_eq!(s.push("\nstill code\n```\n"), None, "blank inside fence");
        assert_eq!(
            s.push("\ntail"),
            Some("```\ncode\n\nstill code\n```".into()),
            "fence commits whole once closed and followed by a blank"
        );
        assert_eq!(s.live, "tail");
    }

    /// A rewrite that no longer matches the prefix returns in full —
    /// duplication over loss.
    #[test]
    fn rewrite_that_breaks_the_prefix_returns_in_full() {
        let mut s = Streamer::default();
        s.push("streamed para\n\ntail");
        assert_eq!(
            s.finalize("совершенно different".to_string()),
            Some("совершенно different".into())
        );
    }
}
