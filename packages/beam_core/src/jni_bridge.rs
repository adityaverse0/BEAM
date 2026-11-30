use crate::receiver::{BeamReceiver, BeamReceiverConfig, BeamReceiverSink, SavePreparation};
use jni::errors::LogErrorAndDefault;
use jni::objects::{Global, JClass, JObject, JString, JValue};
use jni::sys::{jboolean, jint, jlong, JNI_FALSE, JNI_TRUE};
use jni::{jni_sig, jni_str, EnvUnowned, JavaVM};
use localsend::crypto::cert::fingerprint_from_cert_der;
use localsend::http::client::LsHttpClientV2;
use localsend::http::dto_v2::{PairRequestDtoV1, RegisterDtoV2};
use localsend::http::server::common::save::{TransferPhase, TransferProgress};
use localsend::model::discovery::{DeviceType, ProtocolType, PROTOCOL_VERSION_V2};
use localsend::model::transfer::FileDto;
use std::sync::Arc;
use std::time::Duration;

struct JniReceiverSink {
    jvm: JavaVM,
    callback: Global<JObject<'static>>,
}

impl JniReceiverSink {
    fn phase_str(phase: TransferPhase) -> &'static str {
        match phase {
            TransferPhase::Transferring => "transferring",
            TransferPhase::Verifying => "verifying",
            TransferPhase::Completed => "completed",
            TransferPhase::Failed => "failed",
        }
    }
}

impl BeamReceiverSink for JniReceiverSink {
    fn prepare_save_target(
        &self,
        session_id: &str,
        file_id: &str,
        file: &FileDto,
        sender_alias: &str,
        sender_fingerprint: &str,
    ) -> Result<SavePreparation, String> {
        let fd = self
            .jvm
            .attach_current_thread(|env| -> jni::errors::Result<i32> {
                let j_sid = JString::new(env, session_id)?;
                let j_fid = JString::new(env, file_id)?;
                let j_name = JString::new(env, &file.file_name)?;
                let j_mime = JString::new(env, &file.file_type)?;
                let j_alias = JString::new(env, sender_alias)?;
                let j_fp = JString::new(env, sender_fingerprint)?;
                let size_i64 = i64::try_from(file.size).unwrap_or(i64::MAX);

                let ret = env.call_method(
                    &self.callback,
                    jni_str!("onPrepareSaveTarget"),
                    jni_sig!(
                        (
                            java.lang.String,
                            java.lang.String,
                            java.lang.String,
                            java.lang.String,
                            long,
                            java.lang.String,
                            java.lang.String
                        ) -> int
                    ),
                    &[
                        JValue::Object(j_sid.as_ref()),
                        JValue::Object(j_fid.as_ref()),
                        JValue::Object(j_name.as_ref()),
                        JValue::Object(j_mime.as_ref()),
                        JValue::Long(size_i64),
                        JValue::Object(j_alias.as_ref()),
                        JValue::Object(j_fp.as_ref()),
                    ],
                )?;
                ret.i()
            })
            .map_err(|e| format!("JNI onPrepareSaveTarget failed: {e}"))?;

        if fd < 0 {
            return Err("Android storage resolver rejected save target".to_string());
        }

        #[cfg(target_os = "android")]
        {
            Ok(SavePreparation::Fd(fd))
        }
        #[cfg(not(target_os = "android"))]
        {
            let _ = fd;
            Err("FD save targets require Android OS".to_string())
        }
    }

    fn finalize_save_target(&self, session_id: &str, file_id: &str, success: bool) {
        let _ = self
            .jvm
            .attach_current_thread(|env| -> jni::errors::Result<()> {
                let j_sid = JString::new(env, session_id)?;
                let j_fid = JString::new(env, file_id)?;
                env.call_method(
                    &self.callback,
                    jni_str!("onFinalizeSaveTarget"),
                    jni_sig!((java.lang.String, java.lang.String, boolean) -> void),
                    &[
                        JValue::Object(j_sid.as_ref()),
                        JValue::Object(j_fid.as_ref()),
                        JValue::Bool(success),
                    ],
                )?;
                Ok(())
            });
    }

    fn on_transfer_progress(
        &self,
        session_id: &str,
        file_id: &str,
        file_name: &str,
        sender_alias: &str,
        progress: TransferProgress,
    ) {
        let _ = self
            .jvm
            .attach_current_thread(|env| -> jni::errors::Result<()> {
                let j_sid = JString::new(env, session_id)?;
                let j_fid = JString::new(env, file_id)?;
                let j_name = JString::new(env, file_name)?;
                let j_alias = JString::new(env, sender_alias)?;
                let j_phase = JString::new(env, Self::phase_str(progress.phase))?;
                let bytes = i64::try_from(progress.bytes_transferred).unwrap_or(i64::MAX);
                let total = i64::try_from(progress.total_bytes).unwrap_or(i64::MAX);

                env.call_method(
                    &self.callback,
                    jni_str!("onTransferProgress"),
                    jni_sig!(
                        (
                            java.lang.String,
                            java.lang.String,
                            java.lang.String,
                            java.lang.String,
                            long,
                            long,
                            java.lang.String
                        ) -> void
                    ),
                    &[
                        JValue::Object(j_sid.as_ref()),
                        JValue::Object(j_fid.as_ref()),
                        JValue::Object(j_name.as_ref()),
                        JValue::Object(j_alias.as_ref()),
                        JValue::Long(bytes),
                        JValue::Long(total),
                        JValue::Object(j_phase.as_ref()),
                    ],
                )?;
                Ok(())
            });
    }

    fn on_pairing_completed(&self, fingerprint: &str, alias: &str) {
        let _ = self
            .jvm
            .attach_current_thread(|env| -> jni::errors::Result<()> {
                let j_fp = JString::new(env, fingerprint)?;
                let j_alias = JString::new(env, alias)?;
                env.call_method(
                    &self.callback,
                    jni_str!("onPairingCompleted"),
                    jni_sig!((java.lang.String, java.lang.String) -> void),
                    &[JValue::Object(j_fp.as_ref()), JValue::Object(j_alias.as_ref())],
                )?;
                Ok(())
            });
    }

    fn on_error(&self, code: &str, message: &str) {
        let _ = self
            .jvm
            .attach_current_thread(|env| -> jni::errors::Result<()> {
                let j_code = JString::new(env, code)?;
                let j_msg = JString::new(env, message)?;
                env.call_method(
                    &self.callback,
                    jni_str!("onError"),
                    jni_sig!((java.lang.String, java.lang.String) -> void),
                    &[JValue::Object(j_code.as_ref()), JValue::Object(j_msg.as_ref())],
                )?;
                Ok(())
            });
    }
}

unsafe fn receiver_from_handle<'a>(handle: jlong) -> Option<&'a BeamReceiver> {
    if handle <= 0 {
        return None;
    }
    Some(&*(handle as usize as *const BeamReceiver))
}

#[no_mangle]
pub extern "system" fn Java_org_localsend_localsend_1app_beam_BeamNativeBridge_nativeStartReceiver<
    'caller,
>(
    mut unowned_env: EnvUnowned<'caller>,
    _class: JClass<'caller>,
    config_dir: JString<'caller>,
    device_alias: JString<'caller>,
    port: jint,
    max_file_size_bytes: jlong,
    min_free_space_bytes: jlong,
    callback: JObject<'caller>,
) -> jlong {
    unowned_env
        .with_env(|env| -> jni::errors::Result<jlong> {
            let dir = config_dir.try_to_string(env)?;
            let alias = device_alias.try_to_string(env)?;
            let jvm = env.get_java_vm()?;
            let global_cb = env.new_global_ref(callback)?;

            let mut cfg = BeamReceiverConfig::for_tv(
                dir,
                alias,
                u16::try_from(port).unwrap_or(53317),
            );
            if max_file_size_bytes > 0 {
                cfg.max_file_size_bytes = max_file_size_bytes as u64;
            }
            if min_free_space_bytes >= 0 {
                cfg.min_free_space_bytes = min_free_space_bytes as u64;
            }

            let sink = Arc::new(JniReceiverSink {
                jvm,
                callback: global_cb,
            });
            match BeamReceiver::start_blocking(cfg, sink) {
                Ok(rx) => Ok(Box::into_raw(Box::new(rx)) as usize as jlong),
                Err(err) => {
                    tracing::error!("BEAM nativeStartReceiver failed: {err:#}");
                    Ok(0)
                }
            }
        })
        .resolve::<LogErrorAndDefault>()
}

#[no_mangle]
pub extern "system" fn Java_org_localsend_localsend_1app_beam_BeamNativeBridge_nativeStopReceiver<
    'caller,
>(
    mut unowned_env: EnvUnowned<'caller>,
    _class: JClass<'caller>,
    handle: jlong,
) {
    unowned_env
        .with_env(|_env| -> jni::errors::Result<()> {
            if handle > 0 {
                // SAFETY: `handle` was created via `Box::into_raw` in `nativeStartReceiver`
                // and `nativeStopReceiver` consumes it exactly once on service teardown.
                let rx = unsafe { Box::from_raw(handle as usize as *mut BeamReceiver) };
                rx.shutdown();
            }
            Ok(())
        })
        .resolve::<LogErrorAndDefault>();
}

#[no_mangle]
pub extern "system" fn Java_org_localsend_localsend_1app_beam_BeamNativeBridge_nativeEnablePairing<
    'caller,
>(
    mut unowned_env: EnvUnowned<'caller>,
    _class: JClass<'caller>,
    handle: jlong,
    ttl_seconds: jint,
) -> JString<'caller> {
    unowned_env
        .with_env(|env| -> jni::errors::Result<JString<'caller>> {
            let Some(rx) = (unsafe { receiver_from_handle(handle) }) else {
                return Ok(JString::null());
            };
            let secs = u64::try_from(ttl_seconds.max(15).min(600)).unwrap_or(90);
            let info = rx.enable_pairing(Duration::from_secs(secs));
            let json = serde_json::to_string(&info).unwrap_or_default();
            JString::new(env, json)
        })
        .resolve::<LogErrorAndDefault>()
}

#[no_mangle]
pub extern "system" fn Java_org_localsend_localsend_1app_beam_BeamNativeBridge_nativeDisablePairing<
    'caller,
>(
    mut unowned_env: EnvUnowned<'caller>,
    _class: JClass<'caller>,
    handle: jlong,
) {
    unowned_env
        .with_env(|_env| -> jni::errors::Result<()> {
            if let Some(rx) = unsafe { receiver_from_handle(handle) } {
                rx.disable_pairing();
            }
            Ok(())
        })
        .resolve::<LogErrorAndDefault>();
}

#[no_mangle]
pub extern "system" fn Java_org_localsend_localsend_1app_beam_BeamNativeBridge_nativeRevokePeer<
    'caller,
>(
    mut unowned_env: EnvUnowned<'caller>,
    _class: JClass<'caller>,
    handle: jlong,
    fingerprint: JString<'caller>,
) -> jboolean {
    unowned_env
        .with_env(|env| -> jni::errors::Result<jboolean> {
            let Some(rx) = (unsafe { receiver_from_handle(handle) }) else {
                return Ok(JNI_FALSE);
            };
            let fp = fingerprint.try_to_string(env)?;
            let removed = rx.revoke_peer(&fp).unwrap_or(false);
            Ok(if removed { JNI_TRUE } else { JNI_FALSE })
        })
        .resolve::<LogErrorAndDefault>()
}

#[no_mangle]
pub extern "system" fn Java_org_localsend_localsend_1app_beam_BeamNativeBridge_nativeGetPairedPeersJson<
    'caller,
>(
    mut unowned_env: EnvUnowned<'caller>,
    _class: JClass<'caller>,
    handle: jlong,
) -> JString<'caller> {
    unowned_env
        .with_env(|env| -> jni::errors::Result<JString<'caller>> {
            let Some(rx) = (unsafe { receiver_from_handle(handle) }) else {
                return JString::new(env, "[]");
            };
            let json = serde_json::to_string(&rx.paired_peers()).unwrap_or_else(|_| "[]".into());
            JString::new(env, json)
        })
        .resolve::<LogErrorAndDefault>()
}

#[no_mangle]
pub extern "system" fn Java_org_localsend_localsend_1app_beam_BeamNativeBridge_nativeAnnounceNetworkChange<
    'caller,
>(
    mut unowned_env: EnvUnowned<'caller>,
    _class: JClass<'caller>,
    handle: jlong,
) {
    unowned_env
        .with_env(|_env| -> jni::errors::Result<()> {
            if let Some(rx) = unsafe { receiver_from_handle(handle) } {
                rx.announce_network_change();
            }
            Ok(())
        })
        .resolve::<LogErrorAndDefault>();
}

#[no_mangle]
pub extern "system" fn Java_org_localsend_localsend_1app_beam_BeamNativeBridge_nativeCancelSession<
    'caller,
>(
    mut unowned_env: EnvUnowned<'caller>,
    _class: JClass<'caller>,
    handle: jlong,
    session_id: JString<'caller>,
) {
    unowned_env
        .with_env(|env| -> jni::errors::Result<()> {
            if let Some(rx) = unsafe { receiver_from_handle(handle) } {
                let sid = session_id.try_to_string(env)?;
                rx.cancel_session(sid);
            }
            Ok(())
        })
        .resolve::<LogErrorAndDefault>();
}

#[no_mangle]
pub extern "system" fn Java_org_localsend_localsend_1app_beam_BeamNativeBridge_nativePairWithTv<
    'caller,
>(
    mut unowned_env: EnvUnowned<'caller>,
    _class: JClass<'caller>,
    private_key_pem: JString<'caller>,
    certificate_pem: JString<'caller>,
    ip: JString<'caller>,
    port: jint,
    code: JString<'caller>,
    expected_fingerprint: JString<'caller>,
    alias: JString<'caller>,
) -> JString<'caller> {
    unowned_env
        .with_env(|env| -> jni::errors::Result<JString<'caller>> {
            let key_pem = private_key_pem.try_to_string(env)?;
            let cert_pem = certificate_pem.try_to_string(env)?;
            let ip_str = ip.try_to_string(env)?;
            let code_str = code.try_to_string(env)?;
            let alias_str = alias.try_to_string(env)?;
            let expected_fp = if expected_fingerprint.is_null() {
                None
            } else {
                let s = expected_fingerprint.try_to_string(env)?;
                if s.trim().is_empty() {
                    None
                } else {
                    Some(s)
                }
            };
            let port_u16 = u16::try_from(port).unwrap_or(53317);

            let outcome = pair_blocking(
                &key_pem,
                &cert_pem,
                &ip_str,
                port_u16,
                &code_str,
                expected_fp,
                &alias_str,
            );
            let json = match outcome {
                Ok(val) => val.to_string(),
                Err(err) => serde_json::json!({
                    "ok": false,
                    "error": err.to_string(),
                })
                .to_string(),
            };
            JString::new(env, json)
        })
        .resolve::<LogErrorAndDefault>()
}

fn pair_blocking(
    private_key_pem: &str,
    certificate_pem: &str,
    ip: &str,
    port: u16,
    code: &str,
    expected_fingerprint: Option<String>,
    alias: &str,
) -> anyhow::Result<serde_json::Value> {
    let parsed_cert = pem::parse(certificate_pem)?;
    let my_fp = fingerprint_from_cert_der(parsed_cert.contents());
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    rt.block_on(async move {
        let client = LsHttpClientV2::try_new(
            private_key_pem,
            certificate_pem,
            expected_fingerprint,
            Some(Duration::from_secs(6)),
        )?;
        let res = client
            .pair(
                ip,
                port,
                PairRequestDtoV1 {
                    code: code.to_string(),
                    info: RegisterDtoV2 {
                        alias: alias.to_string(),
                        version: PROTOCOL_VERSION_V2.to_string(),
                        device_model: Some("Android".to_string()),
                        device_type: Some(DeviceType::Mobile),
                        fingerprint: my_fp,
                        port: 0,
                        protocol: ProtocolType::Https,
                        download: false,
                    },
                },
            )
            .await?;

        let verified_fp = res
            .cert_fingerprint
            .ok_or_else(|| anyhow::anyhow!("Missing verified TV certificate fingerprint"))?;

        Ok(serde_json::json!({
            "ok": true,
            "fingerprint": verified_fp.to_ascii_uppercase(),
            "alias": res.body.info.alias,
            "deviceModel": res.body.info.device_model,
            "port": port,
            "ip": ip,
        }))
    })
}
