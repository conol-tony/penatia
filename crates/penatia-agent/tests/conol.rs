#![cfg(unix)]

use std::fs;
use std::process::Command;

use penatia_plugin_host_monitor::Report;
use serde_json::Value;

#[test]
fn sample_is_local_and_opt_in() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().canonicalize().unwrap();
    let run = |args: &[&str]| {
        let output = Command::new(env!("CARGO_BIN_EXE_penatia-agent"))
            .env("HOME", &home)
            .env("PENATIA_GATEWAY", "not-an-address")
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    };
    let config = home.join(".config/penatia-agent");
    for name in ["engine", "engine-default", "engine-stage", "engine-lab"] {
        fs::create_dir_all(home.join(".conol").join(name)).unwrap();
    }
    let listed = run(&["--setup-conol"]);
    for name in ["-", "default", "stage", "lab"] {
        assert!(listed.contains(&format!("  {name}  omitted")));
    }
    assert!(!config.join("conol.json").exists());
    let host = run(&["--sample"]);
    assert_eq!(host.lines().count(), 1);
    assert!(Report::parse(host.as_bytes()).is_some());

    run(&["--setup-conol", "2:dev:lab"]);
    let output = run(&["--sample"]);
    let lines: Vec<_> = output.lines().collect();
    assert_eq!(lines.len(), 2);
    assert!(Report::parse(lines[0].as_bytes()).is_some());
    let record: Value = serde_json::from_str(lines[1]).unwrap();
    let slots = &record["conol"]["e"];
    assert!(slots[0].is_null() && slots[1].is_null());
    assert_eq!(slots[2][0], "dev");
    assert!(!lines[1].contains("lab"));
    assert!(!config.join("gateway.json").exists());
    assert!(!config.join("lock").exists());
}
