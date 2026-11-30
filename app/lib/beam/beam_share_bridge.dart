import 'dart:async';
import 'dart:convert';

import 'package:collection/collection.dart';
import 'package:flutter/foundation.dart';
import 'package:flutter/services.dart';
import 'package:localsend_app/model/cross_file.dart';
import 'package:localsend_app/model/persistence/favorite_device.dart';
import 'package:localsend_isolates/util/file_path_helper.dart';
import 'package:logging/logging.dart';

const _beamChannel = MethodChannel('org.localsend.localsend_app/beam');
final _logger = Logger('BeamShareBridge');

/// Metadata for a single file received from an Android share intent.
///
/// [uri] is either a `content://` URI (streamed zero-copy via `getFileDescriptorAndroid`
/// -> Rust `FileContent::Fd`) or a canonicalized local filesystem path.
class BeamSharedFile {
  final String name;
  final int size;
  final String uri;
  final String? lastModified;

  const BeamSharedFile({
    required this.name,
    required this.size,
    required this.uri,
    required this.lastModified,
  });

  factory BeamSharedFile.fromMap(Map<dynamic, dynamic> map) {
    final rawSize = map['size'];
    return BeamSharedFile(
      name: (map['name'] as String?) ?? 'shared_file',
      size: rawSize is int ? rawSize : (rawSize as num?)?.toInt() ?? 0,
      uri: map['uri'] as String,
      lastModified: map['lastModified'] as String?,
    );
  }

  /// Converts this shared file into a [CrossFile] preserving [uri] as `path`
  /// so hashing and upload stream directly from the Android file descriptor.
  CrossFile toCrossFile() {
    return CrossFile(
      name: name,
      fileType: name.guessFileType(),
      size: size,
      thumbnail: null,
      asset: null,
      path: uri,
      bytes: null,
      lastModified: lastModified,
      lastAccessed: null,
    );
  }
}

/// Parsed Android share intent payload returned over the BEAM method channel.
class BeamSharePayload {
  final String? shortcutId;
  final String? text;
  final List<BeamSharedFile> files;

  const BeamSharePayload({
    required this.shortcutId,
    required this.text,
    required this.files,
  });

  bool get isEmpty => (text == null || text!.trim().isEmpty) && files.isEmpty;

  factory BeamSharePayload.fromMap(Map<dynamic, dynamic> map) {
    final rawFiles = map['files'] as List<dynamic>? ?? const [];
    return BeamSharePayload(
      shortcutId: map['shortcutId'] as String?,
      text: map['text'] as String?,
      files: rawFiles
          .whereType<Map<dynamic, dynamic>>()
          .where((entry) => entry['uri'] is String && entry['name'] is String)
          .map(BeamSharedFile.fromMap)
          .toList(),
    );
  }

  List<CrossFile> toCrossFiles() => files.map((f) => f.toCrossFile()).toList();

  /// Resolves [shortcutId] (when launched from Android Direct Share) to a paired TV.
  FavoriteDevice? matchTargetDevice(List<FavoriteDevice> favorites) {
    final id = shortcutId;
    if (id == null || id.isEmpty) {
      return null;
    }
    return favorites.firstWhereOrNull((d) => d.fingerprint == id) ?? favorites.firstWhereOrNull((d) => d.id == id);
  }
}

/// Dart interface for the `org.localsend.localsend_app/beam` platform channel.
class BeamShareBridge {
  BeamShareBridge._();

  static final BeamShareBridge instance = BeamShareBridge._();

  bool _isAndroid() => !kIsWeb && defaultTargetPlatform == TargetPlatform.android;

  /// Fetches and consumes the cold-start Android share payload, if any.
  Future<BeamSharePayload?> getInitialSharePayload() async {
    if (!_isAndroid()) return null;
    try {
      final raw = await _beamChannel.invokeMethod<Map<dynamic, dynamic>>('getInitialSharePayload');
      if (raw == null) return null;
      final payload = BeamSharePayload.fromMap(raw);
      return payload.isEmpty ? null : payload;
    } on MissingPluginException {
      return null;
    } catch (e, st) {
      _logger.warning('Failed to get initial BEAM share payload', e, st);
      return null;
    }
  }

  /// Registers the warm-start `onSharePayload` handler and signals Kotlin to flush
  /// any share intents that arrived while Dart was initializing.
  Future<void> sharePayloadReady({
    required FutureOr<void> Function(BeamSharePayload payload) onPayload,
  }) async {
    if (!_isAndroid()) return;

    _beamChannel.setMethodCallHandler((call) async {
      if (call.method == 'onSharePayload' && call.arguments is Map) {
        final payload = BeamSharePayload.fromMap(call.arguments as Map<dynamic, dynamic>);
        if (!payload.isEmpty) {
          await onPayload(payload);
        }
      }
    });

    try {
      final pending = await _beamChannel.invokeMethod<List<dynamic>>('sharePayloadReady');
      if (pending != null) {
        for (final item in pending) {
          if (item is Map) {
            final payload = BeamSharePayload.fromMap(item);
            if (!payload.isEmpty) {
              await onPayload(payload);
            }
          }
        }
      }
    } on MissingPluginException {
      // Non-Android or native channel not wired yet.
    } catch (e, st) {
      _logger.warning('Failed to flush pending BEAM share payloads', e, st);
    }
  }

  void dispose() {
    if (!_isAndroid()) return;
    _beamChannel.setMethodCallHandler(null);
  }

  /// Publishes paired TVs as Android Direct Share targets (`BEAM -> <alias>`).
  Future<void> syncDirectShareShortcuts(List<FavoriteDevice> favorites) async {
    if (!_isAndroid()) return;
    try {
      final targets = favorites
          .map(
            (device) => {
              'id': device.fingerprint.isNotEmpty ? device.fingerprint : device.id,
              'alias': device.alias,
            },
          )
          .toList();
      await _beamChannel.invokeMethod<void>('syncDirectShareShortcuts', {
        'targets': targets,
      });
    } on MissingPluginException {
      // Non-Android or native channel not wired yet.
    } catch (e, st) {
      _logger.warning('Failed to sync BEAM direct share shortcuts', e, st);
    }
  }

  /// Calls the native BEAM pairing handshake (`POST /api/beam/v1/pair`) using the
  /// phone's mTLS client certificate and private key, returning parsed JSON on success.
  Future<Map<String, dynamic>?> pairWithTv({
    required String privateKeyPem,
    required String certificatePem,
    required String ip,
    required int port,
    required String code,
    String? expectedFingerprint,
    required String alias,
  }) async {
    if (!_isAndroid()) return null;
    try {
      final raw = await _beamChannel.invokeMethod<String>('pairWithTv', {
        'privateKey': privateKeyPem,
        'certificate': certificatePem,
        'ip': ip,
        'port': port,
        'code': code,
        'expectedFingerprint': expectedFingerprint,
        'alias': alias,
      });
      if (raw == null || raw.isEmpty) return null;
      final decoded = jsonDecode(raw);
      return decoded is Map<String, dynamic> ? decoded : null;
    } on MissingPluginException {
      return null;
    } catch (e, st) {
      _logger.warning('BEAM pairWithTv failed', e, st);
      return {'ok': false, 'error': e.toString()};
    }
  }
}
