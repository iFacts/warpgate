use std::sync::Arc;

use poem::http::StatusCode;
use poem::web::websocket::{Message, WebSocket};
use poem::web::{Data, Path};
use poem::{IntoResponse, handler};
use tracing::{info, warn};
use uuid::Uuid;
use warpgate_common::UserSessionId;
use warpgate_common_http::SessionKeepalive;
use warpgate_common_http::auth::AuthenticatedRequestContext;
use warpgate_web_clients_common::{ClientManager, run_stream_loop};

use crate::manager::WebSqlClientManager;
use crate::protocol::ClientMessage;
use crate::session::Query;

#[handler]
pub async fn ws_handler(
    Path(session_id): Path<Uuid>,
    ctx: Data<&AuthenticatedRequestContext>,
    manager: Data<&Arc<WebSqlClientManager>>,
    session_keepalive: Option<Data<&SessionKeepalive>>,
    ws: WebSocket,
) -> poem::Result<impl IntoResponse> {
    let session = match ctx.auth.as_full_user() {
        Some(user) => {
            manager
                .lookup_user_session(UserSessionId(session_id), &user)
                .await
        }
        None => None,
    };
    let Some(session) = session else {
        return Err(poem::Error::from_string(
            "Session not found",
            StatusCode::NOT_FOUND,
        ));
    };

    session.cancel_disconnect_timer().await;

    let registry = ClientManager::clone(&manager);
    let session_keepalive = session_keepalive.map(|x| x.guard());

    Ok(ws.on_upgrade(move |socket| async move {
        session.replay_phase().await;

        let input_session = session.clone();
        run_stream_loop(
            &session,
            registry,
            socket,
            |msg| Message::Text(serde_json::to_string(msg).unwrap_or_default()),
            move |text| {
                let session = input_session.clone();
                async move {
                    match serde_json::from_str::<ClientMessage>(&text) {
                        Ok(ClientMessage::Query { id, sql }) => session.submit(Query { id, sql }),
                        Ok(ClientMessage::Cancel) => {
                            info!(session = %session.id(), "Cancel requested");
                            session.cancel_query();
                        }
                        Err(error) => warn!(%error, "Unparseable message from the browser"),
                    }
                }
            },
        )
        .await;

        drop(session_keepalive);
    }))
}
