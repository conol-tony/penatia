//! The host side of `wit/plugin.wit`: one [`HostState`] per plugin instance,
//! implementing every import.
//!
//! Each import checks the manifest when it is called. Nothing is ambient: a
//! plugin that was not granted a serial port gets `denied`, whatever it asks.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use wasmtime::StoreLimits;

use crate::io::{IoError, KvStore, PortInput, SerialBackend, SerialPort};
use crate::manifest::Permissions;
use crate::runtime::TimerRequest;

#[allow(missing_docs, clippy::all)]
pub mod bindings {
    wasmtime::component::bindgen!({ path: "../../wit", world: "device-plugin" });
}

use bindings::penatia::plugin::types::{
    BytesIn, CapabilityDecl, Error, ErrorCode, Event, Observation,
};
use bindings::penatia::plugin::{clock, emit, kv, log, net, secrets, serial, stream, timer, types};

/// What a call asked for that only takes effect if the call returns.
#[derive(Default)]
pub(crate) struct Pending {
    pub observations: Vec<Observation>,
    pub extensions: Vec<(String, u16, Vec<CapabilityDecl>)>,
    pub timers: Vec<TimerRequest>,
}

/// Where events produced outside a call (bytes arriving on a port) are queued
/// for the instance. Called from reader threads.
pub type Inbox = Arc<dyn Fn(Event) + Send + Sync>;

pub struct HostState {
    pub(crate) inbox: Option<Inbox>,
    pub(crate) instance: String,
    pub(crate) permissions: Permissions,
    pub(crate) limits: StoreLimits,
    pub(crate) serial: Box<dyn SerialBackend>,
    pub(crate) ports: HashMap<u32, Box<dyn SerialPort>>,
    pub(crate) next_handle: u32,
    pub(crate) kv: Box<dyn KvStore>,
    pub(crate) secrets: HashMap<String, String>,
    pub(crate) pending: Pending,
    pub(crate) started: Instant,
}

fn error(code: ErrorCode, message: impl Into<String>) -> Error {
    Error {
        code,
        message: message.into(),
    }
}

fn denied(what: &str) -> Error {
    error(
        ErrorCode::Denied,
        format!("the manifest does not grant {what}"),
    )
}

fn unsupported(what: &str) -> Error {
    error(
        ErrorCode::Unsupported,
        format!("{what} is not implemented by this host yet"),
    )
}

impl From<IoError> for Error {
    fn from(err: IoError) -> Self {
        match err {
            IoError::Unsupported => error(ErrorCode::Unsupported, err.to_string()),
            IoError::Io(message) => error(ErrorCode::Io, message),
        }
    }
}

impl types::Host for HostState {}

impl serial::Host for HostState {
    fn open(&mut self, path: String, baud: u32) -> Result<u32, Error> {
        if !self.permissions.serial.contains(&path) {
            return Err(denied(&format!("serial:{path}")));
        }
        let handle = self.next_handle + 1;
        let inbox = self.inbox.clone();
        let port = self.serial.open(
            &path,
            baud,
            Box::new(move |input| {
                let Some(inbox) = &inbox else { return };
                inbox(match input {
                    PortInput::Data(data) => {
                        tracing::trace!(target: "penatia::wire", handle, rx = %data.escape_ascii());
                        Event::SerialRx(BytesIn { handle, data })
                    }
                    PortInput::Closed => Event::SerialClosed(handle),
                });
            }),
        )?;
        self.next_handle = handle;
        self.ports.insert(handle, port);
        Ok(handle)
    }

    fn write(&mut self, handle: u32, data: Vec<u8>) -> Result<u32, Error> {
        let port = self
            .ports
            .get_mut(&handle)
            .ok_or_else(|| error(ErrorCode::NotFound, "no such serial handle"))?;
        tracing::trace!(target: "penatia::wire", handle, tx = %data.escape_ascii());
        let written = port.write(&data)?;
        Ok(u32::try_from(written).unwrap_or(u32::MAX))
    }

    fn close(&mut self, handle: u32) {
        self.ports.remove(&handle);
    }
}

impl net::Host for HostState {
    fn connect_tcp(&mut self, endpoint: String) -> Result<u32, Error> {
        self.net_gate(&endpoint)
    }

    fn bind_udp(&mut self, endpoint: String) -> Result<u32, Error> {
        self.net_gate(&endpoint)
    }

    fn send(&mut self, _: u32, _: Vec<u8>) -> Result<u32, Error> {
        Err(error(ErrorCode::NotFound, "no such network handle"))
    }

    fn send_to(&mut self, _: u32, _: String, _: Vec<u8>) -> Result<u32, Error> {
        Err(error(ErrorCode::NotFound, "no such network handle"))
    }

    fn close(&mut self, _: u32) {}
}

impl HostState {
    /// The permission check is real; the sockets behind it are not written.
    fn net_gate(&self, endpoint: &str) -> Result<u32, Error> {
        if !self
            .permissions
            .net
            .iter()
            .any(|granted| granted == endpoint)
        {
            return Err(denied(&format!("net:{endpoint}")));
        }
        Err(unsupported("host.net"))
    }
}

impl timer::Host for HostState {
    fn set(&mut self, id: u32, after_ms: u32, repeat: bool) {
        self.pending.timers.push(TimerRequest::Set {
            id,
            after_ms,
            repeat,
        });
    }

    fn cancel(&mut self, id: u32) {
        self.pending.timers.push(TimerRequest::Cancel { id });
    }
}

impl kv::Host for HostState {
    fn get(&mut self, key: String) -> Result<Option<Vec<u8>>, Error> {
        self.kv_gate()?;
        Ok(self.kv.get(&key)?)
    }

    fn set(&mut self, key: String, value: Vec<u8>) -> Result<(), Error> {
        self.kv_gate()?;
        Ok(self.kv.set(&key, value)?)
    }

    fn delete(&mut self, key: String) -> Result<(), Error> {
        self.kv_gate()?;
        Ok(self.kv.delete(&key)?)
    }
}

impl HostState {
    fn kv_gate(&self) -> Result<(), Error> {
        if self.permissions.kv {
            Ok(())
        } else {
            Err(denied("kv"))
        }
    }
}

impl secrets::Host for HostState {
    fn get(&mut self, slot: String) -> Result<Option<String>, Error> {
        if !self.permissions.secrets.contains(&slot) {
            return Err(denied(&format!("secret:{slot}")));
        }
        Ok(self.secrets.get(&slot).cloned())
    }
}

impl emit::Host for HostState {
    fn extend(&mut self, device: String, endpoint: u16, capabilities: Vec<CapabilityDecl>) {
        self.pending
            .extensions
            .push((device, endpoint, capabilities));
    }

    fn observations(&mut self, batch: Vec<Observation>) {
        self.pending.observations.extend(batch);
    }
}

impl stream::Host for HostState {
    fn open_track(&mut self, _: stream::Track) -> Result<u32, Error> {
        if !self.permissions.stream {
            return Err(denied("stream"));
        }
        Err(unsupported("host.stream"))
    }

    fn write(&mut self, _: u32, _: Vec<u8>) -> Result<(), Error> {
        Err(error(ErrorCode::NotFound, "no such track"))
    }

    fn close_track(&mut self, _: u32) {}
}

impl clock::Host for HostState {
    fn now_unix_ms(&mut self) -> u64 {
        let since_epoch = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        u64::try_from(since_epoch.as_millis()).unwrap_or(u64::MAX)
    }

    fn monotonic_ms(&mut self) -> u64 {
        u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX)
    }
}

impl log::Host for HostState {
    fn write(&mut self, level: log::Level, message: String) {
        let plugin = self.instance.as_str();
        match level {
            log::Level::Debug => tracing::debug!(plugin, "{message}"),
            log::Level::Info => tracing::info!(plugin, "{message}"),
            log::Level::Warn => tracing::warn!(plugin, "{message}"),
            log::Level::Error => tracing::error!(plugin, "{message}"),
        }
    }
}
