use crate::http::server::PeerIp;
use crate::model::transfer::FileDto;
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

/// State of the single v2 upload session slot.
pub(crate) enum SessionStateV2 {
    /// A prepare-upload request is waiting for the application's decision.
    Pending(PendingSessionV2),

    /// An accepted upload session.
    Active(UploadSessionV2),
}

/// A prepare-upload request that is waiting for the application's decision.
///
/// Senders on protocol 2.0/2.1/2.2 do not know the session ID before the
/// prepare-upload response, so they cancel the pending request with a
/// session-less `POST /cancel` from the same address; `cancel` interrupts
/// the waiting request handler.
pub(crate) struct PendingSessionV2 {
    pub(crate) session_id: String,

    /// The IP address of the sender. Only this address may cancel the request.
    pub(crate) sender_ip: PeerIp,

    /// Verified TLS client certificate fingerprint (uppercase hex), or
    /// self-reported fingerprint in plain HTTP mode. `None` for cert-less TLS.
    pub(crate) sender_fingerprint: Option<String>,

    pub(crate) cancel: CancellationToken,
}

pub(crate) struct UploadSessionV2 {
    pub(crate) session_id: String,

    /// The IP address of the sender. Uploads are only accepted from this address.
    pub(crate) sender_ip: PeerIp,

    /// Verified TLS client certificate fingerprint (uppercase hex), or
    /// self-reported fingerprint in plain HTTP mode. `None` for cert-less TLS.
    pub(crate) sender_fingerprint: Option<String>,

    /// The accepted files, mapped by file ID.
    pub(crate) files: HashMap<String, SessionFileV2>,
}

impl UploadSessionV2 {
    /// Whether all files reached a final state.
    pub(crate) fn is_complete(&self) -> bool {
        self.files
            .values()
            .all(|file| matches!(file.status, FileStatusV2::Finished | FileStatusV2::Failed))
    }

    /// Checks whether a request with `ip`, `tls`, and optional TLS client
    /// certificate `cert_fingerprint` is authorized for this session.
    pub(crate) fn matches_sender(
        &self,
        ip: PeerIp,
        tls: bool,
        cert_fingerprint: Option<&str>,
    ) -> bool {
        matches_sender_inner(self.sender_ip, self.sender_fingerprint.as_deref(), ip, tls, cert_fingerprint)
    }
}

impl PendingSessionV2 {
    /// Checks whether a cancel request with `ip`, `tls`, and optional TLS client
    /// cert `cert_fingerprint` matches the pending sender.
    pub(crate) fn matches_sender(
        &self,
        ip: PeerIp,
        tls: bool,
        cert_fingerprint: Option<&str>,
    ) -> bool {
        matches_sender_inner(self.sender_ip, self.sender_fingerprint.as_deref(), ip, tls, cert_fingerprint)
    }
}

fn matches_sender_inner(
    expected_ip: PeerIp,
    expected_fp: Option<&str>,
    actual_ip: PeerIp,
    tls: bool,
    actual_cert_fp: Option<&str>,
) -> bool {
    if expected_ip != actual_ip {
        return false;
    }
    match (expected_fp, tls, actual_cert_fp) {
        // TLS with a verified client cert: the cert fingerprint must match.
        (Some(expected), true, Some(actual)) => expected.eq_ignore_ascii_case(actual),
        // TLS without a client cert cannot match an authenticated session.
        (Some(_), true, None) => false,
        // Plain HTTP requests have no TLS client cert.
        (_, false, _) => true,
        // Anonymous TLS session (e.g. web upload) must not match a cert-bearing peer.
        (None, true, Some(_)) => false,
        (None, true, None) => true,
    }
}

pub(crate) struct SessionFileV2 {
    pub(crate) dto: FileDto,

    /// The file-specific token required for the upload request.
    pub(crate) token: String,

    pub(crate) status: FileStatusV2,

    /// Number of upload requests started for this file.
    /// Limits how often a checksum mismatch resets the file to
    /// [FileStatusV2::Pending] for a retry.
    pub(crate) attempts: u8,

    /// Verified byte offset at which a resumed upload may continue.
    pub(crate) resume_offset: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum FileStatusV2 {
    Pending,
    InProgress,
    Finished,
    Failed,
}

/// Key identifying a resumable partial upload across interrupted sessions.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct ResumeKey {
    pub sender_fingerprint: String,
    pub sha256: String,
    pub file_size: u64,
}

/// Metadata for a partial `.beam.part` file kept on disk for resumption.
#[derive(Clone, Debug)]
pub struct ResumablePart {
    pub part_path: PathBuf,
    pub bytes_written: u64,
    pub updated_at: Instant,
}

/// In-memory index of interrupted `.beam.part` uploads eligible for byte-offset resume.
#[derive(Debug)]
pub struct ResumablePartStore {
    ttl: Duration,
    entries: Mutex<HashMap<ResumeKey, ResumablePart>>,
}

impl ResumablePartStore {
    pub fn new(ttl: Duration) -> Self {
        Self {
            ttl,
            entries: Mutex::new(HashMap::new()),
        }
    }

    /// Records or updates a partial upload entry.
    pub async fn record(&self, key: ResumeKey, part_path: PathBuf, bytes_written: u64) {
        let now = Instant::now();
        let mut entries = self.entries.lock().await;
        entries.retain(|_, v| now.duration_since(v.updated_at) < self.ttl);
        entries.insert(
            key,
            ResumablePart {
                part_path,
                bytes_written,
                updated_at: now,
            },
        );
    }

    /// Looks up a valid, non-expired partial upload entry.
    pub async fn get_offset(&self, key: &ResumeKey) -> Option<u64> {
        let now = Instant::now();
        let mut entries = self.entries.lock().await;
        entries.retain(|_, v| now.duration_since(v.updated_at) < self.ttl);
        entries.get(key).map(|entry| entry.bytes_written)
    }

    /// Removes a partial entry (e.g. upon completion or explicit cancellation).
    pub async fn remove(&self, key: &ResumeKey) -> Option<ResumablePart> {
        self.entries.lock().await.remove(key)
    }
}
