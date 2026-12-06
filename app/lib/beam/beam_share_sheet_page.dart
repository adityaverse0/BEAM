import 'dart:async';
import 'dart:convert';
import 'dart:ui';

import 'package:collection/collection.dart';
import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:localsend_app/beam/beam_pairing_widgets.dart';
import 'package:localsend_app/beam/beam_share_bridge.dart';
import 'package:localsend_app/beam/beam_theme.dart';
import 'package:localsend_app/model/cross_file.dart';
import 'package:localsend_app/model/persistence/favorite_device.dart';
import 'package:localsend_app/model/state/send/send_session_state.dart';
import 'package:localsend_app/provider/device_info_provider.dart';
import 'package:localsend_app/provider/favorites_provider.dart';
import 'package:localsend_app/provider/file_transfer_provider.dart';
import 'package:localsend_app/provider/http_provider.dart';
import 'package:localsend_app/provider/network/nearby_devices_provider.dart';
import 'package:localsend_app/provider/network/scan_facade.dart';
import 'package:localsend_app/provider/network/send_provider.dart';
import 'package:localsend_isolates/model/device.dart';
import 'package:localsend_isolates/model/file_type.dart';
import 'package:localsend_isolates/model/session_status.dart';
import 'package:localsend_isolates/rust/api/model.dart';
import 'package:localsend_isolates/util/file_size_helper.dart';
import 'package:localsend_isolates/util/file_speed_helper.dart';
import 'package:localsend_isolates/util/rust.dart';
import 'package:refena_flutter/refena_flutter.dart';
import 'package:uuid/uuid.dart';

const _uuid = Uuid();

enum _SharePhase {
  emptyPayload,
  noTarget,
  probing,
  sending,
  completed,
  failed,
  cancelled,
}

/// Focused Phone Share Sheet launched from Android `ACTION_SEND` / `ACTION_SEND_MULTIPLE`.
///
/// Bypasses the 3-tab LocalSend shell, probes the paired TV automatically, streams
/// live transfer progress, and optionally auto-closes once finished.
class BeamShareSheetPage extends StatefulWidget {
  final BeamSharePayload? payload;
  final List<CrossFile>? initialFiles;
  final FavoriteDevice? initialTarget;
  final bool autoStart;
  final VoidCallback? onFinished;

  const BeamShareSheetPage({
    super.key,
    this.payload,
    this.initialFiles,
    this.initialTarget,
    this.autoStart = true,
    this.onFinished,
  });

  @override
  State<BeamShareSheetPage> createState() => _BeamShareSheetPageState();
}

class _BeamShareSheetPageState extends State<BeamShareSheetPage> with Refena {
  late final List<CrossFile> _files;
  FavoriteDevice? _targetTv;
  _SharePhase _phase = _SharePhase.probing;
  String? _activeSessionId;
  bool _hadActiveSession = false;
  bool _userCancelled = false;
  bool _autoFinish = true;
  String? _errorMessage;
  int _finishCountdown = 0;
  Timer? _countdownTimer;

  @override
  void initState() {
    super.initState();
    _files = _buildFiles();
    WidgetsBinding.instance.addPostFrameCallback((_) {
      if (!mounted) return;
      _bootstrap();
    });
  }

  @override
  void dispose() {
    _countdownTimer?.cancel();
    super.dispose();
  }

  List<CrossFile> _buildFiles() {
    final result = <CrossFile>[
      ...?widget.initialFiles,
      if (widget.payload != null) ...widget.payload!.toCrossFiles(),
    ];

    final text = widget.payload?.text?.trim();
    if (text != null && text.isNotEmpty) {
      final bytes = utf8.encode(text);
      result.add(
        CrossFile(
          name: 'shared_${_uuid.v4().substring(0, 8)}.txt',
          fileType: FileType.text,
          size: bytes.length,
          thumbnail: null,
          asset: null,
          path: null,
          bytes: bytes,
          lastModified: null,
          lastAccessed: null,
        ),
      );
    }
    return result;
  }

  void _bootstrap() {
    if (_files.isEmpty) {
      setState(() => _phase = _SharePhase.emptyPayload);
      return;
    }

    final favorites = ref.read(favoritesProvider);
    final matched = widget.initialTarget ?? widget.payload?.matchTargetDevice(favorites) ?? favorites.firstOrNull;
    if (matched == null) {
      setState(() => _phase = _SharePhase.noTarget);
      return;
    }

    _targetTv = matched;
    if (widget.autoStart) {
      unawaited(_probeAndSend(matched));
    } else {
      setState(() => _phase = _SharePhase.probing);
    }
  }

  Future<Device?> _resolveTvDevice(FavoriteDevice tv) async {
    final cached = ref.read(nearbyDevicesProvider).allDevices[tv.fingerprint];
    if (cached != null && cached.ip != null) {
      return cached;
    }

    final payload = ref.read(deviceFullInfoProvider).toRegisterDto();
    try {
      final response = await ref
          .read(httpProvider)
          .pinnedTo(tv.fingerprint)
          .register(
            protocol: ProtocolType.https,
            ip: tv.ip,
            port: tv.port,
            payload: payload,
          );
      return response.body.toDevice(tv.ip, tv.port, true);
    } catch (_) {
      await ref.global.dispatchAsync(StartSmartScan());
      return ref.read(nearbyDevicesProvider).allDevices[tv.fingerprint];
    }
  }

  Future<void> _probeAndSend(FavoriteDevice tv) async {
    _countdownTimer?.cancel();
    setState(() {
      _targetTv = tv;
      _phase = _SharePhase.probing;
      _errorMessage = null;
      _activeSessionId = null;
      _hadActiveSession = false;
      _userCancelled = false;
      _finishCountdown = 0;
    });

    final device = await _resolveTvDevice(tv);
    if (!mounted || _userCancelled) return;

    if (device == null) {
      setState(() {
        _phase = _SharePhase.failed;
        _errorMessage = 'Could not reach ${tv.alias} (${tv.ip}). Ensure both devices are on the same Wi-Fi.';
      });
      return;
    }

    final previousSessionIds = ref.read(sendProvider).keys.toSet();
    unawaited(
      ref
          .notifier(sendProvider)
          .startSession(
            target: device,
            files: _files,
            background: true,
          ),
    );

    final newSessionId = ref.read(sendProvider).keys.firstWhereOrNull((id) => !previousSessionIds.contains(id));
    if (newSessionId == null) {
      setState(() {
        _phase = _SharePhase.failed;
        _errorMessage = 'Could not start transfer session.';
      });
      return;
    }

    setState(() {
      _activeSessionId = newSessionId;
      _hadActiveSession = true;
      _phase = _SharePhase.sending;
    });
  }

  void _cancelTransfer() {
    _userCancelled = true;
    _countdownTimer?.cancel();
    final sessionId = _activeSessionId;
    if (sessionId != null) {
      ref.notifier(sendProvider).cancelSession(sessionId);
    }
    setState(() {
      _phase = _SharePhase.cancelled;
      _finishCountdown = 0;
    });
  }

  void _onTransferCompleted() {
    if (_phase == _SharePhase.completed) return;
    _countdownTimer?.cancel();

    setState(() {
      _phase = _SharePhase.completed;
      _finishCountdown = _autoFinish ? 2 : 0;
    });

    if (_autoFinish) {
      _startAutoFinishTimer();
    }
  }

  void _startAutoFinishTimer() {
    _countdownTimer?.cancel();
    _countdownTimer = Timer.periodic(const Duration(seconds: 1), (timer) {
      if (!mounted) {
        timer.cancel();
        return;
      }
      if (_finishCountdown <= 1) {
        timer.cancel();
        _closeSheet();
      } else {
        setState(() => _finishCountdown--);
      }
    });
  }

  void _closeSheet() {
    _countdownTimer?.cancel();
    if (widget.onFinished != null) {
      widget.onFinished!();
      return;
    }
    if (Navigator.of(context).canPop()) {
      Navigator.of(context).pop();
    } else {
      unawaited(SystemNavigator.pop());
    }
  }

  void _minimizeSheet() {
    _countdownTimer?.cancel();
    if (Navigator.of(context).canPop()) {
      Navigator.of(context).pop();
    } else if (widget.onFinished != null) {
      widget.onFinished!();
    } else {
      unawaited(SystemNavigator.pop());
    }
  }

  String _formatSpeed(int bytesPerSec) {
    if (bytesPerSec >= 100 * 1024) {
      final mbPerSec = bytesPerSec / (1024 * 1024);
      return '${mbPerSec.toStringAsFixed(1)} MB/s';
    }
    return '${bytesPerSec.asReadableFileSize}/s';
  }

  String _statusFailureText(SendSessionState session) {
    return switch (session.status) {
      SessionStatus.declined => '${_targetTv?.alias ?? 'TV'} declined the transfer.',
      SessionStatus.recipientBusy => '${_targetTv?.alias ?? 'TV'} is busy with another transfer.',
      SessionStatus.tooManyAttempts => 'Too many PIN attempts.',
      SessionStatus.canceledByReceiver => 'Transfer cancelled on TV.',
      _ => session.errorMessage ?? 'Transfer failed.',
    };
  }

  @override
  Widget build(BuildContext context) {
    final favorites = ref.watch(favoritesProvider);
    final session = _activeSessionId == null ? null : ref.watch(sendProvider.select((map) => map[_activeSessionId]));
    final transferNotifier = ref.watch(fileTransferProvider);

    if (_phase == _SharePhase.sending && _hadActiveSession) {
      if (session == null) {
        WidgetsBinding.instance.addPostFrameCallback((_) {
          if (mounted && !_userCancelled) {
            _onTransferCompleted();
          }
        });
      } else if (session.status == SessionStatus.finished) {
        WidgetsBinding.instance.addPostFrameCallback((_) {
          if (mounted) _onTransferCompleted();
        });
      } else if (session.status == SessionStatus.canceledBySender) {
        WidgetsBinding.instance.addPostFrameCallback((_) {
          if (mounted) setState(() => _phase = _SharePhase.cancelled);
        });
      } else if (const {
        SessionStatus.finishedWithErrors,
        SessionStatus.declined,
        SessionStatus.recipientBusy,
        SessionStatus.tooManyAttempts,
        SessionStatus.canceledByReceiver,
      }.contains(session.status)) {
        final msg = _statusFailureText(session);
        WidgetsBinding.instance.addPostFrameCallback((_) {
          if (mounted) {
            setState(() {
              _phase = _SharePhase.failed;
              _errorMessage = msg;
            });
          }
        });
      }
    }

    final totalBytes = _files.fold<int>(0, (sum, file) => sum + file.size);
    double progress = _phase == _SharePhase.completed ? 1.0 : 0.0;
    int transferredBytes = _phase == _SharePhase.completed ? totalBytes : 0;
    int? speedBytesPerSec;

    if (session != null && _activeSessionId != null) {
      final sessionBytes = session.files.values.fold<int>(0, (sum, f) => sum + f.file.size);
      final doneBytes = session.files.values.fold<double>(
        0,
        (sum, f) => sum + transferNotifier.getProgress(sessionId: _activeSessionId!, fileId: f.file.id) * f.file.size,
      );
      transferredBytes = doneBytes.round();
      progress = sessionBytes > 0 ? (doneBytes / sessionBytes).clamp(0.0, 1.0) : 0.0;
      speedBytesPerSec = measureSpeed(
        startTime: session.startTime,
        endTime: session.endTime,
        bytes: transferredBytes,
      );
    }

    final isActiveTransfer = _phase == _SharePhase.sending || _phase == _SharePhase.probing;
    final glassTheme = BeamTheme.applyBeamTokens(
      ThemeData(
        brightness: Brightness.dark,
        useMaterial3: true,
        colorScheme: BeamTheme.darkColorScheme(),
      ),
    );

    return Scaffold(
      backgroundColor: const Color(0xFF060A10),
      body: DecoratedBox(
        decoration: const BoxDecoration(
          gradient: RadialGradient(
            center: Alignment(0, -0.35),
            radius: 1.15,
            colors: [
              Color(0x3314B8A6),
              Color(0xFF060A10),
            ],
          ),
        ),
        child: SafeArea(
          child: Center(
            child: ConstrainedBox(
              constraints: const BoxConstraints(maxWidth: 480),
              child: Padding(
                padding: const EdgeInsets.all(20),
                child: ClipRRect(
                  borderRadius: BorderRadius.circular(BeamTheme.glassRadius),
                  child: BackdropFilter(
                    filter: ImageFilter.blur(sigmaX: 16, sigmaY: 16),
                    child: Theme(
                      data: glassTheme,
                      child: Container(
                        decoration: BeamTheme.glassDecoration(
                          borderColor: _phase == _SharePhase.failed
                              ? BeamColors.statusError.withValues(alpha: 0.45)
                              : _phase == _SharePhase.completed
                              ? BeamColors.statusOnline.withValues(alpha: 0.5)
                              : null,
                        ),
                        padding: const EdgeInsets.all(20),
                        child: Column(
                          mainAxisSize: MainAxisSize.min,
                          crossAxisAlignment: CrossAxisAlignment.stretch,
                          children: [
                            Row(
                              children: [
                                Container(
                                  width: 40,
                                  height: 40,
                                  decoration: BoxDecoration(
                                    color: BeamColors.tealAccent.withValues(alpha: 0.16),
                                    borderRadius: BorderRadius.circular(12),
                                    border: Border.all(
                                      color: BeamColors.tealAccent.withValues(alpha: 0.35),
                                    ),
                                  ),
                                  child: const Icon(
                                    Icons.tv_rounded,
                                    size: 20,
                                    color: BeamColors.tealBright,
                                  ),
                                ),
                                const SizedBox(width: 12),
                                Expanded(
                                  child: Column(
                                    crossAxisAlignment: CrossAxisAlignment.start,
                                    children: [
                                      const Text(
                                        'Beam to TV',
                                        style: TextStyle(
                                          fontSize: 16,
                                          fontWeight: FontWeight.w600,
                                          color: Color(0xFFF8FAFC),
                                        ),
                                      ),
                                      const SizedBox(height: 2),
                                      Text(
                                        '${_files.length} item${_files.length == 1 ? '' : 's'} · ${totalBytes.asReadableFileSize}',
                                        style: const TextStyle(
                                          fontSize: 12,
                                          color: Color(0xFF94A3B8),
                                          fontFeatures: BeamTheme.tabularFigures,
                                        ),
                                      ),
                                    ],
                                  ),
                                ),
                                IconButton(
                                  tooltip: isActiveTransfer ? 'Minimize' : 'Close',
                                  onPressed: isActiveTransfer ? _minimizeSheet : _closeSheet,
                                  icon: Icon(
                                    isActiveTransfer ? Icons.keyboard_arrow_down_rounded : Icons.close_rounded,
                                    color: const Color(0xFFCBD5E1),
                                  ),
                                ),
                              ],
                            ),
                            if (_targetTv != null) ...[
                              const SizedBox(height: 12),
                              _buildTargetTvBadge(_targetTv!),
                            ],
                            const SizedBox(height: 14),
                            if (_files.isNotEmpty) ...[
                              Container(
                                padding: const EdgeInsets.symmetric(horizontal: 12, vertical: 10),
                                decoration: BoxDecoration(
                                  color: const Color(0x14FFFFFF),
                                  borderRadius: BorderRadius.circular(12),
                                  border: Border.all(color: const Color(0x1AFFFFFF)),
                                ),
                                child: Column(
                                  crossAxisAlignment: CrossAxisAlignment.start,
                                  children: [
                                    for (final file in _files.take(3))
                                      Padding(
                                        padding: const EdgeInsets.symmetric(vertical: 2.5),
                                        child: Row(
                                          children: [
                                            const Icon(
                                              Icons.insert_drive_file_outlined,
                                              size: 15,
                                              color: Color(0xFF94A3B8),
                                            ),
                                            const SizedBox(width: 8),
                                            Expanded(
                                              child: Text(
                                                file.name,
                                                maxLines: 1,
                                                overflow: TextOverflow.ellipsis,
                                                style: const TextStyle(
                                                  fontSize: 13,
                                                  color: Color(0xFFE2E8F0),
                                                ),
                                              ),
                                            ),
                                            const SizedBox(width: 8),
                                            Text(
                                              file.size.asReadableFileSize,
                                              style: const TextStyle(
                                                fontSize: 12,
                                                color: Color(0xFF94A3B8),
                                                fontFeatures: BeamTheme.tabularFigures,
                                              ),
                                            ),
                                          ],
                                        ),
                                      ),
                                    if (_files.length > 3)
                                      Padding(
                                        padding: const EdgeInsets.only(top: 4),
                                        child: Text(
                                          '+${_files.length - 3} more',
                                          style: const TextStyle(
                                            fontSize: 11,
                                            color: Color(0xFF94A3B8),
                                          ),
                                        ),
                                      ),
                                  ],
                                ),
                              ),
                              const SizedBox(height: 16),
                            ],
                            if (favorites.length > 1 && !isActiveTransfer) ...[
                              SizedBox(
                                height: 34,
                                child: ListView.separated(
                                  scrollDirection: Axis.horizontal,
                                  itemCount: favorites.length,
                                  separatorBuilder: (_, _) => const SizedBox(width: 8),
                                  itemBuilder: (context, index) {
                                    final tv = favorites[index];
                                    return ChoiceChip(
                                      label: Text(tv.alias),
                                      selected: tv.id == _targetTv?.id,
                                      onSelected: (_) => unawaited(_probeAndSend(tv)),
                                      visualDensity: VisualDensity.compact,
                                    );
                                  },
                                ),
                              ),
                              const SizedBox(height: 16),
                            ],
                            _buildStatusSection(
                              context,
                              session,
                              progress,
                              transferredBytes,
                              totalBytes,
                              speedBytesPerSec,
                            ),
                            if (_phase != _SharePhase.emptyPayload && _phase != _SharePhase.noTarget) ...[
                              const SizedBox(height: 12),
                              SwitchListTile.adaptive(
                                contentPadding: EdgeInsets.zero,
                                dense: true,
                                title: const Text(
                                  'Auto-close when done',
                                  style: TextStyle(fontSize: 13, color: Color(0xFFCBD5E1)),
                                ),
                                value: _autoFinish,
                                onChanged: (value) {
                                  setState(() => _autoFinish = value);
                                  if (!value) {
                                    _countdownTimer?.cancel();
                                    setState(() => _finishCountdown = 0);
                                  } else if (_phase == _SharePhase.completed) {
                                    setState(() => _finishCountdown = 2);
                                    _startAutoFinishTimer();
                                  }
                                },
                              ),
                            ],
                            const SizedBox(height: 12),
                            _buildActions(context),
                          ],
                        ),
                      ),
                    ),
                  ),
                ),
              ),
            ),
          ),
        ),
      ),
    );
  }

  Widget _buildTargetTvBadge(FavoriteDevice tv) {
    final (dotColor, statusLabel) = switch (_phase) {
      _SharePhase.completed => (BeamColors.statusOnline, 'Delivered'),
      _SharePhase.failed => (BeamColors.statusError, 'Unreachable'),
      _SharePhase.cancelled => (const Color(0xFF94A3B8), 'Cancelled'),
      _SharePhase.probing => (BeamColors.statusStandby, 'Connecting'),
      _SharePhase.sending => (BeamColors.tealBright, 'Paired TV'),
      _ => (BeamColors.tealBright, 'Paired TV'),
    };

    return Align(
      alignment: Alignment.centerLeft,
      child: Container(
        padding: const EdgeInsets.symmetric(horizontal: 10, vertical: 6),
        decoration: BoxDecoration(
          color: BeamColors.tealAccent.withValues(alpha: 0.14),
          borderRadius: BorderRadius.circular(BeamTheme.pillRadius),
          border: Border.all(
            color: BeamColors.tealAccent.withValues(alpha: 0.35),
          ),
        ),
        child: Row(
          mainAxisSize: MainAxisSize.min,
          children: [
            Container(
              width: 7,
              height: 7,
              decoration: BoxDecoration(
                color: dotColor,
                shape: BoxShape.circle,
              ),
            ),
            const SizedBox(width: 7),
            Flexible(
              child: Text(
                tv.alias,
                maxLines: 1,
                overflow: TextOverflow.ellipsis,
                style: const TextStyle(
                  fontSize: 12,
                  fontWeight: FontWeight.w600,
                  color: BeamColors.tealSoftContainer,
                ),
              ),
            ),
            const SizedBox(width: 6),
            Text(
              '· $statusLabel',
              style: const TextStyle(
                fontSize: 11,
                color: Color(0xFF94A3B8),
              ),
            ),
          ],
        ),
      ),
    );
  }

  Widget _buildStatusSection(
    BuildContext context,
    SendSessionState? session,
    double progress,
    int transferredBytes,
    int totalBytes,
    int? speedBytesPerSec,
  ) {
    final tvName = _targetTv?.alias ?? 'Paired TV';

    switch (_phase) {
      case _SharePhase.emptyPayload:
        return const Text(
          'No files or text were attached to this share request.',
          style: TextStyle(color: Color(0xFFCBD5E1)),
        );

      case _SharePhase.noTarget:
        return const Text(
          'Pair your Android TV first so BEAM knows where to send shared files.',
          style: TextStyle(color: Color(0xFFCBD5E1)),
        );

      case _SharePhase.probing:
        return Column(
          crossAxisAlignment: CrossAxisAlignment.start,
          children: [
            Row(
              children: [
                const SizedBox(
                  width: 22,
                  height: 22,
                  child: CircularProgressIndicator(
                    strokeWidth: 2.5,
                    color: BeamColors.tealBright,
                  ),
                ),
                const SizedBox(width: 10),
                Expanded(
                  child: Text(
                    'Connecting to $tvName...',
                    style: const TextStyle(
                      fontSize: 14,
                      fontWeight: FontWeight.w500,
                      color: Color(0xFFF8FAFC),
                    ),
                  ),
                ),
              ],
            ),
            const SizedBox(height: 12),
            ClipRRect(
              borderRadius: const BorderRadius.all(Radius.circular(BeamTheme.pillRadius)),
              child: LinearProgressIndicator(
                minHeight: 6,
                backgroundColor: Colors.white.withValues(alpha: 0.14),
                color: BeamColors.tealAccent,
              ),
            ),
          ],
        );

      case _SharePhase.sending:
        final pct = (progress * 100).round().clamp(0, 100);
        final isWaiting = session == null || session.status == SessionStatus.waiting;
        final speedText = speedBytesPerSec != null ? _formatSpeed(speedBytesPerSec) : null;
        return Column(
          crossAxisAlignment: CrossAxisAlignment.start,
          children: [
            Row(
              children: [
                SizedBox(
                  width: 42,
                  height: 42,
                  child: Stack(
                    alignment: Alignment.center,
                    children: [
                      CircularProgressIndicator(
                        value: isWaiting && progress == 0 ? null : progress,
                        strokeWidth: 3.5,
                        backgroundColor: Colors.white.withValues(alpha: 0.14),
                        color: BeamColors.tealBright,
                      ),
                      Text(
                        '$pct%',
                        style: const TextStyle(
                          fontSize: 11,
                          fontWeight: FontWeight.w600,
                          color: BeamColors.tealSoftContainer,
                          fontFeatures: BeamTheme.tabularFigures,
                        ),
                      ),
                    ],
                  ),
                ),
                const SizedBox(width: 12),
                Expanded(
                  child: Column(
                    crossAxisAlignment: CrossAxisAlignment.start,
                    children: [
                      Text(
                        isWaiting ? 'Preparing $tvName...' : 'Beaming to $tvName',
                        style: const TextStyle(
                          fontSize: 14,
                          fontWeight: FontWeight.w600,
                          color: Color(0xFFF8FAFC),
                        ),
                      ),
                      const SizedBox(height: 2),
                      Text(
                        '${transferredBytes.asReadableFileSize} / ${totalBytes.asReadableFileSize}',
                        style: const TextStyle(
                          fontSize: 12,
                          color: Color(0xFF94A3B8),
                          fontFeatures: BeamTheme.tabularFigures,
                        ),
                      ),
                    ],
                  ),
                ),
                if (speedText != null)
                  Container(
                    padding: const EdgeInsets.symmetric(horizontal: 8, vertical: 4),
                    decoration: BoxDecoration(
                      color: BeamColors.tealAccent.withValues(alpha: 0.16),
                      borderRadius: BorderRadius.circular(8),
                    ),
                    child: Text(
                      speedText,
                      style: const TextStyle(
                        fontSize: 12,
                        fontWeight: FontWeight.w600,
                        color: BeamColors.tealBright,
                        fontFeatures: BeamTheme.tabularFigures,
                      ),
                    ),
                  ),
              ],
            ),
            const SizedBox(height: 12),
            ClipRRect(
              borderRadius: const BorderRadius.all(Radius.circular(BeamTheme.pillRadius)),
              child: LinearProgressIndicator(
                minHeight: 6,
                backgroundColor: Colors.white.withValues(alpha: 0.14),
                color: BeamColors.tealBright,
                value: isWaiting && progress == 0 ? null : progress,
              ),
            ),
          ],
        );

      case _SharePhase.completed:
        return Column(
          crossAxisAlignment: CrossAxisAlignment.start,
          children: [
            Row(
              children: [
                const Icon(Icons.check_circle_rounded, color: BeamColors.statusOnline, size: 22),
                const SizedBox(width: 8),
                Expanded(
                  child: Text(
                    _finishCountdown > 0 ? 'Sent to $tvName · Closing in ${_finishCountdown}s' : 'Sent to $tvName',
                    style: const TextStyle(
                      fontSize: 14,
                      fontWeight: FontWeight.w600,
                      color: Color(0xFFF8FAFC),
                    ),
                  ),
                ),
                Text(
                  totalBytes.asReadableFileSize,
                  style: const TextStyle(
                    fontSize: 12,
                    color: BeamColors.tealSoftContainer,
                    fontFeatures: BeamTheme.tabularFigures,
                  ),
                ),
              ],
            ),
            const SizedBox(height: 10),
            const ClipRRect(
              borderRadius: BorderRadius.all(Radius.circular(BeamTheme.pillRadius)),
              child: LinearProgressIndicator(
                minHeight: 6,
                value: 1,
                color: BeamColors.statusOnline,
              ),
            ),
          ],
        );

      case _SharePhase.failed:
        return Container(
          padding: const EdgeInsets.all(12),
          decoration: BoxDecoration(
            color: BeamColors.statusError.withValues(alpha: 0.12),
            borderRadius: BorderRadius.circular(12),
            border: Border.all(
              color: BeamColors.statusError.withValues(alpha: 0.35),
            ),
          ),
          child: Row(
            crossAxisAlignment: CrossAxisAlignment.start,
            children: [
              const Icon(Icons.error_outline_rounded, color: BeamColors.statusError, size: 20),
              const SizedBox(width: 8),
              Expanded(
                child: Text(
                  _errorMessage ?? 'Transfer failed.',
                  style: const TextStyle(
                    fontSize: 13,
                    color: Color(0xFFFECACA),
                  ),
                ),
              ),
            ],
          ),
        );

      case _SharePhase.cancelled:
        return const Text(
          'Transfer cancelled.',
          style: TextStyle(
            fontSize: 14,
            color: Color(0xFF94A3B8),
          ),
        );
    }
  }

  Widget _buildActions(BuildContext context) {
    switch (_phase) {
      case _SharePhase.emptyPayload:
        return FilledButton(
          onPressed: _closeSheet,
          child: const Text('Close'),
        );

      case _SharePhase.noTarget:
        return Row(
          children: [
            Expanded(
              child: OutlinedButton(
                onPressed: _closeSheet,
                child: const Text('Close'),
              ),
            ),
            const SizedBox(width: 10),
            Expanded(
              child: FilledButton.icon(
                onPressed: () async {
                  final paired = await showBeamPairTvDialog(context);
                  if (paired != null && mounted) {
                    await _probeAndSend(paired);
                  }
                },
                icon: const Icon(Icons.qr_code_2_rounded, size: 18),
                label: const Text('Pair TV'),
              ),
            ),
          ],
        );

      case _SharePhase.probing:
      case _SharePhase.sending:
        return Row(
          children: [
            Expanded(
              child: OutlinedButton.icon(
                onPressed: _cancelTransfer,
                icon: const Icon(Icons.close_rounded, size: 18),
                label: const Text('Cancel'),
              ),
            ),
            const SizedBox(width: 10),
            Expanded(
              child: FilledButton.icon(
                onPressed: _minimizeSheet,
                icon: const Icon(Icons.keyboard_arrow_down_rounded, size: 18),
                label: const Text('Minimize'),
              ),
            ),
          ],
        );

      case _SharePhase.failed:
      case _SharePhase.cancelled:
        return Row(
          children: [
            Expanded(
              child: OutlinedButton(
                onPressed: _closeSheet,
                child: const Text('Close'),
              ),
            ),
            if (_targetTv != null) ...[
              const SizedBox(width: 10),
              Expanded(
                child: FilledButton.icon(
                  onPressed: () async => _probeAndSend(_targetTv!),
                  icon: const Icon(Icons.refresh_rounded, size: 18),
                  label: const Text('Retry'),
                ),
              ),
            ],
          ],
        );

      case _SharePhase.completed:
        return FilledButton(
          onPressed: _closeSheet,
          child: const Text('Done'),
        );
    }
  }
}
