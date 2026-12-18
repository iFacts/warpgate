use std::sync::Arc;

use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;
use tracing::info;
use warpgate_common::helpers::username::fill_in_user;
use warpgate_common::{DatabaseTargetAuth, SecretResolver, TargetMsSqlOptions};
use warpgate_core::{AdmittedTarget, DATABASE_TARGET_CONNECT_TIMEOUT};
use warpgate_tls::{TlsMode, configure_tls_connector};

use crate::error::MsSqlError;
use crate::tds::{
    self, ENCRYPT_NOT_SUP, ENCRYPT_ON, Login7, PKT_LOGIN7, PKT_PRELOGIN, PKT_RESPONSE,
    PreloginTlsWrapper,
};

pub type TargetStream = TlsStream<PreloginTlsWrapper<TcpStream>>;

/// Logs on to the target as its configured account. Returns the connection
/// and the target's login response, which the client receives as its own
pub async fn connect(
    admitted: &AdmittedTarget<TargetMsSqlOptions>,
    client_login: &Login7,
    secrets: &dyn SecretResolver,
) -> Result<(TargetStream, Vec<u8>), MsSqlError> {
    tokio::time::timeout(
        DATABASE_TARGET_CONNECT_TIMEOUT,
        connect_unbounded(admitted, client_login, secrets),
    )
    .await
    .map_err(|_| std::io::Error::from(std::io::ErrorKind::TimedOut))?
}

async fn connect_unbounded(
    admitted: &AdmittedTarget<TargetMsSqlOptions>,
    client_login: &Login7,
    secrets: &dyn SecretResolver,
) -> Result<(TargetStream, Vec<u8>), MsSqlError> {
    let mut target = admitted.specific_target().options().clone();
    let DatabaseTargetAuth::Password(auth) = &mut target.auth else {
        return Err(MsSqlError::Protocol(
            "IAM role auth is not supported for SQL Server".into(),
        ));
    };
    fill_in_user(
        &mut target.username,
        &mut auth.password,
        &admitted.user_info().username,
    )?;
    // The connection is always encrypted (see below): refuse rather than
    // silently ignore a target set to no TLS. The browser editor does the same
    if target.tls.mode == TlsMode::Disabled {
        return Err(MsSqlError::TlsDisabled);
    }
    let mut stream = TcpStream::connect((target.host.as_str(), target.port)).await?;
    stream.set_nodelay(true)?;

    tds::write_message(
        &mut stream,
        PKT_PRELOGIN,
        &tds::encode_prelogin(&[
            (tds::PRELOGIN_VERSION, vec![0; 6]),
            (tds::PRELOGIN_ENCRYPTION, vec![ENCRYPT_ON]),
            (tds::PRELOGIN_INSTOPT, vec![0]),
            (tds::PRELOGIN_THREADID, vec![0; 4]),
            (tds::PRELOGIN_MARS, vec![0]),
        ]),
    )
    .await?;
    let Some((PKT_RESPONSE, response)) = tds::read_message(&mut stream).await? else {
        return Err(MsSqlError::Protocol("no PRELOGIN response".into()));
    };
    let options = tds::parse_prelogin(&response)?;
    // shortcut: always encrypts the whole target connection; servers that only
    // encrypt the login (or not at all) are refused. Add if a target needs it
    if tds::prelogin_option(&options, tds::PRELOGIN_ENCRYPTION)
        .and_then(<[u8]>::first)
        .is_none_or(|e| *e == ENCRYPT_NOT_SUP)
    {
        return Err(MsSqlError::TlsNotSupported);
    }

    let tls_config = Arc::new(configure_tls_connector(
        !target.tls.verify,
        false,
        None,
        target.tls.crypto_level,
    )?);
    let server_name = target
        .host
        .clone()
        .try_into()
        .map_err(|_| MsSqlError::InvalidDomainName)?;
    let mut stream = TlsConnector::from(tls_config)
        .connect(server_name, PreloginTlsWrapper::new(stream))
        .await?;
    stream.get_mut().0.handshake_done();
    info!("Target connection upgraded to TLS");

    let password = auth.password.resolve(secrets).await?;
    let database = Some(client_login.database())
        .filter(|d| !d.is_empty())
        .or_else(|| target.default_database_name.clone());
    let login = client_login.rewrite(
        &target.username,
        password.expose_secret(),
        database.as_deref(),
        &target.host,
    );
    tds::write_message(&mut stream, PKT_LOGIN7, &login).await?;

    let Some((PKT_RESPONSE, response)) = tds::read_message(&mut stream).await? else {
        return Err(MsSqlError::Protocol("no login response".into()));
    };
    tds::check_login_response(&response).map_err(MsSqlError::TargetLoginFailed)?;
    info!("Authenticated at target");
    Ok((stream, response))
}
