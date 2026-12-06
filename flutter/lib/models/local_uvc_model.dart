import 'dart:async';
import 'dart:convert';

import 'package:flutter/foundation.dart';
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
