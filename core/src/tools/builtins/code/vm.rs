//! Core WebAssembly reactor ABI for the pinned quickjs-wasi build.
//! Only the compiled code is shared; each invocation has a new, empty WASI
//! context and store. No inherited handles or generic host-call trampoline.
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, ensure, Context, Result};
use tokio_util::sync::CancellationToken;
use wasmtime::{
    Caller, Instance, Linker, Memory, Module, Store, StoreLimits, WasmParams, WasmResults,
};
use wasmtime_wasi::{p1, WasiCtxBuilder};

use crate::error::ToolCancelled;
use crate::wasm_runtime::{run_wasm_with_deadline, shared_engine, store_limits};

static MODULE: LazyLock<Result<Module, String>> = LazyLock::new(|| {
    Module::from_binary(&shared_engine(), include_bytes!("vendor/quickjs.wasm"))
        .map_err(|e| e.to_string())
});

pub(super) fn compile() -> Result<&'static Module> {
    MODULE.as_ref().map_err(|msg| anyhow!("{msg}"))
}

struct State {
    wasi: p1::WasiP1Ctx,
    limits: StoreLimits,
    cancel: CancellationToken,
    deadline: Instant,
}

impl State {
    fn interrupted(&self) -> bool {
        self.cancel.is_cancelled() || Instant::now() >= self.deadline
    }
}

pub(super) struct Vm<'a> {
    store: &'a mut Store<State>,
    instance: Instance,
    memory: Memory,
}

pub(super) fn run<T>(
    module: &Module,
    cancel: CancellationToken,
    timeout: Duration,
    execute: impl FnOnce(&mut Vm<'_>) -> Result<T>,
) -> Result<T> {
    let mut store = Store::new(
        module.engine(),
        State {
            wasi: WasiCtxBuilder::new().build_p1(),
            limits: store_limits(32),
            cancel,
            deadline: Instant::now() + timeout,
        },
    );
    store.limiter(|s| &mut s.limits);
    let mut linker = Linker::<State>::new(module.engine());
    p1::add_to_linker_sync(&mut linker, |s| &mut s.wasi).map_err(|e| anyhow!("{e}"))?;
    linker
        .func_wrap("env", "host_get_timezone_offset", |_: i32, _: i32| 0i32)
        .map_err(|e| anyhow!("{e}"))?;
    linker
        .func_wrap("env", "host_interrupt", |caller: Caller<'_, State>| {
            i32::from(caller.data().interrupted())
        })
        .map_err(|e| anyhow!("{e}"))?;
    // Unused npm bindings (module loader, host functions, etc.) must fail closed.
    linker
        .define_unknown_imports_as_traps(module)
        .map_err(|e| anyhow!("{e}"))?;
    run_wasm_with_deadline(&mut store, timeout.as_millis() as u64, |store| {
        let instance = linker
            .instantiate(&mut *store, module)
            .map_err(|e| anyhow!("{e}"))?;
        let memory = instance
            .get_memory(&mut *store, "memory")
            .context("missing guest memory")?;
        let mut vm = Vm {
            store,
            instance,
            memory,
        };
        vm.call::<_, ()>("_initialize", ())?;
        ensure!(
            vm.call::<_, i32>("qjs_init", ())? == 0,
            "QuickJS initialization failed"
        );
        vm.call::<_, ()>("qjs_set_memory_limit", 16 * 1024 * 1024)?;
        vm.call::<_, ()>("qjs_set_max_stack_size", 256 * 1024)?;
        vm.call::<_, ()>("qjs_set_interrupt_handler", 1)?;
        execute(&mut vm)
    })
}

impl Vm<'_> {
    fn call<P: WasmParams, R: WasmResults>(&mut self, name: &str, args: P) -> Result<R> {
        let state = self.store.data();
        if state.cancel.is_cancelled() {
            bail!(ToolCancelled("code cancelled"));
        }
        ensure!(Instant::now() < state.deadline, "code timed out");
        self.instance
            .get_typed_func::<P, R>(&mut *self.store, name)
            .map_err(|e| anyhow!("{name}: {e}"))?
            .call(&mut *self.store, args)
            .map_err(|_| anyhow!("code stopped (guest trap or timeout in {name})"))
    }

    fn alloc(&mut self, size: u32) -> Result<u32> {
        let ptr: u32 = self.call("wasm_malloc", size)?;
        ensure!(ptr != 0, "code memory limit exceeded");
        Ok(ptr)
    }

    fn string(&mut self, value: u32, max: usize) -> Result<String> {
        let len_ptr = self.alloc(4)?;
        let ptr: u32 = self.call("qjs_get_string_len", (value, len_ptr))?;
        ensure!(ptr != 0, "invalid guest string");
        let mut len = [0; 4];
        self.memory.read(&*self.store, len_ptr as usize, &mut len)?;
        let len = u32::from_le_bytes(len) as usize;
        ensure!(len <= max, "code response exceeds limit");
        let mut bytes = vec![0; len];
        self.memory.read(&*self.store, ptr as usize, &mut bytes)?;
        self.call::<_, ()>("qjs_free_cstring", ptr)?;
        self.call::<_, ()>("wasm_free", len_ptr)?;
        Ok(String::from_utf8(bytes)?)
    }

    pub(super) fn eval(&mut self, source: &str) -> Result<String> {
        let len = u32::try_from(source.len())?;
        let ptr = self.alloc(len + 9)?;
        self.memory
            .write(&mut *self.store, ptr as usize, source.as_bytes())?;
        self.memory.write(
            &mut *self.store,
            ptr as usize + source.len(),
            b"\0code.js\0",
        )?;
        let handle: u32 = self.call("qjs_eval", (ptr, len, ptr + len + 1, 0))?;
        self.call::<_, ()>("wasm_free", ptr)?;
        if self.call::<_, i32>("qjs_is_exception", handle)? != 0 {
            let exc: u32 = self.call("qjs_get_exception", ())?;
            bail!("code: {}", self.string(exc, 4096)?);
        }
        let result = self.string(handle, 128 * 1024)?;
        self.call::<_, ()>("qjs_free_value", handle)?;
        Ok(result)
    }

    pub(super) fn drain_jobs(&mut self) -> Result<()> {
        while self.call::<_, i32>("qjs_is_job_pending", ())? != 0 {
            ensure!(
                self.call::<_, i32>("qjs_execute_pending_job", ())? >= 0,
                "code promise failed"
            );
        }
        Ok(())
    }
}
