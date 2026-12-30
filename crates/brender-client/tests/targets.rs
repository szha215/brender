use std::{error::Error, fs};

use brender_client::{
    ClientConfig, ClientError, ConfigProblem, Placement, PlacementDefault, SkipReason, SkippedEntry,
};
use brender_protocol::client::{PoolStatus, PoolsAnswer, Provider};
use serde_json::{Value, json};

fn pool(id: &str, provider: &str, region: &str, gpu: &str) -> Value {
    json!({
        "pool":id,"provider":provider,"region":region,"gpu":gpu,"backend":"test",
        "cpu":8,"memory_gib":16,"enabled":true,"image_ready":true,
        "price_nano_usd_per_second":0,"max_workers":1,"status":"ready"
    })
}

#[test]
fn presets_keep_priority_and_ambiguous_devices_never_pick_the_first_pool()
-> Result<(), Box<dyn Error>> {
    let config_file = tempfile::NamedTempFile::new()?;
    let path = config_file.path();
    fs::write(
        path,
        format!(
            r"
api_url = 'https://example.com'
api_key = 'brender_aaaaaaaaaaaa_{}'
default_pool = 'draw'
[targets]
draw = ['mac-1', 'gcp/l4']
final = 'gcp/pro6000'
",
            "2".repeat(64)
        ),
    )?;
    let config = ClientConfig::from_environment(|name| {
        (name == "BRENDER_CONFIG").then(|| path.display().to_string())
    })?;
    let pools: PoolsAnswer = serde_json::from_value(json!({"paused":false,"pools":[
        pool("mac-1","local","local","metal"),
        pool("aws-l4","aws","us-west-2","nvidia-l4"),
        pool("l4-east","gcp","us-east4","nvidia-l4"),
        pool("pro-west","gcp","us-west1","nvidia-rtx-pro-6000")
    ]}))?;
    let resolve = |s| config.resolve_target(s, &pools);
    let mac = Placement::Pool("mac-1".parse()?);
    let east = Placement::Pool("l4-east".parse()?);
    let pro = Placement::Pool("pro-west".parse()?);
    assert_eq!(resolve(None)?.placement, mac);
    assert_eq!(resolve(Some("draw"))?, resolve(None)?);
    assert_eq!(resolve(Some("auto"))?.placement, Placement::Auto);
    assert_eq!(resolve(Some("final"))?.placement, pro);
    assert_eq!(resolve(Some("mac-1"))?.placement, mac);
    assert_eq!(resolve(Some("local"))?.placement, mac);
    assert_eq!(resolve(Some("gcp/us-east4/l4"))?.placement, east);
    assert_eq!(resolve(Some("pro6000"))?.placement, pro);
    for (name, ids) in [
        ("l4", ["aws-l4", "l4-east"]),
        ("gcp", ["l4-east", "pro-west"]),
    ] {
        assert!(
            matches!(resolve(Some(name)), Err(ClientError::AmbiguousTarget { selector, candidates })
            if selector == name && candidates.iter().map(AsRef::as_ref).eq(ids))
        );
    }
    assert!(
        matches!(resolve(Some("gcp/moon/l4")), Err(ClientError::UnknownTarget { selector: s, .. }) if s == "gcp/moon/l4")
    );
    Ok(())
}

fn config() -> Result<ClientConfig, ClientError> {
    ClientConfig::new(
        "https://example.com",
        &format!("brender_aaaaaaaaaaaa_{}", "2".repeat(64)),
    )
}

#[test]
fn provider_requires_one_canonical_gpu_even_within_a_single_region() -> Result<(), Box<dyn Error>> {
    let config = config()?;
    let mut pools: PoolsAnswer = serde_json::from_value(json!({"paused":false, "pools":[
        pool("east-a","gcp","us-east4","l4"),
        pool("east-b","gcp","us-east4","nvidia-l4"),
        pool("east-c","gcp","us-east4","pro6000")
    ]}))?;
    assert!(matches!(config.resolve_target(Some("gcp"), &pools),
        Err(ClientError::AmbiguousTarget { selector, candidates }) if selector == "gcp"
            && candidates.iter().map(AsRef::as_ref).eq(["east-a","east-b","east-c"])));
    pools.pools.pop();
    assert_eq!(
        Some(config.resolve_target(Some("gcp"), &pools)?.placement),
        Placement::filter(Some(Provider::Gcp), None, Some("l4".parse()?))
    );
    Ok(())
}

#[test]
fn disabled_pools_only_match_an_explicit_id() -> Result<(), Box<dyn Error>> {
    let config = config()?;
    let mut pools: PoolsAnswer = serde_json::from_value(json!({"paused":false,"pools":[
        pool("off","gcp","us-east4","l4"),
        pool("active","aws","us-east-1","l4"),
        pool("disabled","gcp","us-west1","l4")
    ]}))?;
    pools.pools.first_mut().ok_or("missing first pool")?.enabled = false;
    pools.pools.last_mut().ok_or("missing last pool")?.status = PoolStatus::Disabled;
    assert_eq!(
        config.resolve_target(Some("l4"), &pools)?.placement,
        Placement::Pool("active".parse()?)
    );
    assert!(
        matches!(config.resolve_target(Some("gcp/l4"), &pools), Err(ClientError::UnknownTarget { selector: name, .. }) if name == "gcp/l4")
    );
    for id in ["off", "disabled"] {
        assert_eq!(
            config.resolve_target(Some(id), &pools)?.placement,
            Placement::Pool(id.parse()?)
        );
    }
    Ok(())
}

#[test]
fn invalid_preset_members_fail_the_whole_selection_even_if_a_cycle_shadows_a_pool()
-> Result<(), Box<dyn Error>> {
    let mut config = config()?;
    let pools = serde_json::from_value(
        json!({"paused":false,"pools":[pool("mac-1","local","local","metal")]}),
    )?;
    config
        .targets
        .insert("draw".into(), vec!["mac-1".into(), "missing".into()]);
    assert!(
        matches!(config.resolve_target(Some("draw"), &pools), Err(ClientError::UnknownTarget { selector: name, .. }) if name == "missing")
    );
    config.targets.insert("mac-1".into(), vec!["draw".into()]);
    assert!(matches!(
        config.resolve_target(Some("draw"), &pools),
        Err(ClientError::InvalidConfig(ConfigProblem::InvalidTarget))
    ));
    Ok(())
}

#[test]
fn fallback_validates_the_tail_and_records_only_preceding_unusable_entries()
-> Result<(), Box<dyn Error>> {
    let mut config = config()?;
    config.default_target = Some("draw".into());
    config.targets.insert(
        "draw".into(),
        ["off", "away", "aws/l4", "gcp/l4", "later"]
            .map(String::from)
            .to_vec(),
    );
    let mut pools: PoolsAnswer = serde_json::from_value(json!({"paused":false,"pools":[
        pool("off","local","local","metal"),pool("away","local","local","metal"),
        pool("empty","aws","us-east-1","l4"),pool("east","gcp","us-east4","l4"),
        pool("later","local","local","metal")
    ]}))?;
    for (pool, status) in pools.pools.iter_mut().zip([
        PoolStatus::Disabled,
        PoolStatus::Offline,
        PoolStatus::NoImage,
        PoolStatus::Busy,
        PoolStatus::Offline,
    ]) {
        pool.status = status;
    }
    let choice = config.resolve_target(None, &pools)?;
    assert_eq!(choice.selected_entry, "gcp/l4");
    assert_eq!(choice.chosen_pool().map(AsRef::as_ref), Some("east"));
    assert!(
        choice
            .skipped
            .iter()
            .map(|s| (s.entry.as_str(), s.reason))
            .eq([
                ("off", SkipReason::Disabled),
                ("away", SkipReason::Offline),
                ("aws/l4", SkipReason::NoImage)
            ])
    );
    assert_eq!(
        config.resolve_placement(None, &pools, PlacementDefault::KeepOriginal)?,
        None
    );
    assert_eq!(
        config.resolve_placement(None, &pools, PlacementDefault::UseConfig)?,
        Some(choice)
    );
    pools.pools.get_mut(3).ok_or("missing pool")?.enabled = false;
    assert!(
        matches!(config.resolve_target(None, &pools), Err(ClientError::NoUsablePool { selector, skipped }) if selector == "draw" && skipped.len() == 5)
    );
    Ok(())
}

#[test]
fn scoped_filters_span_regions_but_never_infer_a_gpu_from_mixed_devices()
-> Result<(), Box<dyn Error>> {
    let config = config()?;
    let mut pools: PoolsAnswer = serde_json::from_value(json!({"paused":false,"pools":[
        pool("east","gcp","us-east4","l4"),pool("west","gcp","us-west1","nvidia-l4"),
        pool("aws-a","aws","us-east-1","l4"),pool("aws-b","aws","us-east-1","l4")
    ]}))?;
    let resolve = |selector| {
        config
            .resolve_target(Some(selector), &pools)
            .map(|r| r.placement)
    };
    let l4 = Some("l4".parse()?);
    assert_eq!(resolve("gcp/l4")?, resolve("gcp")?);
    assert_eq!(
        Some(resolve("gcp")?),
        Placement::filter(Some(Provider::Gcp), None, l4.clone())
    );
    assert_eq!(
        Some(resolve("aws/us-east-1")?),
        Placement::filter(Some(Provider::Aws), Some("us-east-1".parse()?), l4)
    );
    pools.pools.last_mut().ok_or("missing pool")?.gpu = "pro6000".into();
    assert!(
        matches!(config.resolve_target(Some("aws/us-east-1"), &pools), Err(ClientError::AmbiguousTarget { candidates, .. }) if candidates.len() == 2)
    );
    Ok(())
}

#[test]
fn unknown_target_hints_list_presets_without_printing_credentials() -> Result<(), Box<dyn Error>> {
    let mut config = config()?;
    config.targets.insert("draw".into(), vec!["mac".into()]);
    let pools = serde_json::from_value(json!({"paused":false,"pools":[]}))?;
    let raw = "\x1b[31mhttps://user:secret@example.com";
    let error = config
        .resolve_target(Some(raw), &pools)
        .err()
        .ok_or("accepted malformed selector")?;
    assert!(
        matches!(&error, ClientError::UnknownTarget { selector, available_presets } if selector == raw && available_presets == &["draw"])
    );
    let text = error.to_string();
    assert!(text.contains("draw") && text.contains("[redacted]"));
    assert!(!text.contains("secret") && !text.contains('\x1b'));
    Ok(())
}

#[test]
fn provider_filter_never_exposes_an_offline_higher_cost_gpu() -> Result<(), Box<dyn Error>> {
    let mut pools: PoolsAnswer = serde_json::from_value(json!({"paused":false,"pools":[
        pool("east","gcp","us-east4","l4"),
        pool("west","gcp","us-west1","pro6000")
    ]}))?;
    pools.pools.last_mut().ok_or("missing west")?.status = PoolStatus::Offline;
    let choice = config()?.resolve_target(Some("gcp"), &pools)?;
    assert!(
        matches!(choice.placement, Placement::Filter { provider: Some(Provider::Gcp), gpu: Some(gpu), .. }
        if gpu.as_ref() == "nvidia-l4")
    );
    Ok(())
}

#[test]
fn direct_filters_report_transient_capacity_even_with_disabled_matches()
-> Result<(), Box<dyn Error>> {
    let config = config()?;
    let mut pools: PoolsAnswer = serde_json::from_value(json!({"paused":false,"pools":[
        pool("disabled","gcp","east","l4"),
        pool("waiting","gcp","west","l4"),
        pool("mac","local","local","metal")
    ]}))?;
    for (p, status) in pools.pools.iter_mut().zip([
        PoolStatus::Disabled,
        PoolStatus::NoImage,
        PoolStatus::Offline,
    ]) {
        p.status = status;
    }
    for (name, reason) in [
        ("gcp/l4", SkipReason::NoImage),
        ("local", SkipReason::Offline),
    ] {
        let Err(ClientError::NoUsablePool { selector, skipped }) =
            config.resolve_target(Some(name), &pools)
        else {
            return Err("unavailable target was not classified as transient".into());
        };
        assert_eq!(selector, name);
        assert!(skipped.iter().any(|item| item.reason == reason));
    }
    Ok(())
}

#[test]
fn target_diagnostics_sanitize_every_selector_and_skip_reason() -> Result<(), Box<dyn Error>> {
    let raw = "\u{202e}draw https://user:secret@example.com";
    let ambiguous = ClientError::AmbiguousTarget {
        selector: raw.into(),
        candidates: vec!["east".parse()?, "west".parse()?],
    };
    let skipped = SkippedEntry {
        entry: raw.into(),
        reason: SkipReason::Offline,
    };
    let unavailable = ClientError::NoUsablePool {
        selector: raw.into(),
        skipped: vec![skipped],
    };
    for error in [ambiguous, unavailable] {
        let message = error.to_string();
        assert!(message.contains("draw [redacted]"));
        assert!(!message.contains("secret") && !message.contains('\u{202e}'));
        assert_eq!(format!("{error:?}"), message);
    }
    Ok(())
}

#[test]
fn targets_reject_blank_and_non_string_entries() -> Result<(), Box<dyn Error>> {
    let file = tempfile::NamedTempFile::new()?;
    for (value, problem) in [
        ("''", ConfigProblem::InvalidTarget),
        ("[]", ConfigProblem::InvalidTarget),
        ("['  ']", ConfigProblem::InvalidTarget),
        ("1", ConfigProblem::InvalidToml),
        ("['l4',false]", ConfigProblem::InvalidToml),
    ] {
        fs::write(file.path(), format!("[targets]\nfinal = {value}\n"))?;
        let result = ClientConfig::from_environment(|name| match name {
            "BRENDER_CONFIG" => Some(file.path().display().to_string()),
            "BRENDER_API_URL" => Some("https://example.com".into()),
            "BRENDER_API_KEY" => Some(format!("brender_aaaaaaaaaaaa_{}", "2".repeat(64))),
            _ => None,
        });
        assert!(matches!(result,Err(ClientError::InvalidConfig(p)) if p == problem));
    }
    Ok(())
}
