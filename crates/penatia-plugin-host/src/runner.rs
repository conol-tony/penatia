//! The actor around a plugin instance (RFC 0003 §1, §4).
//!
//! One thread per instance, separate from whatever serves requests. The
//! thread owns the instance and is the only thing that calls it, so calls are
//! never re-entered. It wakes for exactly three reasons — a message arrived, a
//! timer is due, or it is told to stop — and otherwise sleeps.
//!
//! * **Events** from ports and timers are queued and delivered one at a time.
//! * **Commands** share the queue but go first: a flood of serial input cannot
//!   delay an action.
//! * **Failure**: a trap or a missed deadline discards the instance. A fresh
//!   one starts after a backoff that doubles each time; after
//!   `max_failures` in a row the plugin is disabled until restarted by hand.
//! * **Shutdown** runs `teardown` on a healthy instance and joins the thread.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use wasmtime::component::Component;

use crate::host::Inbox;
use crate::io::{KvStore, MemoryKv, SerialBackend};
use crate::manifest::Manifest;
use crate::runtime::{Applied, CallError, HostConfig, PluginInstance, PluginRuntime, TimerRequest};
use crate::types::{
    Access, CapabilityId, Command, DeviceDecl, Effect, Event, Observation, Outcome,
};

/// How the runner restarts a failed instance.
#[derive(Clone, Copy, Debug)]
pub struct RestartPolicy {
    /// Wait before the first restart; doubles on each consecutive failure.
    pub initial_backoff: Duration,
    pub max_backoff: Duration,
    /// Consecutive failures before the plugin is disabled.
    pub max_failures: u32,
    /// An instance that ran this long without failing clears the count.
    pub healthy_after: Duration,
}

impl Default for RestartPolicy {
    fn default() -> Self {
        Self {
            initial_backoff: Duration::from_secs(1),
            max_backoff: Duration::from_secs(60),
            max_failures: 5,
            healthy_after: Duration::from_secs(60),
        }
    }
}

/// Everything needed to run one plugin instance.
pub struct RunnerConfig {
    /// The installed instance name; what the core knows the plugin as.
    pub instance: String,
    pub manifest: Manifest,
    /// Owner-supplied settings handed to `init`.
    pub settings: Vec<(String, String)>,
    /// A serial backend for each (re)started instance.
    pub serial: Box<dyn Fn() -> Box<dyn SerialBackend> + Send>,
    /// The `host.kv` store for each (re)started instance. It has to outlive a
    /// restart: [`memory_kv`] for one that is not durable.
    pub kv: KvFactory,
    pub restart: RestartPolicy,
}

pub type KvFactory = Box<dyn Fn() -> Box<dyn KvStore> + Send>;

/// A `host.kv` store in memory, shared by every instance the runner starts.
pub fn memory_kv() -> KvFactory {
    let kv = MemoryKv::default();
    Box::new(move || Box::new(kv.clone()))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Status {
    /// `init` returned; the instance is taking events.
    Running,
    /// The instance failed and a new one starts after `restart_in`.
    Failed {
        reason: String,
        restart_in: Duration,
    },
    /// Too many failures in a row. Stays down until the runner is replaced.
    Disabled {
        reason: String,
    },
    Stopped,
}

/// Where the runner reports what the plugin did. Called on the runner thread,
/// only for calls that returned: a trap produces no `applied`.
pub trait Sink: Send {
    fn declared(&mut self, devices: &[DeviceDecl]);
    /// Effects returned by a call and observations from `host.emit`.
    fn applied(&mut self, effects: &[Effect], observations: &[Observation]);
    /// A command finished inside `on-command`, or never reached the plugin.
    /// `failure: None` is success. (A command the plugin *accepted* finishes
    /// later, as a `command-result` effect.)
    fn command_finished(&mut self, id: u64, failure: Option<String>);
    fn status(&mut self, status: &Status);
}

enum Message {
    /// An event from a port, tagged with the instance generation that opened
    /// it: input for a discarded instance is dropped.
    Event(u64, Event),
    Command(Command),
    Shutdown,
}

/// A running plugin. Dropping the handle shuts the plugin down.
pub struct PluginHandle {
    sender: Sender<Message>,
    thread: Option<JoinHandle<()>>,
}

impl PluginHandle {
    /// Queue a command for the plugin. It runs ahead of queued events.
    pub fn command(&self, command: Command) {
        // If the runner is gone the command is simply never delivered; its
        // ticket expires in the core.
        let _ = self.sender.send(Message::Command(command));
    }

    /// Run `teardown` and wait for the thread.
    pub fn shutdown(mut self) {
        self.stop();
    }

    fn stop(&mut self) {
        let _ = self.sender.send(Message::Shutdown);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for PluginHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Start a plugin on its own thread.
pub fn spawn(
    runtime: Arc<PluginRuntime>,
    component: Component,
    config: RunnerConfig,
    sink: Box<dyn Sink>,
) -> std::io::Result<PluginHandle> {
    let (sender, receiver) = mpsc::channel();
    let runner = Runner {
        runtime,
        component,
        sender: sender.clone(),
        receiver,
        sink,
        generation: 0,
        devices: Vec::new(),
        events: VecDeque::new(),
        commands: VecDeque::new(),
        timers: HashMap::new(),
        config,
    };
    let thread = thread::Builder::new()
        .name(format!("plugin {}", runner.config.instance))
        .spawn(move || runner.run())?;
    Ok(PluginHandle {
        sender,
        thread: Some(thread),
    })
}

struct Timer {
    due: Instant,
    period: Option<Duration>,
}

/// Why the inner loop ended.
enum Exit {
    Shutdown,
    Failed(String),
}

struct Runner {
    runtime: Arc<PluginRuntime>,
    component: Component,
    config: RunnerConfig,
    sender: Sender<Message>,
    receiver: Receiver<Message>,
    sink: Box<dyn Sink>,
    generation: u64,
    devices: Vec<DeviceDecl>,
    events: VecDeque<Event>,
    commands: VecDeque<Command>,
    timers: HashMap<u32, Timer>,
}

impl Runner {
    fn run(mut self) {
        let policy = self.config.restart;
        let mut failures = 0u32;
        loop {
            let started = Instant::now();
            let reason = match self.run_instance() {
                Exit::Shutdown => break,
                Exit::Failed(reason) => reason,
            };
            if started.elapsed() >= policy.healthy_after {
                failures = 0;
            }
            failures += 1;
            self.fail_queued_commands("the plugin is not running");
            if failures >= policy.max_failures {
                tracing::error!(plugin = %self.config.instance, %reason, "plugin disabled");
                self.sink.status(&Status::Disabled { reason });
                self.idle(None);
                break;
            }
            let exponent = failures.saturating_sub(1).min(16);
            let restart_in = policy
                .initial_backoff
                .saturating_mul(1 << exponent)
                .min(policy.max_backoff);
            tracing::warn!(plugin = %self.config.instance, %reason, ?restart_in, "plugin failed");
            self.sink.status(&Status::Failed { reason, restart_in });
            if self.idle(Some(restart_in)) {
                break;
            }
        }
        self.sink.status(&Status::Stopped);
    }

    /// One instance, from `init` until it fails or is told to stop.
    fn run_instance(&mut self) -> Exit {
        self.generation += 1;
        self.events.clear();
        self.timers.clear();

        let generation = self.generation;
        let sender = self.sender.clone();
        let inbox: Inbox = Arc::new(move |event| {
            let _ = sender.send(Message::Event(generation, event));
        });
        let host = HostConfig {
            instance: self.config.instance.clone(),
            serial: (self.config.serial)(),
            kv: (self.config.kv)(),
            secrets: HashMap::new(),
            inbox: Some(inbox),
        };
        let mut instance =
            match self
                .runtime
                .instantiate(&self.component, &self.config.manifest, host)
            {
                Ok(instance) => instance,
                Err(err) => return Exit::Failed(format!("instantiate: {err}")),
            };
        match instance.init(self.config.settings.clone()) {
            Ok(applied) => {
                self.devices.clone_from(&applied.value.devices);
                self.sink.declared(&self.devices);
                self.after_call(&applied, &[]);
            }
            Err(err) => return Exit::Failed(format!("init: {err}")),
        }
        self.sink.status(&Status::Running);

        loop {
            // Commands first: the priority lane.
            let result = if let Some(command) = self.commands.pop_front() {
                self.deliver_command(&mut instance, &command)
            } else if let Some(event) = self.events.pop_front() {
                self.deliver_event(&mut instance, &event)
            } else if let Some(id) = self.due_timer() {
                self.deliver_event(&mut instance, &Event::Timer(id))
            } else {
                if self.wait() {
                    if let Err(err) = instance.teardown() {
                        tracing::warn!(plugin = %self.config.instance, %err, "teardown failed");
                    }
                    return Exit::Shutdown;
                }
                Ok(())
            };
            if let Err(reason) = result {
                // Dropping the instance closes its ports and stops their readers.
                return Exit::Failed(reason);
            }
        }
    }

    /// `Err` means the instance is no longer usable.
    fn deliver_event(
        &mut self,
        instance: &mut PluginInstance,
        event: &Event,
    ) -> Result<(), String> {
        match instance.on_event(event) {
            Ok(applied) => {
                let effects = applied.value.clone();
                self.after_call(&applied, &effects);
                Ok(())
            }
            // The plugin said no and is still healthy.
            Err(CallError::Plugin(error)) => {
                tracing::warn!(plugin = %self.config.instance, error = %error.message, "on-event");
                Ok(())
            }
            Err(err) => Err(format!("on-event: {err}")),
        }
    }

    fn deliver_command(
        &mut self,
        instance: &mut PluginInstance,
        command: &Command,
    ) -> Result<(), String> {
        match instance.on_command(command) {
            Ok(applied) => {
                self.after_call(&applied, &[]);
                match &applied.value {
                    Outcome::Accepted => {}
                    Outcome::Done => self.sink.command_finished(command.id, None),
                    Outcome::Rejected(reason) => {
                        self.sink.command_finished(command.id, Some(reason.clone()));
                    }
                }
                Ok(())
            }
            Err(CallError::Plugin(error)) => {
                self.sink.command_finished(command.id, Some(error.message));
                Ok(())
            }
            Err(err) => {
                self.sink
                    .command_finished(command.id, Some(format!("the plugin failed: {err}")));
                Err(format!("on-command: {err}"))
            }
        }
    }

    /// Apply what a returned call asked for: timers, then effects.
    fn after_call<T>(&mut self, applied: &Applied<T>, effects: &[Effect]) {
        let now = Instant::now();
        for request in &applied.timers {
            match *request {
                TimerRequest::Set {
                    id,
                    after_ms,
                    repeat,
                } => {
                    let after = Duration::from_millis(u64::from(after_ms));
                    // A repeating timer needs a period; never spin.
                    let period = repeat.then(|| after.max(Duration::from_millis(10)));
                    self.timers.insert(
                        id,
                        Timer {
                            due: now + after,
                            period,
                        },
                    );
                }
                TimerRequest::Cancel { id } => {
                    self.timers.remove(&id);
                }
            }
        }
        // Reuse the declaration sink so the registry and persistent series
        // exist before ingest. Never create a device or endpoint here.
        for (key, number, capabilities) in &applied.extensions {
            let Some(device) = self.devices.iter().find(|d| d.key == *key) else {
                continue;
            };
            let Some(endpoint) = device.endpoints.iter().find(|e| e.number == *number) else {
                continue;
            };
            let mut delta = endpoint.clone();
            delta.capabilities = capabilities
                .iter()
                .filter(|c| {
                    let CapabilityId::Extension(id) = &c.id else {
                        return false;
                    };
                    !c.access.contains(Access::WRITABLE)
                        && self
                            .config
                            .manifest
                            .provides
                            .extensions
                            .iter()
                            .any(|pattern| {
                                pattern
                                    .strip_suffix('*')
                                    .map_or(pattern == id, |prefix| id.starts_with(prefix))
                            })
                })
                .cloned()
                .collect();
            if !delta.capabilities.is_empty() {
                self.sink.declared(&[DeviceDecl {
                    endpoints: vec![delta],
                    ..device.clone()
                }]);
            }
        }
        if !effects.is_empty() || !applied.observations.is_empty() {
            self.sink.applied(effects, &applied.observations);
        }
    }

    /// The id of a timer that is due, re-arming or removing it.
    fn due_timer(&mut self) -> Option<u32> {
        let now = Instant::now();
        let id = self
            .timers
            .iter()
            .find(|(_, timer)| timer.due <= now)
            .map(|(id, _)| *id)?;
        match self.timers.get(&id).and_then(|timer| timer.period) {
            Some(period) => {
                if let Some(timer) = self.timers.get_mut(&id) {
                    timer.due = now + period;
                }
            }
            None => {
                self.timers.remove(&id);
            }
        }
        Some(id)
    }

    /// Sleep until a message arrives or the next timer is due, then move
    /// everything that is waiting into the local queues. Returns `true` on
    /// shutdown.
    fn wait(&mut self) -> bool {
        let next_due = self.timers.values().map(|timer| timer.due).min();
        let first = match next_due {
            Some(due) => {
                match self
                    .receiver
                    .recv_timeout(due.saturating_duration_since(Instant::now()))
                {
                    Ok(message) => Some(message),
                    Err(RecvTimeoutError::Timeout) => None,
                    Err(RecvTimeoutError::Disconnected) => return true,
                }
            }
            None => match self.receiver.recv() {
                Ok(message) => Some(message),
                Err(_) => return true,
            },
        };
        let mut shutdown = false;
        for message in first
            .into_iter()
            .chain(self.receiver.try_iter().collect::<Vec<_>>())
        {
            match message {
                Message::Event(generation, event) if generation == self.generation => {
                    self.events.push_back(event);
                }
                Message::Event(..) => {}
                Message::Command(command) => self.commands.push_back(command),
                Message::Shutdown => shutdown = true,
            }
        }
        shutdown
    }

    /// No instance: wait out a backoff (`Some`) or for shutdown (`None`),
    /// refusing commands meanwhile. Returns `true` on shutdown.
    fn idle(&mut self, duration: Option<Duration>) -> bool {
        let until = duration.map(|duration| Instant::now() + duration);
        loop {
            let message = match until {
                Some(until) => {
                    match self
                        .receiver
                        .recv_timeout(until.saturating_duration_since(Instant::now()))
                    {
                        Ok(message) => message,
                        Err(RecvTimeoutError::Timeout) => return false,
                        Err(RecvTimeoutError::Disconnected) => return true,
                    }
                }
                None => match self.receiver.recv() {
                    Ok(message) => message,
                    Err(_) => return true,
                },
            };
            match message {
                Message::Shutdown => return true,
                Message::Command(command) => {
                    self.sink
                        .command_finished(command.id, Some("the plugin is not running".into()));
                }
                Message::Event(..) => {}
            }
        }
    }

    fn fail_queued_commands(&mut self, reason: &str) {
        for command in std::mem::take(&mut self.commands) {
            self.sink
                .command_finished(command.id, Some(reason.to_owned()));
        }
    }
}
