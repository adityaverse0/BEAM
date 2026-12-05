import 'dart:async';
import 'dart:convert';

import 'package:collection/collection.dart';
import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:localsend_app/beam/beam_share_bridge.dart';
import 'package:localsend_app/beam/beam_theme.dart';
import 'package:localsend_app/model/persistence/favorite_device.dart';
import 'package:localsend_app/provider/device_info_provider.dart';
import 'package:localsend_app/provider/favorites_provider.dart';
import 'package:localsend_app/provider/http_provider.dart';
import 'package:localsend_app/provider/network/nearby_devices_provider.dart';
import 'package:localsend_app/provider/network/scan_facade.dart';
import 'package:localsend_app/provider/network/send_provider.dart';
import 'package:localsend_app/provider/security_provider.dart';
import 'package:localsend_app/provider/selection/selected_sending_files_provider.dart';
import 'package:localsend_app/provider/settings_provider.dart';
import 'package:localsend_app/util/native/file_picker.dart';
import 'package:localsend_app/util/ui/snackbar.dart';
import 'package:localsend_isolates/model/device.dart';
import 'package:localsend_isolates/rust/api/model.dart' hide DeviceType;
import 'package:localsend_isolates/util/rust.dart';
import 'package:refena_flutter/refena_flutter.dart';

/// Optional Phase 3 pairing hook when `beam_core` handles code-verified pairing.
typedef BeamPairWithCodeCallback =
    Future<Device?> Function(String code, String? ip, int? port);

/// Parsed payload from a TV pairing QR (`beam://pair?...` or JSON) or manual 6-digit code.
class BeamPairingPayload {
  final String? code;
  final String? ip;
  final int? port;
  final String? fingerprint;
  final String? alias;
  final bool? https;

  const BeamPairingPayload({
    this.code,
    this.ip,
    this.port,
    this.fingerprint,
    this.alias,
    this.https,
  });

  static BeamPairingPayload? tryParse(String raw) {
    final trimmed = raw.trim();
    if (trimmed.isEmpty) return null;

    if (RegExp(r'^\d{6}$').hasMatch(trimmed)) {
      return BeamPairingPayload(code: trimmed);
    }

    if (trimmed.startsWith('{')) {
      try {
        final decoded = jsonDecode(trimmed);
        if (decoded is Map<String, dynamic>) {
          return BeamPairingPayload(
            code: decoded['code']?.toString(),
            ip: decoded['ip']?.toString(),
            port: int.tryParse(decoded['port']?.toString() ?? ''),
            fingerprint: (decoded['fingerprint'] ?? decoded['fp'])?.toString(),
            alias: decoded['alias']?.toString(),
            https: decoded['https'] is bool ? decoded['https'] as bool : null,
          );
        }
      } catch (_) {
        return null;
      }
    }

    final uri = Uri.tryParse(trimmed);
    if (uri != null && (uri.scheme == 'beam' || uri.scheme == 'localsend')) {
      final params = uri.queryParameters;
      return BeamPairingPayload(
        code: params['code'],
        ip:
            params['ip'] ??
            (uri.host.isNotEmpty && uri.host != 'pair' ? uri.host : null),
        port: int.tryParse(params['port'] ?? ''),
        fingerprint: params['fp'] ?? params['fingerprint'],
        alias: params['alias'],
        https: params['https'] == null
            ? null
            : params['https'] == 'true' || params['https'] == '1',
      );
    }

    return null;
  }
}

/// Phone "Paired TV" hero card for fast 1-tap beaming, pairing, and revocation.
class BeamPairedTvHeroCard extends StatefulWidget {
  final BeamPairWithCodeCallback? onPairWithCode;
  final VoidCallback? onBeforePickFiles;

  const BeamPairedTvHeroCard({
    super.key,
    this.onPairWithCode,
    this.onBeforePickFiles,
  });

  @override
  State<BeamPairedTvHeroCard> createState() => _BeamPairedTvHeroCardState();
}

class _BeamPairedTvHeroCardState extends State<BeamPairedTvHeroCard>
    with Refena {
  String? _selectedFavoriteId;
  bool _beaming = false;

  Future<Device?> _resolveTvDevice(FavoriteDevice tv) async {
    final nearby = ref.read(nearbyDevicesProvider).allDevices[tv.fingerprint];
    if (nearby != null && nearby.ip != null) {
      return nearby;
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
      return null;
    }
  }

  Future<void> _onBeamFiles(FavoriteDevice tv) async {
    if (_beaming) return;

    var files = ref.read(selectedSendingFilesProvider);
    if (files.isEmpty) {
      widget.onBeforePickFiles?.call();
      await ref.global.dispatchAsync(
        PickFileAction(option: FilePickerOption.file, context: context),
      );
      if (!mounted) return;
      files = ref.read(selectedSendingFilesProvider);
    }

    if (files.isEmpty) {
      return;
    }

    setState(() => _beaming = true);
    try {
      var device = await _resolveTvDevice(tv);
      if (device == null) {
        await ref.global.dispatchAsync(StartSmartScan());
        device = ref.read(nearbyDevicesProvider).allDevices[tv.fingerprint];
      }

      if (!mounted) return;
      if (device == null) {
        context.showSnackBar(
          '${tv.alias} is offline. Check that TV and phone share Wi-Fi.',
        );
        return;
      }

      await ref
          .notifier(sendProvider)
          .startSession(target: device, files: files, background: false);
    } finally {
      if (mounted) {
        setState(() => _beaming = false);
      }
    }
  }

  @override
  Widget build(BuildContext context) {
    final favorites = ref.watch(favoritesProvider);
    final nearbyDevices = ref.watch(nearbyDevicesProvider).allDevices;
    final selectedFilesCount = ref.watch(
      selectedSendingFilesProvider.select((list) => list.length),
    );

    if (favorites.isEmpty) {
      return Container(
        decoration: BeamTheme.cardDecoration(context),
        padding: const EdgeInsets.all(16),
        child: Row(
          children: [
            Container(
              width: 44,
              height: 44,
              decoration: BoxDecoration(
                color: Theme.of(context).colorScheme.primaryContainer,
                borderRadius: BorderRadius.circular(12),
              ),
              child: Icon(
                Icons.tv_rounded,
                color: Theme.of(context).colorScheme.onPrimaryContainer,
              ),
            ),
            const SizedBox(width: 14),
            Expanded(
              child: Column(
                crossAxisAlignment: CrossAxisAlignment.start,
                children: [
                  Text(
                    'Pair your Android TV',
                    style: Theme.of(context).textTheme.titleSmall?.copyWith(
                      fontWeight: FontWeight.w600,
                    ),
                  ),
                  const SizedBox(height: 2),
                  Text(
                    'Send photos, videos, and files in one tap.',
                    style: Theme.of(context).textTheme.bodySmall?.copyWith(
                      color: Theme.of(context).colorScheme.onSurfaceVariant,
                    ),
                  ),
                ],
              ),
            ),
            const SizedBox(width: 12),
            FilledButton.icon(
              onPressed: () async {
                await showBeamPairTvDialog(
                  context,
                  onPairWithCode: widget.onPairWithCode,
                );
              },
              icon: const Icon(Icons.qr_code_2_rounded, size: 18),
              label: const Text('Pair TV'),
            ),
          ],
        ),
      );
    }

    final activeTv =
        favorites.firstWhereOrNull((d) => d.id == _selectedFavoriteId) ??
        favorites.first;
    final isOnline = nearbyDevices.containsKey(activeTv.fingerprint);
    final statusColor = isOnline
        ? BeamColors.statusOnline
        : BeamColors.statusStandby;

    return Container(
      decoration: BeamTheme.cardDecoration(context),
      padding: const EdgeInsets.all(16),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        mainAxisSize: MainAxisSize.min,
        children: [
          if (favorites.length > 1) ...[
            SizedBox(
              height: 32,
              child: ListView.separated(
                scrollDirection: Axis.horizontal,
                itemCount: favorites.length,
                separatorBuilder: (_, _) => const SizedBox(width: 8),
                itemBuilder: (context, index) {
                  final tv = favorites[index];
                  final selected = tv.id == activeTv.id;
                  return ChoiceChip(
                    label: Text(tv.alias),
                    selected: selected,
                    onSelected: (_) =>
                        setState(() => _selectedFavoriteId = tv.id),
                    visualDensity: VisualDensity.compact,
                  );
                },
              ),
            ),
            const SizedBox(height: 12),
          ],
          Row(
            children: [
              Container(
                width: 44,
                height: 44,
                decoration: BoxDecoration(
                  color: Theme.of(context).colorScheme.primaryContainer,
                  borderRadius: BorderRadius.circular(12),
                ),
                child: Icon(
                  Icons.tv_rounded,
                  color: Theme.of(context).colorScheme.onPrimaryContainer,
                ),
              ),
              const SizedBox(width: 12),
              Expanded(
                child: Column(
                  crossAxisAlignment: CrossAxisAlignment.start,
                  children: [
                    Text(
                      activeTv.alias,
                      maxLines: 1,
                      overflow: TextOverflow.ellipsis,
                      style: Theme.of(context).textTheme.titleMedium?.copyWith(
                        fontWeight: FontWeight.w600,
                      ),
                    ),
                    const SizedBox(height: 3),
                    Row(
                      children: [
                        Container(
                          width: 8,
                          height: 8,
                          decoration: BoxDecoration(
                            color: statusColor,
                            shape: BoxShape.circle,
                          ),
                        ),
                        const SizedBox(width: 6),
                        Text(
                          isOnline
                              ? 'Online · ${activeTv.ip}'
                              : 'Standby · ${activeTv.ip}',
                          maxLines: 1,
                          overflow: TextOverflow.ellipsis,
                          style: Theme.of(context).textTheme.bodySmall
                              ?.copyWith(
                                color: Theme.of(
                                  context,
                                ).colorScheme.onSurfaceVariant,
                                fontFeatures: BeamTheme.tabularFigures,
                              ),
                        ),
                      ],
                    ),
                  ],
                ),
              ),
              PopupMenuButton<String>(
                tooltip: 'Paired TV options',
                onSelected: (value) async {
                  if (value == 'pair') {
                    await showBeamPairTvDialog(
                      context,
                      onPairWithCode: widget.onPairWithCode,
                    );
                  } else if (value == 'revoke') {
                    await showBeamRevokePairingDialog(context, activeTv);
                  }
                },
                itemBuilder: (context) => const [
                  PopupMenuItem(
                    value: 'pair',
                    child: ListTile(
                      dense: true,
                      contentPadding: EdgeInsets.zero,
                      leading: Icon(Icons.add_link_rounded),
                      title: Text('Pair another TV'),
                    ),
                  ),
                  PopupMenuItem(
                    value: 'revoke',
                    child: ListTile(
                      dense: true,
                      contentPadding: EdgeInsets.zero,
                      leading: Icon(
                        Icons.link_off_rounded,
                        color: BeamColors.statusError,
                      ),
                      title: Text(
                        'Revoke pairing',
                        style: TextStyle(color: BeamColors.statusError),
                      ),
                    ),
                  ),
                ],
              ),
            ],
          ),
          const SizedBox(height: 14),
          Row(
            children: [
              Expanded(
                child: FilledButton.icon(
                  onPressed: _beaming
                      ? null
                      : () async => _onBeamFiles(activeTv),
                  icon: _beaming
                      ? const SizedBox(
                          width: 16,
                          height: 16,
                          child: CircularProgressIndicator(strokeWidth: 2),
                        )
                      : const Icon(Icons.send_rounded, size: 18),
                  label: Text(
                    _beaming
                        ? 'Connecting...'
                        : (selectedFilesCount > 0
                              ? 'Beam $selectedFilesCount File${selectedFilesCount == 1 ? '' : 's'}'
                              : 'Beam Files'),
                  ),
                ),
              ),
              const SizedBox(width: 10),
              OutlinedButton.icon(
                onPressed: _beaming
                    ? null
                    : () async => showBeamPairTvDialog(
                        context,
                        onPairWithCode: widget.onPairWithCode,
                      ),
                icon: const Icon(Icons.qr_code_scanner_rounded, size: 18),
                label: const Text('Pair TV'),
              ),
            ],
          ),
        ],
      ),
    );
  }
}

/// Opens the Phone QR / 6-digit Pair TV modal and returns the paired [FavoriteDevice] if added.
Future<FavoriteDevice?> showBeamPairTvDialog(
  BuildContext context, {
  BeamPairWithCodeCallback? onPairWithCode,
}) {
  return showDialog<FavoriteDevice?>(
    context: context,
    builder: (_) => BeamPairTvDialog(onPairWithCode: onPairWithCode),
  );
}

/// Opens a confirmation dialog to revoke pairing for [tv] and syncs Android Direct Share shortcuts.
Future<bool> showBeamRevokePairingDialog(
  BuildContext context,
  FavoriteDevice tv,
) async {
  final confirmed = await showDialog<bool>(
    context: context,
    builder: (dialogContext) {
      return AlertDialog(
        title: const Text('Revoke pairing?'),
        content: Text(
          'Remove "${tv.alias}" from paired TVs and Direct Share shortcuts? You can pair it again anytime.',
        ),
        actions: [
          TextButton(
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

  if (confirmed == true && context.mounted) {
    final updated = await context.ref
        .redux(favoritesProvider)
        .dispatchAsync(RemoveFavoriteAction(deviceFingerprint: tv.fingerprint));
    await BeamShareBridge.instance.syncDirectShareShortcuts(updated);
    return true;
  }
  return false;
}

/// Modal dialog for pairing a TV via 6-digit pairing code, QR link paste, or LAN discovery.
class BeamPairTvDialog extends StatefulWidget {
  final BeamPairWithCodeCallback? onPairWithCode;

  const BeamPairTvDialog({super.key, this.onPairWithCode});

  @override
  State<BeamPairTvDialog> createState() => _BeamPairTvDialogState();
}

class _BeamPairTvDialogState extends State<BeamPairTvDialog> with Refena {
  final _codeController = TextEditingController();
  final _ipController = TextEditingController();
  final _qrInputController = TextEditingController();

  bool _useQrText = false;
  bool _pairing = false;
  String? _error;

  @override
  void initState() {
    super.initState();
    WidgetsBinding.instance.addPostFrameCallback((_) {
      if (mounted) {
        unawaited(ref.global.dispatchAsync(StartSmartScan()));
      }
    });
  }

  @override
  void dispose() {
    _codeController.dispose();
    _ipController.dispose();
    _qrInputController.dispose();
    super.dispose();
  }

  Future<void> _submit() async {
    if (_pairing) return;
    setState(() {
      _pairing = true;
      _error = null;
    });

    try {
      final parsed = _useQrText
          ? BeamPairingPayload.tryParse(_qrInputController.text)
          : BeamPairingPayload(
              code: _codeController.text.trim(),
              ip: _ipController.text.trim().isEmpty
                  ? null
                  : _ipController.text.trim(),
            );

      final code = parsed?.code?.trim() ?? '';
      final ip = parsed?.ip?.trim();
      final port = parsed?.port ?? ref.read(settingsProvider).port;

      if (code.length != 6 && (ip == null || ip.isEmpty)) {
        setState(() {
          _pairing = false;
          _error = _useQrText
              ? 'Enter a valid BEAM pairing link or JSON payload.'
              : 'Enter the 6-digit code shown on your TV.';
        });
        return;
      }

      Device? device;
      if (code.isNotEmpty) {
        if (widget.onPairWithCode != null) {
          device = await widget.onPairWithCode!(code, ip, port);
        } else if (ip != null && ip.isNotEmpty) {
          final security = ref.read(securityProvider);
          final myAlias = ref.read(settingsProvider).alias;
          final pairResult = await BeamShareBridge.instance.pairWithTv(
            privateKeyPem: security.privateKey,
            certificatePem: security.certificate,
            ip: ip,
            port: port,
            code: code,
            expectedFingerprint: parsed?.fingerprint,
            alias: myAlias,
          );
          if (pairResult != null && pairResult['ok'] == true) {
            final fp = (pairResult['fingerprint'] ?? '').toString();
            final tvAlias = (pairResult['alias'] ?? 'Android TV').toString();
            if (fp.isNotEmpty) {
              device = Device(
                signalingId: null,
                ip: ip,
                version: '2.1',
                port: port,
                https: true,
                fingerprint: fp,
                alias: tvAlias,
                deviceModel: pairResult['deviceModel']?.toString(),
                deviceType: DeviceType.headless,
                download: false,
                channels: [HttpChannel(host: ip, port: port, https: true)],
              );
            }
          } else if (pairResult != null && pairResult['ok'] == false) {
            if (!mounted) return;
            setState(() {
              _pairing = false;
              _error = (pairResult['error'] ?? 'Pairing rejected by TV.')
                  .toString();
            });
            return;
          }
        }
      }

      if (device == null && code.length != 6) {
        device = await _probeTvDevice(
          ip: ip,
          port: port,
          expectedFingerprint: parsed?.fingerprint,
          httpsOverride: parsed?.https,
        );
      }

      if (device == null) {
        if (!mounted) return;
        setState(() {
          _pairing = false;
          _error = ip != null
              ? 'Could not reach TV at $ip:$port. Verify Wi-Fi and port.'
              : 'TV not found on LAN. Enter the TV IP shown on its setup screen.';
        });
        return;
      }

      final favorite = FavoriteDevice.fromValues(
        fingerprint: device.fingerprint,
        ip: device.ip ?? ip ?? '',
        port: device.port,
        alias: (parsed?.alias?.isNotEmpty == true)
            ? parsed!.alias!
            : device.alias,
      );

      final existing = ref
          .read(favoritesProvider)
          .firstWhereOrNull((f) => f.fingerprint == favorite.fingerprint);
      final List<FavoriteDevice> updated;
      if (existing != null) {
        updated = await ref
            .redux(favoritesProvider)
            .dispatchAsync(
              UpdateFavoriteAction(
                existing.copyWith(
                  ip: favorite.ip,
                  port: favorite.port,
                  alias: favorite.alias,
                ),
              ),
            );
      } else {
        updated = await ref
            .redux(favoritesProvider)
            .dispatchAsync(AddFavoriteAction(favorite));
      }

      await BeamShareBridge.instance.syncDirectShareShortcuts(updated);

      if (!mounted) return;
      Navigator.of(context).pop(favorite);
    } catch (e) {
      if (!mounted) return;
      setState(() {
        _pairing = false;
        _error = 'Pairing failed: $e';
      });
    }
  }

  Future<Device?> _probeTvDevice({
    required String? ip,
    required int port,
    String? expectedFingerprint,
    bool? httpsOverride,
  }) async {
    final nearby = ref.read(nearbyDevicesProvider).allDevices.values.toList();
    if (expectedFingerprint != null && expectedFingerprint.isNotEmpty) {
      final matched = nearby.firstWhereOrNull(
        (d) => d.fingerprint == expectedFingerprint,
      );
      if (matched != null) return matched;
    }

    final https = httpsOverride ?? ref.read(settingsProvider).https;
    final payload = ref.read(deviceFullInfoProvider).toRegisterDto();
    final candidates = <({String ip, int port, bool https})>[
      if (ip != null && ip.isNotEmpty) (ip: ip, port: port, https: https),
      for (final d in nearby)
        if (d.ip != null) (ip: d.ip!, port: d.port, https: d.https),
    ];

    for (final candidate in candidates) {
      try {
        final client =
            (expectedFingerprint != null && expectedFingerprint.isNotEmpty)
            ? ref.read(httpProvider).pinnedTo(expectedFingerprint)
            : ref.read(httpProvider).discovery;
        final response = await client.register(
          protocol: candidate.https ? ProtocolType.https : ProtocolType.http,
          ip: candidate.ip,
          port: candidate.port,
          payload: payload,
        );
        final device = response.body.toDevice(
          candidate.ip,
          candidate.port,
          candidate.https,
        );
        if (expectedFingerprint == null ||
            expectedFingerprint.isEmpty ||
            device.fingerprint == expectedFingerprint) {
          return device;
        }
      } catch (_) {
        // Try next candidate.
      }
    }
    return null;
  }

  @override
  Widget build(BuildContext context) {
    final nearbyDevices = ref
        .watch(nearbyDevicesProvider)
        .allDevices
        .values
        .where((d) => d.ip != null)
        .toList();

    return AlertDialog(
      title: const Text('Pair Android TV'),
      content: ConstrainedBox(
        constraints: const BoxConstraints(maxWidth: 400),
        child: SingleChildScrollView(
          child: Column(
            mainAxisSize: MainAxisSize.min,
            crossAxisAlignment: CrossAxisAlignment.stretch,
            children: [
              SegmentedButton<bool>(
                segments: const [
                  ButtonSegment(
                    value: false,
                    icon: Icon(Icons.pin_outlined, size: 18),
                    label: Text('6-Digit Code'),
                  ),
                  ButtonSegment(
                    value: true,
                    icon: Icon(Icons.qr_code_2_rounded, size: 18),
                    label: Text('QR Link'),
                  ),
                ],
                selected: {_useQrText},
                onSelectionChanged: _pairing
                    ? null
                    : (selection) => setState(() {
                        _useQrText = selection.first;
                        _error = null;
                      }),
              ),
              const SizedBox(height: 16),
              if (!_useQrText) ...[
                TextField(
                  controller: _codeController,
                  enabled: !_pairing,
                  keyboardType: TextInputType.number,
                  maxLength: 6,
                  textAlign: TextAlign.center,
                  inputFormatters: [FilteringTextInputFormatter.digitsOnly],
                  style: Theme.of(context).textTheme.headlineSmall?.copyWith(
                    letterSpacing: 8,
                    fontWeight: FontWeight.w700,
                    fontFeatures: BeamTheme.tabularFigures,
                  ),
                  decoration: const InputDecoration(
                    labelText: 'TV Pairing Code',
                    hintText: '000000',
                    counterText: '',
                  ),
                ),
                const SizedBox(height: 12),
                TextField(
                  controller: _ipController,
                  enabled: !_pairing,
                  keyboardType: TextInputType.url,
                  decoration: const InputDecoration(
                    labelText: 'TV IP Address (optional if on same Wi-Fi)',
                    hintText: '192.168.1.42',
                  ),
                ),
                if (nearbyDevices.isNotEmpty) ...[
                  const SizedBox(height: 12),
                  Text(
                    'Discovered on Wi-Fi',
                    style: Theme.of(context).textTheme.labelMedium?.copyWith(
                      color: Theme.of(context).colorScheme.onSurfaceVariant,
                    ),
                  ),
                  const SizedBox(height: 6),
                  Wrap(
                    spacing: 8,
                    runSpacing: 6,
                    children: nearbyDevices.map((device) {
                      final selected = _ipController.text.trim() == device.ip;
                      return ChoiceChip(
                        label: Text('${device.alias} (${device.ip})'),
                        selected: selected,
                        onSelected: _pairing
                            ? null
                            : (_) => setState(() {
                                _ipController.text = device.ip ?? '';
                              }),
                      );
                    }).toList(),
                  ),
                ],
              ] else ...[
                TextField(
                  controller: _qrInputController,
                  enabled: !_pairing,
                  minLines: 2,
                  maxLines: 4,
                  decoration: InputDecoration(
                    labelText: 'Pairing Link or QR Payload',
                    hintText: 'beam://pair?ip=192.168.1.42&code=123456',
                    suffixIcon: IconButton(
                      tooltip: 'Paste from clipboard',
                      icon: const Icon(Icons.content_paste_rounded),
                      onPressed: _pairing
                          ? null
                          : () async {
                              final data = await Clipboard.getData(
                                Clipboard.kTextPlain,
                              );
                              if (data?.text != null && mounted) {
                                _qrInputController.text = data!.text!;
                              }
                            },
                    ),
                  ),
                ),
              ],
              if (_error != null) ...[
                const SizedBox(height: 12),
                Text(
                  _error!,
                  style: Theme.of(context).textTheme.bodySmall?.copyWith(
                    color: BeamColors.statusError,
                  ),
                ),
              ],
            ],
          ),
        ),
      ),
      actions: [
        TextButton(
          onPressed: _pairing ? null : () => Navigator.of(context).pop(),
          child: const Text('Cancel'),
        ),
        FilledButton(
          onPressed: _pairing ? null : () => unawaited(_submit()),
          child: _pairing
              ? const SizedBox(
                  width: 16,
                  height: 16,
                  child: CircularProgressIndicator(strokeWidth: 2),
                )
              : const Text('Pair TV'),
        ),
      ],
    );
  }
}
