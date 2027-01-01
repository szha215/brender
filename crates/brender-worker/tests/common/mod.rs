use std::{path::Path, process::Command, sync::Arc, time::Duration};

use brender_worker::blender_process::RunnerConfig;

pub type Test<T = ()> = Result<T, Box<dyn std::error::Error>>;

pub fn fake(mode: &'static str, probe: &Path) -> RunnerConfig {
    let probe = probe.to_owned();
    RunnerConfig {
        start_timeout: Duration::from_secs(5),
        wrap_command: Some(Arc::new(move |original, home, _| {
            if mode == "environment" {
                assert!(
                    original
                        .get_envs()
                        .any(|(key, value)| key == "HOME" && value == Some(home.as_os_str()))
                );
                assert!(original.get_envs().any(|(key, value)| {
                    key == "OPTIX_CACHE_PATH" && value == Some(home.as_os_str())
                }));
                let path = std::env::var_os("LD_LIBRARY_PATH");
                assert_eq!(
                    original
                        .get_envs()
                        .find(|(k, _)| *k == "LD_LIBRARY_PATH")
                        .and_then(|(_, value)| value),
                    path.as_deref()
                );
            }
            let mut command = Command::new("python3");
            command
                .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/runner.py"))
                .arg(mode)
                .arg(&probe)
                .args(original.get_args());
            if rustix::process::geteuid().is_root() {
                command.env("CHECK_EMPTY_GROUPS", "1");
            }
            command.env("WRAPPER_SENTINEL", "present");
            Ok(command)
        })),
        ..RunnerConfig::default()
    }
}
