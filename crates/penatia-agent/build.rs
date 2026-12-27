//! Validate package version and embed a 12-hex build id (`PENATIA_AGENT_BUILD`).
//! Under the non-default `test-fixtures` feature only, allow compile-time
//! fixture identity/timing hooks for end-to-end tests.

fn valid_version(s: &str) -> bool {
    let mut parts = s.split('.');
    let (Some(a), Some(b), Some(c), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    [a, b, c].into_iter().all(|part| {
        !part.is_empty()
            && part.bytes().all(|ch| ch.is_ascii_digit())
            && (part.len() == 1 || !part.starts_with('0'))
            && part.parse::<u32>().is_ok()
    })
}

fn valid_hex(s: &str, len: usize) -> bool {
    s.len() == len
        && s.bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

fn main() {
    println!("cargo::rustc-check-cfg=cfg(penatia_require_trusted_keys)");
    println!("cargo:rerun-if-env-changed=PENATIA_AGENT_BUILD");
    println!("cargo:rerun-if-env-changed=PENATIA_REQUIRE_TRUSTED_KEYS");
    println!("cargo:rerun-if-env-changed=PENATIA_AGENT_RELEASE_KEYS");

    let require_trusted = matches!(
        std::env::var("PENATIA_REQUIRE_TRUSTED_KEYS").as_deref(),
        Ok("1")
    );

    let pkg_version = std::env::var("CARGO_PKG_VERSION").expect("CARGO_PKG_VERSION");
    assert!(
        valid_version(&pkg_version),
        "CARGO_PKG_VERSION `{pkg_version}` must be canonical MAJOR.MINOR.PATCH"
    );

    let build_id = match std::env::var("PENATIA_AGENT_BUILD") {
        Ok(val) if !val.is_empty() => {
            assert!(
                valid_hex(&val, 12),
                "PENATIA_AGENT_BUILD must be 12 lowercase hex characters, got `{val}`"
            );
            val
        }
        _ => "unknown".to_owned(),
    };
    if require_trusted {
        assert!(
            build_id != "unknown",
            "PENATIA_REQUIRE_TRUSTED_KEYS=1 requires a 12-hex PENATIA_AGENT_BUILD commit id"
        );
        assert!(
            std::env::var("PENATIA_AGENT_RELEASE_KEYS")
                .map(|v| v.is_empty())
                .unwrap_or(true),
            "PENATIA_REQUIRE_TRUSTED_KEYS=1 forbids PENATIA_AGENT_RELEASE_KEYS overrides"
        );
        #[cfg(feature = "test-fixtures")]
        panic!("PENATIA_REQUIRE_TRUSTED_KEYS=1 forbids the test-fixtures feature");
        #[cfg(not(feature = "test-fixtures"))]
        println!("cargo:rustc-cfg=penatia_require_trusted_keys");
    }
    println!("cargo:rustc-env=PENATIA_AGENT_BUILD_ID={build_id}");

    #[cfg(feature = "test-fixtures")]
    {
        for var in [
            "PENATIA_FIXTURE_VERSION",
            "PENATIA_FIXTURE_TRUSTED_KEYS",
            "PENATIA_FIXTURE_CRASH_PROBATION",
            "PENATIA_FIXTURE_POLL_SECS",
            "PENATIA_FIXTURE_PROBATION_SECS",
        ] {
            println!("cargo:rerun-if-env-changed={var}");
        }
        if let Ok(v) = std::env::var("PENATIA_FIXTURE_VERSION")
            && !v.is_empty()
        {
            assert!(
                valid_version(&v),
                "PENATIA_FIXTURE_VERSION must be canonical MAJOR.MINOR.PATCH"
            );
            println!("cargo:rustc-env=PENATIA_AGENT_VERSION={v}");
        } else {
            println!("cargo:rustc-env=PENATIA_AGENT_VERSION={pkg_version}");
        }
        if let Ok(keys) = std::env::var("PENATIA_FIXTURE_TRUSTED_KEYS")
            && !keys.is_empty()
        {
            for k in keys.split(',') {
                assert!(valid_hex(k, 64), "PENATIA_FIXTURE_TRUSTED_KEYS invalid hex");
            }
            println!("cargo:rustc-env=PENATIA_FIXTURE_KEYS_EMBED={keys}");
        } else {
            println!("cargo:rustc-env=PENATIA_FIXTURE_KEYS_EMBED=");
        }
        let crash = matches!(
            std::env::var("PENATIA_FIXTURE_CRASH_PROBATION").as_deref(),
            Ok("1")
        );
        println!(
            "cargo:rustc-env=PENATIA_FIXTURE_CRASH={}",
            if crash { "1" } else { "0" }
        );
        let poll = std::env::var("PENATIA_FIXTURE_POLL_SECS")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "300".to_owned());
        assert!(poll.parse::<u64>().is_ok(), "invalid poll secs");
        println!("cargo:rustc-env=PENATIA_FIXTURE_POLL={poll}");
        let probation = std::env::var("PENATIA_FIXTURE_PROBATION_SECS")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "600".to_owned());
        assert!(probation.parse::<u64>().is_ok(), "invalid probation secs");
        println!("cargo:rustc-env=PENATIA_FIXTURE_PROBATION={probation}");
    }

    #[cfg(not(feature = "test-fixtures"))]
    {
        println!("cargo:rustc-env=PENATIA_AGENT_VERSION={pkg_version}");
    }
}
