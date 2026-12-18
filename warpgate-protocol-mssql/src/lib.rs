mod client;
mod error;
mod session;
mod session_handle;
mod tds;

use std::fmt::Debug;
use std::time::Duration;

use anyhow::{Context, Result};
use futures::FutureExt;
use futures::future::BoxFuture;
use session::MsSqlSession;
use session_handle::MsSqlSessionHandle;
use socket2::{Socket, TcpKeepalive};
use tracing::{Instrument, error, info, warn};
use warpgate_common::helpers::net::accept_loop;
use warpgate_common::{ListenEndpoint, Protocol};
use warpgate_core::{ProtocolServer, Services, State, UserSessionStateInit};
use warpgate_tls::{PostQuantumPreferringServerConfig, TlsCertificateAndPrivateKey};

pub struct MsSqlProtocolServer {
    services: Services,
}

impl MsSqlProtocolServer {
    pub fn new(services: &Services) -> Self {
        Self {
            services: services.clone(),
        }
    }
}

impl ProtocolServer for MsSqlProtocolServer {
    async fn bind(
        self,
        address: ListenEndpoint,
        proxy_protocol: bool,
        tls: Vec<TlsCertificateAndPrivateKey>,
    ) -> Result<BoxFuture<'static, Result<()>>> {
        let certificate_and_key = tls
            .into_iter()
            .next()
            .context("SQL Server requires a TLS certificate and key")?;

        let tls_config = PostQuantumPreferringServerConfig::with_single_certificate(
            certificate_and_key,
            self.services
                .post_quantum_required_for_clients(Protocol::MsSql),
        )?;

        let listener = address
            .tcp_accept_stream()
            .await
            .context("accepting connection")?;
        let services = self.services;
        Ok(async move {
            accept_loop(
                "SQL Server connection",
                listener,
                proxy_protocol,
                services.login_protection.clone(),
                move |stream, remote_address, pre_auth| {
                    let tls_config = tls_config.clone();
                    let services = services.clone();
                    async move {
                        let stream = (|| {
                            let socket = Socket::from(stream.into_std()?);
                            let keepalive = TcpKeepalive::new()
                                .with_time(Duration::from_secs(60))
                                .with_interval(Duration::from_secs(10))
                                .with_retries(3);
                            socket.set_tcp_keepalive(&keepalive)?;
                            socket.set_tcp_nodelay(true)?;
                            tokio::net::TcpStream::from_std(socket.into())
                        })();

                        let stream = match stream {
                            Ok(stream) => stream,
                            Err(error) => {
                                warn!(%error, "Failed to set up an accepted connection");
                                return Ok(());
                            }
                        };

                        let (session_handle, mut abort_rx) = MsSqlSessionHandle::new();

                        let (server_handle, wrapped_stream) =
                            State::register_user_session_with_stream(
                                &services.state,
                                Protocol::MsSql,
                                UserSessionStateInit {
                                    remote_address: Some(remote_address),
                                    handle: Box::new(session_handle),
                                },
                                stream,
                                pre_auth,
                            )
                            .await?;

                        let session =
                            MsSqlSession::new(server_handle, services, remote_address).await;

                        let span = session.make_logging_span();
                        tokio::select! {
                            result = session.run(wrapped_stream, tls_config).instrument(span) => match result {
                                Ok(()) => info!("Session ended"),
                                Err(e) => error!(error=%e, "Session failed"),
                            },
                            _ = abort_rx.recv() => {
                                warn!("Session aborted by admin");
                            },
                        }

                        Ok(())
                    }
                },
            )
            .await;
            Ok(())
        }
        .boxed())
    }

    fn name(&self) -> &'static str {
        "SQL Server"
    }
}

impl Debug for MsSqlProtocolServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MsSqlProtocolServer").finish()
    }
}
