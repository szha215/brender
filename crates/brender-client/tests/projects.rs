use std::{
    error::Error,
    fs,
    path::{Path, PathBuf},
};

use brender_client::{BrenderApi, ClientConfig, ClientError, ConfigProblem, DoctorMode};
use tempfile::TempDir;

type Test<T = ()> = Result<T, Box<dyn Error>>;

fn key(tag: char) -> String {
    format!("render_aaaaaaaaaaaa_{}", tag.to_string().repeat(64))
}

fn write_private(path: &Path, content: &str) -> Test {
    fs::write(path, content)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

struct Fixture {
    root: TempDir,
    cfg_file: PathBuf,
    home: PathBuf,
}

impl Fixture {
    fn new() -> Test<Self> {
        let root = tempfile::tempdir()?;
        let cfg_dir = root.path().join("cfg");
        let home = root.path().join("home_root");
        fs::create_dir_all(&cfg_dir)?;
        fs::create_dir_all(&home)?;
        write_private(&cfg_dir.join("global.key"), &key('1'))?;
        write_private(&cfg_dir.join("studio_a.key"), &key('2'))?;
        write_private(&cfg_dir.join("nested.key"), &key('3'))?;
        Ok(Self {
            cfg_file: cfg_dir.join("brender.toml"),
            root,
            home,
        })
    }

    fn write_toml(&self, body: &str) -> Test {
        write_private(&self.cfg_file, body)
    }

    fn load_in(
        &self,
        cwd: Option<&Path>,
        extra: &[(&str, &str)],
    ) -> Result<ClientConfig, ClientError> {
        ClientConfig::from_environment_in(
            |name| {
                if let Some((_, val)) = extra.iter().find(|(k, _)| *k == name) {
                    return Some((*val).to_owned());
                }
                match name {
                    "BRENDER_CONFIG" => Some(self.cfg_file.display().to_string()),
                    "HOME" => Some(self.home.display().to_string()),
                    _ => None,
                }
            },
            cwd,
        )
    }

    fn load_unscoped(&self) -> Result<ClientConfig, ClientError> {
        ClientConfig::from_environment(|name| match name {
            "BRENDER_CONFIG" => Some(self.cfg_file.display().to_string()),
            "HOME" => Some(self.home.display().to_string()),
            _ => None,
        })
    }
}

#[test]
fn longest_prefix_wins_in_either_order_and_siblings_fall_back_to_global() -> Test {
    let f = Fixture::new()?;
    let outer = f.home.join("work/studio-a");
    let inner = outer.join("shot-b");
    let sibling = f.home.join("work/studio-a2");
    for d in [&outer, &inner, &sibling] {
        fs::create_dir_all(d)?;
    }
    let rule_a = "[[projects]]\ndir = '~/work/studio-a'\napi_key_file = 'studio_a.key'\ndefault_target = 'local'\n";
    let rule_b = "[[projects]]\ndir = '~/work/studio-a/shot-b'\napi_key_file = 'nested.key'\ndefault_target = 'final'\n";
    for (first, second, inner_idx, outer_idx) in [(rule_a, rule_b, 2, 1), (rule_b, rule_a, 1, 2)] {
        f.write_toml(&format!(
            "api_url = 'https://global.example'\napi_key_file = 'global.key'\ndefault_target = 'draw'\n{first}{second}"
        ))?;
        let exact = f.load_in(Some(&outer), &[])?;
        assert_eq!(exact.matched_project_rule, Some(outer_idx));
        assert_eq!(exact.default_target.as_deref(), Some("local"));
        let deep = f.load_in(Some(&inner), &[])?;
        assert_eq!(deep.matched_project_rule, Some(inner_idx));
        assert_eq!(deep.default_target.as_deref(), Some("final"));
        let sib = f.load_in(Some(&sibling), &[])?;
        assert_eq!(sib.matched_project_rule, None);
        assert_eq!(sib.default_target.as_deref(), Some("draw"));
        let unscoped = f.load_unscoped()?;
        assert_eq!(unscoped.matched_project_rule, None);
        assert_eq!(unscoped.default_target.as_deref(), Some("draw"));
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn symlink_parent_nonexistent_leaf_normalizes_and_detects_duplicates_before_creation() -> Test {
    use std::os::unix::fs::symlink;
    let f = Fixture::new()?;
    let real_parent = f.root.path().join("real_parent");
    let link_parent = f.root.path().join("link_parent");
    fs::create_dir_all(&real_parent)?;
    symlink(&real_parent, &link_parent)?;
    let leaf_via_link = link_parent.join("future_ws");
    let real_leaf = real_parent.join("future_ws");
    let single_rule = format!(
        "api_url = 'https://global.example'\napi_key_file = 'global.key'\n\
        [[projects]]\ndir = '{}'\napi_key_file = 'studio_a.key'\ndefault_target = 'mac-1'\n",
        leaf_via_link.display()
    );
    f.write_toml(&single_rule)?;
    let before = f.load_in(Some(&real_parent), &[])?;
    assert_eq!(before.matched_project_rule, None);

    f.write_toml(&format!(
        "{single_rule}[[projects]]\ndir = '{}'\napi_key_file = 'nested.key'\n",
        real_leaf.display()
    ))?;
    assert!(matches!(
        f.load_in(Some(&real_parent), &[]),
        Err(ClientError::InvalidConfig(ConfigProblem::DuplicateProject))
    ));

    f.write_toml(&single_rule)?;
    fs::create_dir_all(&real_leaf)?;
    let matched = f.load_in(Some(&real_leaf), &[])?;
    assert_eq!(matched.matched_project_rule, Some(1));
    assert_eq!(matched.default_target.as_deref(), Some("mac-1"));
    Ok(())
}

#[cfg(unix)]
#[test]
fn invalid_project_roots_are_rejected() -> Test {
    use std::os::unix::fs::symlink;
    let f = Fixture::new()?;
    let real_parent = f.root.path().join("real_parent");
    let real_leaf = real_parent.join("ws");
    fs::create_dir_all(&real_leaf)?;
    let link_leaf = f.root.path().join("link_leaf");
    symlink(&real_leaf, &link_leaf)?;
    let reg_file = f.root.path().join("plain.txt");
    fs::write(&reg_file, b"x")?;
    for bad in [
        link_leaf.display().to_string(),
        reg_file.display().to_string(),
        "relative/path".into(),
        "~otheruser/work".into(),
        format!("{}/../escape", real_parent.display()),
        String::new(),
        "/bad\npath".into(),
    ] {
        f.write_toml(&format!(
            "api_url = 'https://global.example'\napi_key_file = 'global.key'\n\
            [[projects]]\ndir = {bad:?}\napi_key_file = 'studio_a.key'\n"
        ))?;
        let err = f
            .load_in(Some(&real_leaf), &[])
            .err()
            .ok_or("expected err")?;
        assert!(
            matches!(
                err,
                ClientError::InvalidConfig(ConfigProblem::InvalidProject)
            ),
            "bad={bad:?} err={err:?}"
        );
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn duplicate_roots_writable_config_missing_cwd_and_inline_key_fail_closed() -> Test {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let f = Fixture::new()?;
    let real_dir = f.root.path().join("ws");
    let link_parent = f.root.path().join("alias_parent");
    fs::create_dir_all(real_dir.join("sub"))?;
    symlink(&real_dir, &link_parent)?;
    f.write_toml(&format!(
        "api_url = 'https://global.example'\napi_key_file = 'global.key'\n\
        [[projects]]\ndir = '{}'\napi_key_file = 'studio_a.key'\n\
        [[projects]]\ndir = '{}'\napi_key_file = 'nested.key'\n",
        real_dir.join("sub").display(),
        link_parent.join("sub").display()
    ))?;
    assert!(matches!(
        f.load_in(Some(&real_dir), &[]),
        Err(ClientError::InvalidConfig(ConfigProblem::DuplicateProject))
    ));

    f.write_toml(&format!(
        "api_url = 'https://global.example'\napi_key_file = 'global.key'\n\
        [[projects]]\ndir = '{}'\napi_key = '{}'\n",
        real_dir.display(),
        key('9')
    ))?;
    assert!(matches!(
        f.load_in(Some(&real_dir), &[]),
        Err(ClientError::InvalidConfig(ConfigProblem::InvalidToml))
    ));

    f.write_toml(&format!(
        "api_url = 'https://global.example'\napi_key_file = 'global.key'\n\
        [[projects]]\ndir = '{}'\napi_key_file = 'studio_a.key'\n",
        real_dir.display()
    ))?;
    assert!(matches!(
        f.load_in(None, &[]),
        Err(ClientError::InvalidConfig(ConfigProblem::InvalidProject))
    ));
    assert!(matches!(
        f.load_in(Some(&f.root.path().join("gone")), &[]),
        Err(ClientError::InvalidConfig(ConfigProblem::InvalidProject))
    ));
    for mode in [0o664, 0o622] {
        fs::set_permissions(&f.cfg_file, fs::Permissions::from_mode(mode))?;
        assert!(matches!(
            f.load_in(Some(&real_dir), &[]),
            Err(ClientError::InvalidConfig(
                ConfigProblem::InsecurePermissions
            ))
        ));
    }
    Ok(())
}

#[test]
fn key_resolution_ignores_unselected_broken_keys_and_never_falls_back_on_matched_failure() -> Test {
    let f = Fixture::new()?;
    let ws_ok = f.root.path().join("ws_ok");
    let ws_bad = f.root.path().join("ws_bad");
    fs::create_dir_all(&ws_ok)?;
    fs::create_dir_all(&ws_bad)?;
    write_private(&ws_ok.join("studio_a.key"), &key('9'))?;
    f.write_toml(&format!(
        "api_url = 'https://global.example'\napi_key_file = 'global.key'\n\
        [[projects]]\ndir = '{}'\napi_key_file = 'studio_a.key'\n\
        [[projects]]\ndir = '{}'\napi_key_file = 'missing.key'\n",
        ws_ok.display(),
        ws_bad.display()
    ))?;
    let ok = f.load_in(Some(&ws_ok), &[])?;
    assert_eq!(ok.matched_project_rule, Some(1));
    assert!(matches!(
        f.load_in(Some(&ws_bad), &[]),
        Err(ClientError::InvalidConfig(ConfigProblem::ReadKey))
    ));
    Ok(())
}

#[test]
fn origin_rules_control_preset_inheritance_and_reset() -> Test {
    let f = Fixture::new()?;
    let same_ws = f.root.path().join("same");
    let replace_ws = f.root.path().join("replace");
    let other_ws = f.root.path().join("other");
    let other_no_def = f.root.path().join("other_no_def");
    for d in [&same_ws, &replace_ws, &other_ws, &other_no_def] {
        fs::create_dir_all(d)?;
    }
    f.write_toml(&format!(
        "api_url = 'https://global.example'\napi_key_file = 'global.key'\ndefault_target = 'draw'\n\
        [targets]\ndraw = ['mac-1', 'gcp/l4']\nfinal = 'pro6000'\n\
        [[projects]]\ndir = '{}'\napi_url = 'https://global.example:443/'\napi_key_file = 'studio_a.key'\n\
        [[projects]]\ndir = '{}'\napi_key_file = 'studio_a.key'\ntargets = {{ local = 'mac-1' }}\n\
        [[projects]]\ndir = '{}'\napi_url = 'https://other.example'\napi_key_file = 'nested.key'\ndefault_target = 'auto'\n\
        [[projects]]\ndir = '{}'\napi_url = 'https://other.example'\napi_key_file = 'nested.key'\n",
        same_ws.display(),
        replace_ws.display(),
        other_ws.display(),
        other_no_def.display()
    ))?;

    let same = f.load_in(Some(&same_ws), &[])?;
    assert_eq!(same.default_target.as_deref(), Some("draw"));
    assert!(same.targets.contains_key("draw") && same.targets.contains_key("final"));

    let replaced = f.load_in(Some(&replace_ws), &[])?;
    assert_eq!(replaced.default_target.as_deref(), Some("draw"));
    assert_eq!(replaced.targets.len(), 1);
    assert!(replaced.targets.contains_key("local"));

    let other = f.load_in(Some(&other_ws), &[])?;
    assert_eq!(other.default_target.as_deref(), Some("auto"));
    assert!(other.targets.is_empty());

    assert!(matches!(
        f.load_in(Some(&other_no_def), &[]),
        Err(ClientError::InvalidConfig(ConfigProblem::InvalidProject))
    ));
    Ok(())
}

#[test]
fn env_overrides_enforce_origin_binding_and_clear_presets_on_explicit_pair() -> Test {
    let f = Fixture::new()?;
    let same_ws = f.root.path().join("same");
    let other_ws = f.root.path().join("other");
    fs::create_dir_all(&same_ws)?;
    fs::create_dir_all(&other_ws)?;
    f.write_toml(&format!(
        "api_url = 'https://global.example'\napi_key_file = 'global.key'\ndefault_target = 'draw'\n\
        [targets]\ndraw = ['mac-1']\n\
        [[projects]]\ndir = '{}'\napi_key_file = 'studio_a.key'\ntargets = {{ local = 'mac-1' }}\n\
        [[projects]]\ndir = '{}'\napi_url = 'https://other.example'\napi_key_file = 'nested.key'\ndefault_target = 'auto'\n",
        same_ws.display(),
        other_ws.display()
    ))?;

    assert!(matches!(
        f.load_in(
            Some(&same_ws),
            &[("BRENDER_API_URL", "https://evil.example")]
        ),
        Err(ClientError::InvalidConfig(ConfigProblem::OriginMismatch))
    ));
    let same_origin_override = f.load_in(
        Some(&same_ws),
        &[("BRENDER_API_URL", "https://global.example:443")],
    )?;
    assert_eq!(
        same_origin_override.env_override_note.as_deref(),
        Some("api_url overridden")
    );
    assert!(matches!(
        f.load_in(Some(&other_ws), &[("BRENDER_API_KEY", &key('8'))]),
        Err(ClientError::InvalidConfig(ConfigProblem::OriginMismatch))
    ));

    let pair = f.load_in(
        Some(&same_ws),
        &[
            ("BRENDER_API_URL", "https://third.example"),
            ("BRENDER_API_KEY", &key('8')),
        ],
    )?;
    assert!(pair.default_target.is_none());
    assert!(pair.targets.is_empty());
    assert_eq!(
        pair.env_override_note.as_deref(),
        Some("api_url and api_key overridden")
    );
    Ok(())
}

#[tokio::test]
async fn doctor_config_hint_reports_project_rule_without_exposing_paths_or_secrets() -> Test {
    let f = Fixture::new()?;
    let ws = f.root.path().join("studio_secret_dir");
    fs::create_dir_all(&ws)?;
    f.write_toml(&format!(
        "api_url = 'http://127.0.0.1:9'\napi_key_file = 'global.key'\n\
        [[projects]]\ndir = '{}'\napi_key_file = 'studio_a.key'\n",
        ws.display()
    ))?;
    let cfg = f.load_in(Some(&ws), &[("BRENDER_API_KEY", &key('7'))])?;
    let report = BrenderApi::new(cfg)?.doctor(DoctorMode::Offline).await;
    let first = report.checks.first().ok_or("missing config check")?;
    assert_eq!(
        first.hint.as_deref(),
        Some("project rule #1 (api_key overridden by env)")
    );
    let dumped = format!("{report:?}{}", serde_json::to_string(&report)?);
    assert!(!dumped.contains("studio_secret_dir"));
    assert!(!dumped.contains("studio_a.key"));
    assert!(!dumped.contains(&key('7')));
    Ok(())
}
