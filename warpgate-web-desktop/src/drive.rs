//! Shared drive of browser RDP sessions: a private folder per session, redirected to the
//! target (see [`warpgate_protocol_rdp::drive`]) and reachable from the browser for upload
//! and download. Enabled by the `web_desktop_drive_enabled` parameter.

use std::path::{Path, PathBuf};

use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use poem::error::NotFoundError;
use poem::http::{StatusCode, header};
use poem::{Body, Response};
use poem_openapi::Object;
use sea_orm::EntityTrait;
use tokio::io::AsyncReadExt;
use tracing::{info, warn};
use uuid::Uuid;
use warpgate_common::UserSessionId;
use warpgate_core::Services;
use warpgate_db_entities::UserSession;
use warpgate_protocol_rdp::drive::disk_usage;

/// The most one session's drive may hold, counting browser uploads and target writes.
// shortcut: fixed; make it a parameter if 4 GiB turns out wrong for someone.
pub const MAX_DRIVE_BYTES: u64 = 4 * 1024 * 1024 * 1024;

#[derive(Object)]
pub struct DriveFile {
    pub name: String,
    pub size: u64,
}

/// Holds one folder per session, named after the session ID.
fn drives_root(services: &Services) -> PathBuf {
    services
        .global_params
        .paths_relative_to()
        .join("data/web-desktop-drives")
}

/// Creates the session's drive folder, readable only by Warpgate.
pub async fn create(services: &Services, session_id: UserSessionId) -> std::io::Result<PathBuf> {
    let path = drives_root(services).join(session_id.to_string());
    let mut builder = tokio::fs::DirBuilder::new();
    builder.recursive(true).mode(0o700);
    builder.create(&path).await?;
    Ok(path)
}

/// Removes drive folders whose session has ended or is gone: those of sessions cut off by a
/// crash or restart. Folders of live sessions stay, so nodes may share the directory.
pub async fn remove_orphaned(services: &Services) -> anyhow::Result<()> {
    let root = drives_root(services);
    let mut entries = match tokio::fs::read_dir(&root).await {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    while let Some(entry) = entries.next_entry().await? {
        let Some(id) = entry
            .file_name()
            .to_str()
            .and_then(|n| Uuid::parse_str(n).ok())
        else {
            continue;
        };
        let session = UserSession::Entity::find_by_id(UserSessionId(id))
            .one(&services.db)
            .await?;
        if session.is_none_or(|session| session.ended.is_some()) {
            info!(session = %id, "Removing the shared drive of an ended session");
            tokio::fs::remove_dir_all(entry.path()).await?;
        }
    }
    Ok(())
}

/// A name for a file directly inside the drive: one plain path component.
pub fn file_name(name: &str) -> Option<&str> {
    let valid = !name.is_empty()
        && name != "."
        && name != ".."
        && name.len() <= 255
        && !name.contains(['/', '\\', '\0']);
    valid.then_some(name)
}

/// Regular files at the top of the drive. Folders the target creates are not listed.
pub async fn list(dir: &Path) -> std::io::Result<Vec<DriveFile>> {
    let mut files = Vec::new();
    let mut entries = tokio::fs::read_dir(dir).await?;
    while let Some(entry) = entries.next_entry().await? {
        // DirEntry::metadata does not follow symlinks, so a link is never listed.
        let Ok(meta) = entry.metadata().await else {
            continue;
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        if meta.is_file() && !name.starts_with(UPLOAD_PREFIX) {
            files.push(DriveFile {
                name,
                size: meta.len(),
            });
        }
    }
    files.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(files)
}

/// Uploads in progress are written under this prefix, then renamed.
const UPLOAD_PREFIX: &str = ".warpgate-upload-";

/// Writes `body` to the drive as `name`, within [`MAX_DRIVE_BYTES`].
pub async fn upload(
    dir: &Path,
    name: &str,
    body: Body,
    session_id: UserSessionId,
) -> poem::Result<Response> {
    upload_within(dir, name, body, session_id, MAX_DRIVE_BYTES).await
}

async fn upload_within(
    dir: &Path,
    name: &str,
    body: Body,
    session_id: UserSessionId,
    max_bytes: u64,
) -> poem::Result<Response> {
    let name = file_name(name)
        .ok_or_else(|| poem::Error::from_string("Invalid file name", StatusCode::BAD_REQUEST))?;
    let used = {
        let dir = dir.to_owned();
        tokio::task::spawn_blocking(move || disk_usage(&dir))
            .await
            .map_err(poem::error::InternalServerError)?
            .map_err(poem::error::InternalServerError)?
    };
    let room = max_bytes.saturating_sub(used);
    // Written under a temporary name and renamed, so the target never sees half a file
    // under its real name, and a failed upload leaves nothing behind.
    let partial = dir.join(format!("{UPLOAD_PREFIX}{}", Uuid::new_v4()));
    let result = async {
        let mut file = tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&partial)
            .await?;
        let written =
            tokio::io::copy(&mut body.into_async_read().take(room + 1), &mut file).await?;
        if written > room {
            return Ok(None);
        }
        file.sync_all().await?;
        tokio::fs::rename(&partial, dir.join(name)).await?;
        Ok::<_, std::io::Error>(Some(written))
    }
    .await;
    match result {
        Ok(Some(bytes)) => {
            info!(session = %session_id, file = name, bytes, "Uploaded a file to the shared drive");
            Ok(StatusCode::CREATED.into())
        }
        Ok(None) => {
            let _ = tokio::fs::remove_file(&partial).await;
            Err(poem::Error::from_string(
                format!(
                    "The shared drive is full: it holds at most {} MiB",
                    max_bytes >> 20
                ),
                StatusCode::PAYLOAD_TOO_LARGE,
            ))
        }
        Err(error) => {
            let _ = tokio::fs::remove_file(&partial).await;
            warn!(session = %session_id, %error, "Shared drive upload failed");
            Err(poem::error::InternalServerError(error))
        }
    }
}

pub async fn download(dir: &Path, name: &str, session_id: UserSessionId) -> poem::Result<Response> {
    let name = file_name(name).ok_or(NotFoundError)?;
    let path = dir.join(name);
    let meta = tokio::fs::symlink_metadata(&path)
        .await
        .map_err(|_| NotFoundError)?;
    if !meta.is_file() {
        return Err(NotFoundError.into());
    }
    let file = tokio::fs::File::open(&path)
        .await
        .map_err(|_| NotFoundError)?;
    info!(session = %session_id, file = name, bytes = meta.len(), "Downloaded a file from the shared drive");
    Ok(Response::builder()
        .content_type("application/octet-stream")
        .header(
            header::CONTENT_DISPOSITION,
            format!(
                "attachment; filename*=UTF-8''{}",
                utf8_percent_encode(name, NON_ALPHANUMERIC)
            ),
        )
        .header(header::CONTENT_LENGTH, meta.len())
        .body(Body::from_async_read(file)))
}

/// Logs what is left on the drive, then deletes it.
pub async fn remove(dir: &Path) {
    match list(dir).await {
        Ok(files) if !files.is_empty() => {
            let names: Vec<_> = files.iter().map(|f| f.name.as_str()).collect();
            info!(
                files = names.join(", "),
                "Deleting the shared drive with the files left on it"
            );
        }
        _ => {}
    }
    if let Err(error) = tokio::fs::remove_dir_all(dir).await {
        warn!(%error, "Failed to delete the shared drive");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_names_stay_inside_the_drive() {
        for ok in ["setup.msi", "backup 2026.bak", ".env", "åäö.txt"] {
            assert!(file_name(ok).is_some(), "{ok}");
        }
        let long = "a".repeat(256);
        for bad in ["", ".", "..", "a/b", "..\\x", "a\0b", long.as_str()] {
            assert!(file_name(bad).is_none(), "{bad:?}");
        }
    }

    #[tokio::test]
    async fn an_upload_past_the_limit_leaves_nothing_behind() {
        let dir = tempfile::tempdir().unwrap();
        let id = UserSessionId(Uuid::new_v4());
        let max = 1 << 20;
        upload_within(
            dir.path(),
            "small.bin",
            Body::from(vec![1u8; 1000]),
            id,
            max,
        )
        .await
        .unwrap();
        let err = upload_within(
            dir.path(),
            "huge.bin",
            Body::from(vec![0u8; 1 << 20]),
            id,
            max,
        )
        .await
        .unwrap_err();
        assert_eq!(err.status(), StatusCode::PAYLOAD_TOO_LARGE);
        let names: Vec<_> = list(dir.path())
            .await
            .unwrap()
            .into_iter()
            .map(|f| f.name)
            .collect();
        assert_eq!(names, ["small.bin"]);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}
