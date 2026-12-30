use axum::{
    Json,
    body::Body,
    extract::{Path, State},
    http::HeaderMap,
};
use brender_core::{models::Refusal, transitions::host::Poll};
use brender_protocol::{
    SERVED_WORKER_PROTOCOLS,
    host::{
        HostDisconnectRequest, HostEndedRequest, HostPollAnswer, HostPollRequest, HostTakeAnswer,
        HostTakeRequest,
    },
    types::{OperationId, Positive, SecretString, SlotNumber},
};
use serde_json::{Value, json};

use super::{parse_id, read_json_body};
use crate::{
    auth::host_key,
    error::{ApiError, ServerResult, value_of},
    services::Services,
    sqlite::ops::HostCall,
};

pub async fn poll(
    State(services): State<Services>,
    headers: HeaderMap,
    Path(pool_id): Path<String>,
    body: Body,
) -> ServerResult<Json<HostPollAnswer>> {
    let claim = host_key(&services, &headers, &pool_id)?;
    let req: HostPollRequest = read_json_body(body, services.settings.max_request_bytes).await?;
    let protocol = i64::from(req.worker_protocol);
    if !SERVED_WORKER_PROTOCOLS.contains(&protocol) {
        return Err(ApiError::refusal(
            Refusal::ProtocolNotServed,
            format!("worker protocol {protocol} is not served by this API"),
        )
        .into());
    }
    let proto_u64 = u64::try_from(protocol).map_err(|_| ApiError::invalid_request("protocol"))?;
    let result = services
        .blocking(move |svc| {
            let poll = Poll {
                paused: req.paused,
                blender_version: req.blender_version.as_ref(),
                worker_protocol: proto_u64,
                running_execution_id: req.running_execution_id.as_ref().map(AsRef::as_ref),
                previous_session_id: req.previous_session_id.as_ref().map(AsRef::as_ref),
            };
            let res = value_of(svc.state.host_poll(
                &claim.pool_id,
                &claim.key_id,
                &claim.key_hash,
                req.session_id.as_ref(),
                poll,
                svc.now(),
            )?)?;
            let _ = svc.publish_fleet_sync();
            Ok(res)
        })
        .await?;
    if result.unpaused_changed {
        services.tick_after_change().await;
    }
    Ok(Json(HostPollAnswer {
        pending_execution_id: result
            .pending_execution_id
            .as_deref()
            .map(|id| id.parse().map_err(|_| ApiError::unavailable()))
            .transpose()?,
        cancel_execution_id: result
            .cancel_execution_id
            .as_deref()
            .map(|id| id.parse().map_err(|_| ApiError::unavailable()))
            .transpose()?,
        held_execution_id: result
            .held_execution_id
            .as_deref()
            .map(|id| id.parse().map_err(|_| ApiError::unavailable()))
            .transpose()?,
    }))
}

pub async fn take_order(
    State(services): State<Services>,
    headers: HeaderMap,
    Path((pool_id, raw_exec)): Path<(String, String)>,
    body: Body,
) -> ServerResult<Json<HostTakeAnswer>> {
    let claim = host_key(&services, &headers, &pool_id)?;
    let exec_id: OperationId = parse_id(&raw_exec, "order")?;
    let req: HostTakeRequest = read_json_body(body, services.settings.max_request_bytes).await?;
    let answer = services
        .blocking(move |svc| {
            let reported = match (&req.blender_version, req.worker_protocol) {
                (Some(v), Some(p)) => Some((
                    v.as_ref(),
                    u64::try_from(i64::from(p))
                        .map_err(|_| ApiError::invalid_request("protocol"))?,
                )),
                _ => None,
            };
            let host_call = HostCall {
                pool_id: &claim.pool_id,
                key_id: &claim.key_id,
                key_hash: &claim.key_hash,
                session_id: req.session_id.as_ref(),
            };
            let order =
                value_of(
                    svc.state
                        .host_take(host_call, exec_id.as_ref(), reported, svc.now())?,
                )?
                .ok_or_else(|| {
                    ApiError::refusal(Refusal::WrongState, "this order expired or was withdrawn")
                })?;
            let token = order
                .start_token
                .as_ref()
                .ok_or_else(|| ApiError::refusal(Refusal::WrongState, "missing start token"))?;
            let _ = svc.publish_fleet_sync();
            Ok(HostTakeAnswer {
                execution_id: order
                    .execution_id
                    .parse()
                    .map_err(|_| ApiError::unavailable())?,
                worker_id: order
                    .worker_id
                    .parse()
                    .map_err(|_| ApiError::unavailable())?,
                api_url: order.api_url.parse().map_err(|_| ApiError::unavailable())?,
                start_token: SecretString::new(token.expose().to_owned()),
                timeout_seconds: Positive::try_from(
                    i64::try_from(order.timeout_seconds).map_err(|_| ApiError::unavailable())?,
                )
                .map_err(|_| ApiError::unavailable())?,
                image_slot: SlotNumber::try_from(i64::from(order.image_slot))
                    .map_err(|_| ApiError::unavailable())?,
                image_digest: order
                    .image_digest
                    .parse()
                    .map_err(|_| ApiError::unavailable())?,
            })
        })
        .await?;
    Ok(Json(answer))
}

pub async fn report_ended(
    State(services): State<Services>,
    headers: HeaderMap,
    Path((pool_id, raw_exec)): Path<(String, String)>,
    body: Body,
) -> ServerResult<Json<Value>> {
    let claim = host_key(&services, &headers, &pool_id)?;
    let exec_id: OperationId = parse_id(&raw_exec, "order")?;
    let req: HostEndedRequest = read_json_body(body, services.settings.max_request_bytes).await?;
    services
        .blocking(move |svc| {
            let host_call = HostCall {
                pool_id: &claim.pool_id,
                key_id: &claim.key_id,
                key_hash: &claim.key_hash,
                session_id: req.session_id.as_ref(),
            };
            value_of(svc.state.host_ended(
                host_call,
                exec_id.as_ref(),
                req.started_at,
                req.ended_at,
                svc.now(),
            )?)?;
            Ok(())
        })
        .await?;
    services.tick_after_change().await;
    Ok(Json(json!({})))
}

pub async fn disconnect(
    State(services): State<Services>,
    headers: HeaderMap,
    Path(pool_id): Path<String>,
    body: Body,
) -> ServerResult<Json<Value>> {
    let claim = host_key(&services, &headers, &pool_id)?;
    let req: HostDisconnectRequest =
        read_json_body(body, services.settings.max_request_bytes).await?;
    services
        .blocking(move |svc| {
            value_of(svc.state.host_disconnect(
                &claim.pool_id,
                &claim.key_id,
                &claim.key_hash,
                req.session_id.as_ref(),
                svc.now(),
            )?)?;
            Ok(())
        })
        .await?;
    services.tick_after_change().await;
    Ok(Json(json!({})))
}
