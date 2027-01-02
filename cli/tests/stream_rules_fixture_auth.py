"""Files-backed-only stream-rule fixtures and explicit loopback fake-key binding."""

import json
import os
from pathlib import Path
import socket
import stat

# Fixed test-only literals, not a configured provider key or inherited value.
FIXTURE_KEY_ENV = "OMS_STREAM_RULES_LOCAL_FIXTURE_KEY"
FIXTURE_KEY_VALUE = "oms-test-only-loopback-fixture-key"
FIXTURE_BEARER = "Bearer " + FIXTURE_KEY_VALUE

_ENV_FIELDS = {"HOME", "PATH", "TERM", "SAKANA_HOME", "SAKANA_MODEL",
               "SAKANA_PROVIDER", "SAKANA_THEME", "NO_PROXY",
               "HTTPS_PROXY", "HTTP_PROXY", "ALL_PROXY"}


def require_files_backend_flag(argv):
    """Consume an explicit, single caller attestation of a files/memory build.

    The linked Rust wrappers check the backend statically before passing this
    flag. A standalone caller must positively know the binary's backend from
    its build; the flag is not discovery or a way to make an OS store safe.
    Never run these fixture families against a keychain or unknown backend.
    """
    if argv[1:].count("--files-backend") != 1:
        raise SystemExit("stream-rule fixtures require exactly one --files-backend attestation")
    argv.remove("--files-backend")


def _require(condition, message):
    # Do not rely on Python assertions being enabled for fixture isolation.
    # Failure messages deliberately contain no environment values or headers.
    if not condition:
        raise AssertionError(message)


def _loopback_endpoint(server):
    port = server.server_port
    _require(type(port) is int and 0 < port < 65536, "invalid fixture port")
    address = ("127.0.0.1", port)
    _require(server.socket.family == socket.AF_INET
             and server.server_address == address
             and server.socket.getsockname() == address,
             "fixture listener is not bound to the expected IPv4 loopback socket")
    return f"http://127.0.0.1:{port}"


def _fixture_home(env, endpoint, *, bound):
    _require(type(env) is dict, "fixture environment must be an isolated dictionary")
    allowed = _ENV_FIELDS | {"LLVM_PROFILE_FILE"}
    if bound:
        allowed |= {FIXTURE_KEY_ENV, "XDG_CONFIG_HOME"}
    _require(_ENV_FIELDS <= env.keys() <= allowed, "unexpected fixture environment fields")
    _require(env["PATH"] == os.defpath and env["TERM"] == "xterm-256color"
             and env["SAKANA_THEME"] == "dark"
             and env["SAKANA_PROVIDER"] == "fixture" and env["SAKANA_MODEL"] == "local"
             and env["NO_PROXY"] == "127.0.0.1"
             and all(env[name] == endpoint for name in ("HTTPS_PROXY", "HTTP_PROXY", "ALL_PROXY")),
             "unexpected fixture route or environment")
    home = Path(env["HOME"])
    cfg = Path(env["SAKANA_HOME"])
    _require(home.is_absolute() and cfg == home / "cfg",
             "fixture config must be inside its disposable HOME")
    _require(not home.is_symlink() and home.is_dir()
             and home.resolve() != Path.home().resolve()
             and not cfg.is_symlink() and cfg.is_dir()
             and cfg.resolve().parent == home.resolve(),
             "fixture HOME or config is not an isolated directory")
    if "XDG_CONFIG_HOME" in env:
        _require(env["XDG_CONFIG_HOME"] == str(home / ".config"),
                 "unexpected fixture middleware-config overlay")
    return cfg


def _regular_fixture_file(path):
    try:
        info = path.lstat()
    except OSError:
        raise AssertionError("missing fixture configuration file") from None
    _require(stat.S_ISREG(info.st_mode) and info.st_nlink == 1,
             "fixture configuration must be an independent regular file")
    return info


def rewrite_fixture_config(path, previous, replacement):
    """Write only the expected fixture-owned config, never follow a link.

    None denotes the initial, absent config of the synthetic subscription.
    For existing files verify the exact previous bytes before overwriting.
    """
    try:
        if previous is None:
            # Exclusive creation also rejects a dangling link or other entry.
            with path.open("xb") as config:
                config.write(replacement)
            return
        initial = _regular_fixture_file(path)
        # O_NONBLOCK avoids blocking if a nonregular entry was substituted
        # between the lstat and open. fstat checks the actually opened file.
        fd = os.open(path, os.O_RDWR | os.O_NOFOLLOW | os.O_NONBLOCK)
        with os.fdopen(fd, "r+b") as config:
            info = os.fstat(config.fileno())
            _require(stat.S_ISREG(info.st_mode) and info.st_nlink == 1
                     and (info.st_dev, info.st_ino) == (initial.st_dev, initial.st_ino),
                     "fixture configuration was replaced")
            _require(config.read(len(previous) + 1) == previous,
                     "unexpected fixture configuration content")
            config.seek(0)
            config.write(replacement)
            config.truncate()
    except OSError:
        raise AssertionError("cannot safely rewrite fixture configuration") from None


def _unique_object(pairs):
    result = {}
    for name, value in pairs:
        _require(name not in result, "duplicate fixture provider field")
        result[name] = value
    return result


def _provider_table(cfg, endpoint, *, bound):
    path = cfg / "providers.json"
    _regular_fixture_file(path)
    try:
        actual = json.loads(path.read_text(encoding="utf-8"), object_pairs_hook=_unique_object)
    except (OSError, ValueError):
        raise AssertionError("invalid fixture provider table") from None
    provider = {"id": "fixture", "reasoning_efforts": ["low"], "base_url": endpoint}
    if bound:
        provider["env_keys"] = {"api_key": FIXTURE_KEY_ENV}
    expected = {"providers": [provider]}
    _require(actual == expected, "unexpected fixture provider profile or key binding")
    return path, actual


def bind_loopback_fixture_key(env, server):
    """Bind only the just-created, unconfigured loopback fixture's fake key."""
    endpoint = _loopback_endpoint(server)
    _require(not hasattr(server, "expected_fixture_bearer"),
             "fixture server already has an authorization binding")
    cfg = _fixture_home(env, endpoint, bound=False)
    _require({entry.name for entry in cfg.iterdir()} == {"config.toml", "providers.json"},
             "fixture configuration was not freshly created")
    config = cfg / "config.toml"
    _regular_fixture_file(config)
    _require(config.read_text(encoding="utf-8") == "[runtime.client]\nweb_search = false\n",
             "unexpected initial fixture configuration")
    path, table = _provider_table(cfg, endpoint, bound=False)
    table["providers"][0]["env_keys"] = {"api_key": FIXTURE_KEY_ENV}
    path.write_text(json.dumps(table), encoding="utf-8")
    env[FIXTURE_KEY_ENV] = FIXTURE_KEY_VALUE
    server.expected_fixture_bearer = FIXTURE_BEARER
    verify_loopback_fixture_key(env, server)


def verify_loopback_fixture_key(env, server):
    """Before every flat CLI launch, ensure the fixture cannot fall back."""
    endpoint = _loopback_endpoint(server)
    cfg = _fixture_home(env, endpoint, bound=True)
    _require(env.get(FIXTURE_KEY_ENV) == FIXTURE_KEY_VALUE
             and getattr(server, "expected_fixture_bearer", None) == FIXTURE_BEARER,
             "fixture fake-key binding was lost or changed")
    _regular_fixture_file(cfg / "config.toml")
    _provider_table(cfg, endpoint, bound=True)


def has_loopback_fixture_auth(headers, server):
    """The local peer accepts exactly one header with the bound fake bearer."""
    return (getattr(server, "expected_fixture_bearer", None) == FIXTURE_BEARER
            and headers.get_all("Authorization", []) == [FIXTURE_BEARER])
