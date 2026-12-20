//! The backends behind the host imports.
//!
//! The host owns every port and socket; a plugin only ever holds a number.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum IoError {
    #[error("not supported by this host yet")]
    Unsupported,
    #[error("{0}")]
    Io(String),
}

/// What a port hands to the host as it happens.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PortInput {
    Data(Vec<u8>),
    /// The port is gone (unplugged, peer closed). Nothing follows.
    Closed,
}

/// Where a port delivers its input. Called from the port's reader thread; the
/// host turns each call into a `serial-rx` / `serial-closed` event.
pub type PortSink = Box<dyn Fn(PortInput) + Send>;

/// An open serial port: the write half. Dropping it closes the port and stops
/// its reader.
pub trait SerialPort: Send {
    fn write(&mut self, data: &[u8]) -> Result<usize, IoError>;
}

pub trait SerialBackend: Send {
    /// Open `endpoint` at `baud`, 8N1, and deliver what it receives to `sink`.
    /// Only called for endpoints the manifest grants.
    fn open(
        &mut self,
        endpoint: &str,
        baud: u32,
        sink: PortSink,
    ) -> Result<Box<dyn SerialPort>, IoError>;
}

/// A backend with no ports: every open is `unsupported`. The real one is
/// [`crate::serial::SystemSerial`].
pub struct NoSerial;

impl SerialBackend for NoSerial {
    fn open(&mut self, _: &str, _: u32, _: PortSink) -> Result<Box<dyn SerialPort>, IoError> {
        Err(IoError::Unsupported)
    }
}

/// `host.kv`: durable, namespaced per plugin instance by the host.
pub trait KvStore: Send {
    fn get(&self, key: &str) -> Result<Option<Vec<u8>>, IoError>;
    fn set(&mut self, key: &str, value: Vec<u8>) -> Result<(), IoError>;
    fn delete(&mut self, key: &str) -> Result<(), IoError>;
}

/// Not durable. The durable store is `app.plugin_kv`, wired in by `penatia
/// serve`.
/// Clones share the same map, so the store outlives an instance restart.
#[derive(Clone, Debug, Default)]
pub struct MemoryKv(Arc<Mutex<HashMap<String, Vec<u8>>>>);

impl MemoryKv {
    fn map(&self) -> Result<MutexGuard<'_, HashMap<String, Vec<u8>>>, IoError> {
        self.0
            .lock()
            .map_err(|_| IoError::Io("kv store poisoned".to_owned()))
    }
}

impl KvStore for MemoryKv {
    fn get(&self, key: &str) -> Result<Option<Vec<u8>>, IoError> {
        Ok(self.map()?.get(key).cloned())
    }

    fn set(&mut self, key: &str, value: Vec<u8>) -> Result<(), IoError> {
        self.map()?.insert(key.to_owned(), value);
        Ok(())
    }

    fn delete(&mut self, key: &str) -> Result<(), IoError> {
        self.map()?.remove(key);
        Ok(())
    }
}
