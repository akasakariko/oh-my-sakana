//! A painted transcript row and the layout decisions that produced it.
//! A line's width cannot tell whether its successor is a continuation:
//! a real source newline may also land exactly at the terminal edge.

use ratatui::text::{Line, Span};

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum Join {
    #[default]
    Newline,
    Tight,
    Space,
}

impl Join {
    pub(super) fn separator(self) -> &'static str {
        match self {
            Self::Newline => "\n",
            Self::Tight => "",
            Self::Space => " ",
        }
    }

    pub(super) fn wrapped(i: usize) -> Self {
        if i == 0 {
            Self::Newline
        } else {
            Self::Tight
        }
    }
}

#[derive(Clone)]
pub(super) struct Row {
    pub line: Line<'static>,
    pub before: Join,
    /// Display-only columns (reply/quote/code gutters, continuation indent).
    pub prefix: usize,
}

impl From<Line<'static>> for Row {
    fn from(line: Line<'static>) -> Self {
        Self {
            line,
            before: Join::Newline,
            prefix: 0,
        }
    }
}

impl Row {
    pub(super) fn new(line: Line<'static>, before: Join, prefix: usize) -> Self {
        Self {
            line,
            before,
            prefix,
        }
    }

    pub(super) fn gutter(mut self, span: Span<'static>) -> Self {
        self.prefix += span.width();
        self.line.spans.insert(0, span);
        self
    }
}

impl std::ops::Deref for Row {
    type Target = Line<'static>;
    fn deref(&self) -> &Self::Target {
        &self.line
    }
}

#[cfg(test)]
impl std::borrow::Borrow<Line<'static>> for Row {
    fn borrow(&self) -> &Line<'static> {
        &self.line
    }
}
