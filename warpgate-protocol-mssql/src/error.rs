use warpgate_common::WarpgateError;
use warpgate_tls::RustlsSetupError;

#[derive(thiserror::Error, Debug)]
pub enum MsSqlError {
    #[error("protocol error: {0}")]
    Protocol(String),
    #[error("sudden disconnection")]
    Eof,
    #[error("target doesn't offer TLS")]
    TlsNotSupported,
    #[error("TLS is disabled for this target, but SQL Server targets need it")]
    TlsDisabled,
    #[error("target refused the login: {0}")]
    TargetLoginFailed(String),
    #[error("TLS setup failed: {0}")]
    TlsSetup(#[from] RustlsSetupError),
    #[error("invalid domain name")]
    InvalidDomainName,
    #[error("I/O: {0}")]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Warpgate(#[from] WarpgateError),
}
