use anyhow::Result;
use beam_core::receiver::{sanitize_beam_filename, BeamReceiver, BeamReceiverConfig, BeamReceiverSink, SavePreparation};
use localsend::http::server::common::save::TransferProgress;
use localsend::model::transfer::FileDto;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

struct DaemonSink {
    save_dir: PathBuf,
}

impl BeamReceiverSink for DaemonSink {
    fn prepare_save_target(
        &self,
        _session_id: &str,
        file_id: &str,
        file: &FileDto,
        _sender_alias: &str,
        _sender_fingerprint: &str,
    ) -> Result<SavePreparation, String> {
        std::fs::create_dir_all(&self.save_dir).map_err(|e| e.to_string())?;
        let clean_name = sanitize_beam_filename(&file.file_name);
        let final_path = unique_path(&self.save_dir.join(&clean_name));
        let part_name = format!(".beam.part_{file_id}_{clean_name}");
        let part_path = self.save_dir.join(part_name);
        let resume_offset = std::fs::metadata(&part_path).map(|m| m.len()).unwrap_or(0);
        Ok(SavePreparation::StagedPath {
            final_path,
            part_path,
            resume_offset,
            keep_part_on_drop: true,
        })
    }

    fn finalize_save_target(&self, _session_id: &str, _file_id: &str, _success: bool) {}

    fn on_transfer_progress(
        &self,
        session_id: &str,
        file_id: &str,
        file_name: &str,
        sender_alias: &str,
        progress: TransferProgress,
    ) {
        tracing::debug!(
            session_id,
            file_id,
            file_name,
            sender_alias,
            bytes = progress.bytes_transferred,
            total = progress.total_bytes,
            phase = ?progress.phase,
            "BEAM transfer progress"
        );
    }

    fn on_pairing_completed(&self, fingerprint: &str, alias: &str) {
        tracing::info!(fingerprint, alias, "BEAM paired new device");
    }

    fn on_error(&self, code: &str, message: &str) {
        tracing::warn!(code, message, "BEAM receiver error");
    }
}

fn unique_path(base: &PathBuf) -> PathBuf {
    if !base.exists() {
        return base.clone();
    }
    let stem = base
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("file");
    let ext = base.extension().and_then(|e| e.to_str());
    let parent = base.parent().unwrap_or_else(|| std::path::Path::new("."));
    for idx in 1..10_000_u32 {
        let candidate = match ext {
            Some(ext) => parent.join(format!("{stem} ({idx}).{ext}")),
            None => parent.join(format!("{stem} ({idx})")),
        };
        if !candidate.exists() {
            return candidate;
        }
    }
    base.clone()
}

fn parse_arg(args: &[String], flag: &str) -> Option<String> {
    args.windows(2)
        .find(|w| w[0] == flag)
        .map(|w| w[1].clone())
}

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() -> Result<()> {
    let max_level = if std::env::var("RUST_LOG").ok().as_deref() == Some("debug") {
        tracing::Level::DEBUG
    } else if std::env::var("RUST_LOG").ok().as_deref() == Some("info") {
        tracing::Level::INFO
    } else {
        tracing::Level::WARN
    };
    tracing_subscriber::fmt().with_max_level(max_level).init();

    let args: Vec<String> = std::env::args().collect();
    let config_dir = parse_arg(&args, "--config-dir")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("./beam-tv-config"));
    let save_dir = parse_arg(&args, "--save-dir")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("./beam-tv-downloads"));
    let alias = parse_arg(&args, "--alias").unwrap_or_else(|| "BEAM TV".to_string());
    let port: u16 = parse_arg(&args, "--port")
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let enable_discovery = !args.iter().any(|a| a == "--no-discovery");
    let pair_ttl: Option<u64> = parse_arg(&args, "--pair-ttl").and_then(|s| s.parse().ok());

    let mut cfg = BeamReceiverConfig::for_tv(config_dir, alias, port);
    cfg.enable_discovery = enable_discovery;

    let sink = Arc::new(DaemonSink { save_dir });
    let receiver = BeamReceiver::start_async(cfg, sink).await?;

    let pairing = pair_ttl.map(|secs| receiver.enable_pairing(Duration::from_secs(secs)));

    let ready_json = serde_json::json!({
        "status": "ready",
        "port": receiver.port(),
        "fingerprint": receiver.fingerprint(),
        "pairing": pairing,
    });
    println!("{ready_json}");

    tokio::signal::ctrl_c().await?;
    receiver.shutdown();
    Ok(())
}
