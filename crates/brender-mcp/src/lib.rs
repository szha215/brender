#![forbid(unsafe_code)]

use brender_client::{ClientConfig, ClientError};
use rmcp::{
    RoleServer, ServiceExt,
    service::QuitReason,
    transport::{IntoTransport, stdio},
};
use thiserror::Error;

mod format;
mod pictures;
mod tools;

#[derive(Debug, Error)]
pub enum McpError {
    #[error(transparent)]
    Client(#[from] ClientError),
    #[error("MCP initialization failed")]
    Initialize,
    #[error("MCP service failed")]
    Service,
}

pub async fn serve_stdio(config: ClientConfig) -> Result<(), McpError> {
    Box::pin(serve_transport(config, stdio())).await
}

pub async fn serve_transport<T, E, A>(config: ClientConfig, transport: T) -> Result<(), McpError>
where
    T: IntoTransport<RoleServer, E, A>,
    E: std::error::Error + Send + Sync + 'static,
{
    let service = tools::Server::new(config)?
        .serve(transport)
        .await
        .map_err(|_| McpError::Initialize)?;
    match service.waiting().await {
        Ok(QuitReason::Closed | QuitReason::Cancelled) => Ok(()),
        _ => Err(McpError::Service),
    }
}
