"""Real fullscreen dispatcher, private PNG clipboard and loopback Responses."""
import base64
import os
from pathlib import Path
import struct
import sys
import zlib

from fullscreen import caret_has, fixture, has, terminal


def pixel(rgb):
    def chunk(tag, data):
        return (struct.pack(">I", len(data)) + tag + data
                + struct.pack(">I", zlib.crc32(tag + data)))
    return (b"\x89PNG\r\n\x1a\n"
            + chunk(b"IHDR", struct.pack(">2I5B", 1, 1, 8, 2, 0, 0, 0))
            + chunk(b"IDAT", zlib.compress(b"\0" + bytes(rgb)))
            + chunk(b"IEND", b""))


def parts(request):
    user = [item["content"] for item in request["input"] if item.get("role") == "user"][-1]
    return [(p["type"], p.get("text") if p["type"] == "input_text" else
             base64.b64decode(p["image_url"].removeprefix("data:image/png;base64,"), validate=True))
            for p in user]


def exercise(binary):
    a, b, c = [pixel(rgb) for rgb in [(255, 0, 0), (0, 255, 0), (0, 0, 255)]]
    name = "tui::app::clipboard::image_pty::screenshots_through_fullscreen"
    with fixture() as (server, work, env):
        slot = work.parent / "clipboard.png"
        staging = work.parent / "stage"
        staging.mkdir()
        env.update(OMS_FIXTURE_PNG_SLOT=str(slot), TMPDIR=str(staging))
        with terminal(binary, work, env, 120, 36, ("--exact", name, "--nocapture"), None) as ui:
            def see(text):
                return ui.wait(caret_has(text), "composer: " + text)

            def put(data, trigger):
                slot.write_bytes(data)
                trigger()

            def ctrl_v():
                ui.key(b"\x16")

            assert see("Ask OMS")["type"] == "alternate"
            ui.paste("compare ")
            see("compare ")
            put(a, lambda: ui.paste(""))
            see("compare [Image #1]")
            put(b, lambda: ui.paste(""))
            see("compare [Image #1][Image #2]")
            ui.key(b"\x7f")  # delete B atomically; the surviving image keeps its ID
            see("compare [Image #1]")
            ui.key(b"\x1b[D")  # before A
            put(c, lambda: ui.paste(""))
            expected = "compare [Image #3][Image #1]"
            see(expected)
            ui.key(b"\x13")
            see("Ask OMS")
            ui.key(b"\x13")
            see(expected)
            assert not list(work.glob(".sakana/sessions/*.files/*"))
            ui.key(b"\r")
            assert parts(server.requests.get(timeout=20)) == [
                ("input_text", expected), ("input_image", c), ("input_image", a)]
            files = sorted(work.glob(".sakana/sessions/*.files/*"))
            assert {(p.name.split("-", 1)[1], p.read_bytes()) for p in files} == {
                ("screenshot-3.png", c), ("screenshot-1.png", a)}, [p.name for p in files]
            assert not list(staging.iterdir()), "submission left temporary screenshot files"
            ui.wait(lambda s: has(s, "piped-reply") and not has(s, "esc interrupt"), "first reply")
            put(b, ctrl_v)
            see("[Image #1]")
            slot.unlink()
            ctrl_v()
            ui.wait(lambda s: has(s, "No PNG image available") and caret_has("[Image #1]")(s),
                    "unavailable image leaves the existing draft intact")
            ui.key(b"\r")
            assert parts(server.requests.get(timeout=20)) == [
                ("input_text", "[Image #1]"), ("input_image", b)]
            ui.wait(lambda s: caret_has("Ask OMS")(s) and not has(s, "esc interrupt"), "second reply")
            ui.quit()
            assert server.requests.empty()


if __name__ == "__main__":
    exercise(os.path.abspath(sys.argv[1]))
