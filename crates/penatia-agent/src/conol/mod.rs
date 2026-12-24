//! Opt-in, counts-only Conol session telemetry (RFC 0004).
mod files;
mod readers;
mod snapshot;

pub use readers::Readers;

use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, ensure};
use rustix::fs::{self, AtFlags, Dir, FileType};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Role {
    Default,
    Prod,
    Staging,
    Dev,
    Test,
    Other,
}

#[derive(Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Binding {
    // Required even for the unnamed installation, where its value is null.
    #[serde(deserialize_with = "Option::deserialize")]
    profile: Option<String>,
    role: Role,
    #[serde(skip_serializing_if = "Option::is_none")]
    data_dir: Option<PathBuf>,
}

fn valid_profile(name: &str) -> bool {
    (1..=24).contains(&name.len())
        && !name.starts_with('-')
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

impl Binding {
    fn path(&self, home: &Path) -> PathBuf {
        self.data_dir
            .clone()
            .unwrap_or_else(|| profile_path(home, self.profile.as_deref()))
    }

    fn parse(arg: &str) -> Result<(usize, Self)> {
        let mut parts = arg.splitn(4, ':');
        let usage = "Expected SLOT:ROLE:PROFILE[:/absolute/dataDir] (use - for unnamed)";
        let index = parts
            .next()
            .context(usage)?
            .parse::<usize>()
            .context(usage)?;
        ensure!(index < 3, "Slot must be 0, 1 or 2");
        let role = Role::deserialize(
            serde::de::value::StrDeserializer::<serde::de::value::Error>::new(
                parts.next().context(usage)?,
            ),
        )?;
        let name = parts.next().context(usage)?;
        let profile = (name != "-").then(|| name.to_owned());
        let data_dir = parts.next().map(PathBuf::from);
        Ok((
            index,
            Self {
                role,
                profile,
                data_dir,
            },
        ))
    }
}

fn profile_path(home: &Path, profile: Option<&str>) -> PathBuf {
    let root = home.join(".conol");
    match profile {
        None => root.join("engine"),
        Some(name) => root.join(format!("engine-{name}")),
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Config {
    v: u8,
    slots: [Option<Binding>; 3],
}

impl Config {
    fn validate(&self, home: &Path) -> Result<()> {
        ensure!(self.v == 1, "Unsupported Conol map version");
        for (i, slot) in self.slots.iter().enumerate() {
            let Some(binding) = slot else { continue };
            ensure!(
                binding.profile.as_deref().is_none_or(valid_profile),
                "Invalid profile in slot {i}"
            );
            let path = binding.path(home);
            ensure!(
                path.is_absolute()
                    && !path.as_os_str().as_encoded_bytes().contains(&0)
                    && !path.components().any(|c| c == Component::ParentDir),
                "Expected absolute dataDir without .. in slot {i}"
            );
            for other in self.slots[..i].iter().flatten() {
                ensure!(binding.role != other.role, "Duplicate role in slot {i}");
                ensure!(path != other.path(home), "Duplicate directory in slot {i}");
            }
        }
        Ok(())
    }

    fn load(home: &Path) -> Result<Option<Self>> {
        let bytes = files::directory(&home.join(".config/penatia-agent"), false)
            .and_then(|dir| files::read(&dir, "conol.json"));
        let bytes = match bytes {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            result => result.context("Expected a private 0600 conol.json")?,
        };
        let map = Self::parse(&bytes)?;
        map.validate(home)?;
        Ok(Some(map))
    }

    fn parse(bytes: &[u8]) -> Result<Self> {
        // Derived structs also accept positional arrays. Require named fields
        // for opt-in, then decode the original bytes to catch duplicate keys.
        let value: serde_json::Value = serde_json::from_slice(bytes)?;
        let slots = value["slots"]
            .as_array()
            .context("Expected a slots array")?;
        for slot in slots.iter().filter(|slot| !slot.is_null()) {
            ensure!(
                slot.is_object()
                    && slot["role"].is_string()
                    && slot.get("dataDir").is_none_or(serde_json::Value::is_string),
                "Expected a binding object with a role and optional dataDir"
            );
        }
        Ok(serde_json::from_slice(bytes)?)
    }

    fn select(&mut self, home: &Path, args: &[String], profiles: &[Option<String>]) -> Result<()> {
        let mut seen = [false; 3];
        for arg in args {
            let (index, binding) = Binding::parse(arg)?;
            ensure!(!seen[index], "Repeated slot {index}");
            seen[index] = true;
            ensure!(
                binding.data_dir.is_some() || profiles.contains(&binding.profile),
                "Profile not discovered for slot {index}"
            );
            if let Some(old) = &self.slots[index]
                && old != &binding
            {
                ensure!(
                    old.role == binding.role
                        && old.path(home) != binding.path(home)
                        && files::directory(&old.path(home), false)
                            .is_err_and(|e| e.kind() == ErrorKind::NotFound),
                    "Slot {index} reserved. Only a missing directory can be remapped in place with the same role"
                );
            }
            self.slots[index] = Some(binding);
        }
        self.validate(home)
    }
}

fn discover(home: &Path) -> Result<Vec<Option<String>>> {
    let root = match files::directory(&home.join(".conol"), false) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(vec![]),
        other => other?,
    };
    let mut profiles = Vec::new();
    for entry in Dir::read_from(&root)? {
        let entry = entry?;
        let Ok(name) = entry.file_name().to_str() else {
            continue;
        };
        let profile = match name {
            "engine" => None,
            _ => match name.strip_prefix("engine-").filter(|p| valid_profile(p)) {
                Some(p) => Some(p.to_owned()),
                None => continue,
            },
        };
        let stat = fs::statat(&root, name, AtFlags::SYMLINK_NOFOLLOW)?;
        if FileType::from_raw_mode(stat.st_mode) == FileType::Directory {
            profiles.push(profile);
        }
    }
    profiles.sort();
    Ok(profiles)
}

pub fn setup(home: &Path, args: Vec<String>) -> Result<()> {
    let profiles = discover(home)?;
    let dir = files::directory(&home.join(".config/penatia-agent"), true)?;
    // Serialize setup's read-modify-rename, including back-to-back invocations.
    dir.lock()
        .context("Could not lock the Conol setup directory")?;
    let mut map = Config::load(home)?.unwrap_or(Config {
        v: 1,
        slots: [None, None, None],
    });
    let selected = map.select(home, &args, &profiles);
    println!("Discovered Conol profiles (- means unnamed):");
    for name in &profiles {
        let slot = map.slots.iter().position(|slot| {
            slot.as_ref()
                .is_some_and(|b| b.path(home) == profile_path(home, name.as_deref()))
        });
        println!(
            "  {}  {}",
            name.as_deref().unwrap_or("-"),
            slot.map_or_else(|| "omitted".into(), |i| format!("slot {i}"))
        );
    }
    selected?;
    for (i, slot) in map.slots.iter().enumerate() {
        if let Some(binding) = slot {
            println!("Slot {i}  {}", serde_json::to_string(binding)?);
        }
    }
    if args.is_empty() {
        println!(
            "No changes. Select up to three with --setup-conol SLOT:ROLE:PROFILE[:/absolute/dataDir] ..."
        );
    } else {
        let observations = map.slots.each_ref().map(|slot| {
            slot.as_ref()
                .map(|binding| snapshot::Observation::read(&binding.path(home)))
        });
        ensure!(
            !readers::duplicates(&observations).contains(&true),
            "Duplicate Conol directory or worker UUID"
        );
        for (binding, observed) in map.slots.iter().zip(observations) {
            if let (Some(binding), Some(data)) = (binding, observed) {
                ensure!(
                    !data.profile_mismatch(binding.profile.as_deref()),
                    "Snapshot profile does not match binding"
                );
            }
        }
        files::save(&dir, &serde_json::to_vec(&map)?)?;
        println!(
            "Saved conol.json. Restart the agent to send roles and counts in plaintext over P1."
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs::{self, Permissions};
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn map_requires_three_typed_positions_and_distinct_roles_and_paths() {
        let home = Path::new("/home/test");
        let valid = |value: serde_json::Value| {
            Config::parse(&serde_json::to_vec(&value).unwrap())
                .is_ok_and(|map| map.validate(home).is_ok())
        };
        let prod = json!({"profile":null,"role":"prod"});
        let custom = json!({"profile":"default","role":"default","dataDir":"/opt/engine"});
        assert!(valid(json!({"v":1,"slots":[prod,null,custom]})));
        assert!(!valid(json!({"v":2,"slots":[prod,null,custom]})));
        assert!(!valid(json!({"v":1,"slots":[prod,null]})));
        assert!(!valid(json!({"v":1,"slots":[prod,null,null,null]})));
        for bad in [
            json!([null, "dev", "/tmp/dev"]),
            json!({"profile":"dev","role":"dev","dataDir":null}),
            json!({"role":"dev"}),
            json!({"profile":"dev","role":"private"}),
            json!({"profile":"dev","role":"prod"}),
            json!({"profile":null,"role":"dev"}),
            json!({"profile":"dev","role":"dev","dataDir":"/home/test/.conol/engine/"}),
            json!({"profile":"dev","role":"dev","dataDir":"relative"}),
            json!({"profile":"dev","role":"dev","dataDir":"/var/../tmp"}),
        ] {
            assert!(!valid(json!({"v":1,"slots":[prod,null,bad]})));
        }
        for name in ["", "-start", "a_b", "../home", "A", &"a".repeat(25)] {
            assert!(!valid_profile(name));
        }
        assert!(valid_profile(&"0".repeat(24)));
    }

    #[test]
    fn discovery_is_local_and_setup_never_shifts_existing_slots() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().canonicalize().unwrap();
        let root = home.join(".conol");
        fs::create_dir(&root).unwrap();
        for suffix in ["", "-default", "-staging", "-a-1", "-Bad", "--bad"] {
            fs::create_dir(root.join(format!("engine{suffix}"))).unwrap();
        }
        symlink(root.join("engine"), root.join("engine-link")).unwrap();
        fs::write(root.join("engine-file"), "").unwrap();
        assert_eq!(
            discover(&home).unwrap(),
            [
                None,
                Some("a-1".into()),
                Some("default".into()),
                Some("staging".into())
            ]
        );
        setup(&home, vec![]).unwrap();
        assert!(Config::load(&home).unwrap().is_none());
        let set = |arg: &str| setup(&home, vec![arg.to_owned()]);
        set("2:staging:staging").unwrap();
        set("0:prod:-").unwrap();
        let config = home.join(".config/penatia-agent/conol.json");
        assert_eq!(
            fs::metadata(&config).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(set("1:prod:default").is_err());
        assert!(set("2:dev:a-1").is_err());
        assert!(set("2:staging:a-1").is_err());
        assert!(set("3:dev:default").is_err());
        assert!(set("1:test:absent").is_err());
        fs::rename(root.join("engine-staging"), root.join("engine-next")).unwrap();
        let slots = Config::load(&home).unwrap().unwrap().slots;
        assert!(slots[1].is_none());
        assert_eq!(
            slots[2].as_ref().unwrap().profile.as_deref(),
            Some("staging")
        );
        set("2:staging:next").unwrap();
        assert!(Config::load(&home).unwrap().unwrap().slots[1].is_none());
        fs::set_permissions(&config, Permissions::from_mode(0o644)).unwrap();
        assert!(Config::load(&home).is_err());
    }
}
