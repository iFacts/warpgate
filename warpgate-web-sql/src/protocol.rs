use serde::{Deserialize, Serialize};
use warpgate_web_clients_common::{SessionPhase, Sheddable};

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientMessage {
    Query {
        id: u64,
        sql: String,
    },
    /// Stop the running query, if any
    Cancel,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerMessage {
    State(SessionPhase),
    ResultSet {
        query_id: u64,
        columns: Vec<String>,
        rows: Vec<Vec<Option<String>>>,
        /// More rows came back than are sent
        truncated: bool,
    },
    /// What SSMS shows in its Messages tab: PRINT output, errors, row counts
    Message {
        query_id: u64,
        text: String,
        is_error: bool,
    },
    QueryDone {
        query_id: u64,
        elapsed_ms: u64,
        had_errors: bool,
        cancelled: bool,
    },
    /// A non-fatal notice; the session ends through [`ServerMessage::State`] alone.
    Error {
        message: String,
    },
}

impl From<SessionPhase> for ServerMessage {
    fn from(phase: SessionPhase) -> Self {
        Self::State(phase)
    }
}

impl Sheddable for ServerMessage {
    /// Results are capped per query instead; a dropped result set would
    /// silently show the user less than the database returned
    fn is_droppable(&self) -> bool {
        false
    }
}
