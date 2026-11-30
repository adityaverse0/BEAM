# BEAM Setup, Build & ADB Guide (Android Phone & Android TV)

## 1. Architecture Overview

BEAM connects **only** your paired Android phone and Android TV over your local Wi-Fi/Ethernet network:

- **Phone:** Integrates with Android's native Sharesheet (`ACTION_SEND`, `ACTION_SEND_MULTIPLE`) and Android Direct Share shortcuts (`BEAM -> My TV`). Streams `content://` URIs directly via file descriptors (`FileContent::Fd`) without copying large files into temp cache.
- **Android TV:** Runs a headless Kotlin foreground service (`BeamTvReceiverService`) backed directly by Rust (`libbeam_core.so`) via JNI — **zero `FlutterEngine` or Dart VM runs in the background**. Only mTLS-authenticated paired phones are accepted; unpaired devices are rejected at the TLS handshake boundary. Incoming files stream directly to `Download/BEAM/` via `MediaStore.Downloads` (`IS_PENDING`) while showing a non-focusable corner overlay bubble (`BeamTvOverlayBubble`) or silent notification fallback without interrupting video playback.

---

## 2. Building Both APKs (Dev Workstation with Flutter + Android SDK + NDK)

> Note: Ensure `flutter` (pinned in `.fvmrc`), JDK 21, Android SDK (compileSdk 36 / buildTools 36.0.0), Android NDK, and `cargo-ndk` are installed on your build machine.

### Step 1: Build the headless Rust JNI library (`libbeam_core.so`)

From the repository root:

```bash
rustup target add aarch64-linux-android armv7-linux-androideabi x86_64-linux-android
cargo install cargo-ndk

cargo ndk \
  -t arm64-v8a \
  -t armeabi-v7a \
  -t x86_64 \
  -o app/android/app/src/main/jniLibs \
  build --manifest-path packages/beam_core/Cargo.toml --release --lib
```

This outputs `libbeam_core.so` into `app/android/app/src/main/jniLibs/<abi>/libbeam_core.so` so `BeamNativeBridge` (`System.loadLibrary("beam_core")`) loads it on Android TV and Phone.

### Step 2: Build the Flutter + Android APK

From `app/`:

```bash
fvm flutter pub get
fvm dart run slang
fvm dart run build_runner build --delete-conflicting-outputs
fvm flutter build apk --release --split-per-abi
```

Output APKs (for `arm64-v8a` phones and TVs, use `app-arm64-v8a-release.apk`; older 32-bit Android TV sticks use `app-armeabi-v7a-release.apk`):
- `app/build/app/outputs/flutter-apk/app-arm64-v8a-release.apk`
- `app/build/app/outputs/flutter-apk/app-armeabi-v7a-release.apk`

---

## 3. ADB Installation & Configuration

### Android Phone

```bash
adb -s <PHONE_SERIAL> install -r app/build/app/outputs/flutter-apk/app-arm64-v8a-release.apk
```

Verify Android Sharesheet & Direct Share registration:
```bash
adb -s <PHONE_SERIAL> shell cmd package query-activities -a android.intent.action.SEND -t "image/*"
```

### Android TV

Check TV ABI first (`arm64-v8a` vs `armeabi-v7a`):
```bash
adb connect <TV_IP>:5555
adb -s <TV_IP>:5555 shell getprop ro.product.cpu.abi
adb -s <TV_IP>:5555 install -r app/build/app/outputs/flutter-apk/app-arm64-v8a-release.apk
```

Recommended ADB setup for reliable background TV receiving (supported standard Android settings — does not disable system security):

```bash
# 1. Grant notification permission (Android 13+ / API 33+)
adb -s <TV_IP>:5555 shell pm grant org.localsend.localsend_app android.permission.POST_NOTIFICATIONS

# 2. Exempt BEAM from Doze / App Standby so background sockets & BOOT_COMPLETED FGS work on Android 12–15+
adb -s <TV_IP>:5555 shell dumpsys deviceidle whitelist +org.localsend.localsend_app

# 3. Allow floating transfer bubble overlay (where the TV ROM supports SYSTEM_ALERT_WINDOW)
adb -s <TV_IP>:5555 shell appops set org.localsend.localsend_app SYSTEM_ALERT_WINDOW allow

# 4. Launch BEAM once on TV to initialize identity & start BeamTvReceiverService
adb -s <TV_IP>:5555 shell am start -n org.localsend.localsend_app/.MainActivity
```

Verify the headless TV service is running and measure real RAM/CPU on TV:
```bash
adb -s <TV_IP>:5555 shell dumpsys activity services org.localsend.localsend_app/.beam.BeamTvReceiverService
adb -s <TV_IP>:5555 shell dumpsys meminfo org.localsend.localsend_app
adb -s <TV_IP>:5555 shell top -b -n 1 -p $(adb -s <TV_IP>:5555 shell pidof org.localsend.localsend_app)
```

---

## 4. One-Time Pairing & Everyday Use

1. **On Android TV:** Open **BEAM** once -> the TV setup screen displays a **QR code**, **6-digit pairing code**, and **TV IP:Port** (pairing window stays open for 5 minutes and auto-closes after a phone pairs).
2. **On Android Phone:** Open **BEAM** -> tap **Pair TV** -> enter the **6-digit code** (and TV IP if needed) or paste the `beam://pair?...` payload -> tap **Pair & Trust**.
   - Phone performs mTLS pairing (`POST /api/beam/v1/pair`).
   - TV persists Phone's SHA-256 certificate fingerprint in `beam_state.json`.
   - Phone saves TV in `favoritesProvider` and publishes an Android Direct Share shortcut (`BEAM -> My TV`).
3. **Everyday transfers:**
   - Open Gallery / Files / Chrome on Phone -> **Share** -> tap **BEAM -> My TV**.
   - Transfer starts automatically; TV shows the small non-focusable corner bubble and saves files to **`Download/BEAM/`**.
4. **Revoking trust:**
   - On Phone: **Paired TV card -> menu -> Revoke Pairing**.
   - On TV: **BEAM TV Setup -> Paired Phones -> Revoke**.
   - Revoked devices are immediately rejected at the mTLS handshake boundary.

---

## 5. Known Android TV Limitations & Fallbacks

- **Android 15+ (`targetSdk >= 35`) `BOOT_COMPLETED` `dataSync` FGS restriction:** If battery optimization exemption is *not* granted, `BeamBootReceiver` intentionally skips `startForegroundService()` (avoiding `ForegroundServiceStartNotAllowedException`) and posts a lightweight one-tap `"Tap to start BEAM Receiver"` notification.
- **Android TV Go / OEMs without `SYSTEM_ALERT_WINDOW`:** Some TV firmware strips `ACTION_MANAGE_OVERLAY_PERMISSION`. `BeamTvOverlayBubble` checks `Settings.canDrawOverlays()` and catches `WindowManager` failures, falling back cleanly to a silent notification / completion `Toast` without crashing or stealing D-pad focus.
- **Android TV without `DocumentsUI`:** `BeamStorageResolver` avoids `ACTION_OPEN_DOCUMENT_TREE` and writes directly via `MediaStore.Downloads` (`Download/BEAM/`, `IS_PENDING = 1` -> `0`) on Android 10+ and `Download/BEAM/` + `MediaScannerConnection` on Android 9.
