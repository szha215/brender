use axum::{
    Json,
    extract::State,
    http::{HeaderMap, StatusCode},
};
use serde_json::{Value, json};

use crate::{
    actual::store_bill, auth::tick_caller, driver, error::ServerResult, services::Services,
};

pub async fn run_tick(
    State(services): State<Services>,
    headers: HeaderMap,
) -> ServerResult<Json<Value>> {
    tick_caller(&services, &headers).await?;
    services
        .blocking(|svc| {
            driver::run_tick(&svc, false)?;
            if svc.fleet.has_subscribers() {
                let _ = svc.publish_fleet_sync();
            } else {
                svc.fleet.invalidate_replay();
            }
            Ok(())
        })
        .await?;
    Ok(Json(json!({})))
}

pub async fn read_the_bill(
    State(services): State<Services>,
    headers: HeaderMap,
) -> ServerResult<StatusCode> {
    tick_caller(&services, &headers).await?;
    let _ = store_bill(&services).await?;
    Ok(StatusCode::NO_CONTENT)
}
