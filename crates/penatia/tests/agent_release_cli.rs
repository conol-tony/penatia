//! CLI tests for `penatia agent-release` (keygen, sign, verify, rotation).

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::process::Command;

use tempfile::TempDir;

fn penatia() -> Command {
    Command::new(env!("CARGO_BIN_EXE_penatia"))
}

fn valid_elf_x86_64() -> Vec<u8> {
    let mut buf = vec![0u8; 128];
    buf[0..4].copy_from_slice(b"\x7fELF");
    buf[4] = 2; // ELF64
    buf[5] = 1; // little-endian
    buf[6] = 1; // EV_CURRENT
    buf[16..18].copy_from_slice(&3u16.to_le_bytes()); // ET_DYN (PIE)
    buf[18..20].copy_from_slice(&62u16.to_le_bytes()); // EM_X86_64
    buf
}

fn valid_macho_arm64() -> Vec<u8> {
    let mut buf = vec![0u8; 128];
    buf[0..4].copy_from_slice(&0xfeed_facfu32.to_le_bytes());
    buf[4..8].copy_from_slice(&0x0100_000cu32.to_le_bytes());
    buf[12..16].copy_from_slice(&2u32.to_le_bytes());
    buf
}

fn parse_field(stdout: &str, key: &str) -> String {
    stdout
        .lines()
        .find_map(|line| line.strip_prefix(key).map(|rest| rest.trim().to_owned()))
        .unwrap_or_else(|| panic!("missing field {key:?} in:\n{stdout}"))
}

#[test]
fn keygen_sign_verify_rotation_and_security_guards() {
    let dir = TempDir::new().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let keydir = root.join("keys");
    fs::create_dir(&keydir).unwrap();
    fs::set_permissions(&keydir, fs::Permissions::from_mode(0o755)).unwrap();

    // Permissive parent directory is refused.
    let seed_a = keydir.join("a.seed");
    let bad_dir = penatia()
        .args(["agent-release", "keygen", "--out"])
        .arg(&seed_a)
        .output()
        .unwrap();
    assert!(!bad_dir.status.success(), "must refuse 0755 key dir");
    assert!(!seed_a.exists());

    // 0700 parent directory succeeds and writes 0600 seed without printing it.
    fs::set_permissions(&keydir, fs::Permissions::from_mode(0o700)).unwrap();
    let gen_a = penatia()
        .args(["agent-release", "keygen", "--out"])
        .arg(&seed_a)
        .output()
        .unwrap();
    assert!(
        gen_a.status.success(),
        "keygen failed: {}",
        String::from_utf8_lossy(&gen_a.stderr)
    );
    let mode = fs::metadata(&seed_a).unwrap().permissions().mode() & 0o7777;
    assert_eq!(mode, 0o600);
    let raw_seed_a = fs::read_to_string(&seed_a).unwrap();
    let seed_a_hex = raw_seed_a.trim_end();
    assert_eq!(seed_a_hex.len(), 64);

    let stdout_a = String::from_utf8(gen_a.stdout).unwrap();
    let stderr_a = String::from_utf8(gen_a.stderr).unwrap();
    assert!(!stdout_a.contains(seed_a_hex));
    assert!(!stderr_a.contains(seed_a_hex));
    let pub_a = parse_field(&stdout_a, "public_key");
    let key_id_a = parse_field(&stdout_a, "key_id");
    assert_eq!(pub_a.len(), 64);
    assert_eq!(key_id_a.len(), 16);

    // Refuses overwrite of existing seed.
    let overwrite = penatia()
        .args(["agent-release", "keygen", "--out"])
        .arg(&seed_a)
        .output()
        .unwrap();
    assert!(!overwrite.status.success());

    // Generate second key for rotation tests.
    let seed_b = keydir.join("b.seed");
    let gen_b = penatia()
        .args(["agent-release", "keygen", "--out"])
        .arg(&seed_b)
        .output()
        .unwrap();
    assert!(gen_b.status.success());
    let pub_b = parse_field(&String::from_utf8(gen_b.stdout).unwrap(), "public_key");

    // Sign valid x86_64 ELF binary.
    let work = root.join("work");
    fs::create_dir(&work).unwrap();
    let bin = work.join("penatia-agent-0.2.1-linux-x86_64");
    fs::write(&bin, valid_elf_x86_64()).unwrap();

    // Refuse wrong CPU target (signing x86_64 ELF as aarch64).
    let wrong_cpu = penatia()
        .args([
            "agent-release",
            "sign",
            "--key",
            seed_a.to_str().unwrap(),
            "--version",
            "0.2.1",
            "--os",
            "linux",
            "--arch",
            "aarch64",
        ])
        .arg(&bin)
        .output()
        .unwrap();
    assert!(!wrong_cpu.status.success());
    let sidecar = work.join("penatia-agent-0.2.1-linux-x86_64.release");
    assert!(!sidecar.exists());

    // Refuse permissive seed file mode (0644) and owner-executable mode (0700).
    for mode in [0o644u32, 0o700u32] {
        fs::set_permissions(&seed_a, fs::Permissions::from_mode(mode)).unwrap();
        let bad_mode = penatia()
            .args([
                "agent-release",
                "sign",
                "--key",
                seed_a.to_str().unwrap(),
                "--version",
                "0.2.1",
                "--os",
                "linux",
                "--arch",
                "x86_64",
            ])
            .arg(&bin)
            .output()
            .unwrap();
        assert!(
            !bad_mode.status.success(),
            "must refuse seed mode {mode:04o}"
        );
    }
    fs::set_permissions(&seed_a, fs::Permissions::from_mode(0o600)).unwrap();

    // Refuse symlink seed path.
    let sym_seed = keydir.join("sym.seed");
    symlink(&seed_a, &sym_seed).unwrap();
    let bad_sym = penatia()
        .args([
            "agent-release",
            "sign",
            "--key",
            sym_seed.to_str().unwrap(),
            "--version",
            "0.2.1",
            "--os",
            "linux",
            "--arch",
            "x86_64",
        ])
        .arg(&bin)
        .output()
        .unwrap();
    assert!(!bad_sym.status.success());

    // Sign properly.
    let signed = penatia()
        .args([
            "agent-release",
            "sign",
            "--key",
            seed_a.to_str().unwrap(),
            "--version",
            "0.2.1",
            "--os",
            "linux",
            "--arch",
            "x86_64",
        ])
        .arg(&bin)
        .output()
        .unwrap();
    assert!(
        signed.status.success(),
        "sign failed: {}",
        String::from_utf8_lossy(&signed.stderr)
    );
    let sign_out = String::from_utf8(signed.stdout).unwrap();
    assert!(!sign_out.contains(seed_a_hex));
    assert_eq!(parse_field(&sign_out, "key_id"), key_id_a);
    assert!(sidecar.is_file());

    // Refuses overwriting existing sidecar.
    let resign = penatia()
        .args([
            "agent-release",
            "sign",
            "--key",
            seed_a.to_str().unwrap(),
            "--version",
            "0.2.1",
            "--os",
            "linux",
            "--arch",
            "x86_64",
        ])
        .arg(&bin)
        .output()
        .unwrap();
    assert!(!resign.status.success());

    // Verify with key A succeeds, with key B fails, with A+B (rotation) succeeds.
    let ok_a = penatia()
        .args(["agent-release", "verify", "--key", &pub_a])
        .arg(&bin)
        .arg(&sidecar)
        .output()
        .unwrap();
    assert!(ok_a.status.success());

    let fail_b = penatia()
        .args(["agent-release", "verify", "--key", &pub_b])
        .arg(&bin)
        .arg(&sidecar)
        .output()
        .unwrap();
    assert!(!fail_b.status.success());

    let ok_ab = penatia()
        .args(["agent-release", "verify", "--key", &pub_b, "--key", &pub_a])
        .arg(&bin)
        .arg(&sidecar)
        .output()
        .unwrap();
    assert!(ok_ab.status.success());

    // Tampered binary fails verification.
    let mut tampered = valid_elf_x86_64();
    tampered[80] ^= 0xff;
    let bad_bin = work.join("tampered");
    fs::write(&bad_bin, &tampered).unwrap();
    let fail_tampered = penatia()
        .args(["agent-release", "verify", "--key", &pub_a])
        .arg(&bad_bin)
        .arg(&sidecar)
        .output()
        .unwrap();
    assert!(!fail_tampered.status.success());

    // Mach-O arm64 sign + verify with key B.
    let mac_bin = work.join("penatia-agent-0.2.1-macos-aarch64");
    fs::write(&mac_bin, valid_macho_arm64()).unwrap();
    let mac_sign = penatia()
        .args([
            "agent-release",
            "sign",
            "--key",
            seed_b.to_str().unwrap(),
            "--version",
            "0.2.1",
            "--os",
            "macos",
            "--arch",
            "aarch64",
        ])
        .arg(&mac_bin)
        .output()
        .unwrap();
    assert!(mac_sign.status.success());
    let mac_sidecar = work.join("penatia-agent-0.2.1-macos-aarch64.release");
    let mac_ok = penatia()
        .args(["agent-release", "verify", "--key", &pub_a, "--key", &pub_b])
        .arg(&mac_bin)
        .arg(&mac_sidecar)
        .output()
        .unwrap();
    assert!(mac_ok.status.success());
}
