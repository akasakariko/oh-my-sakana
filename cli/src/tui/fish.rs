//! The swimming fish — sakanacode's identity mark.
//!
//! The chat draws the swimming fish above the working words. The static
//! school in the startup banner lives in banner.rs.
//!
//! Mode is body language only: motion (still at rest, swimming while busy)
//! and coat (soft red, brand red, water blue) — geometry never changes with
//! mode. Walls move only on resize; a fish caught beyond a wall that moved
//! in is carried along with it, so it is never painted off-screen.

use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};

use super::theme::glyph;

/// The narrowest aquarium (in cells), for tiny terminals.
const ROAM_MIN: usize = 7;

/// The aquarium's right wall for a screen `width` cells wide: the fish at
/// the wall leaves the same two-cell margin on the right as on the left.
pub fn roam_bound(width: u16) -> usize {
    (width as usize).saturating_sub(7).max(ROAM_MIN)
}

/// The fish's continuous position and heading.
///
/// Advanced one cell at a time by [`Swim::tick`], bouncing off cell 0 and
/// the caller's wall.
#[derive(Default)]
pub struct Swim {
    pos: usize,
    heading_left: bool,
}

impl Swim {
    /// One UI tick (the 90ms cadence) against the current wall.
    ///
    /// The fish moves a cell per tick while `swimming` and holds still
    /// otherwise, so motion on screen always means work in flight. A fish
    /// beyond the wall (the terminal shrank) is pulled back onto it.
    pub fn tick(&mut self, swimming: bool, bound: usize) {
        self.pos = self.pos.min(bound);
        if !swimming {
            return;
        }
        if self.pos >= bound {
            self.heading_left = true;
        } else if self.pos == 0 {
            self.heading_left = false;
        }
        self.pos = if self.heading_left {
            self.pos.saturating_sub(1)
        } else {
            self.pos + 1
        };
    }
}

/// The fish mid-swim as spans: two-space margin, lead, styled fish, trail.
/// Fixed width (margin + `bound` + the fish), whatever the position.
///
/// The position is held to `bound` here as well as in [`Swim::tick`]: a
/// resize repaints before the next tick, and that frame must not clip the
/// fish at the new right edge.
fn swimming(swim: &Swim, bound: usize, style: Style) -> Vec<Span<'static>> {
    let pos = swim.pos.min(bound);
    let fish = if swim.heading_left {
        glyph::FISH_FREE
    } else {
        glyph::FISH
    };
    vec![
        Span::raw(format!("  {}", " ".repeat(pos))),
        Span::styled(fish.to_string(), style),
        Span::raw(" ".repeat(bound - pos)),
    ]
}

/// The aquarium line in a caller-chosen coat: the lone fish on a line of
/// its own, roaming the screen-wide lane. Words never render here — mode is
/// expressed only through the coat and whether it moves.
pub fn line_in(swim: &Swim, width: u16, color: Color) -> Line<'static> {
    Line::from(swimming(
        swim,
        roam_bound(width),
        Style::default().fg(color),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::theme;

    /// Drive `n` ticks and collect each position.
    fn path(swim: &mut Swim, n: usize, busy: bool, bound: usize) -> Vec<usize> {
        (0..n)
            .map(|_| {
                swim.tick(busy, bound);
                swim.pos
            })
            .collect()
    }

    /// The lane spans the screen, less a two-cell margin on each side.
    #[test]
    fn the_lane_spans_the_screen_inside_its_margins() {
        let mut swim = Swim::default();
        path(&mut swim, roam_bound(120), true, roam_bound(120));
        assert_eq!(swim.pos, roam_bound(120), "reaches the far wall");
        let row = flat(&line_in(&swim, 120, theme::brand_soft()).spans);
        assert_eq!(
            row.trim_end().len(),
            118,
            "two cells clear of the right edge"
        );
        assert_eq!(roam_bound(10), ROAM_MIN, "tiny terminals keep a lane");
    }

    /// The fish bounces between the walls and faces the way it swims.
    #[test]
    fn the_fish_bounces_inside_the_walls() {
        let mut swim = Swim::default();
        let seen = path(&mut swim, 28, true, 7);
        assert_eq!(*seen.iter().max().unwrap(), 7, "reaches the wall");
        assert_eq!(*seen.iter().min().unwrap(), 0, "returns to the margin");
        // Facing flips with direction.
        let mut swim = Swim::default();
        swim.tick(true, 7);
        assert!(flat(&swimming(&swim, 7, Style::default())).contains(glyph::FISH));
        for _ in 0..7 {
            swim.tick(true, 7);
        }
        assert!(flat(&swimming(&swim, 7, Style::default())).contains(glyph::FISH_FREE));
    }

    /// A resize that shrinks the aquarium never leaves the fish outside it:
    /// the frame painted before the next tick already draws it at the new
    /// wall, and the tick then keeps it there — moving or at rest.
    #[test]
    fn a_shrinking_terminal_carries_the_fish_with_its_wall() {
        for busy in [true, false] {
            let mut swim = Swim::default();
            path(&mut swim, 100, true, roam_bound(120));
            // Painted at the narrow width before any tick has run.
            let row = flat(&line_in(&swim, 40, theme::brand_soft()).spans);
            assert!(row.contains(glyph::FISH), "the fish is on screen: {row:?}");
            assert_eq!(row.trim_end().len(), 38, "inside the right margin");
            swim.tick(busy, roam_bound(40));
            assert!(swim.pos <= roam_bound(40));
        }
    }

    /// Widening the terminal leaves the fish where it is.
    #[test]
    fn a_growing_terminal_does_not_move_the_fish() {
        let mut swim = Swim::default();
        path(&mut swim, 20, true, roam_bound(40));
        swim.tick(false, roam_bound(120));
        assert_eq!(swim.pos, 20);
    }

    /// Busy swims a cell per tick; at rest the fish holds its place.
    #[test]
    fn the_fish_swims_only_while_busy() {
        let mut swim = Swim::default();
        path(&mut swim, 10, true, 40);
        assert_eq!(swim.pos, 10, "busy: 10 ticks cover 10 cells");
        path(&mut swim, 20, false, 40);
        assert_eq!(swim.pos, 10, "rest: the fish stays where the turn left it");
    }

    /// The fish uses the color selected by the caller.
    #[test]
    fn the_coat_is_configurable() {
        let fish_style = |l: Line| {
            l.spans
                .iter()
                .find(|s| s.content.contains(glyph::FISH) || s.content.contains(glyph::FISH_FREE))
                .map(|s| s.style)
                .expect("a fish span")
        };
        let swim = Swim::default();
        assert_eq!(
            fish_style(line_in(&swim, 80, theme::brand_soft())).fg,
            Some(theme::brand_soft())
        );
        assert_eq!(
            fish_style(line_in(&swim, 80, theme::water())).fg,
            Some(theme::water())
        );
    }

    fn flat(spans: &[Span]) -> String {
        spans.iter().map(|s| s.content.clone()).collect()
    }
}
