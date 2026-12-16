use std::path::PathBuf;
use std::sync::Arc;

use poem::error::NotFoundError;
use poem::http::StatusCode;
use poem::session::Session;
use poem::web::{Data, Path as PoemPath};
use poem::{Body, Request, Response, handler};
use poem_openapi::param::Path;
use poem_openapi::payload::Json;
use poem_openapi::{ApiResponse, Object, OpenApi};
use warpgate_admin::api::cluster_proxy::{
    ReparseForwardedResponse, forwarded_error, parse_forwarded_body, proxy_or_serve,
    proxy_or_serve_streaming,
};
use warpgate_common::{TargetId, UserSessionId};
use warpgate_common_http::auth::AuthenticatedRequestContext;
use warpgate_common_http::logging::get_client_socket_addr;
use warpgate_web_desktop::WebDesktopClientManager;
use warpgate_web_desktop::drive::{self, DriveFile};

use crate::api::auth_scheme::AuthedSession;
use crate::api::common::web_client_session_owner;
use crate::api::web_clients::{
    CreateWebClientSessionResponse, DeleteWebClientSessionResponse, GetWebClientSessionResponse,
    create_web_client_session, delete_web_client_session, get_web_client_session,
};

pub struct Api;

#[derive(Object)]
struct CreateWebDesktopSessionBody {
    target_id: TargetId,
    /// Initial desktop resolution to request from the target, measured by the browser.
    /// Both must be present to take effect; otherwise a default is used.
    width: Option<u16>,
    height: Option<u16>,
}

#[OpenApi]
impl Api {
    #[oai(
        path = "/web-desktop/sessions",
        method = "post",
        operation_id = "create_web_desktop_session"
    )]
    async fn api_create_web_desktop_session(
        &self,
        req: &Request,
        session: &Session,
        ctx: AuthedSession,
        body: Json<CreateWebDesktopSessionBody>,
        manager: Data<&Arc<WebDesktopClientManager>>,
    ) -> poem::Result<CreateWebClientSessionResponse> {
        let remote_address = get_client_socket_addr(req, ctx.services()).await;
        create_web_client_session(&ctx, session, body.target_id, |authorization| {
            manager.create_session(
                ctx.services(),
                authorization,
                remote_address,
                body.width.zip(body.height),
            )
        })
        .await
    }

    #[oai(
        path = "/web-desktop/sessions/:session_id",
        method = "get",
        operation_id = "get_web_desktop_session"
    )]
    async fn api_get_web_desktop_session(
        &self,
        ctx: AuthedSession,
        req: &Request,
        Path(session_id): Path<UserSessionId>,
        manager: Data<&Arc<WebDesktopClientManager>>,
    ) -> poem::Result<GetWebClientSessionResponse> {
        get_web_client_session(&ctx, req, session_id, &manager).await
    }

    #[oai(
        path = "/web-desktop/sessions/:session_id",
        method = "delete",
        operation_id = "delete_web_desktop_session"
    )]
    async fn api_delete_web_desktop_session(
        &self,
        ctx: AuthedSession,
        req: &Request,
        Path(session_id): Path<UserSessionId>,
        manager: Data<&Arc<WebDesktopClientManager>>,
    ) -> poem::Result<DeleteWebClientSessionResponse> {
        delete_web_client_session(&ctx, req, session_id, &manager).await
    }

    /// Files on the session's shared drive. 404 when the session has no shared drive.
    #[oai(
        path = "/web-desktop/sessions/:session_id/files",
        method = "get",
        operation_id = "list_web_desktop_drive_files"
    )]
    async fn api_list_web_desktop_drive_files(
        &self,
        ctx: AuthedSession,
        req: &Request,
        Path(session_id): Path<UserSessionId>,
        manager: Data<&Arc<WebDesktopClientManager>>,
    ) -> poem::Result<ListDriveFilesResponse> {
        let owner = web_client_session_owner(&ctx, session_id).await?;
        proxy_or_serve(&ctx, req, owner, None::<&()>, || async {
            let Some(dir) = owned_drive(&ctx, session_id, &manager).await else {
                return Ok(ListDriveFilesResponse::NotFound);
            };
            let files = drive::list(&dir)
                .await
                .map_err(poem::error::InternalServerError)?;
            Ok(ListDriveFilesResponse::Ok(Json(files)))
        })
        .await
    }
}

#[derive(ApiResponse)]
enum ListDriveFilesResponse {
    #[oai(status = 200)]
    Ok(Json<Vec<DriveFile>>),
    #[oai(status = 404)]
    NotFound,
}

impl ReparseForwardedResponse for ListDriveFilesResponse {
    async fn reparse_forwarded_response(response: Response) -> poem::Result<Self> {
        match response.status() {
            StatusCode::OK => Ok(Self::Ok(Json(parse_forwarded_body(response).await?))),
            StatusCode::NOT_FOUND => Ok(Self::NotFound),
            _ => Err(forwarded_error(response).await),
        }
    }
}

/// The shared drive of `session_id`, if the caller owns that session and it has one.
async fn owned_drive(
    ctx: &AuthenticatedRequestContext,
    session_id: UserSessionId,
    manager: &WebDesktopClientManager,
) -> Option<PathBuf> {
    let user = ctx.auth.as_full_user()?;
    let session = manager.lookup_user_session(session_id, &user).await?;
    session.drive_dir().map(Into::into)
}

// Upload and download carry raw file bytes, so like recording downloads they are plain
// handlers outside the OpenAPI schema.

#[handler]
pub async fn download_drive_file(
    req: &Request,
    PoemPath((session_id, name)): PoemPath<(UserSessionId, String)>,
    ctx: Data<&AuthenticatedRequestContext>,
    manager: Data<&Arc<WebDesktopClientManager>>,
) -> poem::Result<Response> {
    let owner = web_client_session_owner(&ctx, session_id).await?;
    proxy_or_serve(&ctx, req, owner, None::<&()>, || async {
        let dir = owned_drive(&ctx, session_id, &manager)
            .await
            .ok_or(NotFoundError)?;
        drive::download(&dir, &name, session_id).await
    })
    .await
}

/// Exempt from the gateway's request body limit; [`drive::upload`] enforces the drive's.
#[handler]
pub async fn upload_drive_file(
    req: &Request,
    PoemPath((session_id, name)): PoemPath<(UserSessionId, String)>,
    ctx: Data<&AuthenticatedRequestContext>,
    manager: Data<&Arc<WebDesktopClientManager>>,
    body: Body,
) -> poem::Result<Response> {
    let owner = web_client_session_owner(&ctx, session_id).await?;
    proxy_or_serve_streaming(&ctx, req, owner, body, |body| async {
        let dir = owned_drive(&ctx, session_id, &manager)
            .await
            .ok_or(NotFoundError)?;
        drive::upload(&dir, &name, body, session_id).await
    })
    .await
}
