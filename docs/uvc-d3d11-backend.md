# Windows UVC D3D11 Capture Backend

## Goal

Replace the Windows local-UVC preview's CPU RGBA decode/upload path with a native Media Foundation + D3D11 path where supported, while preserving the existing Nokhwa/RGBA implementation as a compatibility fallback. Do not modify either Flutter texture plugin.

The baseline is commit 423721379b5baa16b7aa245b5b653f8f37704632 (the #26-era RGBA upload path). Work stays isolated on feature/uvc-d3d11-capture.

## CM540 known modes

Device: UGREEN 80687 / CM540, VID_2B89 PID_0687, USB 3.0 SuperSpeed, UVC 1.10.

Known SuperSpeed modes from the prior descriptor investigation:

| Resolution | FPS | Native format |
|---|---:|---|
| 3840x2160 | 30 | NV12 |
| 2560x1440 | 60 | NV12 |
| 1920x1080 | 120 | NV12 |
| 1920x1080 | 60 | P010 / YUY2 |
| 1280x720 | 60 | NV12 / P010 / YUY2 |

The runtime must still enumerate and validate the actual negotiated media type. These known modes guide preference; they must not be hard-coded as the only supported modes.

## Color controls

The CM540 USB descriptor dump contains UVC VS Color Matching Descriptors with
`bColorPrimaries=0x01`, `bTransferCharacteristics=0x01`, and
`bMatrixCoefficients=0x01` (BT.709) for its uncompressed formats, including
YUY2 and NV12. This is the device's declared colorimetry; it is not proof that
every delivered payload is encoded according to that declaration.

The 1920x1080@60 YUY2 screenshot comparison is consistent with a BT.601-like
payload being decoded as BT.709 (approximately RGB 221,1,1 becoming RGB
240,22,0, close to the observed UVC RGB 237,22,2). Keep this as an observed
mode-specific discrepancy, not a device-wide truth or a reason to hard-code a
VID/PID exception.

The Windows UVC toolbar menu exposes three controls:

- **Color Space**
  - **Auto**: use BT.601/BT.709 from `MF_MT_YUV_MATRIX`. Media Foundation
    defines an explicit `Unknown` value as BT.709; missing or unsupported
    values also use the deterministic BT.709 fallback.
  - **BT.601** and **BT.709**: explicitly select the D3D11 Video Processor
    YCbCr matrix.
- **Color Range**
  - **Auto**: use recognized 16-235/0-255 values from
    `MF_MT_VIDEO_NOMINAL_RANGE`; retain undefined range when the attribute is
    missing or contains an unsupported value.
  - **Partial**: explicitly select the 16-235 nominal range.
  - **Full**: explicitly select the 0-255 nominal range.
- **Prefer hardware acceleration (D3D11)**: enabled by default. When enabled,
  attempt the D3D11 direct-surface/GPU-upload path first and retain the existing
  Nokhwa/RGBA fallback on failure. When disabled, skip the D3D11 attempt and
  use the Nokhwa/RGBA path directly.

The matrix and range overrides apply to the Windows D3D11 GPU conversion path.
The Nokhwa/RGBA compatibility fallback retains its own decoder behavior.
The hardware preference controls GPU video processing versus the existing
software path; it is not the remote H.264/H.265 hardware-codec setting and does
not add compressed-stream UVC hardware decoding. All three settings are
persisted with the local UVC preference, and changing them while preview is
active restarts only the local UVC capture. No device-specific matrix override
is compiled into the native backend.

## Runtime selection policy

For the selected resolution, frame rate, and pixel format, the D3D11 path must honor the exact selected subtype:

1. **MF D3D11 surface path**: for a selected YUYV/YUY2 or NV12 mode, create a D3D11 device on the same adapter as Flutter's GPU texture renderer; provide an IMFDXGIDeviceManager to the Source Reader; request that exact native media type; accept this path only when the returned sample actually exposes an IMFDXGIBuffer / ID3D11Texture2D and it can be consumed by the D3D11 video processor.
2. **Selected-format CPU-sample → GPU upload**: if the direct surface is unavailable, upload a CPU-backed sample of the same selected YUY2 or NV12 subtype and convert it on the GPU.
3. **Existing CPU fallback**: selected MJPEG, RAWRGB, unsupported formats, or any D3D11 initialization/negotiation/sample/conversion failure use the existing Nokhwa/RGBA path.

Never silently substitute NV12 for a selected YUYV/YUY2 mode or vice versa. The D3D11 backend currently supports only YUYV/YUY2 and NV12 input; other enumerated formats remain available through the existing CPU/RGBA backend.

P010 is not preferred in the first implementation. It may be added later as an explicit 10-bit GPU input path after the YUY2/NV12 paths are stable. Never silently treat P010 as NV12.

## Important format boundary

The existing FlutterGpuTextureRenderer D3D11 output advertises kFlutterDesktopPixelFormatBGRA8888 and copies the supplied texture resource into its shared output texture. Therefore the texture passed to FlutterGpuTextureRendererPluginCApiSetTexture must already be a BGRA8 output texture of the expected dimensions.

A raw NV12 or YUY2 capture texture must not be passed directly to that API. The capture backend must first convert it to BGRA8 on the GPU, preferably with the D3D11 video processor (and a shader fallback only if needed).

## Architecture

### Capture backend

A Windows-only native backend owns:

- Media Foundation startup/shutdown and camera source lifetime.
- Device enumeration by the same stable symbolic-link identity used by the UI.
- D3D11 device creation on Flutter renderer's adapter LUID.
- IMFDXGIDeviceManager and Source Reader setup.
- Exact media-type negotiation (subtype, frame size, frame rate).
- D3D11 direct-surface sample detection.
- CPU sample fallback for YUY2/NV12.
- D3D11 input textures and video-processor conversion to BGRA8.
- **One BGRA output texture, one Video Processor output view, and one D3D11 event query.** The frame is handed to Flutter immediately after VideoProcessorBlt is queued. SetTexture queues CopyResource after the blit on the same immediate context and flushes it. The event query protects the input sample/input texture lifetime; while it is pending, uvc_d3d11_read polls and returns immediately instead of reading another MF sample. This keeps the output resource ordered without a producer output ring.
- **One lazily allocated CPU-upload input texture** for YUY2/NV12 fallback. It is not overwritten until the event query after VideoProcessorBlt completes. Direct DXGI samples and their input views are retained for the same interval.
- Latest-frame semantics; no unbounded frame queue.
### Flutter output

Reuse the existing flutter_gpu_texture_renderer plugin and its C API. The Dart UVC model must own both texture types during migration:

- GPU output/texture ID for D3D11 modes.
- Existing RGBA output/texture ID for CPU fallback.

The native start result must identify the active render path so Flutter displays the matching texture ID. Stop must halt capture before unregistering either texture.

### Rust frame / recording integration

Normal preview must not read GPU frames back to CPU. Screenshot and recording are opt-in and may request a one-shot D3D11 staging readback to BGRA/RGBA. This keeps the normal 1080p60 path free of per-frame CPU readback while preserving existing screenshot/recording behavior.

### Resource and thread rules

- One capture thread owns the MF Source Reader and its sample lifetime.
- One D3D11 immediate context is used from that owner thread, or all access is serialized explicitly.
- After VideoProcessorBlt, the capture thread ends one D3D11 event query and flushes the command stream, then immediately hands the BGRA texture to Flutter. The renderer queues CopyResource after the blit on the same immediate context. The capture thread does not block waiting for GPU completion. On subsequent calls, while the query is pending, uvc_d3d11_read polls and returns immediately; it must not enter the blocking IMFSourceReader::ReadSample path until the query completes.
- The Direct DXGI sample and its input view remain owned by the capture state until that query completes. For CPU-backed samples, the single upload input texture and its input view are not reused until the same query completes.
- The SetTexture call happens before the query is observed complete. It queues and flushes CopyResource on the same immediate context after VideoProcessorBlt. Only after the query completes does the capture thread read/submit the next sample; the next VideoProcessorBlt is therefore ordered after the prior source copy. Keep these operations on the same capture thread and device context.
- The SetTexture FFI binding does not report when Flutter has finished sampling the plugin-owned shared output texture. That remains a separate consumer-side lifetime from the UVC source texture. The source BGRA texture is safe to reuse after the plugin has queued and flushed its CopyResource on the same immediate context; the next VideoProcessorBlt is ordered after that copy. This does not prove that the plugin-owned shared output texture itself is safe to overwrite during Flutter rendering. Its release callback currently exposes no usable fence to this capture code. SetMultithreadProtected protects only this capture device's immediate context; it is not a cross-device synchronization primitive. Do not modify the independent texture plugin.
- Recreate input/output textures when width, height, or subtype changes.
- Handle device removal, camera unplug, failed ReadSample, and failed video-processor conversion by stopping cleanly and reporting a useful error.
- Release MF samples, buffers, source reader, media source, video processor views, textures, context, device manager, and D3D11 device in reverse ownership order.
- Do not modify the independent RGBA or GPU texture plugin repositories.

### Design comparison with #48

- #48 already used a single BGRA output texture and one CPU-upload input texture, and handed the texture to Flutter immediately after VideoProcessorBlt. It had no event-query fence to retain Direct DXGI samples or protect the reusable CPU input texture until GPU completion.
- The current implementation keeps the important later lifetime fix: Direct DXGI samples and input views remain alive until the GPU event query completes. CPU-upload input resources are likewise not overwritten while the Video Processor is using them. The query does not delay display handoff; it only gates reuse of those input resources.
- The previous seven-output ring was added because the query appeared to take as long as 63 ms. That measurement was polluted by the old loop: when a query was still pending, the code continued into blocking ReadSample, so the next query poll could be delayed until the next camera frame arrived. The single-output implementation now returns immediately while pending and polls at the caller's short retry interval. Query latency will therefore measure GPU completion much more closely.
- This is intentionally not a blind rollback to #48: it restores the single-output resource model while retaining GPU completion protection and non-blocking query polling.
## Diagnostics

At startup log:

- selected camera symbolic link / friendly name;
- requested pixel format and exact negotiated subtype, dimensions and frame rate;
- Flutter adapter LUID and selected D3D11 adapter;
- whether the sample is an actual DXGI surface;
- selected mode: D3D11_DIRECT, GPU_UPLOAD_YUY2, GPU_UPLOAD_NV12, or CPU_RGBA_FALLBACK;
- raw `MF_MT_YUV_MATRIX` / `MF_MT_VIDEO_NOMINAL_RANGE` HRESULTs and values;
- resolved Video Processor input matrix/range, override/metadata/fallback source, and output RGB range;
- video-processor format support and every fallback reason;
- runtime submitted FPS, native read/poll duration, and Flutter texture submission duration.

## Acceptance criteria

1. Existing #26 CPU fallback still works, including audio, keyboard/mouse behavior, screenshots, and recording.
2. On CM540 1920x1080@60 YUY2, the runtime prefers D3D11 direct surface when actually available; otherwise GPU-upload YUY2.
3. On CM540 3840x2160@30, 2560x1440@60 and 1920x1080@120, NV12 is handled by the GPU path when direct surfaces are unavailable.
4. No CPU readback occurs per frame during ordinary preview.
5. Texture submitted to Flutter GPU renderer is BGRA8, not raw YUY2/NV12/P010.
6. Device removal/unplug and format changes do not leak resources or leave a stale Flutter texture.
7. Runtime diagnostics make the selected path and fallback reason unambiguous.
8. Windows x64 portable CI build passes before hardware testing.


### Original remote-video presentation comparison

The original Windows remote H.265/VRAM decode path reaches the same GPU texture renderer: the decoder returns a D3D11 texture, `VideoRenderer::on_texture` calls `FlutterGpuTextureRendererPluginCApiSetTexture`, and the plugin calls `CopyResource` followed by `MarkTextureFrameAvailable`. The local UVC path calls the same C API directly after VideoProcessorBlt.

The original server-side Windows monitor capture is materially different from UVC input. RustDesk's DXGI capturer calls `IDXGIOutputDuplication::AcquireNextFrame` with a timeout derived from `VideoQoS::spf()`, then accepts a frame only when `AccumulatedFrames > 0` and `LastPresentTime != 0`. In the VRAM path it passes the acquired D3D11 desktop texture onward to the encoder. This is driven by completed desktop-present updates; it is not a manual `WaitForVBlank` or an application `Present(syncInterval)` call. The remote capture rate is also adaptive: `VideoQoS` defines 30 FPS as its normal base, 15 FPS as its initial rate, and adapts up to 120 FPS according to connection feedback. The local UVC path instead receives Media Foundation samples on the capture device's fixed stream clock (the tested CM540 mode is 1920x1080@60), which is not guaranteed to be phase-locked to either the source monitor scanout or Flutter's display refresh. A 60 FPS UVC producer can therefore update the shared texture about twice as often as the original remote path's base rate, increasing the chance of overlapping Flutter texture reads.

Neither the original nor UVC texture handoff creates a DXGI swap chain or calls `IDXGISwapChain::Present`; there is no application-owned `SyncInterval` to set in this texture path. Flutter's texture registrar/engine and the Windows compositor own final frame presentation and display-vsync scheduling. A manual `WaitForVBlank` in the UVC capture thread would not reproduce the original Desktop Duplication timing and is not added without evidence that the displayed texture update phase is the cause.

The GPU texture renderer plugin exposes a release callback around its shared texture, but its current implementation only records a `rendering_` flag and logs if a new copy arrives while that flag is true; it does not block or provide a release fence to the caller. The original client path shares this plugin behavior, so the fact that remote video does not visibly tear does not prove that a VSync wait is missing in UVC. The important upstream difference is Desktop Duplication's present-driven complete desktop frames versus Media Foundation's capture-device-clock samples. Do not modify the third-party renderer; diagnose whether the tear is already present in the UVC sample before changing display synchronization.

A decisive hardware check is to use the normal session screenshot action while the live preview visibly tears. The session screenshot handler first routes to the active local UVC capture, which reads the latest BGRA output texture back through the staging path before Flutter presents it. If the saved frame contains the same horizontal split, it is already present before Flutter texture presentation (most likely in the HDMI/capture-card input or sample conversion). If the saved frame is clean while the live texture tears, investigate the Flutter shared-texture consumer lifetime and frame scheduling instead.
