//! Named escape sequences for synchronized, absolute-position screen diffs.

/// Begin synchronized update (DEC 2026): the terminal applies everything up
/// to [`SYNC_END`] atomically, so a frame can never tear.
pub(super) const SYNC_BEGIN: &str = "\x1b[?2026h";
pub(super) const SYNC_END: &str = "\x1b[?2026l";

pub(super) const CURSOR_HIDE: &str = "\x1b[?25l";
pub(super) const CURSOR_SHOW: &str = "\x1b[?25h";

/// Erase the cursor's whole row (EL 2).
pub(super) const ERASE_ROW: &str = "\x1b[2K";

/// Reset all SGR attributes.
pub(super) const RESET: &str = "\x1b[0m";
