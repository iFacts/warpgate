use std::net::SocketAddr;
use std::sync::Arc;

use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::sync::Mutex;
use tokio_rustls::server::TlsStream;
use tracing::{debug, info, info_span, warn};
use url::Url;
use warpgate_common::auth::{AuthSelector, redacted_selector};
use warpgate_common::{Protocol, Secret, TargetMsSqlOptions, UserSessionId};
use warpgate_common_http::ext::construct_external_url;
use warpgate_core::{
    AdmittedTarget, ApprovedTarget, AuthOkPermit, DbAuthTransport, Services, WarpgateServerHandle,
    run_db_authorization,
};
use warpgate_tls::PostQuantumPreferringServerConfig;

use crate::client;
use crate::error::MsSqlError;
use crate::tds::{
    self, ENCRYPT_NOT_SUP, ENCRYPT_ON, ENCRYPT_REQ, Login7, PKT_LOGIN7, PKT_PRELOGIN, PKT_RESPONSE,
    PKT_RPC, PKT_SQL_BATCH, PreloginTlsWrapper,
};

/// Logged SQL is cut off here
const MAX_LOGGED_QUERY_BYTES: usize = 64 * 1024;

pub struct MsSqlSession<S: AsyncRead + AsyncWrite + Send + Unpin> {
    stream: Option<TlsStream<PreloginTlsWrapper<S>>>,
    /// The password from LOGIN7, handed to the auth flow once
    password: Option<Secret<String>>,
    username: Option<String>,
    server_handle: Arc<Mutex<WarpgateServerHandle>>,
    id: UserSessionId,
    services: Services,
    remote_address: SocketAddr,
}

impl<S: AsyncRead + AsyncWrite + Send + Unpin> MsSqlSession<S> {
    fn client(&mut self) -> Result<&mut TlsStream<PreloginTlsWrapper<S>>, MsSqlError> {
        self.stream.as_mut().ok_or(MsSqlError::Eof)
    }

    async fn send_error(&mut self, number: i32, message: &str) -> Result<(), MsSqlError> {
        let payload = tds::error_response(number, 14, message);
        tds::write_message(self.client()?, PKT_RESPONSE, &payload).await?;
        Ok(())
    }
}

impl<S: AsyncRead + AsyncWrite + Send + Unpin> DbAuthTransport for MsSqlSession<S> {
    type Error = MsSqlError;

    const PROTOCOL: Protocol = Protocol::MsSql;
    // shortcut: a login response can't show a link and then wait, so web
    // approval (and thus MFA enforcement) denies. Upgrade before prod: prod
    // has mfa_enforcement=Require
    const SUPPORTS_WEB_APPROVAL: bool = false;

    async fn prompt_password(&mut self) -> Result<Option<Secret<String>>, MsSqlError> {
        Ok(self.password.take())
    }

    /// The client gets the target's own LOGINACK once the target accepts
    async fn send_auth_ok(&mut self, _permit: AuthOkPermit) -> Result<(), MsSqlError> {
        Ok(())
    }

    async fn external_url(&mut self) -> Result<Url, MsSqlError> {
        Ok(construct_external_url(None, &*self.services.config.lock().await, None).await?)
    }

    async fn send_web_approval_prompt(
        &mut self,
        _url: &Url,
        _identification_string: &str,
    ) -> Result<bool, MsSqlError> {
        Ok(false)
    }

    async fn send_denied(&mut self) -> Result<(), MsSqlError> {
        let username = self.username.clone().unwrap_or_default();
        self.send_error(18456, &format!("Login failed for user '{username}'"))
            .await
    }
}

impl<S: AsyncRead + AsyncWrite + Send + Unpin> MsSqlSession<S> {
    pub async fn new(
        server_handle: Arc<Mutex<WarpgateServerHandle>>,
        services: Services,
        remote_address: SocketAddr,
    ) -> Self {
        let id = server_handle.lock().await.user_session_id();
        Self {
            stream: None,
            password: None,
            username: None,
            server_handle,
            id,
            services,
            remote_address,
        }
    }

    pub fn make_logging_span(&self) -> tracing::Span {
        let client_ip = self.remote_address.ip().to_string();
        info_span!("SQL Server", session=%self.id, %client_ip)
    }

    pub async fn run(
        mut self,
        mut stream: S,
        tls_config: PostQuantumPreferringServerConfig,
    ) -> Result<(), MsSqlError> {
        let Some((PKT_PRELOGIN, prelogin)) = tds::read_message(&mut stream).await? else {
            // shortcut: TDS 8 (strict, TLS first) clients land here. Add by
            // peeking for a TLS ClientHello if SSMS users want strict mode
            return Err(MsSqlError::Protocol("expected PRELOGIN".into()));
        };
        let options = tds::parse_prelogin(&prelogin)?;
        let client_encryption = tds::prelogin_option(&options, tds::PRELOGIN_ENCRYPTION)
            .and_then(<[u8]>::first)
            .copied()
            .unwrap_or(ENCRYPT_NOT_SUP);
        if client_encryption == ENCRYPT_NOT_SUP {
            warn!("Client can't encrypt, refusing");
            return Ok(());
        }
        // REQ makes a client that only wanted the login encrypted encrypt it all
        let encryption = if client_encryption == ENCRYPT_ON {
            ENCRYPT_ON
        } else {
            ENCRYPT_REQ
        };
        tds::write_message(
            &mut stream,
            PKT_RESPONSE,
            &tds::encode_prelogin(&[
                // SQL Server 2022; clients take the real version from LOGINACK
                (tds::PRELOGIN_VERSION, vec![16, 0, 0x03, 0xE8, 0, 0]),
                (tds::PRELOGIN_ENCRYPTION, vec![encryption]),
                (tds::PRELOGIN_INSTOPT, vec![0]),
                (tds::PRELOGIN_THREADID, vec![]),
                (tds::PRELOGIN_MARS, vec![0]),
            ]),
        )
        .await?;

        let mut tls = tls_config.accept(PreloginTlsWrapper::new(stream)).await?;
        tls.get_mut().0.handshake_done();
        debug!("TLS setup complete");
        self.stream = Some(tls);

        let Some((PKT_LOGIN7, login)) = tds::read_message(self.client()?).await? else {
            return Err(MsSqlError::Protocol("expected LOGIN7".into()));
        };
        let login = Login7::parse(login)?;
        if login.uses_integrated_auth() {
            self.send_error(
                18452,
                "Warpgate only supports SQL Server authentication, not Windows authentication.",
            )
            .await?;
            return Ok(());
        }

        let username = login.username();
        self.username = Some(redacted_selector(&username).to_owned());
        self.password = Some(Secret::new(login.password()));
        info!(username = ?self.username, "LOGIN7 received");

        let services = self.services.clone();
        let (id, remote_ip) = (self.id, self.remote_address.ip());
        let Some(approved) = run_db_authorization(
            &mut self,
            &services,
            id,
            AuthSelector::from(&username),
            remote_ip,
        )
        .await?
        else {
            return Ok(());
        };
        self.run_authorized(login, approved).await
    }

    async fn run_authorized(
        mut self,
        login: Login7,
        approved: ApprovedTarget,
    ) -> Result<(), MsSqlError> {
        let target_name = approved.target().name.clone();
        let Ok(approved) = approved.narrow::<TargetMsSqlOptions>() else {
            warn!("Selected target is not a SQL Server target");
            self.send_error(18456, &format!("Warpgate target {target_name} not found"))
                .await?;
            return Ok(());
        };
        let admitted = self
            .server_handle
            .lock()
            .await
            .register_approved_target_session(approved)
            .await?;
        self.run_admitted(login, admitted).await
    }

    async fn run_admitted(
        mut self,
        login: Login7,
        admitted: AdmittedTarget<TargetMsSqlOptions>,
    ) -> Result<(), MsSqlError> {
        let (target, login_response) =
            match client::connect(&admitted, &login, &*self.services.secret_backends).await {
                Ok(x) => x,
                Err(error) => {
                    self.send_error(18456, "Warpgate target connection failed")
                        .await?;
                    return Err(error);
                }
            };
        let mut client = self.stream.take().ok_or(MsSqlError::Eof)?;
        tds::write_message(&mut client, PKT_RESPONSE, &login_response).await?;

        // shortcut: no idle timeout yet (Postgres has one)
        let (mut client_rx, client_tx) = tokio::io::split(client);
        let (mut target_rx, mut target_tx) = tokio::io::split(target);
        let mut client_tx = client_tx;

        let client_to_target = async {
            let mut query: Option<(u8, Vec<u8>)> = None;
            while let Some(packet) = tds::read_packet(&mut client_rx).await? {
                // One write per packet: SQL Server drops the connection when a
                // packet arrives split over two TLS records
                target_tx
                    .write_all(&[&packet.header[..], &packet.payload].concat())
                    .await?;
                target_tx.flush().await?;
                let (ty, text) = query.get_or_insert_with(|| (packet.ty(), vec![]));
                if matches!(*ty, PKT_SQL_BATCH | PKT_RPC) && text.len() < MAX_LOGGED_QUERY_BYTES {
                    text.extend_from_slice(&packet.payload);
                }
                if packet.is_last()
                    && let Some((ty, payload)) = query.take()
                {
                    log_client_message(ty, &payload);
                }
            }
            Ok::<_, MsSqlError>(())
        };
        let target_to_client = async {
            tokio::io::copy(&mut target_rx, &mut client_tx).await?;
            Ok::<_, MsSqlError>(())
        };
        tokio::select! {
            r = client_to_target => r.inspect_err(|error| warn!(%error, "Client to target relay failed")),
            r = target_to_client => r.inspect_err(|error| warn!(%error, "Target to client relay failed")),
        }
    }
}

fn log_client_message(ty: u8, payload: &[u8]) {
    match ty {
        PKT_SQL_BATCH => {
            if let Some(query) = tds::sql_batch_text(payload) {
                info!(%query, "Query");
            }
        }
        // shortcut: only logs that an RPC (e.g. sp_executesql) ran, not its SQL.
        // Parsing its parameters needs the TDS type system
        PKT_RPC => info!("RPC call"),
        _ => debug!(packet_type = ty, "C->S message"),
    }
}
