#![forbid(unsafe_code)]

use std::{
    io,
    pin::Pin,
    task::{Context, Poll},
    time::Duration,
};

use brender_client::{ClientConfig, ClientError};
use rmcp::{
    RoleServer, ServiceExt,
    service::{QuitReason, RxJsonRpcMessage, ServerInitializeError, TxJsonRpcMessage},
    transport::{IntoTransport, Transport, stdio_pipes},
};
use thiserror::Error;
use tokio::io::{AsyncRead, ReadBuf};
use tokio_util::sync::CancellationToken;

mod format;
mod pictures;
mod tools;

const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(10);

struct EofNotifyingReader<R> {
    inner: R,
    shutdown: CancellationToken,
}

impl<R: AsyncRead + Unpin> AsyncRead for EofNotifyingReader<R> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let reader = self.get_mut();
        let remaining = buf.remaining();
        let result = Pin::new(&mut reader.inner).poll_read(cx, buf);
        if let Poll::Ready(status) = &result
            && (status.is_err() || (remaining > 0 && buf.remaining() == remaining))
        {
            reader.shutdown.cancel();
        }
        result
    }
}

impl<T: Transport<RoleServer>> Transport<RoleServer> for EofNotifyingReader<T> {
    type Error = T::Error;

    fn send(
        &mut self,
        item: TxJsonRpcMessage<RoleServer>,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send + 'static {
        self.inner.send(item)
    }

    async fn receive(&mut self) -> Option<RxJsonRpcMessage<RoleServer>> {
        let message = self.inner.receive().await;
        if message.is_none() {
            self.shutdown.cancel();
        }
        message
    }

    async fn close(&mut self) -> Result<(), Self::Error> {
        self.inner.close().await
    }
}

#[derive(Debug, Error)]
pub enum McpError {
    #[error(transparent)]
    Client(#[from] ClientError),
    #[error("MCP initialization failed")]
    Initialize,
    #[error("MCP service failed")]
    Service,
    #[error("interrupted. Submitted sessions may still be running.")]
    Interrupted,
    #[error("terminated. Submitted sessions may still be running.")]
    Terminated,
    #[error("MCP shutdown timed out. Check for sessions that may still be billing.")]
    ShutdownTimeout,
}

pub async fn serve_stdio(config: ClientConfig) -> Result<(), McpError> {
    let shutdown = CancellationToken::new();
    let (inner, writer) = stdio_pipes();
    let reader = EofNotifyingReader {
        inner,
        shutdown: shutdown.clone(),
    };
    let mut server = Box::pin(serve(config, (reader, writer), shutdown.clone()));
    let signal = tokio::select! {
        biased;
        signal = shutdown_signal() => signal,
        result = &mut server => return result,
    };
    shutdown.cancel();
    server.await?;
    Err(signal.map_err(ClientError::from)?)
}

async fn shutdown_signal() -> io::Result<McpError> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut terminate = signal(SignalKind::terminate())?;
        tokio::select! {
            _ = terminate.recv() => return Ok(McpError::Terminated),
            result = tokio::signal::ctrl_c() => result?,
        }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c().await?;
    Ok(McpError::Interrupted)
}

pub async fn serve_transport<T, E, A>(config: ClientConfig, transport: T) -> Result<(), McpError>
where
    T: IntoTransport<RoleServer, E, A>,
    E: std::error::Error + Send + Sync + 'static,
{
    let shutdown = CancellationToken::new();
    let transport = EofNotifyingReader {
        inner: transport.into_transport(),
        shutdown: shutdown.clone(),
    };
    Box::pin(serve(config, transport, shutdown)).await
}

async fn serve<T, E, A>(
    config: ClientConfig,
    transport: T,
    shutdown: CancellationToken,
) -> Result<(), McpError>
where
    T: IntoTransport<RoleServer, E, A>,
    E: std::error::Error + Send + Sync + 'static,
{
    let server = tools::Server::new(config, shutdown.clone())?;
    let starts = server.auto_starts.clone();
    let service = match server.serve_with_ct(transport, shutdown.clone()).await {
        Ok(service) => service,
        Err(ServerInitializeError::ConnectionClosed(_) | ServerInitializeError::Cancelled) => {
            return Ok(());
        }
        Err(_) => return Err(McpError::Initialize),
    };
    let finish = async {
        let reason = service.waiting().await;
        starts.close();
        starts.wait().await;
        match reason {
            Ok(QuitReason::Closed | QuitReason::Cancelled) => Ok(()),
            _ => Err(McpError::Service),
        }
    };
    tokio::pin!(finish);
    tokio::select! {
        result = &mut finish => result,
        () = shutdown.cancelled() => tokio::time::timeout(SHUTDOWN_DRAIN_TIMEOUT, finish)
            .await.map_err(|_| McpError::ShutdownTimeout)?,
    }
}
