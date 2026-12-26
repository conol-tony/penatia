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

#[test]
fn startup_locks_config_before_reading_the_saved_gateway() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("penatia-agent");
    std::fs::create_dir(&dir).unwrap();
    // Fail locally after taking the lock, without starting discovery.
    std::fs::write(dir.join("gateway.json"), b"{}").unwrap();
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_penatia-agent"))
            .env("LOCALAPPDATA", temp.path())
            .env("PENATIA_GATEWAY", "invalid")
            .args(args)
            .output()
            .unwrap()
    };
    let invalid = run(&[]);
    assert!(String::from_utf8_lossy(&invalid.stderr).contains("Expected gateway"));
    let output = run(&["--gateway", "127.0.0.1:14626"]);
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains("missing field"), "{error}");
    assert!(dir.join("lock").exists());
}
