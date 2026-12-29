"""Real fullscreen dispatcher, private PNG clipboard and loopback Responses."""
import base64
import os
import json
from http.server import ThreadingHTTPServer
import threading
import tempfile
import traceback
from pathlib import Path
import struct
import sys
import zlib

from fullscreen import caret_has, fixture, has, setup, terminal

HARNESS = ("--exact", "tui::app::clipboard::image_pty::screenshots_through_fullscreen", "--nocapture")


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
    with fixture() as (server, work, env):
        slot = work.parent / "clipboard.png"
        staging = work.parent / "stage"
        staging.mkdir()
        env.update(OMS_FIXTURE_PNG_SLOT=str(slot), TMPDIR=str(staging))
        with terminal(binary, work, env, 120, 36, HARNESS, None) as ui:
            def see(text):
                # The terminal view strips trailing blanks. Match the entire
                # edited row, so an old frame with one more chip cannot pass.
                match = (caret_has(text) if text == "Ask OMS" else
                         lambda state: state["live"][state["cursor"]].endswith("› " + text.rstrip()))
                return ui.wait(match, "composer: " + text)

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


def unsupported(binary):
    # A real native Messages client bound to a synthetic gateway, not an
    # inference about the model's name. This proxy cannot forward traffic.
    from anthropic_provider import BASE, Claude, GATE, GATE_KEY, MODEL
    from provider_presets import Loopback, ephemeral_tls

    with tempfile.TemporaryDirectory() as tmp, ThreadingHTTPServer(("127.0.0.1", 0), Loopback) as server:
        root = Path(tmp)
        catalog = threading.Event()

        class Gateway(Claude):
            def serve(self, method):
                super().serve(method)
                if method == "GET":
                    catalog.set()

        server.hosts, server.model_api = {GATE}, Gateway
        server.tls = ephemeral_tls(root, server.hosts)
        server.phase, server.gateway_tools = "text", True
        server.errors, server.posts, server.traffic, server.routes = [], [], [], []
        work, env = setup(root, server)
        cfg = Path(env["SAKANA_HOME"])
        (cfg / "providers.json").write_text(json.dumps({"providers": [
            {"builtin": "anthropic-gateway", "base_url": BASE}]}))
        slot = root / "clipboard.png"
        slot.write_bytes(pixel((22, 66, 88)))
        env.update(OMS_FIXTURE_PNG_SLOT=str(slot), SAKANA_PROVIDER="anthropic-gateway",
                   SAKANA_MODEL=MODEL, OMS_ANTHROPIC_GATEWAY_KEY_ENDPOINT=BASE,
                   OMS_ANTHROPIC_GATEWAY_API_KEY=GATE_KEY, SSL_CERT_FILE=str(root / "ca.pem"))
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            with terminal(binary, work, env, 120, 36, HARNESS, None) as ui:
                ui.wait(caret_has("Ask OMS"), "ready")
                assert catalog.wait(30), ("gateway catalog did not finish", server.traffic, server.errors)
                ui.paste("keep ")
                ui.wait(caret_has("keep"), "typed draft")
                ui.paste("")
                ui.wait(caret_has("keep [Image #1]"), "attached")
                ui.key(b"\r")
                ui.wait(lambda s: has(s, "does not support image input")
                        and caret_has("keep [Image #1]")(s), "draft and image remain editable")
                assert server.traffic and all(method == "GET" for method, _, _ in server.traffic)
                assert not list(work.glob(".sakana/sessions/*.files/*"))
                # Only an explicit deletion releases the attachment; text
                # should then reach the same mock (not a different route).
                ui.key(b"\x7f")
                ui.wait(lambda s: s["live"][s["cursor"]].endswith("› keep"), "image removed")
                ui.key(b"\r")
                ui.wait(lambda s: has(s, "fixture-complete") and not has(s, "esc interrupt"),
                        "text-only retry")
                assert server.posts == [GATE] and not server.errors
                ui.quit()
        finally:
            server.shutdown()
            thread.join()


if __name__ == "__main__":
    exe = os.path.abspath(sys.argv[1])
    failures = []
    for scenario in (exercise, unsupported):
        try:
            scenario(exe)
        except Exception:
            traceback.print_exc()
            failures.append(scenario.__name__)
    if failures:
        raise SystemExit("Failed fullscreen screenshot scenarios: " + ", ".join(failures))
