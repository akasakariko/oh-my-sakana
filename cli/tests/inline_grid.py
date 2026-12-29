"""Small VT grid for the ANSI commands emitted by real OMS PTY fixtures."""
import re
import unicodedata


class InlineGrid:
    """Track OMS's relative cursor writes on the main terminal screen."""
    _TOKEN = re.compile(
        rb"\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)|\x1b\[([0-?]*)([ -/]*)([@-~])|\x1b[@-Z\\^_]"
    )

    def __init__(self, rows, columns, *, keep_history=False, reverse_only=False):
        self.rows = [dict() for _ in range(rows)]
        self.height = rows
        self.width = columns
        self.history = [] if keep_history else None
        self.r = 0
        self.c = 0
        self.cursor_visible = True
        self._main = None
        self._pending = bytearray()
        self.reverse_only, self._reverse = reverse_only, False

    def feed(self, data):
        buf = self._pending + data
        self._pending.clear()
        pos = 0
        n = len(buf)
        while pos < n:
            esc = buf.find(b"\x1b", pos)
            if esc < 0:
                self._write_text(buf[pos:])
                break
            if esc > pos:
                self._write_text(buf[pos:esc])
            m = self._TOKEN.match(buf, esc)
            if not m:
                limit = 65536 if buf[esc:esc + 2] == b"\x1b]" else 64
                if n - esc < limit:
                    self._pending.extend(buf[esc:])
                    break
                pos = esc + 1
                continue
            if m.group(3):
                params, final = m.group(1), m.group(3)
                if params == b"?1049" and final == b"h" and self._main is None:
                    self._main = (self.rows, self.r, self.c, self.history)
                    self.rows = [dict() for _ in range(self.height)]
                    self.r = self.c = 0
                    self.history = None
                elif params == b"?1049" and final == b"l" and self._main is not None:
                    self.rows, self.r, self.c, self.history = self._main
                    self._main = None
                elif params == b"?25" and final in (b"h", b"l"):
                    self.cursor_visible = final == b"h"
                elif final == b"m" and self.reverse_only:
                    self._sgr(params)
                elif final in (b"H", b"f"):
                    parts = params.split(b";") if params else []
                    self.r = (int(parts[0]) if parts and parts[0].isdigit() else 1) - 1
                    self.c = (int(parts[1]) if len(parts) > 1 and parts[1].isdigit() else 1) - 1
                elif final in (b"A", b"B", b"C", b"D"):
                    count = int(params) if params.isdigit() else 1
                    if final == b"A":
                        self.r = max(0, self.r - count)
                    elif final == b"B":
                        self.r = min(self.height - 1, self.r + count)
                    elif final == b"C":
                        self.c = min(self.width - 1, self.c + count)
                    else:
                        self.c = max(0, self.c - count)
                elif final == b"J":
                    if params == b"2":
                        for row in self.rows:
                            row.clear()
                    elif params == b"3" and self.history is not None:
                        self.history.clear()
                    elif params in (b"", b"0"):
                        self.rows[self.r] = {col: ch for col, ch in self.rows[self.r].items()
                                              if col < self.c}
                        for row in self.rows[self.r + 1:]:
                            row.clear()
                elif final == b"K":
                    if params == b"2":
                        self.rows[self.r].clear()
                    elif params in (b"", b"0"):
                        self.rows[self.r] = {col: ch for col, ch in self.rows[self.r].items()
                                             if col < self.c}
            pos = m.end()

    def _sgr(self, params):
        # Crossterm can set modifiers and colors separately. Palette indices
        # and RGB channels are data, not more modifiers (including 0 and 7).
        fields = iter(params.split(b";"))
        for field in fields:
            if field in (b"", b"0", b"27"):
                self._reverse = False
            elif field == b"7":
                self._reverse = True
            elif field in (b"38", b"48", b"58"):
                mode = next(fields, None)
                for _ in range({b"5": 1, b"2": 3}.get(mode, 0)):
                    next(fields, None)

    def _write_text(self, chunk):
        end = len(chunk)
        for back in range(1, min(4, end) + 1):
            b = chunk[end - back]
            if b < 0x80:
                break
            if b >= 0xC0:
                expected = 2 if b < 0xE0 else (3 if b < 0xF0 else 4)
                if back < expected:
                    self._pending.extend(chunk[end - back:])
                    chunk = chunk[:end - back]
                break
        for ch in chunk.decode("utf-8", errors="ignore"):
            if ch == "\r":
                self.c = 0
            elif ch == "\n":
                if self.r + 1 < self.height:
                    self.r += 1
                else:
                    prior = self.rows.pop(0)
                    if self.history is not None:
                        self.history.append(self.row_text(prior))
                    self.rows.append({})
            elif ch >= " ":
                row = self.rows[self.r]
                row[self.c] = ch if not self.reverse_only or self._reverse else " "
                width = 2 if unicodedata.east_asian_width(ch) in ("F", "W") else 1
                if width == 2:
                    row[self.c + 1] = ""
                self.c += width

    @property
    def buffer_type(self):
        return "normal" if self._main is None else "alternate"

    def resize(self, rows, columns):
        """Resize a fixture grid without modeling terminal-specific reflow."""
        def fit(grid):
            resized = [{c: ch for c, ch in row.items() if c < columns}
                       for row in grid[:rows]]
            return resized + [{} for _ in range(rows - len(resized))]

        self.rows = fit(self.rows)
        self.r, self.c = min(self.r, rows - 1), min(self.c, columns - 1)
        if self._main is not None:
            grid, r, c, history = self._main
            self._main = (fit(grid), min(r, rows - 1), min(c, columns - 1), history)
        self.height, self.width = rows, columns

    def resize_columns(self, columns, *, rewrap):
        """Model both truncating terminals and a shrink that adds soft rows.

        Committed history is kept as searchable lines. Reflow only affects
        the visible hard rows here; native emulators differ on widening.
        """
        if not rewrap or columns >= self.width:
            self.rows = [{x: ch for x, ch in row.items() if x < columns}
                         for row in self.rows]
            self.c = min(self.c, columns - 1)
            self.width = columns
            return
        expanded = []
        for i, row in enumerate(self.rows):
            last = max(max(row, default=0), self.c if i == self.r else 0)
            if i == self.r:
                caret = len(expanded) + self.c // columns
            for start in range(0, last + 1, columns):
                expanded.append({x - start: ch for x, ch in row.items()
                                 if start <= x < start + columns})
        while len(expanded) > self.height and len(expanded) - 1 > caret and not expanded[-1]:
            expanded.pop()
        clipped = len(expanded) - self.height
        if self.history is not None:
            self.history.extend(self.row_text(row) for row in expanded[:clipped])
        self.rows = expanded[clipped:]
        self.r, self.c = max(0, caret - clipped), self.c % columns
        self.width = columns

    @staticmethod
    def row_text(row):
        return "".join(row.get(col, " ") for col in range(max(row, default=-1) + 1)).strip()

    def lines(self):
        return [self.row_text(row) for row in self.rows]


class SynchronizedRows:
    """Observe newly painted rows without treating retained cells as wire bytes."""
    BEGIN, END = b"\x1b[?2026h", b"\x1b[?2026l"

    def __init__(self, stream, rows, columns):
        self.stream = stream
        self.grid = InlineGrid(rows, columns)
        self.offset = 0

    def changed_after(self, mark):
        while (stop := self.stream.find(self.END, self.offset)) >= 0:
            stop += len(self.END)
            frame = self.stream[self.offset:stop]
            start = frame.find(self.BEGIN)
            fresh = start >= 0 and self.offset + start >= mark
            before = self.grid.lines() if fresh else ()
            self.grid.feed(frame)
            self.offset = stop
            if fresh:
                yield from (row for old, row in zip(before, self.grid.lines()) if row != old)
