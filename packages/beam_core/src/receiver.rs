use crate::store::{BeamConfigStore, TrustedPeer};
use anyhow::{Context, Result};
use localsend::discovery::{
    self, BeamDiscoveryConfig, DeviceIdentity, DiscoveryConfig, DiscoveryHandle,
    DEFAULT_DISCOVERY_TIMEOUT,
};
use localsend::http::server::common::save::{FileUploadTarget, TransferPhase, TransferProgress};
use localsend::http::server::common::session::ResumablePartStore;
use localsend::http::server::v2::{
    PairingWindow, PrepareUploadDecisionV2, ServerEventV2, SessionEndReasonV2,
};
use localsend::http::server::web::WebConfig;
use localsend::http::server::{
    start_beam_with_port, BeamPairEvent, BeamServerConfig, PeerTrustAllowlist, PeerTrustPolicy,
    ServerConfigV2, ServerHandle, TlsConfig, UploadLimits,
};
use localsend::http::state::ClientInfo;
use localsend::model::discovery::{DeviceType, ProtocolType, PROTOCOL_VERSION_V2};
use localsend::model::transfer::FileDto;
use localsend::multicast::{
    MulticastDevice, DEFAULT_MULTICAST_GROUP, DEFAULT_MULTICAST_GROUP_V6, DEFAULT_PORT,
};
use localsend::util::filename::{sanitize_path_universal, Rules};
use localsend::util::interface::InterfaceFilter;
use rand::RngExt;
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::{mpsc, oneshot};

pub const DEFAULT_MAX_FILES_PER_SESSION: usize = 500;
pub const DEFAULT_DECISION_TIMEOUT: Duration = Duration::from_secs(15);
pub const DEFAULT_RESUME_TTL: Duration = Duration::from_secs(30 * 60);

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PairingInfo {
    pub code: String,
    pub fingerprint: String,
    pub port: u16,
    pub expires_at_ms: u64,
}

#[derive(Clone, Debug)]
pub struct BeamReceiverConfig {
    pub config_dir: PathBuf,
    pub device_alias: String,
    pub device_model: Option<String>,
    pub port: u16,
    pub multicast_port: u16,
    pub enable_discovery: bool,
    pub local_network_only: bool,
    pub max_file_size_bytes: u64,
    pub max_total_size_bytes: u64,
    pub max_files: usize,
    pub min_free_space_bytes: u64,
}

impl BeamReceiverConfig {
    pub fn for_tv(config_dir: impl Into<PathBuf>, device_alias: impl Into<String>, port: u16) -> Self {
        Self {
            config_dir: config_dir.into(),
            device_alias: device_alias.into(),
            device_model: Some("Android TV".to_string()),
            port,
            multicast_port: DEFAULT_PORT,
            enable_discovery: true,
            local_network_only: true,
            max_file_size_bytes: 32 * 1024 * 1024 * 1024, // 32 GiB
            max_total_size_bytes: 64 * 1024 * 1024 * 1024, // 64 GiB
            max_files: DEFAULT_MAX_FILES_PER_SESSION,
            min_free_space_bytes: 64 * 1024 * 1024, // 64 MiB safety headroom
        }
    }
}

pub enum SavePreparation {
    #[cfg(target_os = "android")]
    Fd(std::os::fd::RawFd),
    StagedPath {
        final_path: PathBuf,
        part_path: PathBuf,
        resume_offset: u64,
        keep_part_on_drop: bool,
    },
}

pub trait BeamReceiverSink: Send + Sync + 'static {
    fn prepare_save_target(
        &self,
        session_id: &str,
        file_id: &str,
        file: &FileDto,
        sender_alias: &str,
        sender_fingerprint: &str,
    ) -> Result<SavePreparation, String>;

    fn finalize_save_target(&self, session_id: &str, file_id: &str, success: bool);

    fn on_transfer_progress(
        &self,
        session_id: &str,
        file_id: &str,
        file_name: &str,
        sender_alias: &str,
        progress: TransferProgress,
    );

    fn on_pairing_completed(&self, fingerprint: &str, alias: &str);

    fn on_error(&self, code: &str, message: &str);
}

struct ActiveSessionMeta {
    sender_alias: String,
    sender_fingerprint: String,
    files: HashMap<String, FileDto>,
}

/// Lightweight headless BEAM receiver engine backed by `packages/core`.
pub struct BeamReceiver {
    port: u16,
    fingerprint: String,
    store: Arc<Mutex<BeamConfigStore>>,
    allowlist: PeerTrustAllowlist,
    pairing_window: Arc<PairingWindow>,
    discovery_trusted: Arc<RwLock<HashSet<String>>>,
    discovery_pairing_active: Arc<AtomicBool>,
    discovery: Option<Arc<DiscoveryHandle>>,
    server_handle: Arc<ServerHandle>,
    server_stop_tx: Option<oneshot::Sender<()>>,
    discovery_stop_tx: Option<oneshot::Sender<()>>,
    runtime: Option<tokio::runtime::Runtime>,
}

impl BeamReceiver {
    /// Starts the headless receiver on a dedicated lightweight 2-worker Tokio runtime.
    pub fn start_blocking(
        config: BeamReceiverConfig,
        sink: Arc<dyn BeamReceiverSink>,
    ) -> Result<Self> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("beam-rx")
            .enable_all()
            .build()
            .context("Failed to build BEAM Tokio runtime")?;

        let mut receiver = runtime.block_on(Self::start_async(config, sink))?;
        receiver.runtime = Some(runtime);
        Ok(receiver)
    }

    /// Starts the headless receiver inside an existing Tokio runtime.
    pub async fn start_async(
        config: BeamReceiverConfig,
        sink: Arc<dyn BeamReceiverSink>,
    ) -> Result<Self> {
        let store = BeamConfigStore::load_or_create(&config.config_dir)?;
        let identity = store.identity().clone();
        let initial_trusted = store.trusted_fingerprints();
        let store = Arc::new(Mutex::new(store));

        let allowlist = PeerTrustAllowlist::new(initial_trusted.iter());
        let pairing_window = PairingWindow::new(allowlist.clone());
        let discovery_trusted = Arc::new(RwLock::new(initial_trusted));
        let discovery_pairing_active = Arc::new(AtomicBool::new(false));
        let resumable_parts = Arc::new(ResumablePartStore::new(DEFAULT_RESUME_TTL));

        let (event_tx, mut event_rx) = mpsc::channel::<ServerEventV2>(64);
        let (pair_tx, mut pair_rx) = mpsc::channel::<BeamPairEvent>(16);
        let (server_stop_tx, server_stop_rx) = oneshot::channel();

        let upload_limits = UploadLimits {
            max_files: config.max_files,
            max_file_size: config.max_file_size_bytes,
            max_total_size: config.max_total_size_bytes,
            decision_timeout: DEFAULT_DECISION_TIMEOUT,
        };

        let server_handle = Arc::new(
            start_beam_with_port(
                config.port,
                Some(TlsConfig {
                    cert: identity.certificate_pem.clone(),
                    private_key: identity.private_key_pem.clone(),
                }),
                ClientInfo {
                    alias: config.device_alias.clone(),
                    version: PROTOCOL_VERSION_V2.to_string(),
                    device_model: config.device_model.clone(),
                    device_type: Some(DeviceType::Headless),
                    token: identity.fingerprint.clone(),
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
                        allowlist: allowlist.clone(),
                        pairing_window: Arc::clone(&pairing_window),
                    },
                    upload_limits: Some(upload_limits),
                    local_network_only: config.local_network_only,
                    pair_event_tx: Some(pair_tx),
                    resumable_parts: Some(resumable_parts),
                },
                server_stop_rx,
            )
            .await?,
        );

        let bound_port = server_handle.port();

        let (discovery, discovery_stop_tx) = if config.enable_discovery {
            let (disc_stop_tx, disc_stop_rx) = oneshot::channel();
            let handle = discovery::start_with_beam_config(
                DiscoveryConfig {
                    group: DEFAULT_MULTICAST_GROUP,
                    group_v6: Some(DEFAULT_MULTICAST_GROUP_V6),
                    port: config.multicast_port,
                    interface_filter: InterfaceFilter::default(),
                    device: MulticastDevice {
                        alias: config.device_alias.clone(),
                        version: PROTOCOL_VERSION_V2.to_string(),
                        device_model: config.device_model.clone(),
                        device_type: Some(DeviceType::Headless),
                        fingerprint: identity.fingerprint.clone(),
                        port: bound_port,
                        protocol: ProtocolType::Https,
                        download: false,
                    },
                    identity: DeviceIdentity {
                        cert_pem: identity.certificate_pem.clone(),
                        private_key_pem: identity.private_key_pem.clone(),
                    },
                    timeout: DEFAULT_DISCOVERY_TIMEOUT,
                    event_tx: None,
                },
                BeamDiscoveryConfig {
                    trusted_fingerprints: Some(Arc::clone(&discovery_trusted)),
                    pairing_active: Some(Arc::clone(&discovery_pairing_active)),
                },
                disc_stop_rx,
            )
            .await;

            // Initial event-driven announcement so paired phone sees TV on startup.
            handle.announce().await;
            (Some(Arc::new(handle)), Some(disc_stop_tx))
        } else {
            (None, None)
        };

        // Handle pairing completion events: persist peer and update discovery allowlist.
        {
            let store = Arc::clone(&store);
            let discovery_trusted = Arc::clone(&discovery_trusted);
            let discovery_pairing_active = Arc::clone(&discovery_pairing_active);
            let sink = Arc::clone(&sink);
            tokio::spawn(async move {
                while let Some(pair_event) = pair_rx.recv().await {
                    let peer_fp = pair_event.fingerprint.to_ascii_uppercase();
                    let alias = pair_event.info.alias.clone();
                    let ip_str = pair_event.ip.ip.to_string();
                    let peer_port = pair_event.info.port;

                    if let Ok(mut guard) = store.lock() {
                        if let Err(err) =
                            guard.upsert_peer(peer_fp.clone(), alias.clone(), Some(ip_str), peer_port)
                        {
                            sink.on_error("STORE_SAVE_FAILED", &err.to_string());
                        } else if let Ok(mut set) = discovery_trusted.write() {
                            set.insert(peer_fp.clone());
                        }
                    }
                    discovery_pairing_active.store(false, Ordering::Release);
                    sink.on_pairing_completed(&peer_fp, &alias);
                }
            });
        }

        // Handle v2 server transfer events.
        {
            let allowlist = allowlist.clone();
            let sink = Arc::clone(&sink);
            tokio::spawn(async move {
                let mut sessions: HashMap<String, ActiveSessionMeta> = HashMap::new();
                while let Some(event) = event_rx.recv().await {
                    match event {
                        ServerEventV2::PrepareUpload {
                            session_id,
                            info,
                            sender_fingerprint,
                            files,
                            decision_tx,
                            ..
                        } => {
                            let trusted_fp = sender_fingerprint
                                .map(|s| s.to_ascii_uppercase())
                                .filter(|fp| allowlist.is_trusted(fp));

                            let Some(fp) = trusted_fp else {
                                let _ = decision_tx.send(PrepareUploadDecisionV2::Decline);
                                continue;
                            };

                            let accepted_ids: HashSet<String> = files.keys().cloned().collect();
                            sessions.insert(
                                session_id,
                                ActiveSessionMeta {
                                    sender_alias: info.alias,
                                    sender_fingerprint: fp,
                                    files,
                                },
                            );
                            let _ = decision_tx.send(PrepareUploadDecisionV2::Accept(accepted_ids));
                        }
                        ServerEventV2::FileUpload {
                            session_id,
                            file_id,
                            file,
                            target_tx,
                        } => {
                            let (sender_alias, sender_fp) = sessions
                                .get(&session_id)
                                .map(|m| (m.sender_alias.clone(), m.sender_fingerprint.clone()))
                                .unwrap_or_else(|| ("Paired Phone".to_string(), String::new()));

                            let prep = sink.prepare_save_target(
                                &session_id,
                                &file_id,
                                &file,
                                &sender_alias,
                                &sender_fp,
                            );

                            let Ok(prep) = prep else {
                                if let Err(err) = prep {
                                    sink.on_error("TARGET_PREPARE_FAILED", &err);
                                }
                                continue;
                            };

                            let (result_tx, result_rx) = oneshot::channel::<Result<(), String>>();
                            let (progress_tx, mut progress_rx) =
                                mpsc::channel::<TransferProgress>(32);

                            let display_name = sanitize_path_universal(&file.file_name);
                            let progress_sink = Arc::clone(&sink);
                            let p_sid = session_id.clone();
                            let p_fid = file_id.clone();
                            let p_name = display_name.clone();
                            let p_alias = sender_alias.clone();
                            tokio::spawn(async move {
                                while let Some(progress) = progress_rx.recv().await {
                                    progress_sink.on_transfer_progress(
                                        &p_sid, &p_fid, &p_name, &p_alias, progress,
                                    );
                                }
                            });

                            let finalize_sink = Arc::clone(&sink);
                            let f_sid = session_id.clone();
                            let f_fid = file_id.clone();
                            let f_name = display_name;
                            let f_alias = sender_alias;
                            let total_bytes = file.size;
                            tokio::spawn(async move {
                                match result_rx.await {
                                    Ok(Ok(())) => {
                                        finalize_sink.finalize_save_target(&f_sid, &f_fid, true);
                                        finalize_sink.on_transfer_progress(
                                            &f_sid,
                                            &f_fid,
                                            &f_name,
                                            &f_alias,
                                            TransferProgress {
                                                bytes_transferred: total_bytes,
                                                total_bytes,
                                                phase: TransferPhase::Completed,
                                            },
                                        );
                                    }
                                    Ok(Err(err)) => {
                                        finalize_sink.finalize_save_target(&f_sid, &f_fid, false);
                                        finalize_sink.on_transfer_progress(
                                            &f_sid,
                                            &f_fid,
                                            &f_name,
                                            &f_alias,
                                            TransferProgress {
                                                bytes_transferred: 0,
                                                total_bytes,
                                                phase: TransferPhase::Failed,
                                            },
                                        );
                                        finalize_sink.on_error("TRANSFER_FAILED", &err);
                                    }
                                    Err(_) => {
                                        finalize_sink.finalize_save_target(&f_sid, &f_fid, false);
                                    }
                                }
                            });

                            let target = match prep {
                                #[cfg(target_os = "android")]
                                SavePreparation::Fd(fd) => {
                                    // Legacy `Fd` uses `u64` progress; bridge it into `TransferProgress`.
                                    let (u64_tx, mut u64_rx) = mpsc::channel::<u64>(32);
                                    let mapped_tx = progress_tx.clone();
                                    let expected = file.size;
                                    tokio::spawn(async move {
                                        while let Some(bytes) = u64_rx.recv().await {
                                            let phase = if bytes >= expected && expected > 0 {
                                                TransferPhase::Verifying
                                            } else {
                                                TransferPhase::Transferring
                                            };
                                            let _ = mapped_tx.try_send(TransferProgress {
                                                bytes_transferred: bytes,
                                                total_bytes: expected,
                                                phase,
                                            });
                                        }
                                    });
                                    FileUploadTarget::Fd {
                                        fd,
                                        result_tx,
                                        progress_tx: Some(u64_tx),
                                    }
                                }
                                SavePreparation::StagedPath {
                                    final_path,
                                    part_path,
                                    resume_offset,
                                    keep_part_on_drop,
                                } => FileUploadTarget::StagedPath {
                                    final_path,
                                    part_path,
                                    resume_offset,
                                    keep_part_on_drop,
                                    result_tx,
                                    progress_tx: Some(progress_tx),
                                },
                            };

                            let _ = target_tx.send(target);
                        }
                        ServerEventV2::SessionEnd { session_id, reason } => {
                            if let Some(meta) = sessions.remove(&session_id) {
                                if matches!(reason, SessionEndReasonV2::Cancelled) {
                                    for (file_id, file) in meta.files {
                                        sink.on_transfer_progress(
                                            &session_id,
                                            &file_id,
                                            &sanitize_path_universal(&file.file_name),
                                            &meta.sender_alias,
                                            TransferProgress {
                                                bytes_transferred: 0,
                                                total_bytes: file.size,
                                                phase: TransferPhase::Failed,
                                            },
                                        );
                                    }
                                }
                            }
                        }
                        ServerEventV2::PrepareUploadAborted { session_id } => {
                            sessions.remove(&session_id);
                        }
                        ServerEventV2::ListenerFailed { error } => {
                            sink.on_error("LISTENER_FAILED", &error);
                        }
                        ServerEventV2::Register { .. }
                        | ServerEventV2::CancelReceived { .. } => {}
                    }
                }
            });
        }

        Ok(Self {
            port: bound_port,
            fingerprint: identity.fingerprint,
            store,
            allowlist,
            pairing_window,
            discovery_trusted,
            discovery_pairing_active,
            discovery,
            server_handle,
            server_stop_tx: Some(server_stop_tx),
            discovery_stop_tx,
            runtime: None,
        })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn fingerprint(&self) -> &str {
        &self.fingerprint
    }

    pub fn enable_pairing(&self, ttl: Duration) -> PairingInfo {
        let code = format!("{:06}", rand::rng().random_range(0..1_000_000_u32));
        let expires_at_ms = current_epoch_ms().saturating_add(ttl.as_millis() as u64);
        self.discovery_pairing_active.store(true, Ordering::Release);

        let window = Arc::clone(&self.pairing_window);
        let code_clone = code.clone();
        self.spawn_bg(async move {
            window.open(code_clone, ttl).await;
        });

        if let Some(disc) = &self.discovery {
            let disc = Arc::clone(disc);
            self.spawn_bg(async move {
                disc.announce().await;
            });
        }

        PairingInfo {
            code,
            fingerprint: self.fingerprint.clone(),
            port: self.port,
            expires_at_ms,
        }
    }

    pub fn disable_pairing(&self) {
        self.discovery_pairing_active.store(false, Ordering::Release);
        let window = Arc::clone(&self.pairing_window);
        self.spawn_bg(async move {
            window.close().await;
        });
    }

    pub fn revoke_peer(&self, fingerprint: &str) -> Result<bool> {
        let removed = {
            let mut guard = self
                .store
                .lock()
                .map_err(|_| anyhow::anyhow!("store lock poisoned"))?;
            guard.remove_peer(fingerprint)?
        };

        self.allowlist.remove_trusted(fingerprint);
        if let Ok(mut set) = self.discovery_trusted.write() {
            set.remove(&fingerprint.to_ascii_uppercase());
        }
        if let Some(disc) = &self.discovery {
            disc.remove_device(&fingerprint.to_ascii_uppercase());
        }
        Ok(removed)
    }

    pub fn paired_peers(&self) -> Vec<TrustedPeer> {
        self.store
            .lock()
            .map(|g| g.trusted_peers().to_vec())
            .unwrap_or_default()
    }

    pub fn announce_network_change(&self) {
        if let Some(disc) = &self.discovery {
            let disc = Arc::clone(disc);
            self.spawn_bg(async move {
                disc.announce().await;
            });
        }
    }

    pub fn cancel_session(&self, session_id: String) {
        let handle = Arc::clone(&self.server_handle);
        self.spawn_bg(async move {
            handle.cancel_v2_session(&session_id).await;
        });
    }

    pub fn shutdown(mut self) {
        if let Some(tx) = self.discovery_stop_tx.take() {
            let _ = tx.send(());
        }
        if let Some(tx) = self.server_stop_tx.take() {
            let _ = tx.send(());
        }
        if let Some(rt) = self.runtime.take() {
            rt.shutdown_timeout(Duration::from_secs(2));
        }
    }

    fn spawn_bg<F>(&self, fut: F)
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        if let Some(rt) = &self.runtime {
            rt.spawn(fut);
        } else {
            tokio::spawn(fut);
        }
    }
}

/// Safe default filename sanitizer helper exposed to callers.
pub fn sanitize_beam_filename(raw: &str) -> String {
    let cleaned = sanitize_path_universal(raw);
    let leaf = Path::new(&cleaned)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("file");
    localsend::util::filename::sanitize(leaf, Rules::Universal)
}

fn current_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
