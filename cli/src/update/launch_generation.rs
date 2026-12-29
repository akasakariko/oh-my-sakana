//! One immutable process-local observation for the interactive offer.
//! The same executable bytes can become active again under a newer generation.
use std::sync::OnceLock;

pub(super) struct LaunchGeneration(OnceLock<u64>);

impl LaunchGeneration {
    pub(super) const fn new() -> Self {
        Self(OnceLock::new())
    }
    pub(super) fn is_worker(&self) -> bool {
        self.0.get().is_some()
    }
    /// Called by the actual worker dispatch when it first starts.
    pub(super) fn capture(&self, generation: u64) -> bool {
        *self.0.get_or_init(|| generation) == generation
    }
    /// Checked by the same worker when handling the original prompt's confirmation.
    pub(super) fn permits(&self, generation: u64) -> bool {
        self.0.get().is_none_or(|saved| *saved == generation)
    }
}

#[cfg(test)]
mod tests {
    use super::LaunchGeneration;
    #[test]
    fn the_original_worker_cannot_confirm_after_aba_or_recapture_the_new_generation() {
        let original = LaunchGeneration::new();
        assert!(!original.is_worker());
        assert!(original.capture(17));
        assert!(original.is_worker() && original.permits(17));
        assert!(!original.permits(18)); // switched away
        assert!(!original.permits(19)); // identical member/version active again
        assert!(!original.capture(19));
        assert!(original.permits(17));
        let restarted = LaunchGeneration::new();
        assert!(restarted.capture(19) && restarted.permits(19));
    }
}
