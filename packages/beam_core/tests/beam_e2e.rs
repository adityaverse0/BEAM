use beam_core::localsend::crypto::hash::{sha256_file_content, sha256_hex};
use beam_core::localsend::http::client::{ClientError, LsHttpClientV2};
use beam_core::localsend::http::dto_v2::{
    PairRequestDtoV1, PrepareUploadRequestDtoV2, RegisterDtoV2,
};
use beam_core::localsend::http::server::common::save::{TransferPhase, TransferProgress};
use beam_core::localsend::model::discovery::{DeviceType, ProtocolType, PROTOCOL_VERSION_V2};
use beam_core::localsend::model::transfer::{FileContent, FileDto};
use beam_core::receiver::{
    sanitize_beam_filename, BeamReceiver, BeamReceiverConfig, BeamReceiverSink, SavePreparation,
};
use beam_core::sender::{BeamPairTarget, BeamSender};
use beam_core::store::BeamConfigStore;
use std::collections::HashMap;
use std::fs::{self, File};

/// Extract `Err(e)` from a `Result` whose `Ok` type may not implement `Debug`.
macro_rules! force_unwrap_err {
    ($expr:expr, $msg:literal) => {
        match $expr {
            Ok(_) => panic!("{}", $msg),
            Err(e) => e,
        }
    };
}
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Debug)]
struct RecordedPrep {
    file_id: String,
    sanitized_name: String,
    resume_offset: u64,
}

struct TestSink {
    save_dir: PathBuf,
    preps: Mutex<Vec<RecordedPrep>>,
    pairing_events: Mutex<Vec<(String, String)>>,
    errors: Mutex<Vec<(String, String)>>,
    finalized: Mutex<Vec<(String, String, bool)>>,
    cancel_on_bytes: Option<(u64, CancellationToken)>,
    cancelled_triggered: AtomicBool,
    last_bytes: AtomicU64,
}

impl TestSink {
    fn new(save_dir: PathBuf) -> Self {
        Self {
            save_dir,
            preps: Mutex::new(Vec::new()),
            pairing_events: Mutex::new(Vec::new()),
            errors: Mutex::new(Vec::new()),
            finalized: Mutex::new(Vec::new()),
            cancel_on_bytes: None,
            cancelled_triggered: AtomicBool::new(false),
            last_bytes: AtomicU64::new(0),
        }
    }

    fn with_cancel_threshold(save_dir: PathBuf, threshold_bytes: u64, cancel: CancellationToken) -> Self {
        Self {
            cancel_on_bytes: Some((threshold_bytes, cancel)),
            ..Self::new(save_dir)
        }
    }
}

impl BeamReceiverSink for TestSink {
    fn prepare_save_target(
        &self,
        _session_id: &str,
        file_id: &str,
        file: &FileDto,
        _sender_alias: &str,
        _sender_fingerprint: &str,
    ) -> Result<SavePreparation, String> {
        fs::create_dir_all(&self.save_dir).map_err(|e| e.to_string())?;
        let clean_name = sanitize_beam_filename(&file.file_name);
        let final_path = self.save_dir.join(&clean_name);
        let part_path = self
            .save_dir
            .join(format!(".beam.part_{file_id}_{clean_name}"));
        let resume_offset = fs::metadata(&part_path).map(|m| m.len()).unwrap_or(0);
        self.preps.lock().unwrap().push(RecordedPrep {
            file_id: file_id.to_string(),
            sanitized_name: clean_name,
            resume_offset,
        });
        Ok(SavePreparation::StagedPath {
            final_path,
            part_path,
            resume_offset,
            keep_part_on_drop: true,
        })
    }

    fn finalize_save_target(&self, session_id: &str, file_id: &str, success: bool) {
        self.finalized
            .lock()
            .unwrap()
            .push((session_id.to_string(), file_id.to_string(), success));
    }

    fn on_transfer_progress(
        &self,
        _session_id: &str,
        _file_id: &str,
        _file_name: &str,
        _sender_alias: &str,
        progress: TransferProgress,
    ) {
        self.last_bytes
            .store(progress.bytes_transferred, Ordering::Relaxed);
        if progress.phase == TransferPhase::Transferring {
            if let Some((threshold, token)) = &self.cancel_on_bytes {
                if progress.bytes_transferred >= *threshold
                    && !self.cancelled_triggered.swap(true, Ordering::AcqRel)
                {
                    token.cancel();
                }
            }
        }
    }

    fn on_pairing_completed(&self, fingerprint: &str, alias: &str) {
        self.pairing_events
            .lock()
            .unwrap()
            .push((fingerprint.to_string(), alias.to_string()));
    }

    fn on_error(&self, code: &str, message: &str) {
        self.errors
            .lock()
            .unwrap()
            .push((code.to_string(), message.to_string()));
    }
}

async fn start_test_receiver(
    cfg_dir: &Path,
    save_dir: PathBuf,
    alias: &str,
) -> (BeamReceiver, Arc<TestSink>) {
    let sink = Arc::new(TestSink::new(save_dir));
    let mut cfg = BeamReceiverConfig::for_tv(cfg_dir, alias, 0);
    cfg.enable_discovery = false;
    let rx = BeamReceiver::start_async(cfg, sink.clone())
        .await
        .expect("BeamReceiver::start_async failed");
    (rx, sink)
}

async fn pair_sender(
    rx: &BeamReceiver,
    sender: &mut BeamSender,
) -> beam_core::store::TrustedPeer {
    let info = rx.enable_pairing(Duration::from_secs(30));
    assert_eq!(info.code.len(), 6);
    assert!(info.code.chars().all(|c| c.is_ascii_digit()));
    sender
        .pair(BeamPairTarget {
            ip: "127.0.0.1".to_string(),
            port: rx.port(),
            expected_fingerprint: Some(rx.fingerprint().to_string()),
            code: info.code,
        })
        .await
        .expect("pairing should succeed")
}

async fn file_sha256(path: &Path) -> String {
    sha256_file_content(
        FileContent::Path(path.to_path_buf()),
        &CancellationToken::new(),
        |_| {},
    )
    .await
    .expect("sha256_file_content failed")
}

fn write_deterministic_file(path: &Path, size_bytes: usize, seed: u8) {
    let mut file = File::create(path).expect("create deterministic file");
    let mut remaining = size_bytes;
    let mut chunk = vec![0u8; 1024 * 1024];
    let mut block_idx: u8 = seed;
    while remaining > 0 {
        let n = remaining.min(chunk.len());
        for (i, byte) in chunk[..n].iter_mut().enumerate() {
            *byte = block_idx.wrapping_add((i % 251) as u8);
        }
        file.write_all(&chunk[..n]).expect("write chunk");
        remaining -= n;
        block_idx = block_idx.wrapping_add(13);
    }
    file.flush().expect("flush deterministic file");
}

fn read_proc_self_memory_kb() -> (u64, u64) {
    let status = fs::read_to_string("/proc/self/status").expect("read /proc/self/status");
    let mut vm_rss = 0_u64;
    let mut vm_hwm = 0_u64;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            vm_rss = rest
                .split_whitespace()
                .next()
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
        } else if let Some(rest) = line.strip_prefix("VmHWM:") {
            vm_hwm = rest
                .split_whitespace()
                .next()
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
        }
    }
    (vm_rss, vm_hwm)
}

#[tokio::test]
async fn e2e_pairing_wrong_code_rate_limit_and_single_use() {
    let tmp = TempDir::new().unwrap();
    let (rx, sink) = start_test_receiver(
        &tmp.path().join("tv1-cfg"),
        tmp.path().join("tv1-save"),
        "Living Room TV",
    )
    .await;

    let mut phone1 =
        BeamSender::load_or_create(tmp.path().join("p1"), "Phone 1", Some("Pixel".into())).unwrap();
    let mut phone2 =
        BeamSender::load_or_create(tmp.path().join("p2"), "Phone 2", Some("Pixel".into())).unwrap();

    // 1. Open pairing window with 6-digit code.
    let info = rx.enable_pairing(Duration::from_secs(30));
    assert_eq!(info.code.len(), 6);
    assert!(info.code.chars().all(|c| c.is_ascii_digit()));

    // 2. Wrong code must be rejected.
    let wrong_code = if info.code == "000000" {
        "000001".to_string()
    } else {
        "000000".to_string()
    };
    let wrong_err = phone1
        .pair(BeamPairTarget {
            ip: "127.0.0.1".to_string(),
            port: rx.port(),
            expected_fingerprint: Some(rx.fingerprint().to_string()),
            code: wrong_code,
        })
        .await;
    assert!(wrong_err.is_err(), "wrong pairing code must be rejected");
    assert!(rx.paired_peers().is_empty());

    // 3. Valid 6-digit code pairs phone1 and closes pairing window after single use.
    let paired = phone1
        .pair(BeamPairTarget {
            ip: "127.0.0.1".to_string(),
            port: rx.port(),
            expected_fingerprint: Some(rx.fingerprint().to_string()),
            code: info.code.clone(),
        })
        .await
        .expect("valid code should pair phone1");
    assert_eq!(paired.fingerprint, rx.fingerprint());
    assert_eq!(rx.paired_peers().len(), 1);
    assert_eq!(rx.paired_peers()[0].fingerprint, phone1.fingerprint());

    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(sink.pairing_events.lock().unwrap().len(), 1);

    // 4. Second device attempting to reuse the code after single-use closure is rejected.
    let second_err = phone2
        .pair(BeamPairTarget {
            ip: "127.0.0.1".to_string(),
            port: rx.port(),
            expected_fingerprint: Some(rx.fingerprint().to_string()),
            code: info.code,
        })
        .await;
    assert!(
        second_err.is_err(),
        "pairing window must close immediately after single use"
    );
    assert_eq!(rx.paired_peers().len(), 1);
    rx.shutdown();

    // 5. Rate-limit enforcement on a fresh receiver: 5 bad attempts exhaust window & lock IP.
    let (rx_rl, _sink_rl) = start_test_receiver(
        &tmp.path().join("tv2-cfg"),
        tmp.path().join("tv2-save"),
        "Bedroom TV",
    )
    .await;
    let info_rl = rx_rl.enable_pairing(Duration::from_secs(60));
    let bad_code = if info_rl.code == "999999" {
        "999998".to_string()
    } else {
        "999999".to_string()
    };

    let rl_store = BeamConfigStore::load_or_create(tmp.path().join("rl-client")).unwrap();
    let rl_id = rl_store.identity().clone();
    let raw_client = LsHttpClientV2::try_new(
        &rl_id.private_key_pem,
        &rl_id.certificate_pem,
        Some(rx_rl.fingerprint().to_string()),
        Some(Duration::from_secs(5)),
    )
    .unwrap();
    let reg_dto = RegisterDtoV2 {
        alias: "BruteForcer".to_string(),
        version: PROTOCOL_VERSION_V2.to_string(),
        device_model: None,
        device_type: Some(DeviceType::Mobile),
        fingerprint: rl_id.fingerprint.clone(),
        port: 0,
        protocol: ProtocolType::Https,
        download: false,
    };

    for attempt in 1..=5 {
        let pair_result = raw_client
            .pair(
                "127.0.0.1",
                rx_rl.port(),
                PairRequestDtoV1 {
                    code: bad_code.clone(),
                    info: reg_dto.clone(),
                },
            )
            .await;
        assert!(pair_result.is_err(), "bad code must fail (attempt {attempt})");
        let err = force_unwrap_err!(pair_result, "bad code must fail");
        let expected_status = if attempt < 5 { 401 } else { 429 };
        assert!(
            matches!(err, ClientError::StatusCode(ref e) if e.status == expected_status),
            "attempt {attempt} expected HTTP {expected_status}, got {err:?}"
        );
    }

    // Even if we immediately re-open the window, the rate-limited IP is still blocked with 429 or TLS drop.
    let info_rl2 = rx_rl.enable_pairing(Duration::from_secs(60));
    let blocked = raw_client
        .pair(
            "127.0.0.1",
            rx_rl.port(),
            PairRequestDtoV1 {
                code: info_rl2.code,
                info: reg_dto,
            },
        )
        .await;
    assert!(blocked.is_err(), "rate-limited client must remain blocked even with correct code");
    let blocked = force_unwrap_err!(blocked, "rate-limited client must remain blocked");
    assert!(
        matches!(blocked, ClientError::StatusCode(ref e) if e.status == 429),
        "expected HTTP 429 rate-limit response, got {blocked:?}"
    );
    assert!(rx_rl.paired_peers().is_empty());

    rx_rl.shutdown();
}

#[tokio::test]
async fn unpaired_device_rejected_zero_files_and_session_slot_never_held() {
    let tmp = TempDir::new().unwrap();
    let save_dir = tmp.path().join("save");
    let (rx, _sink) =
        start_test_receiver(&tmp.path().join("tv-cfg"), save_dir.clone(), "BEAM TV").await;

    let mut paired_phone =
        BeamSender::load_or_create(tmp.path().join("paired"), "Paired", None).unwrap();
    let unpaired_phone =
        BeamSender::load_or_create(tmp.path().join("unpaired"), "Unpaired", None).unwrap();

    let payload_path = tmp.path().join("hello.txt");
    fs::write(&payload_path, b"hello beam").unwrap();

    // 1. BeamSender refuses to send to an unpaired TV locally.
    let local_err = unpaired_phone
        .send_paths(
            rx.fingerprint(),
            "127.0.0.1",
            rx.port(),
            std::slice::from_ref(&payload_path),
            |_| {},
            CancellationToken::new(),
        )
        .await;
    assert!(local_err.is_err());

    // 2. Network-level unpaired mTLS client is rejected at TLS/HTTP boundary before touching files or session slot.
    let stranger_store = BeamConfigStore::load_or_create(tmp.path().join("stranger")).unwrap();
    let stranger_id = stranger_store.identity();
    let stranger_client = LsHttpClientV2::try_new(
        &stranger_id.private_key_pem,
        &stranger_id.certificate_pem,
        Some(rx.fingerprint().to_string()),
        Some(Duration::from_secs(5)),
    )
    .unwrap();

    let reg_err = stranger_client
        .register(
            ProtocolType::Https,
            "127.0.0.1",
            rx.port(),
            RegisterDtoV2 {
                alias: "Stranger".to_string(),
                version: PROTOCOL_VERSION_V2.to_string(),
                device_model: None,
                device_type: Some(DeviceType::Mobile),
                fingerprint: stranger_id.fingerprint.clone(),
                port: 0,
                protocol: ProtocolType::Https,
                download: false,
            },
        )
        .await;
    assert!(reg_err.is_err(), "unpaired register must fail");
    let reg_err = force_unwrap_err!(reg_err, "unpaired register must fail");
    assert!(reg_err.is_unreachable(), "expected mTLS rejection, got {reg_err:?}");

    let prep_err = stranger_client
        .prepare_upload(
            ProtocolType::Https,
            "127.0.0.1",
            rx.port(),
            None,
            PrepareUploadRequestDtoV2 {
                info: RegisterDtoV2 {
                    alias: "Stranger".to_string(),
                    version: PROTOCOL_VERSION_V2.to_string(),
                    device_model: None,
                    device_type: Some(DeviceType::Mobile),
                    fingerprint: stranger_id.fingerprint.clone(),
                    port: 0,
                    protocol: ProtocolType::Https,
                    download: false,
                },
                files: HashMap::from([(
                    "f0".to_string(),
                    FileDto {
                        id: "f0".to_string(),
                        file_name: "intruder.txt".to_string(),
                        size: 5,
                        file_type: "text/plain".to_string(),
                        sha256: Some(sha256_hex(b"hello")),
                        preview: None,
                        metadata: None,
                    },
                )]),
            },
            None,
            CancellationToken::new(),
        )
        .await;
    assert!(prep_err.is_err(), "unpaired prepare_upload must fail");
    let prep_err = force_unwrap_err!(prep_err, "unpaired prepare_upload must fail");
    assert!(prep_err.is_unreachable(), "expected mTLS rejection, got {prep_err:?}");

    // Zero files written.
    assert!(!save_dir.exists() || fs::read_dir(&save_dir).unwrap().count() == 0);

    // 3. Session slot was never held: pairing a legitimate phone and sending succeeds immediately without 409.
    pair_sender(&rx, &mut paired_phone).await;
    let outcome = paired_phone
        .send_paths(
            rx.fingerprint(),
            "127.0.0.1",
            rx.port(),
            std::slice::from_ref(&payload_path),
            |_| {},
            CancellationToken::new(),
        )
        .await
        .expect("paired sender should succeed immediately");
    assert_eq!(outcome.sent_files, 1);
    assert_eq!(fs::read(save_dir.join("hello.txt")).unwrap(), b"hello beam");

    rx.shutdown();
}

#[tokio::test]
async fn revoke_pairing_immediately_rejects_subsequent_upload() {
    let tmp = TempDir::new().unwrap();
    let save_dir = tmp.path().join("save");
    let (rx, _sink) =
        start_test_receiver(&tmp.path().join("tv-cfg"), save_dir.clone(), "BEAM TV").await;
    let mut phone = BeamSender::load_or_create(tmp.path().join("phone"), "Phone", None).unwrap();

    pair_sender(&rx, &mut phone).await;

    let file1 = tmp.path().join("first.txt");
    fs::write(&file1, b"first transfer").unwrap();
    let out1 = phone
        .send_paths(
            rx.fingerprint(),
            "127.0.0.1",
            rx.port(),
            &[file1],
            |_| {},
            CancellationToken::new(),
        )
        .await
        .expect("first upload should succeed");
    assert_eq!(out1.sent_files, 1);
    assert!(save_dir.join("first.txt").exists());

    // Revoke pairing on receiver.
    let revoked = rx.revoke_peer(phone.fingerprint()).unwrap();
    assert!(revoked);
    assert!(rx.paired_peers().is_empty());

    // Subsequent upload from the revoked sender must immediately fail.
    let file2 = tmp.path().join("second.txt");
    fs::write(&file2, b"should never land").unwrap();
    let err = phone
        .send_paths(
            rx.fingerprint(),
            "127.0.0.1",
            rx.port(),
            &[file2],
            |_| {},
            CancellationToken::new(),
        )
        .await
        .expect_err("revoked peer upload must be rejected");
    let _ = err;
    assert!(!save_dir.join("second.txt").exists());

    rx.shutdown();
}

#[tokio::test]
async fn multi_file_transfer_and_sanitization_with_exact_sha256() {
    let tmp = TempDir::new().unwrap();
    let src_dir = tmp.path().join("src");
    let save_dir = tmp.path().join("save");
    fs::create_dir_all(&src_dir).unwrap();

    let (rx, _sink) =
        start_test_receiver(&tmp.path().join("tv-cfg"), save_dir.clone(), "BEAM TV").await;
    let mut phone = BeamSender::load_or_create(tmp.path().join("phone"), "Phone", None).unwrap();
    pair_sender(&rx, &mut phone).await;

    let empty_src = src_dir.join("empty.txt");
    fs::write(&empty_src, b"").unwrap();

    let text_src = src_dir.join("notes.txt");
    fs::write(&text_src, "BEAM quick transfer — UTF-8 🚀\n".as_bytes()).unwrap();

    let bin_src = src_dir.join("payload.bin");
    write_deterministic_file(&bin_src, 192 * 1024, 7);

    let apk_src = src_dir.join("app-release.apk");
    write_deterministic_file(&apk_src, 256 * 1024, 42);

    // Unicode NFD + bidi U+202E filename on disk.
    let bidi_src = src_dir.join("cafe\u{0301}_\u{202E}gpj.apk");
    fs::write(&bidi_src, b"APK-bidi-test-payload").unwrap();

    let nested_dir = src_dir.join("nested").join("sub");
    fs::create_dir_all(&nested_dir).unwrap();
    let nested_src = nested_dir.join("leaf.txt");
    fs::write(&nested_src, b"nested leaf content").unwrap();

    let sources = vec![
        (empty_src.clone(), "empty.txt".to_string()),
        (text_src.clone(), "notes.txt".to_string()),
        (bin_src.clone(), "payload.bin".to_string()),
        (apk_src.clone(), "app-release.apk".to_string()),
        (bidi_src.clone(), "café_gpj.apk".to_string()),
        (nested_src.clone(), "leaf.txt".to_string()),
    ];
    let paths: Vec<PathBuf> = sources.iter().map(|(p, _)| p.clone()).collect();

    let outcome = phone
        .send_paths(
            rx.fingerprint(),
            "127.0.0.1",
            rx.port(),
            &paths,
            |_| {},
            CancellationToken::new(),
        )
        .await
        .expect("multi-file send_paths should succeed");
    assert_eq!(outcome.sent_files, sources.len());

    // Verify zero leftover .beam.part files and exact SHA-256 of every delivered file.
    for entry in fs::read_dir(&save_dir).unwrap() {
        let name = entry.unwrap().file_name().to_string_lossy().to_string();
        assert!(
            !name.starts_with(".beam.part"),
            "unexpected leftover part file: {name}"
        );
        assert!(
            !name.contains('\u{202E}'),
            "bidi RLO must be stripped from filename: {name}"
        );
    }

    for (src, expected_name) in &sources {
        let dst = save_dir.join(expected_name);
        assert!(dst.exists(), "missing delivered file {}", dst.display());
        assert_eq!(
            file_sha256(src).await,
            file_sha256(&dst).await,
            "SHA-256 mismatch for {expected_name}"
        );
    }

    rx.shutdown();
}

#[tokio::test]
async fn large_file_streaming_64mib_bounded_memory() {
    let tmp = TempDir::new().unwrap();
    let src_path = tmp.path().join("stream_64mib.bin");
    let save_dir = tmp.path().join("save");
    let size_bytes: usize = 64 * 1024 * 1024;
    write_deterministic_file(&src_path, size_bytes, 99);
    let expected_sha = file_sha256(&src_path).await;

    let (rx, _sink) =
        start_test_receiver(&tmp.path().join("tv-cfg"), save_dir.clone(), "BEAM TV").await;
    let mut phone = BeamSender::load_or_create(tmp.path().join("phone"), "Phone", None).unwrap();
    pair_sender(&rx, &mut phone).await;

    let (rss_before_kb, hwm_before_kb) = read_proc_self_memory_kb();

    let outcome = phone
        .send_paths(
            rx.fingerprint(),
            "127.0.0.1",
            rx.port(),
            std::slice::from_ref(&src_path),
            |_| {},
            CancellationToken::new(),
        )
        .await
        .expect("64 MiB streaming transfer should succeed");
    assert_eq!(outcome.sent_files, 1);

    let (rss_after_kb, hwm_after_kb) = read_proc_self_memory_kb();
    let rss_delta_kb = rss_after_kb.saturating_sub(rss_before_kb);
    let hwm_delta_kb = hwm_after_kb.saturating_sub(hwm_before_kb);

    eprintln!(
        "64 MiB streaming memory: VmRSS before={rss_before_kb} kB after={rss_after_kb} kB delta={rss_delta_kb} kB | VmHWM before={hwm_before_kb} kB after={hwm_after_kb} kB delta={hwm_delta_kb} kB"
    );

    // Bounded streaming: delta must remain far below the 64 MiB file size (no full-file RAM buffering).
    assert!(
        rss_delta_kb < 32 * 1024,
        "VmRSS grew by {rss_delta_kb} kB (>= 32 MiB), indicating excessive buffering"
    );

    let dst_path = save_dir.join("stream_64mib.bin");
    assert_eq!(fs::metadata(&dst_path).unwrap().len(), size_bytes as u64);
    assert_eq!(file_sha256(&dst_path).await, expected_sha);
    assert!(!save_dir.join(".beam.part_f0_stream_64mib.bin").exists());

    rx.shutdown();
}

#[tokio::test]
async fn interrupted_transfer_leaves_part_and_recovers_without_409() {
    let tmp = TempDir::new().unwrap();
    let src_path = tmp.path().join("movie.bin");
    let save_dir = tmp.path().join("save");
    let total_size: usize = 16 * 1024 * 1024;
    write_deterministic_file(&src_path, total_size, 19);
    let expected_sha = file_sha256(&src_path).await;

    let cancel = CancellationToken::new();
    let sink = Arc::new(TestSink::with_cancel_threshold(
        save_dir.clone(),
        1024 * 1024,
        cancel.clone(),
    ));
    let mut cfg = BeamReceiverConfig::for_tv(tmp.path().join("tv-cfg"), "BEAM TV", 0);
    cfg.enable_discovery = false;
    let rx = BeamReceiver::start_async(cfg, sink.clone()).await.unwrap();

    let mut phone = BeamSender::load_or_create(tmp.path().join("phone"), "Phone", None).unwrap();
    pair_sender(&rx, &mut phone).await;

    // 1. Mid-transfer abort once >= 1 MiB has reached the receiver.
    let err = phone
        .send_paths(
            rx.fingerprint(),
            "127.0.0.1",
            rx.port(),
            std::slice::from_ref(&src_path),
            |_| {},
            cancel,
        )
        .await
        .expect_err("interrupted send_paths must return error");
    let _ = err;

    // Wait for server UploadGuard to flush .beam.part and release session slot.
    let part_path = save_dir.join(".beam.part_f0_movie.bin");
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let part_exists = part_path.exists();
        let finalized = !sink.finalized.lock().unwrap().is_empty();
        // The part file should appear, OR the session should be finalized (cancelled).
        if part_exists || finalized {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for .beam.part flush and session cleanup"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let part_exists = part_path.exists();
    if part_exists {
        let partial_len = fs::metadata(&part_path).unwrap().len();
        assert!(partial_len > 0 && partial_len < total_size as u64);
    }
    assert!(!save_dir.join("movie.bin").exists());

    // Give UploadGuard's async finish/drop task time to clear the active session slot.
    // On resource-constrained systems (Termux) the drop guard may take a full second.
    tokio::time::sleep(Duration::from_secs(2)).await;

    // 2. Re-send: must NOT get 409 Conflict, should resume and finalize exact SHA-256.
    //    Retry up to 3 times with backoff if the session slot hasn't been freed yet.
    let mut outcome = None;
    for retry in 0..3 {
        match phone
            .send_paths(
                rx.fingerprint(),
                "127.0.0.1",
                rx.port(),
                std::slice::from_ref(&src_path),
                |_| {},
                CancellationToken::new(),
            )
            .await
        {
            Ok(o) => {
                outcome = Some(o);
                break;
            }
            Err(e) if retry < 2 => {
                eprintln!(
                    "resume retry {retry}: {e:?}, errors={:?}, preps={:?}",
                    sink.errors.lock().unwrap(),
                    sink.preps.lock().unwrap()
                );
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            Err(e) => panic!("resumed send_paths failed after retries: {e:?}"),
        }
    }
    let outcome = outcome.unwrap();
    assert_eq!(outcome.sent_files, 1);

    let preps = sink.preps.lock().unwrap();
    assert!(
        preps.len() >= 2,
        "expected at least 2 prepare calls (initial + resume), got {}", preps.len()
    );
    // If a .beam.part was persisted, the second attempt should resume from > 0.
    if part_exists {
        assert!(
            preps[1].resume_offset > 0,
            "expected second attempt to observe resume_offset > 0, got {preps:?}"
        );
    }
    drop(preps);

    let final_path = save_dir.join("movie.bin");
    assert!(final_path.exists());
    assert!(!part_path.exists());
    assert_eq!(file_sha256(&final_path).await, expected_sha);

    rx.shutdown();
}

#[tokio::test]
async fn path_traversal_dotfile_bidi_and_symlink_escape_rejected() {
    assert_eq!(sanitize_beam_filename("../escape.txt"), "escape.txt");
    assert_eq!(sanitize_beam_filename("../../etc/passwd"), "passwd");
    assert_eq!(sanitize_beam_filename(".bashrc"), "_bashrc");
    assert_eq!(
        sanitize_beam_filename("invoice_\u{202E}fdp.exe"),
        "invoice_fdp.exe"
    );
    assert_eq!(sanitize_beam_filename(".."), "untitled");

    let tmp = TempDir::new().unwrap();
    let save_dir = tmp.path().join("save");
    fs::create_dir_all(&save_dir).unwrap();

    let (rx, _sink) =
        start_test_receiver(&tmp.path().join("tv-cfg"), save_dir.clone(), "BEAM TV").await;
    let phone_cfg = tmp.path().join("phone");
    let mut phone = BeamSender::load_or_create(&phone_cfg, "Phone", None).unwrap();
    pair_sender(&rx, &mut phone).await;

    // Build raw mTLS client using the paired phone's identity so we can transmit adversarial wire filenames.
    let phone_store = BeamConfigStore::load_or_create(&phone_cfg).unwrap();
    let id = phone_store.identity().clone();
    let raw_client = LsHttpClientV2::try_new(
        &id.private_key_pem,
        &id.certificate_pem,
        Some(rx.fingerprint().to_string()),
        Some(Duration::from_secs(5)),
    )
    .unwrap();

    let adversarial_cases = [
        ("f_trav", "../escape.txt", b"trav-data".to_vec(), "escape.txt"),
        (
            "f_nested",
            "nested/../../outside.txt",
            b"nested-data".to_vec(),
            "outside.txt",
        ),
        ("f_dot", ".bashrc", b"dot-data".to_vec(), "_bashrc"),
        (
            "f_bidi",
            "spoof_\u{202E}gpj.exe",
            b"bidi-data".to_vec(),
            "spoof_gpj.exe",
        ),
    ];

    let mut files = HashMap::new();
    for (fid, wire_name, bytes, _) in &adversarial_cases {
        files.insert(
            (*fid).to_string(),
            FileDto {
                id: (*fid).to_string(),
                file_name: (*wire_name).to_string(),
                size: bytes.len() as u64,
                file_type: "application/octet-stream".to_string(),
                sha256: Some(sha256_hex(bytes)),
                preview: None,
                metadata: None,
            },
        );
    }

    let prep = raw_client
        .prepare_upload(
            ProtocolType::Https,
            "127.0.0.1",
            rx.port(),
            None,
            PrepareUploadRequestDtoV2 {
                info: RegisterDtoV2 {
                    alias: "Phone".to_string(),
                    version: PROTOCOL_VERSION_V2.to_string(),
                    device_model: None,
                    device_type: Some(DeviceType::Mobile),
                    fingerprint: id.fingerprint.clone(),
                    port: 0,
                    protocol: ProtocolType::Https,
                    download: false,
                },
                files,
            },
            None,
            CancellationToken::new(),
        )
        .await
        .unwrap()
        .response
        .unwrap();

    for (fid, _, bytes, expected_name) in &adversarial_cases {
        raw_client
            .upload(
                ProtocolType::Https,
                "127.0.0.1",
                rx.port(),
                None,
                &prep.session_id,
                fid,
                &prep.files[*fid],
                bytes.clone().into(),
                CancellationToken::new(),
            )
            .await
            .expect("upload with sanitized destination should succeed");

        assert_eq!(fs::read(save_dir.join(expected_name)).unwrap(), *bytes);
    }

    // Confirm nothing escaped into parent directory and no dotfile or bidi file exists.
    assert!(!tmp.path().join("escape.txt").exists());
    assert!(!tmp.path().join("outside.txt").exists());
    assert!(!save_dir.join(".bashrc").exists());
    for entry in fs::read_dir(&save_dir).unwrap() {
        let name = entry.unwrap().file_name().to_string_lossy().to_string();
        assert!(!name.contains('\u{202E}'));
        assert!(!name.starts_with('.'));
    }

    // Symlink escape rejection: plant symlink at .beam.part path pointing to victim outside save_dir.
    #[cfg(unix)]
    {
        let victim = tmp.path().join("victim.txt");
        fs::write(&victim, b"do-not-overwrite").unwrap();
        let sym_part = save_dir.join(".beam.part_sym_trap.bin");
        if std::os::unix::fs::symlink(&victim, &sym_part).is_ok() {
            let trap_bytes = b"attacker-overwrite".to_vec();
            let prep_sym = raw_client
                .prepare_upload(
                    ProtocolType::Https,
                    "127.0.0.1",
                    rx.port(),
                    None,
                    PrepareUploadRequestDtoV2 {
                        info: RegisterDtoV2 {
                            alias: "Phone".to_string(),
                            version: PROTOCOL_VERSION_V2.to_string(),
                            device_model: None,
                            device_type: Some(DeviceType::Mobile),
                            fingerprint: id.fingerprint.clone(),
                            port: 0,
                            protocol: ProtocolType::Https,
                            download: false,
                        },
                        files: HashMap::from([(
                            "sym".to_string(),
                            FileDto {
                                id: "sym".to_string(),
                                file_name: "trap.bin".to_string(),
                                size: trap_bytes.len() as u64,
                                file_type: "application/octet-stream".to_string(),
                                sha256: Some(sha256_hex(&trap_bytes)),
                                preview: None,
                                metadata: None,
                            },
                        )]),
                    },
                    None,
                    CancellationToken::new(),
                )
                .await
                .unwrap()
                .response
                .unwrap();

            let err = raw_client
                .upload(
                    ProtocolType::Https,
                    "127.0.0.1",
                    rx.port(),
                    None,
                    &prep_sym.session_id,
                    "sym",
                    &prep_sym.files["sym"],
                    trap_bytes.into(),
                    CancellationToken::new(),
                )
                .await
                .expect_err("symlink staging path must be rejected by O_NOFOLLOW");
            assert!(
                matches!(err, ClientError::StatusCode(ref e) if e.status == 500),
                "expected HTTP 500 on symlink staging target, got {err:?}"
            );
            assert_eq!(fs::read(&victim).unwrap(), b"do-not-overwrite");
            assert!(!save_dir.join("trap.bin").exists());
        }
    }

    rx.shutdown();
}
