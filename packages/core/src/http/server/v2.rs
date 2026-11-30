use crate::http::dto_v2::{
    InfoResponseDtoV2, PairRequestDtoV1, PairResponseDtoV1, PrepareUploadRequestDtoV2,
    PrepareUploadResponseDtoV2, RegisterDtoV2, RegisterResponseDtoV2,
};
use crate::http::server::common::client_cert_verifier::PeerTrustAllowlist;
use crate::http::server::common::collect_to_json::CollectToJson;
use crate::http::server::common::error::AppError;
use crate::http::server::common::pin::{constant_time_eq, PinGuard};
use crate::http::server::common::query::parse_query;
use crate::http::server::common::response::{empty_body, BoxedBody, JsonResponse};
use crate::http::server::common::save::{FileTimestamps, FileUploadTarget, SaveResult};
use crate::http::server::common::session::{
    FileStatusV2, PendingSessionV2, ResumablePartStore, ResumeKey, SessionFileV2, SessionStateV2,
    UploadSessionV2,
};
use crate::http::server::{common, AppState, BeamPairEvent, PeerIp, PeerTrustPolicy, RequestClientInfo, V2State};
use crate::model::discovery::PROTOCOL_VERSION_V2;
use crate::model::transfer::FileDto;
use crate::util::filename;
use hyper::body::Incoming;
use hyper::{Request, Response, StatusCode};
use std::collections::{HashMap, HashSet};
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{oneshot, Mutex};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const MAX_PAIR_ATTEMPTS: u32 = 5;

#[derive(Debug)]
struct ActivePairing {
    code: String,
    expires_at: Instant,
    remaining_attempts: u32,
}

/// Time-limited, single-use pairing window controlling `POST /api/beam/v1/pair`.
#[derive(Debug)]
pub struct PairingWindow {
    allowlist: PeerTrustAllowlist,
    state: Mutex<Option<ActivePairing>>,
    pin_guard: PinGuard,
    generation: AtomicU64,
}

impl PairingWindow {
    /// Creates a closed pairing window backed by `allowlist`.
    pub fn new(allowlist: PeerTrustAllowlist) -> Arc<Self> {
        Arc::new(Self {
            allowlist,
            state: Mutex::new(None),
            pin_guard: PinGuard::new(MAX_PAIR_ATTEMPTS, 15, Duration::from_secs(300)),
            generation: AtomicU64::new(0),
        })
    }

    /// Opens the pairing window for `ttl` using the one-time `code`.
    pub async fn open(self: &Arc<Self>, code: String, ttl: Duration) {
        let gen_id = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
        {
            let mut guard = self.state.lock().await;
            *guard = Some(ActivePairing {
                code,
                expires_at: Instant::now() + ttl,
                remaining_attempts: MAX_PAIR_ATTEMPTS,
            });
            self.allowlist.set_pairing_active(true);
        }

        let this = Arc::clone(self);
        tokio::spawn(async move {
            tokio::time::sleep(ttl).await;
            if this.generation.load(Ordering::Acquire) == gen_id {
                this.close().await;
            }
        });
    }

    /// Closes any active pairing window immediately.
    pub async fn close(&self) {
        let mut guard = self.state.lock().await;
        self.generation.fetch_add(1, Ordering::AcqRel);
        *guard = None;
        self.allowlist.set_pairing_active(false);
    }

    /// Returns whether the pairing window is currently open.
    pub fn is_open(&self) -> bool {
        self.allowlist.is_pairing_active()
    }

    async fn verify_and_pair(
        &self,
        candidate: &str,
        client_fp: &str,
        client_ip: IpAddr,
    ) -> Result<(), AppError> {
        self.pin_guard.ensure_allowed(client_ip).await?;

        let mut guard = self.state.lock().await;
        let Some(active) = guard.as_mut() else {
            self.allowlist.set_pairing_active(false);
            return Err(AppError::Message(
                StatusCode::FORBIDDEN,
                "Pairing window is not active".to_string(),
            ));
        };

        if Instant::now() > active.expires_at {
            *guard = None;
            self.generation.fetch_add(1, Ordering::AcqRel);
            self.allowlist.set_pairing_active(false);
            return Err(AppError::Message(
                StatusCode::FORBIDDEN,
                "Pairing window expired".to_string(),
            ));
        }

        if constant_time_eq(candidate.as_bytes(), active.code.as_bytes()) {
            *guard = None;
            self.generation.fetch_add(1, Ordering::AcqRel);
            // Trust the peer BEFORE disabling pairing_active so there is no
            // race window where the newly paired peer could be rejected.
            self.allowlist.add_trusted(client_fp.to_ascii_uppercase());
            self.allowlist.set_pairing_active(false);
            drop(guard);
            self.pin_guard.record_success(client_ip).await;
            return Ok(());
        }

        active.remaining_attempts = active.remaining_attempts.saturating_sub(1);
        let exhausted = active.remaining_attempts == 0;
        if exhausted {
            *guard = None;
            self.generation.fetch_add(1, Ordering::AcqRel);
            self.allowlist.set_pairing_active(false);
        }
        drop(guard);

        self.pin_guard.record_failure(client_ip).await;
        if exhausted {
            Err(AppError::Message(
                StatusCode::TOO_MANY_REQUESTS,
                "Too many pairing attempts".to_string(),
            ))
        } else {
            Err(AppError::Message(
                StatusCode::UNAUTHORIZED,
                "Invalid pairing code".to_string(),
            ))
        }
    }
}

/// Events emitted by the v2 HTTP server that must be handled by the application.
#[derive(Debug)]
pub enum ServerEventV2 {
    /// A device registered itself via `POST /api/localsend/v2/register`.
    ///
    /// On TLS, this event is only emitted when `info.fingerprint` matches the
    /// SHA-256 fingerprint of the client certificate verified during the mTLS
    /// handshake, so the fingerprint cannot be spoofed. Clients without a
    /// certificate are ignored.
    Register {
        /// The IP address of the remote device.
        ip: PeerIp,

        /// The device information sent by the remote device.
        info: RegisterDtoV2,
    },

    /// A sender requests to upload files via `POST /api/localsend/v2/prepare-upload`.
    ///
    /// The application must answer on `decision_tx`.
    /// Dropping `decision_tx` results in a 500 response.
    PrepareUpload {
        /// The session ID the upload session will have when the request is
        /// accepted. Pre-generated so the application can track the session
        /// consistently from the start.
        session_id: String,

        /// The IP address of the sender.
        ip: PeerIp,

        /// The device information of the sender.
        ///
        /// On TLS with a client certificate, `info.fingerprint` matches
        /// `sender_fingerprint` (up to case): the request is rejected
        /// otherwise. Without one, `info` is self-reported.
        info: RegisterDtoV2,

        /// The fingerprint identifying the sender. Use this instead of
        /// `info.fingerprint`, which is self-reported.
        ///
        /// On TLS, the SHA-256 fingerprint (uppercase hex) of the sender's
        /// client certificate verified during the mTLS handshake, so it cannot
        /// be spoofed. Without TLS, the self-reported `info.fingerprint`.
        ///
        /// `None` when the sender presented no client certificate on TLS (e.g. a
        /// browser while the web pages are served): the sender is anonymous and
        /// must not be treated as a known device.
        sender_fingerprint: Option<String>,

        /// The offered files, mapped by file ID.
        files: HashMap<String, FileDto>,

        /// Channel to send the decision (accept all, a subset, or decline).
        decision_tx: oneshot::Sender<PrepareUploadDecisionV2>,
    },

    /// An accepted file is being uploaded via `POST /api/localsend/v2/upload`.
    ///
    /// The application must answer on `target_tx` with where the file content
    /// should go (a stream to consume itself, a path, or a file descriptor).
    /// Dropping `target_tx` results in a 500 response.
    FileUpload {
        /// The session ID of the upload session.
        session_id: String,

        /// The ID of the file being uploaded.
        file_id: String,

        /// The metadata of the file being uploaded.
        file: FileDto,

        /// Channel to send the target the file content should be written to.
        target_tx: oneshot::Sender<FileUploadTarget>,
    },

    /// An upload session ended.
    SessionEnd {
        /// The session ID of the ended session.
        session_id: String,

        /// Why the session ended.
        reason: SessionEndReasonV2,
    },

    /// A prepare-upload request was aborted before a session was created,
    /// e.g. the sender disconnected while the application was still deciding.
    /// The `decision_tx` of the [ServerEventV2::PrepareUpload] with the same
    /// session ID is dead; answering it has no effect.
    PrepareUploadAborted {
        /// The session ID of the aborted prepare-upload request.
        session_id: String,
    },

    /// `POST /api/localsend/v2/cancel` was received for a session this server
    /// does not manage. This happens when the remote device cancels a transfer
    /// that this application is currently *sending* to it: the session ID is
    /// the one issued by the remote device during prepare-upload.
    ///
    /// The application must verify that `ip` matches the target of the
    /// send session before cancelling it.
    CancelReceived {
        /// The IP address of the remote device requesting the cancellation.
        ip: PeerIp,

        /// The session ID as known by the remote device.
        session_id: String,
    },

    /// The listening socket failed permanently, e.g. because the OS
    /// invalidated it while the application was suspended (iOS reclaims the
    /// sockets of suspended apps). The server has stopped itself; the
    /// application must restart it to become reachable again.
    ListenerFailed {
        /// Description of the failure.
        error: String,
    },
}

/// The application's decision for a prepare-upload request.
#[derive(Debug)]
pub enum PrepareUploadDecisionV2 {
    /// Accept the given file IDs (a subset of the offered files).
    /// An empty set responds with 204 (no file transfer needed).
    Accept(HashSet<String>),

    /// Decline the request (403).
    Decline,
}

/// Why an upload session ended.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SessionEndReasonV2 {
    /// All accepted files reached a final state (finished or failed).
    Finished,

    /// The sender cancelled the session via `POST /api/localsend/v2/cancel`.
    Cancelled,
}

pub(crate) async fn pair(
    body: Incoming,
    state: AppState,
    client_info: RequestClientInfo,
) -> Result<JsonResponse<PairResponseDtoV1>, AppError> {
    let PeerTrustPolicy::PairedOnly { pairing_window, .. } = &state.beam.trust_policy else {
        return Err(AppError::Status(StatusCode::NOT_FOUND));
    };

    if !client_info.tls {
        return Err(AppError::Message(
            StatusCode::FORBIDDEN,
            "TLS required for pairing".to_string(),
        ));
    }
    let Some(client_fp) = client_info.cert_fingerprint() else {
        return Err(AppError::Message(
            StatusCode::FORBIDDEN,
            "Client certificate required for pairing".to_string(),
        ));
    };

    let payload = body.collect_to_json::<PairRequestDtoV1>().await?;
    if !payload.info.fingerprint.eq_ignore_ascii_case(&client_fp) {
        return Err(AppError::Message(
            StatusCode::FORBIDDEN,
            "Fingerprint does not match the client certificate".to_string(),
        ));
    }

    pairing_window
        .verify_and_pair(&payload.code, &client_fp, client_info.ip.ip)
        .await?;

    if let Some(tx) = &state.beam.pair_event_tx {
        let _ = tx.try_send(BeamPairEvent {
            ip: client_info.ip,
            fingerprint: client_fp,
            info: payload.info,
        });
    }

    let info = state.info.lock().await.clone();
    Ok(JsonResponse {
        status: StatusCode::OK,
        body: PairResponseDtoV1 {
            paired: true,
            info: RegisterResponseDtoV2 {
                alias: info.alias,
                version: PROTOCOL_VERSION_V2.to_string(),
                device_model: info.device_model,
                device_type: info.device_type,
                fingerprint: info.token,
                download: false,
            },
        },
    })
}

pub(crate) async fn register(
    body: Incoming,
    state: AppState,
    client_info: RequestClientInfo,
) -> Result<JsonResponse<RegisterResponseDtoV2>, AppError> {
    let payload = body.collect_to_json::<RegisterDtoV2>().await?;

    // On TLS, only trust registrations whose claimed fingerprint is proven
    // by the client certificate of the mTLS handshake.
    let fingerprint_valid = match client_info.sender_fingerprint(&payload.fingerprint) {
        Some(fingerprint) => payload.fingerprint.eq_ignore_ascii_case(&fingerprint),
        None => false,
    };

    if let Some(v2) = &state.v2 {
        if fingerprint_valid {
            // Not awaited: registrations arrive in bursts (every device on the
            // network answers an announcement, and a peer scanning its subnet
            // registers with everyone), so the channel fills up easily. Waiting
            // would block this request handler — and every later one — until
            // the application catches up, which is what makes the device stop
            // answering `register` altogether.
            //
            // The event carries no responder, and peers repeat their
            // announcement, so a dropped registration is recoverable.
            if let Err(err) = v2.event_tx.try_send(ServerEventV2::Register {
                ip: client_info.ip,
                info: payload,
            }) {
                tracing::debug!("Dropped a register event: {err}");
            }
        } else {
            tracing::warn!(
                "Ignoring register from {}: claimed fingerprint is not proven by a client certificate",
                client_info.ip
            );
        }
    }

    let info = state.info.lock().await.clone();
    let download = state.web.share.download().is_some();

    Ok(JsonResponse {
        status: StatusCode::OK,
        body: RegisterResponseDtoV2 {
            alias: info.alias,
            version: PROTOCOL_VERSION_V2.to_string(),
            device_model: info.device_model,
            device_type: info.device_type,
            fingerprint: info.token,
            download,
        },
    })
}

pub(crate) async fn info(state: AppState) -> Result<JsonResponse<InfoResponseDtoV2>, AppError> {
    let info = state.info.lock().await.clone();
    let download = state.web.share.download().is_some();

    Ok(JsonResponse {
        status: StatusCode::OK,
        body: InfoResponseDtoV2 {
            alias: info.alias,
            version: PROTOCOL_VERSION_V2.to_string(),
            device_model: info.device_model,
            device_type: info.device_type,
            fingerprint: info.token,
            download,
        },
    })
}

pub(crate) async fn prepare_upload(
    req: Request<Incoming>,
    state: AppState,
    client_info: RequestClientInfo,
) -> Result<Response<BoxedBody>, AppError> {
    let v2 = require_v2(&state)?;
    let query = parse_query(req.uri().query());

    if let Some(pin) = v2.pin.as_deref() {
        v2.pin_guard
            .verify_secret(pin, query.get("pin").map(String::as_str), client_info.ip.ip)
            .await?;
    }

    let mut payload = req
        .into_body()
        .collect_to_json::<PrepareUploadRequestDtoV2>()
        .await?;

    if payload.files.is_empty() {
        return Err(AppError::BadRequest("No files provided".to_string()));
    }

    if let Some(limits) = v2.upload_limits {
        if payload.files.len() > limits.max_files {
            return Err(AppError::Message(
                StatusCode::PAYLOAD_TOO_LARGE,
                format!("Too many files (max {})", limits.max_files),
            ));
        }
        let mut total_size: u64 = 0;
        for file in payload.files.values() {
            if file.size > limits.max_file_size {
                return Err(AppError::Message(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    format!("File {} exceeds max size {}", file.file_name, limits.max_file_size),
                ));
            }
            total_size = total_size.checked_add(file.size).ok_or_else(|| {
                AppError::Message(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "Total upload size overflow".to_string(),
                )
            })?;
            if total_size > limits.max_total_size {
                return Err(AppError::Message(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    format!("Total upload size exceeds max {}", limits.max_total_size),
                ));
            }
        }
    }

    // Senders on macOS send NFD names (e.g. Korean as separate jamo). Normalize
    // once here so every consumer (UI, history, save path) sees NFC.
    for file in payload.files.values_mut() {
        file.file_name = filename::normalize(&file.file_name);
    }

    // Like `register`: a sender with a client certificate must claim the
    // fingerprint of that certificate, so that `info` cannot pass itself off
    // as another device. Plain HTTP and anonymous senders have nothing to
    // check the claim against.
    let sender_fingerprint = client_info.sender_fingerprint(&payload.info.fingerprint);
    if sender_fingerprint
        .as_deref()
        .is_some_and(|fingerprint| !payload.info.fingerprint.eq_ignore_ascii_case(fingerprint))
    {
        return Err(AppError::Message(
            StatusCode::FORBIDDEN,
            "Fingerprint does not match the client certificate".to_string(),
        ));
    }

    let session_id = Uuid::new_v4().to_string();
    let cancelled = CancellationToken::new();

    // Claim the single session slot.
    {
        let mut slot = v2.session.lock().await;
        if slot.is_some() {
            return Err(AppError::Message(
                StatusCode::CONFLICT,
                "Blocked by another session".to_string(),
            ));
        }
        *slot = Some(SessionStateV2::Pending(PendingSessionV2 {
            session_id: session_id.clone(),
            sender_ip: client_info.ip,
            sender_fingerprint: sender_fingerprint.clone(),
            cancel: cancelled.clone(),
        }));
    }

    // Frees the slot again if this request is aborted before a session is created.
    let mut pending_guard = PendingSessionGuard::new(v2.clone(), session_id.clone());

    let (decision_tx, decision_rx) = oneshot::channel();
    let event = ServerEventV2::PrepareUpload {
        session_id: session_id.clone(),
        ip: client_info.ip,
        info: payload.info,
        sender_fingerprint: sender_fingerprint.clone(),
        files: payload.files.clone(),
        decision_tx,
    };
    if v2.event_tx.send(event).await.is_err() {
        return Err(AppError::Status(StatusCode::INTERNAL_SERVER_ERROR));
    }

    // The sender may cancel the request while the application is deciding,
    // or a configured decision_timeout may expire.
    let decision = match v2.upload_limits.map(|l| l.decision_timeout) {
        Some(timeout) => {
            tokio::select! {
                decision = decision_rx => {
                    decision.map_err(|_| AppError::Status(StatusCode::INTERNAL_SERVER_ERROR))?
                }
                _ = cancelled.cancelled() => {
                    return Err(AppError::Message(
                        StatusCode::FORBIDDEN,
                        "Cancelled by sender".to_string(),
                    ));
                }
                _ = tokio::time::sleep(timeout) => {
                    return Err(AppError::Message(
                        StatusCode::REQUEST_TIMEOUT,
                        "Decision timed out".to_string(),
                    ));
                }
            }
        }
        None => {
            tokio::select! {
                decision = decision_rx => {
                    decision.map_err(|_| AppError::Status(StatusCode::INTERNAL_SERVER_ERROR))?
                }
                _ = cancelled.cancelled() => {
                    return Err(AppError::Message(
                        StatusCode::FORBIDDEN,
                        "Cancelled by sender".to_string(),
                    ));
                }
            }
        }
    };

    let accepted_ids = match decision {
        PrepareUploadDecisionV2::Decline => {
            pending_guard.clear().await;
            return Err(AppError::Message(
                StatusCode::FORBIDDEN,
                "Rejected".to_string(),
            ));
        }
        PrepareUploadDecisionV2::Accept(ids) => ids,
    };

    let mut files = HashMap::new();
    let mut offsets = HashMap::new();
    for (id, dto) in payload
        .files
        .into_iter()
        .filter(|(id, _)| accepted_ids.contains(id))
    {
        let resume_offset = match (
            &v2.resumable_parts,
            &sender_fingerprint,
            dto.sha256.as_ref(),
        ) {
            (Some(store), Some(fp), Some(sha256)) => {
                let key = ResumeKey {
                    sender_fingerprint: fp.to_ascii_uppercase(),
                    sha256: sha256.to_ascii_lowercase(),
                    file_size: dto.size,
                };
                match store.get_offset(&key).await {
                    Some(off) if off > 0 && off < dto.size => {
                        offsets.insert(id.clone(), off);
                        off
                    }
                    _ => 0,
                }
            }
            _ => 0,
        };
        let file = SessionFileV2 {
            dto,
            token: Uuid::new_v4().to_string(),
            status: FileStatusV2::Pending,
            attempts: 0,
            resume_offset,
        };
        files.insert(id, file);
    }

    if files.is_empty() {
        // Nothing to transfer.
        pending_guard.clear().await;
        let mut res = Response::new(empty_body());
        *res.status_mut() = StatusCode::NO_CONTENT;
        return Ok(res);
    }

    let tokens: HashMap<String, String> = files
        .iter()
        .map(|(id, file)| (id.clone(), file.token.clone()))
        .collect();

    {
        let mut slot = v2.session.lock().await;
        *slot = Some(SessionStateV2::Active(UploadSessionV2 {
            session_id: session_id.clone(),
            sender_ip: client_info.ip,
            sender_fingerprint,
            files,
        }));
    }
    pending_guard.disarm();

    tracing::info!("Upload session created: {session_id}");

    Ok(JsonResponse {
        status: StatusCode::OK,
        body: PrepareUploadResponseDtoV2 {
            session_id,
            files: tokens,
            offsets,
        },
    }
    .into_response())
}

pub(crate) async fn upload(
    req: Request<Incoming>,
    state: AppState,
    client_info: RequestClientInfo,
) -> Result<Response<BoxedBody>, AppError> {
    let v2 = require_v2(&state)?;
    let query = parse_query(req.uri().query());

    let (Some(session_id), Some(file_id), Some(token)) = (
        query.get("sessionId"),
        query.get("fileId"),
        query.get("token"),
    ) else {
        return Err(AppError::Message(
            StatusCode::BAD_REQUEST,
            "Missing parameters".to_string(),
        ));
    };

    let request_offset: Option<u64> = match query.get("offset") {
        Some(raw) => Some(
            raw.parse::<u64>()
                .map_err(|_| AppError::BadRequest("Invalid offset".to_string()))?,
        ),
        None => None,
    };

    let cert_fp = client_info.cert_fingerprint();

    // Validate the request and mark the file as in progress.
    let (file_dto, session_sender_fp, expected_resume_offset) = {
        let mut slot = v2.session.lock().await;
        let Some(SessionStateV2::Active(session)) = slot.as_mut() else {
            return Err(invalid_token_error());
        };
        if session.session_id != *session_id
            || !session.matches_sender(client_info.ip, client_info.tls, cert_fp.as_deref())
        {
            return Err(invalid_token_error());
        }
        let sender_fp = session.sender_fingerprint.clone();
        let Some(file) = session.files.get_mut(file_id) else {
            return Err(invalid_token_error());
        };
        if file.token != *token || file.status != FileStatusV2::Pending {
            return Err(invalid_token_error());
        }
        if let Some(req_off) = request_offset {
            if req_off > file.dto.size {
                return Err(AppError::BadRequest("Offset exceeds file size".to_string()));
            }
            if file.resume_offset > 0 && req_off != file.resume_offset {
                return Err(AppError::Message(
                    StatusCode::CONFLICT,
                    "Resume offset mismatch".to_string(),
                ));
            }
        }
        file.status = FileStatusV2::InProgress;
        file.attempts = file.attempts.saturating_add(1);
        (file.dto.clone(), sender_fp, file.resume_offset)
    };

    let resume_key = match (session_sender_fp, file_dto.sha256.as_ref()) {
        (Some(fp), Some(sha256)) => Some(ResumeKey {
            sender_fingerprint: fp.to_ascii_uppercase(),
            sha256: sha256.to_ascii_lowercase(),
            file_size: file_dto.size,
        }),
        _ => None,
    };

    // Marks the file as failed if this request is aborted mid-transfer.
    let mut upload_guard = UploadGuard::new(
        v2.clone(),
        session_id.clone(),
        file_id.clone(),
        resume_key.clone(),
    );

    let file_size = file_dto.size;
    let expected_sha256 = match v2.verify_checksums {
        true => file_dto.sha256.clone(),
        false => None,
    };
    let timestamps = match &file_dto.metadata {
        Some(metadata) => FileTimestamps {
            modified: metadata.modified_time(),
            accessed: metadata.accessed_time(),
        },
        None => FileTimestamps::default(),
    };
    let (target_tx, target_rx) = oneshot::channel::<FileUploadTarget>();

    let event = ServerEventV2::FileUpload {
        session_id: session_id.clone(),
        file_id: file_id.clone(),
        file: file_dto,
        target_tx,
    };
    if v2.event_tx.send(event).await.is_err() {
        upload_guard.finish(SaveResult::Failed).await;
        return Err(AppError::Status(StatusCode::INTERNAL_SERVER_ERROR));
    }

    let Ok(target) = target_rx.await else {
        upload_guard.finish(SaveResult::Failed).await;
        return Err(AppError::Status(StatusCode::INTERNAL_SERVER_ERROR));
    };

    if let FileUploadTarget::StagedPath {
        ref part_path,
        keep_part_on_drop,
        ..
    } = target
    {
        if keep_part_on_drop {
            upload_guard.set_staged_part(part_path.clone(), file_size);
        }
    }

    let effective_offset = request_offset.or(if expected_resume_offset > 0 {
        Some(expected_resume_offset)
    } else {
        None
    });

    let result = common::save::save_req_to_target_with_offset(
        req,
        target,
        file_size,
        expected_sha256.as_deref(),
        timestamps,
        effective_offset,
    )
    .await;

    upload_guard.finish(result).await;

    match result {
        SaveResult::Success => Ok(Response::new(empty_body())),
        SaveResult::Failed => Err(AppError::Status(StatusCode::INTERNAL_SERVER_ERROR)),
        SaveResult::HashMismatch => Err(AppError::Message(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Checksum mismatch".to_string(),
        )),
    }
}

pub(crate) async fn cancel(
    req: Request<Incoming>,
    state: AppState,
    client_info: RequestClientInfo,
) -> Result<Response<BoxedBody>, AppError> {
    let v2 = require_v2(&state)?;
    let query = parse_query(req.uri().query());
    let session_id = query.get("sessionId");
    let cert_fp = client_info.cert_fingerprint();

    // A pending prepare-upload request: the sender does not know the session
    // ID yet (it is part of the response), so a cancel from the pending
    // sender's address is accepted without one.
    let pending_cancelled = {
        let slot = v2.session.lock().await;
        match slot.as_ref() {
            Some(SessionStateV2::Pending(pending))
                if pending.matches_sender(client_info.ip, client_info.tls, cert_fp.as_deref())
                    && session_id.is_none_or(|id| *id == pending.session_id) =>
            {
                tracing::info!(
                    "Pending upload session cancelled by sender: {}",
                    pending.session_id
                );
                // The waiting prepare-upload handler frees the slot and
                // notifies the application.
                pending.cancel.cancel();
                true
            }
            _ => false,
        }
    };

    if pending_cancelled {
        return Ok(Response::new(empty_body()));
    }

    if let Some(session_id) = session_id {
        let cancelled = {
            let mut slot = v2.session.lock().await;
            match slot.as_ref() {
                Some(SessionStateV2::Active(session))
                    if session.session_id == *session_id
                        && session.matches_sender(
                            client_info.ip,
                            client_info.tls,
                            cert_fp.as_deref(),
                        ) =>
                {
                    *slot = None;
                    true
                }
                _ => false,
            }
        };

        if cancelled {
            tracing::info!("Upload session cancelled by sender: {session_id}");
            let _ = v2
                .event_tx
                .send(ServerEventV2::SessionEnd {
                    session_id: session_id.clone(),
                    reason: SessionEndReasonV2::Cancelled,
                })
                .await;
        } else {
            // Not one of our upload sessions: the remote device may be
            // cancelling a transfer this application is sending to it.
            let _ = v2
                .event_tx
                .send(ServerEventV2::CancelReceived {
                    ip: client_info.ip,
                    session_id: session_id.clone(),
                })
                .await;
        }
    }

    Ok(Response::new(empty_body()))
}

fn require_v2(state: &AppState) -> Result<Arc<V2State>, AppError> {
    state
        .v2
        .clone()
        .ok_or(AppError::Status(StatusCode::NOT_FOUND))
}

fn invalid_token_error() -> AppError {
    AppError::Message(
        StatusCode::FORBIDDEN,
        "Invalid token or IP address".to_string(),
    )
}

/// Frees a claimed `Pending` session slot unless a session was created.
///
/// The cleanup also runs on drop so the slot is not leaked
/// when the request future is cancelled (e.g. the sender disconnected
/// while the application was still deciding).
struct PendingSessionGuard {
    v2: Arc<V2State>,
    session_id: String,
    armed: bool,
}

impl PendingSessionGuard {
    fn new(v2: Arc<V2State>, session_id: String) -> Self {
        Self {
            v2,
            session_id,
            armed: true,
        }
    }

    /// Disarms the guard after the pending slot was replaced by an active session.
    fn disarm(&mut self) {
        self.armed = false;
    }

    /// Frees the pending slot immediately.
    async fn clear(&mut self) {
        self.armed = false;
        clear_pending_session(&self.v2).await;
    }
}

impl Drop for PendingSessionGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let v2 = self.v2.clone();
        let session_id = std::mem::take(&mut self.session_id);
        tokio::spawn(async move {
            clear_pending_session(&v2).await;
            // The application may still be waiting for a decision; tell it
            // that answering is pointless now.
            let _ = v2
                .event_tx
                .send(ServerEventV2::PrepareUploadAborted { session_id })
                .await;
        });
    }
}

async fn clear_pending_session(v2: &V2State) {
    let mut slot = v2.session.lock().await;
    if matches!(*slot, Some(SessionStateV2::Pending(_))) {
        *slot = None;
    }
}

/// Sets the final status of a file after an upload attempt.
///
/// The cleanup also runs on drop (as a failure) so the file is not stuck
/// in progress when the request future is cancelled mid-transfer.
struct UploadGuard {
    v2: Arc<V2State>,
    session_id: String,
    file_id: String,
    resume_key: Option<ResumeKey>,
    staged_part: Option<(PathBuf, u64)>,
    armed: bool,
}

impl UploadGuard {
    fn new(
        v2: Arc<V2State>,
        session_id: String,
        file_id: String,
        resume_key: Option<ResumeKey>,
    ) -> Self {
        Self {
            v2,
            session_id,
            file_id,
            resume_key,
            staged_part: None,
            armed: true,
        }
    }

    fn set_staged_part(&mut self, part_path: PathBuf, expected_size: u64) {
        self.staged_part = Some((part_path, expected_size));
    }

    async fn finish(&mut self, result: SaveResult) {
        self.armed = false;
        update_resumable_store(
            self.v2.resumable_parts.as_ref(),
            self.resume_key.as_ref(),
            self.staged_part.as_ref(),
            result,
        )
        .await;
        finalize_file(&self.v2, &self.session_id, &self.file_id, result).await;
    }
}

impl Drop for UploadGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let v2 = self.v2.clone();
        let session_id = std::mem::take(&mut self.session_id);
        let file_id = std::mem::take(&mut self.file_id);
        let resume_key = self.resume_key.take();
        let staged_part = self.staged_part.take();
        tokio::spawn(async move {
            update_resumable_store(
                v2.resumable_parts.as_ref(),
                resume_key.as_ref(),
                staged_part.as_ref(),
                SaveResult::Failed,
            )
            .await;
            finalize_file(&v2, &session_id, &file_id, SaveResult::Failed).await;
        });
    }
}

async fn update_resumable_store(
    store: Option<&Arc<ResumablePartStore>>,
    key: Option<&ResumeKey>,
    staged_part: Option<&(PathBuf, u64)>,
    result: SaveResult,
) {
    let (Some(store), Some(key)) = (store, key) else {
        return;
    };
    match result {
        SaveResult::Success | SaveResult::HashMismatch => {
            store.remove(key).await;
        }
        SaveResult::Failed => {
            if let Some((part_path, expected_size)) = staged_part {
                if let Ok(meta) = tokio::fs::metadata(part_path).await {
                    let len = meta.len();
                    if len > 0 && len < *expected_size {
                        store.record(key.clone(), part_path.clone(), len).await;
                    } else if len == 0 {
                        store.remove(key).await;
                    }
                }
            }
        }
    }
}

/// How often an upload of the same file may be started, i.e. how often a
/// sender may retry a file after a checksum mismatch.
/// Senders must not retry more often than this (see the upload isolate).
const MAX_UPLOAD_ATTEMPTS: u8 = 3;

/// Sets the final status of a file and ends the session once all files are done.
///
/// A checksum mismatch resets the file to [FileStatusV2::Pending] (as long as
/// [MAX_UPLOAD_ATTEMPTS] is not exhausted) so the sender can retry the upload
/// with the same token; the session stays active in that case.
async fn finalize_file(v2: &V2State, session_id: &str, file_id: &str, result: SaveResult) {
    let session_ended = {
        let mut slot = v2.session.lock().await;
        let Some(SessionStateV2::Active(session)) = slot.as_mut() else {
            return;
        };
        if session.session_id != session_id {
            return;
        }
        if let Some(file) = session.files.get_mut(file_id) {
            if file.status == FileStatusV2::InProgress {
                file.status = match result {
                    SaveResult::Success => FileStatusV2::Finished,
                    SaveResult::HashMismatch if file.attempts < MAX_UPLOAD_ATTEMPTS => {
                        FileStatusV2::Pending
                    }
                    SaveResult::Failed | SaveResult::HashMismatch => FileStatusV2::Failed,
                };
            }
        }
        match session.is_complete() {
            true => {
                *slot = None;
                true
            }
            false => false,
        }
    };

    if session_ended {
        tracing::info!("Upload session finished: {session_id}");
        let _ = v2
            .event_tx
            .send(ServerEventV2::SessionEnd {
                session_id: session_id.to_string(),
                reason: SessionEndReasonV2::Finished,
            })
            .await;
    }
}
