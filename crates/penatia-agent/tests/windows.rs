#![cfg(windows)]

use std::process::Command;

#[test]
fn sample_is_local_and_contains_only_the_host() {
    let dir = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_penatia-agent"))
        .env("LOCALAPPDATA", dir.path())
        .env("PENATIA_GATEWAY", "invalid")
        .arg("--sample")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let host = penatia_plugin_host_monitor::Report::parse(&output.stdout).unwrap();
    assert!(host.disk.is_none());
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let system = format!(
        "{}\\",
        std::env::var("SystemDrive").unwrap().to_ascii_uppercase()
    );
    assert_eq!(json["volumes"][system], json["root"]);
    assert!(!dir.path().join("penatia-agent").exists());
}
