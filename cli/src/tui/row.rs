//! A painted transcript row and the layout decisions that produced it.
//! A line's width cannot tell whether its successor is a continuation:
//! a real source newline may also land exactly at the terminal edge.

use std::cell::OnceCell;
use std::ops::Range;
use std::rc::Rc;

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

pub(super) struct Row {
    pub line: Line<'static>,
    pub before: Join,
    /// Display-only columns (reply/quote/code gutters, continuation indent).
    pub prefix: usize,
    pub grid: Option<Box<GridLine>>,
    pub tabs: Box<[TabFragment]>,
    ansi: OnceCell<(u16, Rc<str>)>,
}

impl Clone for Row {
    fn clone(&self) -> Self {
        Self {
            line: self.line.clone(),
            before: self.before,
            prefix: self.prefix,
            grid: self.grid.clone(),
            tabs: self.tabs.clone(),
            ansi: OnceCell::new(),
        }
    }
}

impl From<Line<'static>> for Row {
    fn from(line: Line<'static>) -> Self {
        Self {
            line,
            before: Join::Newline,
            prefix: 0,
            grid: None,
            tabs: Box::default(),
            ansi: OnceCell::new(),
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
            ansi: OnceCell::new(),
        }
    }

    pub(super) fn gutter(mut self, span: Span<'static>) -> Self {
        self.prefix += span.width();
        self.line.spans.insert(0, span);
        self.ansi = OnceCell::new();
        self
    }

    /// Cached ANSI encoding at `width` for unselected transcript rows.
    pub(super) fn ansi_at(
        &self,
        width: u16,
        render: impl FnOnce(&Line<'static>) -> String,
    ) -> Rc<str> {
        if let Some((cached_width, cached)) = self.ansi.get() {
            if *cached_width == width {
                return Rc::clone(cached);
            }
        }
        let encoded: Rc<str> = Rc::from(render(&self.line));
        let _ = self.ansi.set((width, Rc::clone(&encoded)));
        encoded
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
