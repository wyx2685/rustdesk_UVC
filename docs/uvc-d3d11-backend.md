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

## Runtime selection policy

For the selected resolution and frame rate, choose the best working path in this order:

1. **MF D3D11 surface path**: create a D3D11 device on the same adapter as Flutter's GPU texture renderer; provide an IMFDXGIDeviceManager to the Source Reader; request the native YUY2/NV12 media type; accept this path only when the returned sample actually exposes an IMFDXGIBuffer / ID3D11Texture2D and it can be consumed by the D3D11 video processor.
2. **YUY2 CPU-sample → GPU upload**: request the exact YUY2 mode, copy the locked MF sample into a D3D11 YUY2 input texture, then convert on GPU.
3. **NV12 CPU-sample → GPU upload**: request the exact NV12 mode, upload to a D3D11 NV12 input texture, then convert on GPU.
4. **Existing CPU fallback**: retain Nokhwa's existing MJPEG/YUYV/NV12-to-RGBA path and PixelBuffer renderer if GPU initialization, format negotiation, sample access, video-processor conversion, or output submission fails.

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
- A seven-slot BGRA output ring with one producer-completion event query per slot. The capture thread polls queries without waiting per frame and hands Flutter only completed textures. The seven slots cover the observed 1080p60 producer-query latency (up to 63 ms) plus capture-read scheduling margin. There is no extra two-submission consumer delay: after a query completes, the capture thread synchronously calls Flutter's SetTexture; the existing renderer queues CopyResource on the same D3D11 immediate context and flushes before returning. The next VideoProcessorBlt is issued after that call, so same-context command ordering protects the reused source texture.
- CPU-backed YUY2/NV12 samples use one upload input texture per output slot, so asynchronous VideoProcessorBlt work never reads from an input texture being overwritten by the next frame.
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
- After `VideoProcessorBlt`, the capture thread ends a per-slot D3D11 event query and flushes the command stream, but does not block waiting for completion. It polls pending slots on subsequent reads and returns only a texture whose query has completed. If all slots are busy, it drops the incoming sample rather than blocking or building an unbounded queue.
- Direct DXGI samples and their input views remain owned by the output slot until that slot's query completes. CPU-upload input textures are also slot-local and are not overwritten while their query is pending.
- Once a completed output is handed to Flutter, the capture thread calls the GPU renderer synchronously before reading/submitting the next sample. Its `CopyResource` is queued and flushed on the same immediate context used by the Video Processor. This ordering, not a guessed number of later Flutter submissions, is the source-texture reuse guarantee. Keep these operations on the same capture thread and device context.
- The `SetTexture` FFI binding does not report when Flutter has finished sampling the plugin-owned shared output texture. That is a separate consumer-side lifetime from the UVC source-slot lifetime. The source slot is safe to reuse after the plugin has queued and flushed its `CopyResource` on the same immediate context; the next VideoProcessorBlt is ordered after that copy. This does not prove that the plugin-owned shared output texture itself is safe to overwrite during Flutter rendering. Its release callback currently exposes no usable fence to this capture code. `SetMultithreadProtected` protects only this capture device's immediate context; it is not a cross-device synchronization primitive. Do not modify the independent texture plugin.
- Recreate input/output textures when width, height, or subtype changes.
- Handle device removal, camera unplug, failed ReadSample, and failed video-processor conversion by stopping cleanly and reporting a useful error.
- Release MF samples, buffers, source reader, media source, video processor views, textures, context, device manager, and D3D11 device in reverse ownership order.
- Do not modify the independent RGBA or GPU texture plugin repositories.

## Diagnostics

At startup log:

- selected camera symbolic link / friendly name;
- requested and negotiated subtype, dimensions and frame rate;
- Flutter adapter LUID and selected D3D11 adapter;
- whether the sample is an actual DXGI surface;
- selected mode: D3D11_DIRECT, GPU_UPLOAD_YUY2, GPU_UPLOAD_NV12, or CPU_RGBA_FALLBACK;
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
