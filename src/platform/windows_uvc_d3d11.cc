#ifndef NOMINMAX
#define NOMINMAX
#endif
#include <windows.h>
#include <d3d11.h>
#include <d3d11_1.h>
#include <d3d11_4.h>
#include <dxgi1_2.h>
#include <mfapi.h>
#include <mfidl.h>
#include <mfreadwrite.h>
#include <mfobjects.h>
#include <mferror.h>
#include <wrl/client.h>
#include <array>
#include <cstdint>
#include <cstdio>
#include <cstring>
#include <cwchar>
#include <string>
#include <vector>
#include <utility>
#include <limits>
#include <new>

#pragma comment(lib, "mfplat.lib")
#pragma comment(lib, "mfreadwrite.lib")
#pragma comment(lib, "mfuuid.lib")
#pragma comment(lib, "d3d11.lib")
#pragma comment(lib, "dxgi.lib")
#pragma comment(lib, "ole32.lib")

using Microsoft::WRL::ComPtr;

struct UvcD3D11RuntimeStats {
  uint64_t read_sample_calls = 0;
  uint64_t read_sample_total_ms = 0;
  uint64_t read_sample_max_ms = 0;
  uint64_t samples_received = 0;
  uint64_t null_samples = 0;
  uint64_t stream_ticks = 0;
  uint64_t no_writable_slot = 0;
  uint64_t blocked_gpu_slots = 0;
  uint64_t blocked_ready_slots = 0;
  uint64_t blocked_handoff_slots = 0;
  uint64_t blocked_consumer_slots = 0;
  uint64_t blits_submitted = 0;
  uint64_t query_pending_polls = 0;
  uint64_t queries_completed = 0;
  uint64_t query_latency_total_ms = 0;
  uint64_t query_latency_max_ms = 0;
  uint64_t pending_slots_peak = 0;
  uint64_t outputs_handed_out = 0;
  uint64_t ready_frames_dropped = 0;
  uint64_t marks_submitted = 0;
  uint64_t marks_missed = 0;
  uint64_t sample_timestamp_delta_count = 0;
  uint64_t sample_timestamp_delta_total_100ns = 0;
  uint64_t sample_timestamp_delta_min_100ns = 0;
  uint64_t sample_timestamp_delta_max_100ns = 0;
};

extern "C" __declspec(dllexport) void uvc_d3d11_close(void *opaque);

namespace {
// The 1080p60 probe measured up to 63 ms from VideoProcessorBlt submission
// until its completion query was observed. Keep enough producer slots for that
// latency plus one capture-read scheduling interval, while reserving two slots
// for the existing Flutter consumer-reuse safety window (7 = 4 + 1 + 2).
constexpr size_t kOutputBufferCount = 7;

enum CaptureMode : int32_t {
  kModePending = 0,
  kModeDirect = 1,
  kModeUploadYuy2 = 2,
  kModeUploadNv12 = 3,
};

void SetError(char *out, uint32_t capacity, const char *message) {
  if (!out || capacity == 0) return;
  strncpy_s(out, capacity, message ? message : "Unknown UVC D3D11 error", _TRUNCATE);
}

void SetHrError(char *out, uint32_t capacity, const char *operation, HRESULT hr) {
  char message[512]{};
  sprintf_s(message, "%s failed: HRESULT 0x%08X", operation, static_cast<unsigned>(hr));
  SetError(out, capacity, message);
}

struct OutputSlot {
  ComPtr<ID3D11Texture2D> texture;
  ComPtr<ID3D11VideoProcessorOutputView> view;
  ComPtr<ID3D11Query> completion_query;
  ComPtr<ID3D11Texture2D> cpu_input_texture;
  ComPtr<IMFSample> pending_sample;
  ComPtr<ID3D11VideoProcessorInputView> pending_input_view;
  bool gpu_pending = false;
  bool ready = false;
  bool handed_out = false;
  uint64_t frame_serial = 0;
  uint64_t last_submitted_serial = 0;
  ULONGLONG query_started_tick_ms = 0;
};

struct Capture {
  bool com_initialized = false;
  bool mf_started = false;
  UINT reset_token = 0;
  UINT width = 0;
  UINT height = 0;
  UINT fps = 0;
  DXGI_FORMAT input_format = DXGI_FORMAT_UNKNOWN;
  bool supports_yuy2 = false;
  bool supports_nv12 = false;
  CaptureMode mode = kModePending;

  ComPtr<ID3D11Device> device;
  ComPtr<ID3D11DeviceContext> context;
  ComPtr<ID3D11Multithread> multithread;
  ComPtr<IMFDXGIDeviceManager> device_manager;
  ComPtr<IMFMediaSource> media_source;
  ComPtr<IMFSourceReader> reader;

  ComPtr<ID3D11VideoDevice> video_device;
  ComPtr<ID3D11VideoContext> video_context;
  ComPtr<ID3D11VideoProcessorEnumerator> processor_enum;
  ComPtr<ID3D11VideoProcessor> processor;
  std::array<OutputSlot, kOutputBufferCount> output_slots;
  size_t next_output_index = 0;
  uint64_t next_frame_serial = 0;
  uint64_t submitted_frame_serial = 0;
  size_t last_submitted_output_index = kOutputBufferCount;
  bool output_completion_failed = false;
  UvcD3D11RuntimeStats stats{};
  LONGLONG last_sample_timestamp = 0;
  ComPtr<ID3D11Texture2D> staging_texture;
};

bool EnsureCpuInputTexture(Capture *capture, size_t output_index,
                           char *error, uint32_t error_capacity) {
  if (output_index >= kOutputBufferCount) {
    SetError(error, error_capacity, "Invalid UVC output slot for CPU upload");
    return false;
  }
  auto &slot = capture->output_slots[output_index];
  if (slot.cpu_input_texture) {
    D3D11_TEXTURE2D_DESC existing{};
    slot.cpu_input_texture->GetDesc(&existing);
    if (existing.Format == capture->input_format) return true;
    slot.cpu_input_texture.Reset();
  }
  D3D11_TEXTURE2D_DESC input_desc{};
  input_desc.Width = capture->width;
  input_desc.Height = capture->height;
  input_desc.MipLevels = 1;
  input_desc.ArraySize = 1;
  input_desc.Format = capture->input_format;
  input_desc.SampleDesc.Count = 1;
  input_desc.Usage = D3D11_USAGE_DEFAULT;
  input_desc.BindFlags = D3D11_BIND_DECODER;
  HRESULT hr = capture->device->CreateTexture2D(
      &input_desc, nullptr, &slot.cpu_input_texture);
  if (FAILED(hr)) {
    SetHrError(error, error_capacity, "Create CPU-upload input texture", hr);
    return false;
  }
  return true;
}

bool CreateDeviceForAdapterLuid(int64_t adapter_luid, Capture *capture,
                                char *error, uint32_t error_capacity) {
  if (adapter_luid == 0) {
    SetError(error, error_capacity, "Flutter GPU renderer did not provide a valid adapter LUID");
    return false;
  }
  ComPtr<IDXGIFactory1> factory;
  HRESULT hr = CreateDXGIFactory1(IID_PPV_ARGS(&factory));
  if (FAILED(hr)) {
    SetHrError(error, error_capacity, "CreateDXGIFactory1", hr);
    return false;
  }

  ComPtr<IDXGIAdapter1> selected_adapter;
  if (adapter_luid != 0) {
    for (UINT i = 0;; ++i) {
      ComPtr<IDXGIAdapter1> adapter;
      if (factory->EnumAdapters1(i, &adapter) == DXGI_ERROR_NOT_FOUND) break;
      DXGI_ADAPTER_DESC1 desc{};
      if (SUCCEEDED(adapter->GetDesc1(&desc))) {
        const uint64_t luid_bits =
            (static_cast<uint64_t>(static_cast<uint32_t>(desc.AdapterLuid.HighPart)) << 32) |
            static_cast<uint32_t>(desc.AdapterLuid.LowPart);
        const int64_t luid = static_cast<int64_t>(luid_bits);
        if (luid == adapter_luid && !(desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE)) {
          selected_adapter = adapter;
          break;
        }
      }
    }
    if (!selected_adapter) {
      SetError(error, error_capacity,
               "Flutter GPU adapter LUID was not found in DXGI adapter list");
      return false;
    }
  }

  const UINT flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT |
                     D3D11_CREATE_DEVICE_VIDEO_SUPPORT;
  D3D_FEATURE_LEVEL feature_level{};
  hr = D3D11CreateDevice(
      selected_adapter.Get(),
      selected_adapter ? D3D_DRIVER_TYPE_UNKNOWN : D3D_DRIVER_TYPE_HARDWARE,
      nullptr, flags, nullptr, 0, D3D11_SDK_VERSION,
      &capture->device, &feature_level, &capture->context);
  if (FAILED(hr)) {
    SetHrError(error, error_capacity, "D3D11CreateDevice", hr);
    return false;
  }
  hr = capture->device.As(&capture->video_device);
  if (FAILED(hr)) {
    SetHrError(error, error_capacity, "Query ID3D11VideoDevice", hr);
    return false;
  }
  hr = capture->context.As(&capture->video_context);
  if (FAILED(hr)) {
    SetHrError(error, error_capacity, "Query ID3D11VideoContext", hr);
    return false;
  }
  hr = capture->context.As(&capture->multithread);
  if (SUCCEEDED(hr) && capture->multithread) {
    // Media Foundation may use the device manager from its worker threads.
    // Protect this device's immediate context against Media Foundation
    // worker threads and the capture thread. This does not synchronize a
    // separate renderer device consuming the shared output texture.
    capture->multithread->SetMultithreadProtected(TRUE);
  }
  return true;
}

void SetVideoProcessorInputColorSpace(Capture *capture,
                                       IMFMediaType *media_type) {
  D3D11_VIDEO_PROCESSOR_COLOR_SPACE input_color_space{};
  // Honor native Media Foundation metadata. Unknown matrix follows MF's
  // documented BT.709 default; unknown nominal range leaves D3D11's default.
  UINT32 yuv_matrix = MFVideoTransferMatrix_Unknown;
  if (media_type &&
      SUCCEEDED(media_type->GetUINT32(MF_MT_YUV_MATRIX, &yuv_matrix))) {
    input_color_space.YCbCr_Matrix =
        yuv_matrix == MFVideoTransferMatrix_BT601 ? 0 : 1;
  } else {
    input_color_space.YCbCr_Matrix = 1;
  }

  UINT32 nominal_range = MFNominalRange_Unknown;
  if (media_type &&
      SUCCEEDED(media_type->GetUINT32(MF_MT_VIDEO_NOMINAL_RANGE, &nominal_range))) {
    if (nominal_range == MFNominalRange_16_235) {
      input_color_space.Nominal_Range =
          D3D11_VIDEO_PROCESSOR_NOMINAL_RANGE_16_235;
    } else if (nominal_range == MFNominalRange_0_255) {
      input_color_space.Nominal_Range =
          D3D11_VIDEO_PROCESSOR_NOMINAL_RANGE_0_255;
    } else {
      input_color_space.Nominal_Range =
          D3D11_VIDEO_PROCESSOR_NOMINAL_RANGE_UNDEFINED;
    }
  } else {
    input_color_space.Nominal_Range =
        D3D11_VIDEO_PROCESSOR_NOMINAL_RANGE_UNDEFINED;
  }
  capture->video_context->VideoProcessorSetStreamColorSpace(
      capture->processor.Get(), 0, &input_color_space);
}

bool CreateVideoProcessor(Capture *capture, char *error,
                          uint32_t error_capacity) {
  D3D11_VIDEO_PROCESSOR_CONTENT_DESC content{};
  content.InputFrameFormat = D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE;
  content.InputFrameRate.Numerator = capture->fps;
  content.InputFrameRate.Denominator = 1;
  content.OutputFrameRate.Numerator = capture->fps;
  content.OutputFrameRate.Denominator = 1;
  content.InputWidth = capture->width;
  content.InputHeight = capture->height;
  content.OutputWidth = capture->width;
  content.OutputHeight = capture->height;
  content.Usage = D3D11_VIDEO_USAGE_PLAYBACK_NORMAL;

  HRESULT hr = capture->video_device->CreateVideoProcessorEnumerator(
      &content, &capture->processor_enum);
  if (FAILED(hr)) {
    SetHrError(error, error_capacity, "CreateVideoProcessorEnumerator", hr);
    return false;
  }

  UINT yuy2_support = 0;
  UINT nv12_support = 0;
  hr = capture->processor_enum->CheckVideoProcessorFormat(
      DXGI_FORMAT_YUY2, &yuy2_support);
  capture->supports_yuy2 =
      SUCCEEDED(hr) &&
      (yuy2_support & D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_INPUT);
  hr = capture->processor_enum->CheckVideoProcessorFormat(
      DXGI_FORMAT_NV12, &nv12_support);
  capture->supports_nv12 =
      SUCCEEDED(hr) &&
      (nv12_support & D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_INPUT);
  if (!capture->supports_yuy2 && !capture->supports_nv12) {
    SetError(error, error_capacity,
             "D3D11 video processor supports neither YUY2 nor NV12 input");
    return false;
  }
  if (capture->input_format == DXGI_FORMAT_YUY2 && !capture->supports_yuy2) {
    capture->input_format = DXGI_FORMAT_NV12;
  } else if (capture->input_format == DXGI_FORMAT_NV12 && !capture->supports_nv12) {
    capture->input_format = DXGI_FORMAT_YUY2;
  }

  UINT output_support = 0;
  hr = capture->processor_enum->CheckVideoProcessorFormat(
      DXGI_FORMAT_B8G8R8A8_UNORM, &output_support);
  if (FAILED(hr) || !(output_support & D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_OUTPUT)) {
    SetError(error, error_capacity, "D3D11 video processor does not support BGRA8 output");
    return false;
  }

  hr = capture->video_device->CreateVideoProcessor(
      capture->processor_enum.Get(), 0, &capture->processor);
  if (FAILED(hr)) {
    SetHrError(error, error_capacity, "CreateVideoProcessor", hr);
    return false;
  }

  D3D11_VIDEO_PROCESSOR_COLOR_SPACE output_color_space{};
  output_color_space.RGB_Range = 0;
  capture->video_context->VideoProcessorSetOutputColorSpace(
      capture->processor.Get(), &output_color_space);

  D3D11_TEXTURE2D_DESC output_desc{};
  output_desc.Width = capture->width;
  output_desc.Height = capture->height;
  output_desc.MipLevels = 1;
  output_desc.ArraySize = 1;
  output_desc.Format = DXGI_FORMAT_B8G8R8A8_UNORM;
  output_desc.SampleDesc.Count = 1;
  output_desc.Usage = D3D11_USAGE_DEFAULT;
  output_desc.BindFlags = D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE;
  // The Flutter GPU texture plugin opens this resource through a shared handle.
  output_desc.MiscFlags = D3D11_RESOURCE_MISC_SHARED;
  D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC view_desc{};
  view_desc.ViewDimension = D3D11_VPOV_DIMENSION_TEXTURE2D;
  view_desc.Texture2D.MipSlice = 0;
  D3D11_QUERY_DESC output_query_desc{};
  output_query_desc.Query = D3D11_QUERY_EVENT;
  for (size_t i = 0; i < kOutputBufferCount; ++i) {
    auto &slot = capture->output_slots[i];
    hr = capture->device->CreateTexture2D(
        &output_desc, nullptr, &slot.texture);
    if (FAILED(hr)) {
      SetHrError(error, error_capacity, "Create BGRA output texture", hr);
      return false;
    }
    hr = capture->video_device->CreateVideoProcessorOutputView(
        slot.texture.Get(), capture->processor_enum.Get(),
        &view_desc, &slot.view);
    if (FAILED(hr)) {
      SetHrError(error, error_capacity, "CreateVideoProcessorOutputView", hr);
      return false;
    }
    hr = capture->device->CreateQuery(
        &output_query_desc, &slot.completion_query);
    if (FAILED(hr)) {
      SetHrError(error, error_capacity,
                 "Create UVC output completion query", hr);
      return false;
    }
  }

  // Do not allocate the CPU-upload texture during initialization. The
  // preferred DXGI-surface path does not need it, and a failed decoder-bind
  // allocation must not prevent an otherwise valid direct-surface capture.
  // UploadCpuSample creates it lazily only if CPU-backed samples are used.
  return true;
}

bool CreateInputView(Capture *capture, ID3D11Texture2D *texture,
                     UINT subresource, ComPtr<ID3D11VideoProcessorInputView> *view,
                     char *error, uint32_t error_capacity) {
  D3D11_TEXTURE2D_DESC desc{};
  texture->GetDesc(&desc);
  if (desc.Format != capture->input_format) {
    SetError(error, error_capacity, "MF DXGI sample format does not match negotiated media subtype");
    return false;
  }
  D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC view_desc{};
  view_desc.ViewDimension = D3D11_VPIV_DIMENSION_TEXTURE2D;
  view_desc.FourCC = 0;
  view_desc.Texture2D.MipSlice = subresource % (desc.MipLevels ? desc.MipLevels : 1);
  view_desc.Texture2D.ArraySlice =
      subresource / (desc.MipLevels ? desc.MipLevels : 1);
  HRESULT hr = capture->video_device->CreateVideoProcessorInputView(
      texture, capture->processor_enum.Get(), &view_desc, view->ReleaseAndGetAddressOf());
  if (FAILED(hr)) {
    SetHrError(error, error_capacity, "CreateVideoProcessorInputView", hr);
    return false;
  }
  return true;
}

bool ConvertToOutput(Capture *capture, size_t output_index,
                     ID3D11VideoProcessorInputView *input_view,
                     char *error, uint32_t error_capacity) {
  if (output_index >= kOutputBufferCount) {
    SetError(error, error_capacity, "Invalid UVC BGRA output slot");
    return false;
  }
  auto &slot = capture->output_slots[output_index];
  if (slot.gpu_pending || slot.ready || slot.handed_out) {
    SetError(error, error_capacity, "UVC BGRA output slot is still in use");
    return false;
  }
  D3D11_VIDEO_PROCESSOR_STREAM stream{};
  stream.Enable = TRUE;
  stream.OutputIndex = 0;
  stream.InputFrameOrField = 0;
  stream.PastFrames = 0;
  stream.FutureFrames = 0;
  stream.pInputSurface = input_view;
  HRESULT hr = capture->video_context->VideoProcessorBlt(
      capture->processor.Get(), slot.view.Get(), 0, 1, &stream);
  if (FAILED(hr)) {
    SetHrError(error, error_capacity, "VideoProcessorBlt", hr);
    return false;
  }
  capture->context->End(slot.completion_query.Get());
  slot.query_started_tick_ms = GetTickCount64();
  capture->context->Flush();
  slot.gpu_pending = true;
  slot.ready = false;
  slot.frame_serial = ++capture->next_frame_serial;
  ++capture->stats.blits_submitted;
  uint64_t pending_count = 0;
  for (const auto &pending_slot : capture->output_slots) {
    if (pending_slot.gpu_pending) ++pending_count;
  }
  if (pending_count > capture->stats.pending_slots_peak) {
    capture->stats.pending_slots_peak = pending_count;
  }
  capture->next_output_index = (output_index + 1) % kOutputBufferCount;
  return true;
}

bool PollOutputSlots(Capture *capture, char *error, uint32_t error_capacity) {
  for (size_t i = 0; i < kOutputBufferCount; ++i) {
    auto &slot = capture->output_slots[i];
    if (!slot.gpu_pending) continue;
    const HRESULT hr = capture->context->GetData(
        slot.completion_query.Get(), nullptr, 0,
        D3D11_ASYNC_GETDATA_DONOTFLUSH);
    if (hr == S_FALSE) {
      ++capture->stats.query_pending_polls;
      continue;
    }
    if (FAILED(hr)) {
      capture->output_completion_failed = true;
      SetHrError(error, error_capacity, "GetData(UVC BGRA output completion)", hr);
      return false;
    }
    slot.gpu_pending = false;
    slot.ready = true;
    const ULONGLONG now = GetTickCount64();
    const uint64_t query_latency_ms =
        now >= slot.query_started_tick_ms ? now - slot.query_started_tick_ms : 0;
    ++capture->stats.queries_completed;
    capture->stats.query_latency_total_ms += query_latency_ms;
    if (query_latency_ms > capture->stats.query_latency_max_ms) {
      capture->stats.query_latency_max_ms = query_latency_ms;
    }
    slot.pending_sample.Reset();
    slot.pending_input_view.Reset();
  }
  return true;
}

int FindWritableOutputSlot(Capture *capture) {
  uint64_t blocked_gpu = 0;
  uint64_t blocked_ready = 0;
  uint64_t blocked_handoff = 0;
  uint64_t blocked_consumer = 0;
  for (size_t offset = 0; offset < kOutputBufferCount; ++offset) {
    const size_t index = (capture->next_output_index + offset) % kOutputBufferCount;
    auto &slot = capture->output_slots[index];
    const bool consumer_slack_elapsed = slot.last_submitted_serial == 0 ||
        capture->submitted_frame_serial >= slot.last_submitted_serial + 2;
    if (slot.gpu_pending || slot.ready || slot.handed_out || !consumer_slack_elapsed) {
      if (slot.gpu_pending) ++blocked_gpu;
      if (slot.ready) ++blocked_ready;
      if (slot.handed_out) ++blocked_handoff;
      if (!consumer_slack_elapsed) ++blocked_consumer;
      continue;
    }
    capture->next_output_index = (index + 1) % kOutputBufferCount;
    return static_cast<int>(index);
  }
  ++capture->stats.no_writable_slot;
  capture->stats.blocked_gpu_slots += blocked_gpu;
  capture->stats.blocked_ready_slots += blocked_ready;
  capture->stats.blocked_handoff_slots += blocked_handoff;
  capture->stats.blocked_consumer_slots += blocked_consumer;
  return -1;
}

bool TakeNewestReadyOutput(Capture *capture, void **out_texture) {
  size_t newest_index = kOutputBufferCount;
  uint64_t newest_serial = 0;
  for (size_t i = 0; i < kOutputBufferCount; ++i) {
    const auto &slot = capture->output_slots[i];
    if (slot.ready && (newest_index == kOutputBufferCount || slot.frame_serial > newest_serial)) {
      newest_index = i;
      newest_serial = slot.frame_serial;
    }
  }
  if (newest_index == kOutputBufferCount) return false;
  for (size_t i = 0; i < kOutputBufferCount; ++i) {
    if (i != newest_index && capture->output_slots[i].ready) {
      ++capture->stats.ready_frames_dropped;
      capture->output_slots[i].ready = false;
    }
  }
  auto &slot = capture->output_slots[newest_index];
  slot.ready = false;
  slot.handed_out = true;
  ++capture->stats.outputs_handed_out;
  *out_texture = slot.texture.Get();
  return *out_texture != nullptr;
}

void MarkOutputSubmitted(Capture *capture, ID3D11Texture2D *texture) {
  if (!capture || !texture) return;
  for (size_t i = 0; i < kOutputBufferCount; ++i) {
    auto &slot = capture->output_slots[i];
    if (slot.texture.Get() == texture && slot.handed_out) {
      slot.handed_out = false;
      slot.last_submitted_serial = ++capture->submitted_frame_serial;
      capture->last_submitted_output_index = i;
      ++capture->stats.marks_submitted;
      return;
    }
  }
  ++capture->stats.marks_missed;
}

bool TryDirectSample(Capture *capture, IMFSample *sample,
                     size_t output_index, char *error, uint32_t error_capacity) {
  if (!sample) return false;

  DWORD buffer_count = 0;
  if (FAILED(sample->GetBufferCount(&buffer_count))) return false;
  for (DWORD buffer_index = 0; buffer_index < buffer_count; ++buffer_index) {
    ComPtr<IMFMediaBuffer> buffer;
    if (FAILED(sample->GetBufferByIndex(buffer_index, &buffer))) continue;
    ComPtr<IMFDXGIBuffer> dxgi_buffer;
    if (FAILED(buffer.As(&dxgi_buffer))) continue;

    ComPtr<ID3D11Texture2D> texture;
    UINT subresource = 0;
    if (FAILED(dxgi_buffer->GetResource(IID_PPV_ARGS(&texture))) ||
        FAILED(dxgi_buffer->GetSubresourceIndex(&subresource))) {
      continue;
    }
    ComPtr<ID3D11Device> sample_device;
    texture->GetDevice(&sample_device);
    if (sample_device.Get() != capture->device.Get()) continue;

    D3D11_TEXTURE2D_DESC desc{};
    texture->GetDesc(&desc);
    if (desc.Width != capture->width || desc.Height != capture->height) {
      continue;
    }
    if (desc.Format == DXGI_FORMAT_YUY2 && capture->supports_yuy2) {
      capture->input_format = DXGI_FORMAT_YUY2;
    } else if (desc.Format == DXGI_FORMAT_NV12 && capture->supports_nv12) {
      capture->input_format = DXGI_FORMAT_NV12;
    } else {
      continue;
    }

    ComPtr<ID3D11VideoProcessorInputView> input_view;
    if (!CreateInputView(capture, texture.Get(), subresource,
                         &input_view, error, error_capacity)) {
      continue;
    }

    if (output_index >= kOutputBufferCount) return false;
    auto &slot = capture->output_slots[output_index];
    slot.pending_sample = sample;
    slot.pending_input_view = input_view;
    if (!ConvertToOutput(capture, output_index, input_view.Get(),
                         error, error_capacity)) {
      slot.pending_sample.Reset();
      slot.pending_input_view.Reset();
      continue;
    }
    capture->mode = kModeDirect;
    return true;
  }
  return false;
}

bool UploadCpuSample(Capture *capture, IMFSample *sample,
                     IMFMediaType *media_type, size_t output_index,
                     char *error, uint32_t error_capacity) {
  GUID subtype{};
  if (SUCCEEDED(media_type->GetGUID(MF_MT_SUBTYPE, &subtype))) {
    if (subtype == MFVideoFormat_YUY2) {
      capture->input_format = DXGI_FORMAT_YUY2;
    } else if (subtype == MFVideoFormat_NV12) {
      capture->input_format = DXGI_FORMAT_NV12;
    }
  }
  ComPtr<IMFMediaBuffer> buffer;
  HRESULT hr = sample->ConvertToContiguousBuffer(&buffer);
  if (FAILED(hr)) {
    SetHrError(error, error_capacity, "ConvertToContiguousBuffer", hr);
    return false;
  }

  if (!EnsureCpuInputTexture(capture, output_index, error, error_capacity)) return false;
  auto &slot = capture->output_slots[output_index];
  auto &cpu_input_texture = slot.cpu_input_texture;

  BYTE *data = nullptr;
  DWORD max_length = 0;
  DWORD current_length = 0;
  LONG stride = 0;
  bool locked_2d = false;
  ComPtr<IMF2DBuffer> buffer_2d;
  if (SUCCEEDED(buffer.As(&buffer_2d))) {
    hr = buffer_2d->Lock2D(&data, &stride);
    if (SUCCEEDED(hr) && data) {
      locked_2d = true;
      hr = buffer_2d->GetContiguousLength(&current_length);
      if (FAILED(hr)) {
        hr = buffer->GetCurrentLength(&current_length);
      }
      if (FAILED(hr)) {
        buffer_2d->Unlock2D();
        SetHrError(error, error_capacity,
                   "IMF2DBuffer::GetContiguousLength/GetCurrentLength", hr);
        return false;
      }
    } else if (SUCCEEDED(hr)) {
      buffer_2d->Unlock2D();
    }
  }
  if (!locked_2d) {
    hr = buffer->Lock(&data, &max_length, &current_length);
    if (FAILED(hr)) {
      SetHrError(error, error_capacity,
                 "IMFMediaBuffer::Lock/IMF2DBuffer::Lock2D", hr);
      return false;
    }
    if (!data) {
      buffer->Unlock();
      SetError(error, error_capacity,
               "IMFMediaBuffer::Lock returned a null sample pointer");
      return false;
    }
  }

  const UINT64 minimum_row_bytes = static_cast<UINT64>(capture->width) *
      (capture->input_format == DXGI_FORMAT_YUY2 ? 2u : 1u);
  if (stride == 0) {
    UINT32 stride_u = 0;
    stride = static_cast<LONG>(minimum_row_bytes);
    if (SUCCEEDED(media_type->GetUINT32(MF_MT_DEFAULT_STRIDE, &stride_u))) {
      stride = static_cast<LONG>(stride_u);
    }
  }
  if (stride < 0) {
    if (locked_2d) buffer_2d->Unlock2D();
    else buffer->Unlock();
    SetError(error, error_capacity, "Negative MF sample stride is not supported by the D3D11 upload path");
    return false;
  }
  if (static_cast<UINT64>(stride) < minimum_row_bytes) {
    if (locked_2d) buffer_2d->Unlock2D();
    else buffer->Unlock();
    SetError(error, error_capacity,
             "MF sample stride is smaller than the negotiated pixel row");
    return false;
  }
  if ((capture->input_format == DXGI_FORMAT_NV12 &&
       ((capture->width & 1u) || (capture->height & 1u))) ||
      (capture->input_format == DXGI_FORMAT_YUY2 && (capture->width & 1u))) {
    if (locked_2d) buffer_2d->Unlock2D();
    else buffer->Unlock();
    SetError(error, error_capacity,
             "YUY2/NV12 GPU upload requires even frame dimensions");
    return false;
  }
  const UINT64 required = capture->input_format == DXGI_FORMAT_NV12
      ? static_cast<UINT64>(stride) * capture->height * 3 / 2
      : static_cast<UINT64>(stride) * capture->height;

  if (required > std::numeric_limits<UINT>::max()) {
    if (locked_2d) buffer_2d->Unlock2D();
    else buffer->Unlock();
    SetError(error, error_capacity,
             "MF sample exceeds the D3D11 upload size limit");
    return false;
  }
  if (current_length < required) {
    if (locked_2d) buffer_2d->Unlock2D();
    else buffer->Unlock();
    SetError(error, error_capacity, "MF sample is shorter than the negotiated YUY2/NV12 frame");
    return false;
  }

  capture->context->UpdateSubresource(
      cpu_input_texture.Get(), 0, nullptr, data,
      static_cast<UINT>(stride), static_cast<UINT>(required));
  if (locked_2d) buffer_2d->Unlock2D();
  else buffer->Unlock();

  ComPtr<ID3D11VideoProcessorInputView> input_view;
  if (!CreateInputView(capture, cpu_input_texture.Get(), 0,
                       &input_view, error, error_capacity)) {
    return false;
  }
  // Keep the input view alive until the same post-blit query that protects
  // the output texture reports completion.
  slot.pending_input_view = input_view;
  if (!ConvertToOutput(capture, output_index, input_view.Get(),
                       error, error_capacity)) {
    slot.pending_input_view.Reset();
    return false;
  }
  return true;
}
}  // namespace

struct UvcD3D11CaptureHandle {
  Capture capture;
  ComPtr<IMFMediaType> negotiated_type;
  ComPtr<IMFMediaType> yuy2_type;
  ComPtr<IMFMediaType> nv12_type;
  bool first_frame_scheduled = false;
};

extern "C" __declspec(dllexport) int32_t uvc_d3d11_open(
    const char *camera_symbolic_link, uint32_t width, uint32_t height, uint32_t fps,
    int64_t adapter_luid, const char *preferred_format,
    void **out_handle, char *error, uint32_t error_capacity) {
  if (!out_handle || !camera_symbolic_link || !camera_symbolic_link[0] ||
      width == 0 || height == 0 || fps == 0) {
    SetError(error, error_capacity, "Invalid UVC D3D11 capture arguments");
    return -1;
  }
  *out_handle = nullptr;
  auto handle = new (std::nothrow) UvcD3D11CaptureHandle();
  if (!handle) {
    SetError(error, error_capacity, "Out of memory creating UVC D3D11 capture");
    return -1;
  }
  Capture &c = handle->capture;
  c.width = width;
  c.height = height;
  c.fps = fps;

  HRESULT hr = CoInitializeEx(nullptr, COINIT_MULTITHREADED);
  if (SUCCEEDED(hr)) c.com_initialized = true;
  else if (hr != RPC_E_CHANGED_MODE) {
    SetHrError(error, error_capacity, "CoInitializeEx", hr);
    delete handle;
    return -1;
  }

  hr = MFStartup(MF_VERSION, MFSTARTUP_FULL);
  if (FAILED(hr)) {
    SetHrError(error, error_capacity, "MFStartup", hr);
    if (c.com_initialized) CoUninitialize();
    delete handle;
    return -1;
  }
  c.mf_started = true;

  if (!CreateDeviceForAdapterLuid(adapter_luid, &c, error, error_capacity)) {
    uvc_d3d11_close(handle);
    return -1;
  }

  hr = MFCreateDXGIDeviceManager(&c.reset_token, &c.device_manager);
  if (FAILED(hr)) {
    SetHrError(error, error_capacity, "MFCreateDXGIDeviceManager", hr);
    uvc_d3d11_close(handle);
    return -1;
  }
  hr = c.device_manager->ResetDevice(c.device.Get(), c.reset_token);
  if (FAILED(hr)) {
    SetHrError(error, error_capacity, "IMFDXGIDeviceManager::ResetDevice", hr);
    uvc_d3d11_close(handle);
    return -1;
  }

  ComPtr<IMFAttributes> enum_attributes;
  hr = MFCreateAttributes(&enum_attributes, 1);
  if (SUCCEEDED(hr)) {
    hr = enum_attributes->SetGUID(
        MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
        MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID);
  }
  IMFActivate **activates = nullptr;
  UINT32 device_count = 0;
  if (SUCCEEDED(hr)) {
    hr = MFEnumDeviceSources(enum_attributes.Get(), &activates, &device_count);
  }
  if (FAILED(hr)) {
    if (activates) CoTaskMemFree(activates);
    SetHrError(error, error_capacity, "MFEnumDeviceSources", hr);
    uvc_d3d11_close(handle);
    return -1;
  }

  const int symbolic_link_length = MultiByteToWideChar(
      CP_UTF8, MB_ERR_INVALID_CHARS, camera_symbolic_link, -1, nullptr, 0);
  if (symbolic_link_length <= 0) {
    for (UINT32 i = 0; i < device_count; ++i) activates[i]->Release();
    CoTaskMemFree(activates);
    SetError(error, error_capacity, "Selected UVC symbolic link is not valid UTF-8");
    uvc_d3d11_close(handle);
    return -1;
  }
  std::vector<wchar_t> requested_symbolic_link(
      static_cast<size_t>(symbolic_link_length));
  if (MultiByteToWideChar(CP_UTF8, MB_ERR_INVALID_CHARS, camera_symbolic_link, -1,
                          requested_symbolic_link.data(), symbolic_link_length) == 0) {
    for (UINT32 i = 0; i < device_count; ++i) activates[i]->Release();
    CoTaskMemFree(activates);
    SetError(error, error_capacity, "Failed to convert selected UVC symbolic link");
    uvc_d3d11_close(handle);
    return -1;
  }

  IMFActivate *selected_activate = nullptr;
  for (UINT32 i = 0; i < device_count; ++i) {
    LPWSTR current_symbolic_link = nullptr;
    UINT32 current_length = 0;
    const HRESULT link_hr = activates[i]->GetAllocatedString(
        MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK,
        &current_symbolic_link, &current_length);
    if (SUCCEEDED(link_hr) && current_symbolic_link &&
        std::wcscmp(current_symbolic_link, requested_symbolic_link.data()) == 0) {
      selected_activate = activates[i];
      selected_activate->AddRef();
    }
    if (current_symbolic_link) CoTaskMemFree(current_symbolic_link);
    if (selected_activate) break;
  }
  for (UINT32 i = 0; i < device_count; ++i) {
    activates[i]->Release();
  }
  CoTaskMemFree(activates);

  if (!selected_activate) {
    SetError(error, error_capacity,
             "Selected UVC symbolic link was not found by Media Foundation");
    uvc_d3d11_close(handle);
    return -1;
  }

  hr = selected_activate->ActivateObject(IID_PPV_ARGS(&c.media_source));
  selected_activate->Release();
  if (FAILED(hr)) {
    SetHrError(error, error_capacity, "IMFActivate::ActivateObject", hr);
    uvc_d3d11_close(handle);
    return -1;
  }

  // SourceReader creation is attempted in three progressively simpler modes.
  // Keep the HRESULT from each individual operation: previously the combined
  // block could mislabel an attribute failure as MFCreateSourceReader failure.
  char reader_attempt_errors[1536] = {};
  auto record_reader_failure = [&](const char *attempt, const char *stage, HRESULT failure) {
    char item[512] = {};
    _snprintf_s(item, sizeof(item), _TRUNCATE,
                "%s: %s failed (HRESULT 0x%08X)",
                attempt, stage, static_cast<unsigned int>(failure));
    if (reader_attempt_errors[0] != '\0') {
      strcat_s(reader_attempt_errors, sizeof(reader_attempt_errors), "; ");
    }
    strcat_s(reader_attempt_errors, sizeof(reader_attempt_errors), item);
  };

  auto try_create_reader = [&](const char *attempt, bool use_dxgi_manager,
                               bool disable_converters, bool bare_reader) -> bool {
    c.reader.Reset();
    ComPtr<IMFAttributes> attributes;
    HRESULT attempt_hr = S_OK;
    const char *failed_stage = nullptr;

    if (!bare_reader) {
      attempt_hr = MFCreateAttributes(&attributes, use_dxgi_manager ? 2 : 1);
      if (FAILED(attempt_hr)) {
        failed_stage = "MFCreateAttributes";
      }
      if (SUCCEEDED(attempt_hr) && use_dxgi_manager) {
        attempt_hr = attributes->SetUnknown(
            MF_SOURCE_READER_D3D_MANAGER, c.device_manager.Get());
        if (FAILED(attempt_hr)) failed_stage = "SetUnknown(MF_SOURCE_READER_D3D_MANAGER)";
      }
      if (SUCCEEDED(attempt_hr) && disable_converters) {
        attempt_hr = attributes->SetUINT32(MF_READWRITE_DISABLE_CONVERTERS, TRUE);
        if (FAILED(attempt_hr)) failed_stage = "SetUINT32(MF_READWRITE_DISABLE_CONVERTERS)";
      }
    }

    if (SUCCEEDED(attempt_hr)) {
      attempt_hr = MFCreateSourceReaderFromMediaSource(
          c.media_source.Get(), bare_reader ? nullptr : attributes.Get(), &c.reader);
      if (FAILED(attempt_hr)) failed_stage = "MFCreateSourceReaderFromMediaSource";
    }

    if (FAILED(attempt_hr)) {
      record_reader_failure(attempt, failed_stage ? failed_stage : "unknown stage", attempt_hr);
      c.reader.Reset();
      return false;
    }
    return true;
  };

  bool reader_created =
      try_create_reader("D3D11 DXGI-manager reader", true, true, false);
  if (!reader_created) {
    // Some UVC media sources reject the DXGI manager. Retry without it while
    // keeping converters disabled so the negotiated YUY2/NV12 samples remain
    // suitable for explicit D3D11 upload and video-processor conversion.
    reader_created =
        try_create_reader("CPU-sample reader without DXGI manager", false, true, false);
  }
  if (!reader_created) {
    // Last compatibility attempt: a few vendor media sources reject optional
    // Source Reader attributes entirely. We still request YUY2/NV12 below;
    // if the source reader cannot honor those types, the negotiated-type
    // validation rejects it and the caller falls back to the legacy path.
    reader_created =
        try_create_reader("bare SourceReader", false, false, true);
  }
  if (!reader_created) {
    SetError(error, error_capacity, reader_attempt_errors);
    uvc_d3d11_close(handle);
    return -1;
  }

  // Enumerate the camera's actual native media types first. Constructing an
  // IMFMediaType with a desired subtype does not prove the camera exposes that
  // mode; Source Reader may reject it or insert an unexpected transform.
  const DWORD video_stream = static_cast<DWORD>(MF_SOURCE_READER_FIRST_VIDEO_STREAM);
  UINT32 native_type_count = 0;
  UINT32 size_rate_match_count = 0;
  UINT32 interlace_rejected_count = 0;
  UINT32 yuy2_fourcc_count = 0;
  UINT32 nv12_fourcc_count = 0;
  UINT32 yuy2_guid_mismatch_count = 0;
  UINT32 nv12_guid_mismatch_count = 0;
  std::string first_geometry_match;
  std::string native_mode_summary;
  for (DWORD type_index = 0;; ++type_index) {
    ComPtr<IMFMediaType> native_type;
    hr = c.reader->GetNativeMediaType(video_stream, type_index, &native_type);
    if (hr == MF_E_NO_MORE_TYPES) break;
    if (FAILED(hr)) {
      SetHrError(error, error_capacity, "IMFSourceReader::GetNativeMediaType", hr);
      uvc_d3d11_close(handle);
      return -1;
    }
    ++native_type_count;

    GUID major_type{};
    GUID subtype{};
    UINT32 native_width = 0;
    UINT32 native_height = 0;
    UINT32 rate_num = 0;
    UINT32 rate_den = 0;
    if (FAILED(native_type->GetGUID(MF_MT_MAJOR_TYPE, &major_type)) ||
        major_type != MFMediaType_Video ||
        FAILED(native_type->GetGUID(MF_MT_SUBTYPE, &subtype)) ||
        FAILED(MFGetAttributeSize(native_type.Get(), MF_MT_FRAME_SIZE,
                                  &native_width, &native_height)) ||
        FAILED(MFGetAttributeRatio(native_type.Get(), MF_MT_FRAME_RATE,
                                   &rate_num, &rate_den)) ||
        rate_den == 0) {
      continue;
    }

    UINT32 interlace_mode = MFVideoInterlace_Unknown;
    const HRESULT interlace_hr =
        native_type->GetUINT32(MF_MT_INTERLACE_MODE, &interlace_mode);

    char mode_line[224] = {};
    _snprintf_s(mode_line, sizeof(mode_line), _TRUNCATE,
                "#%u subtype=%08X %ux%u %u/%u interlace=%s%u",
                type_index, subtype.Data1, native_width, native_height,
                rate_num, rate_den,
                SUCCEEDED(interlace_hr) ? "" : "missing/",
                SUCCEEDED(interlace_hr) ? interlace_mode : 0);
    if (native_mode_summary.size() < 1000) {
      if (!native_mode_summary.empty()) native_mode_summary += "; ";
      native_mode_summary += mode_line;
    }

    // Reject only explicitly interlaced modes. Unknown/missing metadata
    // is retained and reported because some UVC drivers omit this attribute.
    if (SUCCEEDED(interlace_hr) &&
        interlace_mode != MFVideoInterlace_Progressive &&
        interlace_mode != MFVideoInterlace_Unknown) {
      ++interlace_rejected_count;
      continue;
    }

    if (native_width != width || native_height != height ||
        static_cast<uint64_t>(rate_num) !=
            static_cast<uint64_t>(fps) * static_cast<uint64_t>(rate_den)) {
      continue;
    }

    ++size_rate_match_count;
    char geometry_line[256] = {};
    _snprintf_s(geometry_line, sizeof(geometry_line), _TRUNCATE,
                "subtype={%08X-%04X-%04X-%02X%02X-%02X%02X%02X%02X%02X%02X}",
                subtype.Data1, subtype.Data2, subtype.Data3,
                subtype.Data4[0], subtype.Data4[1], subtype.Data4[2],
                subtype.Data4[3], subtype.Data4[4], subtype.Data4[5],
                subtype.Data4[6], subtype.Data4[7]);
    if (first_geometry_match.empty()) first_geometry_match = geometry_line;

    if (subtype.Data1 == MFVideoFormat_YUY2.Data1) ++yuy2_fourcc_count;
    if (subtype.Data1 == MFVideoFormat_NV12.Data1) ++nv12_fourcc_count;

    if (subtype == MFVideoFormat_YUY2) {
      if (!handle->yuy2_type) handle->yuy2_type = native_type;
    } else if (subtype.Data1 == MFVideoFormat_YUY2.Data1) {
      ++yuy2_guid_mismatch_count;
    } else if (subtype == MFVideoFormat_NV12) {
      if (!handle->nv12_type) handle->nv12_type = native_type;
    } else if (subtype.Data1 == MFVideoFormat_NV12.Data1) {
      ++nv12_guid_mismatch_count;
    }
  }


  // Keep independent COM references to the enumerated native candidates.
  // Source Reader probing can change its active type; the candidate objects
  // must remain alive until direct-surface probing and CPU-upload selection
  // have both completed.
  ComPtr<IMFMediaType> camera_yuy2_type = handle->yuy2_type;
  ComPtr<IMFMediaType> camera_nv12_type = handle->nv12_type;

  const bool native_yuy2_found = camera_yuy2_type.Get() != nullptr;
  const bool native_nv12_found = camera_nv12_type.Get() != nullptr;

  if (!native_yuy2_found && !native_nv12_found) {
    char message[1400] = {};
    _snprintf_s(message, sizeof(message), _TRUNCATE,
                "No native YUY2/NV12 mode matches %ux%u@%u; scanned=%u size_rate_matches=%u interlace_rejected=%u YUY2_FOURCC=%u NV12_FOURCC=%u YUY2_GUID_mismatch=%u NV12_GUID_mismatch=%u first_match=%s modes=%s",
                width, height, fps, native_type_count, size_rate_match_count,
                interlace_rejected_count, yuy2_fourcc_count, nv12_fourcc_count,
                yuy2_guid_mismatch_count, nv12_guid_mismatch_count,
                first_geometry_match.empty() ? "(none)" : first_geometry_match.c_str(),
                native_mode_summary.empty() ? "(no readable video modes)" : native_mode_summary.c_str());
    SetError(error, error_capacity, message);
    uvc_d3d11_close(handle);
    return -1;
  }

  c.input_format = camera_yuy2_type ? DXGI_FORMAT_YUY2 : DXGI_FORMAT_NV12;
  handle->negotiated_type = camera_yuy2_type
      ? camera_yuy2_type : camera_nv12_type;
  hr = c.reader->SetCurrentMediaType(
      static_cast<DWORD>(MF_SOURCE_READER_FIRST_VIDEO_STREAM), nullptr,
      handle->negotiated_type.Get());
  if (FAILED(hr)) {
    SetHrError(error, error_capacity, "Restore preferred MF media type", hr);
    uvc_d3d11_close(handle);
    return -1;
  }

  if (!CreateVideoProcessor(&c, error, error_capacity)) {
    uvc_d3d11_close(handle);
    return -1;
  }

  // The video processor may support only one of the negotiated input formats.
  if (c.input_format == DXGI_FORMAT_NV12 && handle->nv12_type) {
    handle->negotiated_type = handle->nv12_type;
  } else if (handle->yuy2_type) {
    c.input_format = DXGI_FORMAT_YUY2;
    handle->negotiated_type = handle->yuy2_type;
  }
  hr = c.reader->SetCurrentMediaType(
      static_cast<DWORD>(MF_SOURCE_READER_FIRST_VIDEO_STREAM), nullptr,
      handle->negotiated_type.Get());
  if (FAILED(hr)) {
    SetHrError(error, error_capacity, "Select GPU-compatible MF media type", hr);
    uvc_d3d11_close(handle);
    return -1;
  }
  // Keep a compact trace of the candidate COM references around each MF/D3D
  // probe. The candidates must remain owned by this handle throughout probing.
  char probe_state_trace[900] = {};
  auto record_probe_state = [&](const char *stage) {
    char item[160] = {};
    _snprintf_s(item, sizeof(item), _TRUNCATE,
                "%s[Y=%p,N=%p,neg=%p];",
                stage, handle->yuy2_type.Get(), handle->nv12_type.Get(),
                handle->negotiated_type.Get());
    if (probe_state_trace[0] != '\0') {
      strcat_s(probe_state_trace, sizeof(probe_state_trace), " ");
    }
    strcat_s(probe_state_trace, sizeof(probe_state_trace), item);
  };
  record_probe_state("before_probe");

  // Probe actual DXGI-backed samples for both native formats before choosing
  // a CPU-backed sample. This is the requested Direct > YUY2 > NV12 priority.
  const struct Probe { ComPtr<IMFMediaType> *type; DXGI_FORMAT format; bool supported; } probes[] = {
      {&camera_yuy2_type, DXGI_FORMAT_YUY2, c.supports_yuy2},
      {&camera_nv12_type, DXGI_FORMAT_NV12, c.supports_nv12},
  };
  for (const auto &probe : probes) {
    if (!probe.type->Get() || !probe.supported) continue;
    record_probe_state(probe.format == DXGI_FORMAT_YUY2 ? "before_yuy2" : "before_nv12");
    c.reader->Flush(static_cast<DWORD>(MF_SOURCE_READER_FIRST_VIDEO_STREAM));
    hr = c.reader->SetCurrentMediaType(
        static_cast<DWORD>(MF_SOURCE_READER_FIRST_VIDEO_STREAM), nullptr, probe.type->Get());
    record_probe_state(probe.format == DXGI_FORMAT_YUY2 ? "after_yuy2_set_type" : "after_nv12_set_type");
    if (FAILED(hr)) continue;

    // Configure the processor for this candidate before converting the probe
    // sample. Otherwise the first frame can be converted using the previous
    // candidate's/default BT.601 color-space state.
    SetVideoProcessorInputColorSpace(&c, probe.type->Get());

    ComPtr<IMFSample> probe_sample;
    DWORD flags = 0;
    LONGLONG timestamp = 0;
    for (int attempt = 0; attempt < 5 && !probe_sample; ++attempt) {
      hr = c.reader->ReadSample(
          static_cast<DWORD>(MF_SOURCE_READER_FIRST_VIDEO_STREAM), 0, nullptr,
          &flags, &timestamp, &probe_sample);
      if (FAILED(hr)) break;
    }
    record_probe_state(probe.format == DXGI_FORMAT_YUY2 ? "after_yuy2_read" : "after_nv12_read");
    if (SUCCEEDED(hr) && probe_sample &&
        TryDirectSample(&c, probe_sample.Get(), 0, error, error_capacity)) {
      handle->negotiated_type = *probe.type;
      handle->first_frame_scheduled = true;
      record_probe_state(probe.format == DXGI_FORMAT_YUY2 ? "yuy2_direct_ok" : "nv12_direct_ok");
      break;
    }
    if (c.output_completion_failed) {
      uvc_d3d11_close(handle);
      return -1;
    }
    record_probe_state(probe.format == DXGI_FORMAT_YUY2 ? "after_yuy2_direct_fail" : "after_nv12_direct_fail");
  }

  if (!handle->first_frame_scheduled) {
    // Prefer the independently retained native candidates. As a defensive
    // recovery, the initially selected negotiated type is also a valid
    // candidate if a driver/Source Reader has caused one candidate slot to
    // become empty during probing.
    if (!camera_yuy2_type && handle->negotiated_type) {
      GUID selected_subtype{};
      if (SUCCEEDED(handle->negotiated_type->GetGUID(MF_MT_SUBTYPE, &selected_subtype)) &&
          selected_subtype == MFVideoFormat_YUY2) {
        camera_yuy2_type = handle->negotiated_type;
      }
    }
    if (!camera_nv12_type && handle->negotiated_type) {
      GUID selected_subtype{};
      if (SUCCEEDED(handle->negotiated_type->GetGUID(MF_MT_SUBTYPE, &selected_subtype)) &&
          selected_subtype == MFVideoFormat_NV12) {
        camera_nv12_type = handle->negotiated_type;
      }
    }

    const bool camera_yuy2_now = camera_yuy2_type.Get() != nullptr;
    const bool camera_nv12_now = camera_nv12_type.Get() != nullptr;
    const bool common_yuy2 = camera_yuy2_now && c.supports_yuy2;
    const bool common_nv12 = camera_nv12_now && c.supports_nv12;

    if (common_yuy2) {
      c.input_format = DXGI_FORMAT_YUY2;
      handle->negotiated_type = camera_yuy2_type;
    } else if (common_nv12) {
      c.input_format = DXGI_FORMAT_NV12;
      handle->negotiated_type = camera_nv12_type;
    } else {
      char message[4096] = {};
      _snprintf_s(message, sizeof(message), _TRUNCATE,
                  "No common camera/GPU input format for %ux%u@%u: "
                  "camera_candidates_at_enum[YUY2=%u,NV12=%u] "
                  "camera_candidates_at_fallback[YUY2=%u,NV12=%u] "
                  "D3D11[YUY2=%u,NV12=%u] first_frame_scheduled=%u "
                  "input_format=%u negotiated_type=%p; native modes: %s",
                  width, height, fps,
                  native_yuy2_found ? 1 : 0, native_nv12_found ? 1 : 0,
                  camera_yuy2_now ? 1 : 0, camera_nv12_now ? 1 : 0,
                  c.supports_yuy2 ? 1 : 0, c.supports_nv12 ? 1 : 0,
                  handle->first_frame_scheduled ? 1 : 0,
                  static_cast<unsigned>(c.input_format),
                  handle->negotiated_type.Get(),
                  native_mode_summary.empty() ? "(none)" : native_mode_summary.c_str());
      size_t message_len = strlen(message);
      if (message_len < sizeof(message) - 1) {
        _snprintf_s(message + message_len, sizeof(message) - message_len,
                    _TRUNCATE, " probe_trace=%s", probe_state_trace);
      }
      SetError(error, error_capacity, message);
      uvc_d3d11_close(handle);
      return -1;
    }
    c.reader->Flush(static_cast<DWORD>(MF_SOURCE_READER_FIRST_VIDEO_STREAM));
    hr = c.reader->SetCurrentMediaType(
        static_cast<DWORD>(MF_SOURCE_READER_FIRST_VIDEO_STREAM), nullptr,
        handle->negotiated_type.Get());
    if (FAILED(hr)) {
      SetHrError(error, error_capacity, "Select GPU upload media type", hr);
      uvc_d3d11_close(handle);
      return -1;
    }
  }

  // Verify the Source Reader's actual current output type rather than
  // assuming SetCurrentMediaType accepted the requested native type verbatim.
  ComPtr<IMFMediaType> actual_current_type;
  hr = c.reader->GetCurrentMediaType(
      static_cast<DWORD>(MF_SOURCE_READER_FIRST_VIDEO_STREAM),
      &actual_current_type);
  if (FAILED(hr)) {
    SetHrError(error, error_capacity, "GetCurrentMediaType after UVC negotiation", hr);
    uvc_d3d11_close(handle);
    return -1;
  }
  GUID actual_subtype{};
  UINT32 actual_width = 0;
  UINT32 actual_height = 0;
  UINT32 actual_rate_num = 0;
  UINT32 actual_rate_den = 0;
  if (FAILED(actual_current_type->GetGUID(MF_MT_SUBTYPE, &actual_subtype)) ||
      FAILED(MFGetAttributeSize(actual_current_type.Get(), MF_MT_FRAME_SIZE,
                                &actual_width, &actual_height)) ||
      FAILED(MFGetAttributeRatio(actual_current_type.Get(), MF_MT_FRAME_RATE,
                                 &actual_rate_num, &actual_rate_den)) ||
      actual_rate_den == 0 ||
      actual_width != width || actual_height != height ||
      static_cast<uint64_t>(actual_rate_num) !=
          static_cast<uint64_t>(fps) * actual_rate_den ||
      (actual_subtype != MFVideoFormat_YUY2 &&
       actual_subtype != MFVideoFormat_NV12)) {
    char message[512] = {};
    _snprintf_s(message, sizeof(message), _TRUNCATE,
                "Source Reader negotiated an unexpected output type: subtype=%08X %ux%u %u/%u; requested %ux%u@%u",
                actual_subtype.Data1, actual_width, actual_height,
                actual_rate_num, actual_rate_den, width, height, fps);
    SetError(error, error_capacity, message);
    uvc_d3d11_close(handle);
    return -1;
  }
  handle->negotiated_type = actual_current_type;
  c.input_format = actual_subtype == MFVideoFormat_YUY2
      ? DXGI_FORMAT_YUY2 : DXGI_FORMAT_NV12;

  // The direct-surface probe may select a different native subtype than the
  // initial upload preference. Apply color metadata from the final subtype.
  SetVideoProcessorInputColorSpace(&c, handle->negotiated_type.Get());

  *out_handle = handle;
  return 0;
}

extern "C" __declspec(dllexport) int32_t uvc_d3d11_read(
    void *opaque, void **out_texture, char *error, uint32_t error_capacity) {
  if (!opaque || !out_texture) {
    SetError(error, error_capacity, "Invalid UVC D3D11 read arguments");
    return -1;
  }
  auto *handle = static_cast<UvcD3D11CaptureHandle *>(opaque);
  Capture &c = handle->capture;
  *out_texture = nullptr;
  if (!PollOutputSlots(&c, error, error_capacity)) return -1;
  if (TakeNewestReadyOutput(&c, out_texture)) return 1;

  DWORD stream_flags = 0;
  LONGLONG timestamp = 0;
  ComPtr<IMFSample> sample;
  ++c.stats.read_sample_calls;
  const ULONGLONG read_started_tick_ms = GetTickCount64();
  HRESULT hr = c.reader->ReadSample(
      static_cast<DWORD>(MF_SOURCE_READER_FIRST_VIDEO_STREAM), 0, nullptr,
      &stream_flags, &timestamp, &sample);
  const ULONGLONG read_ended_tick_ms = GetTickCount64();
  const uint64_t read_elapsed_ms = read_ended_tick_ms >= read_started_tick_ms
      ? read_ended_tick_ms - read_started_tick_ms : 0;
  c.stats.read_sample_total_ms += read_elapsed_ms;
  if (read_elapsed_ms > c.stats.read_sample_max_ms) {
    c.stats.read_sample_max_ms = read_elapsed_ms;
  }
  if (stream_flags & MF_SOURCE_READERF_STREAMTICK) ++c.stats.stream_ticks;
  if (FAILED(hr)) {
    SetHrError(error, error_capacity, "IMFSourceReader::ReadSample", hr);
    return -1;
  }
  if (stream_flags & MF_SOURCE_READERF_ERROR) {
    SetError(error, error_capacity, "Media Foundation reported a UVC stream error");
    return -1;
  }
  if (stream_flags & MF_SOURCE_READERF_ENDOFSTREAM) {
    SetError(error, error_capacity, "Media Foundation reported end of the UVC stream");
    return -1;
  }
  if (stream_flags & (MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED |
                       MF_SOURCE_READERF_NATIVEMEDIATYPECHANGED)) {
    SetError(error, error_capacity,
             "UVC native/current media type changed while capture was active; restarting capture is required");
    return -1;
  }
  if (!sample) {
    ++c.stats.null_samples;
    return 0;
  }
  ++c.stats.samples_received;
  if (c.last_sample_timestamp > 0 && timestamp > c.last_sample_timestamp) {
    const uint64_t delta = static_cast<uint64_t>(timestamp - c.last_sample_timestamp);
    ++c.stats.sample_timestamp_delta_count;
    c.stats.sample_timestamp_delta_total_100ns += delta;
    if (c.stats.sample_timestamp_delta_min_100ns == 0 ||
        delta < c.stats.sample_timestamp_delta_min_100ns) {
      c.stats.sample_timestamp_delta_min_100ns = delta;
    }
    if (delta > c.stats.sample_timestamp_delta_max_100ns) {
      c.stats.sample_timestamp_delta_max_100ns = delta;
    }
  }
  if (timestamp > 0) c.last_sample_timestamp = timestamp;

  const int output_index = FindWritableOutputSlot(&c);
  if (output_index < 0) return 0;
  if (!TryDirectSample(&c, sample.Get(), static_cast<size_t>(output_index),
                       error, error_capacity)) {
    if (c.output_completion_failed) return -1;
    if (!UploadCpuSample(&c, sample.Get(), handle->negotiated_type.Get(),
                         static_cast<size_t>(output_index), error, error_capacity)) {
      return -1;
    }
    c.mode = c.input_format == DXGI_FORMAT_YUY2 ? kModeUploadYuy2 : kModeUploadNv12;
  }
  if (!PollOutputSlots(&c, error, error_capacity)) return -1;
  if (TakeNewestReadyOutput(&c, out_texture)) return 1;
  return 0;
}

extern "C" __declspec(dllexport) int32_t uvc_d3d11_readback(
    void *opaque, uint8_t *destination, uint32_t destination_capacity,
    char *error, uint32_t error_capacity) {
  if (!opaque || !destination) {
    SetError(error, error_capacity, "Invalid UVC D3D11 readback arguments");
    return -1;
  }
  auto *handle = static_cast<UvcD3D11CaptureHandle *>(opaque);
  Capture &c = handle->capture;
  const uint64_t row_bytes = static_cast<uint64_t>(c.width) * 4;
  const uint64_t required = row_bytes * c.height;
  if (required > destination_capacity) {
    SetError(error, error_capacity, "UVC D3D11 readback destination is too small");
    return -1;
  }

  if (c.last_submitted_output_index >= kOutputBufferCount) {
    SetError(error, error_capacity, "No submitted UVC BGRA output is available for readback");
    return -1;
  }
  ID3D11Texture2D *output_texture =
      c.output_slots[c.last_submitted_output_index].texture.Get();
  if (!output_texture) {
    SetError(error, error_capacity, "UVC BGRA output texture is unavailable");
    return -1;
  }

  if (!c.staging_texture) {
    D3D11_TEXTURE2D_DESC desc{};
    output_texture->GetDesc(&desc);
    desc.Usage = D3D11_USAGE_STAGING;
    desc.BindFlags = 0;
    desc.MiscFlags = 0;
    desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
    HRESULT hr = c.device->CreateTexture2D(
        &desc, nullptr, &c.staging_texture);
    if (FAILED(hr)) {
      SetHrError(error, error_capacity, "Create readback staging texture", hr);
      return -1;
    }
  }

  c.context->CopyResource(c.staging_texture.Get(), output_texture);
  D3D11_MAPPED_SUBRESOURCE mapped{};
  HRESULT hr = c.context->Map(
      c.staging_texture.Get(), 0, D3D11_MAP_READ, 0, &mapped);
  if (FAILED(hr)) {
    SetHrError(error, error_capacity, "Map readback staging texture", hr);
    return -1;
  }
  for (UINT y = 0; y < c.height; ++y) {
    memcpy(destination + static_cast<size_t>(y) * row_bytes,
           static_cast<const uint8_t *>(mapped.pData) +
               static_cast<size_t>(y) * mapped.RowPitch,
           static_cast<size_t>(row_bytes));
  }
  c.context->Unmap(c.staging_texture.Get(), 0);
  return 0;
}

extern "C" __declspec(dllexport) void uvc_d3d11_mark_submitted(
    void *opaque, void *texture) {
  if (!opaque || !texture) return;
  auto *handle = static_cast<UvcD3D11CaptureHandle *>(opaque);
  MarkOutputSubmitted(&handle->capture,
                      static_cast<ID3D11Texture2D *>(texture));
}

extern "C" __declspec(dllexport) void uvc_d3d11_get_stats(
    void *opaque, UvcD3D11RuntimeStats *out_stats) {
  if (!out_stats) return;
  if (!opaque) {
    *out_stats = {};
    return;
  }
  auto *handle = static_cast<UvcD3D11CaptureHandle *>(opaque);
  *out_stats = handle->capture.stats;
  handle->capture.stats = {};
}

extern "C" __declspec(dllexport) int32_t uvc_d3d11_get_mode(void *opaque) {
  if (!opaque) return kModePending;
  return static_cast<UvcD3D11CaptureHandle *>(opaque)->capture.mode;
}

extern "C" __declspec(dllexport) int32_t uvc_d3d11_get_input_format(void *opaque) {
  if (!opaque) return 0;
  const auto *handle = static_cast<const UvcD3D11CaptureHandle *>(opaque);
  if (handle->capture.input_format == DXGI_FORMAT_YUY2) return 1;
  if (handle->capture.input_format == DXGI_FORMAT_NV12) return 2;
  return 0;
}

extern "C" __declspec(dllexport) void uvc_d3d11_close(void *opaque) {
  if (!opaque) return;
  auto *handle = static_cast<UvcD3D11CaptureHandle *>(opaque);
  auto &c = handle->capture;
  const bool mf_started = c.mf_started;
  const bool com_initialized = c.com_initialized;
  if (c.reader) c.reader->Flush(static_cast<DWORD>(MF_SOURCE_READER_FIRST_VIDEO_STREAM));

  if (c.context) {
    c.context->Flush();
    const ULONGLONG deadline = GetTickCount64() + 2000;
    bool pending = true;
    while (pending && GetTickCount64() < deadline) {
      pending = false;
      for (auto &slot : c.output_slots) {
        if (!slot.gpu_pending) continue;
        const HRESULT query_hr = c.context->GetData(
            slot.completion_query.Get(), nullptr, 0,
            D3D11_ASYNC_GETDATA_DONOTFLUSH);
        if (query_hr == S_FALSE) {
          pending = true;
          continue;
        }
        slot.gpu_pending = false;
        slot.pending_sample.Reset();
        slot.pending_input_view.Reset();
      }
      if (pending) Sleep(1);
    }
  }
  if (c.media_source) c.media_source->Shutdown();
  delete handle;
  if (mf_started) MFShutdown();
  if (com_initialized) CoUninitialize();
}
