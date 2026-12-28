//! Core WebAssembly reactor ABI for the pinned quickjs-wasi build.
//! Only the compiled code and pre-linked imports are shared; each invocation
//! has a new, empty WASI context and store. No inherited handles or generic
//! host-call trampoline.
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, ensure, Context, Result};
use tokio_util::sync::CancellationToken;
use wasmtime::{
    Caller, InstancePre, Linker, Memory, Module, Store, StoreLimits, TypedFunc, WasmParams,
    WasmResults,
};
use wasmtime_wasi::{p1, WasiCtxBuilder};

use crate::error::ToolCancelled;
use crate::wasm_runtime::{run_wasm_with_deadline, shared_engine, store_limits};

static PRE: LazyLock<Result<InstancePre<State>, String>> = LazyLock::new(|| {
    let engine = shared_engine();
    let module = Module::from_binary(&engine, include_bytes!("vendor/quickjs.wasm"))
        .map_err(|e| e.to_string())?;
    let mut linker = Linker::<State>::new(&engine);
    p1::add_to_linker_sync(&mut linker, |s| &mut s.wasi).map_err(|e| e.to_string())?;
    linker
        .func_wrap("env", "host_get_timezone_offset", |_: i32, _: i32| 0i32)
        .map_err(|e| e.to_string())?;
    linker
        .func_wrap("env", "host_interrupt", |caller: Caller<'_, State>| {
            i32::from(caller.data().interrupted())
        })
        .map_err(|e| e.to_string())?;
    // Unused npm bindings (module loader, host functions, etc.) must fail closed.
    linker
        .define_unknown_imports_as_traps(&module)
        .map_err(|e| e.to_string())?;
    linker.instantiate_pre(&module).map_err(|e| e.to_string())
});

pub(super) fn compile() -> Result<&'static InstancePre<State>> {
    PRE.as_ref().map_err(|msg| anyhow!("{msg}"))
}

pub(super) struct State {
    wasi: p1::WasiP1Ctx,
    limits: StoreLimits,
    cancel: CancellationToken,
    other_cancels: Vec<CancellationToken>,
    deadline: Instant,
}

impl State {
    fn cancelled(&self) -> bool {
        self.cancel.is_cancelled()
            || self
                .other_cancels
                .iter()
                .any(CancellationToken::is_cancelled)
    }
    fn interrupted(&self) -> bool {
        self.cancelled() || Instant::now() >= self.deadline
    }
}

pub(super) struct Vm<'a> {
    store: &'a mut Store<State>,
    memory: Memory,
    wasm_malloc: TypedFunc<u32, u32>,
    wasm_free: TypedFunc<u32, ()>,
    qjs_eval: TypedFunc<(u32, u32, u32, i32), u32>,
    qjs_new_string: TypedFunc<(u32, u32), u32>,
    qjs_get_prop_string: TypedFunc<(u32, u32), u32>,
    qjs_call: TypedFunc<(u32, u32, i32, u32), u32>,
    qjs_is_exception: TypedFunc<u32, i32>,
    qjs_is_string: TypedFunc<u32, i32>,
    qjs_is_function: TypedFunc<u32, i32>,
    qjs_get_exception: TypedFunc<(), u32>,
    qjs_get_string_len: TypedFunc<(u32, u32), u32>,
    qjs_free_cstring: TypedFunc<u32, ()>,
    qjs_free_value: TypedFunc<u32, ()>,
    qjs_is_job_pending: TypedFunc<(), i32>,
    qjs_execute_pending_job: TypedFunc<(), i32>,
}

pub(super) fn run<T>(
    pre: &InstancePre<State>,
    cancel: CancellationToken,
    timeout: Duration,
    execute: impl FnOnce(&mut Vm<'_>) -> Result<T>,
) -> Result<T> {
    run_until(pre, cancel, Vec::new(), Instant::now() + timeout, execute)
}

fn bounded_store(
    pre: &InstancePre<State>,
    cancel: CancellationToken,
    other_cancels: Vec<CancellationToken>,
    deadline: Instant,
) -> Result<Store<State>> {
    ensure!(
        !cancel.is_cancelled()
            && !other_cancels.iter().any(CancellationToken::is_cancelled)
            && Instant::now() < deadline,
        "code cancelled or timed out before guest start"
    );
    let mut store = Store::new(
        pre.module().engine(),
        State {
            wasi: WasiCtxBuilder::new().build_p1(),
            limits: store_limits(32),
            cancel,
            other_cancels,
            deadline,
        },
    );
    store.limiter(|s| &mut s.limits);
    Ok(store)
}

fn run_until<T>(
    pre: &InstancePre<State>,
    cancel: CancellationToken,
    other_cancels: Vec<CancellationToken>,
    deadline: Instant,
    execute: impl FnOnce(&mut Vm<'_>) -> Result<T>,
) -> Result<T> {
    let mut store = bounded_store(pre, cancel, other_cancels, deadline)?;
    let remaining = deadline.saturating_duration_since(Instant::now());
    ensure!(!remaining.is_zero(), "code timed out before instantiation");
    run_wasm_with_deadline(&mut store, remaining.as_millis() as u64, |store| {
        let instance = pre.instantiate(&mut *store).map_err(|e| anyhow!("{e}"))?;
        let memory = instance
            .get_memory(&mut *store, "memory")
            .context("missing guest memory")?;
        let initialize = instance
            .get_typed_func::<(), ()>(&mut *store, "_initialize")
            .map_err(|e| anyhow!("_initialize: {e}"))?;
        let qjs_init = instance
            .get_typed_func::<(), i32>(&mut *store, "qjs_init")
            .map_err(|e| anyhow!("qjs_init: {e}"))?;
        let qjs_set_memory_limit = instance
            .get_typed_func::<i32, ()>(&mut *store, "qjs_set_memory_limit")
            .map_err(|e| anyhow!("qjs_set_memory_limit: {e}"))?;
        let qjs_set_max_stack_size = instance
            .get_typed_func::<i32, ()>(&mut *store, "qjs_set_max_stack_size")
            .map_err(|e| anyhow!("qjs_set_max_stack_size: {e}"))?;
        let qjs_set_interrupt_handler = instance
            .get_typed_func::<i32, ()>(&mut *store, "qjs_set_interrupt_handler")
            .map_err(|e| anyhow!("qjs_set_interrupt_handler: {e}"))?;
        let mut vm = Vm {
            wasm_malloc: instance
                .get_typed_func(&mut *store, "wasm_malloc")
                .map_err(|e| anyhow!("wasm_malloc: {e}"))?,
            wasm_free: instance
                .get_typed_func(&mut *store, "wasm_free")
                .map_err(|e| anyhow!("wasm_free: {e}"))?,
            qjs_eval: instance
                .get_typed_func(&mut *store, "qjs_eval")
                .map_err(|e| anyhow!("qjs_eval: {e}"))?,
            qjs_new_string: instance
                .get_typed_func(&mut *store, "qjs_new_string")
                .map_err(|e| anyhow!("qjs_new_string: {e}"))?,
            qjs_get_prop_string: instance
                .get_typed_func(&mut *store, "qjs_get_prop_string")
                .map_err(|e| anyhow!("qjs_get_prop_string: {e}"))?,
            qjs_call: instance
                .get_typed_func(&mut *store, "qjs_call")
                .map_err(|e| anyhow!("qjs_call: {e}"))?,
            qjs_is_exception: instance
                .get_typed_func(&mut *store, "qjs_is_exception")
                .map_err(|e| anyhow!("qjs_is_exception: {e}"))?,
            qjs_is_string: instance
                .get_typed_func(&mut *store, "qjs_is_string")
                .map_err(|e| anyhow!("qjs_is_string: {e}"))?,
            qjs_is_function: instance
                .get_typed_func(&mut *store, "qjs_is_function")
                .map_err(|e| anyhow!("qjs_is_function: {e}"))?,
            qjs_get_exception: instance
                .get_typed_func(&mut *store, "qjs_get_exception")
                .map_err(|e| anyhow!("qjs_get_exception: {e}"))?,
            qjs_get_string_len: instance
                .get_typed_func(&mut *store, "qjs_get_string_len")
                .map_err(|e| anyhow!("qjs_get_string_len: {e}"))?,
            qjs_free_cstring: instance
                .get_typed_func(&mut *store, "qjs_free_cstring")
                .map_err(|e| anyhow!("qjs_free_cstring: {e}"))?,
            qjs_free_value: instance
                .get_typed_func(&mut *store, "qjs_free_value")
                .map_err(|e| anyhow!("qjs_free_value: {e}"))?,
            qjs_is_job_pending: instance
                .get_typed_func(&mut *store, "qjs_is_job_pending")
                .map_err(|e| anyhow!("qjs_is_job_pending: {e}"))?,
            qjs_execute_pending_job: instance
                .get_typed_func(&mut *store, "qjs_execute_pending_job")
                .map_err(|e| anyhow!("qjs_execute_pending_job: {e}"))?,
            store,
            memory,
        };
        vm.invoke("_initialize", &initialize, ())?;
        ensure!(
            vm.invoke("qjs_init", &qjs_init, ())? == 0,
            "QuickJS initialization failed"
        );
        vm.invoke(
            "qjs_set_memory_limit",
            &qjs_set_memory_limit,
            16 * 1024 * 1024,
        )?;
        vm.invoke(
            "qjs_set_max_stack_size",
            &qjs_set_max_stack_size,
            256 * 1024,
        )?;
        vm.invoke("qjs_set_interrupt_handler", &qjs_set_interrupt_handler, 1)?;
        execute(&mut vm)
    })
}

/// Actual Wasmtime epoch interrupts can fall just before the absolute
/// Instant because the shared epoch ticks every ten milliseconds. Such an
/// interrupted invocation never supplies a behavioral check receipt.
#[derive(Debug)]
struct GuestInterrupted;
impl std::fmt::Display for GuestInterrupted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("guest execution interrupted")
    }
}
impl std::error::Error for GuestInterrupted {}

fn validate_pure_imports(pre: &InstancePre<State>) -> Result<()> {
    // A future vendor update must not silently introduce imports that can
    // open files/sockets, wait in a host syscall, or invoke arbitrary host
    // callbacks. The fixed binary's module/host-call imports are trapped by
    // PRE. The remaining WASI calls have only empty stdio and clocks/random.
    ensure!(
        pre.module().imports().all(|import| matches!(
            (import.module(), import.name()),
            (
                "env",
                "host_get_timezone_offset"
                    | "host_interrupt"
                    | "host_promise_rejection"
                    | "host_module_normalize"
                    | "host_module_load"
                    | "host_call"
            ) | (
                "wasi_snapshot_preview1",
                "clock_time_get"
                    | "fd_close"
                    | "fd_fdstat_get"
                    | "fd_seek"
                    | "fd_write"
                    | "random_get"
            )
        )),
        "pure JS checker VM import set changed"
    );
    Ok(())
}

/// Prepare the fixed trusted VM before any role request for a run that
/// requires the checker. No selected source or oracle is available here.
pub(super) fn prepare_pure_js_checker(cancels: Vec<CancellationToken>) -> Result<()> {
    let end = Instant::now() + Duration::from_secs(30);
    ensure!(
        cancels.iter().all(|token| !token.is_cancelled()),
        "pure JS preparation retired"
    );
    let pre = compile()?;
    validate_pure_imports(pre)?;
    // Cold trusted compilation cannot be made interruptible by a guest
    // epoch. Join it, then refuse work if retired or the preparation expired.
    ensure!(
        cancels.iter().all(|token| !token.is_cancelled()) && Instant::now() < end,
        "pure JS preparation retired or expired"
    );
    let execution_end = end.min(Instant::now() + Duration::from_secs(5));
    let ready = evaluate_pure_js_case("raw => raw", "0", 32, cancels, execution_end)?;
    ensure!(
        ready.as_deref() == Some("0"),
        "fixed pure JS checker self-test failed"
    );
    Ok(())
}

/// Standalone synchronous pure function, not the code/code_edit tools.
pub(super) fn evaluate_pure_js_case(
    source: &str,
    input: &str,
    max_output: usize,
    mut cancels: Vec<CancellationToken>,
    deadline: Instant,
) -> Result<Option<String>> {
    let cancel = cancels
        .pop()
        .context("missing checker cancellation authority")?;
    ensure!(
        source.len() <= 128 * 1024 && input.len() <= 4096 && max_output <= 4096,
        "pure JS case exceeds bound"
    );
    ensure!(
        !cancel.is_cancelled()
            && !cancels.iter().any(CancellationToken::is_cancelled)
            && Instant::now() < deadline,
        "pure JS check retired"
    );
    // Cold compilation is of the trusted fixed VM, not project code.
    // Recheck all cancellation and the original absolute deadline after it.
    let pre = compile()?;
    validate_pure_imports(pre)?;
    run_until(pre, cancel, cancels, deadline, |vm| {
        // Host initialization errors above propagate as blocked; a real
        // guest failure below is a behavioral failure with no raw output.
        let outcome = (|| -> Result<String> {
            let this = vm.eval_handle("undefined")?;
            let callable = vm.eval_handle(&format!("({source}\n)"))?;
            ensure!(
                invoke_func(vm.store, "qjs_is_function", &vm.qjs_is_function, callable)? != 0,
                "pure JS source is not a function"
            );
            let result = vm.call_with_str_handle(callable, this, input)?;
            ensure!(
                invoke_func(vm.store, "qjs_is_string", &vm.qjs_is_string, result)? != 0,
                "pure JS function must return a JSON string"
            );
            ensure!(
                invoke_func(vm.store, "qjs_is_job_pending", &vm.qjs_is_job_pending, ())? == 0,
                "pure JS function left asynchronous jobs"
            );
            let output = vm.string(result, max_output)?;
            vm.free_value(result)?;
            vm.free_value(callable)?;
            vm.free_value(this)?;
            ensure!(!vm.store.data().interrupted(), "pure JS check retired");
            Ok(output)
        })();
        match outcome {
            Err(error) if error.is::<GuestInterrupted>() => Err(error),
            other => Ok(other.ok()),
        }
    })
}

fn invoke_func<P: WasmParams, R: WasmResults>(
    store: &mut Store<State>,
    name: &str,
    func: &TypedFunc<P, R>,
    args: P,
) -> Result<R> {
    let state = store.data();
    if state.cancelled() {
        bail!(ToolCancelled("code cancelled"));
    }
    ensure!(Instant::now() < state.deadline, "code timed out");
    func.call(&mut *store, args).map_err(|error| {
        let message = format!("code stopped (guest trap or timeout in {name})");
        if error.downcast_ref::<wasmtime::Trap>() == Some(&wasmtime::Trap::Interrupt) {
            anyhow::Error::new(GuestInterrupted).context(message)
        } else {
            anyhow!(message)
        }
    })
}

impl Vm<'_> {
    fn invoke<P: WasmParams, R: WasmResults>(
        &mut self,
        name: &str,
        func: &TypedFunc<P, R>,
        args: P,
    ) -> Result<R> {
        invoke_func(self.store, name, func, args)
    }

    fn alloc(&mut self, size: u32) -> Result<u32> {
        let ptr = invoke_func(self.store, "wasm_malloc", &self.wasm_malloc, size)?;
        ensure!(ptr != 0, "code memory limit exceeded");
        Ok(ptr)
    }

    fn free(&mut self, ptr: u32) -> Result<()> {
        invoke_func(self.store, "wasm_free", &self.wasm_free, ptr)
    }

    fn free_value(&mut self, handle: u32) -> Result<()> {
        invoke_func(self.store, "qjs_free_value", &self.qjs_free_value, handle)
    }

    fn check_exception(&mut self, handle: u32) -> Result<()> {
        if invoke_func(
            self.store,
            "qjs_is_exception",
            &self.qjs_is_exception,
            handle,
        )? != 0
        {
            let exc = invoke_func(self.store, "qjs_get_exception", &self.qjs_get_exception, ())?;
            let msg = self.string(exc, 4096)?;
            self.free_value(exc)?;
            bail!("code: {msg}");
        }
        Ok(())
    }

    fn string(&mut self, value: u32, max: usize) -> Result<String> {
        let len_ptr = self.alloc(4)?;
        let ptr = invoke_func(
            self.store,
            "qjs_get_string_len",
            &self.qjs_get_string_len,
            (value, len_ptr),
        )?;
        ensure!(ptr != 0, "invalid guest string");
        let mut len = [0; 4];
        self.memory.read(&*self.store, len_ptr as usize, &mut len)?;
        let len = u32::from_le_bytes(len) as usize;
        ensure!(len <= max, "code response exceeds limit");
        let mut bytes = vec![0; len];
        self.memory.read(&*self.store, ptr as usize, &mut bytes)?;
        invoke_func(self.store, "qjs_free_cstring", &self.qjs_free_cstring, ptr)?;
        self.free(len_ptr)?;
        Ok(String::from_utf8(bytes)?)
    }

    #[cfg(test)]
    pub(super) fn eval(&mut self, source: &str) -> Result<String> {
        let handle = self.eval_handle(source)?;
        let result = self.string(handle, 128 * 1024)?;
        self.free_value(handle)?;
        Ok(result)
    }

    pub(super) fn eval_handle(&mut self, source: &str) -> Result<u32> {
        let len = u32::try_from(source.len())?;
        let ptr = self.alloc(len + 9)?;
        self.memory
            .write(&mut *self.store, ptr as usize, source.as_bytes())?;
        self.memory.write(
            &mut *self.store,
            ptr as usize + source.len(),
            b"\0code.js\0",
        )?;
        let handle = invoke_func(
            self.store,
            "qjs_eval",
            &self.qjs_eval,
            (ptr, len, ptr + len + 1, 0),
        )?;
        self.free(ptr)?;
        self.check_exception(handle)?;
        Ok(handle)
    }

    pub(super) fn prop(&mut self, obj: u32, name: &str) -> Result<u32> {
        let len = u32::try_from(name.len())?;
        let ptr = self.alloc(len + 1)?;
        self.memory
            .write(&mut *self.store, ptr as usize, name.as_bytes())?;
        self.memory
            .write(&mut *self.store, ptr as usize + name.len(), b"\0")?;
        let handle = invoke_func(
            self.store,
            "qjs_get_prop_string",
            &self.qjs_get_prop_string,
            (obj, ptr),
        )?;
        self.free(ptr)?;
        self.check_exception(handle)?;
        Ok(handle)
    }

    pub(super) fn call_noargs_string(&mut self, func: u32, this_val: u32) -> Result<String> {
        let handle = invoke_func(
            self.store,
            "qjs_call",
            &self.qjs_call,
            (func, this_val, 0, 0),
        )?;
        self.check_exception(handle)?;
        let result = self.string(handle, 128 * 1024)?;
        self.free_value(handle)?;
        Ok(result)
    }

    pub(super) fn call_with_str(&mut self, func: u32, this_val: u32, arg: &str) -> Result<()> {
        let result = self.call_with_str_handle(func, this_val, arg)?;
        self.free_value(result)
    }

    fn call_with_str_handle(&mut self, func: u32, this_val: u32, arg: &str) -> Result<u32> {
        let len = u32::try_from(arg.len())?;
        let str_ptr = self.alloc(len + 1)?;
        self.memory
            .write(&mut *self.store, str_ptr as usize, arg.as_bytes())?;
        self.memory
            .write(&mut *self.store, str_ptr as usize + arg.len(), b"\0")?;
        let str_val = invoke_func(
            self.store,
            "qjs_new_string",
            &self.qjs_new_string,
            (str_ptr, len),
        )?;
        self.free(str_ptr)?;
        self.check_exception(str_val)?;

        let argv_ptr = self.alloc(4)?;
        self.memory
            .write(&mut *self.store, argv_ptr as usize, &str_val.to_le_bytes())?;
        let ret = invoke_func(
            self.store,
            "qjs_call",
            &self.qjs_call,
            (func, this_val, 1, argv_ptr),
        )?;
        self.free(argv_ptr)?;
        self.free_value(str_val)?;
        self.check_exception(ret)?;
        Ok(ret)
    }

    pub(super) fn drain_jobs(&mut self) -> Result<()> {
        while invoke_func(
            self.store,
            "qjs_is_job_pending",
            &self.qjs_is_job_pending,
            (),
        )? != 0
        {
            ensure!(
                invoke_func(
                    self.store,
                    "qjs_execute_pending_job",
                    &self.qjs_execute_pending_job,
                    (),
                )? >= 0,
                "code promise failed"
            );
        }
        Ok(())
    }
}
