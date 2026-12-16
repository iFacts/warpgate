//! Shared drive: a local folder redirected to the target over RDPDR (MS-RDPEFS).
//!
//! IronRDP's native backend serves the target's file requests and keeps every path below
//! the folder. [`LimitedDriveBackend`] wraps it to cap the folder's size and to log the
//! files the target writes.

use std::collections::HashMap;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use ironrdp_core::impl_as_any;
use ironrdp_pdu::PduResult;
use ironrdp_rdpdr::pdu::RdpdrPdu;
use ironrdp_rdpdr::pdu::efs::{
    AnyIoCtlCode, DecodedDeviceControlRequest, DeviceControlRequest, DeviceIoRequest,
    DeviceIoResponse, DeviceWriteResponse, NtStatus, PrinterIoRequest,
    ServerDeviceAnnounceResponse, ServerDriveIoRequest,
};
use ironrdp_rdpdr::pdu::esc::{ScardCall, ScardIoCtlCode};
use ironrdp_rdpdr::pdu::esp::PortIoRequest;
use ironrdp_rdpdr::{Rdpdr, RdpdrBackend};
use ironrdp_rdpdr_native::backend::NixRdpdrBackend;
use ironrdp_svc::SvcMessage;
use tracing::{info, warn};

/// A folder to redirect to the target, and the most it may hold.
#[derive(Debug, Clone)]
pub struct SharedDrive {
    pub path: PathBuf,
    pub max_bytes: u64,
}

/// Disk space taken by everything below `path`, without following symlinks.
///
/// Counts allocated blocks rather than file lengths: Windows extends a file to its final
/// length before copying into it, which on Linux makes a sparse file that takes no space yet.
pub fn disk_usage(path: &Path) -> std::io::Result<u64> {
    let mut total = 0;
    let mut pending = vec![path.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let meta = entry.metadata()?;
            total += meta.blocks() * 512;
            if meta.is_dir() {
                pending.push(entry.path());
            }
        }
    }
    Ok(total)
}

/// How long a measured [`disk_usage`] is trusted before the folder is walked again.
/// In between, writes are added to it, so overwrites only overcount until the next walk.
const USAGE_TTL: Duration = Duration::from_secs(1);

#[derive(Debug)]
pub(crate) struct LimitedDriveBackend {
    inner: NixRdpdrBackend,
    drive: SharedDrive,
    used: u64,
    measured_at: Option<Instant>,
    /// Path of each file the target has open, for the log line when it closes.
    open_paths: HashMap<u32, String>,
    /// Bytes the target wrote to each open file.
    written: HashMap<u32, u64>,
}

impl_as_any!(LimitedDriveBackend);

impl LimitedDriveBackend {
    pub(crate) fn new(drive: SharedDrive) -> Self {
        Self {
            inner: NixRdpdrBackend::new(drive.path.to_string_lossy().into_owned()),
            drive,
            used: 0,
            measured_at: None,
            open_paths: HashMap::new(),
            written: HashMap::new(),
        }
    }

    fn used(&mut self) -> u64 {
        if self.measured_at.is_none_or(|at| at.elapsed() > USAGE_TTL) {
            match disk_usage(&self.drive.path) {
                Ok(used) => self.used = used,
                Err(error) => warn!(%error, "Failed to measure the shared drive"),
            }
            self.measured_at = Some(Instant::now());
        }
        self.used
    }
}

/// The file ID in a successful Device Create Response: the RDPDR header (4 bytes), the
/// I/O response (device ID, completion ID, status), then the file ID (MS-RDPEFS 2.2.1.5.1).
fn created_file_id(message: &SvcMessage) -> Option<u32> {
    let bytes = message.encode_unframed_pdu().ok()?;
    let word = |at: usize| Some(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?));
    // RDPDR_CTYP_CORE, PAKID_CORE_DEVICE_IOCOMPLETION
    if bytes.get(..4)? != [0x72, 0x44, 0x43, 0x49] || NtStatus::from(word(12)?) != NtStatus::SUCCESS
    {
        return None;
    }
    word(16)
}

impl RdpdrBackend for LimitedDriveBackend {
    fn handle_drive_io_request(&mut self, req: ServerDriveIoRequest) -> PduResult<Vec<SvcMessage>> {
        match req {
            ServerDriveIoRequest::DeviceWriteRequest(write) => {
                let length = write.write_data.len() as u64;
                if self.used() + length > self.drive.max_bytes {
                    warn!(
                        max_bytes = self.drive.max_bytes,
                        "The target ran out of space on the shared drive"
                    );
                    return Ok(vec![SvcMessage::from(RdpdrPdu::DeviceWriteResponse(
                        DeviceWriteResponse {
                            device_io_reply: DeviceIoResponse::new(
                                write.device_io_request,
                                NtStatus::DISK_FULL,
                            ),
                            length: 0,
                        },
                    ))]);
                }
                let file_id = write.device_io_request.file_id;
                let out = self
                    .inner
                    .handle_drive_io_request(ServerDriveIoRequest::DeviceWriteRequest(write))?;
                self.used += length;
                *self.written.entry(file_id).or_default() += length;
                Ok(out)
            }
            ServerDriveIoRequest::ServerCreateDriveRequest(create) => {
                let path = create.path.clone();
                let out = self.inner.handle_drive_io_request(
                    ServerDriveIoRequest::ServerCreateDriveRequest(create),
                )?;
                if let Some(file_id) = out.first().and_then(created_file_id) {
                    self.open_paths.insert(file_id, path);
                }
                Ok(out)
            }
            ServerDriveIoRequest::DeviceCloseRequest(close) => {
                let file_id = close.device_io_request.file_id;
                let out = self
                    .inner
                    .handle_drive_io_request(ServerDriveIoRequest::DeviceCloseRequest(close))?;
                let path = self.open_paths.remove(&file_id);
                if let Some(bytes) = self.written.remove(&file_id) {
                    info!(
                        file = path.as_deref().unwrap_or("?"),
                        bytes, "Target wrote a file on the shared drive"
                    );
                }
                Ok(out)
            }
            other => self.inner.handle_drive_io_request(other),
        }
    }

    fn reset(&mut self) -> PduResult<()> {
        self.open_paths.clear();
        self.written.clear();
        self.inner.reset()
    }

    fn supports_drive_security(&self) -> bool {
        self.inner.supports_drive_security()
    }

    fn restore_drive(&mut self, device_id: u32) -> PduResult<()> {
        self.inner.restore_drive(device_id)
    }

    fn add_drive(&mut self, device_id: u32) -> PduResult<()> {
        self.inner.add_drive(device_id)
    }

    fn remove_drive(&mut self, device_id: u32) -> PduResult<Vec<SvcMessage>> {
        self.inner.remove_drive(device_id)
    }

    fn handle_server_device_announce_response(
        &mut self,
        pdu: ServerDeviceAnnounceResponse,
    ) -> PduResult<()> {
        self.inner.handle_server_device_announce_response(pdu)
    }

    fn handle_scard_call(
        &mut self,
        req: DeviceControlRequest<ScardIoCtlCode>,
        call: ScardCall,
    ) -> PduResult<Vec<SvcMessage>> {
        self.inner.handle_scard_call(req, call)
    }

    fn handle_drive_device_control(
        &mut self,
        req: DecodedDeviceControlRequest<AnyIoCtlCode>,
    ) -> PduResult<Vec<SvcMessage>> {
        self.inner.handle_drive_device_control(req)
    }

    fn poll_deferred_messages(&mut self) -> PduResult<Vec<SvcMessage>> {
        self.inner.poll_deferred_messages()
    }

    fn handle_user_logged_on(&mut self, rdpdr: &mut Rdpdr) -> PduResult<Vec<SvcMessage>> {
        self.inner.handle_user_logged_on(rdpdr)
    }

    fn handle_printer_io_request(&mut self, req: PrinterIoRequest) -> PduResult<Vec<SvcMessage>> {
        self.inner.handle_printer_io_request(req)
    }

    fn handle_port_io_request(&mut self, req: PortIoRequest) -> PduResult<Vec<SvcMessage>> {
        self.inner.handle_port_io_request(req)
    }

    fn reject_printer_write(&mut self, req: DeviceIoRequest) -> PduResult<Vec<SvcMessage>> {
        self.inner.reject_printer_write(req)
    }
}

#[cfg(test)]
mod tests {
    use ironrdp_rdpdr::pdu::efs::{
        CreateDisposition, CreateOptions, DesiredAccess, DeviceCloseRequest, DeviceCreateRequest,
        DeviceWriteRequest, FileAttributes, MajorFunction, MinorFunction, SharedAccess,
    };

    use super::*;

    fn io(completion_id: u32, file_id: u32, major_function: MajorFunction) -> DeviceIoRequest {
        DeviceIoRequest {
            device_id: 1,
            file_id,
            completion_id,
            major_function,
            minor_function: MinorFunction::from(0),
        }
    }

    fn create(backend: &mut LimitedDriveBackend, path: &str) -> u32 {
        let out = backend
            .handle_drive_io_request(ServerDriveIoRequest::ServerCreateDriveRequest(
                DeviceCreateRequest {
                    device_io_request: io(1, 0, MajorFunction::Create),
                    desired_access: DesiredAccess::FILE_WRITE_DATA_OR_FILE_ADD_FILE,
                    allocation_size: 0,
                    file_attributes: FileAttributes::FILE_ATTRIBUTE_NORMAL,
                    shared_access: SharedAccess::empty(),
                    create_disposition: CreateDisposition::FILE_CREATE,
                    create_options: CreateOptions::FILE_NON_DIRECTORY_FILE,
                    path: path.to_owned(),
                },
            ))
            .unwrap();
        created_file_id(&out[0]).expect("the create succeeds")
    }

    fn write(backend: &mut LimitedDriveBackend, file_id: u32, data: Vec<u8>) -> NtStatus {
        let out = backend
            .handle_drive_io_request(ServerDriveIoRequest::DeviceWriteRequest(
                DeviceWriteRequest {
                    device_io_request: io(2, file_id, MajorFunction::Write),
                    offset: 0,
                    write_data: data,
                },
            ))
            .unwrap();
        let bytes = out[0].encode_unframed_pdu().unwrap();
        NtStatus::from(u32::from_le_bytes(bytes[12..16].try_into().unwrap()))
    }

    #[test]
    fn writes_past_the_limit_fail_with_disk_full() {
        let dir = tempfile::tempdir().unwrap();
        let mut backend = LimitedDriveBackend::new(SharedDrive {
            path: dir.path().to_path_buf(),
            max_bytes: 64 * 1024,
        });
        let file_id = create(&mut backend, "\\report.txt");
        assert_eq!(
            backend.open_paths.get(&file_id).map(String::as_str),
            Some("\\report.txt")
        );

        assert_eq!(
            write(&mut backend, file_id, vec![1; 16 * 1024]),
            NtStatus::SUCCESS
        );
        assert_eq!(
            write(&mut backend, file_id, vec![1; 64 * 1024]),
            NtStatus::DISK_FULL
        );
        assert_eq!(backend.written.get(&file_id), Some(&(16 * 1024)));

        backend
            .handle_drive_io_request(ServerDriveIoRequest::DeviceCloseRequest(
                DeviceCloseRequest {
                    device_io_request: io(3, file_id, MajorFunction::Close),
                },
            ))
            .unwrap();
        assert!(backend.open_paths.is_empty() && backend.written.is_empty());
        assert_eq!(
            std::fs::metadata(dir.path().join("report.txt"))
                .unwrap()
                .len(),
            16 * 1024
        );
    }

    #[test]
    fn usage_counts_allocated_space_and_skips_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        std::fs::write(dir.path().join("sub/a"), vec![1; 100_000]).unwrap();
        // A sparse file the size Windows announces before copying into it.
        std::fs::File::create(dir.path().join("sparse"))
            .unwrap()
            .set_len(1 << 30)
            .unwrap();
        std::os::unix::fs::symlink("/usr", dir.path().join("link")).unwrap();
        let used = disk_usage(dir.path()).unwrap();
        assert!((100_000..1 << 20).contains(&used), "{used}");
    }
}
