use axum::http::HeaderMap;
use brender_cloud::ports::IdentityError;
use brender_core::{
    models::{ApiKey, KeyRole, Refusal, Scope, Work, Worker, WorkerState},
    settings::Backend,
    tokens::{TokenKind, host_hash, read_token, same_hash, view_hash},
};

use crate::{
    error::{ApiError, ServerResult},
    services::Services,
};

#[derive(Clone, Debug)]
pub struct ProjectCaller {
    pub key_id: String,
    pub project_id: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CallerRole {
    Admin,
    View,
    Project(String),
}

#[derive(Clone, Debug)]
pub struct Caller {
    pub key_id: String,
    pub role: CallerRole,
}

impl Caller {
    #[must_use]
    pub fn project_id(&self) -> Option<&str> {
        match &self.role {
            CallerRole::Project(id) => Some(id.as_str()),
            CallerRole::Admin | CallerRole::View => None,
        }
    }

    pub fn must_see(&self, project_id: &str, kind: &str) -> ServerResult<()> {
        if let CallerRole::Project(own) = &self.role
            && own != project_id
        {
            return Err(ApiError::not_found(kind).into());
        }
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub struct HostClaim {
    pub pool_id: String,
    pub key_id: String,
    pub key_hash: String,
}

#[must_use]
pub fn key_bell_topic(key_id: &str) -> String {
    format!("key:{key_id}")
}

pub fn require_active_key(services: &Services, key_id: &str) -> ServerResult<()> {
    let key = services
        .state
        .read_key(key_id)?
        .ok_or_else(ApiError::unauthorized)?;
    if key.revoked_at.is_some() {
        return Err(ApiError::unauthorized().into());
    }
    Ok(())
}

fn bearer_token(headers: &HeaderMap) -> Option<&str> {
    let raw = headers.get("authorization")?.to_str().ok()?;
    let (scheme, token) = raw.split_once(' ')?;
    scheme.eq_ignore_ascii_case("bearer").then_some(token)
}

fn load_api_key(services: &Services, token: &str) -> ServerResult<ApiKey> {
    let claim = read_token(TokenKind::ApiKey, token).ok_or_else(ApiError::unauthorized)?;
    let key = services
        .state
        .read_key(&claim.id)?
        .ok_or_else(ApiError::unauthorized)?;
    let expected = match &key.role {
        KeyRole::Host(pool_id) => {
            let valid = key.revoked_at.is_none()
                && same_hash(
                    &host_hash(pool_id, claim.secret_hash.expose()),
                    key.secret_hash.expose(),
                );
            return Err(if valid {
                ApiError::forbidden().into()
            } else {
                ApiError::unauthorized().into()
            });
        }
        KeyRole::View => view_hash(claim.secret_hash.expose()),
        KeyRole::Admin | KeyRole::Project { .. } => claim.secret_hash.expose().clone(),
    };
    if key.revoked_at.is_some() || !same_hash(&expected, key.secret_hash.expose()) {
        return Err(ApiError::unauthorized().into());
    }
    Ok(key)
}

pub async fn project_key(
    services: &Services,
    headers: &HeaderMap,
    required: &[Scope],
) -> ServerResult<ProjectCaller> {
    let token = bearer_token(headers)
        .ok_or_else(ApiError::unauthorized)?
        .to_owned();
    let required = required.to_vec();
    services
        .blocking(move |svc| {
            let key = load_api_key(&svc, &token)?;
            match key.role {
                KeyRole::Project { project_id, scopes }
                    if scopes.iter().any(|s| required.contains(s)) =>
                {
                    Ok(ProjectCaller {
                        key_id: key.key_id,
                        project_id,
                    })
                }
                _ => Err(ApiError::forbidden().into()),
            }
        })
        .await
}

pub async fn project_or_admin_key(
    services: &Services,
    headers: &HeaderMap,
    required: &[Scope],
) -> ServerResult<Caller> {
    let token = bearer_token(headers)
        .ok_or_else(ApiError::unauthorized)?
        .to_owned();
    let required = required.to_vec();
    services
        .blocking(move |svc| {
            let key = load_api_key(&svc, &token)?;
            match key.role {
                KeyRole::Admin => Ok(Caller {
                    key_id: key.key_id,
                    role: CallerRole::Admin,
                }),
                KeyRole::Project { project_id, scopes }
                    if scopes.iter().any(|s| required.contains(s)) =>
                {
                    Ok(Caller {
                        key_id: key.key_id,
                        role: CallerRole::Project(project_id),
                    })
                }
                _ => Err(ApiError::forbidden().into()),
            }
        })
        .await
}

pub async fn admin_key(services: &Services, headers: &HeaderMap) -> ServerResult<Caller> {
    let token = bearer_token(headers)
        .ok_or_else(ApiError::unauthorized)?
        .to_owned();
    services
        .blocking(move |svc| {
            let key = load_api_key(&svc, &token)?;
            match key.role {
                KeyRole::Admin => Ok(Caller {
                    key_id: key.key_id,
                    role: CallerRole::Admin,
                }),
                _ => Err(ApiError::forbidden().into()),
            }
        })
        .await
}

pub async fn fleet_reader_key(services: &Services, headers: &HeaderMap) -> ServerResult<Caller> {
    let token = bearer_token(headers)
        .ok_or_else(ApiError::unauthorized)?
        .to_owned();
    services
        .blocking(move |svc| {
            let key = load_api_key(&svc, &token)?;
            match key.role {
                KeyRole::Admin => Ok(Caller {
                    key_id: key.key_id,
                    role: CallerRole::Admin,
                }),
                KeyRole::View => Ok(Caller {
                    key_id: key.key_id,
                    role: CallerRole::View,
                }),
                KeyRole::Project { project_id, .. } => Ok(Caller {
                    key_id: key.key_id,
                    role: CallerRole::Project(project_id),
                }),
                KeyRole::Host(_) => Err(ApiError::forbidden().into()),
            }
        })
        .await
}

pub fn host_key(
    services: &Services,
    headers: &HeaderMap,
    pool_id: &str,
) -> ServerResult<HostClaim> {
    let token = bearer_token(headers).ok_or_else(ApiError::unauthorized)?;
    let claim = read_token(TokenKind::ApiKey, token).ok_or_else(ApiError::unauthorized)?;
    let pool = services
        .settings
        .pool(pool_id)
        .filter(|p| p.backend == Backend::Metal)
        .ok_or_else(ApiError::unauthorized)?;
    Ok(HostClaim {
        pool_id: pool.pool_id.clone(),
        key_id: claim.id,
        key_hash: host_hash(&pool.pool_id, claim.secret_hash.expose()),
    })
}

pub async fn start_token(services: &Services, headers: &HeaderMap) -> ServerResult<Worker> {
    let token = bearer_token(headers)
        .ok_or_else(ApiError::token_invalid)?
        .to_owned();
    let worker_id_header = headers
        .get("x-brender-worker-identity")
        .and_then(|v| v.to_str().ok())
        .map(ToOwned::to_owned);
    let (worker, cloud_run_audience) = services
        .blocking(move |svc| {
            let claim = read_token(TokenKind::Start, &token).ok_or_else(ApiError::token_invalid)?;
            let worker = svc
                .state
                .read_worker(&claim.id)?
                .ok_or_else(ApiError::token_invalid)?;
            if !same_hash(claim.secret_hash.expose(), worker.start_token_hash.expose()) {
                return Err(ApiError::token_invalid().into());
            }
            let pool = svc
                .settings
                .pool(&worker.pool_id)
                .ok_or_else(ApiError::token_invalid)?;
            if pool.backend != Backend::CloudRun {
                return Ok((worker, None));
            }
            let api_url = match &worker.work {
                Work::Job(id) => svc.state.read_job_spec(id)?.map(|s| s.api_url),
                Work::Session(id) => svc.state.read_session(id)?.map(|s| s.api_url),
            }
            .ok_or_else(ApiError::token_invalid)?;
            Ok((worker, Some(api_url)))
        })
        .await?;
    if let Some(audience) = cloud_run_audience {
        verify_worker_identity(services, worker_id_header.as_deref(), &audience).await?;
    }
    Ok(worker)
}

async fn verify_worker_identity(
    services: &Services,
    token: Option<&str>,
    audience: &str,
) -> ServerResult<()> {
    let Some(account) = services.settings.worker_service_account.as_deref() else {
        return Err(ApiError::token_invalid().into());
    };
    let Some(token) = token.filter(|t| !t.is_empty()) else {
        return Err(ApiError::token_invalid().into());
    };
    let Some(verifier) = services.identity.as_ref() else {
        return Err(ApiError::token_invalid().into());
    };
    match verifier.verify_oidc_token(token, audience).await {
        Ok(Some(email)) if email == account => Ok(()),
        Ok(_) => Err(ApiError::token_invalid().into()),
        Err(IdentityError::Unavailable(_)) => Err(ApiError::unavailable().into()),
    }
}

pub async fn tick_caller(services: &Services, headers: &HeaderMap) -> ServerResult<()> {
    let Some(account) = services.settings.tick_service_account.as_deref() else {
        return Err(ApiError::unauthorized().into());
    };
    let Some(token) = bearer_token(headers).filter(|t| !t.is_empty()) else {
        return Err(ApiError::unauthorized().into());
    };
    let Some(verifier) = services.identity.as_ref() else {
        return Err(ApiError::unauthorized().into());
    };
    match verifier
        .verify_oidc_token(token, &services.settings.public_url)
        .await
    {
        Ok(Some(email)) if email == account => Ok(()),
        Ok(Some(_)) => Err(ApiError::forbidden().into()),
        Ok(None) => Err(ApiError::unauthorized().into()),
        Err(IdentityError::Unavailable(_)) => Err(ApiError::unavailable().into()),
    }
}

pub async fn worker_token(
    services: &Services,
    headers: &HeaderMap,
    may_be_over: bool,
) -> ServerResult<Worker> {
    let token = bearer_token(headers)
        .ok_or_else(ApiError::token_invalid)?
        .to_owned();
    services
        .blocking(move |svc| {
            let claim =
                read_token(TokenKind::Worker, &token).ok_or_else(ApiError::token_invalid)?;
            let worker = svc
                .state
                .read_worker(&claim.id)?
                .ok_or_else(ApiError::token_invalid)?;
            let Some(stored) = &worker.worker_token_hash else {
                return Err(ApiError::token_invalid().into());
            };
            if !same_hash(claim.secret_hash.expose(), stored.expose()) {
                return Err(ApiError::token_invalid().into());
            }
            if worker.state != WorkerState::Active && !may_be_over {
                return Err(ApiError::refusal(Refusal::WorkerEnded, "this worker is over").into());
            }
            Ok(worker)
        })
        .await
}
