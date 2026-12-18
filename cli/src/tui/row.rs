//! A painted transcript row and the layout decisions that produced it.
//! A line's width cannot tell whether its successor is a continuation:
//! a real source newline may also land exactly at the terminal edge.

use std::ops::Range;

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

/// A wrapped grid line may contain several cells with different breaks.
#[derive(Clone)]
pub(super) struct GridLine {
    /// False at the start of each logical table row (including its header).
    pub continued: bool,
    pub cells: Vec<CellFragment>,
}

#[derive(Clone)]
pub(super) struct CellFragment {
    /// The full column slot, including alignment padding.
    pub slot: Range<usize>,
    /// The actual text within the slot. Both ranges are relative to the
    /// innermost row, so the transcript gutter is added only at hit testing.
    pub text: Range<usize>,
    pub before: Join,
}

#[derive(Clone)]
pub(super) struct TabFragment {
    /// Display columns covered on this row, not including the gutter.
    pub cols: Range<usize>,
    /// How many spaces of the tab occurred on earlier visual rows.
    pub offset: usize,
    pub width: usize,
}

#[derive(Clone)]
pub(super) struct Row {
    pub line: Line<'static>,
    pub before: Join,
    /// Display-only columns (reply/quote/code gutters, continuation indent).
    pub prefix: usize,
    pub grid: Option<Box<GridLine>>,
    pub tabs: Box<[TabFragment]>,
    /// Starting block index when this row belongs to a collapsible tool group.
    pub tool_group: Option<usize>,
}

impl From<Line<'static>> for Row {
    fn from(line: Line<'static>) -> Self {
        Self {
            line,
            before: Join::Newline,
            prefix: 0,
            grid: None,
            tabs: Box::default(),
            tool_group: None,
        }
    }
}

impl Row {
    pub(super) fn new(line: Line<'static>, before: Join, prefix: usize) -> Self {
        Self {
            line,
            before,
            prefix,
            grid: None,
            tabs: Box::default(),
            tool_group: None,
        }
    }

    pub(super) fn gutter(mut self, span: Span<'static>) -> Self {
        self.prefix += span.width();
        self.line.spans.insert(0, span);
        self
    }

    pub(super) fn with_tool_group(mut self, group: usize) -> Self {
        self.tool_group = Some(group);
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
