"""Ordinary fullscreen advisor, synthetic tasks and loopback providers only."""
import json
from pathlib import Path
import sys

from fullscreen import caret_has, fixture, has, terminal, user_prompts


def exercise(binary):
    with fixture() as (server, work, env):
        cfg = Path(env["SAKANA_HOME"]) / "providers.json"
        providers = json.loads(cfg.read_text())
        providers["providers"].append(dict(providers["providers"][0], id="reviewer"))
        cfg.write_text(json.dumps(providers))
        with terminal(binary, work, env, 120, 32, (), None, shell=True) as ui:
            def send(line):
                ui.paste(line)
                ui.wait(caret_has(line), "composer: " + line)
                ui.key(b"\r")

            def note(text):
                def checked(s):
                    if has(s, "Unknown command /advisor"):
                        raise AssertionError("fresh fullscreen session: /advisor not registered")
                    return has(s, text) and caret_has("Ask OMS")(s)
                ui.wait(checked, text)

            ui.wait(caret_has("Ask OMS"), "fresh fullscreen session")
            send("/advisor status")
            note("Advisor: enabled")
            assert server.requests.empty()
            send("PRIVATE_MAIN_CANARY")
            note("piped-reply")
            main = server.requests.get(timeout=3)
            assert list(user_prompts(main)) == ["PRIVATE_MAIN_CANARY"]
            send("/advisor task Inspect the edge case")
            note("Task staged")
            send("/advisor diff + selected_hunk")
            note("Diff staged")
            send("/advisor evidence failure-line-22")
            note("Evidence staged")
            send("/advisor model reviewer/independent")
            note("Reviewer: reviewer/independent")
            send("/advisor review")
            note("Cross-provider review needs consent")
            send("/advisor deny")
            note("Nothing shared")
            assert server.requests.empty()
            send("/advisor review")
            note("Cross-provider review needs consent")
            send("/advisor share reviewer/independent")
            note("Advisor tokens: 37 in / 0 out")
            result = server.requests.get(timeout=3)
            assert result["model"] == "independent" and not result.get("tools")
            assert "PRIVATE_MAIN_CANARY" not in json.dumps(result)
            [packet] = list(user_prompts(result))
            assert all(s in packet for s in ("Inspect the edge case", "+ selected_hunk", "failure-line-22"))
            send("Continue ordinary work")
            note("piped-reply")
            main = server.requests.get(timeout=3)
            assert main["model"] == "local" and list(user_prompts(main)) == ["PRIVATE_MAIN_CANARY", "Continue ordinary work"]
            assert "selected_hunk" not in json.dumps(main)
            ui.quit()


if __name__ == "__main__":
    exercise(str(Path(sys.argv[1]).resolve()))
