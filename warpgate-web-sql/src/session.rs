use std::sync::Arc;

use tokio::sync::futures::Notified;
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::{Mutex, Notify};
use tokio_util::sync::CancellationToken;
use warpgate_common::{UserId, UserSessionId};
use warpgate_core::WarpgateServerHandle;
use warpgate_db_entities::Target::TargetKind;
use warpgate_web_clients_common::{ManagedSession, WebSession};

use crate::protocol::ServerMessage;

const OUTPUT_BUFFER_CAPACITY: usize = 64;

pub struct Query {
    pub id: u64,
    pub sql: String,
}

pub struct WebSqlSession {
    core: WebSession<ServerMessage>,
    query_tx: UnboundedSender<Query>,
    cancel_query: Notify,
}

impl WebSqlSession {
    pub fn new(
        id: UserSessionId,
        user_id: UserId,
        target_name: String,
        server_handle: Arc<Mutex<WarpgateServerHandle>>,
        cancel: CancellationToken,
        query_tx: UnboundedSender<Query>,
    ) -> Self {
        Self {
            core: WebSession::new(
                id,
                user_id,
                target_name,
                TargetKind::MsSql,
                server_handle,
                cancel,
                OUTPUT_BUFFER_CAPACITY,
                OUTPUT_BUFFER_CAPACITY,
            ),
            query_tx,
            cancel_query: Notify::new(),
        }
    }

    /// Queued until the target is connected; run one at a time
    pub fn submit(&self, query: Query) {
        let _ = self.query_tx.send(query);
    }

    /// Cancels the query running now. `notify_waiters` keeps no permit, so a
    /// cancel that arrives between queries doesn't hit the next one
    pub fn cancel_query(&self) {
        self.cancel_query.notify_waiters();
    }

    pub fn cancel_requested(&self) -> Notified<'_> {
        self.cancel_query.notified()
    }
}

impl std::ops::Deref for WebSqlSession {
    type Target = WebSession<ServerMessage>;
    fn deref(&self) -> &Self::Target {
        &self.core
    }
}

impl ManagedSession for WebSqlSession {
    fn id(&self) -> UserSessionId {
        self.core.id()
    }

    fn user_id(&self) -> UserId {
        self.core.user_id()
    }

    fn on_removed(&self) {
        self.core.abort();
    }
}
