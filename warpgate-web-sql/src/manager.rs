use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Instant;

use futures::TryStreamExt;
use tiberius::{
    AuthMethod, Client, ColumnData, Config, EncryptionLevel, FromSql, QueryItem, QueryMessage,
};
use tokio::net::TcpStream;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio_util::compat::{Compat, TokioAsyncWriteCompatExt};
use tokio_util::sync::CancellationToken;
use tracing::{Instrument, debug, info, info_span};
use warpgate_common::helpers::username::fill_in_user;
use warpgate_common::{
    DatabaseTargetAuth, Protocol, TargetMsSqlOptions, UserFacingReason, UserSessionId,
    WarpgateError,
};
use warpgate_core::{
    AdmittedTarget, DATABASE_TARGET_CONNECT_TIMEOUT, Services, TargetAuthorization,
};
use warpgate_tls::TlsMode;
use warpgate_web_clients_common::{
    ClientManager, LiveSessionPhase, register_provisional_web_client_session,
    run_web_client_lifecycle,
};

use crate::protocol::ServerMessage;
use crate::session::{Query, WebSqlSession};

const MAX_SESSIONS_PER_USER: usize = 100;
/// Rows sent per result set; the rest is read and dropped
const MAX_ROWS: usize = 5000;
/// Longer values are cut, so one wide column can't fill memory
const MAX_CELL_BYTES: usize = 64 * 1024;
/// Output held per query until the browser takes it, also while it reconnects
const MAX_QUERY_BYTES: usize = 32 * 1024 * 1024;
/// Result sets and messages per query: a loop that prints would add one per turn
const MAX_QUERY_ITEMS: usize = 10_000;

/// What one query has sent so far, to stop at the limits above
#[derive(Default)]
struct Budget {
    bytes: usize,
    items: usize,
    omitted: usize,
}

impl Budget {
    /// Counts a result set or message. `false` if it is over a limit and dropped
    fn take_item(&mut self, bytes: usize) -> bool {
        if self.items >= MAX_QUERY_ITEMS || !self.take_bytes(bytes) {
            self.omitted += 1;
            return false;
        }
        self.items += 1;
        true
    }

    fn take_bytes(&mut self, bytes: usize) -> bool {
        if self.bytes + bytes > MAX_QUERY_BYTES {
            return false;
        }
        self.bytes += bytes;
        true
    }
}

#[derive(Default)]
pub struct WebSqlClientManager(ClientManager<WebSqlSession>);

impl std::ops::Deref for WebSqlClientManager {
    type Target = ClientManager<WebSqlSession>;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

#[derive(Debug, thiserror::Error)]
enum WebSqlError {
    #[error("connection: {0}")]
    Io(#[from] std::io::Error),
    #[error("SQL Server: {0}")]
    Tds(#[from] tiberius::error::Error),
    #[error("timed out connecting to the target")]
    Timeout,
    #[error("IAM role auth is not supported for SQL Server")]
    Unsupported,
    #[error("TLS is disabled for this target, but SQL Server targets need it")]
    TlsDisabled,
    #[error(transparent)]
    Warpgate(#[from] WarpgateError),
}

impl UserFacingReason for WebSqlError {
    fn user_facing_reason(&self) -> String {
        match self {
            Self::Warpgate(e) => e.user_facing_reason(),
            // The server's own text (e.g. "Login failed for user ...") helps the
            // admin fix the target and says nothing the target's owner doesn't know
            other => other.to_string(),
        }
    }
}

type TargetClient = Client<Compat<TcpStream>>;

impl WebSqlClientManager {
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn create_session(
        &self,
        services: &Services,
        authorization: TargetAuthorization,
        remote_address: Option<SocketAddr>,
    ) -> Result<UserSessionId, WarpgateError> {
        let authorization = authorization.narrow::<TargetMsSqlOptions>()?;
        let user_id = authorization.user_info().id;
        let target_name = authorization.target().name.clone();

        let cancel = CancellationToken::new();
        let server_handle = register_provisional_web_client_session(
            services,
            Protocol::MsSql,
            remote_address,
            &cancel,
        )
        .await?;
        let session_id = server_handle.lock().await.user_session_id();

        let (query_tx, query_rx) = tokio::sync::mpsc::unbounded_channel();
        let session = Arc::new(WebSqlSession::new(
            session_id,
            user_id,
            target_name,
            server_handle,
            cancel,
            query_tx,
        ));

        if let Err(error) = self
            .try_insert(session.clone(), MAX_SESSIONS_PER_USER)
            .await
        {
            session.abort();
            return Err(error);
        }
        // Reaped unless a client attaches; attaching cancels the timer.
        session.start_disconnect_timer(self.0.clone()).await;

        let registry = self.0.clone();
        let services = services.clone();
        tokio::spawn(
            async move {
                run_web_client_lifecycle(
                    &session,
                    registry,
                    &services,
                    authorization,
                    remote_address,
                    |admitted| run_target(&session, &services, admitted, query_rx),
                )
                .await;
            }
            .instrument(info_span!("WebSQL", session=%session_id)),
        );

        Ok(session_id)
    }
}

async fn run_target(
    session: &WebSqlSession,
    services: &Services,
    admitted: AdmittedTarget<TargetMsSqlOptions>,
    mut query_rx: UnboundedReceiver<Query>,
) -> Result<(), WebSqlError> {
    session.set_phase(LiveSessionPhase::Connecting).await;
    let mut client = tokio::time::timeout(
        DATABASE_TARGET_CONNECT_TIMEOUT,
        connect(
            admitted.options().clone(),
            &admitted.user_info().username,
            services,
        ),
    )
    .await
    .map_err(|_| WebSqlError::Timeout)??;
    info!(target_session=%admitted.id(), "Connected to target");
    session.set_phase(LiveSessionPhase::Connected).await;

    let cancel = session.cancellation();
    loop {
        let query = tokio::select! {
            () = cancel.cancelled() => break,
            query = query_rx.recv() => match query {
                Some(query) => query,
                None => break,
            },
        };
        let started = Instant::now();
        let mut had_errors = false;
        let mut cancelled = false;
        let mut budget = Budget::default();
        for (batch, repeat) in split_batches(&query.sql) {
            for _ in 0..repeat {
                info!(query = %batch, "Query");
                let outcome = tokio::select! {
                    () = cancel.cancelled() => return Ok(()),
                    () = session.cancel_requested() => None,
                    result = run_batch(session, &mut client, query.id, &batch, &mut budget) => Some(result),
                };
                match outcome {
                    Some(Ok(errors)) => had_errors |= errors,
                    // A server error leaves the connection usable and was already
                    // shown as a message; anything else ends the session
                    Some(Err(tiberius::error::Error::Server(_))) => had_errors = true,
                    Some(Err(e)) => return Err(e.into()),
                    None => {
                        // The batch's stream was dropped above, which frees the client
                        debug!("Sending attention to the target");
                        client.cancel_query().await?;
                        info!("Query cancelled");
                        session
                            .push(ServerMessage::Message {
                                query_id: query.id,
                                text: "Query was cancelled by user.".into(),
                                is_error: true,
                            })
                            .await;
                        cancelled = true;
                    }
                }
                if cancelled {
                    break;
                }
            }
            if cancelled {
                break;
            }
        }
        if budget.omitted > 0 {
            session
                .push(ServerMessage::Message {
                    query_id: query.id,
                    text: format!(
                        "({} more result sets and messages not shown: the query's output is over Warpgate's limit)",
                        budget.omitted
                    ),
                    is_error: false,
                })
                .await;
        }
        session
            .push(ServerMessage::QueryDone {
                query_id: query.id,
                elapsed_ms: started.elapsed().as_millis() as u64,
                had_errors,
                cancelled,
            })
            .await;
    }
    Ok(())
}

/// Splits a script on `GO` lines the way SSMS and sqlcmd do: the client, not
/// the server, knows `GO`. `GO 5` runs the batch above it five times.
/// shortcut: a `GO` line inside a multi-line string or block comment still
/// splits (SSMS doesn't); upgrade to a tokenizer if real scripts hit it
fn split_batches(sql: &str) -> Vec<(String, u32)> {
    let mut batches = vec![];
    let mut current = String::new();
    for line in sql.lines() {
        let words: Vec<&str> = line.split_whitespace().collect();
        let repeat = match words.as_slice() {
            [go] if go.eq_ignore_ascii_case("go") => Some(1),
            [go, n] if go.eq_ignore_ascii_case("go") => n.parse::<u32>().ok(),
            _ => None,
        };
        match repeat {
            Some(repeat) => {
                if !current.trim().is_empty() {
                    batches.push((std::mem::take(&mut current), repeat));
                }
                current.clear();
            }
            None => {
                current.push_str(line);
                current.push('\n');
            }
        }
    }
    if !current.trim().is_empty() {
        batches.push((current, 1));
    }
    batches
}

async fn connect(
    mut options: TargetMsSqlOptions,
    warpgate_username: &str,
    services: &Services,
) -> Result<TargetClient, WebSqlError> {
    let DatabaseTargetAuth::Password(auth) = &mut options.auth else {
        return Err(WebSqlError::Unsupported);
    };
    fill_in_user(&mut options.username, &mut auth.password, warpgate_username)?;
    let password = auth.password.resolve(&*services.secret_backends).await?;
    let mut config = Config::new();
    config.host(&options.host);
    config.port(options.port);
    config.authentication(AuthMethod::sql_server(
        &options.username,
        password.expose_secret(),
    ));
    config.application_name("Warpgate");
    // Like the SQL port: the whole connection is encrypted, or none is made.
    // `disabled` would send the password in the clear
    if options.tls.mode == TlsMode::Disabled {
        return Err(WebSqlError::TlsDisabled);
    }
    config.encryption(EncryptionLevel::Required);
    // shortcut: tiberius brings its own rustls setup, so Warpgate's TLS crypto
    // level (post-quantum policy) doesn't apply to this connection yet
    if !options.tls.verify {
        config.trust_cert();
    }
    if let Some(database) = &options.default_database_name {
        config.database(database);
    }

    let tcp = TcpStream::connect(config.get_addr()).await?;
    tcp.set_nodelay(true)?;
    Ok(Client::connect(config, tcp.compat_write()).await?)
}

/// Runs one batch, sending its result sets and messages in server order.
/// `Ok(true)` if the server reported errors but the batch ran to its end
async fn run_batch(
    session: &WebSqlSession,
    client: &mut TargetClient,
    query_id: u64,
    sql: &str,
    budget: &mut Budget,
) -> Result<bool, tiberius::error::Error> {
    let mut stream = client.simple_query_with_messages(sql).await?;
    // `None` also while the rows of a result set over the budget are skipped
    let mut current: Option<ServerMessage> = None;
    let mut had_errors = false;
    let result = loop {
        let item = match stream.try_next().await {
            Ok(Some(item)) => item,
            Ok(None) => break Ok(had_errors),
            Err(e) => break Err(e),
        };
        let message = match item {
            QueryItem::Metadata(meta) => {
                if let Some(done) = current.take() {
                    session.push(done).await;
                }
                let columns: Vec<String> =
                    meta.columns().iter().map(|c| c.name().to_owned()).collect();
                if budget.take_item(columns.iter().map(String::len).sum()) {
                    current = Some(ServerMessage::ResultSet {
                        query_id,
                        columns,
                        rows: vec![],
                        truncated: false,
                    });
                }
                continue;
            }
            QueryItem::Row(row) => {
                if let Some(ServerMessage::ResultSet {
                    rows, truncated, ..
                }) = &mut current
                    && !*truncated
                {
                    let cells: Vec<Option<String>> = row
                        .into_iter()
                        .map(|cell| format_cell(&cell).map(clip))
                        .collect();
                    let bytes = cells
                        .iter()
                        .map(|c| size_of::<Option<String>>() + c.as_ref().map_or(0, String::len))
                        .sum();
                    if rows.len() < MAX_ROWS && budget.take_bytes(bytes) {
                        rows.push(cells);
                    } else {
                        *truncated = true;
                    }
                }
                continue;
            }
            QueryItem::Done(rows) => ServerMessage::Message {
                query_id,
                text: format!("({rows} row{} affected)", if rows == 1 { "" } else { "s" }),
                is_error: false,
            },
            QueryItem::Message(m) => {
                had_errors |= m.is_error;
                if m.is_error {
                    info!(error = %m.message, number = m.number, "Query error");
                }
                ServerMessage::Message {
                    query_id,
                    text: format_message(&m),
                    is_error: m.is_error,
                }
            }
        };
        // A result set is complete once anything else follows it
        if let Some(done) = current.take() {
            session.push(done).await;
        }
        if let ServerMessage::Message { text, .. } = &message
            && budget.take_item(text.len())
        {
            session.push(message).await;
        }
    };
    if let Some(done) = current {
        session.push(done).await;
    }
    result
}

/// SSMS's wording: errors get a `Msg ...` header line, PRINT output is bare
fn format_message(m: &QueryMessage) -> String {
    if !m.is_error {
        return m.message.clone();
    }
    let procedure = if m.procedure.is_empty() {
        String::new()
    } else {
        format!(" Procedure {},", m.procedure)
    };
    format!(
        "Msg {}, Level {}, State {},{procedure} Line {}\n{}",
        m.number, m.class, m.state, m.line, m.message
    )
}

/// Cuts a value at [`MAX_CELL_BYTES`], with a marker so it doesn't pass for the whole value
fn clip(mut value: String) -> String {
    if value.len() > MAX_CELL_BYTES {
        let mut end = MAX_CELL_BYTES;
        while !value.is_char_boundary(end) {
            end -= 1;
        }
        value.truncate(end);
        value.push_str("… (cut by Warpgate)");
    }
    value
}

/// `09:05:00.123` like SSMS, where `time`'s Display gives `9:05:00.123`
fn format_time(t: time::Time) -> String {
    let mut out = format!("{:02}:{:02}:{:02}", t.hour(), t.minute(), t.second());
    if t.nanosecond() != 0 {
        let fraction = format!("{:09}", t.nanosecond());
        out.push('.');
        out.push_str(fraction.trim_end_matches('0'));
    }
    out
}

fn format_cell(data: &ColumnData<'static>) -> Option<String> {
    fn via<T: for<'a> FromSql<'a>>(
        data: &ColumnData<'static>,
        format: impl FnOnce(T) -> String,
    ) -> Option<String> {
        T::from_sql(data).ok().flatten().map(format)
    }
    match data {
        ColumnData::U8(v) => v.map(|v| v.to_string()),
        ColumnData::I16(v) => v.map(|v| v.to_string()),
        ColumnData::I32(v) => v.map(|v| v.to_string()),
        ColumnData::I64(v) => v.map(|v| v.to_string()),
        ColumnData::F32(v) => v.map(|v| v.to_string()),
        ColumnData::F64(v) => v.map(|v| v.to_string()),
        ColumnData::Bit(v) => v.map(|v| u8::from(v).to_string()),
        // shortcut: floats print Rust's shortest form, not SSMS's fixed digits
        ColumnData::String(v) => v.as_ref().map(|v| v.to_string()),
        ColumnData::Guid(v) => v.map(|v| v.to_string().to_uppercase()),
        ColumnData::Binary(v) => v.as_ref().map(|v| {
            // One byte over what fits, so `clip` still marks the cut
            let hex: String = v
                .iter()
                .take(MAX_CELL_BYTES / 2 + 1)
                .map(|b| format!("{b:02X}"))
                .collect();
            format!("0x{hex}")
        }),
        ColumnData::Numeric(v) => v.map(|v| v.to_string()),
        ColumnData::Xml(v) => v.as_ref().map(|v| v.to_string()),
        ColumnData::DateTime(_) | ColumnData::SmallDateTime(_) | ColumnData::DateTime2(_) => {
            via(data, |v: time::PrimitiveDateTime| {
                format!("{} {}", v.date(), format_time(v.time()))
            })
        }
        ColumnData::Date(_) => via(data, |v: time::Date| v.to_string()),
        ColumnData::Time(_) => via(data, format_time),
        ColumnData::DateTimeOffset(_) => via(data, |v: time::OffsetDateTime| {
            let offset = v.offset();
            format!(
                "{} {} {}{:02}:{:02}",
                v.date(),
                format_time(v.time()),
                if offset.is_negative() { '-' } else { '+' },
                offset.whole_hours().unsigned_abs(),
                offset.minutes_past_hour().unsigned_abs()
            )
        }),
    }
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;

    use super::*;

    #[test]
    fn times_are_zero_padded_and_trimmed() {
        let t = |h, m, s, n| format_time(time::Time::from_hms_nano(h, m, s, n).unwrap());
        assert_eq!(t(9, 5, 0, 0), "09:05:00");
        assert_eq!(t(9, 5, 0, 390_000_000), "09:05:00.39");
        assert_eq!(t(23, 59, 59, 1), "23:59:59.000000001");
    }

    #[test]
    fn scripts_split_on_go_lines() {
        let batches = |sql| split_batches(sql);
        assert_eq!(batches("select 1"), [("select 1\n".to_owned(), 1)]);
        assert_eq!(
            batches("create table t (a int)\nGO\n  go 3 \ninsert t values (1)\ngo"),
            [
                ("create table t (a int)\n".to_owned(), 1),
                ("insert t values (1)\n".to_owned(), 1),
            ]
        );
        assert_eq!(
            batches("insert t values (1)\nGO 3"),
            [("insert t values (1)\n".to_owned(), 3)]
        );
        // Only a whole line is a separator
        assert_eq!(
            batches("select 'go' as go\ngoto_label:"),
            [("select 'go' as go\ngoto_label:\n".to_owned(), 1)]
        );
        assert!(batches("GO\n\nGO").is_empty());
    }

    #[test]
    fn messages_are_worded_like_ssms() {
        let message = |is_error, procedure: &str| QueryMessage {
            number: 50000,
            state: 1,
            class: 16,
            line: 3,
            procedure: procedure.into(),
            message: "boom".into(),
            is_error,
        };
        assert_eq!(format_message(&message(false, "")), "boom");
        assert_eq!(
            format_message(&message(true, "")),
            "Msg 50000, Level 16, State 1, Line 3\nboom"
        );
        assert_eq!(
            format_message(&message(true, "p")),
            "Msg 50000, Level 16, State 1, Procedure p, Line 3\nboom"
        );
    }

    #[test]
    fn output_is_held_to_its_limits() {
        let long = "é".repeat(MAX_CELL_BYTES);
        let clipped = clip(long);
        assert!(clipped.len() <= MAX_CELL_BYTES + 30);
        assert!(clipped.ends_with("(cut by Warpgate)"));
        assert_eq!(clip("x".into()), "x");
        let binary = format_cell(&ColumnData::Binary(Some(Cow::Owned(vec![
            0;
            MAX_CELL_BYTES
        ]))))
        .map(clip)
        .unwrap();
        assert!(binary.ends_with("(cut by Warpgate)"));

        let mut budget = Budget::default();
        assert!((0..MAX_QUERY_ITEMS).all(|_| budget.take_item(1)));
        assert!(!budget.take_item(1));
        assert_eq!(budget.omitted, 1);
        let mut budget = Budget::default();
        assert!(budget.take_bytes(MAX_QUERY_BYTES));
        assert!(!budget.take_bytes(1));
    }

    #[test]
    fn cells_format_like_ssms() {
        assert_eq!(format_cell(&ColumnData::I32(None)), None);
        assert_eq!(
            format_cell(&ColumnData::Bit(Some(true))).as_deref(),
            Some("1")
        );
        assert_eq!(
            format_cell(&ColumnData::Binary(Some(Cow::Owned(vec![0x0A, 0xFF])))).as_deref(),
            Some("0x0AFF")
        );
        assert_eq!(
            format_cell(&ColumnData::String(Some(Cow::Borrowed("x")))).as_deref(),
            Some("x")
        );
    }
}
