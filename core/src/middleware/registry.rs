//! Process-wide middleware implementations and ordered hook lookup.

use super::errors::{ModuleLoadError, ModuleLoadReport};
use super::{MiddlewareImpl, STANDARD_MIDDLEWARE_HOOKS};
use crate::project_config::{wasm_middleware_dir, ComponentParametersSnapshot};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, RwLock};

/// In-memory registry of runtime modules.
#[derive(Clone, Debug)]
pub(super) struct MiddlewareRegistry {
    entries: Vec<MiddlewareImpl>,
    // Publicly registered native middlewares may change handles/priority between hooks.
    has_native_extension: bool,
    /// Pre-sorted handler lists for registries with immutable dispatch metadata.
    hook_handlers: HashMap<&'static str, Arc<[MiddlewareImpl]>>,
    /// Results from direct children of the middleware directory.
    user_reports: Vec<ModuleLoadReport>,
}

impl MiddlewareRegistry {
    fn contains_id(&self, id: &str) -> bool {
        self.entries.iter().any(|middleware| middleware.id() == id)
    }

    /// An empty registry.
    fn new() -> Self {
        Self {
            entries: Vec::new(),
            has_native_extension: false,
            hook_handlers: HashMap::new(),
            user_reports: Vec::new(),
        }
    }

    fn rebuild_hook_index(&mut self) {
        self.hook_handlers.clear();
        if !self.has_native_extension {
            for &point in STANDARD_MIDDLEWARE_HOOKS {
                self.hook_handlers.insert(point, self.live_handlers(point));
            }
        }
    }

    /// Register a module.
    ///
    /// If middleware with a duplicate ID is provided, this function does not
    /// register it and returns the middleware as an error.
    #[allow(
        clippy::result_large_err,
        reason = "ownership-recovery idiom. making the larger error variant acceptable if it's inlined."
    )]
    pub(super) fn register(&mut self, imp: MiddlewareImpl) -> Result<(), MiddlewareImpl> {
        if self.contains_id(imp.id()) {
            Err(imp)
        } else {
            self.has_native_extension |= matches!(&imp, MiddlewareImpl::Builtin(_));
            self.entries.push(imp);
            self.rebuild_hook_index();
            Ok(())
        }
    }

    /// All registered implementations, in registration order.
    pub(super) fn list(&self) -> &[MiddlewareImpl] {
        &self.entries
    }

    /// Manifests that contribute a handler at `point`, in invocation order
    /// (priority desc, then registration order).
    pub(super) fn get_handlers(&self, point: &str) -> Arc<[MiddlewareImpl]> {
        self.hook_handlers
            .get(point)
            .cloned()
            .unwrap_or_else(|| self.live_handlers(point))
    }

    fn live_handlers(&self, point: &str) -> Arc<[MiddlewareImpl]> {
        let mut matched: Vec<MiddlewareImpl> = self
            .entries
            .iter()
            .filter(|e| e.handles(point))
            .cloned()
            .collect();
        matched.sort_by_key(|m| std::cmp::Reverse(m.priority()));
        Arc::from(matched)
    }

    pub(super) fn user_reports(&self) -> &[ModuleLoadReport] {
        &self.user_reports
    }

    /// Overlay `parameters` on every registered Wasm middleware in place.
    ///
    /// A component without configured values goes back to its manifest
    /// defaults. Unlike a rebuild, this never re-reads the middleware
    /// directory, so the set of registered modules stays the same.
    pub(super) fn apply_parameters(&mut self, parameters: Option<&ComponentParametersSnapshot>) {
        for entry in &mut self.entries {
            if let MiddlewareImpl::Wasm(imp) = entry {
                super::runtime::apply_configured_parameters(imp, parameters);
            }
        }
        self.rebuild_hook_index();
    }

    /// Rebuild the registry from immutable built-ins and the current contents
    /// of the middleware directory. Rebuilding makes removals and same-id
    /// replacements deterministic without carrying origin flags in every
    /// registry entry.
    pub(super) fn reload_user_middlewares(&mut self) {
        self.entries.clear();
        self.has_native_extension = false;
        self.hook_handlers.clear();
        self.user_reports.clear();
        let parameters = super::runtime::configured_parameters();
        self.load_standard_middlewares(parameters.as_ref());
        self.load_user_middlewares_from(&wasm_middleware_dir(), parameters.as_ref());
    }

    /// Load every `manifest.toml` found in a direct child of `middleware_dir`.
    fn load_user_middlewares_from(
        &mut self,
        middleware_dir: &Path,
        parameters: Option<&ComponentParametersSnapshot>,
    ) {
        if let Ok(reader) = middleware_dir.read_dir() {
            let mut manifests: Vec<PathBuf> = reader
                .flatten()
                .map(|entry| entry.path())
                .filter(|path| {
                    path.is_dir()
                        && path
                            .file_name()
                            .and_then(|name| name.to_str())
                            .is_some_and(|name| !name.starts_with('.'))
                })
                .map(|path| path.join("manifest.toml"))
                .filter(|path| path.is_file())
                .collect();
            manifests.sort();
            for manifest in manifests {
                let report = self.register_manifest(&manifest, parameters);
                self.user_reports.push(report);
            }
        }
    }

    /// Load and register one middleware manifest, reporting a duplicate id as an error.
    ///
    /// Registration is first-wins, so a later module with an existing id never
    /// runs. Reporting it keeps the shadowed copy visible instead of "ready".
    fn register_manifest(
        &mut self,
        manifest: &Path,
        parameters: Option<&ComponentParametersSnapshot>,
    ) -> ModuleLoadReport {
        match super::runtime::load_verified_impl_with_parameters(manifest, parameters) {
            Ok(imp) => {
                let module_id = imp.id().to_owned();
                let error = self.register(imp.into()).err().map(|_| {
                    ModuleLoadError::manifest(
                        "module.duplicate_id",
                        format!("module id {module_id:?} is already registered"),
                    )
                });
                ModuleLoadReport {
                    manifest_path: manifest.to_owned(),
                    module_id: Some(module_id),
                    error,
                }
            }
            Err(report) => report,
        }
    }

    fn load_standard_middlewares(&mut self, parameters: Option<&ComponentParametersSnapshot>) {
        // Only the private Goals implementation (fixed hooks/priority) and manifest-based
        // Wasm modules enter through this path. All public native extensions go via register.
        for entry in standard_middlewares() {
            let mut entry = entry.clone();
            if let MiddlewareImpl::Wasm(imp) = &mut entry {
                super::runtime::apply_configured_parameters(imp, parameters);
            }
            if !self.contains_id(entry.id()) {
                self.entries.push(entry);
            }
        }
        self.rebuild_hook_index();
    }
}

/// Process-wide immutable standard middlewares. Sharing their `Arc` compiled
/// handles lets registry reloads preserve lazy Wasmtime compilations.
fn standard_middlewares() -> &'static [MiddlewareImpl] {
    static STANDARD: OnceLock<Vec<MiddlewareImpl>> = OnceLock::new();
    STANDARD.get_or_init(|| {
        let mut built = vec![MiddlewareImpl::from(super::goal::Goals)];
        for embedded in crate::std_modules::MIDDLEWARE {
            match embedded
                .manifest()
                .and_then(|manifest| super::wasm::Impl::embedded(manifest, embedded.wasm()))
            {
                Ok(imp) => built.push(imp.into()),
                Err(error) => {
                    log::warn!("embedded middleware {}: {error}", embedded.locator());
                }
            }
        }
        built
    })
}

impl Default for MiddlewareRegistry {
    fn default() -> Self {
        let mut registry = Self::new();
        registry.reload_user_middlewares();
        registry
    }
}

static REGISTRY: OnceLock<RwLock<MiddlewareRegistry>> = OnceLock::new();

/// Compilation is process-wide because a component is independent of project
/// activation. Per-project switches and per-session state stay in
/// [`super::runtime::MiddlewareHost`].
pub(super) fn shared() -> &'static RwLock<MiddlewareRegistry> {
    REGISTRY.get_or_init(|| RwLock::new(MiddlewareRegistry::default()))
}

/// Reload the shared registry without compiling twice on first initialization.
pub(super) fn reload_shared() -> Vec<ModuleLoadReport> {
    reload_registry(&REGISTRY, MiddlewareRegistry::default)
}

fn reload_registry<F>(cell: &OnceLock<RwLock<MiddlewareRegistry>>, load: F) -> Vec<ModuleLoadReport>
where
    F: FnOnce() -> MiddlewareRegistry,
{
    // A missing get() result cannot distinguish an empty cell from an in-progress
    // first scan. Only skip our explicit reload if we actually performed that scan.
    let mut load = Some(load);
    let lock = cell.get_or_init(|| {
        let initialize = load.take().expect("initializer runs at most once");
        RwLock::new(initialize())
    });
    if let Some(reload) = load {
        let mut registry = lock.write().expect("middleware registry poisoned");
        *registry = reload();
        return registry.user_reports().to_vec();
    }
    lock.read()
        .expect("middleware registry poisoned")
        .user_reports()
        .to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::middleware::POINT_TOOL_AFTER_EXECUTE;
    use crate::project_config::ComponentParametersConfig;
    use std::path::Path;

    #[test]
    fn registered_native_hooks_reflect_live_membership_and_priority() {
        use crate::middleware::{
            Middleware, MiddlewareAction, MiddlewareEventPayload, MiddlewarePointAudit,
            MiddlewareState, MiddlewareTurnContext, POINT_MODEL_BEFORE_CALL,
        };
        use std::future::Future;
        use std::pin::Pin;
        use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};

        struct Dynamic {
            enabled: Arc<AtomicBool>,
            priority: Arc<AtomicI64>,
        }
        impl Middleware for Dynamic {
            fn id(&self) -> &str {
                "dynamic"
            }
            fn description(&self) -> &str {
                "dynamic fixture"
            }
            fn handles(&self, point: &str) -> bool {
                point == POINT_MODEL_BEFORE_CALL && self.enabled.load(Ordering::Relaxed)
            }
            fn priority(&self) -> i64 {
                self.priority.load(Ordering::Relaxed)
            }
            fn invoke_one(
                &self,
                _: &str,
                _: &MiddlewareTurnContext<'_>,
                _: MiddlewareEventPayload,
                _: &mut MiddlewareState,
                _: &mut MiddlewarePointAudit,
            ) -> Pin<Box<dyn Future<Output = Vec<MiddlewareAction>> + Send>> {
                Box::pin(async { Vec::new() })
            }
        }

        let enabled = Arc::new(AtomicBool::new(false));
        let priority = Arc::new(AtomicI64::new(200));
        let mut registry = MiddlewareRegistry::new();
        let goal = crate::middleware::goal::Goals;
        let goal_id = crate::middleware::goal::ID;
        let goal_priority = goal.priority();
        registry.register(goal.into()).unwrap();
        registry
            .register(
                Dynamic {
                    enabled: Arc::clone(&enabled),
                    priority: Arc::clone(&priority),
                }
                .into(),
            )
            .unwrap();
        let ids = || {
            registry
                .get_handlers(POINT_MODEL_BEFORE_CALL)
                .iter()
                .map(|entry| entry.id().to_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(), [goal_id]);
        enabled.store(true, Ordering::Relaxed);
        priority.store(goal_priority + 1, Ordering::Relaxed);
        assert_eq!(ids(), ["dynamic", goal_id]);
        priority.store(goal_priority - 1, Ordering::Relaxed);
        assert_eq!(ids(), [goal_id, "dynamic"]);
        priority.store(goal_priority, Ordering::Relaxed);
        assert_eq!(ids(), [goal_id, "dynamic"]); // tied priorities preserve registration order
        enabled.store(false, Ordering::Relaxed);
        assert_eq!(ids(), [goal_id]);
    }

    #[test]
    fn explicit_reload_reads_again_after_another_first_scan() {
        use std::sync::Barrier;
        fn snapshot(id: &str) -> MiddlewareRegistry {
            let mut registry = MiddlewareRegistry::new();
            registry.user_reports.push(ModuleLoadReport {
                manifest_path: PathBuf::from(id),
                module_id: Some(id.to_owned()),
                error: None,
            });
            registry
        }
        let cell = OnceLock::new();
        let scanned = Barrier::new(2);
        let release = Barrier::new(2);
        std::thread::scope(|threads| {
            threads.spawn(|| {
                cell.get_or_init(|| {
                    let old = snapshot("old");
                    scanned.wait();
                    release.wait();
                    RwLock::new(old)
                });
            });
            scanned.wait();
            assert!(cell.get().is_none()); // another initializer already took the old snapshot
            threads.spawn(|| release.wait());
            let reports = reload_registry(&cell, || snapshot("new"));
            assert_eq!(reports[0].module_id.as_deref(), Some("new"));
        });
        assert_eq!(
            cell.get().unwrap().read().unwrap().user_reports()[0]
                .module_id
                .as_deref(),
            Some("new")
        );
        // When the explicit caller itself wins initialization, its one-shot load suffices.
        let reports = reload_registry(&OnceLock::new(), || snapshot("first"));
        assert_eq!(reports[0].module_id.as_deref(), Some("first"));
    }

    fn counter_fixture_dir() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("testdata/wasm_middleware/counter")
    }

    fn counter_manifest(module_id: &str) -> String {
        let path =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../test_modules/counter/manifest.toml");
        let mut manifest: toml::Value =
            toml::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        manifest["name"] = toml::Value::String(module_id.to_owned());
        manifest["source"] = toml::Value::String("./counter.wasm".to_owned());
        toml::to_string(&manifest).unwrap()
    }

    /// Install a real test module in one direct child of a directory.
    fn install_counter(dir: &Path, module_id: &str) -> PathBuf {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::copy(
            counter_fixture_dir().join("counter.wasm"),
            dir.join("counter.wasm"),
        )
        .unwrap();
        let manifest = dir.join("manifest.toml");
        std::fs::write(&manifest, counter_manifest(module_id)).unwrap();
        manifest
    }

    /// Saving parameters updates the loaded modules without re-reading the
    /// middleware directory: a module placed there afterwards stays unloaded.
    #[test]
    fn parameters_apply_to_loaded_modules_in_place() {
        let root = tempfile::tempdir().unwrap();
        let middleware_dir = root.path().join("wasm_middleware");
        install_counter(&middleware_dir.join("counter"), "@test/counter");
        let mut registry = MiddlewareRegistry::new();
        registry.load_user_middlewares_from(
            &middleware_dir,
            Some(&ComponentParametersSnapshot::known(
                ComponentParametersConfig::default(),
            )),
        );
        install_counter(&middleware_dir.join("late"), "@test/late");
        let prefix = |registry: &MiddlewareRegistry| {
            registry.list()[0].middleware_parameters().unwrap()["prefix_prompt"].clone()
        };

        let mut configured = ComponentParametersConfig::default();
        configured.set(
            "@test/counter".into(),
            std::collections::BTreeMap::from([(
                "prefix_prompt".into(),
                toml::Value::String("changed".into()),
            )]),
        );
        registry.apply_parameters(Some(&ComponentParametersSnapshot::known(configured)));
        assert_eq!(prefix(&registry), "changed");
        assert_eq!(registry.list().len(), 1);

        registry.apply_parameters(Some(&ComponentParametersSnapshot::known(
            ComponentParametersConfig::default(),
        )));
        assert_ne!(prefix(&registry), "changed");
    }

    #[test]
    fn copy_only_directory_discovers_direct_child_manifests() {
        let root = tempfile::tempdir().unwrap();
        let middleware_dir = root.path().join("ai.sakana.sakanacode/wasm_middleware");
        let manifest = install_counter(&middleware_dir.join("counter"), "@test/discovered");
        std::fs::create_dir_all(middleware_dir.join("no-manifest")).unwrap();
        std::fs::write(middleware_dir.join("not-a-plugin"), "ignored").unwrap();
        std::fs::create_dir_all(middleware_dir.join("broken")).unwrap();
        std::fs::write(middleware_dir.join("broken/manifest.toml"), "invalid = [").unwrap();
        // Hidden directories are skipped.
        install_counter(&middleware_dir.join(".staging"), "@test/incomplete");

        let mut registry = MiddlewareRegistry::new();
        registry.load_user_middlewares_from(
            &middleware_dir,
            Some(&ComponentParametersSnapshot::known(
                ComponentParametersConfig::default(),
            )),
        );

        assert_eq!(registry.entries.len(), 1);
        assert_eq!(registry.entries[0].id(), "@test/discovered");
        let source = manifest.parent().unwrap().join("./counter.wasm");
        assert_eq!(registry.entries[0].source(), source.to_str());
        let reports = registry.user_reports();
        assert_eq!(reports.len(), 2);
        assert_eq!(
            reports[0].manifest_path,
            middleware_dir.join("broken/manifest.toml")
        );
        assert!(reports[0].error.is_some());
        assert_eq!(reports[1].manifest_path, manifest);
        assert_eq!(reports[1].module_id.as_deref(), Some("@test/discovered"));
        assert!(reports[1].error.is_none());
    }

    /// Whether a module changes a tool result or only observes it follows from
    /// the permissions it declares, not from its priority.
    #[test]
    fn a_module_that_cannot_change_a_tool_result_only_observes_it() {
        let root = tempfile::tempdir().unwrap();
        let middleware_dir = root.path().join("wasm_middleware");
        let install = |dir: &str, module_id: &str, priority: i64, actions: &[&str]| {
            let path = install_counter(&middleware_dir.join(dir), module_id);
            let mut manifest: toml::Value =
                toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
            manifest
                .as_table_mut()
                .unwrap()
                .insert("priority".to_owned(), priority.into());
            manifest["contributes"]["hooks"] = vec![POINT_TOOL_AFTER_EXECUTE].into();
            manifest["permissions"]["middleware_actions"] = actions.to_vec().into();
            std::fs::write(&path, toml::to_string(&manifest).unwrap()).unwrap();
        };
        install("a", "@test/observer", 100, &["tool.decision"]);
        install("b", "@test/shortener", -100, &["tool.result.rewrite"]);
        install("c", "@test/redactor", -200, &["tool.media.redact"]);

        let mut registry = MiddlewareRegistry::new();
        registry.load_user_middlewares_from(
            &middleware_dir,
            Some(&ComponentParametersSnapshot::known(
                ComponentParametersConfig::default(),
            )),
        );

        let handlers = registry.get_handlers(POINT_TOOL_AFTER_EXECUTE);
        let changes: Vec<_> = handlers
            .iter()
            .map(|imp| (imp.id(), imp.may_change_tool_result()))
            .collect();
        assert_eq!(
            changes,
            [
                ("@test/observer", false),
                ("@test/shortener", true),
                ("@test/redactor", true)
            ]
        );
    }

    #[test]
    fn duplicate_directory_module_reports_error_without_replacing_the_first() {
        let root = tempfile::tempdir().unwrap();
        let middleware_dir = root.path().join("wasm_middleware");
        let first = install_counter(&middleware_dir.join("a"), "@test/shared");
        let second = install_counter(&middleware_dir.join("b"), "@test/shared");

        let mut registry = MiddlewareRegistry::new();
        registry.load_user_middlewares_from(
            &middleware_dir,
            Some(&ComponentParametersSnapshot::known(
                ComponentParametersConfig::default(),
            )),
        );

        assert_eq!(registry.entries.len(), 1);
        assert_eq!(
            registry.entries[0].source(),
            first.parent().unwrap().join("./counter.wasm").to_str()
        );
        assert_eq!(registry.user_reports()[0].manifest_path, first);
        assert!(registry.user_reports()[0].error.is_none());
        assert_eq!(registry.user_reports()[1].manifest_path, second);
        assert!(registry.user_reports()[1]
            .error
            .as_ref()
            .is_some_and(|error| error.to_string().contains("module.duplicate_id")));
    }

    #[test]
    fn directory_module_cannot_shadow_a_built_in_id() {
        let root = tempfile::tempdir().unwrap();
        let middleware_dir = root.path().join("wasm_middleware");
        install_counter(&middleware_dir.join("counter"), "@std/agents-md-loader");

        let mut registry = MiddlewareRegistry::new();
        registry.load_standard_middlewares(Some(&ComponentParametersSnapshot::known(
            ComponentParametersConfig::default(),
        )));
        registry.load_user_middlewares_from(
            &middleware_dir,
            Some(&ComponentParametersSnapshot::known(
                ComponentParametersConfig::default(),
            )),
        );

        assert_eq!(
            registry
                .entries
                .iter()
                .filter(|entry| entry.id() == "@std/agents-md-loader")
                .count(),
            1
        );
        assert!(registry.user_reports()[0]
            .error
            .as_ref()
            .is_some_and(|error| error.to_string().contains("module.duplicate_id")));
    }

    #[test]
    fn cached_hook_handlers_reflect_parameter_updates() {
        let root = tempfile::tempdir().unwrap();
        let middleware_dir = root.path().join("wasm_middleware");
        install_counter(&middleware_dir.join("counter"), "@test/counter");

        let mut registry = MiddlewareRegistry::new();
        registry.load_user_middlewares_from(
            &middleware_dir,
            Some(&ComponentParametersSnapshot::known(
                ComponentParametersConfig::default(),
            )),
        );
        let before = registry.get_handlers(crate::middleware::POINT_MODEL_BEFORE_CALL);
        assert_eq!(before.len(), 1);

        let mut configured = ComponentParametersConfig::default();
        configured.set(
            "@test/counter".into(),
            std::collections::BTreeMap::from([(
                "prefix_prompt".into(),
                toml::Value::String("updated".into()),
            )]),
        );
        registry.apply_parameters(Some(&ComponentParametersSnapshot::known(configured)));

        let after = registry.get_handlers(crate::middleware::POINT_MODEL_BEFORE_CALL);
        assert_eq!(after.len(), 1);
        assert_eq!(
            after[0].middleware_parameters().unwrap()["prefix_prompt"],
            "updated"
        );
    }
}
