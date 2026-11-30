use crate::crypto;
use bytes::Bytes;
use http_body_util::BodyExt;
use hyper::body::Incoming;
use hyper::Request;
use std::future::Future;
use std::io::SeekFrom;
use std::path::{Path, PathBuf};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot};

/// Channel capacity for file upload chunks (provides backpressure).
const UPLOAD_CHANNEL_CAPACITY: usize = 16;

/// Size of the write buffer that coalesces incoming body chunks (typically one
/// TLS record, ~16 KiB) into larger file writes.
const WRITE_BUFFER_SIZE: usize = 512 * 1024;

/// Phase of a streamed file transfer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransferPhase {
    Transferring,
    Verifying,
    Completed,
    Failed,
}

/// Structured progress event for a file transfer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TransferProgress {
    pub bytes_transferred: u64,
    pub total_bytes: u64,
    pub phase: TransferPhase,
}

/// Where the content of an uploaded file should go, decided by the application.
#[derive(Debug)]
pub enum FileUploadTarget {
    /// The application consumes the binary chunks itself.
    ///
    /// The server forwards chunks into `binary_tx` and closes it at end of file.
    /// The application should compare the number of received bytes with `file.size`
    /// and report the result on the sender side of `result_rx` which determines
    /// the HTTP response (200 on `Ok`, 500 on `Err` or when the sender is dropped).
    ///
    /// Note: the checksum is only verified after the application reported its
    /// result, so a checksum mismatch is not observable by the application here
    /// (unlike [FileUploadTarget::Path], [FileUploadTarget::StagedPath], and [FileUploadTarget::Fd]).
    Stream {
        /// Channel the server sends the binary chunks of the file into.
        binary_tx: mpsc::Sender<Bytes>,

        /// Channel on which the application reports whether the file was
        /// processed successfully.
        result_rx: oneshot::Receiver<Result<(), String>>,
    },

    /// The server writes the file to this path (created or truncated)
    /// and reports the result on `result_tx`.
    ///
    /// Timestamps provided in the sender's file metadata are applied to the
    /// written file, so the application does not need to set them itself.
    Path {
        /// The path to write the file to.
        path: PathBuf,

        /// Channel on which the server reports whether the file was saved
        /// successfully, including the checksum verification if one was given.
        result_tx: oneshot::Sender<Result<(), String>>,

        /// Optional channel on which the server reports the number of bytes
        /// written so far. Events are dropped when the channel is full.
        progress_tx: Option<mpsc::Sender<u64>>,
    },

    /// The server writes the file safely to a staging `part_path` (supporting
    /// byte-offset resume and `O_NOFOLLOW` on Unix), verifies size & SHA-256,
    /// syncs/applies timestamps, and atomically renames `part_path` -> `final_path`.
    StagedPath {
        /// Final destination path after verification succeeds.
        final_path: PathBuf,

        /// Temporary `.beam.part` staging path written to during transfer.
        part_path: PathBuf,

        /// Byte offset at which this upload resumes (`0` for a fresh transfer).
        resume_offset: u64,

        /// Whether `part_path` should be preserved on transient transport drop
        /// so a subsequent attempt can resume. Hash mismatches and oversized
        /// payloads always remove `part_path`.
        keep_part_on_drop: bool,

        /// Channel on which the server reports whether the file was saved
        /// successfully, including checksum verification and atomic rename.
        result_tx: oneshot::Sender<Result<(), String>>,

        /// Optional channel emitting structured [`TransferProgress`] events.
        progress_tx: Option<mpsc::Sender<TransferProgress>>,
    },

    /// The server writes the file to this raw file descriptor (Android only)
    /// and reports the result on `result_tx`.
    ///
    /// Timestamps provided in the sender's file metadata are applied through
    /// the descriptor, which also covers SAF documents that have no path.
    #[cfg(target_os = "android")]
    Fd {
        /// The raw file descriptor to write the file to.
        /// Ownership is transferred; the descriptor is closed after writing.
        fd: std::os::fd::RawFd,

        /// Channel on which the server reports whether the file was saved
        /// successfully, including the checksum verification if one was given.
        result_tx: oneshot::Sender<Result<(), String>>,

        /// Optional channel on which the server reports the number of bytes
        /// written so far. Events are dropped when the channel is full.
        progress_tx: Option<mpsc::Sender<u64>>,
    },
}

/// The sender-provided timestamps of an uploaded file, applied to the written
/// file for [FileUploadTarget::Path] and [FileUploadTarget::Fd].
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct FileTimestamps {
    pub modified: Option<std::time::SystemTime>,
    pub accessed: Option<std::time::SystemTime>,
}

impl FileTimestamps {
    fn is_empty(&self) -> bool {
        self.modified.is_none() && self.accessed.is_none()
    }
}

/// Outcome of receiving an uploaded file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SaveResult {
    /// The file has been received and, if a checksum was given, it matched.
    Success,

    /// The body could not be read or the target failed to process it.
    Failed,

    /// The received bytes do not match the expected SHA-256 checksum.
    HashMismatch,
}

/// Forwards the body of `req` to `target`.
#[allow(dead_code)]
pub(crate) async fn save_req_to_target(
    req: Request<Incoming>,
    target: FileUploadTarget,
    file_size: u64,
    expected_sha256: Option<&str>,
    timestamps: FileTimestamps,
) -> SaveResult {
    save_req_to_target_with_offset(req, target, file_size, expected_sha256, timestamps, None).await
}

/// Forwards the body of `req` to `target`, validating `request_offset` when
/// resuming a [`FileUploadTarget::StagedPath`] transfer.
pub(crate) async fn save_req_to_target_with_offset(
    req: Request<Incoming>,
    target: FileUploadTarget,
    file_size: u64,
    expected_sha256: Option<&str>,
    timestamps: FileTimestamps,
    request_offset: Option<u64>,
) -> SaveResult {
    if let FileUploadTarget::StagedPath {
        final_path,
        part_path,
        resume_offset,
        keep_part_on_drop,
        result_tx,
        progress_tx,
    } = target
    {
        return save_req_to_staged_path(
            req,
            final_path,
            part_path,
            resume_offset,
            keep_part_on_drop,
            result_tx,
            progress_tx,
            file_size,
            expected_sha256,
            timestamps,
            request_offset,
        )
        .await;
    }

    if request_offset.is_some_and(|offset| offset > 0) {
        return SaveResult::Failed;
    }

    use sha2::{Digest, Sha256};

    // Resolve the target into a chunk sender and a result receiver.
    // For [FileUploadTarget::Path] and [FileUploadTarget::Fd], the application's
    // result channel is answered by this function once the complete outcome
    // (including the checksum verification) is known.
    let (binary_tx, result_rx, app_result_tx) = match target {
        FileUploadTarget::Stream {
            binary_tx,
            result_rx,
        } => (binary_tx, result_rx, None),
        FileUploadTarget::Path {
            path,
            result_tx,
            progress_tx,
        } => {
            let (binary_tx, result_rx) = spawn_file_writer(
                async move {
                    tokio::fs::File::create(&path)
                        .await
                        .map_err(|e| format!("Failed to create {}: {e}", path.display()))
                },
                file_size,
                progress_tx,
                timestamps,
            );
            (binary_tx, result_rx, Some(result_tx))
        }
        #[cfg(target_os = "android")]
        FileUploadTarget::Fd {
            fd,
            result_tx,
            progress_tx,
        } => {
            let (binary_tx, result_rx) = spawn_file_writer(
                async move {
                    use std::os::fd::FromRawFd;

                    // SAFETY: the descriptor is owned by this transfer; wrapping it in
                    // a File transfers that ownership so it is closed once writing finishes.
                    let std_file = unsafe { std::fs::File::from_raw_fd(fd) };
                    Ok(tokio::fs::File::from_std(std_file))
                },
                file_size,
                progress_tx,
                timestamps,
            );
            (binary_tx, result_rx, Some(result_tx))
        }
        FileUploadTarget::StagedPath { .. } => unreachable!(),
    };

    // Forward the request body to the target, hashing it on the way if requested.
    let mut hasher = expected_sha256.map(|_| Sha256::new());
    let mut body = req.into_body();
    let mut stream_error = false;
    while let Some(frame) = body.frame().await {
        match frame {
            Ok(frame) => {
                let Ok(data) = frame.into_data() else {
                    continue; // ignore non-data frames (e.g. trailers)
                };
                if data.is_empty() {
                    continue;
                }
                if let Some(hasher) = &mut hasher {
                    hasher.update(&data);
                }
                if binary_tx.send(data).await.is_err() {
                    // The receiver is gone (dropped by the application or
                    // closed by the file writer after an error).
                    stream_error = true;
                    break;
                }
            }
            Err(err) => {
                tracing::warn!("Error reading upload body of file: {err:#}");
                stream_error = true;
                break;
            }
        }
    }

    // Signal end of file to the receiving side.
    drop(binary_tx);

    // Determine the outcome; `error` carries the reason for the application.
    let (result, error): (SaveResult, Option<String>) = 'outcome: {
        if stream_error {
            // The file writer (if any) fails with a size mismatch or its own
            // write error once the channel is closed; collect that reason.
            let error = match app_result_tx.is_some() {
                true => match result_rx.await {
                    Ok(Err(err)) => Some(err),
                    _ => None,
                },
                false => None,
            };
            break 'outcome (
                SaveResult::Failed,
                error.or(Some("Upload aborted".to_string())),
            );
        }

        match result_rx.await {
            Ok(Ok(())) => (),
            Ok(Err(err)) => {
                tracing::warn!("Failed to process file: {err}");
                break 'outcome (SaveResult::Failed, Some(err));
            }
            Err(_) => break 'outcome (SaveResult::Failed, Some("Upload aborted".to_string())),
        }

        if let (Some(hasher), Some(expected)) = (hasher, expected_sha256) {
            let actual = crypto::hash::to_hex(&hasher.finalize());
            if !actual.eq_ignore_ascii_case(expected) {
                tracing::warn!("Checksum mismatch: expected {expected}, got {actual}");
                break 'outcome (
                    SaveResult::HashMismatch,
                    Some("Checksum mismatch".to_string()),
                );
            }
        }

        (SaveResult::Success, None)
    };

    if let Some(app_result_tx) = app_result_tx {
        let _ = app_result_tx.send(match error {
            None => Ok(()),
            Some(err) => Err(err),
        });
    }

    result
}

/// Ensures an aborted staging `.part` file is removed when `keep_part_on_drop` is false.
struct PartCleanupGuard {
    part_path: PathBuf,
    armed: bool,
}

impl PartCleanupGuard {
    fn new(part_path: PathBuf, keep_part_on_drop: bool) -> Self {
        Self {
            part_path,
            armed: !keep_part_on_drop,
        }
    }

    fn arm_removal(&mut self) {
        self.armed = true;
    }

    fn disarm(&mut self) {
        self.armed = false;
    }

    async fn cleanup_now(&mut self) {
        if self.armed {
            self.armed = false;
            let _ = tokio::fs::remove_file(&self.part_path).await;
        }
    }
}

impl Drop for PartCleanupGuard {
    fn drop(&mut self) {
        if self.armed {
            let path = std::mem::take(&mut self.part_path);
            let _ = std::fs::remove_file(path);
        }
    }
}

#[derive(Debug)]
enum StagedWriteOutcome {
    Success,
    HashMismatch,
    Failed(String),
}

#[allow(clippy::too_many_arguments)]
async fn save_req_to_staged_path(
    req: Request<Incoming>,
    final_path: PathBuf,
    part_path: PathBuf,
    resume_offset: u64,
    keep_part_on_drop: bool,
    result_tx: oneshot::Sender<Result<(), String>>,
    progress_tx: Option<mpsc::Sender<TransferProgress>>,
    file_size: u64,
    expected_sha256: Option<&str>,
    timestamps: FileTimestamps,
    request_offset: Option<u64>,
) -> SaveResult {
    let mut cleanup_guard = PartCleanupGuard::new(part_path.clone(), keep_part_on_drop);

    if request_offset.is_some_and(|offset| offset != resume_offset) {
        let msg = format!(
            "Resume offset mismatch: request specified {:?}, expected {resume_offset}",
            request_offset
        );
        emit_progress(&progress_tx, resume_offset, file_size, TransferPhase::Failed);
        cleanup_guard.disarm();
        let _ = result_tx.send(Err(msg));
        return SaveResult::Failed;
    }

    if resume_offset > file_size {
        let msg = format!("Resume offset {resume_offset} exceeds expected size {file_size}");
        emit_progress(&progress_tx, resume_offset, file_size, TransferPhase::Failed);
        cleanup_guard.arm_removal();
        cleanup_guard.cleanup_now().await;
        let _ = result_tx.send(Err(msg));
        return SaveResult::Failed;
    }

    let (binary_tx, mut binary_rx) = mpsc::channel::<Bytes>(UPLOAD_CHANNEL_CAPACITY);
    let (writer_tx, writer_rx) = oneshot::channel::<StagedWriteOutcome>();
    let expected_sha256_owned = expected_sha256.map(|s| s.to_string());
    let progress_for_writer = progress_tx.clone();
    let part_path_for_writer = part_path.clone();

    tokio::spawn(async move {
        let outcome = write_staged_file(
            &final_path,
            &part_path_for_writer,
            resume_offset,
            file_size,
            expected_sha256_owned.as_deref(),
            timestamps,
            &mut binary_rx,
            progress_for_writer,
        )
        .await;
        binary_rx.close();
        let _ = writer_tx.send(outcome);
    });

    let mut body = req.into_body();
    let mut stream_error = false;
    while let Some(frame) = body.frame().await {
        match frame {
            Ok(frame) => {
                let Ok(data) = frame.into_data() else {
                    continue;
                };
                if data.is_empty() {
                    continue;
                }
                if binary_tx.send(data).await.is_err() {
                    stream_error = true;
                    break;
                }
            }
            Err(err) => {
                tracing::warn!("Error reading staged upload body: {err:#}");
                stream_error = true;
                break;
            }
        }
    }

    drop(binary_tx);

    let outcome = match writer_rx.await {
        Ok(outcome) => outcome,
        Err(_) => StagedWriteOutcome::Failed("Staged writer aborted".to_string()),
    };

    let (result, error_msg) = match outcome {
        StagedWriteOutcome::Success if !stream_error => {
            cleanup_guard.disarm();
            (SaveResult::Success, None)
        }
        StagedWriteOutcome::Success => {
            // Stream errored even though writer happened to finish; treat as failed.
            cleanup_guard.cleanup_now().await;
            (SaveResult::Failed, Some("Upload aborted".to_string()))
        }
        StagedWriteOutcome::HashMismatch => {
            cleanup_guard.arm_removal();
            cleanup_guard.cleanup_now().await;
            (
                SaveResult::HashMismatch,
                Some("Checksum mismatch".to_string()),
            )
        }
        StagedWriteOutcome::Failed(err) => {
            cleanup_guard.cleanup_now().await;
            (SaveResult::Failed, Some(err))
        }
    };

    if result != SaveResult::Success {
        emit_progress(&progress_tx, 0, file_size, TransferPhase::Failed);
    }

    let _ = result_tx.send(match error_msg {
        None => Ok(()),
        Some(err) => Err(err),
    });

    result
}

fn emit_progress(
    progress_tx: &Option<mpsc::Sender<TransferProgress>>,
    bytes_transferred: u64,
    total_bytes: u64,
    phase: TransferPhase,
) {
    if let Some(tx) = progress_tx {
        let _ = tx.try_send(TransferProgress {
            bytes_transferred,
            total_bytes,
            phase,
        });
    }
}

async fn open_part_nofollow(path: &Path) -> Result<tokio::fs::File, String> {
    let mut opts = tokio::fs::OpenOptions::new();
    opts.read(true).write(true).create(true);
    #[cfg(unix)]
    opts.custom_flags(libc::O_NOFOLLOW);

    let file = opts
        .open(path)
        .await
        .map_err(|e| format!("Failed to open staging file {}: {e}", path.display()))?;

    let meta = file
        .metadata()
        .await
        .map_err(|e| format!("Failed to stat staging file {}: {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("Staging path {} is not a regular file", path.display()));
    }
    Ok(file)
}

#[allow(clippy::too_many_arguments)]
async fn write_staged_file(
    final_path: &Path,
    part_path: &Path,
    resume_offset: u64,
    expected_size: u64,
    expected_sha256: Option<&str>,
    timestamps: FileTimestamps,
    rx: &mut mpsc::Receiver<Bytes>,
    progress_tx: Option<mpsc::Sender<TransferProgress>>,
) -> StagedWriteOutcome {
    use sha2::{Digest, Sha256};

    let mut file = match open_part_nofollow(part_path).await {
        Ok(file) => file,
        Err(err) => return StagedWriteOutcome::Failed(err),
    };

    let existing_len = match file.metadata().await {
        Ok(meta) => meta.len(),
        Err(err) => {
            return StagedWriteOutcome::Failed(format!(
                "Failed to read staging file metadata {}: {err}",
                part_path.display()
            ))
        }
    };

    if resume_offset > existing_len {
        return StagedWriteOutcome::Failed(format!(
            "Cannot resume from offset {resume_offset}: staging file has only {existing_len} bytes"
        ));
    }

    if let Err(err) = file.set_len(resume_offset).await {
        return StagedWriteOutcome::Failed(format!(
            "Failed to truncate staging file to {resume_offset}: {err}"
        ));
    }

    let mut hasher = expected_sha256.map(|_| Sha256::new());
    if resume_offset > 0 {
        if let Some(hasher) = &mut hasher {
            if let Err(err) = file.seek(SeekFrom::Start(0)).await {
                return StagedWriteOutcome::Failed(format!("Failed to seek staging file: {err}"));
            }
            let mut remaining = resume_offset;
            let mut buf = vec![0u8; WRITE_BUFFER_SIZE.min(resume_offset as usize).max(1)];
            while remaining > 0 {
                let to_read = buf.len().min(remaining as usize);
                match file.read(&mut buf[..to_read]).await {
                    Ok(0) => {
                        return StagedWriteOutcome::Failed(
                            "Unexpected EOF while hashing existing partial bytes".to_string(),
                        )
                    }
                    Ok(n) => {
                        hasher.update(&buf[..n]);
                        remaining -= n as u64;
                    }
                    Err(err) => {
                        return StagedWriteOutcome::Failed(format!(
                            "Failed to read existing partial bytes: {err}"
                        ))
                    }
                }
            }
        }
        if let Err(err) = file.seek(SeekFrom::Start(resume_offset)).await {
            return StagedWriteOutcome::Failed(format!(
                "Failed to seek to resume offset {resume_offset}: {err}"
            ));
        }
    } else if let Err(err) = file.seek(SeekFrom::Start(0)).await {
        return StagedWriteOutcome::Failed(format!("Failed to seek staging file: {err}"));
    }

    let mut writer = tokio::io::BufWriter::with_capacity(WRITE_BUFFER_SIZE, file);
    let mut written: u64 = resume_offset;
    emit_progress(&progress_tx, written, expected_size, TransferPhase::Transferring);

    while let Some(chunk) = rx.recv().await {
        written = match written.checked_add(chunk.len() as u64) {
            Some(v) => v,
            None => return StagedWriteOutcome::Failed("File size overflow".to_string()),
        };
        if written > expected_size {
            return StagedWriteOutcome::Failed(format!(
                "Expected {expected_size} bytes, received at least {written}"
            ));
        }
        if let Some(hasher) = &mut hasher {
            hasher.update(&chunk);
        }
        if let Err(err) = writer.write_all(&chunk).await {
            return StagedWriteOutcome::Failed(format!("Failed to write file: {err}"));
        }
        emit_progress(&progress_tx, written, expected_size, TransferPhase::Transferring);
    }

    if let Err(err) = writer.flush().await {
        return StagedWriteOutcome::Failed(format!("Failed to flush file: {err}"));
    }
    let file = writer.into_inner();

    if written != expected_size {
        return StagedWriteOutcome::Failed(format!(
            "Expected {expected_size} bytes, received {written}"
        ));
    }

    emit_progress(&progress_tx, written, expected_size, TransferPhase::Verifying);

    if let (Some(hasher), Some(expected)) = (hasher, expected_sha256) {
        let actual = crypto::hash::to_hex(&hasher.finalize());
        if !actual.eq_ignore_ascii_case(expected) {
            tracing::warn!("Checksum mismatch: expected {expected}, got {actual}");
            return StagedWriteOutcome::HashMismatch;
        }
    }

    if let Err(err) = file.sync_data().await {
        tracing::warn!("Could not sync staging file {}: {err}", part_path.display());
    }

    apply_timestamps(file, timestamps).await;

    if let Err(err) = tokio::fs::rename(part_path, final_path).await {
        return StagedWriteOutcome::Failed(format!(
            "Failed to finalize {} -> {}: {err}",
            part_path.display(),
            final_path.display()
        ));
    }

    emit_progress(&progress_tx, written, expected_size, TransferPhase::Completed);
    StagedWriteOutcome::Success
}

/// Spawns a task that writes incoming chunks to a file provided by `open`.
///
/// Returns the sender for the binary chunks and a receiver for the final result.
fn spawn_file_writer(
    open: impl Future<Output = Result<tokio::fs::File, String>> + Send + 'static,
    expected_size: u64,
    progress_tx: Option<mpsc::Sender<u64>>,
    timestamps: FileTimestamps,
) -> (mpsc::Sender<Bytes>, oneshot::Receiver<Result<(), String>>) {
    let (binary_tx, mut binary_rx) = mpsc::channel::<Bytes>(UPLOAD_CHANNEL_CAPACITY);
    let (internal_tx, internal_rx) = oneshot::channel::<Result<(), String>>();

    tokio::spawn(async move {
        let result =
            write_file_from_receiver(open, expected_size, &mut binary_rx, progress_tx, timestamps)
                .await;
        // Unblock the request handler if it is still sending chunks.
        binary_rx.close();
        let _ = internal_tx.send(result);
    });

    (binary_tx, internal_rx)
}

/// Writes all chunks received on `rx` to the file provided by `open`.
///
/// Fails if the total number of written bytes does not match `expected_size`
/// (e.g. the sender disconnected mid-transfer).
///
/// The file is truncated to the written size, so that a target that pointed at
/// a longer, pre-existing file cannot keep a tail of the old content.
///
/// The sender-provided `timestamps` are applied to the completely written
/// file. This happens on the still-open handle: an Android file descriptor has
/// no path to address the file by afterwards.
async fn write_file_from_receiver(
    open: impl Future<Output = Result<tokio::fs::File, String>>,
    expected_size: u64,
    rx: &mut mpsc::Receiver<Bytes>,
    progress_tx: Option<mpsc::Sender<u64>>,
    timestamps: FileTimestamps,
) -> Result<(), String> {
    use tokio::io::AsyncWriteExt;

    let mut file = tokio::io::BufWriter::with_capacity(WRITE_BUFFER_SIZE, open.await?);
    let mut written: u64 = 0;
    while let Some(chunk) = rx.recv().await {
        written += chunk.len() as u64;
        if written > expected_size {
            return Err(format!(
                "Expected {expected_size} bytes, received at least {written}"
            ));
        }
        file.write_all(&chunk)
            .await
            .map_err(|e| format!("Failed to write file: {e}"))?;
        if let Some(progress_tx) = &progress_tx {
            // Progress is best-effort: drop the event when the consumer lags.
            let _ = progress_tx.try_send(written);
        }
    }
    file.flush()
        .await
        .map_err(|e| format!("Failed to flush file: {e}"))?;
    let file = file.into_inner();

    if written != expected_size {
        return Err(format!(
            "Expected {expected_size} bytes, received {written}"
        ));
    }

    // Drops content beyond the file that was just written, in case the target
    // pointed at a longer, pre-existing file: opening truncates for paths and
    // for descriptors opened with the SAF "wt" mode, but a document provider is
    // free to ignore that mode. Retries of the same upload are covered by the
    // exact size check above either way.
    //
    // Best-effort: a provider may back the descriptor by something that cannot
    // be truncated (e.g. a pipe), which must not fail the completed transfer.
    if let Err(e) = file.set_len(written).await {
        tracing::warn!("Could not truncate file to {written} bytes: {e}");
    }

    apply_timestamps(file, timestamps).await;

    Ok(())
}

async fn apply_timestamps(file: tokio::fs::File, timestamps: FileTimestamps) {
    // The timestamps are applied last because the writes and the truncation
    // above update the modification time themselves.
    //
    // Best-effort: the provider backing an Android file descriptor may not
    // support changing timestamps, which must not fail the completed transfer.
    if !timestamps.is_empty() {
        let mut times = std::fs::FileTimes::new();
        if let Some(modified) = timestamps.modified {
            times = times.set_modified(modified);
        }
        if let Some(accessed) = timestamps.accessed {
            times = times.set_accessed(accessed);
        }
        let file = file.into_std().await;
        // Also closes the file, off the async runtime like tokio::fs does.
        let result = tokio::task::spawn_blocking(move || file.set_times(times)).await;
        if let Ok(Err(e)) = result {
            tracing::warn!("Could not set file timestamps: {e}");
        }
    }
}
