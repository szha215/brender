use brender_core::{
    ledger::{self, Account},
    models::*,
    scheduler::{Action, Snapshot, plan_tick},
    settings::Settings,
    tokens,
    transitions::{chunks, host, jobs, pools, scenes, sessions, setup, tick, workers},
};
type Test<T = ()> = Result<T, Box<dyn std::error::Error>>;
const PROJECT: &str = "demo";
const CONFIG: &str = r#"
deployment_name="example"
public_url="http://localhost:8000"
state_backend="sqlite"
sqlite_path="state.db"
blob_backend="localfs"
blob_folder="blobs"
[[pools]]
pool_id="paid"
backend="fake"
region="local"
gpu="test"
cpu=4
memory_gib=16
enabled=true
max_workers=3
usd_per_hour=3.6
priority=10
[[pools]]
pool_id="free"
backend="fake"
region="local"
gpu="test"
cpu=2
memory_gib=4
enabled=true
max_workers=1
usd_per_hour=0
priority=20
"#;
fn settings() -> Test<Settings> {
    Ok(Settings::from_toml(CONFIG)?)
}
fn at(seconds: i64) -> UtcTime {
    UtcTime::from_second(seconds).unwrap_or_default()
}
fn value<T>(decision: Decision<T>) -> Test<T> {
    match decision.outcome {
        Outcome::Done { value, .. } => Ok(value),
        Outcome::Refused(e) => Err(e.into()),
    }
}
fn rejects<T>(decision: &Decision<T>, reason: Refusal) {
    assert_eq!(decision.writes.len(), 0);
    assert!(
        matches!(&decision.outcome,Outcome::Refused(e) if e.reason==reason),
        "{reason:?} expected"
    );
}
fn image() -> PinnedImage {
    PinnedImage {
        slot: 1,
        digest: host::metal_image_digest("5.3.1", 4),
        worker_protocol: 4,
        blender_version: "5.3.1".into(),
    }
}
fn object() -> StoredObject {
    StoredObject {
        key: "scenes/input".into(),
        size: 1024,
        md5: "a".repeat(32),
        generation: "1".into(),
    }
}
fn scene() -> Scene {
    let o = object();
    Scene {
        project_id: PROJECT.into(),
        sha256: "e".repeat(64),
        size: o.size,
        md5: o.md5.clone(),
        state: SceneState::Ready,
        upload_key: o.key.clone(),
        object: Some(o),
        created_at: at(0),
        open_uses: 0,
        cleanup_at: None,
    }
}
fn spec(pool: &str) -> Test<JobSpec> {
    Ok(JobSpec {
        job_id: tokens::job_id_for(PROJECT, pool),
        project_id: PROJECT.into(),
        key_id: "a".repeat(12),
        label: Some("Batch".into()),
        request_hash: "b".repeat(64),
        scene_sha256: scene().sha256,
        frames: (1..=90)
            .map(FrameNumber::try_from)
            .collect::<Result<_, _>>()?,
        chunk_frames: jobs::choose_chunk_frames(90, 3, 10)?,
        render: RenderSettings::default(),
        allow_scripts: false,
        frame_timeout_seconds: 1200,
        pool_id: pool.into(),
        pool_reason: String::new(),
        image: image(),
        api_url: settings()?.public_url,
        test: false,
        retry_of: None,
        created_at: at(0),
    })
}
fn snapshot(s: &Settings) -> Test<Snapshot> {
    let mut snap = Snapshot::default();
    let bootstrap = setup::decide_ensure_deployment(s, None, &[], &[], &[], at(0));
    for record in bootstrap.writes {
        match record {
            Record::Controls(c) => snap.controls = c,
            Record::HostState(h) => snap.hosts.push(h),
            Record::Pool(pool) => {
                let held = pools::decide_hold_image_slot(pool, "deploy", image(), s, at(0));
                let [Record::Pool(pool)] = held.writes.as_slice() else {
                    return Err("missing hold".into());
                };
                let staged =
                    pools::decide_image_is_in_slot(pool.clone(), "deploy", &image(), at(1));
                let [Record::Pool(pool)] = staged.writes.as_slice() else {
                    return Err("missing image".into());
                };
                snap.pools
                    .push(value(pools::decide_set_image(pool.clone(), "deploy", 1))?);
            }
            _ => return Err("unexpected bootstrap".into()),
        }
    }
    (snap.day.period, snap.month.period) = ledger::periods_of(at(0), &s.time_zone)?;
    Ok(snap)
}
fn queue(s: &Settings, snap: &mut Snapshot, pool: &str) -> Test {
    let spec = spec(pool)?;
    let created = jobs::decide_create_job(
        None,
        spec.clone(),
        Some(&scene()),
        snap.pool(pool)?.clone(),
        s,
        false,
    );
    let [Record::Job(job), _, Record::Scene(input), Record::Pool(p)] = created.writes.as_slice()
    else {
        return Err("missing job writes".into());
    };
    snap.scenes.push(input.clone());
    *snap
        .pools
        .iter_mut()
        .find(|v| v.pool_id == pool)
        .ok_or("pool")? = p.clone();
    snap.jobs
        .push(value(jobs::decide_queue_job(job.clone(), &spec))?);
    snap.chunks.extend(jobs::chunks_of(&spec)?);
    snap.specs.push(spec);
    Ok(())
}
fn reserve(s: &Settings, snap: &Snapshot, work: Work, id: &str) -> Test<Decision<Worker>> {
    let turn = value(tick::decide_begin_tick(
        TickTurn::default(),
        "round",
        s,
        at(1),
    ))?;
    Ok(workers::decide_reserve_worker(
        s,
        snap,
        &turn,
        workers::Launch {
            tick_id: "round",
            worker_id: id,
            start_token_hash: SecretString::new(tokens::hash_secret("start")),
            minimum_seconds: 300,
            work,
        },
        at(2),
    ))
}
fn reserved(d: &Decision<Worker>) -> Test<Account<'_>> {
    let [
        Record::Worker(worker),
        Record::LedgerEntry(entry),
        Record::PeriodTotals(day),
        Record::PeriodTotals(month),
        Record::Pool(pool),
        _,
    ] = d.writes.as_slice()
    else {
        return Err("missing atomic reservation".into());
    };
    assert_eq!(entry.worker_id, worker.worker_id);
    assert_eq!(entry.money, MoneyState::Reserved);
    assert!(pool.open(&worker.worker_id));
    Ok(Account {
        worker,
        entry,
        day,
        month,
        pool,
    })
}
fn register(a: &Account<'_>, owner: workers::Owner<'_>) -> Decision<Worker> {
    workers::decide_register_worker(
        a.worker.clone(),
        owner,
        a.entry.clone(),
        workers::Registration {
            start_token_hash: &tokens::hash_secret("start"),
            worker_token_hash: SecretString::new(tokens::hash_secret("worker")),
            uptime_ms: Milliseconds::default(),
        },
        None,
        at(3),
    )
}
#[path = "core/hosts.rs"]
mod hosts;
#[path = "core/money.rs"]
mod money;
#[path = "core/operations.rs"]
mod operations;
#[path = "core/settings_env.rs"]
mod settings_env;
