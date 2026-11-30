use anyhow::{Context, Result};
use localsend::crypto::cert::generate_self_signed;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const STATE_FILE_NAME: &str = "beam_state.json";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BeamIdentity {
    pub certificate_pem: String,
    pub private_key_pem: String,
    pub fingerprint: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TrustedPeer {
    pub fingerprint: String,
    pub alias: String,
    pub last_ip: Option<String>,
    pub port: u16,
    pub paired_at_ms: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct PersistedState {
    identity: BeamIdentity,
    #[serde(default)]
    trusted_peers: Vec<TrustedPeer>,
}

/// Persisted identity and paired-peer store backed by `<config_dir>/beam_state.json`.
pub struct BeamConfigStore {
    path: PathBuf,
    state: PersistedState,
}

impl BeamConfigStore {
    /// Loads existing BEAM state from `config_dir` or generates a fresh RSA-2048 identity.
    pub fn load_or_create(config_dir: impl AsRef<Path>) -> Result<Self> {
        let dir = config_dir.as_ref();
        std::fs::create_dir_all(dir)
            .with_context(|| format!("Failed to create config dir {}", dir.display()))?;
        let path = dir.join(STATE_FILE_NAME);

        if path.exists() {
            let bytes = std::fs::read(&path)
                .with_context(|| format!("Failed to read {}", path.display()))?;
            let mut state: PersistedState = serde_json::from_slice(&bytes)
                .with_context(|| format!("Failed to parse {}", path.display()))?;
            for peer in &mut state.trusted_peers {
                peer.fingerprint = peer.fingerprint.to_ascii_uppercase();
            }
            return Ok(Self { path, state });
        }

        let cert = generate_self_signed().context("Failed to generate BEAM TLS identity")?;
        let state = PersistedState {
            identity: BeamIdentity {
                certificate_pem: cert.certificate_pem,
                private_key_pem: cert.private_key_pem,
                fingerprint: cert.fingerprint.to_ascii_uppercase(),
            },
            trusted_peers: Vec::new(),
        };
        let store = Self { path, state };
        store.save()?;
        Ok(store)
    }

    pub fn identity(&self) -> &BeamIdentity {
        &self.state.identity
    }

    pub fn trusted_peers(&self) -> &[TrustedPeer] {
        &self.state.trusted_peers
    }

    pub fn trusted_fingerprints(&self) -> HashSet<String> {
        self.state
            .trusted_peers
            .iter()
            .map(|p| p.fingerprint.clone())
            .collect()
    }

    pub fn upsert_peer(
        &mut self,
        fingerprint: String,
        alias: String,
        last_ip: Option<String>,
        port: u16,
    ) -> Result<TrustedPeer> {
        let fp = fingerprint.to_ascii_uppercase();
        let now_ms = current_epoch_ms();
        if let Some(existing) = self
            .state
            .trusted_peers
            .iter_mut()
            .find(|p| p.fingerprint == fp)
        {
            existing.alias = alias;
            if last_ip.is_some() {
                existing.last_ip = last_ip;
            }
            if port > 0 {
                existing.port = port;
            }
            let updated = existing.clone();
            self.save()?;
            return Ok(updated);
        }

        let peer = TrustedPeer {
            fingerprint: fp,
            alias,
            last_ip,
            port,
            paired_at_ms: now_ms,
        };
        self.state.trusted_peers.push(peer.clone());
        self.save()?;
        Ok(peer)
    }

    pub fn remove_peer(&mut self, fingerprint: &str) -> Result<bool> {
        let fp = fingerprint.to_ascii_uppercase();
        let before = self.state.trusted_peers.len();
        self.state.trusted_peers.retain(|p| p.fingerprint != fp);
        let removed = self.state.trusted_peers.len() != before;
        if removed {
            self.save()?;
        }
        Ok(removed)
    }

    fn save(&self) -> Result<()> {
        let json = serde_json::to_vec_pretty(&self.state)?;
        let tmp_path = self.path.with_extension("json.tmp");
        write_private_file(&tmp_path, &json)?;
        std::fs::rename(&tmp_path, &self.path)
            .with_context(|| format!("Failed to persist {}", self.path.display()))?;
        Ok(())
    }
}

fn current_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(unix)]
fn write_private_file(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}

#[cfg(not(unix))]
fn write_private_file(path: &Path, bytes: &[u8]) -> Result<()> {
    std::fs::write(path, bytes)?;
    Ok(())
}
