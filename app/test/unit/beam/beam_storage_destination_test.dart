import 'package:flutter/foundation.dart';
import 'package:flutter/services.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:localsend_app/beam/beam_tv_setup_page.dart';

void main() {
  TestWidgetsFlutterBinding.ensureInitialized();

  const channel = MethodChannel('org.localsend.localsend_app/beam');

  tearDown(() {
    debugDefaultTargetPlatformOverride = null;
    TestDefaultBinaryMessengerBinding.instance.defaultBinaryMessenger
        .setMockMethodCallHandler(channel, null);
  });

  group('BeamDestinationValidation', () {
    test('parses valid SAF tree and valid default targets', () {
      final defaultRes = BeamDestinationValidation.fromMap({
        'valid': true,
        'code': 'VALID_DEFAULT',
        'message': null,
        'destinationUri': null,
      });
      expect(defaultRes.valid, isTrue);
      expect(defaultRes.code, 'VALID_DEFAULT');
      expect(defaultRes.destinationUri, isNull);

      const safUri = 'content://com.android.externalstorage.documents/tree/primary%3ADownload%2FBEAM';
      final safRes = BeamDestinationValidation.fromMap({
        'valid': true,
        'code': 'VALID_SAF_TREE',
        'message': null,
        'destinationUri': safUri,
      });
      expect(safRes.valid, isTrue);
      expect(safRes.code, 'VALID_SAF_TREE');
      expect(safRes.destinationUri, safUri);
    });

    test('parses revoked permissions, unsupported paths, and missing storage permission', () {
      for (final code in [
        'PERMISSION_REVOKED',
        'UNREACHABLE_DESTINATION',
        'UNSUPPORTED_DESTINATION',
        'INVALID_URI',
        'MISSING_STORAGE_PERMISSION',
      ]) {
        final res = BeamDestinationValidation.fromMap({
          'valid': false,
          'code': code,
          'message': 'Recoverable error: $code',
          'destinationUri': '/storage/emulated/0/Download',
        });
        expect(res.valid, isFalse);
        expect(res.code, code);
        expect(res.message, contains(code));
      }
    });
  });

  group('BeamTvChannelBridge destination & permission flow', () {
    test('setDestination forwards URI and surfaces invalid/stale errors', () async {
      debugDefaultTargetPlatformOverride = TargetPlatform.android;
      final calls = <MethodCall>[];
      TestDefaultBinaryMessengerBinding.instance.defaultBinaryMessenger
          .setMockMethodCallHandler(channel, (call) async {
            calls.add(call);
            if (call.method == 'setTvDestination') {
              final uri = (call.arguments as Map)['destinationUri'] as String?;
              if (uri != null && !uri.startsWith('content://')) {
                return {
                  'valid': false,
                  'code': 'UNSUPPORTED_DESTINATION',
                  'message': 'Please select a folder using the system folder picker.',
                  'destinationUri': uri,
                };
              }
              return {
                'valid': true,
                'code': uri == null ? 'VALID_DEFAULT' : 'VALID_SAF_TREE',
                'destinationUri': uri,
              };
            }
            return null;
          });

      const bridge = BeamTvChannelBridge();

      final invalid = await bridge.setDestination('/sdcard/Download');
      expect(invalid.valid, isFalse);
      expect(invalid.code, 'UNSUPPORTED_DESTINATION');

      const safUri = 'content://com.android.externalstorage.documents/tree/primary%3ABeam';
      final valid = await bridge.setDestination(safUri);
      expect(valid.valid, isTrue);
      expect(valid.code, 'VALID_SAF_TREE');
      expect(valid.destinationUri, safUri);
      expect(calls.length, 2);
    });

    test('fetchStatus reads storageGranted and destination validation state', () async {
      debugDefaultTargetPlatformOverride = TargetPlatform.android;
      TestDefaultBinaryMessengerBinding.instance.defaultBinaryMessenger
          .setMockMethodCallHandler(channel, (call) async {
            if (call.method == 'getTvServiceStatus') {
              return {
                'running': true,
                'alias': 'Living Room TV',
                'port': 53317,
                'destinationUri': 'content://com.example.docs/tree/revoked',
                'destinationValid': false,
                'destinationCode': 'PERMISSION_REVOKED',
                'destinationError': 'Folder permission was revoked or expired.',
              };
            }
            if (call.method == 'getTvPermissions') {
              return {
                'notifications': true,
                'batteryOptimization': true,
                'overlay': false,
                'storage': false,
              };
            }
            return null;
          });

      const bridge = BeamTvChannelBridge();
      final status = await bridge.fetchStatus(fallbackServerRunning: false);

      expect(status.serviceRunning, isTrue);
      expect(status.storageGranted, isFalse);
      expect(status.destinationValid, isFalse);
      expect(status.destinationError, 'Folder permission was revoked or expired.');
    });
  });
}
