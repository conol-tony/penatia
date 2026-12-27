use std::{collections::BTreeMap, env, path::PathBuf, process::Command};

use anyhow::{Context, Result, ensure};
use penatia_plugin_host_monitor::Report;
use sysinfo::{DiskRefreshKind, Disks};

pub type Volumes = BTreeMap<String, [u64; 2]>;

fn drive(path: &str) -> Option<String> {
    let letter = path.as_bytes().first()?;
    (letter.is_ascii_alphabetic() && matches!(path.get(1..), Some(":" | ":\\")))
        .then(|| format!("{}:\\", char::from(letter.to_ascii_uppercase())))
}

pub fn refresh(volumes: &mut Volumes) -> Result<[u64; 2]> {
    let system = drive(&env::var("SystemDrive")?).context("Invalid SystemDrive")?;
    // sysinfo enumerates fixed and removable volumes on Windows.
    let disks =
        Disks::new_with_refreshed_list_specifics(DiskRefreshKind::nothing().with_storage())?;
    volumes.clear();
    for disk in &disks {
        if disk.is_removable() || disk.total_space() == 0 {
            continue;
        }
        if let Some(path) = disk.mount_point().to_str().and_then(drive) {
            volumes.insert(path, [disk.available_space(), disk.total_space()]);
        }
    }
    volumes
        .get(&system)
        .copied()
        .context("System drive unavailable")
}

// Older guests read root and ignore the extra drive map. Preserve a valid
// base report if a machine has more drives than fit in one signed record.
pub fn encode(report: &Report, volumes: &Volumes) -> Result<String> {
    #[derive(serde::Serialize)]
    struct Host<'a> {
        #[serde(flatten)]
        report: &'a Report,
        volumes: &'a Volumes,
    }
    let json = serde_json::to_string(&Host { report, volumes })?;
    if json.len() + 66 > penatia_wire::MAX_LINE {
        return Ok(serde_json::to_string(report)?);
    }
    Ok(json)
}

pub fn private_dir() -> Result<PathBuf> {
    let dir = PathBuf::from(env::var_os("LOCALAPPDATA").context("Missing LOCALAPPDATA")?)
        .join("penatia-agent");
    ensure!(dir.is_absolute(), "Invalid LOCALAPPDATA");
    std::fs::create_dir_all(&dir)?;
    // Restrict inheritance before creating any temporary credential files.
    let status = Command::new(PathBuf::from(env::var_os("SystemRoot").context("Missing SystemRoot")?)
        .join(r"System32\WindowsPowerShell\v1.0\powershell.exe"))
        .args(["-NoProfile", "-NonInteractive", "-Command", r#"
            $ErrorActionPreference = 'Stop'
            $dir = $env:PENATIA_CONFIG_DIR
            if ((Get-Item -LiteralPath $dir -Force).Attributes -band [IO.FileAttributes]::ReparsePoint) { throw 'Invalid config directory' }
            $sid = [Security.Principal.WindowsIdentity]::GetCurrent().User
            $acl = [Security.AccessControl.DirectorySecurity]::new()
            $acl.SetAccessRuleProtection($true, $false)
            $acl.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new($sid,'FullControl','ContainerInherit,ObjectInherit','None','Allow'))
            [IO.Directory]::SetAccessControl($dir, $acl)
        "#])
        .env("PENATIA_CONFIG_DIR", &dir)
        .status()?;
    ensure!(status.success(), "Cannot secure {}", dir.display());
    Ok(dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_only_drive_roots() {
        assert_eq!(drive("d:").as_deref(), Some("D:\\"));
        assert_eq!(drive("C:\\").as_deref(), Some("C:\\"));
        for path in ["", "?:", "1:", "C:\\folder", "\\\\server\\share"] {
            assert_eq!(drive(path), None);
        }
    }

    #[test]
    fn extra_drives_fit_or_fall_back_to_root() {
        let report = Report {
            root: [4, 8],
            memory: [2, 8],
            ..Default::default()
        };
        let mut volumes = Volumes::from([("D:\\".into(), [4, 8]), ("E:\\".into(), [2, 3])]);
        let json = encode(&report, &volumes).unwrap();
        assert_eq!(Report::parse(json.as_bytes()).unwrap().root, [4, 8]);
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["volumes"]["E:\\"][0], 2);
        for letter in 'A'..='Z' {
            volumes.insert(format!("{letter}:\\"), [u64::MAX; 2]);
        }
        assert_eq!(
            encode(&report, &volumes).unwrap(),
            serde_json::to_string(&report).unwrap()
        );
    }
}
