//! Thin gRPC client for the backup service, shared by the CLI and the GUI.
//!
//! The service speaks JSON envelopes over gRPC (see `proto/ownbackup.proto`);
//! this crate hides that, exposing typed methods that return the shared
//! [`own_backup_core`] structs. Both ends being Rust, the JSON is just a
//! transport for those structs.

use tokio_stream::{Stream, StreamExt};
use tonic::metadata::MetadataValue;
use tonic::transport::Channel;
use tonic::Request;

use own_backup_core::{Job, JobProgress, JobRun, QueueSnapshot};

pub mod proto {
    tonic::include_proto!("ownbackup");
}
use proto::backup_service_client::BackupServiceClient;

/// Client errors are surfaced as human-readable strings — callers (CLI, GUI
/// commands) just display them.
pub type Result<T> = std::result::Result<T, String>;

/// Open the privileged pipe with precisely the rights a client needs.
/// Tokio's ClientOptions asks for GENERIC_WRITE, which maps to
/// FILE_CREATE_PIPE_INSTANCE (the same bit as FILE_APPEND_DATA). Requesting
/// the narrow mask lets the server deny instance creation to clients.
#[cfg(windows)]
fn open_service_pipe(
    path: &str,
) -> std::io::Result<tokio::net::windows::named_pipe::NamedPipeClient> {
    use tokio::net::windows::named_pipe::NamedPipeClient;
    use windows::core::PCWSTR;
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, FILE_FLAG_OVERLAPPED, FILE_SHARE_MODE, OPEN_EXISTING, SECURITY_IDENTIFICATION,
        SECURITY_SQOS_PRESENT,
    };

    // FILE_GENERIC_READ | FILE_GENERIC_WRITE, minus FILE_APPEND_DATA (0x4).
    const CLIENT_ACCESS: u32 = 0x0012_019B;
    let wide: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
    let handle = unsafe {
        CreateFileW(
            PCWSTR(wide.as_ptr()),
            CLIENT_ACCESS,
            FILE_SHARE_MODE(0),
            None,
            OPEN_EXISTING,
            FILE_FLAG_OVERLAPPED | SECURITY_IDENTIFICATION | SECURITY_SQOS_PRESENT,
            None,
        )
    }
    .map_err(|_| std::io::Error::last_os_error())?;
    // SAFETY: CreateFileW returned one owned handle, opened for overlapped
    // duplex I/O. Tokio takes sole ownership and closes it on failure/drop.
    unsafe { NamedPipeClient::from_raw_handle(handle.0) }
}

/// May a client on Unix fall back to loopback TCP when the service's socket is
/// absent?
///
/// Only when asked: `OWN_BACKUP_TCP=1` in the environment (for a service run
/// by hand with `--foreground`, which listens on 127.0.0.1:50051), or a debug
/// build. Otherwise "the service is down" meant sending the token — and the
/// passwords that follow it — to whatever local process had bound the port
/// in the meantime; on Unix any user can. A missing socket is an error.
///
/// Windows keeps its unconditional fallback for now: the lab scripts start a
/// release `--foreground` service and reach it through it
/// (`scripts/lab/lab-verify-short.ps1`).
#[cfg(unix)]
fn tcp_fallback_allowed() -> bool {
    cfg!(debug_assertions) || std::env::var("OWN_BACKUP_TCP").is_ok_and(|v| v.trim() == "1")
}

/// A decoded orchestration event from [`BackupClient::stream_events`].
#[derive(Debug, Clone)]
pub enum ClientEvent {
    Progress(JobProgress),
    Queue(QueueSnapshot),
    Finished(JobRun),
    /// Unrecognized kind or undecodable payload — kept for forward-compat.
    Unknown {
        kind: String,
        json: String,
    },
}

/// gRPC client wrapper. Cheap to clone (shares the underlying HTTP/2 channel).
#[derive(Clone)]
pub struct BackupClient {
    inner: BackupServiceClient<Channel>,
    token: String,
}

impl BackupClient {
    /// Connect to the service. `token` is sent as a bearer token on every call
    /// (empty = dev / no-auth).
    ///
    /// On Windows the production transport is a DACL-restricted named pipe (no
    /// listening TCP port); we try it first and fall back to loopback TCP at
    /// `endpoint` for foreground/dev service runs. On Unix the service's socket
    /// is tried first, and loopback TCP only when asked for (`OWN_BACKUP_TCP=1`
    /// or a debug build — see `tcp_fallback_allowed`).
    pub async fn connect(endpoint: impl Into<String>, token: impl Into<String>) -> Result<Self> {
        let endpoint = endpoint.into();
        let token = token.into();
        #[cfg(windows)]
        {
            match Self::connect_pipe(token.clone()).await {
                Ok(c) => return Ok(c),
                Err(e) => {
                    tracing::debug!(error = %e, "named pipe unavailable, falling back to TCP")
                }
            }
        }
        #[cfg(unix)]
        {
            // Production transport: the service's UDS. Fall back to loopback TCP
            // for a foreground/dev service run (which binds TCP, not the socket).
            match Self::connect_uds(token.clone()).await {
                Ok(c) => return Ok(c),
                Err(e) if tcp_fallback_allowed() => {
                    tracing::debug!(error = %e, "UDS unavailable, falling back to TCP")
                }
                Err(e) => {
                    return Err(format!(
                        "{e} (a service run with --foreground is reached over TCP only with \
                         OWN_BACKUP_TCP=1)"
                    ))
                }
            }
        }
        Self::connect_tcp(endpoint, token).await
    }

    /// Connect over the service's Unix Domain Socket (`/run/own-backup/service.sock`).
    /// Fails fast if the socket is absent (service down or running foreground/TCP).
    #[cfg(unix)]
    async fn connect_uds(token: String) -> Result<Self> {
        use hyper_util::rt::TokioIo;
        use tokio::net::UnixStream;
        use tonic::transport::{Endpoint, Uri};
        use tower::service_fn;

        let socket_path = own_backup_common::unix_socket_path();
        if !socket_path.exists() {
            return Err("service socket not present".into());
        }

        // The URI authority is a placeholder; the connector dials the socket.
        let channel = Endpoint::try_from("http://ownbackup.uds")
            .map_err(|e| format!("bad uds endpoint: {e}"))?
            .connect_timeout(std::time::Duration::from_millis(800))
            .connect_with_connector(service_fn(move |_: Uri| {
                let socket_path = socket_path.clone();
                async move {
                    Ok::<_, std::io::Error>(TokioIo::new(UnixStream::connect(socket_path).await?))
                }
            }))
            .await
            .map_err(|e| format!("cannot reach service (uds): {e}"))?;
        Ok(Self {
            inner: client(channel),
            token,
        })
    }

    /// Connect over loopback TCP (a dev/foreground service run).
    /// Loopback TCP at `endpoint` and nothing else — for a test server, which
    /// must not be mistaken for an installed service listening on its socket.
    pub async fn connect_tcp_only(
        endpoint: impl Into<String>,
        token: impl Into<String>,
    ) -> Result<Self> {
        Self::connect_tcp(endpoint.into(), token.into()).await
    }

    async fn connect_tcp(endpoint: String, token: String) -> Result<Self> {
        let channel = Channel::from_shared(endpoint)
            .map_err(|e| format!("bad endpoint: {e}"))?
            // Fail fast when nothing is listening (service down) so the GUI's
            // health check and retries stay snappy instead of hanging ~seconds.
            .connect_timeout(std::time::Duration::from_millis(800))
            .connect()
            .await
            .map_err(|e| format!("cannot reach service: {e}"))?;
        Ok(Self {
            inner: client(channel),
            token,
        })
    }

    /// Connect over the Windows named pipe (`\\.\pipe\OwnBackup`). Fails fast if
    /// no pipe exists (service down or running foreground/TCP).
    #[cfg(windows)]
    async fn connect_pipe(token: String) -> Result<Self> {
        use hyper_util::rt::TokioIo;
        use tonic::transport::{Endpoint, Uri};
        use tower::service_fn;

        const ERROR_PIPE_BUSY: i32 = 231;
        let pipe_path = own_backup_common::windows_pipe_path();

        // The URI authority is a placeholder; the connector below dials the pipe.
        let channel = Endpoint::try_from("http://ownbackup.pipe")
            .map_err(|e| format!("bad pipe endpoint: {e}"))?
            .connect_timeout(std::time::Duration::from_millis(800))
            .connect_with_connector(service_fn(move |_: Uri| {
                let pipe_path = pipe_path.clone();
                async move {
                    // Retry briefly if every instance is momentarily busy (a burst
                    // of connects before the service opened the next instance).
                    for _ in 0..20u32 {
                        match open_service_pipe(&pipe_path) {
                            Ok(client) => return Ok(TokioIo::new(client)),
                            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) => {
                                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                            }
                            Err(e) => return Err(e),
                        }
                    }
                    Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "named pipe busy (all instances)",
                    ))
                }
            }))
            .await
            .map_err(|e| format!("cannot reach service (pipe): {e}"))?;
        Ok(Self {
            inner: client(channel),
            token,
        })
    }

    fn request<T>(&self, msg: T) -> Request<T> {
        let mut req = Request::new(msg);
        if !self.token.is_empty() {
            if let Ok(value) = MetadataValue::try_from(format!("Bearer {}", self.token)) {
                req.metadata_mut().insert("authorization", value);
            }
        }
        req
    }

    // --- Jobs -------------------------------------------------------------

    pub async fn list_jobs(&mut self) -> Result<Vec<Job>> {
        let reply = self
            .inner
            .list_jobs(self.request(proto::Empty {}))
            .await
            .map_err(status)?
            .into_inner();
        parse(&reply.json)
    }

    pub async fn get_job(&mut self, id: &str) -> Result<Option<Job>> {
        let reply = self
            .inner
            .get_job(self.request(proto::IdRequest { id: id.into() }))
            .await
            .map_err(status)?
            .into_inner();
        parse(&reply.json)
    }

    pub async fn save_job(&mut self, job: &Job) -> Result<Job> {
        let json = serde_json::to_string(job).map_err(json_err)?;
        let reply = self
            .inner
            .save_job(self.request(proto::JsonRequest { json }))
            .await
            .map_err(status)?
            .into_inner();
        parse(&reply.json)
    }

    /// Delete a job, optionally with the copies it produced. The reply says
    /// what was actually removed and what stayed — "delete the files" is not a
    /// promise anyone can keep unconditionally (audit AUD-09).
    pub async fn delete_job(
        &mut self,
        id: &str,
        delete_files: bool,
    ) -> Result<own_backup_core::JobFilesDeleted> {
        let reply = self
            .inner
            .delete_job(self.request(proto::DeleteJobRequest {
                id: id.into(),
                delete_files,
            }))
            .await
            .map_err(status)?
            .into_inner();
        parse(&reply.json)
    }

    pub async fn new_job_template(&mut self) -> Result<Job> {
        let reply = self
            .inner
            .new_job_template(self.request(proto::Empty {}))
            .await
            .map_err(status)?
            .into_inner();
        parse(&reply.json)
    }

    /// Default exclusion masks per OS family: `{ "windows": [...], "linux": [...] }`.
    pub async fn default_exclusions(&mut self) -> Result<serde_json::Value> {
        let reply = self
            .inner
            .default_exclusions(self.request(proto::Empty {}))
            .await
            .map_err(status)?
            .into_inner();
        parse(&reply.json)
    }

    // --- Queue / runs -----------------------------------------------------

    pub async fn run_job(&mut self, id: &str) -> Result<()> {
        self.inner
            .run_job(self.request(proto::IdRequest { id: id.into() }))
            .await
            .map_err(status)?;
        Ok(())
    }

    pub async fn cancel_queued(&mut self, id: &str) -> Result<()> {
        self.inner
            .cancel_queued(self.request(proto::IdRequest { id: id.into() }))
            .await
            .map_err(status)?;
        Ok(())
    }

    pub async fn cancel_running(&mut self) -> Result<()> {
        self.inner
            .cancel_running(self.request(proto::Empty {}))
            .await
            .map_err(status)?;
        Ok(())
    }

    pub async fn get_queue(&mut self) -> Result<QueueSnapshot> {
        self.get_queue_with_status().await.map_err(status)
    }

    /// The same, keeping the gRPC status. Cheap on every platform, which makes
    /// it the probe for "does the service let this caller in at all"
    /// (`PermissionDenied` from the socket's peer check).
    pub async fn get_queue_with_status(
        &mut self,
    ) -> std::result::Result<QueueSnapshot, tonic::Status> {
        let reply = self
            .inner
            .get_queue(self.request(proto::Empty {}))
            .await?
            .into_inner();
        serde_json::from_str(&reply.json).map_err(|e| tonic::Status::internal(json_err(e)))
    }

    pub async fn list_activity(&mut self) -> Result<Vec<JobRun>> {
        let reply = self
            .inner
            .list_activity(self.request(proto::Empty {}))
            .await
            .map_err(status)?
            .into_inner();
        parse(&reply.json)
    }

    /// Clear the history; what the program still needs of it stays (the
    /// service's `ClearActivity`).
    /// Switch the computer off when `job_id`'s run ends (this run only).
    pub async fn set_shutdown_after_run(
        &mut self,
        job_id: &str,
        on: bool,
    ) -> Result<serde_json::Value> {
        let reply = self
            .inner
            .set_shutdown_after_run(self.request(proto::JsonRequest {
                json: serde_json::json!({ "job_id": job_id, "on": on }).to_string(),
            }))
            .await
            .map_err(status)?
            .into_inner();
        parse(&reply.json)
    }

    pub async fn clear_activity(&mut self) -> Result<serde_json::Value> {
        let reply = self
            .inner
            .clear_activity(self.request(proto::Empty {}))
            .await
            .map_err(status)?
            .into_inner();
        parse(&reply.json)
    }

    /// Subscribe to orchestration events (progress / queue / finished).
    pub async fn stream_events(&mut self) -> Result<impl Stream<Item = ClientEvent>> {
        self.stream_events_with_status().await.map_err(status)
    }

    /// The same, keeping the gRPC status: a caller the service turns away is
    /// told apart from one that could not reach it.
    pub async fn stream_events_with_status(
        &mut self,
    ) -> std::result::Result<impl Stream<Item = ClientEvent>, tonic::Status> {
        let stream = self
            .inner
            .stream_events(self.request(proto::Empty {}))
            .await?
            .into_inner();
        Ok(stream.filter_map(|item| item.ok().map(decode_event)))
    }

    // --- Encrypted volumes ------------------------------------------------

    /// Hand a password for an encrypted (LUKS/BitLocker) source `volume` to the
    /// service, so a backup running there can unlock it. Cached for the session;
    /// `remember` also persists it OS-protected for scheduled runs.
    pub async fn provide_volume_password(
        &mut self,
        volume: &str,
        password: &str,
        remember: bool,
    ) -> Result<own_backup_common::engine_dto::VolumeUnlockDto> {
        let json = serde_json::json!({
            "volume": volume,
            "password": password,
            "remember": remember,
        })
        .to_string();
        let reply = self
            .inner
            .provide_volume_password(self.request(proto::JsonRequest { json }))
            .await
            .map_err(status)?
            .into_inner();
        parse(&reply.json)
    }

    // --- Direct engine ops (run in the privileged service) ---------------

    /// Restore a volume image onto `target` (DESTRUCTIVE). Blocks until done;
    /// progress arrives on [`stream_events`](Self::stream_events) as `"restore"`.
    pub async fn restore_volume(
        &mut self,
        image_path: &str,
        target: &str,
        secret: &ArchiveSecret,
    ) -> Result<own_backup_common::engine_dto::RestoreSummaryDto> {
        self.restore_volume_with_status(image_path, target, secret)
            .await
            .map_err(status)
    }

    /// The same restore, retaining the gRPC status for callers that distinguish
    /// a safety refusal from transport, cancellation or image failures.
    pub async fn restore_volume_with_status(
        &mut self,
        image_path: &str,
        target: &str,
        secret: &ArchiveSecret,
    ) -> std::result::Result<own_backup_common::engine_dto::RestoreSummaryDto, tonic::Status> {
        let mut body = serde_json::json!({ "image_path": image_path, "target": target });
        secret.add_to(&mut body);
        let json = body.to_string();
        let reply = self
            .inner
            .restore_volume(self.request(proto::JsonRequest { json }))
            .await?
            .into_inner();
        parse(&reply.json).map_err(tonic::Status::internal)
    }

    /// A volume restore with the person's choice about duplicate identities
    /// (Linux). The reply is the summary plus the `identity_clashes` left, and
    /// after a change `identity_changes`, `edited_files` and `notes`.
    #[allow(clippy::result_large_err)] // the caller reads the status's details
    pub async fn restore_volume_choosing(
        &mut self,
        image_path: &str,
        target: &str,
        identity_choice: impl Into<own_backup_common::engine_dto::IdentityDecision>,
        secret: &ArchiveSecret,
    ) -> std::result::Result<serde_json::Value, tonic::Status> {
        let decision = identity_choice.into();
        let mut body = serde_json::json!({
            "image_path": image_path,
            "target": target,
            "identity_choice": decision.choice,
            "fix_references": decision.fix_references,
        });
        secret.add_to(&mut body);
        let json = body.to_string();
        let reply = self
            .inner
            .restore_volume(self.request(proto::JsonRequest { json }))
            .await?
            .into_inner();
        parse(&reply.json).map_err(tonic::Status::internal)
    }

    /// Verify an image against its sidecar checksums. Progress arrives as `"verify"`.
    pub async fn verify_image(
        &mut self,
        image_path: &str,
        secret: &ArchiveSecret,
    ) -> Result<own_backup_common::engine_dto::VerifySummaryDto> {
        self.verify_image_with_status(image_path, secret)
            .await
            .map_err(status)
    }

    /// Verify while retaining the gRPC status code, including `Cancelled`.
    pub async fn verify_image_with_status(
        &mut self,
        image_path: &str,
        secret: &ArchiveSecret,
    ) -> std::result::Result<own_backup_common::engine_dto::VerifySummaryDto, tonic::Status> {
        let mut body = serde_json::json!({ "image_path": image_path });
        secret.add_to(&mut body);
        let json = body.to_string();
        let reply = self
            .inner
            .verify_image(self.request(proto::JsonRequest { json }))
            .await?
            .into_inner();
        parse(&reply.json).map_err(tonic::Status::internal)
    }

    /// The copies a job has on disk, grouped by source and chain.
    pub async fn list_job_versions(&mut self, id: &str) -> Result<own_backup_core::JobVersions> {
        let reply = self
            .inner
            .list_job_versions(self.request(proto::IdRequest { id: id.into() }))
            .await
            .map_err(status)?
            .into_inner();
        parse(&reply.json)
    }

    /// Delete the named copies of a job. The reply says what went and what
    /// stayed, with the reason — a set that would leave an increment without
    /// the image under it stays whole.
    pub async fn delete_job_versions(
        &mut self,
        id: &str,
        images: &[String],
    ) -> Result<own_backup_core::JobFilesDeleted> {
        let json = serde_json::json!({ "job_id": id, "images": images }).to_string();
        let reply = self
            .inner
            .delete_job_versions(self.request(proto::JsonRequest { json }))
            .await
            .map_err(status)?
            .into_inner();
        parse(&reply.json)
    }

    /// Verify the latest copy of each source of a job, or all of its copies.
    /// Progress arrives as `"verify-job"`. Keeps the gRPC status, so a caller
    /// can tell `Cancelled` from a failure.
    pub async fn verify_job(
        &mut self,
        id: &str,
        all_versions: bool,
        secret: &ArchiveSecret,
    ) -> std::result::Result<own_backup_common::engine_dto::JobVerifySummary, tonic::Status> {
        let mut body = serde_json::json!({ "job_id": id, "all_versions": all_versions });
        secret.add_to(&mut body);
        let json = body.to_string();
        let reply = self
            .inner
            .verify_job(self.request(proto::JsonRequest { json }))
            .await?
            .into_inner();
        parse(&reply.json).map_err(tonic::Status::internal)
    }

    /// Save the disk one copy shows as a standalone VHDX. Progress arrives as
    /// `"export"`.
    pub async fn export_image(
        &mut self,
        image_path: &str,
        target_path: &str,
        secret: &ArchiveSecret,
    ) -> std::result::Result<own_backup_common::engine_dto::ExportSummaryDto, tonic::Status> {
        let mut body = serde_json::json!({ "image_path": image_path, "target_path": target_path });
        secret.add_to(&mut body);
        let json = body.to_string();
        let reply = self
            .inner
            .export_image(self.request(proto::JsonRequest { json }))
            .await?
            .into_inner();
        parse(&reply.json).map_err(tonic::Status::internal)
    }

    /// Mount an image; returns where it appeared.
    pub async fn mount_image(
        &mut self,
        image_path: &str,
        read_write: bool,
        secret: &ArchiveSecret,
    ) -> Result<String> {
        let mut body = serde_json::json!({ "image_path": image_path, "read_write": read_write });
        secret.add_to(&mut body);
        let json = body.to_string();
        let reply = self
            .inner
            .mount_image(self.request(proto::JsonRequest { json }))
            .await
            .map_err(status)?
            .into_inner();
        let m: own_backup_common::engine_dto::MountResultDto = parse(&reply.json)?;
        Ok(m.mount_point)
    }

    /// [`Self::mount_image`] with the person's choice about identities the
    /// copy shares with this machine's devices (Linux), keeping the status.
    #[allow(clippy::result_large_err)] // the caller reads the status's details
    pub async fn mount_image_choosing(
        &mut self,
        image_path: &str,
        read_write: bool,
        identity_choice: Option<own_backup_common::engine_dto::IdentityChoice>,
        secret: &ArchiveSecret,
    ) -> std::result::Result<String, tonic::Status> {
        let mut body = serde_json::json!({
            "image_path": image_path,
            "read_write": read_write,
            "identity_choice": identity_choice,
        });
        secret.add_to(&mut body);
        let json = body.to_string();
        let reply = self
            .inner
            .mount_image(self.request(proto::JsonRequest { json }))
            .await?
            .into_inner();
        let m: own_backup_common::engine_dto::MountResultDto =
            parse(&reply.json).map_err(tonic::Status::internal)?;
        Ok(m.mount_point)
    }

    /// Base images this machine can build a medium on, best first, each already
    /// read and vouched for by the service.
    pub async fn find_base_images(
        &mut self,
    ) -> Result<Vec<own_backup_common::engine_dto::BaseImageDto>> {
        let reply = self
            .inner
            .find_base_images(self.request(proto::Empty {}))
            .await
            .map_err(status)?
            .into_inner();
        parse(&reply.json)
    }

    /// A Winre.wim the user chose by hand, judged by the service as the found
    /// ones are; the error is the reason it will not do, ready to show.
    pub async fn inspect_base_image(
        &mut self,
        path: &str,
    ) -> Result<own_backup_common::engine_dto::BaseImageDto> {
        let json = serde_json::json!({ "path": path }).to_string();
        let reply = self
            .inner
            .inspect_base_image(self.request(proto::JsonRequest { json }))
            .await
            .map_err(status)?
            .into_inner();
        parse(&reply.json)
    }

    /// Driver packages published on this machine, largest first — with sizes,
    /// because that is what the choice is actually about.
    pub async fn list_drivers(
        &mut self,
    ) -> Result<Vec<own_backup_common::engine_dto::DriverPackageDto>> {
        let reply = self
            .inner
            .list_drivers(self.request(proto::Empty {}))
            .await
            .map_err(status)?
            .into_inner();
        parse(&reply.json)
    }

    /// Third-party tools this machine has that the medium could carry. Empty
    /// is the ordinary answer on a machine with neither installed.
    pub async fn list_media_tools(
        &mut self,
    ) -> Result<Vec<own_backup_common::engine_dto::MediaToolDto>> {
        let reply = self
            .inner
            .list_media_tools(self.request(proto::Empty {}))
            .await
            .map_err(status)?
            .into_inner();
        parse(&reply.json)
    }

    /// Build the boot medium and write it as an ISO. Progress arrives on the
    /// event stream as kind `media`; this returns when the file is on disk.
    pub async fn build_media(
        &mut self,
        options: &own_backup_common::engine_dto::MediaBuildOptionsDto,
    ) -> Result<own_backup_common::engine_dto::MediaBuildReportDto> {
        let json = serde_json::to_string(options).unwrap_or_default();
        let reply = self
            .inner
            .build_media(self.request(proto::JsonRequest { json }))
            .await
            .map_err(status)?
            .into_inner();
        parse(&reply.json)
    }

    /// Linux: the disks the medium may be written onto.
    pub async fn list_media_sticks(
        &mut self,
    ) -> Result<Vec<own_backup_common::engine_dto::MediaStickDto>> {
        let reply = self
            .inner
            .list_media_sticks(self.request(proto::Empty {}))
            .await
            .map_err(status)?
            .into_inner();
        parse(&reply.json)
    }

    /// Linux: erase the stick and write the medium's ISO onto it. Progress
    /// arrives on the event stream as kind `media`.
    pub async fn write_media_stick(
        &mut self,
        options: &own_backup_common::engine_dto::MediaStickWriteDto,
    ) -> Result<own_backup_common::engine_dto::MediaStickReportDto> {
        let json = serde_json::to_string(options).unwrap_or_default();
        let reply = self
            .inner
            .write_media_stick(self.request(proto::JsonRequest { json }))
            .await
            .map_err(status)?
            .into_inner();
        parse(&reply.json)
    }

    /// Linux: can the boot medium be built now, and the cache an earlier
    /// build left.
    /// The window's «Очистка»: `{op: catalog | analyze | run | cancel, …}`
    /// (service/src/cleanup.rs). An analysis or a cleanup returns when it
    /// ends; its progress comes as `cleanup` events.
    pub async fn cleanup(&mut self, op: &serde_json::Value) -> Result<serde_json::Value> {
        let reply = self
            .inner
            .cleanup(self.request(proto::JsonRequest {
                json: op.to_string(),
            }))
            .await
            .map_err(status)?
            .into_inner();
        parse(&reply.json)
    }

    /// The window's «Обновление SSD»: `{op: volumes | last | scan | cancel |
    /// state, …}` (service/src/ssd_refresh.rs). A check returns when it ends;
    /// its progress and the volume map come as `ssd_refresh` events.
    pub async fn ssd_refresh(&mut self, op: &serde_json::Value) -> Result<serde_json::Value> {
        let reply = self
            .inner
            .ssd_refresh(self.request(proto::JsonRequest {
                json: op.to_string(),
            }))
            .await
            .map_err(status)?
            .into_inner();
        parse(&reply.json)
    }

    pub async fn linux_media_status(
        &mut self,
    ) -> Result<own_backup_common::engine_dto::LinuxMediaStatusDto> {
        let reply = self
            .inner
            .linux_media_status(self.request(proto::Empty {}))
            .await
            .map_err(status)?
            .into_inner();
        parse(&reply.json)
    }

    /// Linux: build the boot medium from the installed package into the
    /// caller's folder (and onto a stick when one is given). Progress arrives
    /// on the event stream as kind `media`; this returns when it is done —
    /// some minutes, more the first time.
    pub async fn build_linux_media(
        &mut self,
        options: &own_backup_common::engine_dto::LinuxMediaBuildDto,
    ) -> Result<own_backup_common::engine_dto::LinuxMediaReportDto> {
        let json = serde_json::to_string(options).unwrap_or_default();
        let reply = self
            .inner
            .build_linux_media(self.request(proto::JsonRequest { json }))
            .await
            .map_err(status)?
            .into_inner();
        parse(&reply.json)
    }

    /// Linux: remove the medium's builder and package cache.
    pub async fn clear_linux_media_cache(
        &mut self,
    ) -> Result<own_backup_common::engine_dto::LinuxMediaCacheClearedDto> {
        let reply = self
            .inner
            .clear_linux_media_cache(self.request(proto::Empty {}))
            .await
            .map_err(status)?
            .into_inner();
        parse(&reply.json)
    }

    pub async fn unmount_image(&mut self, image_path: &str) -> Result<()> {
        let json = serde_json::json!({ "image_path": image_path }).to_string();
        self.inner
            .unmount_image(self.request(proto::JsonRequest { json }))
            .await
            .map_err(status)?;
        Ok(())
    }

    /// Everything about how this machine boots, in one answer.
    pub async fn boot_status(&mut self) -> Result<serde_json::Value> {
        self.boot_status_with_status().await.map_err(status)
    }

    /// The same, keeping the gRPC status: a service that cannot read the
    /// boot entries on its platform answers `Unimplemented`, and the screen
    /// says so instead of waiting for entries that will never come.
    pub async fn boot_status_with_status(
        &mut self,
    ) -> std::result::Result<serde_json::Value, tonic::Status> {
        let reply = self
            .inner
            .boot_status(self.request(proto::Empty {}))
            .await?
            .into_inner();
        serde_json::from_str(&reply.json).map_err(|e| tonic::Status::internal(json_err(e)))
    }

    /// Change one thing about it. The service takes the safety copy.
    pub async fn boot_action(&mut self, action: &serde_json::Value) -> Result<serde_json::Value> {
        let reply = self
            .inner
            .boot_action(self.request(proto::JsonRequest {
                json: action.to_string(),
            }))
            .await
            .map_err(status)?
            .into_inner();
        parse(&reply.json)
    }

    /// Linux partitions read in place (the Total Commander plugin): one of
    /// `sources`, `open`, `list`, `stat`, `close` (service/src/linux_browse.rs).
    /// The status is kept: the plugin tells a session that has gone (opened
    /// again) from a real refusal by it.
    pub async fn linux_browse(
        &mut self,
        op: &serde_json::Value,
    ) -> std::result::Result<serde_json::Value, tonic::Status> {
        let reply = self
            .inner
            .linux_browse(self.request(proto::JsonRequest {
                json: op.to_string(),
            }))
            .await?
            .into_inner();
        serde_json::from_str(&reply.json).map_err(|e| tonic::Status::internal(json_err(e)))
    }

    /// A piece of a file of an opened Linux partition, at most 1 MiB.
    pub async fn linux_browse_read(
        &mut self,
        req: &serde_json::Value,
    ) -> std::result::Result<Vec<u8>, tonic::Status> {
        Ok(self
            .inner
            .linux_browse_read(self.request(proto::JsonRequest {
                json: req.to_string(),
            }))
            .await?
            .into_inner()
            .data)
    }

    /// What mounting an image needs on the service's machine, and whether it
    /// is in place (JSON: { platform, iscsi | linux }).
    pub async fn mount_backend_status(&mut self) -> Result<serde_json::Value> {
        let reply = self
            .inner
            .mount_backend_status(self.request(proto::Empty {}))
            .await
            .map_err(status)?
            .into_inner();
        parse(&reply.json)
    }

    /// Start whatever mounting needs here (the service does the privileged work).
    pub async fn prepare_mount_backend(&mut self) -> Result<serde_json::Value> {
        let reply = self
            .inner
            .prepare_mount_backend(self.request(proto::Empty {}))
            .await
            .map_err(status)?
            .into_inner();
        parse(&reply.json)
    }

    /// Restore a whole disk from an `.obdm` manifest onto `target_disk`
    /// (DESTRUCTIVE). Progress arrives as `"restore-disk"`.
    pub async fn restore_disk(
        &mut self,
        manifest_path: &str,
        target_disk: u32,
        force: bool,
        secret: &ArchiveSecret,
    ) -> Result<own_backup_common::engine_dto::DiskRestoreSummaryDto> {
        self.restore_disk_with_status(manifest_path, target_disk, force, secret)
            .await
            .map_err(status)
    }

    /// Whole-disk restore with the original gRPC status, including the guard's
    /// FailedPrecondition response before any target write.
    pub async fn restore_disk_with_status(
        &mut self,
        manifest_path: &str,
        target_disk: u32,
        force: bool,
        secret: &ArchiveSecret,
    ) -> std::result::Result<own_backup_common::engine_dto::DiskRestoreSummaryDto, tonic::Status>
    {
        self.restore_disk_with_passphrases(
            manifest_path,
            target_disk,
            force,
            secret,
            &Default::default(),
        )
        .await
    }

    /// [`Self::restore_disk_with_status`] with the passphrases of the LUKS
    /// containers the copy holds decrypted, by source partition index —
    /// asked for through [`luks_passphrases_in`]; not the copy's password.
    #[allow(clippy::result_large_err)]
    pub async fn restore_disk_with_passphrases(
        &mut self,
        manifest_path: &str,
        target_disk: u32,
        force: bool,
        secret: &ArchiveSecret,
        passphrases: &std::collections::HashMap<u32, zeroize::Zeroizing<String>>,
    ) -> std::result::Result<own_backup_common::engine_dto::DiskRestoreSummaryDto, tonic::Status>
    {
        let mut body = serde_json::json!({
            "manifest_path": manifest_path,
            "target_disk": target_disk,
            "force": force,
            "passphrases": passphrase_json(passphrases),
        });
        secret.add_to(&mut body);
        let json = body.to_string();
        let reply = self
            .inner
            .restore_disk(self.request(proto::JsonRequest { json }))
            .await?
            .into_inner();
        parse(&reply.json).map_err(tonic::Status::internal)
    }

    /// Restore a whole disk named by its device (Linux: `/dev/disk/by-id/…`;
    /// Linux disks have no stable number). DESTRUCTIVE.
    /// The reply is the summary plus `identity_clashes` kept and `warnings`.
    #[allow(clippy::result_large_err)] // the caller reads the status's details
    pub async fn restore_device_with_status(
        &mut self,
        image_path: &str,
        target_device: &str,
        identity_choice: impl Into<own_backup_common::engine_dto::IdentityDecision>,
        secret: &ArchiveSecret,
        // The LUKS containers' own passphrases, by source partition index —
        // asked for through [`luks_passphrases_in`]; not the copy's password.
        passphrases: &std::collections::HashMap<u32, zeroize::Zeroizing<String>>,
    ) -> std::result::Result<serde_json::Value, tonic::Status> {
        let decision = identity_choice.into();
        let mut body = serde_json::json!({
            "manifest_path": image_path,
            "target_device": target_device,
            "identity_choice": decision.choice,
            "fix_references": decision.fix_references,
            "passphrases": passphrase_json(passphrases),
        });
        secret.add_to(&mut body);
        let json = body.to_string();
        let reply = self
            .inner
            .restore_disk(self.request(proto::JsonRequest { json }))
            .await?
            .into_inner();
        parse(&reply.json).map_err(tonic::Status::internal)
    }

    // --- Archive encryption (plan §7.5) -----------------------------------

    /// Prepare encryption for a job. **Nothing is written**: the recovery key
    /// comes back once, and [`Self::confirm_archive_encryption`] commits only
    /// after it has been typed back.
    ///
    /// Slow — the service seals the envelope with Argon2id at the production
    /// profile, seconds rather than milliseconds.
    pub async fn begin_archive_encryption(
        &mut self,
        job: &Job,
        password: &str,
    ) -> Result<BegunArchiveEncryption> {
        let json = serde_json::json!({ "job": job, "password": password }).to_string();
        let reply = self
            .inner
            .begin_archive_encryption(self.request(proto::JsonRequest { json }))
            .await
            .map_err(status)?
            .into_inner();
        parse(&reply.json)
    }

    /// Commit it. Returns the stored job.
    pub async fn confirm_archive_encryption(
        &mut self,
        token: &str,
        recovery_key: &str,
    ) -> Result<Job> {
        let json = serde_json::json!({ "token": token, "recovery_key": recovery_key }).to_string();
        let reply = self
            .inner
            .confirm_archive_encryption(self.request(proto::JsonRequest { json }))
            .await
            .map_err(status)?
            .into_inner();
        parse(&reply.json)
    }

    /// Drop a prepared authorization. Nothing was written, so there is nothing
    /// else to undo.
    pub async fn reauthorize_archive(
        &mut self,
        job_id: &str,
        secret: &ArchiveSecret,
    ) -> Result<Job> {
        let mut body = serde_json::json!({"job_id": job_id});
        secret.add_to(&mut body);
        let reply = self
            .inner
            .reauthorize_archive(self.request(proto::JsonRequest {
                json: body.to_string(),
            }))
            .await
            .map_err(status)?
            .into_inner();
        parse(&reply.json)
    }

    pub async fn cancel_archive_encryption(&mut self, token: &str) -> Result<()> {
        let json = serde_json::json!({ "token": token }).to_string();
        self.inner
            .cancel_archive_encryption(self.request(proto::JsonRequest { json }))
            .await
            .map_err(status)?;
        Ok(())
    }

    /// What a copy is, without any key — so a screen can ask for a password
    /// before it offers to mount or restore, instead of after it fails.
    pub async fn inspect_image(&mut self, image_path: &str) -> Result<ImageInfo> {
        let json = serde_json::json!({ "image_path": image_path }).to_string();
        let reply = self
            .inner
            .inspect_image(self.request(proto::JsonRequest { json }))
            .await
            .map_err(status)?
            .into_inner();
        parse(&reply.json)
    }

    /// What a copy says about itself, read by the service — for a window
    /// that cannot open the file (on Linux the copies are root's). `part`:
    /// `"listing"` (the open header of an `.obk`, no key) or `"sidecar"` (the
    /// description; an encrypted copy needs `secret`).
    pub async fn read_image_meta(
        &mut self,
        image_path: &str,
        part: &str,
        secret: &ArchiveSecret,
    ) -> Result<serde_json::Value> {
        let mut body = serde_json::json!({ "image_path": image_path, "part": part });
        secret.add_to(&mut body);
        let reply = self
            .inner
            .read_image_meta(self.request(proto::JsonRequest {
                json: body.to_string(),
            }))
            .await
            .map_err(status)?
            .into_inner();
        parse(&reply.json)
    }

    // --- Restore plans (the partition designer) ---------------------------

    /// Check a plan without writing anything (D5).
    ///
    /// The reply carries the plan *back*, because the dry run resolves drive
    /// letter conflicts by editing it (D11). Applying the plan that was sent
    /// rather than the one that came back would throw that fix away.
    pub async fn dry_run_restore_plan(
        &mut self,
        plan: &own_backup_common::restore_plan::RestorePlan,
        context: &own_backup_common::restore_check::CheckContext,
        secret: &ArchiveSecret,
    ) -> Result<serde_json::Value> {
        let mut body = serde_json::json!({ "plan": plan, "context": context });
        secret.add_to(&mut body);
        let json = body.to_string();
        let reply = self
            .inner
            .dry_run_restore_plan(self.request(proto::JsonRequest { json }))
            .await
            .map_err(status)?
            .into_inner();
        parse(&reply.json)
    }

    /// Execute a plan. DESTRUCTIVE. Returns immediately with the run's initial
    /// state; progress arrives on `StreamEvents` as `restore-plan`, and the
    /// current state is always readable via [`Self::get_restore_state`].
    ///
    /// `passphrases` maps a **source** partition index to the pass phrase of the
    /// container being put back (D19) — the container is identified by where it
    /// came from, not by where it is going. They travel with the request rather than
    /// inside the plan, because the plan is persisted to the restore history
    /// and a password on disk in the clear is not a trade worth making.
    pub async fn apply_restore_plan(
        &mut self,
        plan: &own_backup_common::restore_plan::RestorePlan,
        passphrases: &std::collections::HashMap<u32, String>,
        secret: &ArchiveSecret,
    ) -> Result<own_backup_common::restore_state::RestoreRunState> {
        self.apply_restore_plan_choosing(plan, passphrases, secret, None)
            .await
    }

    /// [`Self::apply_restore_plan`] with the person's choice about identities
    /// the restore would duplicate on this machine (Linux; without one such a
    /// plan is refused with the list in the status details).
    pub async fn apply_restore_plan_choosing(
        &mut self,
        plan: &own_backup_common::restore_plan::RestorePlan,
        passphrases: &std::collections::HashMap<u32, String>,
        secret: &ArchiveSecret,
        identity_choice: impl Into<own_backup_common::engine_dto::IdentityDecision>,
    ) -> Result<own_backup_common::restore_state::RestoreRunState> {
        self.apply_restore_plan_with_status(plan, passphrases, secret, identity_choice)
            .await
            .map_err(status)
    }

    /// The same, retaining the gRPC status (its details carry the duplicate
    /// identities a refusal asks about, [`identity_clashes_in`]).
    #[allow(clippy::result_large_err)] // the caller reads the status's details
    pub async fn apply_restore_plan_with_status(
        &mut self,
        plan: &own_backup_common::restore_plan::RestorePlan,
        passphrases: &std::collections::HashMap<u32, String>,
        secret: &ArchiveSecret,
        identity_choice: impl Into<own_backup_common::engine_dto::IdentityDecision>,
    ) -> std::result::Result<own_backup_common::restore_state::RestoreRunState, tonic::Status> {
        let decision = identity_choice.into();
        let mut body = serde_json::json!({
            "plan": plan,
            "passphrases": passphrases,
            "identity_choice": decision.choice,
            "fix_references": decision.fix_references,
        });
        secret.add_to(&mut body);
        let json = serde_json::to_string(&body)
            .map_err(|e| tonic::Status::internal(format!("serialize plan failed: {e}")))?;
        let reply = self
            .inner
            .apply_restore_plan(self.request(proto::JsonRequest { json }))
            .await?
            .into_inner();
        parse(&reply.json).map_err(tonic::Status::internal)
    }

    /// State of the restore in progress, or the last one that finished.
    /// `None` when no plan has been applied since the service started.
    pub async fn get_restore_state(
        &mut self,
    ) -> Result<Option<own_backup_common::restore_state::RestoreRunState>> {
        let reply = self
            .inner
            .get_restore_state(self.request(proto::Empty {}))
            .await
            .map_err(status)?
            .into_inner();
        parse(&reply.json)
    }

    /// Every restore the service has run, newest first.
    pub async fn get_restore_history(
        &mut self,
    ) -> Result<Vec<own_backup_common::restore_state::RestoreRunState>> {
        let reply = self
            .inner
            .get_restore_history(self.request(proto::Empty {}))
            .await
            .map_err(status)?
            .into_inner();
        parse(&reply.json)
    }

    /// Ask the named run to stop. The reply says whether it was accepted — a
    /// non-cancellable operation refuses outright rather than pretending.
    pub async fn cancel_restore_plan(&mut self, plan_id: &str) -> Result<serde_json::Value> {
        let reply = self
            .inner
            .cancel_restore_plan(self.request(proto::IdRequest { id: plan_id.into() }))
            .await
            .map_err(status)?
            .into_inner();
        parse(&reply.json)
    }

    /// Say the finished run's report has been read, so it stops coming back.
    pub async fn ack_restore_run(&mut self, plan_id: &str) -> Result<()> {
        self.inner
            .ack_restore_run(self.request(proto::IdRequest { id: plan_id.into() }))
            .await
            .map_err(status)?;
        Ok(())
    }

    /// Signal-cancel the running restore/verify/disk-restore.
    pub async fn cancel_engine_op(&mut self) -> Result<()> {
        self.inner
            .cancel_engine_op(self.request(proto::Empty {}))
            .await
            .map_err(status)?;
        Ok(())
    }

    // --- Misc -------------------------------------------------------------

    /// Disk inventory as raw JSON (a `[DiskInfo]` array) — callers that need
    /// typed access decode against `own_backup_common::disk::DiskInfo`.
    pub async fn list_disks_json(&mut self) -> Result<String> {
        let reply = self
            .inner
            .list_disks(self.request(proto::Empty {}))
            .await
            .map_err(status)?
            .into_inner();
        Ok(reply.json)
    }

    /// EFI, recovery and vendor partitions Windows keeps without a letter.
    pub async fn list_hidden_volumes(
        &mut self,
    ) -> Result<Vec<own_backup_common::disk::HiddenVolume>> {
        let reply = self
            .inner
            .list_hidden_volumes(self.request(proto::Empty {}))
            .await
            .map_err(status)?
            .into_inner();
        parse(&reply.json)
    }

    /// Give a hidden partition `letter`, or take its letter away (`None`).
    /// Answers the list as it is afterwards.
    pub async fn set_volume_letter(
        &mut self,
        device: &str,
        letter: Option<char>,
    ) -> Result<Vec<own_backup_common::disk::HiddenVolume>> {
        let json = serde_json::json!({
            "device": device,
            "letter": letter.map(|l| l.to_string()),
        })
        .to_string();
        let reply = self
            .inner
            .set_volume_letter(self.request(proto::JsonRequest { json }))
            .await
            .map_err(status)?
            .into_inner();
        parse(&reply.json)
    }

    /// Linux: mount a partition from [`Self::list_hidden_volumes`] under
    /// `/mnt` (`mount`), or unmount one mounted this way. Answers the list as
    /// it is afterwards.
    pub async fn set_volume_mount(
        &mut self,
        device: &str,
        mount: bool,
    ) -> Result<Vec<own_backup_common::disk::HiddenVolume>> {
        let json = serde_json::json!({ "device": device, "mount": mount }).to_string();
        let reply = self
            .inner
            .set_volume_mount(self.request(proto::JsonRequest { json }))
            .await
            .map_err(status)?
            .into_inner();
        parse(&reply.json)
    }

    /// What this service's engine and scheduler carry out (`BackupCapabilities`).
    pub async fn backup_capabilities(&mut self) -> Result<serde_json::Value> {
        let reply = self
            .inner
            .backup_capabilities(self.request(proto::Empty {}))
            .await
            .map_err(status)?
            .into_inner();
        parse(&reply.json)
    }

    /// Where `dest_folder` sits relative to `sources`:
    /// `{ placement: clear | on_source | cannot_tell, source, reason }`.
    pub async fn check_destination(
        &mut self,
        sources: &[String],
        dest_folder: &str,
    ) -> Result<serde_json::Value> {
        let json =
            serde_json::json!({ "sources": sources, "dest_folder": dest_folder }).to_string();
        let reply = self
            .inner
            .check_destination(self.request(proto::JsonRequest { json }))
            .await
            .map_err(status)?
            .into_inner();
        parse(&reply.json)
    }

    pub async fn service_status_json(&mut self) -> Result<String> {
        self.service_status_json_with_status().await.map_err(status)
    }

    /// The same, keeping the gRPC status.
    pub async fn service_status_json_with_status(
        &mut self,
    ) -> std::result::Result<String, tonic::Status> {
        let reply = self
            .inner
            .get_service_status(self.request(proto::Empty {}))
            .await?
            .into_inner();
        Ok(reply.json)
    }

    // --- Settings (config.toml) ---------------------------------------------

    /// The settings as the service reads them.
    pub async fn get_settings(&mut self) -> Result<own_backup_common::config::AppConfig> {
        let reply = self
            .inner
            .get_settings(self.request(proto::Empty {}))
            .await
            .map_err(status)?
            .into_inner();
        parse(&reply.json)
    }

    /// Have the service change the fields present in `patch`; what it stored
    /// comes back. Refusals (a log mirror folder the caller may not name) are
    /// in the user's words.
    pub async fn save_settings(
        &mut self,
        patch: &own_backup_common::config::SettingsPatch,
    ) -> Result<own_backup_common::config::AppConfig> {
        let json = serde_json::to_string(patch).map_err(json_err)?;
        let reply = self
            .inner
            .save_settings(self.request(proto::JsonRequest { json }))
            .await
            .map_err(status)?
            .into_inner();
        parse(&reply.json)
    }
}

fn decode_event(ev: proto::Event) -> ClientEvent {
    match ev.kind.as_str() {
        "progress" => serde_json::from_str(&ev.json)
            .map(ClientEvent::Progress)
            .unwrap_or(ClientEvent::Unknown {
                kind: ev.kind,
                json: ev.json,
            }),
        "queue" => serde_json::from_str(&ev.json)
            .map(ClientEvent::Queue)
            .unwrap_or(ClientEvent::Unknown {
                kind: ev.kind,
                json: ev.json,
            }),
        "finished" => serde_json::from_str(&ev.json)
            .map(ClientEvent::Finished)
            .unwrap_or(ClientEvent::Unknown {
                kind: ev.kind,
                json: ev.json,
            }),
        _ => ClientEvent::Unknown {
            kind: ev.kind,
            json: ev.json,
        },
    }
}

fn parse<T: for<'de> serde::Deserialize<'de>>(json: &str) -> Result<T> {
    serde_json::from_str(json).map_err(json_err)
}

/// What the operator typed to open an encrypted copy.
///
/// Empty for the ordinary case. When a copy IS encrypted and this is empty the
/// service refuses rather than guessing — ask [`BackupClient::inspect_image`]
/// first and prompt, which is why that method exists.
#[derive(Debug, Default, Clone, serde::Serialize, serde::Deserialize)]
pub struct ArchiveSecret {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery_key: Option<String>,
}

impl ArchiveSecret {
    pub fn none() -> Self {
        Self::default()
    }

    pub fn password(value: impl Into<String>) -> Self {
        Self {
            password: Some(value.into()),
            recovery_key: None,
        }
    }

    pub fn recovery_key(value: impl Into<String>) -> Self {
        Self {
            password: None,
            recovery_key: Some(value.into()),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.password.is_none() && self.recovery_key.is_none()
    }

    /// Fold the secret into a request body. The service reads these two names
    /// at the top level of every engine payload (`ManualSecret`).
    fn add_to(&self, body: &mut serde_json::Value) {
        if let Some(map) = body.as_object_mut() {
            if let Some(password) = &self.password {
                map.insert(
                    "password".into(),
                    serde_json::Value::String(password.clone()),
                );
            }
            if let Some(key) = &self.recovery_key {
                map.insert(
                    "recovery_key".into(),
                    serde_json::Value::String(key.clone()),
                );
            }
        }
    }
}

/// The answer to "prepare encryption for this job". The recovery key is in it
/// **once**: it is not stored anywhere and cannot be asked for again.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub struct BegunArchiveEncryption {
    pub token: String,
    pub recovery_key: String,
    pub fingerprint: String,
    pub job_id: String,
    /// What keeps this machine's authorization: `dpapi`, `tpm2` or `host`;
    /// empty from an older service.
    #[serde(default)]
    pub key_protection: String,
}

/// What a copy says about itself without any key.
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct ImageInfo {
    pub container: String,
    pub encrypted: bool,
    #[serde(default)]
    pub job_id: String,
    #[serde(default)]
    pub fingerprint: String,
    #[serde(default)]
    pub role: String,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub chain_id: String,
    #[serde(default)]
    pub virtual_size: u64,
}

/// The one place a client is made, so every transport gets the same limits.
fn client(channel: Channel) -> BackupServiceClient<Channel> {
    BackupServiceClient::new(channel)
        .max_decoding_message_size(own_backup_common::MAX_RPC_MESSAGE)
        .max_encoding_message_size(own_backup_common::MAX_RPC_MESSAGE)
}

fn status(s: tonic::Status) -> String {
    s.message().to_string()
}

/// The duplicate identities a `FAILED_PRECONDITION` asks about (Linux restore
/// and mount): empty when the status carries none.
pub fn identity_clashes_in(
    s: &tonic::Status,
) -> Vec<own_backup_common::engine_dto::IdentityClashDto> {
    serde_json::from_slice::<serde_json::Value>(s.details())
        .ok()
        .and_then(|v| {
            v.get(own_backup_common::engine_dto::IDENTITY_CLASHES_DETAIL)
                .cloned()
        })
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default()
}

/// The containers' passphrases as the request's `passphrases` object
/// (`{"<partition>": "<passphrase>"}`).
fn passphrase_json(
    passphrases: &std::collections::HashMap<u32, zeroize::Zeroizing<String>>,
) -> serde_json::Value {
    serde_json::Value::Object(
        passphrases
            .iter()
            .map(|(k, v)| (k.to_string(), serde_json::Value::String(v.as_str().into())))
            .collect(),
    )
}

/// The LUKS containers a whole-disk restore asked passphrases for (missing
/// or wrong), from the details of its `FAILED_PRECONDITION` status; empty for
/// any other status.
pub fn luks_passphrases_in(
    s: &tonic::Status,
) -> Vec<own_backup_common::engine_dto::LuksPassphraseNeedDto> {
    serde_json::from_slice::<serde_json::Value>(s.details())
        .ok()
        .and_then(|v| {
            v.get(own_backup_common::engine_dto::LUKS_PASSPHRASES_DETAIL)
                .cloned()
        })
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default()
}

fn json_err(e: serde_json::Error) -> String {
    format!("bad JSON from service: {e}")
}
