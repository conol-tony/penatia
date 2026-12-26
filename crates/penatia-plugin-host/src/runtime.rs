//! Wasmtime: compile on load, bound every call in time and memory.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use wasmtime::component::{Component, HasSelf, Linker};
use wasmtime::{Config, Engine, Store, StoreLimitsBuilder, Trap};

use crate::artifact::{self, ArtifactError};
use crate::host::bindings::DevicePlugin;
use crate::host::bindings::penatia::plugin::types::{
    CapabilityDecl, Command, Effect, Error as PluginError, Event, InitResult, Observation, Outcome,
    PluginConfig,
};
use crate::host::{HostState, Inbox, Pending};
use crate::io::{KvStore, MemoryKv, NoSerial, SerialBackend};
use crate::manifest::Manifest;

/// How often the epoch advances. A deadline is enforced to this resolution.
const EPOCH_TICK: Duration = Duration::from_millis(10);

#[derive(Debug, thiserror::Error)]
pub enum LoadError {
    #[error(transparent)]
    Artifact(#[from] ArtifactError),
    #[error("wasmtime: {0}")]
    Wasmtime(String),
}

fn wasmtime_error(err: wasmtime::Error) -> LoadError {
    LoadError::Wasmtime(format!("{err:#}"))
}

/// One engine for every plugin, plus the thread that advances its epoch.
pub struct PluginRuntime {
    engine: Engine,
    stop: Arc<AtomicBool>,
    ticker: Option<JoinHandle<()>>,
}

impl PluginRuntime {
    pub fn new() -> Result<Self, LoadError> {
        let mut config = Config::new();
        config.epoch_interruption(true);
        let engine = Engine::new(&config).map_err(wasmtime_error)?;

        let stop = Arc::new(AtomicBool::new(false));
        let ticker = thread::Builder::new()
            .name("penatia-epoch".into())
            .spawn({
                let (engine, stop) = (engine.clone(), stop.clone());
                move || {
                    while !stop.load(Ordering::Relaxed) {
                        thread::sleep(EPOCH_TICK);
                        engine.increment_epoch();
                    }
                }
            })
            .map_err(|err| LoadError::Wasmtime(err.to_string()))?;
        Ok(Self {
            engine,
            stop,
            ticker: Some(ticker),
        })
    }

    /// JIT-compile a `.wasm` component (DR-0011). There is deliberately no way
    /// to hand this crate precompiled code.
    ///
    /// This does not check the signature: call [`artifact::verify`] at install.
    pub fn compile(&self, wasm: &[u8]) -> Result<Component, LoadError> {
        artifact::check_format(wasm)?;
        Component::from_binary(&self.engine, wasm).map_err(wasmtime_error)
    }

    /// A fresh instance with its own store, its own memory limit and only the
    /// permissions in `manifest`.
    pub fn instantiate(
        &self,
        component: &Component,
        manifest: &Manifest,
        config: HostConfig,
    ) -> Result<PluginInstance, LoadError> {
        let memory_bytes = usize::try_from(manifest.limits.memory_mb)
            .unwrap_or(usize::MAX)
            .saturating_mul(1 << 20);
        let limits = StoreLimitsBuilder::new()
            .memory_size(memory_bytes)
            .instances(8)
            .memories(4)
            .trap_on_grow_failure(true)
            .build();
        let state = HostState {
            inbox: config.inbox,
            instance: config.instance,
            permissions: manifest.permissions.clone(),
            limits,
            serial: config.serial,
            ports: HashMap::new(),
            next_handle: 0,
            kv: config.kv,
            secrets: config.secrets,
            pending: Pending::default(),
            started: Instant::now(),
        };
        let mut store = Store::new(&self.engine, state);
        store.limiter(|state| &mut state.limits);
        store.epoch_deadline_trap();

        let deadline = Duration::from_millis(u64::from(manifest.limits.deadline_ms));
        // Round up, and one more tick because the current one is partly spent.
        let deadline_ticks =
            u64::try_from(deadline.as_millis().div_ceil(EPOCH_TICK.as_millis())).unwrap_or(1) + 1;
        // Instantiation runs guest start code: bound it like any other call.
        store.set_epoch_deadline(deadline_ticks);

        let mut linker = Linker::new(&self.engine);
        DevicePlugin::add_to_linker::<_, HasSelf<_>>(&mut linker, |state| state)
            .map_err(wasmtime_error)?;
        let bindings =
            DevicePlugin::instantiate(&mut store, component, &linker).map_err(wasmtime_error)?;
        Ok(PluginInstance {
            store,
            bindings,
            deadline_ticks,
            failed: false,
        })
    }
}

impl Drop for PluginRuntime {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(ticker) = self.ticker.take() {
            let _ = ticker.join();
        }
    }
}

/// What the embedding supplies for one instance.
pub struct HostConfig {
    /// The installed instance name; namespaces kv and tags log lines.
    pub instance: String,
    pub serial: Box<dyn SerialBackend>,
    pub kv: Box<dyn KvStore>,
    /// Secret slots the owner filled in.
    pub secrets: HashMap<String, String>,
    /// Receives the events ports produce between calls. `None` drops them.
    pub inbox: Option<Inbox>,
}

impl HostConfig {
    /// No serial ports, a non-durable kv, no secrets, no inbox.
    pub fn new(instance: impl Into<String>) -> Self {
        Self {
            instance: instance.into(),
            serial: Box::new(NoSerial),
            kv: Box::new(MemoryKv::default()),
            secrets: HashMap::new(),
            inbox: None,
        }
    }
}

/// A timer the plugin asked for. Arming and firing it is the job of whoever
/// drives the instance.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimerRequest {
    Set {
        id: u32,
        after_ms: u32,
        repeat: bool,
    },
    Cancel {
        id: u32,
    },
}

/// A call that returned: its value, and what it asked the host to do.
#[derive(Debug)]
pub struct Applied<T> {
    pub value: T,
    /// From `host.emit`.
    pub observations: Vec<Observation>,
    pub extensions: Vec<(String, u16, Vec<CapabilityDecl>)>,
    pub timers: Vec<TimerRequest>,
}

#[derive(Debug, thiserror::Error)]
pub enum CallError {
    /// The call ran past its deadline and was interrupted.
    #[error("the call ran past its deadline")]
    Deadline,
    /// The guest trapped: out of memory, a panic, an unreachable.
    #[error("the plugin trapped: {0}")]
    Trap(String),
    /// The plugin returned an error of its own; it is still healthy.
    #[error("the plugin reported: {}", .0.message)]
    Plugin(PluginError),
    /// An earlier call trapped. The instance must be replaced, not reused.
    #[error("the instance has failed and must be restarted")]
    Failed,
}

/// One plugin instance: a single-threaded actor body. One call at a time, by
/// construction (`&mut self`).
pub struct PluginInstance {
    store: Store<HostState>,
    bindings: DevicePlugin,
    deadline_ticks: u64,
    failed: bool,
}

impl PluginInstance {
    pub fn init(
        &mut self,
        settings: Vec<(String, String)>,
    ) -> Result<Applied<InitResult>, CallError> {
        let config = PluginConfig {
            instance: self.store.data().instance.clone(),
            settings,
        };
        self.call(|bindings, store| bindings.penatia_plugin_plugin().call_init(store, &config))
    }

    pub fn on_event(&mut self, event: &Event) -> Result<Applied<Vec<Effect>>, CallError> {
        self.call(|bindings, store| bindings.penatia_plugin_plugin().call_on_event(store, event))
    }

    pub fn on_command(&mut self, command: &Command) -> Result<Applied<Outcome>, CallError> {
        self.call(|bindings, store| {
            bindings
                .penatia_plugin_plugin()
                .call_on_command(store, command)
        })
    }

    /// Unload cleanly. Skipped for a failed instance: just drop it.
    pub fn teardown(mut self) -> Result<(), CallError> {
        self.call(|bindings, store| bindings.penatia_plugin_plugin().call_teardown(store))
            .map(|_| ())
    }

    pub fn has_failed(&self) -> bool {
        self.failed
    }

    /// Run one guest call under the deadline. What the call asked of the host
    /// (observations, timers) is handed back only if it returned normally: a
    /// trap or an error means no effect.
    fn call<T>(
        &mut self,
        guest: impl FnOnce(
            &DevicePlugin,
            &mut Store<HostState>,
        ) -> wasmtime::Result<Result<T, PluginError>>,
    ) -> Result<Applied<T>, CallError> {
        if self.failed {
            return Err(CallError::Failed);
        }
        self.store.data_mut().pending = Pending::default();
        self.store.set_epoch_deadline(self.deadline_ticks);
        let result = guest(&self.bindings, &mut self.store);
        let pending = std::mem::take(&mut self.store.data_mut().pending);
        match result {
            Ok(Ok(value)) => Ok(Applied {
                value,
                observations: pending.observations,
                extensions: pending.extensions,
                timers: pending.timers,
            }),
            Ok(Err(error)) => Err(CallError::Plugin(error)),
            Err(trap) => {
                self.failed = true;
                if trap.downcast_ref::<Trap>() == Some(&Trap::Interrupt) {
                    Err(CallError::Deadline)
                } else {
                    Err(CallError::Trap(format!("{trap:#}")))
                }
            }
        }
    }
}
