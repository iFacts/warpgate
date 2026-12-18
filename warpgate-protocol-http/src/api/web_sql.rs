use std::sync::Arc;

use poem::Request;
use poem::session::Session;
use poem::web::Data;
use poem_openapi::param::Path;
use poem_openapi::payload::Json;
use poem_openapi::{Object, OpenApi};
use warpgate_common::{TargetId, UserSessionId};
use warpgate_common_http::logging::get_client_socket_addr;
use warpgate_web_sql::WebSqlClientManager;

use crate::api::auth_scheme::AuthedSession;
use crate::api::web_clients::{
    CreateWebClientSessionResponse, DeleteWebClientSessionResponse, GetWebClientSessionResponse,
    create_web_client_session, delete_web_client_session, get_web_client_session,
};

pub struct Api;

#[derive(Object)]
struct CreateWebSqlSessionBody {
    target_id: TargetId,
}

#[OpenApi]
impl Api {
    #[oai(
        path = "/web-sql/sessions",
        method = "post",
        operation_id = "create_web_sql_session"
    )]
    async fn api_create_web_sql_session(
        &self,
        req: &Request,
        session: &Session,
        ctx: AuthedSession,
        body: Json<CreateWebSqlSessionBody>,
        manager: Data<&Arc<WebSqlClientManager>>,
    ) -> poem::Result<CreateWebClientSessionResponse> {
        let remote_address = get_client_socket_addr(req, ctx.services()).await;
        create_web_client_session(&ctx, session, body.target_id, |authorization| {
            manager.create_session(ctx.services(), authorization, remote_address)
        })
        .await
    }

    #[oai(
        path = "/web-sql/sessions/:session_id",
        method = "get",
        operation_id = "get_web_sql_session"
    )]
    async fn api_get_web_sql_session(
        &self,
        ctx: AuthedSession,
        req: &Request,
        Path(session_id): Path<UserSessionId>,
        manager: Data<&Arc<WebSqlClientManager>>,
    ) -> poem::Result<GetWebClientSessionResponse> {
        get_web_client_session(&ctx, req, session_id, &manager).await
    }

    #[oai(
        path = "/web-sql/sessions/:session_id",
        method = "delete",
        operation_id = "delete_web_sql_session"
    )]
    async fn api_delete_web_sql_session(
        &self,
        ctx: AuthedSession,
        req: &Request,
        Path(session_id): Path<UserSessionId>,
        manager: Data<&Arc<WebSqlClientManager>>,
    ) -> poem::Result<DeleteWebClientSessionResponse> {
        delete_web_client_session(&ctx, req, session_id, &manager).await
    }
}
