//! In-process progress for a single foreground submission. No text, arguments
//! or credentials are kept in a snapshot. Not a billing or wire event.

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TurnProgress {
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub estimated_output: bool,
    pub thinking: bool,
    pub compacting: bool,
    /// A healthy frame from the current attempt, not a previous retry.
    pub stream_delivered: bool,
}

/// Provider reports are absolute per attempt, not increments.
#[derive(Debug, Default)]
struct Attempt {
    input: Option<u64>,
    output: Option<u64>,
    chars: u64,
    delivered: bool,
}

impl Attempt {
    fn output(&self) -> Option<u64> {
        self.output
            .or_else(|| (self.chars > 0).then(|| self.chars.div_ceil(4)))
    }
}

#[derive(Debug, Default)]
pub(super) struct Meter {
    id: String,
    done: TurnProgress,
    // A completed, unmetered call makes that side of the total unknown.
    missing_input: bool,
    missing_output: bool,
    current: Attempt,
    thinking: bool,
    compacting: bool,
}

fn sum(a: Option<u64>, b: Option<u64>) -> Option<u64> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.saturating_add(b)),
        _ => a.or(b),
    }
}

impl Meter {
    pub(super) fn begin(&mut self, id: &str, compacting: bool) {
        if self.id != id {
            *self = Self {
                id: id.to_owned(),
                ..Self::default()
            };
        }
        self.retry();
        self.compacting = compacting;
    }

    pub(super) fn retry(&mut self) {
        self.current = Attempt::default();
        self.thinking = false;
    }

    pub(super) fn active(&mut self) {
        self.current.delivered = true;
    }

    pub(super) fn usage(&mut self, input: Option<u64>, output: Option<u64>) {
        self.current.delivered = true;
        self.current.input = input.or(self.current.input);
        self.current.output = output.or(self.current.output);
    }

    pub(super) fn text(&mut self, delta: &str, thinking: bool) {
        self.current.delivered = true;
        self.thinking = thinking;
        self.current.chars = self
            .current
            .chars
            .saturating_add(delta.chars().count() as u64);
    }

    pub(super) fn reasoning(&mut self, active: bool) {
        self.current.delivered = true;
        self.thinking = active;
    }

    pub(super) fn has_report(&self) -> bool {
        self.current.input.is_some() || self.current.output.is_some()
    }

    /// Last input side actually reported by this attempt, including zero.
    pub(super) fn reported_input(&self) -> Option<u64> {
        self.current.input
    }

    pub(super) fn finish(&mut self) {
        self.done = self.snapshot();
        self.missing_input |= self.current.input.is_none();
        self.missing_output |= self.current.output().is_none();
        self.retry();
        self.compacting = false;
    }

    pub(super) fn for_id(&self, id: &str) -> Option<TurnProgress> {
        (id == self.id).then(|| self.snapshot())
    }

    fn snapshot(&self) -> TurnProgress {
        TurnProgress {
            input_tokens: if self.missing_input {
                None
            } else {
                sum(self.done.input_tokens, self.current.input)
            },
            output_tokens: if self.missing_output {
                None
            } else {
                sum(self.done.output_tokens, self.current.output())
            },
            estimated_output: self.done.estimated_output
                || (self.current.output.is_none() && self.current.chars > 0),
            thinking: self.thinking,
            compacting: self.compacting,
            stream_delivered: self.current.delivered,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn estimates_are_replaced_and_retry_does_not_recount() {
        let mut m = Meter::default();
        m.begin("a", false);
        m.text("th", true);
        m.text("ink!", true);
        let first = m.for_id("a").unwrap();
        assert_eq!(
            (
                first.input_tokens,
                first.output_tokens,
                first.estimated_output,
                first.thinking
            ),
            (None, Some(2), true, true)
        );
        m.usage(Some(10), Some(5));
        m.usage(None, Some(7));
        m.finish();
        m.begin("a", false);
        m.text("abandoned attempt", false);
        m.usage(Some(12), None);
        m.retry();
        assert!(m.reported_input().is_none());
        assert!(!m.snapshot().stream_delivered);
        m.active();
        assert!(m.snapshot().stream_delivered);
        assert_eq!(m.snapshot().input_tokens, Some(10));
        assert_eq!(m.snapshot().output_tokens, Some(7));
        m.text("12345", false);
        assert_eq!(m.snapshot().output_tokens, Some(9));
        m.usage(Some(20), Some(3));
        m.finish();
        assert_eq!(
            m.snapshot(),
            TurnProgress {
                input_tokens: Some(30),
                output_tokens: Some(10),
                ..Default::default()
            }
        );
        m.begin("b", true);
        assert!(m.for_id("a").is_none());
        assert_eq!(
            m.snapshot(),
            TurnProgress {
                compacting: true,
                ..Default::default()
            }
        );
    }

    #[test]
    fn missing_is_not_zero_and_unreported_estimates_survive_between_calls() {
        let mut m = Meter::default();
        m.begin("a", false);
        m.text("abcdefgh", false);
        m.finish();
        m.begin("a", false);
        m.usage(Some(4), Some(0));
        assert_eq!(
            m.snapshot(),
            TurnProgress {
                output_tokens: Some(2),
                estimated_output: true,
                stream_delivered: true,
                ..Default::default()
            }
        );
    }
}
