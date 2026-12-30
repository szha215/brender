use serde_json::{Value, json};
use std::{os::unix::fs::PermissionsExt, process::Command};
type Test = Result<(), Box<dyn std::error::Error>>;

#[test]
fn host_pause_and_resume_are_offline_and_pool_scoped() -> Test {
    let dir = tempfile::tempdir()?;
    let flag = dir.path().join("paused-mac-1.flag");
    for (action, mode, paused) in [("pause", "--json", true), ("resume", "--compact", false)] {
        let output = Command::new(env!("CARGO_BIN_EXE_brender"))
            .env_clear()
            .env("BRENDER_API_URL", "invalid")
            .args(["host", action, "--pool", "mac-1", mode, "--state-dir"])
            .arg(dir.path())
            .output()?;
        assert_eq!(
            output.status.code(),
            Some(0),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&output.stdout)?,
            json!({"pool":"mac-1","paused":paused})
        );
        assert_eq!(flag.try_exists()?, paused);
        if paused {
            assert_eq!(flag.metadata()?.permissions().mode() & 0o777, 0o600);
        } else {
            assert_eq!(String::from_utf8(output.stdout)?.lines().count(), 1);
        }
    }
    Ok(())
}

#[test]
fn local_help_lists_the_supported_modes() -> Test {
    for (command, expected) in [
        ("host", vec!["run", "pause", "resume"]),
        ("worker", vec!["run", "metal"]),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_brender"))
            .args([command, "--help"])
            .output()?;
        assert_eq!(output.status.code(), Some(0));
        let text = String::from_utf8(output.stdout)?;
        for name in expected {
            assert!(
                text.lines()
                    .any(|line| line.split_whitespace().next() == Some(name))
            );
        }
    }
    Ok(())
}

#[test]
fn missing_worker_environment_is_usage_and_never_echoes_tokens() -> Test {
    for mode in ["run", "metal"] {
        let output = Command::new(env!("CARGO_BIN_EXE_brender"))
            .env_clear()
            .args(["worker", mode])
            .env("BRENDER_START_TOKEN", "sensitive-value")
            .output()?;
        assert_eq!(output.status.code(), Some(3));
        assert_eq!(output.stdout.len(), 0);
        let message = String::from_utf8(output.stderr)?;
        assert!(message.contains("invalid worker configuration"));
        assert!(!message.contains("sensitive-value"));
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
#[test]
fn metal_fails_closed_before_blender_discovery_on_other_platforms() -> Test {
    let output = Command::new(env!("CARGO_BIN_EXE_brender"))
        .env_clear()
        .args(["worker", "metal"])
        .env("BRENDER_START_TOKEN", "sensitive-value")
        .env("BRENDER_WORKER_ID", "wrk-aaaaaaaaaaaaaaaaaaaa")
        .env("BRENDER_API_URL", "http://localhost")
        .output()?;
    assert_eq!(output.status.code(), Some(3));
    let message = String::from_utf8(output.stderr)?;
    assert!(message.contains("Apple Silicon macOS"));
    assert!(!message.contains("sensitive-value"));
    Ok(())
}

fn host(dir: &std::path::Path) -> Result<String, Box<dyn std::error::Error>> {
    let output = Command::new(env!("CARGO_BIN_EXE_brender"))
        .env_clear()
        .args(["host", "run", "--pool", "mac", "--state-dir"])
        .arg(dir)
        .env("BRENDER_API_URL", "http://localhost")
        .env(
            "BRENDER_API_KEY",
            format!("host_aaaaaaaaaaaa_{}", "b".repeat(64)),
        )
        .output()?;
    assert_eq!(
        output.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout.len(), 0);
    Ok(String::from_utf8(output.stderr)?)
}

#[test]
fn host_refuses_denied_paths_contended_locks_and_unsupported_platforms() -> Test {
    let dir = tempfile::tempdir()?;
    assert!(host(&std::path::Path::new("/Users").join("worker"))?.contains("outside /Users"));
    let lock = brender_host::state::helper_lock(dir.path(), &"mac".parse()?)?;
    let message = host(dir.path())?;
    assert!(message.contains("another host"), "{message}");
    drop(lock);
    #[cfg(not(target_os = "macos"))]
    assert!(host(dir.path())?.contains("Apple Silicon macOS"));
    Ok(())
}
