use std::{
    fmt::Write as _,
    fs::{self, OpenOptions},
    io::{self, Write},
    path::Path,
};

use brender_client::{BrenderApi, ClientError};
use brender_core::transitions::host::metal_image_digest;
use brender_protocol::{
    EXPECTED_BLENDER_VERSION, SUPPORTED_BLENDER_VERSION_RANGE, WORKER_PROTOCOL,
    client::{
        DeployStepRequest, ImageRequest, KeyAnswer, KeyRequest, LimitsRequest, PauseRequest,
        PeriodLimit, PoolOrderRequest, ProjectAnswer, ProjectRequest, Scope, StatusAnswer,
    },
    types::{NanoUsd, OperationId, PoolId, Positive, ProjectId},
};
use serde_json::json;

use crate::{
    Result,
    args::{Admin, AdminImages, AdminKeys, AdminProjects, KeyScope},
    output::{Exit, Report, diagnostic, usd},
};

pub async fn run(api: &BrenderApi, command: Admin) -> Result {
    match command {
        Admin::Status => {
            let status = api.admin_status().await?;
            Ok(Report::new(json!(status), describe_status(&status)))
        }
        Admin::Projects(sub) => run_projects(api, sub).await,
        Admin::Keys(sub) => run_keys(api, sub).await,
        Admin::Images(sub) => run_images(api, sub).await,
        Admin::Limits {
            daily,
            monthly,
            even_if_work_ends,
        } => run_limits(api, daily, monthly, even_if_work_ends).await,
        Admin::Pause { now } => {
            if now {
                diagnostic(
                    "warning: live sessions stop at once, and what changed since their last save is lost.",
                );
            }
            let status = api.admin_pause(&PauseRequest { stop_workers: now }).await?;
            Ok(Report::new(json!(status), describe_status(&status)))
        }
        Admin::Resume => {
            let status = api.admin_resume().await?;
            Ok(Report::new(json!(status), describe_status(&status)))
        }
    }
}

async fn run_projects(api: &BrenderApi, command: AdminProjects) -> Result {
    match command {
        AdminProjects::List => {
            let list = api.admin_list_projects().await?;
            let text = if list.projects.is_empty() {
                "no projects".into()
            } else {
                list.projects
                    .iter()
                    .map(describe_project)
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            Ok(Report::new(json!(list), text))
        }
        AdminProjects::Create { project, name } => {
            let created = api
                .admin_create_project(&ProjectRequest {
                    project_id: project,
                    name,
                })
                .await?;
            Ok(Report::new(
                json!(created),
                format!("project {} is ready", created.project_id),
            ))
        }
        AdminProjects::Pools { project, pools } => {
            let pool_order: Vec<PoolId> = if pools.is_empty() {
                Vec::new()
            } else {
                pools
                    .split(',')
                    .map(|p| p.parse().map_err(|_| ClientError::InvalidRequest))
                    .collect::<Result<Vec<_>>>()?
            };
            let updated = api
                .admin_set_pool_order(&project, &PoolOrderRequest { pool_order })
                .await?;
            Ok(Report::new(json!(updated), describe_project(&updated)))
        }
    }
}

async fn run_keys(api: &BrenderApi, command: AdminKeys) -> Result {
    match command {
        AdminKeys::List => {
            let list = api.admin_list_keys().await?;
            let text = if list.keys.is_empty() {
                "no keys".into()
            } else {
                list.keys
                    .iter()
                    .map(describe_key)
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            Ok(Report::new(json!(list), text))
        }
        AdminKeys::Create {
            project,
            admin,
            view,
            host_pool,
            scopes,
            save_to,
        } => {
            let request = build_key_request(project, admin, view, host_pool, scopes)?;
            create_and_save_key(api, &request, &save_to).await
        }
        AdminKeys::Revoke { key } => {
            let revoked = api.admin_revoke_key(&key).await?;
            Ok(Report::new(json!(revoked), describe_key(&revoked)))
        }
    }
}

fn build_key_request(
    project: Option<ProjectId>,
    admin: bool,
    view: bool,
    host_pool: Option<PoolId>,
    scopes: Vec<KeyScope>,
) -> Result<KeyRequest> {
    if admin {
        if !scopes.is_empty() {
            return Err(ClientError::InvalidRequest);
        }
        return Ok(KeyRequest::Admin);
    }
    if view {
        if !scopes.is_empty() {
            return Err(ClientError::InvalidRequest);
        }
        return Ok(KeyRequest::View);
    }
    if let Some(pool) = host_pool {
        if !scopes.is_empty() {
            return Err(ClientError::InvalidRequest);
        }
        return Ok(KeyRequest::Host(pool));
    }
    if let Some(project_id) = project {
        if scopes.is_empty() {
            return Err(ClientError::InvalidRequest);
        }
        let mapped = scopes
            .into_iter()
            .map(|s| match s {
                KeyScope::Render => Scope::Render,
                KeyScope::Session => Scope::Session,
            })
            .collect();
        return Ok(KeyRequest::Project {
            project_id,
            scopes: mapped,
        });
    }
    Err(ClientError::InvalidRequest)
}

fn remove_if_same(file: &fs::File, path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let (Ok(opened), Ok(current)) = (file.metadata(), fs::symlink_metadata(path))
            && opened.dev() == current.dev()
            && opened.ino() == current.ino()
        {
            let _ = fs::remove_file(path);
        }
    }
    #[cfg(not(unix))]
    {
        let _ = file;
        let _ = fs::remove_file(path);
    }
}

async fn create_and_save_key(api: &BrenderApi, request: &KeyRequest, path: &Path) -> Result {
    let mut file = open_new_private(path)?;
    let created = match api.admin_create_key(request).await {
        Ok(key) => key,
        Err(ClientError::OutcomeUnknown) => {
            remove_if_same(&file, path);
            return Ok(Report::problem(
                Exit::Unknown,
                "outcome_unknown",
                "the answer was lost; run 'brender admin keys list' and revoke any unwanted key",
            ));
        }
        Err(err) => {
            remove_if_same(&file, path);
            return Err(err);
        }
    };
    let write_res = (|| -> io::Result<()> {
        writeln!(file, "{}", created.key.expose())?;
        file.sync_all()
    })();
    if let Err(err) = write_res {
        remove_if_same(&file, path);
        return Ok(Report::problem(
            Exit::Failed,
            "key_save_failed",
            &format!(
                "the new key could not be saved ({err}): brender admin keys revoke {}",
                created.key_id
            ),
        ));
    }
    let metadata = KeyAnswer {
        key_id: created.key_id,
        project_id: created.project_id,
        scopes: created.scopes,
        view: created.view,
        host_pool: created.host_pool,
        created_at: created.created_at,
        revoked_at: created.revoked_at,
    };
    let text = format!(
        "{}\nsaved to {}; it is shown nowhere",
        describe_key(&metadata),
        path.display()
    );
    Ok(Report::new(json!(metadata), text))
}

pub fn open_new_private(path: &Path) -> Result<fs::File> {
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    match opts.open(path) {
        Ok(file) => Ok(file),
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
            Err(ClientError::DestinationExists)
        }
        Err(err) => Err(err.into()),
    }
}

async fn run_images(api: &BrenderApi, command: AdminImages) -> Result {
    let AdminImages::Use { image, pool } = command;
    let current = api.admin_read_images(&pool).await?;
    if current.backend.as_deref() != Some("metal") {
        return Ok(Report::problem(
            Exit::Failed,
            "unsupported_pool",
            &format!(
                "pool {pool} is not a local metal pool, and nothing was changed. Images of a cloud go in through the deploy step only"
            ),
        ));
    }
    if image.is_some() {
        return Ok(Report::problem(
            Exit::Failed,
            "invalid_request",
            &format!("pool {pool} is a metal pool: omit the container image argument"),
        ));
    }
    let proto = u64::try_from(WORKER_PROTOCOL).map_err(|_| ClientError::InvalidRequest)?;
    let digest_str = metal_image_digest(EXPECTED_BLENDER_VERSION, proto);
    let short_hex: String = digest_str
        .strip_prefix("sha256:")
        .unwrap_or(&digest_str)
        .chars()
        .take(32)
        .collect();
    let deploy_id: OperationId = format!("local-{short_hex}")
        .parse()
        .map_err(|_| ClientError::InvalidRequest)?;
    let req = ImageRequest {
        deploy_id: deploy_id.clone(),
        digest: digest_str
            .parse()
            .map_err(|_| ClientError::InvalidRequest)?,
        worker_protocol: Positive::try_from(WORKER_PROTOCOL)
            .map_err(|_| ClientError::InvalidRequest)?,
        blender_version: EXPECTED_BLENDER_VERSION
            .parse()
            .map_err(|_| ClientError::InvalidRequest)?,
    };
    let held = api.admin_hold_image_slot(&pool, &req).await?;
    let slot = held
        .slots
        .iter()
        .find(|s| s.held_by.as_deref() == Some(req.deploy_id.as_ref()))
        .map(|s| s.number)
        .ok_or(ClientError::Json)?;
    let step = DeployStepRequest { deploy_id };
    let _ = api.admin_image_ready(&pool, slot, &step).await?;
    let images = api.admin_make_image_default(&pool, slot, &step).await?;
    let short_digest: String = digest_str.chars().take(19).collect();
    let text = format!(
        "pool {pool}: slot {slot} is the default, Blender {SUPPORTED_BLENDER_VERSION_RANGE}, {short_digest}"
    );
    Ok(Report::new(json!(images), text))
}

async fn run_limits(
    api: &BrenderApi,
    daily: NanoUsd,
    monthly: NanoUsd,
    even_if_work_ends: bool,
) -> Result {
    let answer = api
        .admin_set_limits(&LimitsRequest {
            daily_limit_nano_usd: daily,
            monthly_limit_nano_usd: monthly,
            even_if_work_ends,
        })
        .await?;
    let mut text = format!(
        "limits: {} a day, {} a month",
        usd(answer.daily_limit_nano_usd),
        usd(answer.monthly_limit_nano_usd)
    );
    if i64::from(answer.work_that_will_end) > 0 {
        let _ = write!(
            text,
            "\n{} waiting jobs or sessions end: these limits cannot pay for them",
            answer.work_that_will_end
        );
    }
    Ok(Report::new(json!(answer), text))
}

fn describe_project(project: &ProjectAnswer) -> String {
    if project.pool_order.is_empty() {
        format!("{}  {}", project.project_id, project.name)
    } else {
        let order = project
            .pool_order
            .iter()
            .map(AsRef::as_ref)
            .collect::<Vec<_>>()
            .join(",");
        format!("{}  {}  pools: {order}", project.project_id, project.name)
    }
}

fn describe_key(key: &KeyAnswer) -> String {
    let owner = if let Some(pool) = &key.host_pool {
        format!("host ({pool})")
    } else if key.view {
        "view only".into()
    } else if let Some(project) = &key.project_id {
        let scopes = key
            .scopes
            .iter()
            .map(|s| match s {
                Scope::Render => "render",
                Scope::Session => "session",
            })
            .collect::<Vec<_>>()
            .join(", ");
        format!("{project} ({scopes})")
    } else {
        "admin".into()
    };
    let suffix = if key.revoked_at.is_some() {
        "  revoked"
    } else {
        ""
    };
    format!("{}  {owner}{suffix}", key.key_id)
}

fn describe_status(status: &StatusAnswer) -> String {
    let mut lines = Vec::new();
    lines.push(if !status.paused {
        "not paused".into()
    } else if status.stop_workers {
        "paused, running workers are stopped".into()
    } else {
        "paused".into()
    });
    lines.push(format!("today: {}", describe_period(&status.today)));
    lines.push(format!(
        "this month: {}",
        describe_period(&status.this_month)
    ));
    for pool in &status.pools {
        let problem = if pool.problem.is_empty() {
            "no problem"
        } else {
            &pool.problem
        };
        lines.push(format!("pool {}: {problem}", pool.pool_id));
        let mut has_image = false;
        for slot in &pool.image_slots {
            if let Some(img) = &slot.image {
                has_image = true;
                let role = if pool.default_slot == Some(slot.number) {
                    ", default"
                } else if pool.previous_slot == Some(slot.number) {
                    ", previous"
                } else {
                    ""
                };
                let ready = if slot.ready { "" } else { ", not ready" };
                let short: String = img.digest.as_ref().chars().take(19).collect();
                lines.push(format!(
                    "  image slot {}{role}{ready}: Blender {}, {short}",
                    slot.number, img.blender_version
                ));
            }
        }
        if !has_image {
            lines.push("  no images".into());
        }
    }
    if status.workers.is_empty() {
        lines.push("no workers".into());
    } else {
        for w in &status.workers {
            let work = w
                .job_id
                .as_ref()
                .map(AsRef::as_ref)
                .or_else(|| w.session_id.as_ref().map(AsRef::as_ref))
                .unwrap_or("");
            lines.push(format!(
                "{}  {}  {}  {}  {work}",
                w.worker_id, w.pool, w.state, w.project_id
            ));
        }
    }
    lines.join("\n")
}

fn describe_period(period: &PeriodLimit) -> String {
    format!(
        "{} spent and {} reserved of {}",
        usd(period.settled_nano_usd),
        usd(period.reserved_nano_usd),
        usd(period.limit_nano_usd)
    )
}

pub fn parse_usd(text: &str) -> std::result::Result<NanoUsd, String> {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.starts_with('-') {
        return Err(format!(
            "'{text}' is not an amount of dollars, such as 12.50"
        ));
    }
    let (whole, frac) = trimmed.split_once('.').unwrap_or((trimmed, ""));
    let frac = frac.trim_end_matches('0');
    if whole.is_empty()
        || frac.len() > 9
        || !whole
            .bytes()
            .chain(frac.bytes())
            .all(|b| b.is_ascii_digit())
    {
        return Err(format!(
            "'{text}' is not an amount of dollars, such as 12.50"
        ));
    }
    let combined = format!("{whole}{frac:0<9}");
    let nanos: i64 = combined
        .parse()
        .map_err(|_| format!("'{text}' is too large"))?;
    NanoUsd::try_from(nanos).map_err(str::to_owned)
}
