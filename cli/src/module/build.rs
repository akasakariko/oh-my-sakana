//! Manifest-driven plugin builds.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{bail, ensure, Context, Result};
use sakanacode_core::engine::EngineBuilder;
use sakanacode_core::middleware::check_one_module;
use sakanacode_core::tools::wasm::{WasmTool, WasmToolManifest};
use sakanacode_core::WasmManifest;
use semver::Version;
use serde::Deserialize;

use super::SOURCE_TREE_REQUIRED;

const MIDDLEWARE_KIND: &str = "middleware.wasm_module";
const MIDDLEWARE_API_VERSION: Version = Version::new(1, 0, 0);
const TOOL_KIND: &str = "tool.wasm_module";
const TOOL_API_VERSION: Version = Version::new(1, 0, 0);
const ENGINE_KIND: &str = "engine.wasm_module";
const ENGINE_API_VERSION: Version = Version::new(1, 0, 0);

#[derive(Debug, Default, Deserialize)]
struct ManifestBuild {
    #[serde(default)]
    toolchain: String,
    #[serde(default)]
    strip: bool,
}

#[derive(Debug, Default, Deserialize)]
struct ManifestLinks {
    #[serde(default)]
    wasi: bool,
}

/// Kind-agnostic manifest projection used only by plugin build tooling.
#[derive(Debug, Deserialize)]
pub(super) struct PluginBuildManifest {
    name: String,
    kind: String,
    api_version: Version,
    source: String,
    #[serde(default)]
    build: ManifestBuild,
    #[serde(default)]
    links: ManifestLinks,
}

#[derive(Deserialize)]
struct PluginBuildTablePresence {
    #[serde(default)]
    build: Option<serde::de::IgnoredAny>,
}

impl PluginBuildManifest {
    pub(super) fn from_toml(text: &str) -> Result<Self, toml::de::Error> {
        toml::from_str(text)
    }

    fn declares_build(text: &str) -> bool {
        toml::from_str::<PluginBuildTablePresence>(text)
            .is_ok_and(|manifest| manifest.build.is_some())
    }

    fn name(&self) -> &str {
        &self.name
    }

    pub(super) fn kind(&self) -> &str {
        &self.kind
    }

    fn api_version(&self) -> &Version {
        &self.api_version
    }

    pub(super) fn source(&self) -> &str {
        &self.source
    }

    #[cfg(test)]
    pub(super) fn toolchain(&self) -> &str {
        &self.build.toolchain
    }

    #[cfg(test)]
    pub(super) fn wasi(&self) -> bool {
        self.links.wasi
    }

    fn build(&self) -> &ManifestBuild {
        &self.build
    }

    fn links(&self) -> &ManifestLinks {
        &self.links
    }
}

/// Build explicit manifests, or every build-enabled manifest below `cwd`.
pub fn run(cwd: &Path, manifests: &[PathBuf], all: bool, check: bool) -> Result<()> {
    let manifest_paths = select_manifests(cwd, manifests, all)?;
    ensure!(
        !manifest_paths.is_empty(),
        "no build-enabled manifests found"
    );

    let repo_root = find_repo_root(cwd)
        .or_else(|| {
            manifest_paths
                .iter()
                .filter_map(|path| path.parent())
                .find_map(find_repo_root)
        })
        .context(SOURCE_TREE_REQUIRED)?;
    let repo_root = repo_root
        .canonicalize()
        .with_context(|| format!("resolve repository root {}", repo_root.display()))?;

    let modules = manifest_paths
        .iter()
        .map(|path| BuildModule::load(path, &repo_root))
        .collect::<Result<Vec<_>>>()?;
    check_prerequisites(&modules)?;

    for module in &modules {
        build_one(module, &repo_root, check)?;
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PluginKind {
    Middleware,
    Tool,
    Engine,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Toolchain {
    TinyGo,
    CargoComponent,
}

#[derive(Debug)]
struct BuildModule {
    name: String,
    manifest_path: PathBuf,
    module_dir: PathBuf,
    output_path: PathBuf,
    output_name: String,
    kind: PluginKind,
    toolchain: Toolchain,
    links_wasi: bool,
    strip: bool,
}

impl BuildModule {
    fn load(manifest_path: &Path, repo_root: &Path) -> Result<Self> {
        let manifest_path = manifest_path
            .canonicalize()
            .with_context(|| format!("resolve manifest {}", manifest_path.display()))?;
        ensure!(
            manifest_path.starts_with(repo_root),
            "manifest {} is outside the Sakana Code source tree {}",
            manifest_path.display(),
            repo_root.display()
        );
        let text = fs::read_to_string(&manifest_path)
            .with_context(|| format!("read manifest {}", manifest_path.display()))?;
        let raw = PluginBuildManifest::from_toml(&text)
            .with_context(|| format!("parse manifest {}", manifest_path.display()))?;
        ensure!(
            !raw.name().trim().is_empty(),
            "manifest name must not be empty"
        );

        let kind = match raw.kind() {
            MIDDLEWARE_KIND => {
                ensure!(
                    raw.api_version() == &MIDDLEWARE_API_VERSION,
                    "{} uses api_version {}; expected {MIDDLEWARE_API_VERSION}",
                    raw.name(),
                    raw.api_version()
                );
                PluginKind::Middleware
            }
            TOOL_KIND => {
                ensure!(
                    raw.api_version() == &TOOL_API_VERSION,
                    "{} uses api_version {}; expected {TOOL_API_VERSION}",
                    raw.name(),
                    raw.api_version()
                );
                PluginKind::Tool
            }
            ENGINE_KIND => {
                ensure!(
                    raw.api_version() == &ENGINE_API_VERSION,
                    "{} uses api_version {}; expected {ENGINE_API_VERSION}",
                    raw.name(),
                    raw.api_version()
                );
                PluginKind::Engine
            }
            other => bail!("{} has unsupported plugin kind {other:?}", raw.name()),
        };
        let toolchain = match raw.build().toolchain.as_str() {
            "tinygo" => Toolchain::TinyGo,
            "cargo-component" => Toolchain::CargoComponent,
            "" => bail!(
                "{} has no build.toolchain; expected tinygo or cargo-component",
                raw.name()
            ),
            other => bail!("{} has unsupported build toolchain {other:?}", raw.name()),
        };

        let module_dir = manifest_path
            .parent()
            .context("manifest has no parent directory")?
            .to_path_buf();
        let source = Path::new(raw.source());
        ensure!(
            !source.as_os_str().is_empty(),
            "{} has an empty source",
            raw.name()
        );
        ensure!(
            source.is_relative(),
            "{} source must be relative to its manifest",
            raw.name()
        );
        ensure!(
            source.extension() == Some(OsStr::new("wasm")),
            "{} source must name a .wasm artifact",
            raw.name()
        );
        let output_name = source
            .file_name()
            .context("manifest source must name a file")?
            .to_string_lossy()
            .into_owned();
        let lexical_output = normalize_path(&module_dir.join(source));
        let output_parent = lexical_output
            .parent()
            .context("artifact path has no parent directory")?;
        ensure!(
            output_parent.is_dir(),
            "artifact directory does not exist: {}",
            output_parent.display()
        );
        let output_parent = output_parent
            .canonicalize()
            .with_context(|| format!("resolve artifact directory {}", output_parent.display()))?;
        ensure!(
            output_parent.starts_with(repo_root),
            "{} source resolves outside the Sakana Code source tree",
            raw.name()
        );
        let output_path = output_parent.join(&output_name);
        if let Ok(metadata) = fs::symlink_metadata(&output_path) {
            ensure!(
                !metadata.file_type().is_symlink(),
                "refusing to overwrite symlink {}",
                output_path.display()
            );
        }

        Ok(Self {
            name: raw.name().to_owned(),
            manifest_path,
            module_dir,
            output_path,
            output_name,
            kind,
            toolchain,
            links_wasi: raw.links().wasi,
            strip: raw.build().strip,
        })
    }

    fn tinygo_target(&self) -> (&'static str, &'static str, &'static str) {
        match (self.kind, self.links_wasi) {
            (PluginKind::Middleware, false) => (
                "wasm-unknown",
                "middleware",
                "sakanacode:middleware/middleware-module",
            ),
            (PluginKind::Middleware, true) => (
                "wasip2",
                "middleware",
                "sakanacode:middleware/middleware-module-wasi",
            ),
            (PluginKind::Tool, false) => ("wasm-unknown", "tool", "sakanacode:tool/tool-module"),
            (PluginKind::Tool, true) => ("wasip2", "tool", "sakanacode:tool/tool-module-wasi"),
            (PluginKind::Engine, false) => {
                ("wasm-unknown", "engine", "sakanacode:engine/engine-module")
            }
            (PluginKind::Engine, true) => {
                ("wasip2", "engine", "sakanacode:engine/engine-module-wasi")
            }
        }
    }
}

fn build_one(module: &BuildModule, repo_root: &Path, check: bool) -> Result<()> {
    let temp = match module.toolchain {
        Toolchain::TinyGo => BuildTempDir::new()?,
        // cargo-component creates an intermediate component beside the source
        // artifact before persisting it in the target directory. Keep its
        // temporary target on the same filesystem as the crate so this also
        // works for source checkouts mounted over NFS.
        Toolchain::CargoComponent => BuildTempDir::new_in(&module.module_dir)?,
    };
    let built = match module.toolchain {
        Toolchain::TinyGo => build_tinygo(module, repo_root, temp.path())?,
        Toolchain::CargoComponent => build_cargo_component(module, temp.path())?,
    };

    if check {
        let expected = fs::read(&module.output_path).with_context(|| {
            format!(
                "artifact is missing: {}; run `oms module build {}`",
                module.output_path.display(),
                module.manifest_path.display()
            )
        })?;
        let actual =
            fs::read(&built).with_context(|| format!("read built artifact {}", built.display()))?;
        ensure!(
            expected == actual,
            "artifact is stale: {}; run `oms module build {}`",
            module.output_path.display(),
            module.manifest_path.display()
        );
    } else {
        fs::copy(&built, &module.output_path)
            .with_context(|| format!("install built artifact {}", module.output_path.display()))?;
    }

    validate_module(module)?;
    let state = if check { "current" } else { "built" };
    println!(
        "{state}: {} ({})",
        module.name,
        module.output_path.display()
    );
    Ok(())
}

fn build_tinygo(module: &BuildModule, repo_root: &Path, temp: &Path) -> Result<PathBuf> {
    ensure!(
        module.module_dir.join("go.mod").is_file(),
        "{} uses TinyGo but has no go.mod",
        module.name
    );
    let (target, wit_kind, world) = module.tinygo_target();
    let wit = repo_root.join("core/wit").join(wit_kind);
    ensure!(wit.is_dir(), "WIT package not found: {}", wit.display());
    let output = temp.join(&module.output_name);
    let goflags = goflags_without_vcs_stamping(std::env::var("GOFLAGS").ok().as_deref());
    let status = Command::new("tinygo")
        .current_dir(&module.module_dir)
        .env("GOFLAGS", goflags)
        .arg("build")
        .arg(format!("-target={target}"))
        .arg(format!("-wit-package={}", wit.display()))
        .arg(format!("-wit-world={world}"))
        .arg("-panic=trap")
        .arg("-no-debug")
        .arg("-o")
        .arg(&output)
        .arg(".")
        .status()
        .with_context(|| format!("run TinyGo for {}", module.name))?;
    ensure!(status.success(), "TinyGo build failed for {}", module.name);
    ensure!(
        output.is_file(),
        "TinyGo did not produce {}",
        output.display()
    );
    if !module.strip {
        return Ok(output);
    }

    let stripped = temp.join(format!("stripped-{}", module.output_name));
    let status = Command::new("wasm-tools")
        .arg("strip")
        .arg("--all")
        .arg("-o")
        .arg(&stripped)
        .arg(&output)
        .status()
        .with_context(|| format!("strip TinyGo artifact for {}", module.name))?;
    ensure!(
        status.success(),
        "wasm-tools strip failed for {}",
        module.name
    );
    ensure!(
        stripped.is_file(),
        "wasm-tools did not produce {}",
        stripped.display()
    );
    Ok(stripped)
}

fn goflags_without_vcs_stamping(existing: Option<&str>) -> String {
    let existing = existing.unwrap_or_default().trim();
    if existing
        .split_whitespace()
        .any(|flag| flag == "-buildvcs=false")
    {
        existing.to_owned()
    } else if existing.is_empty() {
        "-buildvcs=false".to_owned()
    } else {
        format!("{existing} -buildvcs=false")
    }
}

fn build_cargo_component(module: &BuildModule, temp: &Path) -> Result<PathBuf> {
    let cargo_manifest = module.module_dir.join("Cargo.toml");
    ensure!(
        cargo_manifest.is_file(),
        "{} uses cargo-component but has no Cargo.toml",
        module.name
    );
    let target_dir = temp.join("target");
    fs::create_dir_all(&target_dir)
        .with_context(|| format!("create cargo target directory {}", target_dir.display()))?;
    let status = Command::new("cargo")
        .current_dir(&module.module_dir)
        .arg("component")
        .arg("build")
        .arg("--release")
        .arg("--manifest-path")
        .arg(&cargo_manifest)
        .arg("--target-dir")
        .arg(&target_dir)
        // cargo-component persists its final component through a temporary
        // file. Keep that file on the target filesystem so builds also work
        // when the source checkout and temporary target use different mounts.
        .env("TMPDIR", &target_dir)
        .env("TMP", &target_dir)
        .env("TEMP", &target_dir)
        .env_remove("RUSTFLAGS")
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .env_remove("CARGO_BUILD_RUSTFLAGS")
        .env_remove("CARGO_BUILD_TARGET")
        .status()
        .with_context(|| format!("run cargo component for {}", module.name))?;
    ensure!(
        status.success(),
        "cargo component build failed for {}",
        module.name
    );
    let output = target_dir
        .join("wasm32-wasip1/release")
        .join(&module.output_name);
    ensure!(
        output.is_file(),
        "cargo component did not produce {}; ensure package.name matches source",
        output.display()
    );
    Ok(output)
}

fn validate_module(module: &BuildModule) -> Result<()> {
    match module.kind {
        PluginKind::Middleware => {
            let report = check_one_module(&module.manifest_path);
            if let Some(error) = report.error {
                bail!("{} failed its host load probe: {error}", module.name);
            }
        }
        PluginKind::Tool => {
            let manifest = WasmToolManifest::load_toml(&module.manifest_path)
                .with_context(|| format!("load tool manifest for {}", module.name))?;
            WasmTool::load(manifest)
                .with_context(|| format!("load tool component for {}", module.name))?;
        }
        PluginKind::Engine => {
            EngineBuilder::wasm(&module.manifest_path)
                .build()
                .with_context(|| format!("load engine component for {}", module.name))?;
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Prerequisite {
    TinyGo,
    WasmTools,
    CargoComponent,
}

fn check_prerequisites(modules: &[BuildModule]) -> Result<()> {
    let mut required: BTreeMap<Prerequisite, Vec<&str>> = BTreeMap::new();
    for module in modules {
        match module.toolchain {
            Toolchain::TinyGo => {
                required
                    .entry(Prerequisite::TinyGo)
                    .or_default()
                    .push(&module.name);
                required
                    .entry(Prerequisite::WasmTools)
                    .or_default()
                    .push(&module.name);
            }
            Toolchain::CargoComponent => required
                .entry(Prerequisite::CargoComponent)
                .or_default()
                .push(&module.name),
        }
    }

    let missing = required
        .into_iter()
        .filter(|(tool, _)| !prerequisite_available(*tool))
        .map(|(tool, modules)| {
            format!(
                "  {} (needed by {}): install with `{}`",
                tool.name(),
                modules.join(", "),
                tool.install_command()
            )
        })
        .collect::<Vec<_>>();
    ensure!(
        missing.is_empty(),
        "missing build prerequisites:\n{}",
        missing.join("\n")
    );
    Ok(())
}

impl Prerequisite {
    const fn name(self) -> &'static str {
        match self {
            Self::TinyGo => "tinygo",
            Self::WasmTools => "wasm-tools",
            Self::CargoComponent => "cargo-component",
        }
    }

    const fn install_command(self) -> &'static str {
        match self {
            Self::TinyGo => "brew install tinygo",
            Self::WasmTools => "cargo install wasm-tools --locked",
            Self::CargoComponent => "cargo install cargo-component --locked",
        }
    }
}

fn prerequisite_available(tool: Prerequisite) -> bool {
    let mut command = match tool {
        Prerequisite::TinyGo => {
            let mut command = Command::new("tinygo");
            command.arg("version");
            command
        }
        Prerequisite::WasmTools => {
            let mut command = Command::new("wasm-tools");
            command.arg("--version");
            command
        }
        Prerequisite::CargoComponent => {
            let mut command = Command::new("cargo");
            command.args(["component", "--version"]);
            command
        }
    };
    command
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn select_manifests(cwd: &Path, manifests: &[PathBuf], all: bool) -> Result<Vec<PathBuf>> {
    ensure!(
        all || !manifests.is_empty(),
        "pass at least one manifest or use --all"
    );
    ensure!(
        !all || manifests.is_empty(),
        "explicit manifests cannot be combined with --all"
    );
    let mut selected = if all {
        let mut found = Vec::new();
        discover_manifests(cwd, &mut found)?;
        found
    } else {
        manifests
            .iter()
            .map(|path| {
                if path.is_absolute() {
                    path.to_path_buf()
                } else {
                    cwd.join(path)
                }
            })
            .collect()
    };
    selected.sort();
    selected.dedup();
    Ok(selected)
}

fn discover_manifests(dir: &Path, found: &mut Vec<PathBuf>) -> Result<()> {
    let mut entries = fs::read_dir(dir)
        .with_context(|| format!("read directory {}", dir.display()))?
        .collect::<Result<Vec<_>, _>>()?;
    entries.sort_by_key(std::fs::DirEntry::file_name);
    for entry in entries {
        let file_type = entry
            .file_type()
            .with_context(|| format!("inspect {}", entry.path().display()))?;
        let path = entry.path();
        if file_type.is_dir() {
            if !is_ignored_directory(&entry.file_name()) {
                discover_manifests(&path, found)?;
            }
        } else if file_type.is_file() && entry.file_name() == "manifest.toml" {
            let text = fs::read_to_string(&path)
                .with_context(|| format!("read manifest {}", path.display()))?;
            if PluginBuildManifest::declares_build(&text) {
                found.push(path);
            }
        }
    }
    Ok(())
}

fn is_ignored_directory(name: &OsStr) -> bool {
    name.to_str().is_some_and(|name| {
        matches!(
            name,
            ".git" | ".sakana" | "dist" | "node_modules" | "target"
        ) || name.starts_with(".sakana-plugin-build-")
    })
}

pub(super) fn find_repo_root(start: &Path) -> Option<PathBuf> {
    let start = start.canonicalize().ok()?;
    start.ancestors().find_map(|candidate| {
        (candidate.join("core/wit").is_dir()
            && candidate.join("sdk/go/go.mod").is_file()
            && candidate.join("protocol/middleware-api.v0.json").is_file()
            && candidate.join("protocol/tool-api.v0.json").is_file()
            && candidate.join("protocol/engine-api.v0.json").is_file())
        .then(|| candidate.to_path_buf())
    })
}

fn normalize_path(path: &Path) -> PathBuf {
    use std::path::Component;

    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

static NEXT_TEMP_DIR: AtomicU64 = AtomicU64::new(0);

struct BuildTempDir {
    path: PathBuf,
}

impl BuildTempDir {
    fn new() -> Result<Self> {
        Self::new_in(&std::env::temp_dir())
    }

    fn new_in(parent: &Path) -> Result<Self> {
        loop {
            let id = NEXT_TEMP_DIR.fetch_add(1, Ordering::Relaxed);
            let path = parent.join(format!(".sakana-plugin-build-{}-{id}", std::process::id()));
            match fs::create_dir(&path) {
                Ok(()) => return Ok(Self { path }),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => {
                    return Err(error).with_context(|| {
                        format!("create temporary build directory {}", path.display())
                    });
                }
            }
        }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for BuildTempDir {
    fn drop(&mut self) {
        if let Err(error) = fs::remove_dir_all(&self.path) {
            eprintln!(
                "warning: could not remove temporary build directory {}: {error}",
                self.path.display()
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn workspace(tag: &str) -> PathBuf {
        let id = NEXT_TEMP_DIR.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "sakanacode-build-test-{tag}-{}-{id}",
            std::process::id()
        ));
        fs::create_dir_all(root.join("core/wit/middleware")).unwrap();
        fs::create_dir_all(root.join("core/wit/tool")).unwrap();
        fs::create_dir_all(root.join("core/wit/engine")).unwrap();
        fs::create_dir_all(root.join("sdk/go")).unwrap();
        fs::write(root.join("sdk/go/go.mod"), "module test\n").unwrap();
        root.canonicalize().unwrap()
    }

    fn write_manifest(dir: &Path, body: &str) -> PathBuf {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join("plugin.wasm"), b"old").unwrap();
        let path = dir.join("manifest.toml");
        fs::write(&path, body).unwrap();
        path
    }

    #[test]
    fn tinygo_targets_and_worlds_follow_kind_and_wasi() {
        let root = workspace("targets");
        let cases = [
            (
                "middleware.wasm_module",
                "1.0.0",
                false,
                (
                    "wasm-unknown",
                    "middleware",
                    "sakanacode:middleware/middleware-module",
                ),
            ),
            (
                "middleware.wasm_module",
                "1.0.0",
                true,
                (
                    "wasip2",
                    "middleware",
                    "sakanacode:middleware/middleware-module-wasi",
                ),
            ),
            (
                "tool.wasm_module",
                "1.0.0",
                true,
                ("wasip2", "tool", "sakanacode:tool/tool-module-wasi"),
            ),
            (
                "engine.wasm_module",
                "1.0.0",
                false,
                ("wasm-unknown", "engine", "sakanacode:engine/engine-module"),
            ),
            (
                "engine.wasm_module",
                "1.0.0",
                true,
                ("wasip2", "engine", "sakanacode:engine/engine-module-wasi"),
            ),
        ];
        for (index, (kind, api_version, wasi, expected)) in cases.into_iter().enumerate() {
            let dir = root.join(format!("module-{index}"));
            let manifest = write_manifest(
                &dir,
                &format!(
                    "name = \"@test/m{index}\"\nkind = \"{kind}\"\napi_version = \"{api_version}\"\nsource = \"./plugin.wasm\"\n\n[build]\ntoolchain = \"tinygo\"\n\n[links]\nwasi = {wasi}\n"
                ),
            );
            let module = BuildModule::load(&manifest, &root).unwrap();
            assert_eq!(module.tinygo_target(), expected);
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn discovery_selects_only_build_enabled_manifests() {
        let root = workspace("discover");
        let enabled = write_manifest(
            &root.join("plugins/enabled"),
            "name = \"@test/enabled\"\nkind = \"middleware.wasm_module\"\napi_version = \"1.0.0\"\nsource = \"./plugin.wasm\"\n[build]\ntoolchain = \"tinygo\"\n",
        );
        write_manifest(
            &root.join("plugins/ignored"),
            "name = \"@test/ignored\"\nkind = \"middleware.wasm_module\"\napi_version = \"1.0.0\"\nsource = \"./plugin.wasm\"\n",
        );
        fs::create_dir_all(root.join("target/hidden")).unwrap();
        fs::write(root.join("target/hidden/manifest.toml"), "[build]\n").unwrap();

        let selected = select_manifests(&root, &[], true).unwrap();
        assert_eq!(selected, vec![enabled]);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn relative_source_cannot_escape_the_repository() {
        let root = workspace("safe-output");
        let manifest = write_manifest(
            &root.join("plugin"),
            "name = \"@test/bad\"\nkind = \"middleware.wasm_module\"\napi_version = \"1.0.0\"\nsource = \"../../outside.wasm\"\n[build]\ntoolchain = \"tinygo\"\n",
        );
        assert!(BuildModule::load(&manifest, &root).is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn build_discovery_uses_toml_structure() {
        assert!(PluginBuildManifest::declares_build(
            "[build] # tooling\ntoolchain='tinygo'"
        ));
        assert!(!PluginBuildManifest::declares_build("# [build]\nname='x'"));
        assert!(!PluginBuildManifest::declares_build(
            "name='x'\ntemplate='''\n[build]\n'''"
        ));
        assert!(!PluginBuildManifest::declares_build("name ="));
    }

    #[test]
    fn build_metadata_controls_optional_stripping() {
        let manifest = PluginBuildManifest::from_toml(
            "name='@test/strip'\nkind='middleware.wasm_module'\napi_version = \"1.0.0\"\nsource='./plugin.wasm'\n[build]\ntoolchain='tinygo'\nstrip=true\n",
        )
        .unwrap();
        assert!(manifest.build().strip);
    }

    #[test]
    fn tinygo_disables_vcs_stamping_without_dropping_existing_go_flags() {
        assert_eq!(goflags_without_vcs_stamping(None), "-buildvcs=false");
        assert_eq!(
            goflags_without_vcs_stamping(Some("-mod=vendor")),
            "-mod=vendor -buildvcs=false"
        );
        assert_eq!(
            goflags_without_vcs_stamping(Some("-buildvcs=true -mod=readonly")),
            "-buildvcs=true -mod=readonly -buildvcs=false"
        );
    }
}
