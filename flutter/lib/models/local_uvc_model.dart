import 'dart:async';
import 'dart:convert';

import 'package:flutter/foundation.dart';
import 'package:flutter_gpu_texture_renderer/flutter_gpu_texture_renderer.dart';
import 'package:flutter_hbb/common.dart';
import 'platform_model.dart';
import 'package:texture_rgba_renderer/texture_rgba_renderer.dart'
    if (dart.library.html) 'package:flutter_hbb/web/texture_rgba_renderer.dart';

class LocalUvcDevice {
  const LocalUvcDevice({
    required this.index,
    required this.id,
    required this.name,
    required this.width,
    required this.height,
  });

  final int index;
  final String id;
  final String name;
  final int width;
  final int height;

  factory LocalUvcDevice.fromJson(Map<String, dynamic> json) {
    return LocalUvcDevice(
      index: json['index'] as int,
      id: json['id'] as String? ?? '',
      name: json['name'] as String? ?? 'Video input',
      width: json['width'] as int? ?? 0,
      height: json['height'] as int? ?? 0,
    );
  }

  @override
  String toString() => '$name (${width}x$height)';
}

class LocalUvcFormat {
  const LocalUvcFormat({
    required this.width,
    required this.height,
    required this.fps,
    required this.pixelFormat,
  });

  final int width;
  final int height;
  final int fps;
  final String pixelFormat;

  String get key => '${width}x${height}@${fps}/$pixelFormat';
  String get label => '${width}×${height} · $fps FPS · $pixelFormat';

  factory LocalUvcFormat.fromJson(Map<String, dynamic> json) {
    return LocalUvcFormat(
      width: json['width'] as int,
      height: json['height'] as int,
      fps: json['fps'] as int,
      pixelFormat: json['pixel_format'] as String? ?? 'Unknown',
    );
  }
}

enum UvcColorMatrix {
  auto,
  bt601,
  bt709;

  String get key {
    switch (this) {
      case UvcColorMatrix.auto:
        return 'auto';
      case UvcColorMatrix.bt601:
        return 'bt601';
      case UvcColorMatrix.bt709:
        return 'bt709';
    }
  }

  String get label {
    switch (this) {
      case UvcColorMatrix.auto:
        return 'Auto (Media Foundation)';
      case UvcColorMatrix.bt601:
        return 'BT.601';
      case UvcColorMatrix.bt709:
        return 'BT.709';
    }
  }

  int get nativeValue {
    switch (this) {
      case UvcColorMatrix.auto:
        return -1;
      case UvcColorMatrix.bt601:
        return 0;
      case UvcColorMatrix.bt709:
        return 1;
    }
  }

  static UvcColorMatrix fromKey(Object? value) {
    for (final matrix in values) {
      if (matrix.key == value) return matrix;
    }
    return UvcColorMatrix.auto;
  }
}

enum UvcColorRange {
  auto,
  partial,
  full;

  String get key {
    switch (this) {
      case UvcColorRange.auto:
        return 'auto';
      case UvcColorRange.partial:
        return 'partial';
      case UvcColorRange.full:
        return 'full';
    }
  }

  String get label {
    switch (this) {
      case UvcColorRange.auto:
        return 'Auto (Media Foundation)';
      case UvcColorRange.partial:
        return 'Partial (16-235)';
      case UvcColorRange.full:
        return 'Full (0-255)';
    }
  }

  int get nativeValue {
    switch (this) {
      case UvcColorRange.auto:
        return -1;
      case UvcColorRange.partial:
        return 0;
      case UvcColorRange.full:
        return 1;
    }
  }

  static UvcColorRange fromKey(Object? value) {
    for (final range in values) {
      if (range.key == value) return range;
    }
    return UvcColorRange.auto;
  }
}

class LocalUvcPreviewModel extends ChangeNotifier {
  LocalUvcPreviewModel({
    required this.sessionId,
    this.loadPreference,
    this.savePreference,
    this.onEnterUvcMode,
    this.onExitUvcMode,
    this.onFpsChanged,
  });

  final SessionID sessionId;
  final Future<String> Function()? loadPreference;
  final Future<void> Function(String)? savePreference;
  final Future<void> Function()? onEnterUvcMode;
  final Future<void> Function()? onExitUvcMode;
  final ValueChanged<double?>? onFpsChanged;

  final TextureRgbaRenderer _renderer = TextureRgbaRenderer();
  final FlutterGpuTextureRenderer _gpuRenderer = FlutterGpuTextureRenderer();

  List<LocalUvcDevice> devices = [];
  List<LocalUvcFormat> formats = [];
  LocalUvcDevice? selectedDevice;
  LocalUvcFormat? selectedFormat;
  UvcColorMatrix colorMatrix = UvcColorMatrix.auto;
  UvcColorRange colorRange = UvcColorRange.auto;
  bool preferHardwareAcceleration = true;
  bool isLoadingFormats = false;
  int textureId = -1;
  int _textureKey = -1;
  int _gpuTextureId = -1;
  bool isActive = false;
  bool _disposed = false;

  bool get canConfigureColorSettings =>
      isWindows &&
      preferHardwareAcceleration &&
      (!isActive || _gpuTextureId >= 0);

  bool _isSameDevice(LocalUvcDevice? a, LocalUvcDevice b) {
    if (a == null) return false;
    if (a.id.isNotEmpty && b.id.isNotEmpty) return a.id == b.id;
    return a.index == b.index;
  }
  bool _samplingFps = false;
  int _lastFrameCount = 0;
  DateTime? _lastFpsSampleAt;
  Timer? _fpsTimer;
  Timer? _deviceMonitorTimer;
  bool _refreshingDevices = false;
  bool _resumeAfterDisconnect = false;
  String _preferredDeviceId = '';
  String _preferredDeviceName = '';
  String? _preferredFormatKey;

  bool _restored = false;
  Future<void> restorePreference() async {
    if (_restored || _disposed) return;
    _restored = true;
    try {
      final raw = await loadPreference?.call();
      if (raw == null || raw.isEmpty) { await refresh(); return; }
      final saved = jsonDecode(raw) as Map<String, dynamic>;
      colorMatrix = UvcColorMatrix.fromKey(saved['color_matrix']);
      colorRange = UvcColorRange.fromKey(saved['color_range']);
      // Preserve the current D3D11-first behavior for existing preferences.
      preferHardwareAcceleration =
          saved['prefer_hardware_acceleration'] != false;
      await refresh();
      final savedId = saved['device_id'] as String?;
      var matches = savedId == null || savedId.isEmpty
          ? <LocalUvcDevice>[]
          : devices.where((d) => d.id == savedId).toList();
      // Older saved preferences did not include a device ID. Fall back only
      // when the display name identifies exactly one enumerated device.
      if (matches.length != 1) {
        matches = devices.where((d) => d.name == saved['device']).toList();
      }
      if (matches.length != 1 || _disposed) return;
      await selectDevice(matches.single);
      final modes = formats.where((f) => f.key == saved['format']).toList();
      if (modes.length != 1 || _disposed) return;
      selectedFormat = modes.single;
      notifyListeners();
      if (saved['enabled'] == true) await start(matches.single, format: modes.single);
    } catch (e) {
      debugPrint('Failed to restore UVC preference: $e');
    }
  }

  Future<void> _savePreference(bool enabled) async {
    final device = selectedDevice;
    final format = selectedFormat;
    final deviceId = device?.id ?? _preferredDeviceId;
    final deviceName = device?.name ?? _preferredDeviceName;
    final formatKey = format?.key ?? _preferredFormatKey;
    if ((deviceId.isEmpty && deviceName.isEmpty) || formatKey == null) return;
    try {
      await savePreference?.call(jsonEncode({
        'enabled': enabled,
        'device_id': deviceId,
        'device': deviceName,
        'format': formatKey,
        'color_matrix': colorMatrix.key,
        'color_range': colorRange.key,
        'prefer_hardware_acceleration': preferHardwareAcceleration,
      }));
    } catch (e) {
      debugPrint('Failed to save UVC preference: $e');
    }
  }

  Future<void> refresh() async {
    if (_disposed || _refreshingDevices) return;
    _refreshingDevices = true;
    try {
      final previousDevice = selectedDevice;
      final previousDeviceId = previousDevice?.id ?? '';
      final previousIndex = previousDevice?.index;
      final previousFormatKey = selectedFormat?.key;
      try {
        final raw = await bind.localUvcList();
        final values = jsonDecode(raw) as List<dynamic>;
        devices = values
            .map((value) =>
                LocalUvcDevice.fromJson(value as Map<String, dynamic>))
            .toList(growable: false);
      } catch (e) {
        debugPrint('Failed to enumerate local UVC devices: $e');
        if (!_disposed) notifyListeners();
        return;
      }
      if (_disposed) return;

      LocalUvcDevice? nextDevice;
      if (previousDevice != null) {
        // Windows Media Foundation IDs identify the physical device across
        // enumeration changes. Never treat a different camera at the same
        // index as the selected device after unplug/reorder.
        for (final device in devices) {
          final matches = previousDeviceId.isNotEmpty
              ? device.id == previousDeviceId
              : device.index == previousIndex;
          if (matches) {
            nextDevice = device;
            break;
          }
        }
        if (nextDevice == null) {
          if (isActive) {
            await _stopCapture(
              exitUvcMode: true,
              keepDeviceMonitor: _resumeAfterDisconnect,
            );
          }
          selectedDevice = null;
          selectedFormat = null;
          formats = [];
          if (!_disposed) notifyListeners();
          return;
        }
      } else if (_resumeAfterDisconnect) {
        final matches = devices.where((device) {
          if (_preferredDeviceId.isNotEmpty) {
            return device.id == _preferredDeviceId;
          }
          return _preferredDeviceName.isNotEmpty &&
              device.name == _preferredDeviceName;
        }).toList();
        // Fall back to a display name only when it uniquely identifies the
        // device. Never silently switch to a different camera.
        if (matches.length == 1) {
          nextDevice = matches.single;
        } else {
          if (!_disposed) notifyListeners();
          return;
        }
      } else {
        nextDevice = devices.isEmpty ? null : devices.first;
      }

      if (nextDevice == null) {
        if (isActive) await _stopCapture(exitUvcMode: true);
        selectedDevice = null;
        selectedFormat = null;
        formats = [];
        if (!_disposed) notifyListeners();
        return;
      }

      final sameDevice = previousDevice != null &&
          (previousDeviceId.isNotEmpty
              ? nextDevice.id == previousDeviceId
              : nextDevice.index == previousIndex);
      selectedDevice = nextDevice;

      // Device polling is intentionally lightweight while streaming: querying
      // supported modes can reopen the camera backend and disturb capture.
      if (isActive && sameDevice) {
        if (!_disposed) notifyListeners();
        return;
      }

      try {
        await _loadFormats(
          nextDevice,
          preserveKey: sameDevice
              ? previousFormatKey
              : (_resumeAfterDisconnect ? _preferredFormatKey : null),
        );
      } catch (e) {
        debugPrint('Failed to enumerate UVC modes: $e');
        if (!sameDevice) {
          selectedDevice = null;
          selectedFormat = null;
          formats = [];
        }
      }
      final isPreferredDevice = _preferredDeviceId.isNotEmpty
          ? nextDevice.id == _preferredDeviceId
          : (_preferredDeviceName.isNotEmpty &&
              nextDevice.name == _preferredDeviceName &&
              devices.where((device) =>
                  device.name == _preferredDeviceName).length == 1);
      if (_resumeAfterDisconnect && !isActive && isPreferredDevice) {
        final format = selectedFormat;
        if (format != null) {
          await start(nextDevice, format: format);
        }
      }
      if (isActive &&
          (selectedFormat == null ||
              !sameDevice ||
              selectedFormat!.key != previousFormatKey)) {
        if (selectedFormat == null) {
          await _stopCapture(exitUvcMode: true);
        } else {
          await start(nextDevice, format: selectedFormat);
        }
      }
      if (!_disposed) notifyListeners();
    } finally {
      _refreshingDevices = false;
    }
  }

  Future<void> _loadFormats(
    LocalUvcDevice device, {
    String? preserveKey,
  }) async {
    isLoadingFormats = true;
    if (!_disposed) notifyListeners();
    try {
      final raw = await bind.localUvcFormats(
        index: device.index,
        stableId: device.id,
      );
      final values = jsonDecode(raw) as List<dynamic>;
      formats = values
          .map((value) =>
              LocalUvcFormat.fromJson(value as Map<String, dynamic>))
          .toList(growable: true)
        ..sort(_compareFormats);
      LocalUvcFormat? preferred;
      if (preserveKey != null) {
        for (final format in formats) {
          if (format.key == preserveKey) {
            preferred = format;
            break;
          }
        }
      }
      selectedFormat = preferred ?? _choosePreferredFormat(formats);
    } finally {
      isLoadingFormats = false;
      if (!_disposed) notifyListeners();
    }
  }

  int _formatRank(LocalUvcFormat format) {
    if (format.width == 1920 &&
        format.height == 1080 &&
        format.fps == 60) {
      return 0;
    }
    if (format.width == 1920 && format.height == 1080) return 1;
    if (format.width <= 1920 &&
        format.height <= 1080 &&
        format.fps >= 60) {
      return 2;
    }
    if (format.width <= 1920 && format.height <= 1080) return 3;
    return 4;
  }

  int _compareFormats(LocalUvcFormat a, LocalUvcFormat b) {
    var result = _formatRank(a).compareTo(_formatRank(b));
    if (result != 0) return result;
    result = b.fps.compareTo(a.fps);
    if (result != 0) return result;
    result = (b.width * b.height).compareTo(a.width * a.height);
    if (result != 0) return result;
    // Prefer uncompressed camera formats for the Windows GPU UVC path.
    // CM540 exposes YUY2 at 1080p60 and NV12 at higher-bandwidth modes.
    // Nokhwa names the UVC YUY2 subtype "YUYV".
    int pixelFormatRank(String format) {
      switch (format.toUpperCase()) {
        case 'YUYV':
        case 'YUY2':
          return 0;
        case 'NV12':
          return 1;
        case 'MJPEG':
          return 2;
        case 'RAWRGB':
          return 3;
        default:
          return 4;
      }
    }

    return pixelFormatRank(a.pixelFormat)
        .compareTo(pixelFormatRank(b.pixelFormat));
  }

  LocalUvcFormat? _choosePreferredFormat(List<LocalUvcFormat> available) {
    if (available.isEmpty) return null;
    final sorted = List<LocalUvcFormat>.of(available)..sort(_compareFormats);
    return sorted.first;
  }

  Future<void> selectDevice(LocalUvcDevice device) async {
    if (_disposed) return;
    final sameDevice = _isSameDevice(selectedDevice, device);
    if (sameDevice && formats.isNotEmpty) return;
    final wasActive = isActive;
    final previousDevice = selectedDevice;
    final previousFormat = selectedFormat;
    final previousFormats = formats;
    final previousFormatKey = sameDevice ? selectedFormat?.key : null;
    selectedDevice = device;
    selectedFormat = null;
    formats = [];
    notifyListeners();
    try {
      await _loadFormats(device, preserveKey: previousFormatKey);
    } catch (_) {
      selectedDevice = previousDevice;
      selectedFormat = previousFormat;
      formats = previousFormats;
      notifyListeners();
      rethrow;
    }
    if (wasActive && selectedFormat != null) {
      await start(device, format: selectedFormat);
    }
  }

  Future<void> selectFormat(LocalUvcFormat format) async {
    if (_disposed) return;
    selectedFormat = format;
    notifyListeners();
    final device = selectedDevice;
    if (isActive && device != null) {
      await start(device, format: format);
    }
  }

  Future<void> selectColorMatrix(UvcColorMatrix matrix) async {
    if (_disposed || matrix == colorMatrix) return;
    final previous = colorMatrix;
    final wasActive = isActive;
    colorMatrix = matrix;
    notifyListeners();

    try {
      if (wasActive && selectedDevice != null && selectedFormat != null) {
        await start(selectedDevice!, format: selectedFormat);
      } else {
        await _savePreference(false);
      }
    } catch (_) {
      colorMatrix = previous;
      notifyListeners();
      await _savePreference(false);
      rethrow;
    }
  }

  Future<void> selectColorRange(UvcColorRange range) async {
    if (_disposed || range == colorRange) return;
    final previous = colorRange;
    final wasActive = isActive;
    colorRange = range;
    notifyListeners();

    try {
      if (wasActive && selectedDevice != null && selectedFormat != null) {
        await start(selectedDevice!, format: selectedFormat);
      } else {
        await _savePreference(false);
      }
    } catch (_) {
      colorRange = previous;
      notifyListeners();
      await _savePreference(false);
      rethrow;
    }
  }

  Future<void> selectPreferHardwareAcceleration(bool prefer) async {
    if (_disposed || prefer == preferHardwareAcceleration) return;
    final previous = preferHardwareAcceleration;
    final wasActive = isActive;
    preferHardwareAcceleration = prefer;
    notifyListeners();

    try {
      if (wasActive && selectedDevice != null && selectedFormat != null) {
        await start(selectedDevice!, format: selectedFormat);
      } else {
        await _savePreference(false);
      }
    } catch (_) {
      preferHardwareAcceleration = previous;
      notifyListeners();
      await _savePreference(false);
      rethrow;
    }
  }

  Future<void> start(
    LocalUvcDevice device, {
    LocalUvcFormat? format,
  }) async {
    if (_disposed) throw StateError('UVC preview has already been disposed');

    final chosenFormat = format ??
        (_isSameDevice(selectedDevice, device) ? selectedFormat : null);
    if (chosenFormat == null) {
      throw StateError('Select a supported UVC resolution and frame rate first');
    }

    // Keep the remote quality override in place when switching devices or modes.
    final hadCapture = _textureKey >= 0 || _gpuTextureId >= 0;
    if (hadCapture) {
      await _stopCapture(exitUvcMode: true);
    }

    var key = -1;
    var gpuId = -1;
    var textureCreated = false;
    var nativeStarted = false;
    var activeTextureId = -1;
    try {
      // Prefer the existing RustDesk D3D11 texture renderer on Windows. The
      // native backend attempts MF DXGI surfaces first, then YUY2/NV12 GPU
      // upload. Any startup failure falls back to the stable RGBA path below.
      if (isWindows && preferHardwareAcceleration) {
        // Do not gate this attempt on mainHasGpuTextureRender(): that capability
        // flag can be false even when the D3D11 texture plugin is available.
        // registerTexture/output are the authoritative runtime checks; failures
        // are caught below and retain the stable RGBA fallback.
        final gpuCapability = bind.mainHasGpuTextureRender();
        debugPrint(
          '[UVC-GPU] Attempting D3D11 renderer; '
          'mainHasGpuTextureRender=$gpuCapability',
        );
        try {
          gpuId = await _gpuRenderer.registerTexture() ?? -1;
          if (gpuId >= 0) {
            final output = await _gpuRenderer.output(gpuId);
            if (output != null && output > 0) {
              final gpuError = await bind.localUvcStartWithFormat(
                index: device.index,
                cameraSymbolicLink: device.id,
                width: chosenFormat.width,
                height: chosenFormat.height,
                fps: chosenFormat.fps,
                pixelFormat: 'gpu:${chosenFormat.pixelFormat}',
                colorMatrix: colorMatrix.nativeValue,
                colorRange: colorRange.nativeValue,
                texturePtr: output,
                owner: sessionId,
              );
              if (gpuError.isEmpty) {
                debugPrint(
                  '[UVC-GPU] Native D3D11 capture started: '
                  '${chosenFormat.width}x${chosenFormat.height}@${chosenFormat.fps}',
                );
                nativeStarted = true;
                activeTextureId = gpuId;
                _gpuTextureId = gpuId;
              } else {
                throw StateError(gpuError);
              }
            } else {
              throw StateError('Failed to get the UVC D3D11 output pointer');
            }
          }
        } catch (e) {
          debugPrint('[UVC-GPU] D3D11 unavailable; falling back to RGBA: $e');
          if (gpuId >= 0) {
            try {
              await _gpuRenderer.unregisterTexture(gpuId);
            } catch (cleanupError) {
              debugPrint('Failed to release unused UVC GPU texture: $cleanupError');
            }
            gpuId = -1;
          }
        }
      }

      if (!nativeStarted) {
        key = bind.getNextTextureKey();
        final id = await _renderer.createTexture(key);
        if (id < 0) {
          throw StateError('Failed to create the UVC preview texture');
        }
        textureCreated = true;

        final ptr = await _renderer.getTexturePtr(key);
        if (ptr <= 0) {
          throw StateError('Failed to get the UVC preview texture pointer');
        }
        final error = await bind.localUvcStartWithFormat(
          index: device.index,
          cameraSymbolicLink: device.id,
          width: chosenFormat.width,
          height: chosenFormat.height,
          fps: chosenFormat.fps,
          pixelFormat: chosenFormat.pixelFormat,
          colorMatrix: colorMatrix.nativeValue,
          colorRange: colorRange.nativeValue,
          texturePtr: ptr,
          owner: sessionId,
        );
        if (error.isNotEmpty) throw StateError(error);
        nativeStarted = true;
        activeTextureId = id;
        _textureKey = key;
      }

      textureId = activeTextureId;
      selectedDevice = device;
      selectedFormat = chosenFormat;
      _preferredDeviceId = device.id;
      _preferredDeviceName = device.name;
      _preferredFormatKey = chosenFormat.key;
      _resumeAfterDisconnect = true;
      isActive = true;
      notifyListeners();
      await onEnterUvcMode?.call();
      await _savePreference(true);
      await _startFpsMonitor();
      _startDeviceMonitor();
    } catch (_) {
      _fpsTimer?.cancel();
      _fpsTimer = null;
      if (nativeStarted) {
        try {
          await bind.localUvcStopForSession(sessionId: sessionId);
        } catch (e) {
          debugPrint('Failed to stop UVC after preview startup error: $e');
        }
      }
      if (_textureKey == key) {
        _textureKey = -1;
      }
      if (_gpuTextureId == gpuId) {
        _gpuTextureId = -1;
      }
      textureId = -1;
      selectedDevice = device;
      selectedFormat = chosenFormat;
      isActive = false;
      if (!_disposed) notifyListeners();
      if (textureCreated && key >= 0) {
        await Future.delayed(const Duration(milliseconds: 100));
        await _renderer.closeTexture(key);
      }
      if (gpuId >= 0) {
        await Future.delayed(const Duration(milliseconds: 100));
        await _gpuRenderer.unregisterTexture(gpuId);
      }
      onFpsChanged?.call(null);
      await onExitUvcMode?.call();
      rethrow;
    }
  }

  void _startDeviceMonitor() {
    _deviceMonitorTimer?.cancel();
    _deviceMonitorTimer = Timer.periodic(const Duration(seconds: 3), (_) {
      if (!_disposed &&
          (_resumeAfterDisconnect || isActive) &&
          !_refreshingDevices) {
        unawaited(refresh());
      }
    });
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
      final workerRunning =
          await bind.localUvcIsRunning(sessionId: sessionId);
      if (!workerRunning) {
        debugPrint('Local UVC capture worker exited; releasing its texture');
        // Keep the device monitor active so refresh() can re-open the same
        // preferred camera after a transient SourceReader/device failure.
        await _stopCapture(
          exitUvcMode: true,
          keepDeviceMonitor: true,
        );
        return;
      }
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

  Future<void> _stopCapture({
    required bool exitUvcMode,
    bool keepDeviceMonitor = false,
  }) async {
    if (_textureKey < 0 && _gpuTextureId < 0) return;

    if (!keepDeviceMonitor) {
      _deviceMonitorTimer?.cancel();
      _deviceMonitorTimer = null;
    }
    _fpsTimer?.cancel();
    _fpsTimer = null;
    _lastFpsSampleAt = null;
    onFpsChanged?.call(null);

    if (exitUvcMode) await onExitUvcMode?.call();
    final key = _textureKey;
    final gpuId = _gpuTextureId;
    isActive = false;
    textureId = -1;
    if (!_disposed) notifyListeners();

    try {
      await bind.localUvcStopForSession(sessionId: sessionId);
    } finally {
      try {
        // Let Flutter detach the Texture widget before unregistering its native
        // texture, matching the lifetime guard used by RustDesk's own renderer.
        await Future.delayed(const Duration(milliseconds: 100));
        if (key >= 0) {
          await _renderer.closeTexture(key);
        }
        if (gpuId >= 0) {
          await _gpuRenderer.unregisterTexture(gpuId);
        }
      } finally {
        _textureKey = -1;
        _gpuTextureId = -1;
      }
    }
  }

  Future<void> stop() async {
    _resumeAfterDisconnect = false;
    _deviceMonitorTimer?.cancel();
    _deviceMonitorTimer = null;
    await _stopCapture(exitUvcMode: true);
    await _savePreference(false);
    _preferredDeviceId = '';
    _preferredDeviceName = '';
    _preferredFormatKey = null;
  }

  Future<void> disposePreview() async {
    if (_disposed) return;
    _resumeAfterDisconnect = false;
    _preferredDeviceId = '';
    _preferredDeviceName = '';
    _preferredFormatKey = null;
    _deviceMonitorTimer?.cancel();
    _deviceMonitorTimer = null;
    await _stopCapture(exitUvcMode: true);
    _disposed = true;
    super.dispose();
  }
}
