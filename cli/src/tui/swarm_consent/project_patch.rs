//! Read every escaped patch byte over successive native pages before a
//! second one-use export challenge is enabled.

use super::{
    mpsc, quoted_path_text, route_key, AltScreen, Conversation, Decision, Input, Instant, KeyCode,
    KeyEventKind, KeyModifiers, Line, Paragraph, Result, TermEvent,
};
use sakanacode_core::swarm::PrivateProjectPatchOffer;
use std::time::Duration;

const MAX_PAGES: usize = 4096;
const TITLE: &str = "Swarm reviewed private patch export";

struct PatchPages {
    header: Vec<String>,
    body: Vec<String>,
    lines_per_page: usize,
    geometry: (u16, u16),
    page: usize,
    verb: &'static str,
}

const MAX_DISPLAY_BYTES: usize = 8 * 1024 * 1024;
const MAX_DISPLAY_ROWS: usize = 262_144;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PageFailure {
    Geometry,
    HeaderGeometry,
    Capacity,
    AbsoluteCapacity,
    Representation,
}
type PageResult<T> = std::result::Result<T, PageFailure>;

impl PageFailure {
    fn decision(self) -> Decision {
        match self {
            Self::Geometry => Decision::TooSmall,
            Self::HeaderGeometry => Decision::HeaderTooSmall,
            Self::Capacity => Decision::ScopeTooLarge,
            Self::AbsoluteCapacity => Decision::AbsoluteScopeTooLarge,
            Self::Representation => Decision::Unrepresentable,
        }
    }
}

fn geometry(geometry: (u16, u16)) -> PageResult<(usize, usize)> {
    let (width, height) = (usize::from(geometry.0), usize::from(geometry.1));
    // Bound the actual frame, row allocation and per-page copy as well as the
    // number of pages. Unusual terminal dimensions must not allocate freely.
    crate::tui::terminal::ApprovalViewport::dimensions(geometry)
        .map_err(|_| PageFailure::Geometry)?;
    Ok((width, height))
}

/// Count exact escaped bytes and visible rows without allocating either.
fn preflight_patch(text: &str, width: usize, row_limit: usize) -> PageResult<()> {
    let mut bytes = 0;
    let mut rows = 0;
    for line in text.split_inclusive('\n') {
        let mut line_bytes = 0;
        for ch in line.chars() {
            let escaped = ch.escape_default().count();
            if escaped > MAX_DISPLAY_BYTES - bytes {
                return Err(PageFailure::AbsoluteCapacity);
            }
            bytes += escaped;
            line_bytes += escaped;
        }
        rows += line_bytes.div_ceil(width);
        if rows > row_limit {
            return Err(PageFailure::Capacity);
        }
    }
    Ok(())
}

struct BoundedRows {
    rows: Vec<String>,
    bytes: usize,
    max_rows: usize,
}

impl BoundedRows {
    fn new(max_rows: usize) -> Self {
        Self {
            rows: Vec::new(),
            bytes: 0,
            max_rows: max_rows.min(MAX_DISPLAY_ROWS),
        }
    }

    fn push(&mut self, mut row: String) -> PageResult<()> {
        if self.rows.len() == self.max_rows || row.len() > MAX_DISPLAY_BYTES - self.bytes {
            return Err(PageFailure::Capacity);
        }
        self.bytes += row.len();
        // A short escaped line must not retain an entire terminal-width
        // allocation per row; bound both payload bytes and row storage.
        row.shrink_to_fit();
        self.rows.push(row);
        Ok(())
    }

    fn escaped(&mut self, text: &str, width: usize) -> PageResult<()> {
        for line in text.split_inclusive('\n') {
            // Stream terminal-safe ASCII escapes into at most one pending
            // visible row. Never allocate the entire escaped patch or line
            // before checking the page/byte budget.
            let mut row = String::with_capacity(width);
            for ch in line.chars().flat_map(char::escape_default) {
                row.push(ch);
                if row.len() == width {
                    self.push(std::mem::replace(&mut row, String::with_capacity(width)))?;
                }
            }
            if !row.is_empty() {
                self.push(row)?;
            }
        }
        Ok(())
    }

    fn literal(&mut self, text: &str, width: usize) -> PageResult<()> {
        if !text.bytes().all(|b| (b' '..=b'~').contains(&b)) {
            return Err(PageFailure::Representation);
        }
        for chunk in text.as_bytes().chunks(width) {
            self.push(
                std::str::from_utf8(chunk)
                    .expect("ASCII checked")
                    .to_owned(),
            )?;
        }
        Ok(())
    }
}

impl PatchPages {
    fn new(
        patch: &str,
        revision: u64,
        digest: &str,
        destination: &str,
        size: (u16, u16),
    ) -> PageResult<Self> {
        // Compute the absolute cap before attempting any current-window
        // layout, including the header, so a permanently unexportable patch
        // is never mislabeled as a retryable undersized header.
        // The absolute row bound must fit even at the largest supported
        // terminal width. If not, retrying this exact artifact cannot help.
        preflight_patch(
            patch,
            usize::from(crate::tui::terminal::ApprovalViewport::MAX_WIDTH),
            MAX_DISPLAY_ROWS,
        )
        .map_err(|_| PageFailure::AbsoluteCapacity)?;
        let (width, height) = geometry(size)?;
        let mut bounded_header = BoundedRows::new(height - 4);
        bounded_header.push(TITLE.to_owned())?;
        bounded_header.push(format!("Revision {revision}; exact escaped patch bytes"))?;
        for line in [
            format!("SHA-256: {digest}"),
            format!(
                "Create new private patch file: {}",
                quoted_path_text(destination)
            ),
            "No original checkout writes. Review every page; apply manually if appropriate."
                .to_owned(),
        ] {
            bounded_header.literal(&line, width).map_err(|error| {
                if error == PageFailure::Capacity {
                    PageFailure::HeaderGeometry
                } else {
                    error
                }
            })?;
        }
        let header = bounded_header.rows;
        let lines_per_page = height
            .checked_sub(header.len() + 4)
            .filter(|remaining| *remaining != 0)
            .ok_or(PageFailure::HeaderGeometry)?;
        let row_limit = (MAX_PAGES * lines_per_page).min(MAX_DISPLAY_ROWS);
        preflight_patch(patch, width, row_limit)?;
        let mut body = BoundedRows::new(row_limit);
        body.escaped(patch, width)?;
        if body.rows.is_empty() {
            body.push("(empty patch; no source changes)".into())?;
        }
        Ok(Self {
            header,
            body: body.rows,
            lines_per_page,
            geometry: size,
            page: 0,
            verb: "export",
        })
    }

    fn manifest(lines: Vec<String>, size: (u16, u16)) -> PageResult<Self> {
        let (width, height) = geometry(size)?;
        let Some(title) = lines.first() else {
            return Err(PageFailure::Representation);
        };
        if title.len() > width || !title.bytes().all(|b| (b' '..=b'~').contains(&b)) {
            return Err(PageFailure::Representation);
        }
        let header = vec![title.clone()];
        let lines_per_page = height
            .checked_sub(header.len() + 4)
            .filter(|remaining| *remaining != 0)
            .ok_or(PageFailure::Geometry)?;
        let mut body = BoundedRows::new(MAX_PAGES * lines_per_page);
        for line in lines.iter().skip(1) {
            body.literal(line, width)?;
        }
        if body.rows.is_empty() {
            return Err(PageFailure::Representation);
        }
        Ok(Self {
            header,
            body: body.rows,
            lines_per_page,
            geometry: size,
            page: 0,
            verb: "approve",
        })
    }
    fn count(&self) -> usize {
        self.body.len().div_ceil(self.lines_per_page)
    }
    fn last(&self) -> bool {
        self.page + 1 == self.count()
    }
    fn rows(&self, code: &str, entered: &str) -> Vec<Line<'static>> {
        let mut rows = self.header.clone();
        rows.push(format!("Page {}/{}", self.page + 1, self.count()));
        let offset = self.page * self.lines_per_page;
        let limit = (offset + self.lines_per_page).min(self.body.len());
        rows.extend(self.body[offset..limit].iter().cloned());
        while rows.len() < usize::from(self.geometry.1) - 3 {
            rows.push(String::new());
        }
        if self.last() {
            rows.push(format!(
                "Type {code} and press Enter to {} once.",
                self.verb
            ));
            rows.push(format!("Entered: {entered}_     Esc cancels"));
        } else {
            rows.push("PageDown: next exact scope page".into());
            rows.push("PageUp: previous    Esc cancels".into());
        }
        rows.into_iter().map(Line::raw).collect()
    }
    fn route(&mut self, event: &TermEvent, code: &str, entered: &mut String) -> Input {
        if let TermEvent::Key(key) = event {
            if key.kind == KeyEventKind::Press && key.modifiers == KeyModifiers::NONE {
                match key.code {
                    KeyCode::PageDown if !self.last() => {
                        self.page += 1;
                        entered.clear();
                        return Input::Changed;
                    }
                    KeyCode::PageUp if self.page > 0 => {
                        self.page -= 1;
                        entered.clear();
                        return Input::Changed;
                    }
                    _ => {}
                }
            }
        }
        if !self.last() {
            // No direct confirmation or code entry on a partial patch.
            match route_key(event, code, entered) {
                Input::Ignore => Input::Ignore,
                _ => Input::Cancelled,
            }
        } else {
            route_key(event, code, entered)
        }
    }
}

fn paint(guard: &mut AltScreen, pages: &PatchPages, code: &str, entered: &str) -> Result<bool> {
    let mut painted = false;
    guard.draw_approval(|frame| {
        let area = frame.area();
        if (area.width, area.height) == pages.geometry {
            let rows = pages.rows(code, entered);
            if rows.len() > usize::from(area.height)
                || rows
                    .iter()
                    .any(|line| line.width() > usize::from(area.width))
            {
                return;
            }
            frame.render_widget(Paragraph::new(rows), area);
            painted = true;
        }
    })?;
    Ok(painted)
}

pub(in crate::tui) async fn review_patch(
    guard: &mut AltScreen,
    offer: &PrivateProjectPatchOffer,
    conversation: &mut Conversation,
    input: &mut mpsc::UnboundedReceiver<TermEvent>,
    continued: &mut Option<mpsc::Receiver<()>>,
) -> Result<Decision> {
    guard.clear()?;
    let Some(geometry) = crossterm::terminal::size().ok() else {
        return Ok(Decision::TooSmall);
    };
    let Some(destination) = offer.destination().to_str() else {
        return Ok(Decision::Unrepresentable);
    };
    let pages = match PatchPages::new(
        offer.patch(),
        offer.revision(),
        &offer.digest(),
        destination,
        geometry,
    ) {
        Ok(pages) => pages,
        Err(failure) => return Ok(failure.decision()),
    };
    review_pages(
        guard,
        pages,
        offer.code(),
        conversation,
        input,
        continued,
        (Duration::from_secs(300), None),
    )
    .await
}

pub(super) async fn review_manifest(
    guard: &mut AltScreen,
    offer: &impl super::ApprovalView,
    conversation: &mut Conversation,
    input: &mut mpsc::UnboundedReceiver<TermEvent>,
    continued: &mut Option<mpsc::Receiver<()>>,
) -> Result<Decision> {
    let Some(geometry) = crossterm::terminal::size().ok() else {
        return Ok(Decision::TooSmall);
    };
    let pages = match PatchPages::manifest(offer.lines(), geometry) {
        Ok(pages) => pages,
        Err(failure) => return Ok(failure.decision()),
    };
    review_pages(
        guard,
        pages,
        offer.code(),
        conversation,
        input,
        continued,
        (Duration::from_secs(120), offer.native_watch()),
    )
    .await
}

fn approval_geometry(pages: &PatchPages) -> (u16, u16) {
    pages.geometry
}

fn modal_expiry(opened: Instant, limit: Duration, absolute: Option<Instant>) -> Instant {
    let local = opened + limit;
    absolute.map_or(local, |expires| local.min(expires))
}

async fn review_pages(
    guard: &mut AltScreen,
    mut pages: PatchPages,
    code: &str,
    conversation: &mut Conversation,
    input: &mut mpsc::UnboundedReceiver<TermEvent>,
    continued: &mut Option<mpsc::Receiver<()>>,
    timing: (
        Duration,
        Option<sakanacode_core::swarm::NativeApprovalWatch>,
    ),
) -> Result<Decision> {
    let geometry = approval_geometry(&pages);
    let mut entered = String::new();
    // Preexisting or in-paint keystrokes belong to the ordinary composer.
    if let Some(pending) = super::pending_ordinary_input(input) {
        return Ok(pending);
    }
    let (duration, watch) = timing;
    if let Some(reason) = watch
        .as_ref()
        .and_then(sakanacode_core::swarm::NativeApprovalWatch::status)
    {
        return Ok(Decision::NativeRetired(reason));
    }
    let painted = paint(guard, &pages, code, &entered)?;
    if let Some(pending) = super::pending_ordinary_input(input) {
        return Ok(pending);
    }
    if !painted {
        return Ok(Decision::Cancelled);
    }
    let expires = modal_expiry(
        Instant::now(),
        duration,
        watch
            .as_ref()
            .map(|watch| Instant::from_std(watch.expires_at())),
    );
    loop {
        tokio::select! {
            biased;
            reason = async { watch.as_ref().expect("guarded").retired().await },
                if watch.is_some() => return Ok(Decision::NativeRetired(reason)),
            ()=tokio::time::sleep_until(expires)=>return Ok(
                if watch.is_some() {
                    Decision::NativeRetired(sakanacode_core::swarm::NativeApprovalRetirement::Expired)
                } else {
                    Decision::Cancelled
                }),
            signal=async{continued.as_mut().expect("guarded").recv().await},if continued.is_some()=>{
                if signal.is_some(){return Ok(Decision::Resumed);}
                *continued=None;
            }
            core=conversation.next_event_with_annotations()=>return Ok(match core {
                Some((event,details))=>Decision::CoreChanged(event,details),
                None=>Decision::Cancelled,
            }),
            event=input.recv()=>{
                let Some(event)=event else{return Ok(Decision::Cancelled);};
                if crossterm::terminal::size().ok()!=Some(geometry){return Ok(Decision::Cancelled);}
                match pages.route(&event,code,&mut entered){
                    Input::Changed if !paint(guard,&pages,code,&entered)?=>return Ok(Decision::Cancelled),
                    Input::Changed|Input::Ignore=>{},
                    Input::Confirmed=>return Ok(Decision::Confirmed{code:entered,geometry,expires}),
                    Input::Cancelled=>return Ok(Decision::Cancelled),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyEvent;
    fn key(code: KeyCode) -> TermEvent {
        TermEvent::Key(KeyEvent::new(code, KeyModifiers::NONE))
    }
    #[test]
    fn reopening_a_nearly_expired_native_offer_cannot_restart_its_timer() {
        let opened = Instant::now();
        let absolute = opened + Duration::from_millis(10);
        assert_eq!(
            modal_expiry(opened, Duration::from_secs(120), Some(absolute)),
            absolute
        );
        let reopened = opened + Duration::from_secs(1);
        assert_eq!(
            modal_expiry(reopened, Duration::from_secs(120), Some(absolute)),
            absolute
        );
        assert_eq!(
            modal_expiry(reopened, Duration::from_secs(120), None),
            reopened + Duration::from_secs(120)
        );
    }
    #[test]
    fn project_patch_exact_quoted_paths_distinguish_trailing_space_in_rendered_cells() {
        use ratatui::{buffer::Buffer, layout::Rect, widgets::Widget as _};
        let render = |pages: &PatchPages| {
            let area = Rect::new(0, 0, 80, 24);
            let mut buffer = Buffer::empty(area);
            Paragraph::new(pages.rows("123456", "")).render(area, &mut buffer);
            (0..area.height)
                .map(|y| {
                    (0..area.width)
                        .map(|x| buffer[(x, y)].symbol())
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
                .join("\n")
        };
        for path in ["/tmp/alpha", "/tmp/alpha "] {
            let quoted = quoted_path_text(path);
            let manifest = PatchPages::manifest(
                vec!["exact scope".into(), format!("Project: {quoted}")],
                (80, 24),
            )
            .unwrap();
            let patch = PatchPages::new("ordinary", 1, &"a".repeat(64), path, (80, 24)).unwrap();
            assert!(render(&manifest).contains(&format!("Project: {quoted}")));
            assert!(render(&patch).contains(&format!("Create new private patch file: {quoted}")));
        }
        assert_eq!(quoted_path_text("/tmp/alpha "), "\"/tmp/alpha\\x20\"");
        assert_ne!(
            quoted_path_text("/tmp/alpha"),
            quoted_path_text("/tmp/alpha ")
        );
        assert_eq!(quoted_path_text("/tmp/a\"b\\c"), "\"/tmp/a\\\"b\\\\c\"");
    }

    #[test]
    fn project_patch_rejects_oversize_before_confirmation_and_bounds_escaping() {
        let oversized = "+\n".repeat(300_000);
        assert_eq!(
            PatchPages::new(
                &oversized,
                1,
                &"a".repeat(64),
                "/tmp/owner/changes.patch",
                (80, 24)
            )
            .err(),
            Some(PageFailure::AbsoluteCapacity)
        );
        let locally_oversized = "+\n".repeat(200_000);
        assert_eq!(
            PatchPages::new(
                &locally_oversized,
                1,
                &"a".repeat(64),
                "/tmp/owner/changes.patch",
                (80, 24)
            )
            .err(),
            Some(PageFailure::Capacity)
        );
        // A whole-file replacement of two bounded text versions can itself
        // exceed the native review's absolute row limit: no terminal resize
        // or weaker confirmation can make that exact single file exportable.
        let mut single = String::from(
            "diff --git a/a.txt b/a.txt\n--- a/a.txt\n+++ b/a.txt\n@@ -1,131072 +1,131072 @@\n",
        );
        single.push_str(&"-\n".repeat(131_072));
        single.push_str(&"+\n".repeat(131_071));
        single.push_str("+a\n\\ No newline at end of file\n");
        assert_eq!(
            PatchPages::new(
                &single,
                1,
                &"a".repeat(64),
                "/tmp/owner/changes.patch",
                (512, 127)
            )
            .err(),
            Some(PageFailure::AbsoluteCapacity)
        );
        assert_eq!(
            PatchPages::new(
                "ordinary",
                1,
                &"a".repeat(64),
                "/tmp/owner/changes.patch",
                (u16::MAX, u16::MAX)
            )
            .err(),
            Some(PageFailure::Geometry)
        );
        let mut rows = BoundedRows::new(2);
        assert_eq!(
            rows.escaped(&"字".repeat(100_000), 80),
            Err(PageFailure::Capacity)
        );
        assert_eq!(rows.rows.len(), 2);
        assert!(rows.bytes <= 160);
        let mut capped = BoundedRows::new(100_000);
        capped.bytes = MAX_DISPLAY_BYTES - 1;
        assert_eq!(capped.push("ab".to_owned()), Err(PageFailure::Capacity));
        assert!(capped.rows.is_empty());
    }

    #[test]
    fn project_patch_absolute_capacity_precedes_small_header_failure() {
        let over_limit = "+\n".repeat(MAX_DISPLAY_ROWS + 1);
        assert_eq!(
            PatchPages::new(
                &over_limit,
                1,
                &"a".repeat(64),
                "/tmp/owner/changes.patch",
                (64, 12)
            )
            .err(),
            Some(PageFailure::AbsoluteCapacity)
        );
        let destination = format!("/tmp/{}/changes.patch", "a".repeat(300));
        assert_eq!(
            PatchPages::new("small", 1, &"a".repeat(64), &destination, (64, 12)).err(),
            Some(PageFailure::HeaderGeometry)
        );
        assert!(PatchPages::new("small", 1, &"a".repeat(64), &destination, (120, 30)).is_ok());
    }

    #[test]
    fn project_patch_manifest_wraps_all_selected_paths_at_80_columns() {
        let lines = std::iter::once("exact project scope".to_string())
            .chain((0..48).map(|idx| {
                format!(
                    "Read and stage privately: nested/{idx}/{}.txt",
                    "a".repeat(100)
                )
            }))
            .collect::<Vec<_>>();
        let mut pages = PatchPages::manifest(lines.clone(), (80, 24)).unwrap();
        assert_eq!(pages.body.concat(), lines[1..].concat());
        assert!(pages.count() > 1);
        let mut entered = String::new();
        loop {
            let rows = pages.rows("123456", "");
            assert!(rows.iter().all(|row| row.width() <= 80));
            let exposes_code = rows
                .iter()
                .flat_map(|row| row.spans.iter())
                .any(|span| span.content.contains("123456"));
            assert_eq!(exposes_code, pages.last());
            if pages.last() {
                break;
            }
            assert!(pages.route(&key(KeyCode::PageDown), "123456", &mut entered) == Input::Changed);
        }
    }

    #[test]
    fn project_patch_pages_cannot_approve_partial_or_pasted_view() {
        let patch = (0..24)
            .map(|n| format!("+{n}: ordinary \\ 字\r\n"))
            .collect::<String>();
        let mut pages = PatchPages::new(
            &patch,
            3,
            &"a".repeat(64),
            "/tmp/owner/changes.patch",
            (80, 12),
        )
        .unwrap();
        assert!(pages.count() > 1);
        let rows = pages.rows("123456", "");
        assert!(rows
            .iter()
            .flat_map(|line| line.spans.iter())
            .all(|span| !span.content.contains("123456")));
        let mut entered = String::new();
        assert!(pages.route(&key(KeyCode::Enter), "123456", &mut entered) == Input::Cancelled);
        assert!(
            pages.route(&TermEvent::Paste("123456".into()), "123456", &mut entered)
                == Input::Cancelled
        );
        let flattened = pages.body.concat();
        let expected: String = patch.chars().flat_map(char::escape_default).collect();
        assert_eq!(flattened, expected);
        while !pages.last() {
            assert!(pages.route(&key(KeyCode::PageDown), "123456", &mut entered) == Input::Changed);
        }
        let rows = pages.rows("123456", "");
        assert!(rows
            .iter()
            .flat_map(|line| line.spans.iter())
            .any(|span| span.content.contains("123456")));
        for c in "123456".chars() {
            assert!(pages.route(&key(KeyCode::Char(c)), "123456", &mut entered) == Input::Changed);
        }
        assert!(pages.route(&key(KeyCode::Enter), "123456", &mut entered) == Input::Confirmed);
        assert!(pages.route(&key(KeyCode::PageUp), "123456", &mut entered) == Input::Changed);
        assert!(entered.is_empty());
        assert!(pages.route(&key(KeyCode::Enter), "123456", &mut entered) == Input::Cancelled);
    }
}
