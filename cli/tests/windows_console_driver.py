"""Test driver for one *private* native Windows console, never the user's desktop.

Use with a subprocess created with CREATE_NEW_CONSOLE. Read the active visible
viewport, not the historical backing buffer or a substring in a raw VT log.
Write ordinary key-down/up records only to that console. No global SendInput,
focus switching, redirected OMS input, polling product internals or fake PTY.
"""
import ctypes as c
from contextlib import contextmanager
from dataclasses import dataclass
import os
import threading
import time


U16, I16, U32, BOOL = c.c_uint16, c.c_int16, c.c_uint32, c.c_int32
PTR = c.c_void_p


class Coord(c.Structure):
    _fields_ = [("x", I16), ("y", I16)]


class Rect(c.Structure):
    _fields_ = [(k, I16) for k in ("left", "top", "right", "bottom")]


class BufferInfo(c.Structure):
    _fields_ = [("size", Coord), ("cursor", Coord), ("attr", U16),
                ("window", Rect), ("maximum", Coord)]


class Cell(c.Structure):
    _fields_ = [("utf16", U16), ("attr", U16)]


class KeyEvent(c.Structure):
    _fields_ = [("down", BOOL), ("repeat", U16), ("vk", U16), ("scan", U16),
                ("utf16", U16), ("control", U32)]


class Record(c.Structure):
    # KEY_EVENT_RECORD and the largest INPUT_RECORD union member are 16 bytes.
    _fields_ = [("event_type", U16), ("key", KeyEvent)]


def verify_abi():
    assert (c.sizeof(Coord), c.sizeof(Rect), c.sizeof(BufferInfo), c.sizeof(Cell),
            c.sizeof(KeyEvent), c.sizeof(Record), Record.key.offset) == (4, 8, 22, 4, 16, 20, 4)


@dataclass(frozen=True)
class View:
    rows: tuple
    cursor_row: int

    def has(self, text):
        return any(text in row for row in self.rows)

    def at_composer(self, text):
        return 0 <= self.cursor_row < len(self.rows) and text in self.rows[self.cursor_row]


def api(dll, name, result, *args):
    fn = getattr(dll, name)
    fn.argtypes, fn.restype = list(args), result
    return fn


def ok(value):
    if not value:
        raise c.WinError(c.get_last_error())
    return value


class ProcessEntry(c.Structure):
    # PROCESSENTRY32W uses pointer-sized ULONG_PTR and fixed UTF-16 WCHARs.
    _fields_ = [("size", U32), ("usage", U32), ("pid", U32), ("heap", c.c_size_t),
                ("module", U32), ("threads", U32), ("parent", U32), ("priority", c.c_int32),
                ("flags", U32), ("executable", U16 * 260)]


class ProcessProbe:
    """Bounded observations only of the randomly named synthetic test image.

    A snapshot can miss a short-lived process; a lack of hits is NOT a proof
    of non-execution. The named source unit gate separately proves no request
    dispatch, and the product fixture checks its command receipt and traffic.
    """
    def __init__(self, image_name):
        self.image = image_name.casefold()
        assert c.sizeof(ProcessEntry) == (568 if c.sizeof(PTR) == 8 else 556)
        assert ProcessEntry.executable.offset == (44 if c.sizeof(PTR) == 8 else 36)
        k = c.WinDLL("kernel32", use_last_error=True)
        self.snapshot = api(k, "CreateToolhelp32Snapshot", PTR, U32, U32)
        self.first = api(k, "Process32FirstW", BOOL, PTR, c.POINTER(ProcessEntry))
        self.next = api(k, "Process32NextW", BOOL, PTR, c.POINTER(ProcessEntry))
        self.close = api(k, "CloseHandle", BOOL, PTR)
        self.stop = threading.Event()
        self.sightings = set()
        self.error = None
        self.samples = 0

    def matching_pids(self):
        h = self.snapshot(2, 0)  # TH32CS_SNAPPROCESS; no process memory/handle access
        if h is None or h == PTR(-1).value:
            raise c.WinError(c.get_last_error())
        try:
            entry = ProcessEntry()
            entry.size = c.sizeof(entry)
            found = set()
            more = self.first(h, c.byref(entry))
            while more:
                # Other process entries are ignored, never recorded/reported.
                name = bytes(entry.executable).decode("utf-16le", errors="replace").split("\0", 1)[0]
                if name.casefold() == self.image:
                    found.add(entry.pid)
                more = self.next(h, c.byref(entry))
            if c.get_last_error() != 18:  # ERROR_NO_MORE_FILES
                raise c.WinError(c.get_last_error())
            return found
        finally:
            ok(self.close(h))

    def sample(self):
        self.sightings.update(self.matching_pids())
        self.samples += 1

    def start(self):
        self.sample()  # initial synchronous native probe
        def collect():
            try:
                while not self.stop.wait(0.030):
                    self.sample()
            except Exception as exc:
                self.error = exc
        self.thread = threading.Thread(target=collect, daemon=True)
        self.thread.start()

    def check(self):
        assert self.error is None, self.error
        assert not self.sightings, "sampled a process with the synthetic verifier name"

    def finish(self):
        self.stop.set()
        self.thread.join(5)
        assert not self.thread.is_alive(), "native process sampler failed to stop"
        self.sample()
        self.check()
        assert self.samples >= 2, "no actual process observation interval"


class Console:
    def __init__(self):
        if os.name != "nt":
            raise RuntimeError("a real native Windows console is required")
        verify_abi()
        k, u = (c.WinDLL(dll, use_last_error=True) for dll in ("kernel32", "user32"))
        self.open = api(k, "CreateFileW", PTR, c.c_wchar_p, U32, U32, PTR, U32, U32, PTR)
        self.close = api(k, "CloseHandle", BOOL, PTR)
        self.info = api(k, "GetConsoleScreenBufferInfo", BOOL, PTR, c.POINTER(BufferInfo))
        self.read = api(k, "ReadConsoleOutputW", BOOL, PTR, c.POINTER(Cell), Coord, Coord, c.POINTER(Rect))
        self.write = api(k, "WriteConsoleInputW", BOOL, PTR, c.POINTER(Record), U32, c.POINTER(U32))
        self.new_buffer = api(k, "CreateConsoleScreenBuffer", PTR, U32, U32, PTR, U32, PTR)
        self.put = api(k, "WriteConsoleOutputCharacterW", BOOL, PTR, c.c_wchar_p, U32,
                       Coord, c.POINTER(U32))
        self.vk = api(u, "VkKeyScanW", I16, U16)
        self.scan = api(u, "MapVirtualKeyW", U32, U32, U32)
        clients = (U32 * 8)()
        count = ok(api(k, "GetConsoleProcessList", U32, c.POINTER(U32), U32)(clients, len(clients)))
        if count != 1 or clients[0] != os.getpid():
            raise RuntimeError("refusing to drive anything except our new, private console")
        self.seen = None

    @contextmanager
    def handle(self, device, access):
        # Always reopen CONOUT$: OMS can switch between main and alternate
        # screen buffers; an earlier handle can still name the inactive one.
        h = self.open(device, access, 3, None, 3, 0, None)  # share R/W, OPEN_EXISTING
        if h is None or h == PTR(-1).value:
            raise c.WinError(c.get_last_error())
        try:
            yield h
        finally:
            ok(self.close(h))

    @contextmanager
    def stream(self, device, mode):
        # CreateFile with OPEN_EXISTING on the actual console device, not
        # Python's file-create/truncate flags. Give Popen a native CRT
        # descriptor; Popen duplicates the handle for the private child.
        import msvcrt
        h = self.open(device, 0xc0000000, 3, None, 3, 0, None)
        if h is None or h == PTR(-1).value:
            raise c.WinError(c.get_last_error())
        try:
            fd = msvcrt.open_osfhandle(h, os.O_BINARY | os.O_RDWR)
        except Exception:
            ok(self.close(h))
            raise
        try:
            stream = os.fdopen(fd, mode, buffering=0)
        except Exception:
            os.close(fd)
            raise
        with stream:
            yield stream

    def read_view(self, h):
        info = BufferInfo()
        ok(self.info(h, c.byref(info)))
        region = Rect.from_buffer_copy(info.window)
        w = region.right - region.left + 1
        rows = region.bottom - region.top + 1
        if not (0 < w <= 1000 and 0 < rows <= 500):
            raise AssertionError(f"unsupported native console geometry {w}x{rows}")
        cells = (Cell * (w * rows))()
        ok(self.read(h, cells, Coord(w, rows), Coord(0, 0), c.byref(region)))
        if bytes(region) != bytes(info.window):
            return None
        lines = tuple("".join(chr(cells[j * w + x].utf16) for x in range(w))
                      for j in range(rows))
        return View(lines, info.cursor.y - region.top)

    def view(self):
        with self.handle("CONOUT$", 0x80000000) as h:
            self.seen = self.read_view(h)
            return self.seen

    def verify_visible_reader(self):
        # Passive driver self-test, before OMS even starts. A fresh native
        # screen buffer inherits the active window size. Never activate it,
        # change the renderer, or send any keys. Only the true active
        # viewport is admissible as evidence in the subsequent product test.
        active = self.view()
        spare = self.new_buffer(0xc0000000, 3, None, 1, None)
        if spare is None or spare == PTR(-1).value:
            raise c.WinError(c.get_last_error())
        try:
            info, done = BufferInfo(), U32()
            ok(self.info(spare, c.byref(info)))
            marker = "PRIVATE-INACTIVE-FIXTURE"
            ok(self.put(spare, marker, len(marker), Coord(info.window.left, info.window.top),
                        c.byref(done)))
            assert done.value == len(marker)
            inactive = self.read_view(spare)
            assert active and inactive and len(inactive.rows) == len(active.rows)
            assert len(inactive.rows[0]) == len(active.rows[0])
            assert inactive.has(marker) and not self.view().has(marker), "not reading the active viewport"
        finally:
            ok(self.close(spare))

    def key(self, vk, char=0, control=0):
        return [Record(1, KeyEvent(pressed, 1, vk, self.scan(vk, 0), char, control))
                for pressed in (1, 0)]

    def text(self, text):
        events = []
        for char in text:
            virt = self.vk(ord(char))
            if virt == -1 or (virt >> 8) not in (0, 1):
                raise ValueError("unavailable standard typing key on this native keyboard")
            events.extend(self.key(virt & 255, ord(char), 0x10 if virt >> 8 else 0))
        self.send(events)

    def send(self, events):
        records = (Record * len(events))(*events)
        with self.handle("CONIN$", 0x40000000) as h:  # GENERIC_WRITE
            wrote = U32()
            ok(self.write(h, records, len(records), c.byref(wrote)))
            assert wrote.value == len(records), "partial native input submission"

    def wait(self, child, predicate, label, *, stable=0, timeout=50):
        end, since = time.monotonic() + timeout, None
        while time.monotonic() < end:
            if child.poll() is not None:
                raise AssertionError(f"{label}: OMS exited {child.returncode}")
            frame = self.view()
            if frame is not None and predicate(frame):
                since = since if since is not None else time.monotonic()
                if time.monotonic() - since >= stable:
                    return frame
            else:
                since = None
            time.sleep(0.04)
        tail = [row.strip() for row in self.seen.rows if row.strip()][-12:] if self.seen else []
        raise AssertionError(f"{label}: timed out; last private viewport {ascii(tail)[:1400]}")
