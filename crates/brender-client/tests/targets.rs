use std::{error::Error, fs};

use brender_client::{ClientConfig, ClientError, Placement};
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
final = ['gcp/pro6000']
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
    assert_eq!(resolve(None)?, [mac.clone(), east.clone()]);
    assert_eq!(resolve(Some("draw"))?, resolve(None)?);
    assert_eq!(resolve(Some("auto"))?, [Placement::Auto]);
    assert_eq!(resolve(Some("final"))?, std::slice::from_ref(&pro));
    assert_eq!(resolve(Some("mac-1"))?, std::slice::from_ref(&mac));
    assert_eq!(resolve(Some("local"))?, [mac]);
    assert_eq!(resolve(Some("gcp/us-east4/l4"))?, [east]);
    assert_eq!(resolve(Some("pro6000"))?, [pro]);
    for (name, ids) in [
        ("l4", ["aws-l4", "l4-east"]),
        ("gcp", ["l4-east", "pro-west"]),
    ] {
        assert!(
            matches!(resolve(Some(name)), Err(ClientError::AmbiguousTarget { selector,candidates })
            if selector == name && candidates.iter().map(AsRef::as_ref).eq(ids))
        );
    }
    assert!(
        matches!(resolve(Some("gcp/moon/l4")),Err(ClientError::UnknownTarget(s)) if s=="gcp/moon/l4")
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
    assert!(
        matches!(config.resolve_target(Some("gcp"), &pools)?.as_slice(),
        [Placement::Filter {provider: Provider::Gcp, region, ..}] if region.as_ref() == "us-east4")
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
        config.resolve_target(Some("l4"), &pools)?,
        [Placement::Pool("active".parse()?)]
    );
    assert!(
        matches!(config.resolve_target(Some("gcp/l4"), &pools), Err(ClientError::UnknownTarget(name)) if name == "gcp/l4")
    );
    for id in ["off", "disabled"] {
        assert_eq!(
            config.resolve_target(Some(id), &pools)?,
            [Placement::Pool(id.parse()?)]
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
        matches!(config.resolve_target(Some("draw"), &pools), Err(ClientError::UnknownTarget(name)) if name == "missing")
    );
    config.targets.insert("mac-1".into(), vec!["draw".into()]);
    assert!(matches!(
        config.resolve_target(Some("draw"), &pools),
        Err(ClientError::InvalidConfig)
    ));
    Ok(())
}
