import 'dart:async';
import 'dart:convert';

import 'package:collection/collection.dart';
import 'package:flutter/foundation.dart';
import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:localsend_app/beam/beam_theme.dart';
import 'package:localsend_app/provider/favorites_provider.dart';
import 'package:localsend_app/provider/local_ip_provider.dart';
import 'package:localsend_app/provider/network/server/server_provider.dart';
import 'package:localsend_app/provider/security_provider.dart';
import 'package:localsend_app/provider/settings_provider.dart';
import 'package:localsend_app/util/native/pick_directory_path.dart';
import 'package:localsend_app/util/native/platform_check.dart';
import 'package:localsend_app/util/ui/snackbar.dart';
import 'package:permission_handler/permission_handler.dart';
import 'package:pretty_qr_code/pretty_qr_code.dart';
import 'package:refena_flutter/refena_flutter.dart';
import 'package:system_settings_2/system_settings_2.dart';

const _beamChannel = MethodChannel('org.localsend.localsend_app/beam');

/// Snapshot of an active TV pairing session returned by `enableTvPairing`.
class BeamTvPairingSession {
  final String code;
  final String? qrData;
  final int ttlSeconds;

  const BeamTvPairingSession({
    required this.code,
    this.qrData,
    this.ttlSeconds = 300,
  });

  String get formattedCode {
    final digits = code.replaceAll(RegExp(r'\s+'), '');
    if (digits.length == 6) {
      return '${digits.substring(0, 3)} ${digits.substring(3)}';
    }
    return code;
  }

  static BeamTvPairingSession? parse(dynamic raw) {
    if (raw == null) return null;

    if (raw is Map) {
      final code = raw['code']?.toString().trim() ?? '';
      if (code.isEmpty) return null;
      return BeamTvPairingSession(
        code: code,
        qrData: raw['qrData']?.toString(),
        ttlSeconds: int.tryParse(raw['ttlSeconds']?.toString() ?? '') ?? 300,
      );
    }

    final text = raw.toString().trim();
    if (text.isEmpty) return null;

    if (text.startsWith('{')) {
      try {
        final decoded = jsonDecode(text);
        if (decoded is Map) {
          return parse(decoded);
        }
      } catch (_) {}
    }

    return BeamTvPairingSession(code: text);
  }
}

/// Paired phone descriptor displayed on the TV setup page.
class BeamPairedPeerInfo {
  final String fingerprint;
  final String alias;
  final String? subtitle;

  const BeamPairedPeerInfo({
    required this.fingerprint,
    required this.alias,
    this.subtitle,
  });

  String get shortFingerprint {
    if (fingerprint.length <= 12) return fingerprint;
    return '${fingerprint.substring(0, 6)}···${fingerprint.substring(fingerprint.length - 4)}';
  }
}

/// Result of validating or updating the TV save destination.
class BeamDestinationValidation {
  final bool valid;
  final String code;
  final String? message;
  final String? destinationUri;

  const BeamDestinationValidation({
    required this.valid,
    required this.code,
    this.message,
    this.destinationUri,
  });

  factory BeamDestinationValidation.fromMap(Map<dynamic, dynamic>? map) {
    if (map == null) {
      return const BeamDestinationValidation(valid: true, code: 'VALID_DEFAULT');
    }
    return BeamDestinationValidation(
      valid: map['valid'] as bool? ?? false,
      code: (map['code'] ?? 'UNKNOWN').toString(),
      message: map['message']?.toString(),
      destinationUri: map['destinationUri']?.toString(),
    );
  }
}

/// Live TV receiver service and Android TV permission state.
class BeamTvStatusSnapshot {
  final bool serviceRunning;
  final String? alias;
  final int? port;
  final bool notificationsGranted;
  final bool batteryOptimizationExempt;
  final bool overlayGranted;
  final bool storageGranted;
  final String? destinationUri;
  final bool destinationValid;
  final String? destinationError;

  const BeamTvStatusSnapshot({
    required this.serviceRunning,
    this.alias,
    this.port,
    required this.notificationsGranted,
    required this.batteryOptimizationExempt,
    required this.overlayGranted,
    this.storageGranted = true,
    this.destinationUri,
    this.destinationValid = true,
    this.destinationError,
  });
}

/// Platform channel adapter for `BeamTvReceiverService` (wired in Phase 3 `MainActivity.kt`).
class BeamTvChannelBridge {
  const BeamTvChannelBridge();

  bool get _isAndroid => !kIsWeb && checkPlatform([TargetPlatform.android]);

  Future<BeamTvPairingSession?> enableTvPairing({int ttlSeconds = 300}) async {
    if (!_isAndroid) return null;
    try {
      final raw = await _beamChannel.invokeMethod<dynamic>('enableTvPairing', {
        'ttlSeconds': ttlSeconds,
      });
      return BeamTvPairingSession.parse(raw);
    } on MissingPluginException {
      return null;
    } catch (_) {
      return null;
    }
  }

  Future<void> disableTvPairing() async {
    if (!_isAndroid) return;
    try {
      await _beamChannel.invokeMethod<void>('disableTvPairing');
    } on MissingPluginException {
      // Not wired yet.
    } catch (_) {}
  }

  Future<BeamTvStatusSnapshot> fetchStatus({
    required bool fallbackServerRunning,
  }) async {
    bool serviceRunning = fallbackServerRunning;
    String? alias;
    int? port;
    bool? notifications;
    bool? battery;
    bool? overlay;
    bool? storage;
    String? destinationUri;
    bool destinationValid = true;
    String? destinationError;

    if (_isAndroid) {
      try {
        final statusMap = await _beamChannel
            .invokeMethod<Map<dynamic, dynamic>>('getTvServiceStatus');
        if (statusMap != null) {
          serviceRunning = statusMap['running'] as bool? ?? serviceRunning;
          alias = statusMap['alias'] as String?;
          port = (statusMap['port'] as num?)?.toInt();
          destinationUri = statusMap['destinationUri'] as String?;
          destinationValid = statusMap['destinationValid'] as bool? ?? true;
          destinationError = statusMap['destinationError'] as String?;
        }
      } on MissingPluginException {
        // Fallback to Flutter server state.
      } catch (_) {}

      try {
        final permsMap = await _beamChannel.invokeMethod<Map<dynamic, dynamic>>(
          'getTvPermissions',
        );
        if (permsMap != null) {
          notifications = permsMap['notifications'] as bool?;
          battery = permsMap['batteryOptimization'] as bool?;
          overlay = permsMap['overlay'] as bool?;
          storage = permsMap['storage'] as bool?;
        }
      } on MissingPluginException {
        // Fallback to permission_handler below.
      } catch (_) {}

      notifications ??= await Permission.notification.isGranted;
      battery ??= await Permission.ignoreBatteryOptimizations.isGranted;
      overlay ??= await Permission.systemAlertWindow.isGranted;
    }

    return BeamTvStatusSnapshot(
      serviceRunning: serviceRunning,
      alias: alias,
      port: port,
      notificationsGranted: notifications ?? true,
      batteryOptimizationExempt: battery ?? false,
      overlayGranted: overlay ?? false,
      storageGranted: storage ?? true,
      destinationUri: destinationUri,
      destinationValid: destinationValid,
      destinationError: destinationError,
    );
  }

  Future<bool> setReceiverRunning(bool running, {String? destinationUri}) async {
    if (!_isAndroid) return running;
    try {
      if (running) {
        return await _beamChannel.invokeMethod<bool>(
              'startTvReceiverService',
              destinationUri != null ? {'destinationUri': destinationUri} : null,
            ) ??
            true;
      } else {
        await _beamChannel.invokeMethod<void>('stopTvReceiverService');
        return false;
      }
    } on MissingPluginException {
      return running;
    } catch (_) {
      return !running;
    }
  }

  Future<List<BeamPairedPeerInfo>?> fetchPairedPeers() async {
    if (!_isAndroid) return null;
    try {
      final raw = await _beamChannel.invokeMethod<dynamic>('getPairedPeers');
      final List<dynamic> list;
      if (raw is String) {
        final decoded = jsonDecode(raw);
        if (decoded is! List) return const [];
        list = decoded;
      } else if (raw is List) {
        list = raw;
      } else {
        return const [];
      }

      return list
          .whereType<Map<dynamic, dynamic>>()
          .map((entry) {
            return BeamPairedPeerInfo(
              fingerprint: (entry['fingerprint'] ?? '').toString(),
              alias: (entry['alias'] ?? 'Paired Phone').toString(),
              subtitle: entry['pairedAt']?.toString(),
            );
          })
          .where((p) => p.fingerprint.isNotEmpty)
          .toList();
    } on MissingPluginException {
      return null;
    } catch (_) {
      return null;
    }
  }

  Future<bool> revokePairedPeer(String fingerprint) async {
    if (!_isAndroid) return false;
    try {
      return await _beamChannel.invokeMethod<bool>('revokePairedPeer', {
            'fingerprint': fingerprint,
          }) ??
          false;
    } on MissingPluginException {
      return false;
    } catch (_) {
      return false;
    }
  }

  Future<void> requestNotifications() async {
    if (!_isAndroid) return;
    try {
      await _beamChannel.invokeMethod<bool>('requestNotificationPermission');
      return;
    } on MissingPluginException {
      // Fallback via permission_handler.
    } catch (_) {}
    final status = await Permission.notification.request();
    if (status.isPermanentlyDenied) {
      await SystemSettings.appNotifications();
    }
  }

  Future<void> requestBatteryExemption() async {
    if (!_isAndroid) return;
    try {
      await _beamChannel.invokeMethod<bool>(
        'requestBatteryOptimizationExemption',
      );
      return;
    } on MissingPluginException {
      // Fallback via permission_handler.
    } catch (_) {}
    final status = await Permission.ignoreBatteryOptimizations.request();
    if (!status.isGranted) {
      await SystemSettings.app();
    }
  }

  Future<void> requestOverlayPermission() async {
    if (!_isAndroid) return;
    try {
      await _beamChannel.invokeMethod<bool>('requestOverlayPermission');
      return;
    } on MissingPluginException {
      // Fallback via permission_handler.
    } catch (_) {}
    final status = await Permission.systemAlertWindow.request();
    if (!status.isGranted) {
      await SystemSettings.app();
    }
  }

  Future<bool> requestStoragePermission() async {
    if (!_isAndroid) return true;
    try {
      return await _beamChannel.invokeMethod<bool>('requestStoragePermission') ?? false;
    } on MissingPluginException {
      final status = await Permission.storage.request();
      return status.isGranted;
    } catch (_) {
      return false;
    }
  }

  Future<BeamDestinationValidation> setDestination(String? destinationUri) async {
    if (!_isAndroid) {
      return const BeamDestinationValidation(valid: true, code: 'VALID_DEFAULT');
    }
    try {
      final raw = await _beamChannel.invokeMethod<Map<dynamic, dynamic>>(
        'setTvDestination',
        {'destinationUri': destinationUri},
      );
      return BeamDestinationValidation.fromMap(raw);
    } on MissingPluginException {
      return const BeamDestinationValidation(valid: true, code: 'VALID_DEFAULT');
    } catch (e) {
      return BeamDestinationValidation(
        valid: false,
        code: 'CHANNEL_ERROR',
        message: e.toString(),
        destinationUri: destinationUri,
      );
    }
  }

  Future<BeamDestinationValidation> validateDestination([String? destinationUri]) async {
    if (!_isAndroid) {
      return const BeamDestinationValidation(valid: true, code: 'VALID_DEFAULT');
    }
    try {
      final raw = await _beamChannel.invokeMethod<Map<dynamic, dynamic>>(
        'validateTvDestination',
        destinationUri != null ? {'destinationUri': destinationUri} : null,
      );
      return BeamDestinationValidation.fromMap(raw);
    } on MissingPluginException {
      return const BeamDestinationValidation(valid: true, code: 'VALID_DEFAULT');
    } catch (e) {
      return BeamDestinationValidation(
        valid: false,
        code: 'CHANNEL_ERROR',
        message: e.toString(),
        destinationUri: destinationUri,
      );
    }
  }
}

/// 10-ft D-pad-friendly Android TV Setup & Status page.
class BeamTvSetupPage extends StatefulWidget {
  final BeamTvChannelBridge bridge;

  const BeamTvSetupPage({super.key, this.bridge = const BeamTvChannelBridge()});

  @override
  State<BeamTvSetupPage> createState() => _BeamTvSetupPageState();
}

class _BeamTvSetupPageState extends State<BeamTvSetupPage>
    with Refena, WidgetsBindingObserver {
  BeamTvPairingSession? _pairingSession;
  int _remainingSeconds = 0;
  Timer? _ttlTimer;
  bool _loadingCode = false;
  bool _togglingService = false;

  BeamTvStatusSnapshot _status = const BeamTvStatusSnapshot(
    serviceRunning: false,
    notificationsGranted: true,
    batteryOptimizationExempt: false,
    overlayGranted: false,
  );
  List<BeamPairedPeerInfo>? _nativePeers;

  @override
  void initState() {
    super.initState();
    WidgetsBinding.instance.addObserver(this);
    WidgetsBinding.instance.addPostFrameCallback((_) {
      if (mounted) {
        unawaited(_refreshAll(activatePairing: true));
      }
    });
  }

  @override
  void dispose() {
    WidgetsBinding.instance.removeObserver(this);
    _ttlTimer?.cancel();
    unawaited(widget.bridge.disableTvPairing());
    super.dispose();
  }

  @override
  void didChangeAppLifecycleState(AppLifecycleState state) {
    if (state == AppLifecycleState.resumed) {
      unawaited(_refreshStatusAndPeers());
    }
  }

  Future<void> _refreshAll({bool activatePairing = false}) async {
    await _refreshStatusAndPeers();
    if (activatePairing) {
      await _enablePairing();
    }
  }

  Future<void> _refreshStatusAndPeers() async {
    final serverRunning = ref.read(serverProvider) != null;
    final status = await widget.bridge.fetchStatus(
      fallbackServerRunning: serverRunning,
    );
    final peers = await widget.bridge.fetchPairedPeers();
    if (!mounted) return;
    setState(() {
      _status = status;
      _nativePeers = peers;
    });
  }

  Future<void> _enablePairing() async {
    if (_loadingCode) return;
    setState(() => _loadingCode = true);
    try {
      final session = await widget.bridge.enableTvPairing(ttlSeconds: 300);
      if (!mounted) return;
      _ttlTimer?.cancel();
      if (session != null) {
        setState(() {
          _pairingSession = session;
          _remainingSeconds = session.ttlSeconds;
        });
        _ttlTimer = Timer.periodic(const Duration(seconds: 1), (timer) {
          if (!mounted) {
            timer.cancel();
            return;
          }
          if (_remainingSeconds <= 1) {
            timer.cancel();
            setState(() {
              _remainingSeconds = 0;
              _pairingSession = null;
            });
          } else {
            setState(() => _remainingSeconds--);
          }
        });
      } else {
        setState(() {
          _pairingSession = null;
          _remainingSeconds = 0;
        });
      }
    } finally {
      if (mounted) {
        setState(() => _loadingCode = false);
      }
    }
  }

  Future<void> _toggleService() async {
    if (_togglingService) return;
    setState(() => _togglingService = true);
    try {
      final next = !_status.serviceRunning;
      final dest = ref.read(settingsProvider).destination;
      await widget.bridge.setReceiverRunning(next, destinationUri: dest);
      await _refreshStatusAndPeers();
    } finally {
      if (mounted) {
        setState(() => _togglingService = false);
      }
    }
  }

  Future<void> _reselectDestinationFolder() async {
    try {
      final directory = await pickDirectoryPath();
      if (directory == null) return;
      final validation = await widget.bridge.setDestination(directory);
      if (validation.valid) {
        await ref.notifier(settingsProvider).setDestination(directory);
      } else if (mounted) {
        context.showSnackBar(
          validation.message ?? 'Selected folder is not writable.',
        );
      }
      await _refreshStatusAndPeers();
    } catch (e) {
      if (mounted) {
        context.showSnackBar('Could not select folder: $e');
      }
    }
  }

  Future<void> _resetDestinationFolder() async {
    await ref.notifier(settingsProvider).setDestination(null);
    final validation = await widget.bridge.setDestination(null);
    if (!validation.valid && mounted) {
      context.showSnackBar(
        validation.message ?? 'Default folder requires storage permission.',
      );
    }
    await _refreshStatusAndPeers();
  }

  Future<void> _confirmRevokePeer(BeamPairedPeerInfo peer) async {
    final confirmed = await showDialog<bool>(
      context: context,
      builder: (dialogContext) {
        return AlertDialog(
          title: const Text('Revoke paired phone?'),
          content: Text(
            '"${peer.alias}" will no longer be able to beam files without re-pairing.',
          ),
          actions: [
            TextButton(
              autofocus: true,
              onPressed: () => Navigator.of(dialogContext).pop(false),
              child: const Text('Cancel'),
            ),
            FilledButton(
              style: FilledButton.styleFrom(
                backgroundColor: BeamColors.statusError,
                foregroundColor: Colors.white,
              ),
              onPressed: () => Navigator.of(dialogContext).pop(true),
              child: const Text('Revoke'),
            ),
          ],
        );
      },
    );

    if (confirmed != true || !mounted) return;

    final revokedNative = await widget.bridge.revokePairedPeer(
      peer.fingerprint,
    );
    await ref
        .redux(favoritesProvider)
        .dispatchAsync(
          RemoveFavoriteAction(deviceFingerprint: peer.fingerprint),
        );
    await _refreshStatusAndPeers();
    if (mounted) {
      context.showSnackBar(
        revokedNative ? 'Revoked ${peer.alias}' : 'Removed ${peer.alias}',
      );
    }
  }

  String _buildQrPayload({
    required String alias,
    required String? ip,
    required int port,
    required bool https,
    required String fingerprint,
  }) {
    if (_pairingSession?.qrData != null &&
        _pairingSession!.qrData!.isNotEmpty) {
      return _pairingSession!.qrData!;
    }
    return Uri(
      scheme: 'beam',
      host: 'pair',
      queryParameters: {
        if (ip != null && ip.isNotEmpty) 'ip': ip,
        'port': port.toString(),
        'https': https.toString(),
        'fp': fingerprint,
        'alias': alias,
        if (_pairingSession != null) 'code': _pairingSession!.code,
      },
    ).toString();
  }

  String _formatTimer(int seconds) {
    final m = seconds ~/ 60;
    final s = seconds % 60;
    return '$m:${s.toString().padLeft(2, '0')}';
  }

  @override
  Widget build(BuildContext context) {
    final settings = ref.watch(settingsProvider);
    final serverState = ref.watch(serverProvider);
    final localIps = ref.watch(localIpProvider.select((s) => s.localIps));
    final fingerprint = ref.watch(
      securityProvider.select((s) => s.certificateHash),
    );
    final favorites = ref.watch(favoritesProvider);

    final alias = _status.alias ?? serverState?.alias ?? settings.alias;
    final port = _status.port ?? serverState?.port ?? settings.port;
    final https = serverState?.https ?? settings.https;
    final primaryIp = localIps.firstOrNull;
    final isRunning = _status.serviceRunning || serverState != null;

    final peers =
        _nativePeers ??
        favorites
            .map(
              (f) => BeamPairedPeerInfo(
                fingerprint: f.fingerprint,
                alias: f.alias,
                subtitle: f.ip,
              ),
            )
            .toList();

    final qrData = _buildQrPayload(
      alias: alias,
      ip: primaryIp,
      port: port,
      https: https,
      fingerprint: fingerprint,
    );

    return Scaffold(
      body: SafeArea(
        child: LayoutBuilder(
          builder: (context, constraints) {
            final isWide = constraints.maxWidth >= 820;
            final outerPadding = EdgeInsets.symmetric(
              horizontal: isWide ? 40 : 20,
              vertical: isWide ? 28 : 20,
            );

            return SingleChildScrollView(
              padding: outerPadding,
              child: Center(
                child: ConstrainedBox(
                  constraints: const BoxConstraints(maxWidth: 1120),
                  child: Column(
                    crossAxisAlignment: CrossAxisAlignment.stretch,
                    children: [
                      _buildHeader(
                        context,
                        alias: alias,
                        ip: primaryIp,
                        port: port,
                        isRunning: isRunning,
                      ),
                      const SizedBox(height: 24),
                      if (isWide)
                        Row(
                          crossAxisAlignment: CrossAxisAlignment.start,
                          children: [
                            Expanded(
                              flex: 5,
                              child: _buildPairingCard(
                                context,
                                qrData: qrData,
                                ip: primaryIp,
                                port: port,
                              ),
                            ),
                            const SizedBox(width: 24),
                            Expanded(
                              flex: 6,
                              child: Column(
                                crossAxisAlignment: CrossAxisAlignment.stretch,
                                children: [
                                  _buildPermissionsSection(context),
                                  const SizedBox(height: 20),
                                  _buildPairedPhonesSection(context, peers),
                                ],
                              ),
                            ),
                          ],
                        )
                      else ...[
                        _buildPairingCard(
                          context,
                          qrData: qrData,
                          ip: primaryIp,
                          port: port,
                        ),
                        const SizedBox(height: 20),
                        _buildPermissionsSection(context),
                        const SizedBox(height: 20),
                        _buildPairedPhonesSection(context, peers),
                      ],
                    ],
                  ),
                ),
              ),
            );
          },
        ),
      ),
    );
  }

  Widget _buildHeader(
    BuildContext context, {
    required String alias,
    required String? ip,
    required int port,
    required bool isRunning,
  }) {
    final statusColor = isRunning
        ? BeamColors.statusOnline
        : BeamColors.statusStandby;
    final addressText = ip != null
        ? '$ip:$port'
        : 'Waiting for network · :$port';

    return Container(
      decoration: BeamTheme.cardDecoration(context),
      padding: const EdgeInsets.symmetric(horizontal: 20, vertical: 16),
      child: Row(
        children: [
          if (Navigator.of(context).canPop()) ...[
            _TvFocusableButton(
              onPressed: () => Navigator.of(context).pop(),
              icon: Icons.arrow_back_rounded,
              label: 'Back',
              outlined: true,
            ),
            const SizedBox(width: 16),
          ],
          Container(
            width: 44,
            height: 44,
            decoration: BoxDecoration(
              color: Theme.of(context).colorScheme.primaryContainer,
              borderRadius: BorderRadius.circular(12),
            ),
            child: Icon(
              Icons.tv_rounded,
              size: 24,
              color: Theme.of(context).colorScheme.onPrimaryContainer,
            ),
          ),
          const SizedBox(width: 14),
          Expanded(
            child: Column(
              crossAxisAlignment: CrossAxisAlignment.start,
              children: [
                Text(
                  'BEAM TV Setup · $alias',
                  maxLines: 1,
                  overflow: TextOverflow.ellipsis,
                  style: Theme.of(
                    context,
                  ).textTheme.titleLarge?.copyWith(fontWeight: FontWeight.w700),
                ),
                const SizedBox(height: 4),
                Row(
                  children: [
                    Container(
                      width: 9,
                      height: 9,
                      decoration: BoxDecoration(
                        color: statusColor,
                        shape: BoxShape.circle,
                      ),
                    ),
                    const SizedBox(width: 8),
                    Expanded(
                      child: Text(
                        '${isRunning ? 'Receiver Active' : 'Receiver Paused'} · $addressText',
                        maxLines: 1,
                        overflow: TextOverflow.ellipsis,
                        style: Theme.of(context).textTheme.bodyMedium?.copyWith(
                          color: Theme.of(context).colorScheme.onSurfaceVariant,
                          fontFeatures: BeamTheme.tabularFigures,
                        ),
                      ),
                    ),
                  ],
                ),
              ],
            ),
          ),
          const SizedBox(width: 12),
          _TvFocusableButton(
            onPressed: _togglingService ? null : _toggleService,
            icon: isRunning
                ? Icons.pause_circle_outline_rounded
                : Icons.play_circle_outline_rounded,
            label: isRunning ? 'Pause' : 'Start Receiver',
            outlined: isRunning,
          ),
        ],
      ),
    );
  }

  Widget _buildPairingCard(
    BuildContext context, {
    required String qrData,
    required String? ip,
    required int port,
  }) {
    final codeText = _pairingSession?.formattedCode ?? '--- ---';
    final ttlLabel = _pairingSession != null && _remainingSeconds > 0
        ? 'Expires in ${_formatTimer(_remainingSeconds)}'
        : 'Pairing window inactive';

    return Container(
      decoration: BeamTheme.cardDecoration(context),
      padding: const EdgeInsets.all(24),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.center,
        children: [
          Align(
            alignment: Alignment.centerLeft,
            child: Text(
              'Pair a Phone',
              style: Theme.of(
                context,
              ).textTheme.titleLarge?.copyWith(fontWeight: FontWeight.w600),
            ),
          ),
          const SizedBox(height: 6),
          Align(
            alignment: Alignment.centerLeft,
            child: Text(
              'Open BEAM on your phone, tap Pair TV, and scan the QR or enter this code.',
              style: Theme.of(context).textTheme.bodyMedium?.copyWith(
                color: Theme.of(context).colorScheme.onSurfaceVariant,
              ),
            ),
          ),
          const SizedBox(height: 20),
          Container(
            padding: const EdgeInsets.all(14),
            decoration: BoxDecoration(
              color: Colors.white,
              borderRadius: BorderRadius.circular(14),
            ),
            child: SizedBox(
              width: 184,
              height: 184,
              child: PrettyQrView.data(
                data: qrData,
                errorCorrectLevel: QrErrorCorrectLevel.M,
                decoration: const PrettyQrDecoration(
                  shape: PrettyQrSmoothSymbol(
                    roundFactor: 0,
                    color: Color(0xFF0F172A),
                  ),
                ),
              ),
            ),
          ),
          const SizedBox(height: 20),
          Text(
            codeText,
            style: Theme.of(context).textTheme.displaySmall?.copyWith(
              fontWeight: FontWeight.w700,
              letterSpacing: 6,
              color: BeamColors.tealBright,
              fontFeatures: BeamTheme.tabularFigures,
            ),
          ),
          const SizedBox(height: 6),
          Text(
            ip != null ? '$ttlLabel · $ip:$port' : ttlLabel,
            style: Theme.of(context).textTheme.bodyMedium?.copyWith(
              color: Theme.of(context).colorScheme.onSurfaceVariant,
              fontFeatures: BeamTheme.tabularFigures,
            ),
          ),
          const SizedBox(height: 18),
          _TvFocusableButton(
            autofocus: true,
            onPressed: _loadingCode ? null : _enablePairing,
            icon: Icons.refresh_rounded,
            label: _loadingCode ? 'Generating...' : 'New Pairing Code',
          ),
        ],
      ),
    );
  }

  Widget _buildPermissionsSection(BuildContext context) {
    return Container(
      decoration: BeamTheme.cardDecoration(context),
      padding: const EdgeInsets.all(20),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          Text(
            'TV Background Permissions',
            style: Theme.of(
              context,
            ).textTheme.titleMedium?.copyWith(fontWeight: FontWeight.w600),
          ),
          const SizedBox(height: 12),
          _TvPermissionRow(
            icon: Icons.notifications_active_outlined,
            title: 'Notifications',
            subtitle: 'Keeps background receiver service active on Android TV.',
            granted: _status.notificationsGranted,
            grantedLabel: 'Granted',
            pendingLabel: 'Allow',
            onTap: () async {
              await widget.bridge.requestNotifications();
              await _refreshStatusAndPeers();
            },
          ),
          const SizedBox(height: 10),
          _TvPermissionRow(
            icon: Icons.battery_saver_outlined,
            title: 'Battery Optimization Exemption',
            subtitle: 'Prevents the OS from sleeping BEAM while idle.',
            granted: _status.batteryOptimizationExempt,
            grantedLabel: 'Unrestricted',
            pendingLabel: 'Allow',
            onTap: () async {
              await widget.bridge.requestBatteryExemption();
              await _refreshStatusAndPeers();
            },
          ),
          const SizedBox(height: 10),
          _TvPermissionRow(
            icon: Icons.folder_outlined,
            title: 'Storage Access',
            subtitle: _status.destinationValid
                ? (_status.destinationUri ?? 'Saving to Download/BEAM (default)')
                : (_status.destinationError ?? 'Destination folder is not accessible.'),
            granted: _status.storageGranted && _status.destinationValid,
            grantedLabel: _status.destinationUri != null ? 'Folder Ready' : 'Granted',
            pendingLabel: _status.storageGranted ? 'Fix Folder' : 'Allow',
            onTap: () async {
              if (!_status.storageGranted) {
                await widget.bridge.requestStoragePermission();
              } else {
                await _reselectDestinationFolder();
              }
              await _refreshStatusAndPeers();
            },
          ),
          const SizedBox(height: 10),
          Row(
            children: [
              Expanded(
                child: _TvFocusableButton(
                  onPressed: _reselectDestinationFolder,
                  icon: Icons.drive_folder_upload_outlined,
                  label: _status.destinationUri != null ? 'Change Folder' : 'Choose Folder',
                ),
              ),
              if (_status.destinationUri != null) ...[
                const SizedBox(width: 10),
                _TvFocusableButton(
                  onPressed: _resetDestinationFolder,
                  icon: Icons.restore_rounded,
                  label: 'Use Default',
                ),
              ],
            ],
          ),
          const SizedBox(height: 10),
          _TvPermissionRow(
            icon: Icons.picture_in_picture_alt_outlined,
            title: 'Floating Bubble Overlay (Optional)',
            subtitle:
                'Shows a subtle top-right pill during playback without stealing focus.',
            granted: _status.overlayGranted,
            grantedLabel: 'Enabled',
            pendingLabel: 'Optional',
            optional: true,
            onTap: () async {
              await widget.bridge.requestOverlayPermission();
              await _refreshStatusAndPeers();
            },
          ),
        ],
      ),
    );
  }

  Widget _buildPairedPhonesSection(
    BuildContext context,
    List<BeamPairedPeerInfo> peers,
  ) {
    return Container(
      decoration: BeamTheme.cardDecoration(context),
      padding: const EdgeInsets.all(20),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          Row(
            children: [
              Expanded(
                child: Text(
                  'Paired Phones (${peers.length})',
                  style: Theme.of(context).textTheme.titleMedium?.copyWith(
                    fontWeight: FontWeight.w600,
                    fontFeatures: BeamTheme.tabularFigures,
                  ),
                ),
              ),
            ],
          ),
          const SizedBox(height: 12),
          if (peers.isEmpty)
            Text(
              'No phones paired yet. Scan the QR code or enter the 6-digit code in BEAM on your phone.',
              style: Theme.of(context).textTheme.bodyMedium?.copyWith(
                color: Theme.of(context).colorScheme.onSurfaceVariant,
              ),
            )
          else
            Column(
              children: [
                for (var i = 0; i < peers.length; i++) ...[
                  if (i > 0) const SizedBox(height: 10),
                  _TvPairedPeerTile(
                    peer: peers[i],
                    onRevoke: () async => _confirmRevokePeer(peers[i]),
                  ),
                ],
              ],
            ),
        ],
      ),
    );
  }
}

class _TvFocusableButton extends StatefulWidget {
  final FutureOr<void> Function()? onPressed;
  final IconData icon;
  final String label;
  final bool outlined;
  final bool autofocus;

  const _TvFocusableButton({
    required this.onPressed,
    required this.icon,
    required this.label,
    this.outlined = false,
    this.autofocus = false,
  });

  @override
  State<_TvFocusableButton> createState() => _TvFocusableButtonState();
}

class _TvFocusableButtonState extends State<_TvFocusableButton> {
  bool _focused = false;

  @override
  Widget build(BuildContext context) {
    final child = widget.outlined
        ? OutlinedButton.icon(
            autofocus: widget.autofocus,
            onFocusChange: (focused) => setState(() => _focused = focused),
            onPressed: widget.onPressed == null
                ? null
                : () => unawaited(Future.value(widget.onPressed!())),
            style: OutlinedButton.styleFrom(
              side: BorderSide(
                color: _focused
                    ? BeamColors.tealBright
                    : Theme.of(context).colorScheme.outlineVariant,
                width: _focused ? 2.5 : 1,
              ),
            ),
            icon: Icon(widget.icon, size: 18),
            label: Text(widget.label),
          )
        : FilledButton.icon(
            autofocus: widget.autofocus,
            onFocusChange: (focused) => setState(() => _focused = focused),
            onPressed: widget.onPressed == null
                ? null
                : () => unawaited(Future.value(widget.onPressed!())),
            style: FilledButton.styleFrom(
              side: _focused
                  ? const BorderSide(color: BeamColors.tealBright, width: 2.5)
                  : BorderSide.none,
            ),
            icon: Icon(widget.icon, size: 18),
            label: Text(widget.label),
          );

    return AnimatedScale(
      scale: _focused ? 1.03 : 1.0,
      duration: const Duration(milliseconds: 120),
      child: child,
    );
  }
}

class _TvPermissionRow extends StatefulWidget {
  final IconData icon;
  final String title;
  final String subtitle;
  final bool granted;
  final String grantedLabel;
  final String pendingLabel;
  final bool optional;
  final Future<void> Function() onTap;

  const _TvPermissionRow({
    required this.icon,
    required this.title,
    required this.subtitle,
    required this.granted,
    required this.grantedLabel,
    required this.pendingLabel,
    this.optional = false,
    required this.onTap,
  });

  @override
  State<_TvPermissionRow> createState() => _TvPermissionRowState();
}

class _TvPermissionRowState extends State<_TvPermissionRow> {
  bool _focused = false;

  @override
  Widget build(BuildContext context) {
    final badgeColor = widget.granted
        ? BeamColors.statusOnline
        : (widget.optional
              ? Theme.of(context).colorScheme.onSurfaceVariant
              : BeamColors.statusStandby);

    return InkWell(
      borderRadius: BorderRadius.circular(12),
      onFocusChange: (focused) => setState(() => _focused = focused),
      onTap: () => unawaited(widget.onTap()),
      child: AnimatedContainer(
        duration: const Duration(milliseconds: 120),
        padding: const EdgeInsets.symmetric(horizontal: 14, vertical: 12),
        decoration: BoxDecoration(
          borderRadius: BorderRadius.circular(12),
          color: _focused
              ? BeamColors.tealBright.withValues(alpha: 0.10)
              : Theme.of(
                  context,
                ).colorScheme.surfaceContainerHighest.withValues(alpha: 0.4),
          border: Border.all(
            color: _focused
                ? BeamColors.tealBright
                : Theme.of(context).colorScheme.outlineVariant,
            width: _focused ? 2.5 : 1,
          ),
        ),
        child: Row(
          children: [
            Icon(
              widget.icon,
              size: 24,
              color: widget.granted
                  ? BeamColors.tealBright
                  : Theme.of(context).colorScheme.onSurface,
            ),
            const SizedBox(width: 14),
            Expanded(
              child: Column(
                crossAxisAlignment: CrossAxisAlignment.start,
                children: [
                  Text(
                    widget.title,
                    style: Theme.of(context).textTheme.titleSmall?.copyWith(
                      fontWeight: FontWeight.w600,
                    ),
                  ),
                  const SizedBox(height: 2),
                  Text(
                    widget.subtitle,
                    style: Theme.of(context).textTheme.bodySmall?.copyWith(
                      color: Theme.of(context).colorScheme.onSurfaceVariant,
                    ),
                  ),
                ],
              ),
            ),
            const SizedBox(width: 12),
            Container(
              padding: const EdgeInsets.symmetric(horizontal: 10, vertical: 5),
              decoration: BoxDecoration(
                color: badgeColor.withValues(alpha: 0.16),
                borderRadius: BorderRadius.circular(BeamTheme.pillRadius),
                border: Border.all(color: badgeColor.withValues(alpha: 0.45)),
              ),
              child: Text(
                widget.granted ? widget.grantedLabel : widget.pendingLabel,
                style: Theme.of(context).textTheme.labelMedium?.copyWith(
                  color: badgeColor,
                  fontWeight: FontWeight.w600,
                ),
              ),
            ),
          ],
        ),
      ),
    );
  }
}

class _TvPairedPeerTile extends StatelessWidget {
  final BeamPairedPeerInfo peer;
  final Future<void> Function() onRevoke;

  const _TvPairedPeerTile({required this.peer, required this.onRevoke});

  @override
  Widget build(BuildContext context) {
    final subtitle = peer.subtitle != null && peer.subtitle!.isNotEmpty
        ? '${peer.shortFingerprint} · ${peer.subtitle}'
        : peer.shortFingerprint;

    return Container(
      padding: const EdgeInsets.symmetric(horizontal: 14, vertical: 10),
      decoration: BoxDecoration(
        borderRadius: BorderRadius.circular(12),
        color: Theme.of(
          context,
        ).colorScheme.surfaceContainerHighest.withValues(alpha: 0.4),
        border: Border.all(color: Theme.of(context).colorScheme.outlineVariant),
      ),
      child: Row(
        children: [
          const Icon(Icons.smartphone_rounded, size: 22),
          const SizedBox(width: 12),
          Expanded(
            child: Column(
              crossAxisAlignment: CrossAxisAlignment.start,
              children: [
                Text(
                  peer.alias,
                  style: Theme.of(
                    context,
                  ).textTheme.titleSmall?.copyWith(fontWeight: FontWeight.w600),
                ),
                Text(
                  subtitle,
                  style: Theme.of(context).textTheme.bodySmall?.copyWith(
                    color: Theme.of(context).colorScheme.onSurfaceVariant,
                    fontFeatures: BeamTheme.tabularFigures,
                  ),
                ),
              ],
            ),
          ),
          const SizedBox(width: 12),
          _TvFocusableButton(
            onPressed: onRevoke,
            icon: Icons.link_off_rounded,
            label: 'Revoke',
            outlined: true,
          ),
        ],
      ),
    );
  }
}
