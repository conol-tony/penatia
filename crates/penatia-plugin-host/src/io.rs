//! The backends behind the host imports.
//!
//! The host owns every port and socket; a plugin only ever holds a number.

use std::collections::HashMap;

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum IoError {
    #[error("not supported by this host yet")]
    Unsupported,
    #[error("{0}")]
    Io(String),
}

/// An open serial port. Inbound bytes do not come through here: whoever drives
/// the instance reads the port and delivers a `serial-rx` event.
pub trait SerialPort: Send {
    fn write(&mut self, data: &[u8]) -> Result<usize, IoError>;
}

pub trait SerialBackend: Send {
    /// Open `path` at `baud`, 8N1. Only called for paths the manifest grants.
    fn open(&mut self, path: &str, baud: u32) -> Result<Box<dyn SerialPort>, IoError>;
}

/// The default backend: no real serial I/O yet. A termios backend has to be
/// written against `rustix` or `nix`; the usual crate for this (`serialport`) is
/// MPL-2.0, which the licence constraint rules out.
pub struct NoSerial;

impl SerialBackend for NoSerial {
    fn open(&mut self, _: &str, _: u32) -> Result<Box<dyn SerialPort>, IoError> {
        Err(IoError::Unsupported)
    }
}

/// `host.kv`: durable, namespaced per plugin instance by the host.
pub trait KvStore: Send {
    fn get(&self, key: &str) -> Result<Option<Vec<u8>>, IoError>;
    fn set(&mut self, key: &str, value: Vec<u8>) -> Result<(), IoError>;
    fn delete(&mut self, key: &str) -> Result<(), IoError>;
}

/// Not durable. The real store is `app.plugin_kv`; its client is not written.
#[derive(Debug, Default)]
pub struct MemoryKv(HashMap<String, Vec<u8>>);

impl KvStore for MemoryKv {
    fn get(&self, key: &str) -> Result<Option<Vec<u8>>, IoError> {
        Ok(self.0.get(key).cloned())
    }

    fn set(&mut self, key: &str, value: Vec<u8>) -> Result<(), IoError> {
        self.0.insert(key.to_owned(), value);
        Ok(())
    }

    fn delete(&mut self, key: &str) -> Result<(), IoError> {
        self.0.remove(key);
        Ok(())
    }
}
