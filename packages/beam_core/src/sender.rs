use crate::store::{BeamConfigStore, TrustedPeer};
use anyhow::{anyhow, Context, Result};
use localsend::crypto::hash::sha256_file_content;
use localsend::discovery::{DiscoveryHandle, HttpChannel};
use localsend::http::client::{LsHttpClient, LsHttpClientV2, LsHttpClientVersion};
use localsend::http::dto_v2::{PairRequestDtoV1, PrepareUploadRequestDtoV2, RegisterDtoV2};
use localsend::http::server::common::save::TransferProgress;
use localsend::model::discovery::{DeviceType, ProtocolType, PROTOCOL_VERSION_V2};
use localsend::model::transfer::{FileContent, FileDto};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Debug)]
pub struct BeamPairTarget {
    pub ip: String,
    pub port: u16,
    pub expected_fingerprint: Option<String>,
    pub code: String,
}

#[derive(Clone, Debug)]
pub struct BeamSendProgress {
    pub file_id: String,
    pub file_name: String,
    pub progress: TransferProgress,
}

#[derive(Clone, Debug)]
pub struct BeamSendOutcome {
    pub session_id: String,
    pub sent_files: usize,
    pub target_ip: String,
    pub target_port: u16,
}

/// Lightweight phone-side BEAM sender client supporting one-time pairing,
/// direct-wake probing, mTLS pinning, and byte-offset resume.
pub struct BeamSender {
    alias: String,
    model: Option<String>,
    store: BeamConfigStore,
}

impl BeamSender {
    pub fn load_or_create(
        config_dir: impl AsRef<Path>,
        alias: impl Into<String>,
        model: Option<String>,
    ) -> Result<Self> {
        let store = BeamConfigStore::load_or_create(config_dir)?;
        Ok(Self {
            alias: alias.into(),
            model,
            store,
        })
    }

    pub fn fingerprint(&self) -> &str {
        &self.store.identity().fingerprint
    }

    pub fn paired_tvs(&self) -> &[TrustedPeer] {
        self.store.trusted_peers()
    }

    /// Executes the explicit one-time pairing handshake with a TV and persists trust.
    pub async fn pair(&mut self, target: BeamPairTarget) -> Result<TrustedPeer> {
        let id = self.store.identity().clone();
        let client = LsHttpClientV2::try_new(
            &id.private_key_pem,
            &id.certificate_pem,
            target.expected_fingerprint.clone(),
            Some(Duration::from_secs(5)),
        )?;

        let resp = client
            .pair(
                &target.ip,
                target.port,
                PairRequestDtoV1 {
                    code: target.code,
                    info: RegisterDtoV2 {
                        alias: self.alias.clone(),
                        version: PROTOCOL_VERSION_V2.to_string(),
                        device_model: self.model.clone(),
                        device_type: Some(DeviceType::Mobile),
                        fingerprint: id.fingerprint.clone(),
                        port: 0,
                        protocol: ProtocolType::Https,
                        download: false,
                    },
                },
            )
            .await
            .context("BEAM pairing handshake failed")?;

        let verified_fp = resp
            .cert_fingerprint
            .ok_or_else(|| anyhow!("Missing verified TLS server certificate fingerprint"))?;

        if let Some(expected) = &target.expected_fingerprint {
            if !verified_fp.eq_ignore_ascii_case(expected) {
                anyhow::bail!("Paired TV TLS fingerprint mismatch");
            }
        }

        self.store.upsert_peer(
            verified_fp,
            resp.body.info.alias,
            Some(target.ip),
            target.port,
        )
    }

    pub fn revoke_tv(&mut self, fingerprint: &str) -> Result<bool> {
        self.store.remove_peer(fingerprint)
    }

    /// Resolves the paired TV's reachable `(ip, port)` via Direct-Wake first,
    /// falling back to optional multicast discovery only if cached IP misses.
    pub async fn resolve_tv_endpoint(
        &mut self,
        tv_fingerprint: &str,
        discovery: Option<&DiscoveryHandle>,
    ) -> Result<(String, u16)> {
        let peer = self
            .store
            .trusted_peers()
            .iter()
            .find(|p| p.fingerprint.eq_ignore_ascii_case(tv_fingerprint))
            .cloned()
            .ok_or_else(|| anyhow!("TV {tv_fingerprint} is not paired"))?;

        let id = self.store.identity().clone();
        if let Some(last_ip) = &peer.last_ip {
            let client = LsHttpClientV2::try_new(
                &id.private_key_pem,
                &id.certificate_pem,
                Some(peer.fingerprint.clone()),
                Some(Duration::from_millis(1500)),
            )?;
            let reg_dto = RegisterDtoV2 {
                alias: self.alias.clone(),
                version: PROTOCOL_VERSION_V2.to_string(),
                device_model: self.model.clone(),
                device_type: Some(DeviceType::Mobile),
                fingerprint: id.fingerprint.clone(),
                port: 0,
                protocol: ProtocolType::Https,
                download: false,
            };
            if client
                .register(ProtocolType::Https, last_ip, peer.port, reg_dto)
                .await
                .is_ok()
            {
                return Ok((last_ip.clone(), peer.port));
            }
        }

        if let Some(disc) = discovery {
            let known: Vec<HttpChannel> = peer
                .last_ip
                .as_ref()
                .map(|ip| HttpChannel {
                    host: ip.clone(),
                    port: peer.port,
                    protocol: ProtocolType::Https,
                })
                .into_iter()
                .collect();
            if let Ok(devices) = disc.probe_direct_first(known, true).await {
                if let Some(found) = devices
                    .into_iter()
                    .find(|d| d.device.fingerprint.eq_ignore_ascii_case(&peer.fingerprint))
                {
                    if let Some(ch) = found.channels.keys().find_map(|c| c.http()) {
                        let _ = self.store.upsert_peer(
                            peer.fingerprint.clone(),
                            found.device.alias,
                            Some(ch.host.clone()),
                            ch.port,
                        );
                        return Ok((ch.host.clone(), ch.port));
                    }
                }
            }
        }

        peer.last_ip
            .map(|ip| (ip, peer.port))
            .ok_or_else(|| anyhow!("Paired TV is currently unreachable on local network"))
    }

    /// Streams one or more local file paths to a paired TV with SHA-256 verification
    /// and byte-offset resume support.
    pub async fn send_paths(
        &self,
        tv_fingerprint: &str,
        ip: &str,
        port: u16,
        paths: &[PathBuf],
        progress_cb: impl Fn(BeamSendProgress) + Send + Sync + 'static,
        cancel: CancellationToken,
    ) -> Result<BeamSendOutcome> {
        let peer = self
            .store
            .trusted_peers()
            .iter()
            .find(|p| p.fingerprint.eq_ignore_ascii_case(tv_fingerprint))
            .ok_or_else(|| anyhow!("Refusing to send to unpaired device {tv_fingerprint}"))?;

        let id = self.store.identity();
        let client = LsHttpClient::new(
            &id.private_key_pem,
            &id.certificate_pem,
            LsHttpClientVersion::V2,
            Some(peer.fingerprint.clone()),
            Some(Duration::from_secs(10)),
        )?;

        let mut files = HashMap::new();
        let mut path_map = HashMap::new();
        for (idx, path) in paths.iter().enumerate() {
            let meta = tokio::fs::metadata(path)
                .await
                .with_context(|| format!("Cannot stat {}", path.display()))?;
            let size = meta.len();
            let file_name = path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("file")
                .to_string();
            let sha256 = sha256_file_content(
                FileContent::Path(path.clone()),
                &cancel,
                |_| {},
            )
            .await?;

            let file_id = format!("f{idx}");
            files.insert(
                file_id.clone(),
                FileDto {
                    id: file_id.clone(),
                    file_name,
                    size,
                    file_type: "application/octet-stream".to_string(),
                    sha256: Some(sha256),
                    preview: None,
                    metadata: None,
                },
            );
            path_map.insert(file_id, (path.clone(), size));
        }

        let LsHttpClient::V2(ref v2) = client else {
            unreachable!("Requested V2 client");
        };

        let prep = v2
            .prepare_upload(
                ProtocolType::Https,
                ip,
                port,
                None,
                PrepareUploadRequestDtoV2 {
                    info: RegisterDtoV2 {
                        alias: self.alias.clone(),
                        version: PROTOCOL_VERSION_V2.to_string(),
                        device_model: self.model.clone(),
                        device_type: Some(DeviceType::Mobile),
                        fingerprint: id.fingerprint.clone(),
                        port: 0,
                        protocol: ProtocolType::Https,
                        download: false,
                    },
                    files: files.clone(),
                },
                None,
                cancel.clone(),
            )
            .await?;

        let Some(prep_body) = prep.response else {
            return Ok(BeamSendOutcome {
                session_id: String::new(),
                sent_files: 0,
                target_ip: ip.to_string(),
                target_port: port,
            });
        };

        let session_id = prep_body.session_id.clone();
        let progress_cb = Arc::new(progress_cb);
        let mut sent_files = 0;

        for (file_id, token) in prep_body.files {
            let Some((path, total_size)) = path_map.get(&file_id).cloned() else {
                continue;
            };
            let file_name = files
                .get(&file_id)
                .map(|f| f.file_name.clone())
                .unwrap_or_else(|| file_id.clone());
            let offset = prep_body.offsets.get(&file_id).copied().unwrap_or(0);
            let cb = Arc::clone(&progress_cb);
            let fid = file_id.clone();
            let fname = file_name.clone();

            client
                .upload_v2_resumable(
                    ProtocolType::Https,
                    ip,
                    port,
                    None,
                    &session_id,
                    &file_id,
                    &token,
                    offset,
                    total_size,
                    FileContent::Path(path),
                    move |progress| {
                        cb(BeamSendProgress {
                            file_id: fid.clone(),
                            file_name: fname.clone(),
                            progress,
                        });
                    },
                    cancel.clone(),
                )
                .await?;
            sent_files += 1;
        }

        Ok(BeamSendOutcome {
            session_id,
            sent_files,
            target_ip: ip.to_string(),
            target_port: port,
        })
    }
}
