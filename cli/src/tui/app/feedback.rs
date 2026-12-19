//! Brief copy feedback for the transcript and tool view.
use std::time::{Duration, Instant};

#[derive(Default)]
pub(super) struct Feedback(Option<(Instant, &'static str)>);

impl Feedback {
    pub(super) fn show(&mut self, text: &'static str) {
        self.0 = Some((Instant::now() + Duration::from_secs(2), text));
    }

    pub(super) fn text(&self) -> Option<&'static str> {
        self.0
            .filter(|(until, _)| Instant::now() < *until)
            .map(|(_, text)| text)
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        self.0.map(|(until, _)| until)
    }

    pub(super) fn expire(&mut self, now: Instant) {
        if self.deadline().is_some_and(|until| until <= now) {
            self.0 = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stays_armed_until_expiration_and_then_needs_no_more_wakes() {
        let earlier = Instant::now();
        let deadline = earlier + Duration::from_secs(2);
        let mut feedback = Feedback(Some((deadline, "copied")));
        feedback.expire(earlier);
        assert_eq!(feedback.deadline(), Some(deadline));
        feedback.expire(deadline);
        assert_eq!(feedback.deadline(), None);
        feedback.expire(deadline);
        assert_eq!(feedback.text(), None);
    }
}
