#![cfg(feature = "discovery")]

use bytes::Bytes;
use localsend::crypto::cert::generate_self_signed;
use localsend::crypto::hash::sha256_hex;
use localsend::discovery::{
    self, BeamDiscoveryConfig, DeviceIdentity, DiscoveryConfig, HttpChannel,
};
use localsend::http::client::{ClientError, LsHttpClient, LsHttpClientV2, LsHttpClientVersion};
use localsend::http::dto_v2::{PairRequestDtoV1, PrepareUploadRequestDtoV2, RegisterDtoV2};
use localsend::http::server::common::save::{FileUploadTarget, TransferPhase, TransferProgress};
use localsend::http::server::common::session::ResumablePartStore;
use localsend::http::server::v2::{PairingWindow, PrepareUploadDecisionV2, ServerEventV2};
use localsend::http::server::web::WebConfig;
use localsend::http::server::{
    start_beam_with_port, BeamPairEvent, BeamServerConfig, PeerTrustAllowlist, PeerTrustPolicy,
    ServerConfigV2, TlsConfig, UploadLimits,
};
use localsend::http::state::ClientInfo;
use localsend::model::discovery::{DeviceType, ProtocolType, PROTOCOL_VERSION_V2};
use localsend::model::transfer::{FileContent, FileDto};
use localsend::multicast::MulticastDevice;
use localsend::util::interface::InterfaceFilter;
use std::collections::{HashMap, HashSet};
use std::net::{Ipv4Addr, Ipv6Addr};
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

struct Identity {
    cert: String,
    key: String,
    fp: String,
}

impl Identity {
    fn generate() -> Self {
        let c = generate_self_signed().unwrap();
        Self {
            cert: c.certificate_pem,
            key: c.private_key_pem,
            fp: c.fingerprint,
        }
    }

    fn register_dto(&self, alias: &str) -> RegisterDtoV2 {
        RegisterDtoV2 {
            alias: alias.to_string(),
            version: PROTOCOL_VERSION_V2.to_string(),
            device_model: Some("Rust".to_string()),
            device_type: Some(DeviceType::Desktop),
            fingerprint: self.fp.clone(),
            port: 53317,
            protocol: ProtocolType::Https,
            download: false,
        }
    }
}

fn client_for(id: &Identity, server_fp: &str) -> LsHttpClientV2 {
    LsHttpClientV2::try_new(
        &id.key,
        &id.cert,
        Some(server_fp.to_string()),
        Some(Duration::from_secs(5)),
    )
    .unwrap()
}

async fn start_beam_test_server(
    server_id: &Identity,
    allowlist: PeerTrustAllowlist,
    pairing_window: Arc<PairingWindow>,
    upload_limits: Option<UploadLimits>,
    resumable_parts: Option<Arc<ResumablePartStore>>,
    decision_delay: Duration,
    staged_dir: Option<PathBuf>,
) -> (
    u16,
    mpsc::Receiver<BeamPairEvent>,
    mpsc::Receiver<TransferProgress>,
    oneshot::Sender<()>,
) {
    let _ = tracing_subscriber::fmt().with_test_writer().try_init();
    let (event_tx, mut event_rx) = mpsc::channel::<ServerEventV2>(32);
    let (pair_tx, pair_rx) = mpsc::channel::<BeamPairEvent>(8);
    let (progress_tx, progress_rx) = mpsc::channel::<TransferProgress>(64);
    let (stop_tx, stop_rx) = oneshot::channel();

    let parts_dir = staged_dir.clone();
    tokio::spawn(async move {
        while let Some(event) = event_rx.recv().await {
            match event {
                ServerEventV2::PrepareUpload {
                    files, decision_tx, ..
                } => {
                    let ids = files.keys().cloned().collect();
                    tokio::spawn(async move {
                        if !decision_delay.is_zero() {
                            tokio::time::sleep(decision_delay).await;
                        }
                        let _ = decision_tx.send(PrepareUploadDecisionV2::Accept(ids));
                    });
                }
                ServerEventV2::FileUpload {
                    file_id, target_tx, ..
                } => {
                    if let Some(dir) = &parts_dir {
                        let final_path = dir.join(format!("{file_id}.bin"));
                        let part_path = dir.join(format!("{file_id}.beam.part"));
                        let resume_offset = tokio::fs::metadata(&part_path)
                            .await
                            .map(|m| m.len())
                            .unwrap_or(0);
                        let (result_tx, _result_rx) = oneshot::channel();
                        let _ = target_tx.send(FileUploadTarget::StagedPath {
                            final_path,
                            part_path,
                            resume_offset,
                            keep_part_on_drop: true,
                            result_tx,
                            progress_tx: Some(progress_tx.clone()),
                        });
                    } else {
                        let (binary_tx, mut binary_rx) = mpsc::channel(16);
                        let (result_tx, result_rx) = oneshot::channel();
                        let _ = target_tx.send(FileUploadTarget::Stream {
                            binary_tx,
                            result_rx,
                        });
                        tokio::spawn(async move {
                            while binary_rx.recv().await.is_some() {}
                            let _ = result_tx.send(Ok(()));
                        });
                    }
                }
                _ => {}
            }
        }
    });

    let handle = start_beam_with_port(
        0,
        Some(TlsConfig {
            cert: server_id.cert.clone(),
            private_key: server_id.key.clone(),
        }),
        ClientInfo {
            alias: "BEAM TV".to_string(),
            version: PROTOCOL_VERSION_V2.to_string(),
            device_model: Some("TV".to_string()),
            device_type: Some(DeviceType::Headless),
            token: server_id.fp.clone(),
        },
        None,
        Some(ServerConfigV2 {
            pin: None,
            verify_checksums: true,
            event_tx,
        }),
        WebConfig::default(),
        BeamServerConfig {
            trust_policy: PeerTrustPolicy::PairedOnly {
                allowlist,
                pairing_window,
            },
            upload_limits,
            local_network_only: true,
            pair_event_tx: Some(pair_tx),
            resumable_parts,
        },
        stop_rx,
    )
    .await
    .unwrap();

    (handle.port(), pair_rx, progress_rx, stop_tx)
}

#[tokio::test]
async fn paired_only_requires_tls() {
    let allowlist = PeerTrustAllowlist::new::<[&str; 0], &str>([]);
    let pairing_window = PairingWindow::new(allowlist.clone());
    let (event_tx, _) = mpsc::channel(4);
    let (_stop_tx, stop_rx) = oneshot::channel();

    let res = start_beam_with_port(
        0,
        None,
        ClientInfo {
            alias: "TV".to_string(),
            version: PROTOCOL_VERSION_V2.to_string(),
            device_model: None,
            device_type: None,
            token: "fp".to_string(),
        },
        None,
        Some(ServerConfigV2 {
            pin: None,
            verify_checksums: true,
            event_tx,
        }),
        WebConfig::default(),
        BeamServerConfig {
            trust_policy: PeerTrustPolicy::PairedOnly {
                allowlist,
                pairing_window,
            },
            ..Default::default()
        },
        stop_rx,
    )
    .await;

    assert!(res.is_err());
}

#[tokio::test]
async fn unpaired_rejected_and_one_time_pairing_enforced() {
    let tv = Identity::generate();
    let phone1 = Identity::generate();
    let phone2 = Identity::generate();

    let allowlist = PeerTrustAllowlist::new::<[&str; 0], &str>([]);
    let pairing_window = PairingWindow::new(allowlist.clone());

    let (port, mut pair_rx, _progress_rx, _stop) = start_beam_test_server(
        &tv,
        allowlist.clone(),
        pairing_window.clone(),
        None,
        None,
        Duration::ZERO,
        None,
    )
    .await;

    let c1 = client_for(&phone1, &tv.fp);
    let c2 = client_for(&phone2, &tv.fp);

    // 1. Unpaired device rejected at TLS boundary when pairing window is closed.
    let err = c1
        .register(ProtocolType::Https, "127.0.0.1", port, phone1.register_dto("P1"))
        .await
        .err()
        .expect("unpaired register must fail");
    assert!(err.is_unreachable(), "expected TLS handshake failure, got {err:?}");

    let err = c1
        .pair(
            "127.0.0.1",
            port,
            PairRequestDtoV1 {
                code: "123456".to_string(),
                info: phone1.register_dto("P1"),
            },
        )
        .await
        .err()
        .expect("pair while closed must fail");
    assert!(err.is_unreachable());

    // 2. Open pairing window: wrong code gets 401, non-pair routes still get 403.
    pairing_window.open("654321".to_string(), Duration::from_secs(30)).await;

    let reg_err = c1
        .register(ProtocolType::Https, "127.0.0.1", port, phone1.register_dto("P1"))
        .await
        .err()
        .unwrap();
    assert!(matches!(reg_err, ClientError::StatusCode(e) if e.status == 403));

    let bad_pair = c1
        .pair(
            "127.0.0.1",
            port,
            PairRequestDtoV1 {
                code: "000000".to_string(),
                info: phone1.register_dto("P1"),
            },
        )
        .await
        .err()
        .unwrap();
    assert!(matches!(bad_pair, ClientError::StatusCode(e) if e.status == 401));

    // 3. Correct code pairs phone1, emits BeamPairEvent, and closes window.
    let paired = c1
        .pair(
            "127.0.0.1",
            port,
            PairRequestDtoV1 {
                code: "654321".to_string(),
                info: phone1.register_dto("P1"),
            },
        )
        .await
        .unwrap();
    assert!(paired.body.paired);
    assert!(!pairing_window.is_open());

    let ev = tokio::time::timeout(Duration::from_secs(2), pair_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ev.fingerprint, phone1.fp);

    // 4. Second unpaired device is immediately rejected again (single-use).
    let c2_err = c2
        .pair(
            "127.0.0.1",
            port,
            PairRequestDtoV1 {
                code: "654321".to_string(),
                info: phone2.register_dto("P2"),
            },
        )
        .await
        .err()
        .unwrap();
    assert!(c2_err.is_unreachable());

    // 5. Newly paired phone1 can now register and prepare_upload.
    let reg = c1
        .register(ProtocolType::Https, "127.0.0.1", port, phone1.register_dto("P1"))
        .await
        .unwrap();
    assert_eq!(reg.body.alias, "BEAM TV");
}

#[tokio::test]
async fn upload_limits_and_decision_timeout_enforced() {
    let tv = Identity::generate();
    let phone = Identity::generate();
    let allowlist = PeerTrustAllowlist::new([phone.fp.clone()]);
    let pairing_window = PairingWindow::new(allowlist.clone());

    let limits = UploadLimits {
        max_files: 1,
        max_file_size: 100,
        max_total_size: 100,
        decision_timeout: Duration::from_millis(120),
    };

    let (port, _pair_rx, _progress_rx, _stop) = start_beam_test_server(
        &tv,
        allowlist,
        pairing_window,
        Some(limits),
        None,
        Duration::from_millis(300),
        None,
    )
    .await;

    let client = client_for(&phone, &tv.fp);

    let file = |id: &str, size: u64| FileDto {
        id: id.to_string(),
        file_name: format!("{id}.bin"),
        size,
        file_type: "application/octet-stream".to_string(),
        sha256: None,
        preview: None,
        metadata: None,
    };

    // Too many files -> 413
    let err = client
        .prepare_upload(
            ProtocolType::Https,
            "127.0.0.1",
            port,
            None,
            PrepareUploadRequestDtoV2 {
                info: phone.register_dto("P"),
                files: HashMap::from([
                    ("f1".to_string(), file("f1", 10)),
                    ("f2".to_string(), file("f2", 10)),
                ]),
            },
            None,
            CancellationToken::new(),
        )
        .await
        .err()
        .unwrap();
    assert!(matches!(err, ClientError::StatusCode(e) if e.status == 413));

    // File too large -> 413
    let err = client
        .prepare_upload(
            ProtocolType::Https,
            "127.0.0.1",
            port,
            None,
            PrepareUploadRequestDtoV2 {
                info: phone.register_dto("P"),
                files: HashMap::from([("f1".to_string(), file("f1", 101))]),
            },
            None,
            CancellationToken::new(),
        )
        .await
        .err()
        .unwrap();
    assert!(matches!(err, ClientError::StatusCode(e) if e.status == 413));

    // Decision timeout -> 408
    let err = client
        .prepare_upload(
            ProtocolType::Https,
            "127.0.0.1",
            port,
            None,
            PrepareUploadRequestDtoV2 {
                info: phone.register_dto("P"),
                files: HashMap::from([("f1".to_string(), file("f1", 10))]),
            },
            None,
            CancellationToken::new(),
        )
        .await
        .err()
        .unwrap();
    assert!(matches!(err, ClientError::StatusCode(e) if e.status == 408));
}

#[tokio::test]
async fn staged_part_resume_progress_and_atomic_rename() {
    let tv = Identity::generate();
    let phone = Identity::generate();
    let allowlist = PeerTrustAllowlist::new([phone.fp.clone()]);
    let pairing_window = PairingWindow::new(allowlist.clone());
    let resumable_parts = Arc::new(ResumablePartStore::new(Duration::from_secs(300)));

    let dir = std::env::temp_dir().join(format!("beam-staged-test-{}", uuid::Uuid::new_v4()));
    tokio::fs::create_dir_all(&dir).await.unwrap();

    let (port, _pair_rx, mut progress_rx, _stop) = start_beam_test_server(
        &tv,
        allowlist,
        pairing_window,
        None,
        Some(resumable_parts.clone()),
        Duration::ZERO,
        Some(dir.clone()),
    )
    .await;

    let payload_bytes = b"0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ".to_vec();
    let expected_sha = sha256_hex(&payload_bytes);
    let src_path = dir.join("source.bin");
    tokio::fs::write(&src_path, &payload_bytes).await.unwrap();

    let client_v2 = client_for(&phone, &tv.fp);
    let prep = client_v2
        .prepare_upload(
            ProtocolType::Https,
            "127.0.0.1",
            port,
            None,
            PrepareUploadRequestDtoV2 {
                info: phone.register_dto("P"),
                files: HashMap::from([(
                    "movie".to_string(),
                    FileDto {
                        id: "movie".to_string(),
                        file_name: "movie.bin".to_string(),
                        size: payload_bytes.len() as u64,
                        file_type: "application/octet-stream".to_string(),
                        sha256: Some(expected_sha.clone()),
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
    assert!(prep.offsets.is_empty());

    // Simulate an interrupted upload that dies after sending the first 20 bytes.
    let (chunk_tx, chunk_rx) = mpsc::channel::<Bytes>(4);
    chunk_tx
        .send(Bytes::copy_from_slice(&payload_bytes[..20]))
        .await
        .unwrap();
    let cancel = CancellationToken::new();
    let cancel_trigger = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(80)).await;
        cancel_trigger.cancel();
        drop(chunk_tx);
    });

    let err = client_v2
        .upload(
            ProtocolType::Https,
            "127.0.0.1",
            port,
            None,
            &prep.session_id,
            "movie",
            &prep.files["movie"],
            reqwest::Body::wrap_stream(tokio_stream::wrappers::ReceiverStream::new(chunk_rx).map(
                |b| Ok::<Bytes, std::io::Error>(b),
            )),
            cancel,
        )
        .await
        .err()
        .unwrap();
    assert!(matches!(err, ClientError::Cancelled));

    // Give the server Drop guard a moment to record the partial file length.
    tokio::time::sleep(Duration::from_millis(120)).await;
    let part_path = dir.join("movie.beam.part");
    assert_eq!(tokio::fs::metadata(&part_path).await.unwrap().len(), 20);

    // Prepare upload again: server must advertise offset 20.
    let prep2 = client_v2
        .prepare_upload(
            ProtocolType::Https,
            "127.0.0.1",
            port,
            None,
            PrepareUploadRequestDtoV2 {
                info: phone.register_dto("P"),
                files: HashMap::from([(
                    "movie".to_string(),
                    FileDto {
                        id: "movie".to_string(),
                        file_name: "movie.bin".to_string(),
                        size: payload_bytes.len() as u64,
                        file_type: "application/octet-stream".to_string(),
                        sha256: Some(expected_sha.clone()),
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
    assert_eq!(prep2.offsets.get("movie").copied(), Some(20));

    // Resume using LsHttpClient::upload_v2_resumable from offset 20.
    let client = LsHttpClient::new(
        &phone.key,
        &phone.cert,
        LsHttpClientVersion::V2,
        Some(tv.fp.clone()),
        Some(Duration::from_secs(5)),
    )
    .unwrap();
    let sender_events = Arc::new(std::sync::Mutex::new(Vec::<TransferProgress>::new()));
    let sender_events_clone = sender_events.clone();
    client
        .upload_v2_resumable(
            ProtocolType::Https,
            "127.0.0.1",
            port,
            None,
            &prep2.session_id,
            "movie",
            &prep2.files["movie"],
            20,
            payload_bytes.len() as u64,
            FileContent::Path(src_path),
            move |p| {
                sender_events_clone.lock().unwrap().push(p);
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();

    // Final file exists with full content; .beam.part was atomically renamed away.
    let final_path = dir.join("movie.bin");
    assert_eq!(tokio::fs::read(&final_path).await.unwrap(), payload_bytes);
    assert!(!part_path.exists());

    let mut phases = Vec::new();
    while let Ok(p) = progress_rx.try_recv() {
        phases.push(p.phase);
    }
    assert!(phases.contains(&TransferPhase::Completed));
    assert_eq!(
        sender_events.lock().unwrap().last().unwrap().phase,
        TransferPhase::Completed
    );

    let _ = tokio::fs::remove_dir_all(&dir).await;
}

#[tokio::test]
async fn staged_hash_mismatch_cleans_part_and_symlink_is_rejected() {
    let tv = Identity::generate();
    let phone = Identity::generate();
    let allowlist = PeerTrustAllowlist::new([phone.fp.clone()]);
    let pairing_window = PairingWindow::new(allowlist.clone());
    let resumable_parts = Arc::new(ResumablePartStore::new(Duration::from_secs(300)));

    let dir = std::env::temp_dir().join(format!("beam-staged-err-{}", uuid::Uuid::new_v4()));
    tokio::fs::create_dir_all(&dir).await.unwrap();

    let (port, _pair_rx, _progress_rx, _stop) = start_beam_test_server(
        &tv,
        allowlist,
        pairing_window,
        None,
        Some(resumable_parts.clone()),
        Duration::ZERO,
        Some(dir.clone()),
    )
    .await;

    let client = client_for(&phone, &tv.fp);
    let data = b"corrupt-or-mismatched-payload".to_vec();
    let wrong_sha = "0".repeat(64);

    let prep = client
        .prepare_upload(
            ProtocolType::Https,
            "127.0.0.1",
            port,
            None,
            PrepareUploadRequestDtoV2 {
                info: phone.register_dto("P"),
                files: HashMap::from([(
                    "bad".to_string(),
                    FileDto {
                        id: "bad".to_string(),
                        file_name: "bad.bin".to_string(),
                        size: data.len() as u64,
                        file_type: "application/octet-stream".to_string(),
                        sha256: Some(wrong_sha),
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

    let err = client
        .upload(
            ProtocolType::Https,
            "127.0.0.1",
            port,
            None,
            &prep.session_id,
            "bad",
            &prep.files["bad"],
            reqwest::Body::from(data),
            CancellationToken::new(),
        )
        .await
        .err()
        .unwrap();
    assert!(matches!(err, ClientError::StatusCode(e) if e.status == 422));
    assert!(!dir.join("bad.beam.part").exists());
    assert!(!dir.join("bad.bin").exists());

    // Cancel the first session (which remains active for up to MAX_UPLOAD_ATTEMPTS retries).
    client
        .cancel(ProtocolType::Https, "127.0.0.1", port, &prep.session_id)
        .await
        .unwrap();

    #[cfg(unix)]
    {
        let victim = dir.join("victim.txt");
        tokio::fs::write(&victim, b"do-not-overwrite").await.unwrap();
        let sym_part = dir.join("sym.beam.part");
        if std::os::unix::fs::symlink(&victim, &sym_part).is_ok() {
            let ok_data = b"attacker-bytes".to_vec();
            let prep_sym = client
                .prepare_upload(
                    ProtocolType::Https,
                    "127.0.0.1",
                    port,
                    None,
                    PrepareUploadRequestDtoV2 {
                        info: phone.register_dto("P"),
                        files: HashMap::from([(
                            "sym".to_string(),
                            FileDto {
                                id: "sym".to_string(),
                                file_name: "sym.bin".to_string(),
                                size: ok_data.len() as u64,
                                file_type: "application/octet-stream".to_string(),
                                sha256: Some(sha256_hex(&ok_data)),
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

            let err = client
                .upload(
                    ProtocolType::Https,
                    "127.0.0.1",
                    port,
                    None,
                    &prep_sym.session_id,
                    "sym",
                    &prep_sym.files["sym"],
                    reqwest::Body::from(ok_data),
                    CancellationToken::new(),
                )
                .await
                .err()
                .unwrap();
            assert!(matches!(err, ClientError::StatusCode(e) if e.status == 500));
            assert_eq!(tokio::fs::read(&victim).await.unwrap(), b"do-not-overwrite");
        }
    }

    let _ = tokio::fs::remove_dir_all(&dir).await;
}

#[tokio::test]
async fn discovery_trusted_filter_and_probe_direct_first() {
    let tv = Identity::generate();
    let unpaired = Identity::generate();
    let phone = Identity::generate();

    // Start two TLS servers: one paired TV, one unpaired peer.
    let tv_allow = PeerTrustAllowlist::new([phone.fp.clone()]);
    let tv_pw = PairingWindow::new(tv_allow.clone());
    let (tv_port, _, _, _stop_tv) =
        start_beam_test_server(&tv, tv_allow, tv_pw, None, None, Duration::ZERO, None).await;

    let unpaired_allow = PeerTrustAllowlist::new([phone.fp.clone()]);
    let unpaired_pw = PairingWindow::new(unpaired_allow.clone());
    let (unpaired_port, _, _, _stop_unpaired) = start_beam_test_server(
        &unpaired,
        unpaired_allow,
        unpaired_pw,
        None,
        None,
        Duration::ZERO,
        None,
    )
    .await;

    let trusted = Arc::new(RwLock::new(HashSet::from([tv.fp.clone()])));
    let (_stop_disc, stop_disc_rx) = oneshot::channel();
    let handle = discovery::start_with_beam_config(
        DiscoveryConfig {
            group: Ipv4Addr::new(224, 0, 0, 171),
            group_v6: Some(Ipv6Addr::new(0xff12, 0, 0, 0, 0, 0, 0xfd3a, 0xe429)),
            port: 55399,
            interface_filter: InterfaceFilter::default(),
            device: MulticastDevice {
                alias: "Phone".to_string(),
                version: PROTOCOL_VERSION_V2.to_string(),
                device_model: None,
                device_type: Some(DeviceType::Mobile),
                fingerprint: phone.fp.clone(),
                port: 53317,
                protocol: ProtocolType::Https,
                download: false,
            },
            identity: DeviceIdentity {
                cert_pem: phone.cert.clone(),
                private_key_pem: phone.key.clone(),
            },
            timeout: Duration::from_millis(800),
            event_tx: None,
        },
        BeamDiscoveryConfig {
            trusted_fingerprints: Some(trusted),
            pairing_active: None,
        },
        stop_disc_rx,
    )
    .await;

    // Probing both channels via probe_direct_first returns ONLY the paired TV.
    let found = handle
        .probe_direct_first(
            vec![
                HttpChannel {
                    host: "127.0.0.1".to_string(),
                    port: unpaired_port,
                    protocol: ProtocolType::Https,
                },
                HttpChannel {
                    host: "127.0.0.1".to_string(),
                    port: tv_port,
                    protocol: ProtocolType::Https,
                },
            ],
            false,
        )
        .await
        .unwrap();

    assert_eq!(found.len(), 1);
    assert_eq!(found[0].device.fingerprint, tv.fp);
}

use futures_util::StreamExt;
