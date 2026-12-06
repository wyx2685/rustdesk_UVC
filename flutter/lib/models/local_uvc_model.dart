import 'dart:async';
import 'dart:convert';

import 'package:flutter/material.dart';
import 'package:flutter_hbb/common.dart';
import 'platform_model.dart';
import 'package:texture_rgba_renderer/texture_rgba_renderer.dart'
    if (dart.library.html) 'package:flutter_hbb/web/texture_rgba_renderer.dart';

class LocalUvcDevice {
  const LocalUvcDevice({
    required this.index,
    required this.name,
    required this.width,
    required this.height,
  });

  final int index;
  final String name;
  final int width;
  final int height;

  factory LocalUvcDevice.fromJson(Map<String, dynamic> json) {
    return LocalUvcDevice(
      index: json['index'] as int,
      name: json['name'] as String? ?? 'Video input',
      width: json['width'] as int? ?? 0,
      height: json['height'] as int? ?? 0,
    );
  }

  @override
  String toString() => '$name (${width}x$height)';
}

class LocalUvcPreviewModel extends ChangeNotifier {
  final TextureRgbaRenderer _renderer = TextureRgbaRenderer();

  List<LocalUvcDevice> devices = [];
  LocalUvcDevice? selectedDevice;
  int textureId = -1;
  int _textureKey = -1;
  bool isActive = false;
  bool _disposed = false;

  Future<void> refresh() async {
    if (_disposed) return;
    try {
      final raw = await bind.localUvcList();
      final values = jsonDecode(raw) as List<dynamic>;
      devices = values
          .map((value) =>
              LocalUvcDevice.fromJson(value as Map<String, dynamic>))
          .toList(growable: false);
    } catch (e) {
      debugPrint('Failed to enumerate local UVC devices: $e');
      devices = [];
    }
    if (!_disposed) notifyListeners();
  }

  Future<void> start(LocalUvcDevice device) async {
    if (_disposed) throw StateError('UVC preview has already been disposed');
    await stop();

    final key = bind.getNextTextureKey();
    final id = await _renderer.createTexture(key);
    if (id < 0) {
      throw StateError('Failed to create the UVC preview texture');
    }

    try {
      final ptr = await _renderer.getTexturePtr(key);
      if (ptr <= 0) {
        throw StateError('Failed to get the UVC preview texture pointer');
      }
      final error = await bind.localUvcStart(index: device.index, texturePtr: ptr);
      if (error.isNotEmpty) throw StateError(error);

      _textureKey = key;
      textureId = id;
      selectedDevice = device;
      isActive = true;
      notifyListeners();
    } catch (_) {
      await _renderer.closeTexture(key);
      rethrow;
    }
  }

  Future<void> stop() async {
    if (_textureKey < 0) return;

    final key = _textureKey;
    isActive = false;
    textureId = -1;
    selectedDevice = null;
    if (!_disposed) notifyListeners();

    try {
      await bind.localUvcStop();
    } finally {
      // Let Flutter detach the Texture widget before unregistering its native
      // texture, matching the lifetime guard used by RustDesk's own renderer.
      await Future.delayed(const Duration(milliseconds: 100));
      await _renderer.closeTexture(key);
      _textureKey = -1;
    }
  }

  Future<void> disposePreview() async {
    if (_disposed) return;
    await stop();
    _disposed = true;
    super.dispose();
  }
}

class LocalUvcPreviewButton extends StatelessWidget {
  const LocalUvcPreviewButton({
    super.key,
    required this.model,
    this.enabled = true,
  });

  final LocalUvcPreviewModel model;
  final bool enabled;

  Future<void> _start(BuildContext context, LocalUvcDevice device) async {
    try {
      await model.start(device);
    } catch (e) {
      if (!context.mounted) return;
      ScaffoldMessenger.of(context).showSnackBar(
        SnackBar(content: Text('Failed to start UVC preview: $e')),
      );
    }
  }

  @override
  Widget build(BuildContext context) {
    return AnimatedBuilder(
      animation: model,
      builder: (context, _) {
        final selected = model.selectedDevice;
        return PopupMenuButton<int>(
          enabled: enabled,
          tooltip: enabled
              ? (selected == null
                  ? 'Local UVC preview'
                  : 'UVC: ${selected.name}')
              : 'Select a single remote display before using UVC preview',
          icon: Icon(model.isActive ? Icons.videocam : Icons.videocam_outlined),
          itemBuilder: (context) {
            final items = <PopupMenuEntry<int>>[];
            if (model.isActive) {
              items.add(const PopupMenuItem<int>(
                value: -1,
                child: Text('Stop UVC preview'),
              ));
            }
            items.add(const PopupMenuItem<int>(
              value: -2,
              child: Text('Refresh video devices'),
            ));
            if (model.devices.isEmpty) {
              items.add(const PopupMenuItem<int>(
                value: -3,
                enabled: false,
                child: Text('No video input devices found'),
              ));
            } else {
              for (final device in model.devices) {
                items.add(PopupMenuItem<int>(
                  value: device.index,
                  child: Text(device.toString()),
                ));
              }
            }
            return items;
          },
          onSelected: (value) {
            if (value == -1) {
              unawaited(model.stop());
            } else if (value == -2) {
              unawaited(model.refresh());
            } else if (value >= 0) {
              LocalUvcDevice? device;
              for (final item in model.devices) {
                if (item.index == value) {
                  device = item;
                  break;
                }
              }
              if (device != null) unawaited(_start(context, device));
            }
          },
        );
      },
    );
  }
}
