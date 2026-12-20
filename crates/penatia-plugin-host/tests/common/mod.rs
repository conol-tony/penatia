//! Shared by the integration tests: build a real plugin component, and a
//! serial port that records what was written to it.

#![allow(dead_code)]

use std::sync::{Arc, Mutex};

use penatia_plugin_host::io::{IoError, PortSink, SerialBackend, SerialPort};
use penatia_plugin_host::{Manifest, PluginRuntime};
use wasmtime::component::Component;

pub struct Built {
    pub wasm: Vec<u8>,
    pub manifest: Manifest,
}

/// Compile a plugin crate to a Wasm component (`cargo xtask plugins` does the
/// same) and read back what was packaged.
pub fn build(plugin: &xtask::Plugin) -> Built {
    let packaged = xtask::build_plugin(plugin).expect("building the plugin component");
    let wasm = std::fs::read(&packaged.wasm).unwrap();
    let manifest = Manifest::parse(&std::fs::read_to_string(&packaged.manifest).unwrap()).unwrap();
    assert_eq!(
        manifest.plugin.sha256.as_deref(),
        Some(packaged.sha256.as_str())
    );
    Built { wasm, manifest }
}

pub fn compile(runtime: &PluginRuntime, built: &Built) -> Component {
    runtime
        .compile(&built.wasm)
        .expect("JIT-compiling the component")
}

/// Everything the plugin wrote and every port it opened.
#[derive(Clone, Default)]
pub struct Wire {
    written: Arc<Mutex<Vec<u8>>>,
    opened: Arc<Mutex<Vec<(String, u32)>>>,
}

impl Wire {
    /// The lines written since the last call.
    pub fn take_lines(&self) -> Vec<String> {
        let bytes = std::mem::take(&mut *self.written.lock().unwrap());
        String::from_utf8(bytes)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    pub fn opened(&self) -> Vec<(String, u32)> {
        self.opened.lock().unwrap().clone()
    }
}

impl SerialBackend for Wire {
    fn open(&mut self, path: &str, baud: u32, _: PortSink) -> Result<Box<dyn SerialPort>, IoError> {
        self.opened.lock().unwrap().push((path.to_owned(), baud));
        Ok(Box::new(self.clone()))
    }
}

impl SerialPort for Wire {
    fn write(&mut self, data: &[u8]) -> Result<usize, IoError> {
        self.written.lock().unwrap().extend_from_slice(data);
        Ok(data.len())
    }
}
