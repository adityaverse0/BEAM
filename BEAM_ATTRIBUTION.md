# BEAM Attribution and Licensing

BEAM is built on top of the open-source [LocalSend](https://github.com/localsend/localsend) codebase, which is licensed under the **Apache License, Version 2.0** (see [`LICENSE`](LICENSE)).

## Upstream Components Preserved

- **`packages/core` (`localsend` Rust crate):** Proven mTLS certificate generation and verification, protocol v2 HTTP server/client (`hyper`, `rustls`, `reqwest`), streaming file I/O, SHA-256 verification, and UDP multicast v2.2 discovery.
- **`packages/localsend_isolates` & `packages/typed_isolates`:** Dart isolate architecture, `flutter_rust_bridge` bindings, and zero-copy Android `content://` file-descriptor streaming helpers (`getFileDescriptorAndroid`).
- **`app/` Flutter foundation:** Refena state management, `StoredSecurityContext` certificate persistence, and platform utilities.

## BEAM Additions & Separation

BEAM-specific functionality is cleanly separated from upstream LocalSend defaults:

- **`packages/core` extensions:** Opt-in `PeerTrustPolicy::PairedOnly`, `PairingWindow` (`POST /api/beam/v1/pair`), `local_network_only` enforcement, `UploadLimits`, `.beam.part` atomic staging with `O_NOFOLLOW` and byte-offset resume, structured `TransferProgress`, hardened Unicode/dotfile filename sanitization, bounded JSON request bodies, and `BeamDiscoveryConfig`. Existing `start_with_port` / `AllowAll` behavior remains intact.
- **`packages/beam_core`:** Dedicated headless receiver engine, persisted `beam_state.json` paired-device store, direct-wake sender, Android JNI bridge (`libbeam_core.so`), and `beam-tv-daemon` binary.
- **`app/android/.../beam/` & `res/`:** Native `BeamShareHandler` (`ACTION_SEND`, `ACTION_SEND_MULTIPLE`, Direct Share `shortcuts.xml`), `BeamTvReceiverService` (headless TV foreground service without `FlutterEngine`), `BeamBootReceiver`, `BeamStorageResolver` (`MediaStore.Downloads` `IS_PENDING`), and non-focusable `BeamTvOverlayBubble`.
- **`app/lib/beam/`:** Slate-Teal BEAM theme tokens, Phone Paired TV hero card & pairing modal, focused `BeamShareSheetPage`, and 10-ft D-pad `BeamTvSetupPage`.
