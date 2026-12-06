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
  LocalUvcPreviewModel({
    this.onEnterUvcMode,
    this.onExitUvcMode,
    this.onFpsChanged,
  });

  final Future<void> Function()? onEnterUvcMode;
  final Future<void> Function()? onExitUvcMode;
  final ValueChanged<double?>? onFpsChanged;

  final TextureRgbaRenderer _renderer = TextureRgbaRenderer();

  List<LocalUvcDevice> devices = [];
  LocalUvcDevice? selectedDevice;
  int textureId = -1;
  int _textureKey = -1;
  bool isActive = false;
  bool _disposed = false;
  bool _samplingFps = false;
  int _lastFrameCount = 0;
  DateTime? _lastFpsSampleAt;
  Timer? _fpsTimer;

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

    // Keep the remote quality override in place when switching between local
    // capture devices; only enter UVC mode once for the whole preview session.
    final hadCapture = _textureKey >= 0;
    if (hadCapture) {
      await _stopCapture(exitUvcMode: false);
    }

    final key = bind.getNextTextureKey();
    var textureCreated = false;
    var nativeStarted = false;
    try {
      if (!hadCapture) {
        await onEnterUvcMode?.call();
      }

      final id = await _renderer.createTexture(key);
      if (id < 0) {
        throw StateError('Failed to create the UVC preview texture');
      }
      textureCreated = true;

      final ptr = await _renderer.getTexturePtr(key);
      if (ptr <= 0) {
        throw StateError('Failed to get the UVC preview texture pointer');
      }
      final error =
          await bind.localUvcStart(index: device.index, texturePtr: ptr);
      if (error.isNotEmpty) throw StateError(error);
      nativeStarted = true;

      _textureKey = key;
      textureId = id;
      selectedDevice = device;
      isActive = true;
      notifyListeners();
      await _startFpsMonitor();
    } catch (_) {
      _fpsTimer?.cancel();
      _fpsTimer = null;
      if (nativeStarted) {
        try {
          await bind.localUvcStop();
        } catch (e) {
          debugPrint('Failed to stop UVC after preview startup error: $e');
        }
      }
      if (_textureKey == key) {
        _textureKey = -1;
        textureId = -1;
        selectedDevice = null;
        isActive = false;
        if (!_disposed) notifyListeners();
      }
      if (textureCreated) {
        await Future.delayed(const Duration(milliseconds: 100));
        await _renderer.closeTexture(key);
      }
      onFpsChanged?.call(null);
      await onExitUvcMode?.call();
      rethrow;
    }
  }

  Future<void> _startFpsMonitor() async {
    _fpsTimer?.cancel();
    _lastFrameCount = await bind.localUvcFrameCount();
    _lastFpsSampleAt = DateTime.now();
    _fpsTimer = Timer.periodic(const Duration(seconds: 1), (_) {
      unawaited(_sampleFps());
    });
  }

  Future<void> _sampleFps() async {
    if (_samplingFps || !isActive || _disposed) return;
    _samplingFps = true;
    try {
      final frameCount = await bind.localUvcFrameCount();
      final now = DateTime.now();
      final previousAt = _lastFpsSampleAt;
      if (previousAt != null) {
        final elapsedMicros =
            now.difference(previousAt).inMicroseconds;
        if (elapsedMicros > 0) {
          final fps =
              (frameCount - _lastFrameCount) * 1000000 / elapsedMicros;
          onFpsChanged?.call(fps);
        }
      }
      _lastFrameCount = frameCount;
      _lastFpsSampleAt = now;
    } catch (e) {
      debugPrint('Failed to sample local UVC FPS: $e');
    } finally {
      _samplingFps = false;
    }
  }

  Future<void> _stopCapture({required bool exitUvcMode}) async {
    if (_textureKey < 0) return;

    _fpsTimer?.cancel();
    _fpsTimer = null;
    _lastFpsSampleAt = null;
    onFpsChanged?.call(null);

    final key = _textureKey;
    isActive = false;
    textureId = -1;
    selectedDevice = null;
    if (!_disposed) notifyListeners();

    try {
      await bind.localUvcStop();
    } finally {
      try {
        // Let Flutter detach the Texture widget before unregistering its native
        // texture, matching the lifetime guard used by RustDesk's own renderer.
        await Future.delayed(const Duration(milliseconds: 100));
        await _renderer.closeTexture(key);
      } finally {
        _textureKey = -1;
        if (exitUvcMode) {
          await onExitUvcMode?.call();
        }
      }
    }
  }

  Future<void> stop() async {
    await _stopCapture(exitUvcMode: true);
  }

  Future<void> disposePreview() async {
    if (_disposed) return;
    await stop();
    _disposed = true;
    super.dispose();
  }
}
