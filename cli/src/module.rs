//! `module` subcommands: inspect, scaffold, build, and validate Wasm plugins.
//!
//! Registry listing merges the process registry with the user-install load
//! reports, so a module that failed to load is shown (and gates the exit
//! code) instead of silently disappearing. Explicit `module check` validates
//! a filesystem manifest without adding it to project config, routing on the
//! manifest's `kind`: `engine.wasm_module` probes the engine world, everything
//! else the middleware world.

use std::path::Path;

use anyhow::Result;
use sakanacode_core::engine::{check_engine_module, ENGINE_MODULE_KIND};
use sakanacode_core::middleware::{
    check_one_module, registered_middlewares, reload_user_middlewares, MiddlewareInfo,
    ModuleLoadError, ModuleLoadReport,
};
use sakanacode_core::project_config::{project_config_path, MiddlewareActivation};

mod build;
mod scaffold;

pub(super) const SOURCE_TREE_REQUIRED: &str = concat!(
    "plugin scaffolding and builds currently run only inside a Sakana Code source checkout; ",
    "could not find the protocol schemas, core/wit, and sdk/go/go.mod in any parent directory"
);

/// `module build`: derive the toolchain invocation from each manifest.
pub fn build_plugins(
    cwd: &Path,
    manifests: &[std::path::PathBuf],
    all: bool,
    check: bool,
) -> Result<()> {
    build::run(cwd, manifests, all, check)
}

/// `module new`: scaffold a plugin backed by the generated protocol types.
pub fn new_plugin(
    cwd: &Path,
    name: &str,
    kind: crate::cli::PluginKind,
    language: crate::cli::PluginLanguage,
    hooks: &[String],
    actions: &[String],
    rust_sdk_path: Option<&Path>,
) -> Result<()> {
    scaffold::run(cwd, name, kind, language, hooks, actions, rust_sdk_path)
}

/// The middleware stack's pre-spawn health, as the run gates care about it.
pub enum MiddlewareHealth {
    /// Middleware is off, or the project activation config is readable.
    Ok,
    /// The project activation config (`.sakana/config.toml`) exists but
    /// cannot be read or parsed.
    ConfigError(String),
    /// Installed middleware that is active for this project but cannot load.
    Broken(Vec<String>),
}

/// Probe the workspace's middleware health — the pre-spawn check.
///
/// Reloads the middleware directory so the probe reflects the current
/// on-disk state and returns the per-install load reports. Compilation is
/// cached process-wide, so the reload re-verifies rather than recompiles.
pub fn middleware_health(cwd: &Path) -> MiddlewareHealth {
    if kill_switch_off() {
        return MiddlewareHealth::Ok;
    }
    match MiddlewareActivation::load(&project_config_path(cwd)) {
        Ok(config) if !config.enabled => MiddlewareHealth::Ok,
        Ok(config) => {
            let broken = active_broken_modules(&reload_user_middlewares(), &config);
            if broken.is_empty() {
                MiddlewareHealth::Ok
            } else {
                MiddlewareHealth::Broken(broken)
            }
        }
        Err(e) => MiddlewareHealth::ConfigError(e.to_string()),
    }
}

fn active_broken_modules(
    reports: &[ModuleLoadReport],
    config: &MiddlewareActivation,
) -> Vec<String> {
    reports
        .iter()
        .filter(|report| {
            report.error.is_some()
                && report
                    .module_id
                    .as_deref()
                    .is_none_or(|id| config.module_enabled(id))
        })
        .map(|report| {
            let name = module_name(&report.module_id, &report.manifest_path);
            format!("{name}: {}", report.error.as_ref().expect("filtered error"))
        })
        .collect()
}

/// `module list`: every process-registered middleware plus every user install
/// that FAILED to load, with this project's activation state. `--json` emits
/// one machine-readable array instead.
///
/// # Errors
/// Exits non-zero when any enabled module is broken — the sakanacode-module CI
/// gate.
pub fn list(cwd: &Path, verbose: bool, json: bool) -> Result<()> {
    let paint = Paint::stdout();
    let config_path = project_config_path(cwd);
    let config = MiddlewareActivation::load(&config_path)
        .map_err(|e| anyhow::anyhow!("read {}: {e}", config_path.display()))?;

    // The reload runs the same probe a session performs and returns the
    // per-install reports — a module that failed to load exists only there,
    // never in the registry.
    let reports = reload_user_middlewares();
    let mut rows: Vec<Row> = registered_middlewares()
        .iter()
        .map(|middleware| Row::from_info(middleware, &config, cwd))
        .collect();
    rows.extend(
        reports
            .iter()
            .filter(|report| report.error.is_some())
            .map(|report| Row::from_failure(report, &config, cwd)),
    );

    if json {
        println!("{}", serde_json::to_string(&rows)?);
    } else {
        render_table(&rows, &config, &config_path, cwd, verbose, &paint);
    }

    let broken: Vec<&str> = rows
        .iter()
        .filter(|row| row.enabled && row.error.is_some())
        .map(|row| row.name.as_str())
        .collect();
    anyhow::ensure!(
        broken.is_empty(),
        "enabled module(s) failed to load: {}",
        broken.join(", ")
    );
    Ok(())
}

/// The human table for `list`.
fn render_table(
    rows: &[Row],
    config: &MiddlewareActivation,
    config_path: &Path,
    cwd: &Path,
    verbose: bool,
    paint: &Paint,
) {
    let mut header = format!(
        "{} {} {}",
        paint.bold("modules"),
        paint.dim(&format!("· {} ·", display_path(config_path, cwd))),
        if config.enabled {
            "middleware enabled".to_string()
        } else {
            paint.dim("middleware disabled")
        },
    );
    if kill_switch_off() {
        header.push_str(&paint.dim(" · SAKANA_MIDDLEWARE=0 — nothing will load"));
    }
    println!("{header}");

    let name_w = rows
        .iter()
        .map(|r| r.name.chars().count())
        .max()
        .unwrap_or(0);
    let (mut ok, mut off, mut off_failing, mut any_failure) = (0usize, 0usize, 0usize, false);
    for row in rows {
        let state = if row.enabled {
            "enabled ".to_string()
        } else {
            off += 1;
            paint.dim("disabled")
        };
        // Pad BEFORE painting: ANSI escapes must not count as width.
        let padded = pad(&row.name, name_w);
        match &row.code {
            None => {
                ok += usize::from(row.enabled);
                println!(
                    "  {}  {padded}  {state}  {}",
                    paint.ok("ok    "),
                    paint.dim(&row.source),
                );
            }
            Some(code) => {
                any_failure = true;
                if !row.enabled {
                    off_failing += 1;
                }
                println!(
                    "  {}  {}  {state}  {}  {}",
                    paint.fail("failed"),
                    paint.bold(&padded),
                    paint.fail(code),
                    paint.dim(&row.source),
                );
                if verbose {
                    // The full log, indented under its row — multi-line
                    // compile errors survive intact. The code already heads
                    // the row, so drop its duplicate from the first line.
                    let full = row.error.as_deref().unwrap_or_default();
                    let body = full.strip_prefix(&format!("{code} ")).unwrap_or(full);
                    for line in body.lines() {
                        println!("          {}", paint.dim(line));
                    }
                }
            }
        }
    }

    if !verbose && any_failure {
        println!("{}", paint.dim("(--verbose shows full error logs)"));
    }
    let broken = rows
        .iter()
        .filter(|r| r.enabled && r.code.is_some())
        .count();
    let mut parts = vec![format!("{ok} ok")];
    if broken > 0 {
        parts.push(paint.fail(&format!("{broken} broken")));
    }
    if off > 0 {
        let failing = if off_failing > 0 {
            // Disabled failures never gate a run, but they should not hide.
            format!(" ({off_failing} failing)")
        } else {
            String::new()
        };
        parts.push(paint.dim(&format!("{off} disabled{failing}")));
    }
    println!("{}", parts.join(&paint.dim(" · ")));
}

/// `module check <manifest>`: the full load probe for one manifest.
///
/// # Errors
/// When the probe fails at any stage (manifest, compile, instantiate).
pub fn check(cwd: &Path, manifest: &Path) -> Result<()> {
    let paint = Paint::stdout();
    let path = if manifest.is_absolute() {
        manifest.to_path_buf()
    } else {
        cwd.join(manifest)
    };
    let is_engine = manifest_kind(&path).as_deref() == Some(ENGINE_MODULE_KIND);
    let report = if is_engine {
        check_engine_module(&path)
    } else {
        check_one_module(&path)
    };
    let name = module_name(&report.module_id, &report.manifest_path);
    match report.error {
        None => {
            println!(
                "{}  {}  {}{}",
                paint.ok("ok"),
                paint.bold(&name),
                if is_engine {
                    paint.dim("engine  ")
                } else {
                    String::new()
                },
                paint.dim(&display_path(&report.manifest_path, cwd)),
            );
            Ok(())
        }
        Some(e) => anyhow::bail!("{name}: {e}"),
    }
}

/// The `kind` a manifest declares, for routing only. An unreadable or
/// unparseable manifest falls through to the middleware probe, whose report
/// carries the actual failure.
fn manifest_kind(path: &Path) -> Option<String> {
    #[derive(serde::Deserialize)]
    struct KindProbe {
        #[serde(default)]
        kind: String,
    }
    let text = std::fs::read_to_string(path).ok()?;
    let probe: KindProbe = toml::from_str(&text).ok()?;
    (!probe.kind.is_empty()).then_some(probe.kind)
}

/// One module row, shared by the table and `--json`.
#[derive(serde::Serialize)]
struct Row {
    name: String,
    enabled: bool,
    /// The bracketed error code (`[component.invalid]`), if the load failed.
    code: Option<String>,
    /// The full load error, if the load failed.
    error: Option<String>,
    /// Manifest path (or the `embedded:` locator) for humans.
    source: String,
}

impl Row {
    fn from_info(info: &MiddlewareInfo, config: &MiddlewareActivation, cwd: &Path) -> Self {
        Self {
            name: info.id.clone(),
            enabled: config.enabled && config.module_enabled(&info.id),
            code: None,
            error: None,
            source: display_path(Path::new(&info.source), cwd),
        }
    }

    /// A row for a user install that failed to load — such a module never
    /// reaches the registry, so it only exists in the load reports. An
    /// id-less failure (unreadable manifest) counts as enabled: it cannot be
    /// disabled by id, and a session would hit the same error.
    fn from_failure(report: &ModuleLoadReport, config: &MiddlewareActivation, cwd: &Path) -> Self {
        Self {
            name: module_name(&report.module_id, &report.manifest_path),
            enabled: config.enabled
                && report
                    .module_id
                    .as_deref()
                    .is_none_or(|id| config.module_enabled(id)),
            code: report.error.as_ref().map(error_code),
            error: report.error.as_ref().map(ToString::to_string),
            source: display_path(&report.manifest_path, cwd),
        }
    }
}

/// Whether the core's middleware kill-switch is set to off.
pub(crate) fn kill_switch_off() -> bool {
    matches!(
        std::env::var("SAKANA_MIDDLEWARE").as_deref(),
        Ok("0") | Ok("off") | Ok("false")
    )
}

/// The bracketed error code (`[component.invalid]`), via the error's serde
/// form — the fields themselves are core-internal.
fn error_code(e: &ModuleLoadError) -> String {
    serde_json::to_value(e)
        .ok()
        .and_then(|v| v.get("code").and_then(|c| c.as_str().map(String::from)))
        .map_or_else(|| flatten(&e.to_string()), |code| format!("[{code}]"))
}

/// Pad to `width` by CHARACTER count (byte-length padding misaligns any
/// multibyte name).
fn pad(text: &str, width: usize) -> String {
    let len = text.chars().count();
    format!("{text}{}", " ".repeat(width.saturating_sub(len)))
}

/// One table cell from a possibly multi-line error: whitespace collapsed,
/// clipped to keep the row a row.
fn flatten(text: &str) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() > 160 {
        let clipped: String = flat.chars().take(159).collect();
        format!("{clipped}…")
    } else {
        flat
    }
}

/// The module's own id when the manifest parsed; its file stem otherwise.
fn module_name(id: &Option<String>, manifest_path: &Path) -> String {
    id.clone().unwrap_or_else(|| {
        manifest_path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| manifest_path.display().to_string())
    })
}

/// A path for humans: canonicalized, shown relative to `cwd` when inside it.
fn display_path(path: &Path, cwd: &Path) -> String {
    let clean = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let base = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
    match clean.strip_prefix(&base) {
        Ok(rel) => rel.display().to_string(),
        Err(_) => clean.display().to_string(),
    }
}

/// ANSI paint, active only on a tty without `NO_COLOR` — the same discipline
/// codex uses for its exec output.
struct Paint {
    on: bool,
}

impl Paint {
    fn stdout() -> Self {
        use std::io::IsTerminal;
        Self {
            on: std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none(),
        }
    }
    fn ok(&self, s: &str) -> String {
        self.wrap("\x1b[32m", s) // green
    }
    fn fail(&self, s: &str) -> String {
        self.wrap("\x1b[31m", s) // red
    }
    fn dim(&self, s: &str) -> String {
        self.wrap("\x1b[2m", s)
    }
    fn bold(&self, s: &str) -> String {
        self.wrap("\x1b[1m", s)
    }
    fn wrap(&self, code: &str, s: &str) -> String {
        if self.on {
            format!("{code}{s}\x1b[0m")
        } else {
            s.to_string()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn workspace(tag: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("sakanacode-module-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".sakana")).unwrap();
        dir
    }

    /// `check` routes an engine manifest to the engine probe: the core's own
    /// engine fixture checks ok, and a broken engine manifest fails with the
    /// engine probe's staged error (not the middleware `wrong_kind` it would
    /// hit on the middleware path).
    #[test]
    fn check_routes_engine_manifests_to_the_engine_probe() {
        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../test_modules/std_engine/manifest.toml");
        assert_eq!(manifest_kind(&fixture).as_deref(), Some(ENGINE_MODULE_KIND));
        let dir = workspace("engine-check");
        assert!(check(&dir, &fixture).is_ok());

        // An engine manifest with a missing Wasm component must still fail.
        std::fs::write(
            dir.join("engine.toml"),
            "name = \"e\"\nkind = \"engine.wasm_module\"\napi_version = \"1.0.0\"\nsource = \"./missing.wasm\"\n",
        )
        .unwrap();
        check(&dir, Path::new("engine.toml")).expect_err("missing wasm must fail");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn health_accepts_activation_only_config() {
        let dir = workspace("health");
        std::fs::write(
            dir.join(".sakana/config.toml"),
            "[runtime.middleware_activation]\nenabled = false\n[runtime.middleware.modules_activation]\n\"@std/skills-loader\" = false\n",
        )
        .unwrap();
        assert!(matches!(middleware_health(&dir), MiddlewareHealth::Ok));
        assert!(list(&dir, false, false).is_ok());
    }

    #[test]
    fn explicit_manifest_check_is_independent_of_project_config() {
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../test_modules/invalid-middleware/00-valid/manifest.toml");
        assert!(check(Path::new(env!("CARGO_MANIFEST_DIR")), &fixture).is_ok());
    }

    /// A failing user install shows up as a row (with code and error) and
    /// gates the exit code exactly when it counts as enabled.
    #[test]
    fn failed_report_rows_carry_code_error_and_enabled_gate() {
        let config = MiddlewareActivation::default(); // enabled, no per-module flags
        let report = ModuleLoadReport {
            manifest_path: std::path::PathBuf::from("/nowhere/broken/manifest.toml"),
            module_id: None,
            error: Some(ModuleLoadError::component(
                "component.invalid",
                "not a component",
            )),
        };
        let row = Row::from_failure(&report, &config, Path::new("/nowhere"));
        assert_eq!(row.name, "manifest");
        assert!(row.enabled, "id-less failures cannot be disabled");
        assert_eq!(row.code.as_deref(), Some("[component.invalid]"));
        assert!(row.error.as_deref().unwrap().contains("not a component"));

        let disabled = MiddlewareActivation {
            enabled: false,
            module_activation_flags: Default::default(),
        };
        assert!(!Row::from_failure(&report, &disabled, Path::new("/nowhere")).enabled);
    }

    #[test]
    fn padding_counts_characters_not_bytes() {
        assert_eq!(pad("ab", 4), "ab  ");
        assert_eq!(pad("héllo", 6), "héllo ");
        assert_eq!(pad("ab", 1), "ab");
    }
}
