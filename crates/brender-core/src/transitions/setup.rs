use crate::{
    models::{
        ApiKey, Controls, Decision, HostState, KeyRole, Pool, Project, Refusal, StoredHash,
        UtcTime, done, refused, repeated, write,
    },
    settings::Settings,
};
use crate::{
    settings::Backend,
    tokens::{host_hash, view_hash},
};
pub fn decide_ensure_deployment(
    settings: &Settings,
    controls: Option<&Controls>,
    pools: &[Pool],
    hosts: &[HostState],
    keys: &[ApiKey],
    now: UtcTime,
) -> Decision<()> {
    if settings.validate().is_err() {
        return refused(Refusal::InvalidSettings);
    }
    let mut writes = vec![];
    for p in &settings.pools {
        let exists = pools.iter().any(|pool| pool.pool_id == p.pool_id);
        let host = hosts.iter().find(|h| h.pool_id == p.pool_id);
        if (exists || host.is_some()) && host.is_some() != (p.backend == Backend::Metal) {
            return refused(Refusal::Mismatch);
        }
        if p.backend == Backend::Metal {
            let mut h = host.cloned().unwrap_or_else(|| HostState {
                pool_id: p.pool_id.clone(),
                ..HostState::default()
            });
            h.key_hashes.retain(|id, _| {
                !keys
                    .iter()
                    .any(|k| k.key_id == *id && k.revoked_at.is_some())
            });
            if host != Some(&h) {
                writes.push(h.into());
            }
        }
        if !exists {
            writes.push(Pool::new(p.pool_id.clone()).into());
        }
    }
    if controls.is_none() {
        writes.push(
            Controls {
                daily_limit_nano_usd: settings.daily_limit_usd.0,
                monthly_limit_nano_usd: settings.monthly_limit_usd.0,
                ..Controls::default()
            }
            .into(),
        );
    }
    if let (Some(id), Some(hash)) = (&settings.first_admin_key_id, &settings.first_admin_key_hash)
        && !keys.iter().any(|k| k.key_id == *id)
    {
        writes.push(
            ApiKey {
                role: KeyRole::Admin,
                key_id: id.clone(),
                secret_hash: StoredHash::from(hash.clone()),
                created_at: now,
                revoked_at: None,
            }
            .into(),
        );
    }
    if writes.is_empty() {
        repeated(())
    } else {
        done((), writes)
    }
}
pub fn decide_create_project(old: Option<&Project>, project: Project) -> Decision<Project> {
    match old {
        None => write(project),
        Some(old) if old.name == project.name && old.project_id == project.project_id => {
            repeated(old.clone())
        }
        _ => refused(Refusal::Mismatch),
    }
}
pub fn decide_set_pool_order(mut project: Project, order: Vec<String>) -> Decision<Project> {
    if project.pool_order == order {
        return repeated(project);
    }
    project.pool_order = order;
    write(project)
}
impl ApiKey {
    #[must_use]
    pub fn new(key_id: String, role: KeyRole, hash: String, now: UtcTime) -> Self {
        let secret_hash = StoredHash::new(match &role {
            KeyRole::Host(pool) => host_hash(pool, &hash),
            KeyRole::View => view_hash(&hash),
            _ => hash,
        });
        Self {
            key_id,
            role,
            secret_hash,
            created_at: now,
            revoked_at: None,
        }
    }
}
pub fn decide_create_key(
    old: Option<&ApiKey>,
    key: ApiKey,
    host: Option<&HostState>,
) -> Decision<ApiKey> {
    if let Some(old) = old {
        if old.role != key.role
            || old.key_id != key.key_id
            || !crate::tokens::same_hash(old.secret_hash.expose(), key.secret_hash.expose())
        {
            return refused(Refusal::Mismatch);
        }
        return repeated(old.clone());
    }
    if key.revoked_at.is_some()
        || matches!(&key.role,KeyRole::Project{scopes,..} if scopes.is_empty())
    {
        return refused(Refusal::WrongState);
    }
    let mut writes = vec![key.clone().into()];
    if let KeyRole::Host(pool) = &key.role {
        let mut h = host.cloned().unwrap_or_else(|| HostState {
            pool_id: pool.clone(),
            ..HostState::default()
        });
        if h.pool_id != *pool {
            return refused(Refusal::Mismatch);
        }
        h.key_hashes
            .insert(key.key_id.clone(), key.secret_hash.clone());
        writes.push(h.into());
    }
    done(key, writes)
}
pub fn decide_revoke_key(
    mut key: ApiKey,
    host: Option<&HostState>,
    now: UtcTime,
) -> Decision<ApiKey> {
    let mut writes = vec![];
    if key.revoked_at.is_none() {
        key.revoked_at = Some(now);
        writes.push(key.clone().into());
    }
    if let KeyRole::Host(pool) = &key.role {
        let Some(mut h) = host.cloned() else {
            return refused(Refusal::IncompleteSnapshot);
        };
        if h.pool_id != *pool {
            return refused(Refusal::Mismatch);
        }
        if h.key_hashes.remove(&key.key_id).is_some() {
            writes.push(h.into());
        }
    }
    if writes.is_empty() {
        repeated(key)
    } else {
        done(key, writes)
    }
}
