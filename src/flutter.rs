use crate::{
    client::*,
    flutter_ffi::{EventToUI, SessionID},
    ui_session_interface::{io_loop, InvokeUiSession, Session},
};
use flutter_rust_bridge::StreamSink;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
use hbb_common::dlopen::{
    symbor::{Library, Symbol},
    Error as LibError,
};
use hbb_common::{
    anyhow::anyhow, bail, config::LocalConfig, get_version_number, log,
    rendezvous_proto::ConnType, ResultType,
};
use base::{config::keys, message_proto::*};
use serde::Serialize;
use serde_json::json;
#[cfg(target_os = "windows")]
use std::io::{Error as IoError, ErrorKind as IoErrorKind};
use std::{
    collections::{HashMap, HashSet},
    ffi::CString,
    os::raw::{c_char, c_int, c_void},
    str::FromStr,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, RwLock,
    },
};

/// tag "main" for [Desktop Main Page] and [Mobile (Client and Server)] (the mobile don't need multiple windows, only one global event stream is needed)
/// tag "cm" only for [Desktop CM Page]
pub(crate) const APP_TYPE_MAIN: &str = "main";
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub(crate) const APP_TYPE_CM: &str = "cm";
#[cfg(any(target_os = "android", target_os = "ios"))]
pub(crate) const APP_TYPE_CM: &str = "main";

#[cfg(target_os = "macos")]
const CORE_MAIN_EXIT_SUCCESS: i32 = 0;
#[cfg(target_os = "macos")]
const CORE_MAIN_EXIT_FAILURE: i32 = 1;

// Do not remove the following constants.
// Uncomment them when they are used.
// pub(crate) const APP_TYPE_DESKTOP_REMOTE: &str = "remote";
// pub(crate) const APP_TYPE_DESKTOP_FILE_TRANSFER: &str = "file transfer";
// pub(crate) const APP_TYPE_DESKTOP_PORT_FORWARD: &str = "port forward";

pub type FlutterSession = Arc<Session<FlutterHandler>>;

lazy_static::lazy_static! {
    pub(crate) static ref CUR_SESSION_ID: RwLock<SessionID> = Default::default(); // For desktop only
    static ref GLOBAL_EVENT_STREAM: RwLock<HashMap<String, StreamSink<String>>> = Default::default(); // rust to dart event channel
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
struct LocalUvcCapture {
    stop: Arc<AtomicBool>,
    running: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
    owner: Option<SessionID>,
    screenshot_request: Arc<std::sync::Mutex<Option<SessionID>>>,
    recording_requested: Arc<AtomicBool>,
    recording_context: Arc<std::sync::Mutex<Option<(SessionID, String)>>>,
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
struct LocalUvcThreadRunningGuard(Arc<AtomicBool>);

#[cfg(not(any(target_os = "android", target_os = "ios")))]
impl LocalUvcThreadRunningGuard {
    fn new(running: Arc<AtomicBool>) -> Self {
        running.store(true, Ordering::Release);
        Self(running)
    }
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
impl Drop for LocalUvcThreadRunningGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
lazy_static::lazy_static! {
    static ref LOCAL_UVC_CAPTURE: std::sync::Mutex<Option<LocalUvcCapture>> =
        std::sync::Mutex::new(None);
    static ref LOCAL_UVC_FRAME_COUNT: AtomicUsize = AtomicUsize::new(0);
}

#[cfg(target_os = "windows")]
lazy_static::lazy_static! {
    pub static ref TEXTURE_RGBA_RENDERER_PLUGIN: Result<Library, LibError> = load_plugin_in_app_path("texture_rgba_renderer_plugin.dll");
}

#[cfg(target_os = "linux")]
lazy_static::lazy_static! {
    pub static ref TEXTURE_RGBA_RENDERER_PLUGIN: Result<Library, LibError> = Library::open("libtexture_rgba_renderer_plugin.so");
}

#[cfg(target_os = "macos")]
lazy_static::lazy_static! {
    pub static ref TEXTURE_RGBA_RENDERER_PLUGIN: Result<Library, LibError> = Library::open_self();
}

#[cfg(target_os = "windows")]
lazy_static::lazy_static! {
    pub static ref TEXTURE_GPU_RENDERER_PLUGIN: Result<Library, LibError> = load_plugin_in_app_path("flutter_gpu_texture_renderer_plugin.dll");
}

// Move this function into `src/platform/windows.rs` if there're more calls to load plugins.
// Load dll with full path.
#[cfg(target_os = "windows")]
fn load_plugin_in_app_path(dll_name: &str) -> Result<Library, LibError> {
    match std::env::current_exe() {
        Ok(exe_file) => {
            if let Some(cur_dir) = exe_file.parent() {
                let full_path = cur_dir.join(dll_name);
                if !full_path.exists() {
                    Err(LibError::OpeningLibraryError(IoError::new(
                        IoErrorKind::NotFound,
                        format!("{} not found", dll_name),
                    )))
                } else {
                    Library::open(full_path)
                }
            } else {
                Err(LibError::OpeningLibraryError(IoError::new(
                    IoErrorKind::Other,
                    format!(
                        "Invalid exe parent for {}",
                        exe_file.to_string_lossy().as_ref()
                    ),
                )))
            }
        }
        Err(e) => Err(LibError::OpeningLibraryError(e)),
    }
}

/// FFI for rustdesk core's main entry.
/// Return true if the app should continue running with UI(possibly Flutter), false if the app should exit.
/// On macOS, command-only paths exit here because the Swift caller ignores
/// the return value; update failures must therefore use a non-zero exit status.
#[cfg(not(windows))]
#[no_mangle]
pub extern "C" fn rustdesk_core_main() -> bool {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        use hbb_common::libc;

        // Native runners bypass Rust's startup, which normally ignores SIGPIPE.
        if unsafe { libc::signal(libc::SIGPIPE, libc::SIG_IGN) } == libc::SIG_ERR {
            eprintln!("Failed to ignore SIGPIPE: {}", std::io::Error::last_os_error());
            std::process::exit(1);
        }
    }
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    match crate::core_main::core_main() {
        Some(crate::core_main::CoreMainAction::StartUi(_)) => return true,
        Some(crate::core_main::CoreMainAction::ExitFailure(err)) => {
            eprintln!("Command failed: {err}");
            log::error!("Command failed: {err}");
            #[cfg(target_os = "macos")]
            std::process::exit(CORE_MAIN_EXIT_FAILURE);
        }
        None => {
            #[cfg(target_os = "macos")]
            std::process::exit(CORE_MAIN_EXIT_SUCCESS);
        }
    }
    #[cfg(not(target_os = "macos"))]
    false
}

#[cfg(target_os = "macos")]
#[no_mangle]
pub extern "C" fn handle_applicationShouldOpenUntitledFile() {
    crate::platform::macos::handle_application_should_open_untitled_file();
}

#[cfg(windows)]
#[no_mangle]
pub extern "C" fn rustdesk_core_main_args(args_len: *mut c_int) -> *mut *mut c_char {
    unsafe { std::ptr::write(args_len, 0) };
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        match crate::core_main::core_main() {
            Some(crate::core_main::CoreMainAction::StartUi(args)) => {
                return rust_args_to_c_args(args, args_len);
            }
            Some(crate::core_main::CoreMainAction::ExitFailure(err)) => {
                log::error!("Command failed: {err}");
            }
            None => {}
        }
        return std::ptr::null_mut() as _;
    }
    #[cfg(any(target_os = "android", target_os = "ios"))]
    return std::ptr::null_mut() as _;
}

#[cfg(windows)]
#[no_mangle]
pub extern "C" fn rustdesk_is_disable_installation() -> c_int {
    hbb_common::config::is_disable_installation() as c_int
}

// https://gist.github.com/iskakaushik/1c5b8aa75c77479c33c4320913eebef6
#[cfg(windows)]
fn rust_args_to_c_args(args: Vec<String>, outlen: *mut c_int) -> *mut *mut c_char {
    let mut v = vec![];

    // Let's fill a vector with null-terminated strings
    for s in args {
        match CString::new(s) {
            Ok(s) => v.push(s),
            Err(_) => return std::ptr::null_mut() as _,
        }
    }

    // Turning each null-terminated string into a pointer.
    // `into_raw` takes ownershop, gives us the pointer and does NOT drop the data.
    let mut out = v.into_iter().map(|s| s.into_raw()).collect::<Vec<_>>();

    // Make sure we're not wasting space.
    out.shrink_to_fit();
    debug_assert!(out.len() == out.capacity());

    // Get the pointer to our vector.
    let len = out.len();
    let ptr = out.as_mut_ptr();
    std::mem::forget(out);

    // Let's write back the length the caller can expect
    unsafe { std::ptr::write(outlen, len as c_int) };

    // Finally return the data
    ptr
}

#[no_mangle]
pub unsafe extern "C" fn free_c_args(ptr: *mut *mut c_char, len: c_int) {
    let len = len as usize;

    // Get back our vector.
    // Previously we shrank to fit, so capacity == length.
    let v = Vec::from_raw_parts(ptr, len, len);

    // Now drop one string at a time.
    for elem in v {
        let s = CString::from_raw(elem);
        std::mem::drop(s);
    }

    // Afterwards the vector will be dropped and thus freed.
}

#[cfg(windows)]
#[no_mangle]
pub unsafe extern "C" fn get_rustdesk_app_name(buffer: *mut u16, length: i32) -> i32 {
    let name = crate::platform::wide_string(&crate::get_app_name());
    if length > name.len() as i32 {
        std::ptr::copy_nonoverlapping(name.as_ptr(), buffer, name.len());
        return 0;
    }
    -1
}

#[derive(Default)]
struct SessionHandler {
    event_stream: Option<StreamSink<EventToUI>>,
    // displays of current session.
    // We need this variable to check if the display is in use before pushing rgba to flutter.
    displays: Vec<usize>,
    renderer: VideoRenderer,
    local_uvc_active: bool,
    local_uvc_video_paused: bool,
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum RenderType {
    PixelBuffer,
    #[cfg(feature = "vram")]
    Texture,
}

#[derive(Clone)]
pub struct FlutterHandler {
    // ui session id -> display handler data
    session_handlers: Arc<RwLock<HashMap<SessionID, SessionHandler>>>,
    display_rgbas: Arc<RwLock<HashMap<usize, RgbaData>>>,
    peer_info: Arc<RwLock<PeerInfo>>,
    use_texture_render: Arc<AtomicBool>,
}

impl Default for FlutterHandler {
    fn default() -> Self {
        Self {
            session_handlers: Default::default(),
            display_rgbas: Default::default(),
            peer_info: Default::default(),
            use_texture_render: Arc::new(
                AtomicBool::new(crate::ui_interface::use_texture_render()),
            ),
        }
    }
}

#[derive(Default, Clone)]
struct RgbaData {
    // SAFETY: [rgba] is guarded by [rgba_valid], and it's safe to reach [rgba] with `rgba_valid == true`.
    // We must check the `rgba_valid` before reading [rgba].
    data: Vec<u8>,
    valid: bool,
}

pub type FlutterRgbaRendererPluginOnRgba = unsafe extern "C" fn(
    texture_rgba: *mut c_void,
    buffer: *const u8,
    len: c_int,
    width: c_int,
    height: c_int,
    dst_rgba_stride: c_int,
);

// Shared low-level upload path for remote decoded frames and local UVC frames.
// The input buffer is borrowed only for the duration of the native upload;
// callers retain ownership and no intermediate frame copy is introduced.
#[inline]
unsafe fn update_rgba_texture(
    on_rgba: &FlutterRgbaRendererPluginOnRgba,
    texture_ptr: usize,
    data: &[u8],
    width: usize,
    height: usize,
    dst_rgba_stride: usize,
) {
    (*on_rgba)(
        texture_ptr as *mut c_void,
        data.as_ptr(),
        data.len() as c_int,
        width as c_int,
        height as c_int,
        dst_rgba_stride as c_int,
    );
}

#[cfg(feature = "vram")]
pub type FlutterGpuTextureRendererPluginCApiSetTexture =
    unsafe extern "C" fn(output: *mut c_void, texture: *mut c_void);

#[cfg(feature = "vram")]
pub type FlutterGpuTextureRendererPluginCApiGetAdapterLuid = unsafe extern "C" fn() -> i64;

#[cfg(all(target_os = "windows", feature = "vram"))]
#[link(name = "dwmapi")]
extern "system" {
    fn DwmFlush() -> i32;
}

#[cfg(all(target_os = "windows", feature = "vram"))]
#[repr(C)]
#[derive(Default, Clone, Copy)]
struct UvcD3D11RuntimeStats {
    read_sample_calls: u64,
    read_sample_total_ms: u64,
    read_sample_max_ms: u64,
    samples_received: u64,
    null_samples: u64,
    stream_ticks: u64,
    no_writable_slot: u64,
    blocked_gpu_slots: u64,
    blocked_ready_slots: u64,
    blits_submitted: u64,
    query_pending_polls: u64,
    queries_completed: u64,
    query_latency_total_ms: u64,
    query_latency_max_ms: u64,
    pending_slots_peak: u64,
    outputs_handed_out: u64,
    ready_frames_dropped: u64,
    sample_timestamp_delta_count: u64,
    sample_timestamp_delta_total_100ns: u64,
    sample_timestamp_delta_min_100ns: u64,
    sample_timestamp_delta_max_100ns: u64,
}

#[cfg(all(target_os = "windows", feature = "vram"))]
extern "C" {
    fn uvc_d3d11_open(
        camera_symbolic_link: *const c_char,
        width: u32,
        height: u32,
        fps: u32,
        adapter_luid: i64,
        preferred_format: *const c_char,
        out_handle: *mut *mut c_void,
        error: *mut c_char,
        error_capacity: u32,
    ) -> i32;
    fn uvc_d3d11_read(
        handle: *mut c_void,
        out_texture: *mut *mut c_void,
        error: *mut c_char,
        error_capacity: u32,
    ) -> i32;
    fn uvc_d3d11_get_stats(handle: *mut c_void, out_stats: *mut UvcD3D11RuntimeStats);
    fn uvc_d3d11_readback(
        handle: *mut c_void,
        destination: *mut u8,
        destination_capacity: u32,
        error: *mut c_char,
        error_capacity: u32,
    ) -> i32;
    fn uvc_d3d11_get_mode(handle: *mut c_void) -> i32;
    fn uvc_d3d11_get_input_format(handle: *mut c_void) -> i32;
    fn uvc_d3d11_close(handle: *mut c_void);
}

pub(super) type TextureRgbaPtr = usize;

struct DisplaySessionInfo {
    // TextureRgba pointer in flutter native.
    texture_rgba_ptr: TextureRgbaPtr,
    size: (usize, usize),
    #[cfg(feature = "vram")]
    gpu_output_ptr: usize,
    notify_render_type: Option<RenderType>,
}

// Video Texture Renderer in Flutter
#[derive(Clone)]
struct VideoRenderer {
    is_support_multi_ui_session: bool,
    map_display_sessions: Arc<RwLock<HashMap<usize, DisplaySessionInfo>>>,
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    on_rgba_func: Option<Symbol<'static, FlutterRgbaRendererPluginOnRgba>>,
    #[cfg(feature = "vram")]
    on_texture_func: Option<Symbol<'static, FlutterGpuTextureRendererPluginCApiSetTexture>>,
}

impl Default for VideoRenderer {
    fn default() -> Self {
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        let on_rgba_func = match &*TEXTURE_RGBA_RENDERER_PLUGIN {
            Ok(lib) => {
                let find_sym_res = unsafe {
                    lib.symbol::<FlutterRgbaRendererPluginOnRgba>("FlutterRgbaRendererPluginOnRgba")
                };
                match find_sym_res {
                    Ok(sym) => Some(sym),
                    Err(e) => {
                        log::error!("Failed to find symbol FlutterRgbaRendererPluginOnRgba, {e}");
                        None
                    }
                }
            }
            Err(e) => {
                log::error!("Failed to load texture rgba renderer plugin, {e}");
                None
            }
        };
        #[cfg(feature = "vram")]
        let on_texture_func = match &*TEXTURE_GPU_RENDERER_PLUGIN {
            Ok(lib) => {
                let find_sym_res = unsafe {
                    lib.symbol::<FlutterGpuTextureRendererPluginCApiSetTexture>(
                        "FlutterGpuTextureRendererPluginCApiSetTexture",
                    )
                };
                match find_sym_res {
                    Ok(sym) => Some(sym),
                    Err(e) => {
                        log::error!("Failed to find symbol FlutterGpuTextureRendererPluginCApiSetTexture, {e}");
                        None
                    }
                }
            }
            Err(e) => {
                log::error!("Failed to load texture gpu renderer plugin, {e}");
                None
            }
        };

        Self {
            map_display_sessions: Default::default(),
            is_support_multi_ui_session: false,
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            on_rgba_func,
            #[cfg(feature = "vram")]
            on_texture_func,
        }
    }
}

impl VideoRenderer {
    #[inline]
    fn set_size(&mut self, display: usize, width: usize, height: usize) {
        let mut sessions_lock = self.map_display_sessions.write().unwrap();
        if let Some(info) = sessions_lock.get_mut(&display) {
            info.size = (width, height);
            info.notify_render_type = None;
        } else {
            sessions_lock.insert(
                display,
                DisplaySessionInfo {
                    texture_rgba_ptr: usize::default(),
                    size: (width, height),
                    #[cfg(feature = "vram")]
                    gpu_output_ptr: usize::default(),
                    notify_render_type: None,
                },
            );
        }
    }

    fn register_pixelbuffer_texture(&self, display: usize, ptr: usize) {
        let mut sessions_lock = self.map_display_sessions.write().unwrap();
        if ptr == 0 {
            if let Some(info) = sessions_lock.get_mut(&display) {
                if info.texture_rgba_ptr != usize::default() {
                    info.texture_rgba_ptr = usize::default();
                }
                #[cfg(feature = "vram")]
                if info.gpu_output_ptr != usize::default() {
                    return;
                }
            }
            sessions_lock.remove(&display);
        } else {
            if let Some(info) = sessions_lock.get_mut(&display) {
                if info.texture_rgba_ptr != usize::default()
                    && info.texture_rgba_ptr != ptr as TextureRgbaPtr
                {
                    log::warn!(
                        "texture_rgba_ptr is not null and not equal to ptr, replace {} to {}",
                        info.texture_rgba_ptr,
                        ptr
                    );
                }
                info.texture_rgba_ptr = ptr as _;
                info.notify_render_type = None;
            } else {
                if ptr != 0 {
                    sessions_lock.insert(
                        display,
                        DisplaySessionInfo {
                            texture_rgba_ptr: ptr as _,
                            size: (0, 0),
                            #[cfg(feature = "vram")]
                            gpu_output_ptr: usize::default(),
                            notify_render_type: None,
                        },
                    );
                }
            }
        }
    }

    #[cfg(feature = "vram")]
    pub fn register_gpu_output(&self, display: usize, ptr: usize) {
        let mut sessions_lock = self.map_display_sessions.write().unwrap();
        if ptr == 0 {
            if let Some(info) = sessions_lock.get_mut(&display) {
                if info.gpu_output_ptr != usize::default() {
                    info.gpu_output_ptr = usize::default();
                }
                if info.texture_rgba_ptr != usize::default() {
                    return;
                }
            }
            sessions_lock.remove(&display);
        } else {
            if let Some(info) = sessions_lock.get_mut(&display) {
                if info.gpu_output_ptr != usize::default() && info.gpu_output_ptr != ptr {
                    log::error!(
                        "gpu_output_ptr is not null and not equal to ptr, relace {} to {}",
                        info.gpu_output_ptr,
                        ptr
                    );
                }
                info.gpu_output_ptr = ptr as _;
                info.notify_render_type = None;
            } else {
                if ptr != usize::default() {
                    sessions_lock.insert(
                        display,
                        DisplaySessionInfo {
                            texture_rgba_ptr: usize::default(),
                            size: (0, 0),
                            gpu_output_ptr: ptr,
                            notify_render_type: None,
                        },
                    );
                }
            }
        }
    }

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    pub fn on_rgba(&self, display: usize, rgba: &scrap::ImageRgb) -> bool {
        let mut write_lock = self.map_display_sessions.write().unwrap();
        let opt_info = if !self.is_support_multi_ui_session {
            write_lock.values_mut().next()
        } else {
            write_lock.get_mut(&display)
        };
        let Some(info) = opt_info else {
            return false;
        };
        if info.texture_rgba_ptr == usize::default() {
            return false;
        }

        if info.size.0 != rgba.w || info.size.1 != rgba.h {
            log::error!(
                "width/height mismatch: ({},{}) != ({},{})",
                info.size.0,
                info.size.1,
                rgba.w,
                rgba.h
            );
            // Peer info's handling is async and may be late than video frame's handling
            // Allow peer info not set, but not allow wrong width/height for correct local cursor position
            if info.size != (0, 0) {
                return false;
            }
        }
        if let Some(func) = &self.on_rgba_func {
            unsafe {
                update_rgba_texture(
                    &**func,
                    info.texture_rgba_ptr,
                    &rgba.raw,
                    rgba.w,
                    rgba.h,
                    rgba.align(),
                );
            }
        }
        if info.notify_render_type != Some(RenderType::PixelBuffer) {
            info.notify_render_type = Some(RenderType::PixelBuffer);
            true
        } else {
            false
        }
    }

    #[cfg(feature = "vram")]
    pub fn on_texture(&self, display: usize, texture: *mut c_void) -> bool {
        let mut write_lock = self.map_display_sessions.write().unwrap();
        let opt_info = if !self.is_support_multi_ui_session {
            write_lock.values_mut().next()
        } else {
            write_lock.get_mut(&display)
        };
        let Some(info) = opt_info else {
            return false;
        };
        if info.gpu_output_ptr == usize::default() {
            return false;
        }
        if let Some(func) = &self.on_texture_func {
            unsafe { func(info.gpu_output_ptr as _, texture) };
        }
        if info.notify_render_type != Some(RenderType::Texture) {
            info.notify_render_type = Some(RenderType::Texture);
            true
        } else {
            false
        }
    }

    pub fn reset_all_display_render_type(&self) {
        let mut write_lock = self.map_display_sessions.write().unwrap();
        write_lock
            .values_mut()
            .map(|v| v.notify_render_type = None)
            .count();
    }
}

impl SessionHandler {
    pub fn on_waiting_for_image_dialog_show(&self) {
        self.renderer.reset_all_display_render_type();
        // rgba array render will notify every frame
    }
}

impl FlutterHandler {
    /// Push an event to all the event queues.
    /// An event is stored as json in the event queues.
    ///
    /// # Arguments
    ///
    /// * `name` - The name of the event.
    /// * `event` - Fields of the event content.
    pub fn push_event<V>(&self, name: &str, event: &[(&str, V)], excludes: &[&SessionID])
    where
        V: Sized + Serialize + Clone,
    {
        self.push_event_(name, event, &[], excludes);
    }

    pub fn push_event_to<V>(&self, name: &str, event: &[(&str, V)], include: &[&SessionID])
    where
        V: Sized + Serialize + Clone,
    {
        self.push_event_(name, event, include, &[]);
    }

    pub fn push_event_<V>(
        &self,
        name: &str,
        event: &[(&str, V)],
        includes: &[&SessionID],
        excludes: &[&SessionID],
    ) where
        V: Sized + Serialize + Clone,
    {
        let mut h: HashMap<&str, serde_json::Value> =
            event.iter().map(|(k, v)| (*k, json!(*v))).collect();
        debug_assert!(h.get("name").is_none());
        h.insert("name", json!(name));
        let out = serde_json::ser::to_string(&h).unwrap_or("".to_owned());
        for (sid, session) in self.session_handlers.read().unwrap().iter() {
            let mut push = false;
            if includes.is_empty() {
                if !excludes.contains(&sid) {
                    push = true;
                }
            } else {
                if includes.contains(&sid) {
                    push = true;
                }
            }
            if push {
                if let Some(stream) = &session.event_stream {
                    stream.add(EventToUI::Event(out.clone()));
                }
            }
        }
    }

    pub(crate) fn close_event_stream(&self, session_id: SessionID) {
        // to-do: Make sure the following logic is correct.
        // No need to remove the display handler, because it will be removed when the connection is closed.
        if let Some(session) = self.session_handlers.write().unwrap().get_mut(&session_id) {
            try_send_close_event(&session.event_stream);
        }
    }

    fn make_displays_msg(displays: &Vec<DisplayInfo>) -> String {
        let mut msg_vec = Vec::new();
        for ref d in displays.iter() {
            let mut h: HashMap<&str, i32> = Default::default();
            h.insert("x", d.x);
            h.insert("y", d.y);
            h.insert("width", d.width);
            h.insert("height", d.height);
            h.insert("cursor_embedded", if d.cursor_embedded { 1 } else { 0 });
            if let Some(original_resolution) = d.original_resolution.as_ref() {
                h.insert("original_width", original_resolution.width);
                h.insert("original_height", original_resolution.height);
            }
            // Don't convert scale (x 100) to i32 directly.
            // (d.scale * 100.0f64) as i32 may produces inaccuracies.
            //
            // Example: GNOME Wayland with Fractional Scaling enabled:
            // - Physical resolution: 2560x1600
            // - Logical resolution: 1074x1065
            // - Scale factor: 150%
            // Passing physical dimensions and scale factor prevents accurate logical resolution calculation
            // since 2560/1.5 = 1706.666... (rounded to 1706.67) and 1600/1.5 = 1066.666... (rounded to 1066.67)
            // h.insert("scale", (d.scale * 100.0f64) as i32);

            // Send scaled_width for accurate logical scale calculation.
            if d.scale > 0.0 {
                let scaled_width = (d.width as f64 / d.scale).round() as i32;
                h.insert("scaled_width", scaled_width);
            }
            msg_vec.push(h);
        }
        serde_json::ser::to_string(&msg_vec).unwrap_or("".to_owned())
    }

    pub fn update_use_texture_render(&self) {
        self.use_texture_render
            .store(crate::ui_interface::use_texture_render(), Ordering::Relaxed);
        self.display_rgbas.write().unwrap().clear();
    }
}

impl InvokeUiSession for FlutterHandler {
    // On the event stream, so that it keeps its order with the cursor_id events around it.
    fn set_cursor_data(&self, cd: CursorData) {
        let colors = cd.colors.to_vec();
        for session in self.session_handlers.read().unwrap().values() {
            if let Some(stream) = &session.event_stream {
                stream.add(EventToUI::Cursor {
                    id: cd.id.to_string(),
                    hotx: cd.hotx,
                    hoty: cd.hoty,
                    width: cd.width,
                    height: cd.height,
                    colors: colors.clone(),
                });
            }
        }
    }

    fn set_cursor_id(&self, id: String) {
        self.push_event("cursor_id", &[("id", &id.to_string())], &[]);
    }

    fn set_cursor_position(&self, cp: CursorPosition) {
        self.push_event(
            "cursor_position",
            &[("x", &cp.x.to_string()), ("y", &cp.y.to_string())],
            &[],
        );
    }

    /// unused in flutter, use switch_display or set_peer_info
    fn set_display(&self, _x: i32, _y: i32, _w: i32, _h: i32, _cursor_embedded: bool, _scale: f64) {}

    fn update_privacy_mode(&self) {
        self.push_event::<&str>("update_privacy_mode", &[], &[]);
    }

    fn set_permission(&self, name: &str, value: bool) {
        self.push_event("permission", &[(name, &value.to_string())], &[]);
    }

    // unused in flutter
    fn close_success(&self) {}

    fn update_quality_status(&self, status: QualityStatus) {
        const NULL: String = String::new();
        self.push_event(
            "update_quality_status",
            &[
                ("speed", &status.speed.map_or(NULL, |it| it)),
                (
                    "fps",
                    &serde_json::ser::to_string(&status.fps).unwrap_or(NULL.to_owned()),
                ),
                ("delay", &status.delay.map_or(NULL, |it| it.to_string())),
                (
                    "target_bitrate",
                    &status.target_bitrate.map_or(NULL, |it| it.to_string()),
                ),
                (
                    "codec_format",
                    &status.codec_format.map_or(NULL, |it| it.to_string()),
                ),
                ("chroma", &status.chroma.map_or(NULL, |it| it.to_string())),
            ],
            &[],
        );
    }

    fn set_connection_type(&self, is_secured: bool, direct: bool, stream_type: &str) {
        self.push_event(
            "connection_ready",
            &[
                ("secure", &is_secured.to_string()),
                ("direct", &direct.to_string()),
                ("stream_type", &stream_type.to_string()),
            ],
            &[],
        );
    }

    fn set_fingerprint(&self, fingerprint: String) {
        self.push_event("fingerprint", &[("fingerprint", &fingerprint)], &[]);
    }

    fn job_error(&self, id: i32, err: String, file_num: i32) {
        self.push_event(
            "job_error",
            &[
                ("id", &id.to_string()),
                ("err", &err),
                ("file_num", &file_num.to_string()),
            ],
            &[],
        );
    }

    fn job_done(&self, id: i32, file_num: i32) {
        self.push_event(
            "job_done",
            &[("id", &id.to_string()), ("file_num", &file_num.to_string())],
            &[],
        );
    }

    // unused in flutter
    fn clear_all_jobs(&self) {}

    fn load_last_job(&self, _cnt: i32, job_json: &str, _auto_start: bool) {
        self.push_event("load_last_job", &[("value", job_json)], &[]);
    }

    fn update_folder_files(
        &self,
        id: i32,
        entries: &Vec<FileEntry>,
        path: String,
        #[allow(unused_variables)] is_local: bool,
        only_count: bool,
    ) {
        // TODO opt
        if only_count {
            self.push_event(
                "update_folder_files",
                &[("info", &make_fd_flutter(id, entries, only_count))],
                &[],
            );
        } else {
            self.push_event(
                "file_dir",
                &[
                    ("is_local", "false"),
                    ("value", &crate::common::make_fd_to_json(id, path, entries)),
                ],
                &[],
            );
        }
    }

    fn update_empty_dirs(&self, res: ReadEmptyDirsResponse) {
        self.push_event(
            "empty_dirs",
            &[
                ("is_local", "false"),
                (
                    "value",
                    &crate::common::make_empty_dirs_response_to_json(&res),
                ),
            ],
            &[],
        );
    }

    // unused in flutter
    fn update_transfer_list(&self) {}

    // unused in flutter // TEST flutter
    fn confirm_delete_files(&self, _id: i32, _i: i32, _name: String) {}

    fn override_file_confirm(
        &self,
        id: i32,
        file_num: i32,
        to: String,
        is_upload: bool,
        is_identical: bool,
    ) {
        self.push_event(
            "override_file_confirm",
            &[
                ("id", &id.to_string()),
                ("file_num", &file_num.to_string()),
                ("read_path", &to),
                ("is_upload", &is_upload.to_string()),
                ("is_identical", &is_identical.to_string()),
            ],
            &[],
        );
    }

    fn job_progress(&self, id: i32, file_num: i32, speed: f64, finished_size: f64) {
        self.push_event(
            "job_progress",
            &[
                ("id", &id.to_string()),
                ("file_num", &file_num.to_string()),
                ("speed", &speed.to_string()),
                ("finished_size", &finished_size.to_string()),
            ],
            &[],
        );
    }

    // unused in flutter
    fn adapt_size(&self) {}

    #[inline]
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    fn on_rgba(&self, display: usize, rgba: &mut scrap::ImageRgb) {
        let use_texture_render = self.use_texture_render.load(Ordering::Relaxed);
        self.on_rgba_flutter_texture_render(use_texture_render, display, rgba);
        if !use_texture_render {
            self.on_rgba_soft_render(display, rgba);
        }
    }

    #[inline]
    #[cfg(any(target_os = "android", target_os = "ios"))]
    fn on_rgba(&self, display: usize, rgba: &mut scrap::ImageRgb) {
        self.on_rgba_soft_render(display, rgba);
    }

    #[inline]
    #[cfg(feature = "vram")]
    fn on_texture(&self, display: usize, texture: *mut c_void) {
        if !self.use_texture_render.load(Ordering::Relaxed) {
            return;
        }
        for (_, session) in self.session_handlers.read().unwrap().iter() {
            if session.renderer.on_texture(display, texture) {
                if let Some(stream) = &session.event_stream {
                    stream.add(EventToUI::Texture(display, true));
                }
            }
        }
    }

    fn set_peer_info(&self, pi: &PeerInfo) {
        let displays = Self::make_displays_msg(&pi.displays);
        let mut features: HashMap<&str, bool> = Default::default();
        for ref f in pi.features.iter() {
            features.insert("privacy_mode", f.privacy_mode);
        }
        // compatible with 1.1.9
        if get_version_number(&pi.version) < get_version_number("1.2.0") {
            features.insert("privacy_mode", false);
        }
        let features = serde_json::ser::to_string(&features).unwrap_or("".to_owned());
        let resolutions = serialize_resolutions(&pi.resolutions.resolutions);
        *self.peer_info.write().unwrap() = pi.clone();
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        let is_support_multi_ui_session = crate::common::is_support_multi_ui_session(&pi.version);
        #[cfg(any(target_os = "android", target_os = "ios"))]
        let is_support_multi_ui_session = false;
        self.session_handlers
            .write()
            .unwrap()
            .values_mut()
            .for_each(|h| {
                h.renderer.is_support_multi_ui_session = is_support_multi_ui_session;
            });
        self.push_event(
            "peer_info",
            &[
                ("username", &pi.username),
                ("hostname", &pi.hostname),
                ("platform", &pi.platform),
                ("sas_enabled", &pi.sas_enabled.to_string()),
                ("displays", &displays),
                ("version", &pi.version),
                ("features", &features),
                ("current_display", &pi.current_display.to_string()),
                ("resolutions", &resolutions),
                ("platform_additions", &pi.platform_additions),
            ],
            &[],
        );
    }

    fn set_displays(&self, displays: &Vec<DisplayInfo>) {
        self.peer_info.write().unwrap().displays = displays.clone();
        self.push_event(
            "sync_peer_info",
            &[("displays", &Self::make_displays_msg(displays))],
            &[],
        );
    }

    fn set_platform_additions(&self, data: &str) {
        self.push_event(
            "sync_platform_additions",
            &[("platform_additions", &data)],
            &[],
        )
    }

    fn set_multiple_windows_session(&self, sessions: Vec<WindowsSession>) {
        let mut msg_vec = Vec::new();
        let mut sessions = sessions;
        for d in sessions.drain(..) {
            let mut h: HashMap<&str, String> = Default::default();
            h.insert("sid", d.sid.to_string());
            h.insert("name", d.name);
            msg_vec.push(h);
        }
        self.push_event(
            "set_multiple_windows_session",
            &[(
                "windows_sessions",
                &serde_json::ser::to_string(&msg_vec).unwrap_or("".to_owned()),
            )],
            &[],
        );
    }

    fn is_multi_ui_session(&self) -> bool {
        self.session_handlers.read().unwrap().len() > 1
    }

    fn set_current_display(&self, disp_idx: i32) {
        if self.is_multi_ui_session() {
            return;
        }
        self.push_event(
            "follow_current_display",
            &[("display_idx", &disp_idx.to_string())],
            &[],
        );
    }

    fn on_connected(&self, _conn_type: ConnType) {}

    fn msgbox(&self, msgtype: &str, title: &str, text: &str, link: &str, retry: bool) {
        if msgtype == "custom-error-trusted-device" {
            const ERROR_DURATION_MS: u32 = 10_000;
            self.push_event(
                "toast",
                &[
                    ("type", json!("error")),
                    ("text", json!(text)),
                    ("dur_msec", json!(ERROR_DURATION_MS)),
                ],
                &[],
            );
            return;
        }
        let has_retry = if retry { "true" } else { "" };
        self.push_event(
            "msgbox",
            &[
                ("type", msgtype),
                ("title", title),
                ("text", text),
                ("link", link),
                ("hasRetry", has_retry),
            ],
            &[],
        );
    }

    fn cancel_msgbox(&self, tag: &str) {
        self.push_event("cancel_msgbox", &[("tag", tag)], &[]);
    }

    fn new_message(&self, msg: String) {
        self.push_event("chat_client_mode", &[("text", &msg)], &[]);
    }

    fn switch_display(&self, display: &SwitchDisplay) {
        let resolutions = serialize_resolutions(&display.resolutions.resolutions);
        self.push_event(
            "switch_display",
            &[
                ("display", &display.display.to_string()),
                ("x", &display.x.to_string()),
                ("y", &display.y.to_string()),
                ("width", &display.width.to_string()),
                ("height", &display.height.to_string()),
                (
                    "cursor_embedded",
                    &{
                        if display.cursor_embedded {
                            1
                        } else {
                            0
                        }
                    }
                    .to_string(),
                ),
                ("resolutions", &resolutions),
                (
                    "original_width",
                    &display.original_resolution.width.to_string(),
                ),
                (
                    "original_height",
                    &display.original_resolution.height.to_string(),
                ),
            ],
            &[],
        );
    }

    fn update_block_input_state(&self, on: bool) {
        self.push_event(
            "update_block_input_state",
            &[("input_state", if on { "on" } else { "off" })],
            &[],
        );
    }

    #[cfg(any(target_os = "android", target_os = "ios"))]
    fn clipboard(&self, content: String) {
        self.push_event("clipboard", &[("content", &content)], &[]);
    }

    fn switch_back(&self, peer_id: &str) {
        self.push_event("switch_back", &[("peer_id", peer_id)], &[]);
    }

    fn portable_service_running(&self, running: bool) {
        self.push_event(
            "portable_service_running",
            &[("running", running.to_string().as_str())],
            &[],
        );
    }

    fn on_voice_call_started(&self) {
        self.push_event::<&str>("on_voice_call_started", &[], &[]);
    }

    fn on_voice_call_closed(&self, reason: &str) {
        let _res = self.push_event("on_voice_call_closed", &[("reason", reason)], &[]);
    }

    fn on_voice_call_waiting(&self) {
        self.push_event::<&str>("on_voice_call_waiting", &[], &[]);
    }

    fn on_voice_call_incoming(&self) {
        self.push_event::<&str>("on_voice_call_incoming", &[], &[]);
    }

    #[inline]
    fn get_rgba(&self, _display: usize) -> *const u8 {
        if let Some(rgba_data) = self.display_rgbas.read().unwrap().get(&_display) {
            if rgba_data.valid {
                return rgba_data.data.as_ptr();
            }
        }
        std::ptr::null_mut()
    }

    #[inline]
    fn next_rgba(&self, _display: usize) {
        if let Some(rgba_data) = self.display_rgbas.write().unwrap().get_mut(&_display) {
            rgba_data.valid = false;
        }
    }

    fn update_record_status(&self, start: bool) {
        self.push_event("record_status", &[("start", &start.to_string())], &[]);
    }

    fn printer_request(&self, id: i32, path: String) {
        self.push_event(
            "printer_request",
            &[("id", json!(id)), ("path", json!(path))],
            &[],
        );
    }

    fn handle_screenshot_resp(&self, sid: String, msg: String) {
        match SessionID::from_str(&sid) {
            Ok(sid) => self.push_event_to("screenshot", &[("msg", json!(msg))], &[&sid]),
            Err(e) => {
                // Unreachable!
                log::error!("Failed to parse sid \"{}\", {}", sid, e);
            }
        }
    }

    fn handle_terminal_response(&self, response: TerminalResponse) {
        use base::message_proto::terminal_response::Union;

        match response.union {
            Some(Union::Opened(opened)) => {
                let mut event_data: Vec<(&str, serde_json::Value)> = vec![
                    ("type", json!("opened")),
                    ("terminal_id", json!(opened.terminal_id)),
                    ("success", json!(opened.success)),
                    ("message", json!(&opened.message)),
                    ("pid", json!(opened.pid)),
                    ("service_id", json!(&opened.service_id)),
                    (
                        "replay_terminal_output",
                        json!(opened.replay_terminal_output),
                    ),
                ];
                if !opened.persistent_sessions.is_empty() {
                    event_data.push(("persistent_sessions", json!(opened.persistent_sessions)));
                }
                self.push_event_("terminal_response", &event_data, &[], &[]);
            }
            Some(Union::Data(data)) => {
                // Decompress data if needed
                let output_data = if data.compressed {
                    hbb_common::compress::decompress(&data.data)
                } else {
                    data.data.to_vec()
                };

                let encoded = crate::encode64(&output_data);
                let event_data: Vec<(&str, serde_json::Value)> = vec![
                    ("type", json!("data")),
                    ("terminal_id", json!(data.terminal_id)),
                    ("data", json!(&encoded)),
                ];
                self.push_event_("terminal_response", &event_data, &[], &[]);
            }
            Some(Union::Closed(closed)) => {
                let event_data: Vec<(&str, serde_json::Value)> = vec![
                    ("type", json!("closed")),
                    ("terminal_id", json!(closed.terminal_id)),
                    ("exit_code", json!(closed.exit_code)),
                ];
                self.push_event_("terminal_response", &event_data, &[], &[]);
            }
            Some(Union::Error(error)) => {
                let event_data: Vec<(&str, serde_json::Value)> = vec![
                    ("type", json!("error")),
                    ("terminal_id", json!(error.terminal_id)),
                    ("message", json!(&error.message)),
                ];
                self.push_event_("terminal_response", &event_data, &[], &[]);
            }
            None => {}
            Some(_) => {
                log::warn!("Unhandled terminal response type");
            }
        }
    }
}

impl FlutterHandler {
    #[inline]
    fn on_rgba_soft_render(&self, display: usize, rgba: &mut scrap::ImageRgb) {
        // If the current rgba is not fetched by flutter, i.e., is valid.
        // We give up sending a new event to flutter.
        let mut rgba_write_lock = self.display_rgbas.write().unwrap();
        if let Some(rgba_data) = rgba_write_lock.get_mut(&display) {
            if rgba_data.valid {
                return;
            } else {
                rgba_data.valid = true;
            }
            // Return the rgba buffer to the video handler for reusing allocated rgba buffer.
            std::mem::swap::<Vec<u8>>(&mut rgba.raw, &mut rgba_data.data);
        } else {
            let mut rgba_data = RgbaData::default();
            std::mem::swap::<Vec<u8>>(&mut rgba.raw, &mut rgba_data.data);
            rgba_data.valid = true;
            rgba_write_lock.insert(display, rgba_data);
        }
        drop(rgba_write_lock);

        let mut is_sent = false;
        let is_multi_sessions = self.is_multi_ui_session();
        for h in self.session_handlers.read().unwrap().values() {
            // The soft renderer does not support multi-displays session for now.
            if h.displays.len() > 1 {
                continue;
            }
            // If there're multiple ui sessions, we only notify the ui session that has the display.
            if is_multi_sessions {
                if !h.displays.contains(&display) {
                    continue;
                }
            }
            if let Some(stream) = &h.event_stream {
                stream.add(EventToUI::Rgba(display));
                is_sent = true;
            }
        }
        // We need `is_sent` here. Because we use texture render for multi-displays session.
        //
        // Eg. We have two windows, one is display 1, the other is displays 0&1.
        // When image of display 0 is received, we will not send the event.
        //
        // 1. "display 1" will not send the event.
        // 2. "displays 0&1" will not send the event. Because it uses texutre render for now.
        if !is_sent {
            if let Some(rgba_data) = self.display_rgbas.write().unwrap().get_mut(&display) {
                rgba_data.valid = false;
            }
        }
    }

    #[inline]
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    fn on_rgba_flutter_texture_render(
        &self,
        use_texture_render: bool,
        display: usize,
        rgba: &mut scrap::ImageRgb,
    ) {
        for (_, session) in self.session_handlers.read().unwrap().iter() {
            if use_texture_render || session.displays.len() > 1 {
                if session.renderer.on_rgba(display, rgba) {
                    if let Some(stream) = &session.event_stream {
                        stream.add(EventToUI::Texture(display, false));
                    }
                }
            }
        }
    }
}

// This function is only used for the default connection session.
pub fn session_add_existed(
    peer_id: String,
    session_id: SessionID,
    displays: Vec<i32>,
    is_view_camera: bool,
) -> ResultType<()> {
    let conn_type = if is_view_camera {
        ConnType::VIEW_CAMERA
    } else {
        ConnType::DEFAULT_CONN
    };
    sessions::insert_peer_session_id(peer_id, conn_type, session_id, displays);
    Ok(())
}

/// Create a new remote session with the given id.
///
/// # Arguments
///
/// * `id` - The identifier of the remote session with prefix. Regex: [\w]*[\_]*[\d]+
/// * `is_file_transfer` - If the session is used for file transfer.
/// * `is_view_camera` - If the session is used for view camera.
/// * `is_port_forward` - If the session is used for port forward.
pub fn session_add(
    session_id: &SessionID,
    id: &str,
    is_file_transfer: bool,
    is_view_camera: bool,
    is_port_forward: bool,
    is_rdp: bool,
    is_terminal: bool,
    switch_uuid: &str,
    force_relay: bool,
    password: String,
    is_shared_password: bool,
    conn_token: Option<String>,
    login_method: &str,
) -> ResultType<FlutterSession> {
    let conn_type = if is_file_transfer {
        ConnType::FILE_TRANSFER
    } else if is_view_camera {
        ConnType::VIEW_CAMERA
    } else if is_terminal {
        ConnType::TERMINAL
    } else if is_port_forward {
        if is_rdp {
            ConnType::RDP
        } else {
            ConnType::PORT_FORWARD
        }
    } else {
        ConnType::DEFAULT_CONN
    };

    // to-do: check the same id session.
    if let Some(session) = sessions::get_session_by_session_id(&session_id) {
        if session.lc.read().unwrap().conn_type != conn_type {
            bail!("same session id is found with different conn type?");
        }
        // The same session is added before?
        bail!("same session id is found");
    }

    LocalConfig::set_remote_id(&id);

    let mut preset_password = password.clone();
    let shared_password = if is_shared_password {
        // To achieve a flexible password application order, we don't treat shared password as a preset password.
        preset_password = Default::default();
        Some(password)
    } else {
        None
    };

    let session: Session<FlutterHandler> = Session {
        password: preset_password,
        server_keyboard_enabled: Arc::new(RwLock::new(true)),
        server_file_transfer_enabled: Arc::new(RwLock::new(true)),
        server_clipboard_enabled: Arc::new(RwLock::new(true)),
        reconnect_count: Arc::new(AtomicUsize::new(0)),
        ..Default::default()
    };

    let switch_uuid = if switch_uuid.is_empty() {
        None
    } else {
        Some(switch_uuid.to_string())
    };

    session.lc.write().unwrap().initialize(
        id.to_owned(),
        conn_type,
        switch_uuid,
        force_relay,
        get_adapter_luid(),
        shared_password,
        conn_token,
        login_method,
    );

    let session = Arc::new(session.clone());
    sessions::insert_session(session_id.to_owned(), conn_type, session.clone());

    Ok(session)
}

/// start a session with the given id.
///
/// # Arguments
///
/// * `id` - The identifier of the remote session with prefix. Regex: [\w]*[\_]*[\d]+
/// * `events2ui` - The events channel to ui.
pub fn session_start_(
    session_id: &SessionID,
    id: &str,
    event_stream: StreamSink<EventToUI>,
) -> ResultType<()> {
    // is_connected is used to indicate whether to start a peer connection. For two cases:
    // 1. "Move tab to new window"
    // 2. multi ui session within the same peer connection.
    let mut is_connected = false;
    let mut is_found = false;
    for s in sessions::get_sessions() {
        if let Some(h) = s.session_handlers.write().unwrap().get_mut(session_id) {
            is_connected = h.event_stream.is_some();
            try_send_close_event(&h.event_stream);
            h.event_stream = Some(event_stream);
            is_found = true;
            break;
        }
    }
    if !is_found {
        bail!(
            "No session with peer id {}, session id: {}",
            id,
            session_id.to_string()
        );
    }

    if let Some(session) = sessions::get_session_by_session_id(session_id) {
        let is_first_ui_session = session.session_handlers.read().unwrap().len() == 1;
        if !is_connected && is_first_ui_session {
            log::info!(
                "Session {} start, use texture render: {}",
                id,
                session.use_texture_render.load(Ordering::Relaxed)
            );
            let session = (*session).clone();
            std::thread::spawn(move || {
                let round = session.connection_round_state.lock().unwrap().new_round();
                io_loop(session, round);
            });
        }
        Ok(())
    } else {
        bail!("No session with peer id {}", id)
    }
}

#[inline]
fn try_send_close_event(event_stream: &Option<StreamSink<EventToUI>>) {
    if let Some(stream) = &event_stream {
        stream.add(EventToUI::Event("close".to_owned()));
    }
}

#[cfg(not(target_os = "ios"))]
pub fn update_text_clipboard_required() {
    let is_required = sessions::get_sessions()
        .iter()
        .filter(|s| s.connection_round_state.lock().unwrap().is_connected())
        .any(|s| s.is_default() && s.is_text_clipboard_required());
    #[cfg(target_os = "android")]
    let _ = scrap::android::ffi::call_clipboard_manager_enable_client_clipboard(is_required);
    Client::set_is_text_clipboard_required(is_required);
}

#[cfg(feature = "unix-file-copy-paste")]
pub fn update_file_clipboard_required() {
    let is_required = sessions::get_sessions()
        .iter()
        .filter(|s| s.connection_round_state.lock().unwrap().is_connected())
        .any(|s| s.is_default() && s.is_file_clipboard_required());
    Client::set_is_file_clipboard_required(is_required);
}

#[cfg(not(target_os = "ios"))]
pub fn send_clipboard_msg(msg: Message, _is_file: bool) {
    send_clipboard_msg_impl(msg, _is_file, None);
}

// `except_session_id` is the session the content came from, to avoid sending it back.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub fn send_clipboard_msg_to_other_sessions(msg: Message, except_session_id: u64) {
    send_clipboard_msg_impl(msg, false, Some(except_session_id));
}

#[cfg(not(target_os = "ios"))]
fn send_clipboard_msg_impl(msg: Message, _is_file: bool, except_session_id: Option<u64>) {
    for s in sessions::get_sessions() {
        if !s.is_default() {
            continue;
        }
        if let Some(except_session_id) = except_session_id {
            if s.lc.read().unwrap().session_id == except_session_id {
                continue;
            }
        }
        #[cfg(feature = "unix-file-copy-paste")]
        if _is_file {
            if crate::is_support_file_copy_paste_num(s.lc.read().unwrap().version)
                && s.is_file_clipboard_required()
            {
                s.send(Data::Message(msg.clone()));
            }
            continue;
        }
        if s.is_text_clipboard_required() {
            // Check if the client supports multi clipboards
            if let Some(message::Union::MultiClipboards(multi_clipboards)) = &msg.union {
                let version = s.ui_handler.peer_info.read().unwrap().version.clone();
                let platform = s.ui_handler.peer_info.read().unwrap().platform.clone();
                if let Some(msg_out) = crate::clipboard::get_msg_if_not_support_multi_clip(
                    &version,
                    &platform,
                    multi_clipboards,
                ) {
                    s.send(Data::Message(msg_out));
                    continue;
                }
            }
            s.send(Data::Message(msg.clone()));
        }
    }
}

// Server Side
#[cfg(not(any(target_os = "ios")))]
pub mod connection_manager {
    use std::collections::HashMap;

    #[cfg(any(target_os = "android"))]
    use hbb_common::log;
    #[cfg(any(target_os = "android"))]
    use scrap::android::call_main_service_set_by_name;
    use serde_json::json;

    use crate::ui_cm_interface::InvokeUiCM;

    use super::GLOBAL_EVENT_STREAM;

    #[derive(Clone)]
    struct FlutterHandler {}

    impl InvokeUiCM for FlutterHandler {
        //TODO port_forward
        fn add_connection(&self, client: &crate::ui_cm_interface::Client) {
            let client_json = serde_json::to_string(&client).unwrap_or("".into());
            // send to Android service, active notification no matter UI is shown or not.
            #[cfg(target_os = "android")]
            if let Err(e) =
                call_main_service_set_by_name("add_connection", Some(&client_json), None)
            {
                log::debug!("call_main_service_set_by_name fail,{}", e);
            }
            // send to UI, refresh widget
            self.push_event("add_connection", &[("client", &client_json)]);
        }

        fn remove_connection(&self, id: i32, close: bool) {
            self.push_event(
                "on_client_remove",
                &[("id", &id.to_string()), ("close", &close.to_string())],
            );
        }

        fn new_message(&self, id: i32, text: String) {
            self.push_event(
                "chat_server_mode",
                &[("id", &id.to_string()), ("text", &text)],
            );
        }

        fn change_theme(&self, dark: String) {
            self.push_event("theme", &[("dark", &dark)]);
        }

        fn change_language(&self) {
            self.push_event::<&str>("language", &[]);
        }

        fn show_elevation(&self, show: bool) {
            self.push_event("show_elevation", &[("show", &show.to_string())]);
        }

        fn update_voice_call_state(&self, client: &crate::ui_cm_interface::Client) {
            let client_json = serde_json::to_string(&client).unwrap_or("".into());
            // send to Android service, active notification no matter UI is shown or not.
            #[cfg(target_os = "android")]
            if let Err(e) =
                call_main_service_set_by_name("update_voice_call_state", Some(&client_json), None)
            {
                log::debug!("call_main_service_set_by_name fail,{}", e);
            }
            self.push_event("update_voice_call_state", &[("client", &client_json)]);
        }

        fn file_transfer_log(&self, action: &str, log: &str) {
            self.push_event("cm_file_transfer_log", &[(action, log)]);
        }
    }

    impl FlutterHandler {
        fn push_event<V>(&self, name: &str, event: &[(&str, V)])
        where
            V: Sized + serde::Serialize + Clone,
        {
            let mut h: HashMap<&str, serde_json::Value> =
                event.iter().map(|(k, v)| (*k, json!(*v))).collect();
            debug_assert!(h.get("name").is_none());
            h.insert("name", json!(name));

            if let Some(s) = GLOBAL_EVENT_STREAM.read().unwrap().get(super::APP_TYPE_CM) {
                s.add(serde_json::ser::to_string(&h).unwrap_or("".to_owned()));
            } else {
                println!(
                    "Push event {} failed. No {} event stream found.",
                    name,
                    super::APP_TYPE_CM
                );
            };
        }
    }

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    fn start_listen_ipc() {
        use crate::ui_cm_interface::{start_ipc, ConnectionManager};

        #[cfg(target_os = "linux")]
        std::thread::spawn(crate::ipc::start_pa);

        let cm = ConnectionManager {
            ui_handler: FlutterHandler {},
        };
        std::thread::spawn(move || start_ipc(cm));
    }

    #[inline]
    pub fn cm_init() {
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        start_listen_ipc();
    }

    #[cfg(target_os = "android")]
    use hbb_common::tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};

    #[cfg(target_os = "android")]
    pub fn start_channel(
        rx: UnboundedReceiver<crate::ipc::Data>,
        tx: UnboundedSender<crate::ipc::Data>,
    ) {
        use crate::ui_cm_interface::start_listen;
        let cm = crate::ui_cm_interface::ConnectionManager {
            ui_handler: FlutterHandler {},
        };
        std::thread::spawn(move || start_listen(cm, rx, tx));
    }
}

pub fn make_fd_flutter(id: i32, entries: &Vec<FileEntry>, only_count: bool) -> String {
    let mut m = serde_json::Map::new();
    m.insert("id".into(), json!(id));
    let mut a = vec![];
    let mut n: u64 = 0;
    for entry in entries {
        n += entry.size;
        if only_count {
            continue;
        }
        let mut e = serde_json::Map::new();
        e.insert("name".into(), json!(entry.name.to_owned()));
        let tmp = entry.entry_type.value();
        e.insert("type".into(), json!(if tmp == 0 { 1 } else { tmp }));
        e.insert("time".into(), json!(entry.modified_time as f64));
        e.insert("size".into(), json!(entry.size as f64));
        a.push(e);
    }
    if only_count {
        m.insert("num_entries".into(), json!(entries.len() as i32));
    } else {
        m.insert("entries".into(), json!(a));
    }
    m.insert("total_size".into(), json!(n as f64));
    serde_json::to_string(&m).unwrap_or("".into())
}

pub fn get_cur_session_id() -> SessionID {
    CUR_SESSION_ID.read().unwrap().clone()
}

pub fn get_cur_peer_id() -> String {
    sessions::get_peer_id_by_session_id(&get_cur_session_id(), ConnType::DEFAULT_CONN)
        .unwrap_or("".to_string())
}

pub fn set_cur_session_id(session_id: SessionID) {
    let mut current = CUR_SESSION_ID.write().unwrap();
    if *current != session_id {
        crate::keyboard::shortcuts::transfer_released_modifiers(&current, &session_id);
        *current = session_id;
    }
}

#[inline]
fn serialize_resolutions(resolutions: &Vec<Resolution>) -> String {
    #[derive(Debug, serde::Serialize)]
    struct ResolutionSerde {
        width: i32,
        height: i32,
    }

    let mut v = vec![];
    resolutions
        .iter()
        .map(|r| {
            v.push(ResolutionSerde {
                width: r.width,
                height: r.height,
            })
        })
        .count();
    serde_json::ser::to_string(&v).unwrap_or("".to_string())
}

fn char_to_session_id(c: *const char) -> ResultType<SessionID> {
    if c.is_null() {
        bail!("Session id ptr is null");
    }
    let cstr = unsafe { std::ffi::CStr::from_ptr(c as _) };
    let str = cstr.to_str()?;
    SessionID::from_str(str).map_err(|e| anyhow!("{:?}", e))
}

pub fn session_get_rgba_size(session_id: SessionID, display: usize) -> usize {
    if let Some(session) = sessions::get_session_by_session_id(&session_id) {
        return session
            .display_rgbas
            .read()
            .unwrap()
            .get(&display)
            .map_or(0, |rgba| rgba.data.len());
    }
    0
}

#[no_mangle]
pub extern "C" fn session_get_rgba(session_uuid_str: *const char, display: usize) -> *const u8 {
    if let Ok(session_id) = char_to_session_id(session_uuid_str) {
        if let Some(s) = sessions::get_session_by_session_id(&session_id) {
            return s.ui_handler.get_rgba(display);
        }
    }

    std::ptr::null()
}

pub fn session_next_rgba(session_id: SessionID, display: usize) {
    if let Some(s) = sessions::get_session_by_session_id(&session_id) {
        return s.ui_handler.next_rgba(display);
    }
}

#[inline]
pub fn session_set_size(session_id: SessionID, display: usize, width: usize, height: usize) {
    for s in sessions::get_sessions() {
        if let Some(h) = s
            .ui_handler
            .session_handlers
            .write()
            .unwrap()
            .get_mut(&session_id)
        {
            // If the session is the first connection, displays is not set yet.
            // `displays`` is set while switching displays or adding a new session.
            if !h.displays.contains(&display) {
                h.displays.push(display);
            }
            h.renderer.set_size(display, width, height);
            break;
        }
    }
}


/// Enumerate local video input devices for the UVC preview in the desktop client.
pub fn local_uvc_list() -> String {
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        match scrap::camera::Cameras::all_info_with_ids() {
            Ok((cameras, camera_ids)) => {
                let devices: Vec<_> = cameras
                    .into_iter()
                    .enumerate()
                    .map(|(index, camera)| {
                        let device_id = camera_ids.get(index).cloned().unwrap_or_default();
                        json!({
                            "index": index,
                            "id": device_id,
                            "name": camera.name,
                            "width": camera.width,
                            "height": camera.height,
                        })
                    })
                    .collect();
                serde_json::to_string(&devices).unwrap_or_else(|_| "[]".to_owned())
            }
            Err(e) => {
                log::warn!("Failed to enumerate local UVC devices: {e}");
                "[]".to_owned()
            }
        }
    }
    #[cfg(any(target_os = "android", target_os = "ios"))]
    {
        "[]".to_owned()
    }
}

/// Enumerate supported UVC capture modes for a selected local device.
pub fn local_uvc_formats(index: usize, stable_id: String) -> String {
    #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
    {
        match scrap::camera::Cameras::get_camera_formats_for_device(index, &stable_id) {
            Ok(formats) => {
                let values: Vec<_> = formats
                    .into_iter()
                    .map(|format| {
                        json!({
                            "width": format.width(),
                            "height": format.height(),
                            "fps": format.frame_rate(),
                            "pixel_format": format.format().to_string(),
                        })
                    })
                    .collect();
                serde_json::to_string(&values).unwrap_or_else(|_| "[]".to_owned())
            }
            Err(e) => {
                log::warn!("Failed to enumerate UVC formats for device {index}: {e}");
                "[]".to_owned()
            }
        }
    }
    #[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
    {
        let _ = (index, stable_id);
        "[]".to_owned()
    }
}


#[cfg(not(any(target_os = "android", target_os = "ios")))]
fn stop_local_uvc_capture_inner(capture: Option<LocalUvcCapture>) {
    if let Some(mut capture) = capture {
        capture.stop.store(true, Ordering::SeqCst);
        let was_recording = capture.recording_requested.swap(false, Ordering::Relaxed);
        *capture.recording_context.lock().unwrap() = None;
        if let Some(thread) = capture.thread.take() {
            if thread.join().is_err() {
                log::warn!("Local UVC capture thread panicked while stopping");
            }
        }
        if was_recording {
            if let Some(id) = capture.owner.as_ref() {
                if let Some(session) = sessions::get_session_by_session_id(id) {
                    session.ui_handler.update_record_status(false);
                }
            }
        }
        if let Some(id) = capture.screenshot_request.lock().unwrap().take() {
            if let Some(session) = sessions::get_session_by_session_id(&id) {
                session.ui_handler.handle_screenshot_resp(
                    id.to_string(),
                    "UVC capture stopped before the screenshot was ready".to_owned(),
                );
            }
        }
    }
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
fn stop_local_uvc_capture() {
    let capture = {
        let mut slot = LOCAL_UVC_CAPTURE.lock().unwrap();
        if slot.as_ref().is_some_and(|capture| capture.owner.is_none()) {
            slot.take()
        } else {
            None
        }
    };
    stop_local_uvc_capture_inner(capture);
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
fn stop_local_uvc_capture_for_session(id: &SessionID) {
    let capture = {
        let mut slot = LOCAL_UVC_CAPTURE.lock().unwrap();
        if slot.as_ref().is_some_and(|capture| capture.owner.as_ref() == Some(id)) {
            slot.take()
        } else {
            None
        }
    };
    stop_local_uvc_capture_inner(capture);
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
struct LocalUvcRecorder {
    encoder: scrap::codec::Encoder,
    recorder: scrap::record::Recorder,
    yuv: Vec<u8>,
    mid_data: Vec<u8>,
    started: std::time::Instant,
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
impl LocalUvcRecorder {
    fn new(width: usize, height: usize, peer_id: String) -> ResultType<Self> {
        use scrap::codec::{Encoder, EncoderCfg};
        use scrap::vpxcodec::{VpxEncoderConfig, VpxVideoCodecId};

        if width < 2 || height < 2 || width % 2 != 0 || height % 2 != 0 {
            bail!("UVC recording requires even frame dimensions");
        }
        let encoder = Encoder::new(
            EncoderCfg::VPX(VpxEncoderConfig {
                width: width as u32,
                height: height as u32,
                quality: 1.0,
                codec: VpxVideoCodecId::VP8,
                keyframe_interval: Some(240),
            }),
            false,
        )?;
        let recorder = scrap::record::Recorder::new(scrap::record::RecorderContext {
            server: false,
            id: peer_id,
            dir: crate::ui_interface::video_save_directory(false),
            display_idx: 0,
            camera: true,
            tx: None,
        })?;
        Ok(Self {
            encoder,
            recorder,
            yuv: Vec::new(),
            mid_data: Vec::new(),
            started: std::time::Instant::now(),
        })
    }

    fn write_frame(&mut self, frame: &scrap::PixelBuffer) -> ResultType<()> {
        use scrap::TraitPixelBuffer;
        scrap::convert_to_yuv(
            frame,
            self.encoder.yuvfmt(),
            &mut self.yuv,
            &mut self.mid_data,
        )?;
        match self.encoder.encode_to_message(
            scrap::EncodeInput::YUV(&self.yuv),
            self.started.elapsed().as_millis() as i64,
        ) {
            Ok(encoded) => {
                if let Some(union) = encoded.union.as_ref() {
                    self.recorder.write_frame(union, frame.width(), frame.height())?;
                }
            }
            Err(e) if e.is::<scrap::VpxNoOutput>() => {}
            Err(e) => return Err(e),
        }
        Ok(())
    }
}


#[cfg(all(target_os = "windows", feature = "vram"))]
fn local_uvc_start_d3d11_inner(
    index: usize,
    camera_symbolic_link: String,
    gpu_output_ptr: usize,
    width: u32,
    height: u32,
    fps: u32,
    preferred_format: String,
    owner: Option<SessionID>,
) -> ResultType<()> {
    use std::ffi::{CStr, CString};

    if gpu_output_ptr == 0 {
        bail!("Invalid UVC GPU texture output pointer");
    }
    let camera_symbolic_link = if camera_symbolic_link.is_empty() {
        bail!("Selected UVC device has no stable symbolic link");
    } else {
        CString::new(camera_symbolic_link)
    }
        .map_err(|_| anyhow!("Selected UVC device symbolic link contains an embedded NUL"))?;
    log::info!(
        "[UVC-GPU] D3D11 startup requested: device_index={}, {}x{}@{}, preferred_format={}",
        index, width, height, fps, preferred_format
    );
    let mut capture_slot = LOCAL_UVC_CAPTURE.lock().unwrap();
    if capture_slot.is_some() {
        bail!("Another UVC preview is already active in this client");
    }
    LOCAL_UVC_FRAME_COUNT.store(0, Ordering::Relaxed);

    let (set_texture, adapter_luid) = match &*TEXTURE_GPU_RENDERER_PLUGIN {
        Ok(lib) => unsafe {
            let set_texture = lib
                .symbol::<FlutterGpuTextureRendererPluginCApiSetTexture>(
                    "FlutterGpuTextureRendererPluginCApiSetTexture",
                )
                .map_err(|e| anyhow!("GPU renderer SetTexture entry point unavailable: {e}"))?;
            let get_adapter_luid = lib
                .symbol::<FlutterGpuTextureRendererPluginCApiGetAdapterLuid>(
                    "FlutterGpuTextureRendererPluginCApiGetAdapterLuid",
                )
                .map_err(|e| anyhow!("GPU renderer adapter LUID entry point unavailable: {e}"))?;
            (*set_texture, (*get_adapter_luid)())
        },
        Err(e) => bail!("Failed to load Flutter GPU texture renderer plugin: {e}"),
    };

    log::info!("[UVC-GPU] Flutter GPU renderer loaded; adapter_luid={adapter_luid:#x}");
    if adapter_luid == 0 {
        log::error!("[UVC-GPU] Flutter GPU renderer returned an invalid adapter LUID");
    }
    let preferred_format = CString::new(preferred_format)
        .map_err(|_| anyhow!("Invalid UVC pixel format"))?;
    let stop = Arc::new(AtomicBool::new(false));
    let thread_stop = stop.clone();
    let running = Arc::new(AtomicBool::new(false));
    let thread_running = running.clone();
    let screenshot_request = Arc::new(std::sync::Mutex::new(None::<SessionID>));
    let thread_screenshot_request = screenshot_request.clone();
    let recording_requested = Arc::new(AtomicBool::new(false));
    let thread_recording_requested = recording_requested.clone();
    let recording_context = Arc::new(std::sync::Mutex::new(None::<(SessionID, String)>));
    let thread_recording_context = recording_context.clone();
    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Result<(), String>>(1);

    let output_ptr = gpu_output_ptr;
    let thread = std::thread::Builder::new()
        .name("local-uvc-d3d11-capture".to_owned())
        .spawn(move || {
            let _running_guard = LocalUvcThreadRunningGuard::new(thread_running);
            // Native UVC diagnostics include per-probe COM state and mode details.
            let mut error = [0i8; 4096];
            let mut raw_handle: *mut c_void = std::ptr::null_mut();
            let open_result = unsafe {
                uvc_d3d11_open(
                    camera_symbolic_link.as_ptr(),
                    width,
                    height,
                    fps,
                    adapter_luid,
                    preferred_format.as_ptr(),
                    &mut raw_handle,
                    error.as_mut_ptr(),
                    error.len() as u32,
                )
            };
            if open_result != 0 || raw_handle.is_null() {
                let message = unsafe { CStr::from_ptr(error.as_ptr()) }
                    .to_string_lossy()
                    .into_owned();
                log::error!(
                    "[UVC-GPU] Media Foundation/D3D11 initialization failed: {}",
                    if message.is_empty() { "unknown native error" } else { &message }
                );
                let _ = ready_tx.send(Err(if message.is_empty() {
                    "Failed to initialize Media Foundation D3D11 capture".to_owned()
                } else {
                    message
                }));
                return;
            }
            log::info!("[UVC-GPU] Media Foundation/D3D11 capture initialized successfully");

            // The native handle is created, used and destroyed on this capture
            // thread so COM apartment ownership remains consistent.
            let handle = raw_handle as usize;
            let mut ready_tx = Some(ready_tx);
            let mut local_recorder: Option<LocalUvcRecorder> = None;
            let mut recorder_session: Option<SessionID> = None;
            let byte_len = match (width as usize)
                .checked_mul(height as usize)
                .and_then(|n| n.checked_mul(4))
            {
                Some(n) if n <= u32::MAX as usize => n,
                _ => {
                    let _ = ready_tx.take().map(|tx| {
                        let _ = tx.send(Err("Invalid UVC D3D11 frame dimensions".to_owned()));
                    });
                    unsafe { uvc_d3d11_close(handle as *mut c_void) };
                    return;
                }
            };
            // Allocate the staging readback buffer only when screenshots or
            // recording are first requested, then reuse it instead of allocating
            // a full frame on every recorded frame (especially costly at 4K).
            let mut bgra = Vec::new();

            // Separate native acquisition/polling time from Flutter submission
            // time so later hardware logs can identify the actual bottleneck.
            let mut stats_window_start = std::time::Instant::now();
            let mut stats_frames = 0u64;
            let mut stats_empty_reads = 0u64;
            let mut stats_read_calls = 0u64;
            let mut stats_read_total = std::time::Duration::ZERO;
            let mut stats_read_max = std::time::Duration::ZERO;
            let mut stats_set_calls = 0u64;
            let mut stats_set_total = std::time::Duration::ZERO;
            let mut stats_set_max = std::time::Duration::ZERO;
            let mut stats_dwm_flush_calls = 0u64;
            let mut stats_dwm_flush_total = std::time::Duration::ZERO;
            let mut stats_dwm_flush_max = std::time::Duration::ZERO;
            let mut stats_dwm_flush_failures = 0u64;
            macro_rules! maybe_log_uvc_stats {
                () => {{
                    if stats_window_start.elapsed() >= std::time::Duration::from_secs(5) {
                        let elapsed = stats_window_start.elapsed().as_secs_f64().max(0.001);
                        log::info!(
                            "[UVC-GPU] Runtime: fps={:.1}, frames={}, empty_reads={}, read_avg_ms={:.2}, read_max_ms={:.2}, set_texture_avg_ms={:.2}, set_texture_max_ms={:.2}, dwm_flush_avg_ms={:.2}, dwm_flush_max_ms={:.2}, dwm_flush_failures={}",
                            stats_frames as f64 / elapsed,
                            stats_frames,
                            stats_empty_reads,
                            stats_read_total.as_secs_f64() * 1000.0 / stats_read_calls.max(1) as f64,
                            stats_read_max.as_secs_f64() * 1000.0,
                            stats_set_total.as_secs_f64() * 1000.0 / stats_set_calls.max(1) as f64,
                            stats_set_max.as_secs_f64() * 1000.0,
                            stats_dwm_flush_total.as_secs_f64() * 1000.0
                                / stats_dwm_flush_calls.max(1) as f64,
                            stats_dwm_flush_max.as_secs_f64() * 1000.0,
                            stats_dwm_flush_failures,
                        );
                        let mut native = UvcD3D11RuntimeStats::default();
                        unsafe {
                            uvc_d3d11_get_stats(handle as *mut c_void, &mut native);
                        }
                        let query_avg_ms = native.query_latency_total_ms as f64
                            / native.queries_completed.max(1) as f64;
                        let sample_dt_avg_ms = native.sample_timestamp_delta_total_100ns as f64
                            / native.sample_timestamp_delta_count.max(1) as f64
                            / 10_000.0;
                        let sample_dt_min_ms = native.sample_timestamp_delta_min_100ns as f64
                            / 10_000.0;
                        let sample_dt_max_ms = native.sample_timestamp_delta_max_100ns as f64
                            / 10_000.0;
                        log::info!(
                            "[UVC-GPU] Native: read_sample_calls={}, read_sample_avg_ms={:.2}, read_sample_max_ms={}, samples={}, null_samples={}, stream_ticks={}, no_slot={}, blocked_gpu_slots={}, blocked_ready_slots={}, blits={}, query_pending_polls={}, query_completed={}, query_avg_ms={:.2}, query_max_ms={}, pending_peak={}, handed_out={}, ready_dropped={}, sample_dt_avg_ms={:.2}, sample_dt_min_ms={:.2}, sample_dt_max_ms={:.2}",
                            native.read_sample_calls,
                            native.read_sample_total_ms as f64 / native.read_sample_calls.max(1) as f64,
                            native.read_sample_max_ms,
                            native.samples_received,
                            native.null_samples,
                            native.stream_ticks,
                            native.no_writable_slot,
                            native.blocked_gpu_slots,
                            native.blocked_ready_slots,
                            native.blits_submitted,
                            native.query_pending_polls,
                            native.queries_completed,
                            query_avg_ms,
                            native.query_latency_max_ms,
                            native.pending_slots_peak,
                            native.outputs_handed_out,
                            native.ready_frames_dropped,
                            sample_dt_avg_ms,
                            sample_dt_min_ms,
                            sample_dt_max_ms,
                        );
                        stats_window_start = std::time::Instant::now();
                        stats_frames = 0;
                        stats_empty_reads = 0;
                        stats_read_calls = 0;
                        stats_read_total = std::time::Duration::ZERO;
                        stats_read_max = std::time::Duration::ZERO;
                        stats_set_calls = 0;
                        stats_set_total = std::time::Duration::ZERO;
                        stats_set_max = std::time::Duration::ZERO;
                        stats_dwm_flush_calls = 0;
                        stats_dwm_flush_total = std::time::Duration::ZERO;
                        stats_dwm_flush_max = std::time::Duration::ZERO;
                        stats_dwm_flush_failures = 0;
                    }
                }};
            }

            while !thread_stop.load(Ordering::Relaxed) {
                let mut texture: *mut c_void = std::ptr::null_mut();
                error.fill(0);
                let read_started = std::time::Instant::now();
                let read_result = unsafe {
                    uvc_d3d11_read(
                        handle as *mut c_void,
                        &mut texture,
                        error.as_mut_ptr(),
                        error.len() as u32,
                    )
                };
                let read_elapsed = read_started.elapsed();
                stats_read_calls += 1;
                stats_read_total += read_elapsed;
                stats_read_max = stats_read_max.max(read_elapsed);
                if read_result == 0 {
                    stats_empty_reads += 1;
                    maybe_log_uvc_stats!();
                    std::thread::sleep(std::time::Duration::from_millis(1));
                    continue;
                }
                if read_result < 0 || texture.is_null() {
                    let message = unsafe { CStr::from_ptr(error.as_ptr()) }
                        .to_string_lossy()
                        .into_owned();
                    let message = if message.is_empty() {
                        "Media Foundation D3D11 frame acquisition failed".to_owned()
                    } else {
                        message
                    };
                    if let Some(tx) = ready_tx.take() {
                        let _ = tx.send(Err(message.clone()));
                    } else {
                        log::error!("Local UVC D3D11 capture stopped: {message}");
                    }
                    break;
                }

                let set_texture_started = std::time::Instant::now();
                unsafe {
                    set_texture(output_ptr as *mut c_void, texture);
                }
                let set_texture_elapsed = set_texture_started.elapsed();
                stats_set_calls += 1;
                stats_set_total += set_texture_elapsed;
                stats_set_max = stats_set_max.max(set_texture_elapsed);

                // The Flutter GPU plugin exposes one shared output surface per
                // Texture. Wait for DWM to flush the just-submitted DirectX
                // update before the next frame overwrites that surface. This
                // is deliberately limited to our local UVC producer; the
                // original remote-video path remains unchanged.
                let dwm_flush_started = std::time::Instant::now();
                let dwm_flush_result = unsafe { DwmFlush() };
                let dwm_flush_elapsed = dwm_flush_started.elapsed();
                stats_dwm_flush_calls += 1;
                stats_dwm_flush_total += dwm_flush_elapsed;
                stats_dwm_flush_max = stats_dwm_flush_max.max(dwm_flush_elapsed);
                if dwm_flush_result < 0 {
                    stats_dwm_flush_failures += 1;
                }

                stats_frames += 1;
                maybe_log_uvc_stats!();

                if let Some(tx) = ready_tx.take() {
                    let mode = unsafe { uvc_d3d11_get_mode(handle as *mut c_void) };
                    let mode_name = match mode {
                        1 => "D3D11_DIRECT",
                        2 => "GPU_UPLOAD_YUY2",
                        3 => "GPU_UPLOAD_NV12",
                        _ => "D3D11_GPU",
                    };
                    let input_format = unsafe {
                        uvc_d3d11_get_input_format(handle as *mut c_void)
                    };
                    let input_format_name = match input_format {
                        1 => "YUY2",
                        2 => "NV12",
                        _ => "UNKNOWN",
                    };
                    log::info!(
                        "[UVC-GPU] Capture mode: {mode_name}, input_format={input_format_name}, {}x{}@{}, preferred_format={}",
                        width,
                        height,
                        fps,
                        preferred_format.to_string_lossy()
                    );
                    let _ = tx.send(Ok(()));
                }

                let screenshot_sid = thread_screenshot_request.lock().unwrap().take();
                let should_record = thread_recording_requested.load(Ordering::Relaxed);
                if screenshot_sid.is_some() || should_record {
                    if bgra.len() != byte_len {
                        bgra.resize(byte_len, 0);
                    }
                    error.fill(0);
                    let readback_result = unsafe {
                        uvc_d3d11_readback(
                            handle as *mut c_void,
                            bgra.as_mut_ptr(),
                            bgra.len() as u32,
                            error.as_mut_ptr(),
                            error.len() as u32,
                        )
                    };
                    if readback_result == 0 {
                        // The staging texture is BGRA8; the existing screenshot
                        // and recorder pipeline consumes RGBA8.
                        for pixel in bgra.chunks_exact_mut(4) {
                            pixel.swap(0, 2);
                        }

                        if let Some(sid) = screenshot_sid {
                            let screenshot_data = bgra.clone();
                            let screenshot_width = width;
                            let screenshot_height = height;
                            let _ = std::thread::Builder::new()
                                .name("local-uvc-d3d11-screenshot".to_owned())
                                .spawn(move || {
                                    let result = (|| -> ResultType<Vec<u8>> {
                                        let rgba = image::RgbaImage::from_raw(
                                            screenshot_width,
                                            screenshot_height,
                                            screenshot_data,
                                        ).ok_or_else(|| anyhow!("Invalid UVC screenshot frame"))?;
                                        let mut cursor = std::io::Cursor::new(Vec::new());
                                        image::DynamicImage::ImageRgba8(rgba)
                                            .write_to(&mut cursor, image::ImageOutputFormat::Png)?;
                                        Ok(cursor.into_inner())
                                    })();
                                    let message = match result {
                                        Ok(png) => {
                                            crate::client::screenshot::set_screenshot(
                                                bytes::Bytes::from(png),
                                            );
                                            String::new()
                                        }
                                        Err(e) => e.to_string(),
                                    };
                                    if let Some(session) = sessions::get_session_by_session_id(&sid) {
                                        session.ui_handler.handle_screenshot_resp(
                                            sid.to_string(),
                                            message,
                                        );
                                    }
                                });
                        }

                        if should_record && local_recorder.is_none() {
                            let context = thread_recording_context.lock().unwrap().clone();
                            if let Some((sid, peer_id)) = context {
                                match LocalUvcRecorder::new(width as usize, height as usize, peer_id) {
                                    Ok(recorder) => {
                                        local_recorder = Some(recorder);
                                        recorder_session = Some(sid);
                                    }
                                    Err(e) => {
                                        log::error!("Failed to start local UVC recording: {e}");
                                        thread_recording_requested.store(false, Ordering::Relaxed);
                                        if let Some(session) = sessions::get_session_by_session_id(&sid) {
                                            session.ui_handler.update_record_status(false);
                                        }
                                    }
                                }
                            }
                        } else if !should_record && local_recorder.is_some() {
                            local_recorder = None;
                            recorder_session = None;
                        }

                        let recording_error = local_recorder.as_mut().and_then(|recorder| {
                            let frame = scrap::PixelBuffer::new(
                                &bgra,
                                scrap::Pixfmt::RGBA,
                                width as usize,
                                height as usize,
                            );
                            recorder.write_frame(&frame).err()
                        });
                        if let Some(e) = recording_error {
                            log::error!("Local UVC D3D11 recording stopped: {e}");
                            local_recorder.take();
                            thread_recording_requested.store(false, Ordering::Relaxed);
                            if let Some(sid) = recorder_session.take() {
                                if let Some(session) = sessions::get_session_by_session_id(&sid) {
                                    session.ui_handler.update_record_status(false);
                                }
                            }
                        }
                    } else {
                        let message = unsafe { CStr::from_ptr(error.as_ptr()) }
                            .to_string_lossy()
                            .into_owned();
                        log::warn!("Local UVC D3D11 readback failed: {message}");
                        if let Some(sid) = screenshot_sid {
                            if let Some(session) = sessions::get_session_by_session_id(&sid) {
                                session.ui_handler.handle_screenshot_resp(
                                    sid.to_string(),
                                    if message.is_empty() { "UVC screenshot readback failed".to_owned() } else { message.clone() },
                                );
                            }
                        }
                    }
                } else if local_recorder.is_some() {
                    local_recorder = None;
                    recorder_session = None;
                }

                LOCAL_UVC_FRAME_COUNT.fetch_add(1, Ordering::Relaxed);
            }

            if let Some(tx) = ready_tx.take() {
                let _ = tx.send(Err("UVC D3D11 capture stopped before the first frame".to_owned()));
            }
            local_recorder.take();
            thread_recording_requested.store(false, Ordering::Relaxed);
            if let Some(sid) = recorder_session.take() {
                if let Some(session) = sessions::get_session_by_session_id(&sid) {
                    session.ui_handler.update_record_status(false);
                }
            }
            unsafe { uvc_d3d11_close(handle as *mut c_void) };
        })
        .map_err(|e| anyhow!("Failed to start UVC D3D11 capture thread: {e}"))?;

    match ready_rx.recv_timeout(std::time::Duration::from_secs(10)) {
        Ok(Ok(())) => {
            *capture_slot = Some(LocalUvcCapture {
                stop,
                running,
                thread: Some(thread),
                owner,
                screenshot_request,
                recording_requested,
                recording_context,
            });
            Ok(())
        }
        Ok(Err(e)) => {
            stop.store(true, Ordering::SeqCst);
            let _ = thread.join();
            bail!("Failed to start UVC D3D11 capture: {e}");
        }
        Err(e) => {
            stop.store(true, Ordering::SeqCst);
            let _ = thread.join();
            bail!("Timed out waiting for the first UVC D3D11 frame: {e}");
        }
    }
}

fn local_uvc_start_inner(
    index: usize,
    camera_symbolic_link: Option<String>,
    texture_ptr: usize,
    requested_format: Option<(u32, u32, u32, String)>,
    owner: Option<SessionID>,
) -> ResultType<()> {
    #[cfg(all(target_os = "windows", feature = "vram"))]
    if let Some((width, height, fps, format)) = requested_format.as_ref() {
        if let Some(preferred_format) = format.strip_prefix("gpu:") {
            return local_uvc_start_d3d11_inner(
                index,
                camera_symbolic_link.clone().unwrap_or_default(),
                texture_ptr,
                *width,
                *height,
                *fps,
                preferred_format.to_owned(),
                owner,
            );
        }
    }
    #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
    {
        use scrap::TraitPixelBuffer;

        if texture_ptr == 0 {
            bail!("Invalid local UVC texture pointer");
        }
        // Hold the slot reservation through first-frame startup so concurrent
        // windows cannot both start and overwrite the singleton capture.
        let mut capture_slot = LOCAL_UVC_CAPTURE.lock().unwrap();
        if capture_slot.is_some() {
            bail!("Another UVC preview is already active in this client");
        }
        LOCAL_UVC_FRAME_COUNT.store(0, Ordering::Relaxed);

        let on_rgba = match &*TEXTURE_RGBA_RENDERER_PLUGIN {
            Ok(lib) => unsafe {
                lib.symbol::<FlutterRgbaRendererPluginOnRgba>(
                    "FlutterRgbaRendererPluginOnRgba",
                )
                .map(|symbol| *symbol)
            }
            .map_err(|e| anyhow!("Failed to load Flutter texture renderer entry point: {e}"))?,
            Err(e) => bail!("Failed to load Flutter texture renderer plugin: {e}"),
        };

        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = stop.clone();
        let running = Arc::new(AtomicBool::new(false));
        let thread_running = running.clone();
        let screenshot_request =
            Arc::new(std::sync::Mutex::new(None::<SessionID>));
        let thread_screenshot_request = screenshot_request.clone();
        let recording_requested = Arc::new(AtomicBool::new(false));
        let thread_recording_requested = recording_requested.clone();
        let recording_context =
            Arc::new(std::sync::Mutex::new(None::<(SessionID, String)>));
        let thread_recording_context = recording_context.clone();
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Result<(), String>>(1);
        let thread = std::thread::Builder::new()
            .name("local-uvc-capture".to_owned())
            .spawn(move || {
                let _running_guard = LocalUvcThreadRunningGuard::new(thread_running);
                let capturer = match requested_format {
                    Some((width, height, fps, pixel_format)) => {
                        scrap::camera::Cameras::get_capturer_with_format(
                            index,
                            camera_symbolic_link.as_deref().unwrap_or(""),
                            width,
                            height,
                            fps,
                            &pixel_format,
                        )
                    }
                    None => scrap::camera::Cameras::get_capturer(index),
                };
                let mut capturer = match capturer {
                    Ok(capturer) => capturer,
                    Err(e) => {
                        let _ = ready_tx.send(Err(e.to_string()));
                        return;
                    }
                };
                let mut ready_tx = Some(ready_tx);
                let mut local_recorder: Option<LocalUvcRecorder> = None;
                let mut recorder_session: Option<SessionID> = None;

                while !thread_stop.load(Ordering::Relaxed) {
                    match capturer.frame(std::time::Duration::from_millis(100)) {
                        Ok(scrap::Frame::PixelBuffer(buffer)) => {
                            let width = buffer.width();
                            let height = buffer.height();
                            let Some(byte_len) = width.checked_mul(height).and_then(|n| n.checked_mul(4)) else {
                                if let Some(tx) = ready_tx.take() {
                                    let _ = tx.send(Err("Invalid UVC frame dimensions".to_owned()));
                                }
                                return;
                            };
                            let data = buffer.data();
                            if width == 0 || height == 0 || data.len() < byte_len {
                                if let Some(tx) = ready_tx.take() {
                                    let _ = tx.send(Err("Invalid UVC frame buffer".to_owned()));
                                }
                                return;
                            }
                            if width > i32::MAX as usize || height > i32::MAX as usize || byte_len > i32::MAX as usize {
                                if let Some(tx) = ready_tx.take() {
                                    let _ = tx.send(Err("UVC frame is too large".to_owned()));
                                }
                                return;
                            }

                            // CameraCapturer decodes frames as RGBA, and the Flutter
                            // desktop PixelBufferTexture also consumes RGBA8888. Pass the
                            // buffer through unchanged; swapping R/B here produces incorrect colors.
                            unsafe {
                                update_rgba_texture(
                                    &on_rgba,
                                    texture_ptr,
                                    &data[..byte_len],
                                    width,
                                    height,
                                    4,
                                );
                            }

                            // Copy a frame only when a screenshot is requested. Normal
                            // 1080p60 preview therefore has no additional per-frame copy.
                            if let Some(sid) = thread_screenshot_request.lock().unwrap().take() {
                                let screenshot_data = data[..byte_len].to_vec();
                                let screenshot_width = width as u32;
                                let screenshot_height = height as u32;
                                let _ = std::thread::Builder::new()
                                    .name("local-uvc-screenshot".to_owned())
                                    .spawn(move || {
                                        let result = (|| -> ResultType<Vec<u8>> {
                                            let rgba = image::RgbaImage::from_raw(
                                                screenshot_width,
                                                screenshot_height,
                                                screenshot_data,
                                            ).ok_or_else(|| anyhow!("Invalid UVC screenshot frame"))?;
                                            let mut cursor = std::io::Cursor::new(Vec::new());
                                            image::DynamicImage::ImageRgba8(rgba)
                                                .write_to(&mut cursor, image::ImageOutputFormat::Png)?;
                                            Ok(cursor.into_inner())
                                        })();
                                        let message = match result {
                                            Ok(png) => {
                                                crate::client::screenshot::set_screenshot(
                                                    bytes::Bytes::from(png),
                                                );
                                                String::new()
                                            }
                                            Err(e) => e.to_string(),
                                        };
                                        if let Some(session) = sessions::get_session_by_session_id(&sid) {
                                            session.ui_handler.handle_screenshot_resp(
                                                sid.to_string(),
                                                message,
                                            );
                                        }
                                    });
                            }

                            // Recording is opt-in. Encode only while the user is recording;
                            // the normal UVC preview remains a direct RGBA texture path.
                            let should_record =
                                thread_recording_requested.load(Ordering::Relaxed);
                            if should_record && local_recorder.is_none() {
                                let context = thread_recording_context.lock().unwrap().clone();
                                if let Some((sid, peer_id)) = context {
                                    match LocalUvcRecorder::new(width, height, peer_id) {
                                        Ok(recorder) => {
                                            local_recorder = Some(recorder);
                                            recorder_session = Some(sid);
                                        }
                                        Err(e) => {
                                            log::error!("Failed to start local UVC recording: {e}");
                                            thread_recording_requested.store(false, Ordering::Relaxed);
                                            if let Some(session) = sessions::get_session_by_session_id(&sid) {
                                                session.ui_handler.update_record_status(false);
                                            }
                                        }
                                    }
                                }
                            } else if !should_record && local_recorder.is_some() {
                                // Dropping Recorder finalizes the current WebM file.
                                local_recorder = None;
                                recorder_session = None;
                            }
                            let recording_error = local_recorder
                                .as_mut()
                                .and_then(|recorder| recorder.write_frame(&buffer).err());
                            if let Some(e) = recording_error {
                                log::error!("Local UVC recording stopped: {e}");
                                // Drop the recorder outside its mutable borrow so its muxer
                                // can finalize the file cleanly.
                                local_recorder.take();
                                thread_recording_requested.store(false, Ordering::Relaxed);
                                if let Some(sid) = recorder_session.take() {
                                    if let Some(session) = sessions::get_session_by_session_id(&sid) {
                                        session.ui_handler.update_record_status(false);
                                    }
                                }
                            }

                            LOCAL_UVC_FRAME_COUNT.fetch_add(1, Ordering::Relaxed);
                            if let Some(tx) = ready_tx.take() {
                                let _ = tx.send(Ok(()));
                            }
                        }
                        Ok(scrap::Frame::Texture(_)) => {
                            if let Some(tx) = ready_tx.take() {
                                let _ = tx.send(Err(
                                    "UVC capture returned an unsupported GPU texture".to_owned(),
                                ));
                            }
                            return;
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(std::time::Duration::from_millis(1));
                        }
                        Err(e) => {
                            if let Some(tx) = ready_tx.take() {
                                let _ = tx.send(Err(e.to_string()));
                                return;
                            }
                            log::warn!("Local UVC frame capture failed: {e}");
                            std::thread::sleep(std::time::Duration::from_millis(50));
                        }
                    }
                }
            })
            .map_err(|e| anyhow!("Failed to start local UVC capture thread: {e}"))?;

        match ready_rx.recv_timeout(std::time::Duration::from_secs(10)) {
            Ok(Ok(())) => {
                *capture_slot = Some(LocalUvcCapture {
                    stop,
                    running,
                    thread: Some(thread),
                    owner,
                    screenshot_request,
                    recording_requested,
                    recording_context,
                });
                Ok(())
            }
            Ok(Err(e)) => {
                stop.store(true, Ordering::SeqCst);
                let _ = thread.join();
                bail!("Failed to start local UVC capture: {e}");
            }
            Err(e) => {
                stop.store(true, Ordering::SeqCst);
                let _ = thread.join();
                bail!("Timed out waiting for the first UVC frame: {e}");
            }
        }
    }
    #[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
    {
        let _ = (index, texture_ptr, requested_format, owner);
        bail!("Local UVC preview is only supported on Windows, Linux and macOS");
    }
}

/// Start local UVC capture using the backend's default mode.
pub fn local_uvc_start(index: usize, texture_ptr: usize) -> ResultType<()> {
    local_uvc_start_inner(index, None, texture_ptr, None, None)
}

/// Start local UVC capture using an explicitly selected resolution, frame rate and pixel format.
pub fn local_uvc_start_with_format(
    index: usize,
    camera_symbolic_link: String,
    width: u32,
    height: u32,
    fps: u32,
    pixel_format: String,
    texture_ptr: usize,
    owner: SessionID,
) -> ResultType<()> {
    local_uvc_start_inner(
        index,
        Some(camera_symbolic_link),
        texture_ptr,
        Some((width, height, fps, pixel_format)),
        Some(owner),
    )
}

/// Return whether the capture worker for the requesting UI session is still alive.
pub fn local_uvc_is_running(id: &SessionID) -> bool {
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        let capture_guard = LOCAL_UVC_CAPTURE.lock().unwrap();
        capture_guard.as_ref().is_some_and(|capture| {
            capture.owner.as_ref() == Some(id)
                && capture.running.load(Ordering::Acquire)
        })
    }
    #[cfg(any(target_os = "android", target_os = "ios"))]
    {
        let _ = id;
        false
    }
}

/// Return the number of local UVC frames submitted since capture started.
pub fn local_uvc_frame_count() -> usize {
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        LOCAL_UVC_FRAME_COUNT.load(Ordering::Relaxed)
    }
    #[cfg(any(target_os = "android", target_os = "ios"))]
    {
        0
    }
}

/// Stop local UVC capture before its Flutter texture is destroyed.
pub fn local_uvc_stop() {
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    stop_local_uvc_capture();
}

/// Stop local UVC capture only when the requesting UI session owns it.
pub fn local_uvc_stop_for_session(id: SessionID) {
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    stop_local_uvc_capture_for_session(&id);
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub fn local_uvc_take_screenshot(id: &SessionID) -> bool {
    let Some(session) = sessions::get_session_by_session_id(id) else { return false; };
    let is_owner = session
        .ui_handler
        .session_handlers
        .read()
        .unwrap()
        .get(id)
        .is_some_and(|handler| handler.local_uvc_active);
    if !is_owner { return false; }

    let capture_guard = LOCAL_UVC_CAPTURE.lock().unwrap();
    let Some(capture) = capture_guard.as_ref() else { return false; };
    if capture.owner.as_ref() != Some(id) { return false; }
    let mut pending = capture.screenshot_request.lock().unwrap();
    if pending.is_none() {
        *pending = Some(id.clone());
        drop(pending);
        scrap::camera::Cameras::request_next_frame();
    }
    true
}

#[cfg(any(target_os = "android", target_os = "ios"))]
pub fn local_uvc_take_screenshot(_id: &SessionID) -> bool {
    false
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub fn local_uvc_record_screen(id: &SessionID, start: bool) -> bool {
    let Some(session) = sessions::get_session_by_session_id(id) else { return false; };
    let is_owner = session
        .ui_handler
        .session_handlers
        .read()
        .unwrap()
        .get(id)
        .is_some_and(|handler| handler.local_uvc_active);
    if !is_owner { return false; }

    let mut capture_guard = LOCAL_UVC_CAPTURE.lock().unwrap();
    let Some(capture) = capture_guard.as_mut() else { return false; };
    if capture.owner.as_ref() != Some(id) { return false; }
    if start {
        let Some(peer_id) =
            sessions::get_peer_id_by_session_id(id, ConnType::DEFAULT_CONN)
        else {
            return false;
        };
        *capture.recording_context.lock().unwrap() = Some((id.clone(), peer_id));
        capture.recording_requested.store(true, Ordering::Relaxed);
    } else {
        capture.recording_requested.store(false, Ordering::Relaxed);
        *capture.recording_context.lock().unwrap() = None;
    }
    drop(capture_guard);
    session.ui_handler.update_record_status(start);
    true
}

#[cfg(any(target_os = "android", target_os = "ios"))]
pub fn local_uvc_record_screen(_id: &SessionID, _start: bool) -> bool {
    false
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub fn local_uvc_is_recording(id: &SessionID) -> bool {
    let capture_guard = LOCAL_UVC_CAPTURE.lock().unwrap();
    capture_guard.as_ref().is_some_and(|capture| {
        capture.owner.as_ref() == Some(id)
            && capture.recording_requested.load(Ordering::Relaxed)
    })
}

#[cfg(any(target_os = "android", target_os = "ios"))]
pub fn local_uvc_is_recording(_id: &SessionID) -> bool {
    false
}

#[inline]
pub fn session_register_pixelbuffer_texture(session_id: SessionID, display: usize, ptr: usize) {
    for s in sessions::get_sessions() {
        if let Some(h) = s
            .ui_handler
            .session_handlers
            .read()
            .unwrap()
            .get(&session_id)
        {
            h.renderer.register_pixelbuffer_texture(display, ptr);
            break;
        }
    }
}

#[inline]
pub fn session_register_gpu_texture(_session_id: SessionID, _display: usize, _output_ptr: usize) {
    #[cfg(feature = "vram")]
    for s in sessions::get_sessions() {
        if let Some(h) = s
            .ui_handler
            .session_handlers
            .read()
            .unwrap()
            .get(&_session_id)
        {
            h.renderer.register_gpu_output(_display, _output_ptr);
            break;
        }
    }
}

#[inline]
#[cfg(not(feature = "vram"))]
pub fn get_adapter_luid() -> Option<i64> {
    None
}

#[cfg(feature = "vram")]
pub fn get_adapter_luid() -> Option<i64> {
    if !crate::ui_interface::use_texture_render() {
        return None;
    }
    let get_adapter_luid_func = match &*TEXTURE_GPU_RENDERER_PLUGIN {
        Ok(lib) => {
            let find_sym_res = unsafe {
                lib.symbol::<FlutterGpuTextureRendererPluginCApiGetAdapterLuid>(
                    "FlutterGpuTextureRendererPluginCApiGetAdapterLuid",
                )
            };
            match find_sym_res {
                Ok(sym) => Some(sym),
                Err(e) => {
                    log::error!("Failed to find symbol FlutterGpuTextureRendererPluginCApiGetAdapterLuid, {e}");
                    None
                }
            }
        }
        Err(e) => {
            log::error!("Failed to load texture gpu renderer plugin, {e}");
            None
        }
    };
    let adapter_luid = match get_adapter_luid_func {
        Some(get_adapter_luid_func) => unsafe { Some(get_adapter_luid_func()) },
        None => Default::default(),
    };
    return adapter_luid;
}

#[inline]
pub fn push_session_event(session_id: &SessionID, name: &str, event: Vec<(&str, &str)>) {
    if let Some(s) = sessions::get_session_by_session_id(session_id) {
        s.push_event(name, &event, &[]);
    }
}

#[inline]
pub fn push_global_event(channel: &str, event: String) -> Option<bool> {
    Some(GLOBAL_EVENT_STREAM.read().unwrap().get(channel)?.add(event))
}

#[inline]
pub fn get_global_event_channels() -> Vec<String> {
    GLOBAL_EVENT_STREAM
        .read()
        .unwrap()
        .keys()
        .cloned()
        .collect()
}

pub fn start_global_event_stream(s: StreamSink<String>, app_type: String) -> ResultType<()> {
    let app_type_values = app_type.split(",").collect::<Vec<&str>>();
    let mut lock = GLOBAL_EVENT_STREAM.write().unwrap();
    if !lock.contains_key(app_type_values[0]) {
        lock.insert(app_type_values[0].to_string(), s);
    } else {
        if let Some(_) = lock.insert(app_type.clone(), s) {
            log::warn!(
                "Global event stream of type {} is started before, but now removed",
                app_type
            );
        }
    }
    Ok(())
}

pub fn stop_global_event_stream(app_type: String) {
    let _ = GLOBAL_EVENT_STREAM.write().unwrap().remove(&app_type);
}

#[inline]
fn session_send_touch_scale(
    session_id: SessionID,
    v: &serde_json::Value,
    alt: bool,
    ctrl: bool,
    shift: bool,
    command: bool,
) {
    match v.get("v").and_then(|s| s.as_i64()) {
        Some(scale) => {
            if let Some(session) = sessions::get_session_by_session_id(&session_id) {
                session.send_touch_scale(scale as _, alt, ctrl, shift, command);
            }
        }
        None => {}
    }
}

#[inline]
fn session_send_touch_pan(
    session_id: SessionID,
    v: &serde_json::Value,
    pan_event: &str,
    alt: bool,
    ctrl: bool,
    shift: bool,
    command: bool,
) {
    match v.get("v") {
        Some(v) => match (
            v.get("x").and_then(|x| x.as_i64()),
            v.get("y").and_then(|y| y.as_i64()),
        ) {
            (Some(x), Some(y)) => {
                if let Some(session) = sessions::get_session_by_session_id(&session_id) {
                    session
                        .send_touch_pan_event(pan_event, x as _, y as _, alt, ctrl, shift, command);
                }
            }
            _ => {}
        },
        _ => {}
    }
}

fn session_send_touch_event(
    session_id: SessionID,
    v: &serde_json::Value,
    alt: bool,
    ctrl: bool,
    shift: bool,
    command: bool,
) {
    match v.get("t").and_then(|t| t.as_str()) {
        Some("scale") => session_send_touch_scale(session_id, v, alt, ctrl, shift, command),
        Some(pan_event) => {
            session_send_touch_pan(session_id, v, pan_event, alt, ctrl, shift, command)
        }
        _ => {}
    }
}

pub fn session_send_pointer(session_id: SessionID, msg: String) {
    if let Ok(m) = serde_json::from_str::<HashMap<String, serde_json::Value>>(&msg) {
        let alt = m.get("alt").is_some();
        let ctrl = m.get("ctrl").is_some();
        let shift = m.get("shift").is_some();
        let command = m.get("command").is_some();
        match (m.get("k"), m.get("v")) {
            (Some(k), Some(v)) => match k.as_str() {
                Some("touch") => session_send_touch_event(session_id, v, alt, ctrl, shift, command),
                _ => {}
            },
            _ => {}
        }
    }
}

#[inline]
pub fn session_on_waiting_for_image_dialog_show(session_id: SessionID) {
    for s in sessions::get_sessions() {
        if let Some(h) = s.session_handlers.write().unwrap().get_mut(&session_id) {
            h.on_waiting_for_image_dialog_show();
        }
    }
}

#[inline]
pub fn get_cur_session() -> Option<FlutterSession> {
    sessions::get_session_by_session_id(&*CUR_SESSION_ID.read().unwrap())
}

#[inline]
pub fn try_sync_peer_option(
    session: &FlutterSession,
    cur_id: &SessionID,
    key: &str,
    _value: Option<serde_json::Value>,
) {
    let mut event = Vec::new();
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    if key == "view-only" {
        event = vec![
            ("k", json!(key.to_string())),
            ("v", json!(session.lc.read().unwrap().view_only.v)),
        ];
    }
    if ["keyboard_mode", "input_source"].contains(&key) {
        event = vec![("k", json!(key.to_string())), ("v", json!(""))];
    }
    if !event.is_empty() {
        session.push_event("sync_peer_option", &event, &[cur_id]);
    }
}

pub(super) fn session_update_virtual_display(session: &FlutterSession, index: i32, on: bool) {
    let virtual_display_key = "virtual-display";
    let displays = session.get_option(virtual_display_key.to_owned());
    if !on {
        if index == -1 {
            if !displays.is_empty() {
                session.set_option(virtual_display_key.to_owned(), "".to_owned());
            }
        } else {
            let mut vdisplays = displays.split(',').collect::<Vec<_>>();
            let len = vdisplays.len();
            if index == 0 {
                // 0 means we can't toggle the virtual display by index.
                vdisplays.remove(vdisplays.len() - 1);
            } else {
                if let Some(i) = vdisplays.iter().position(|&x| x == index.to_string()) {
                    vdisplays.remove(i);
                }
            }
            if vdisplays.len() != len {
                session.set_option(
                    virtual_display_key.to_owned(),
                    vdisplays.join(",").to_owned(),
                );
            }
        }
    } else {
        let mut vdisplays = displays
            .split(',')
            .map(|x| x.to_string())
            .collect::<Vec<_>>();
        let len = vdisplays.len();
        if index == 0 {
            vdisplays.push(index.to_string());
        } else {
            if !vdisplays.iter().any(|x| *x == index.to_string()) {
                vdisplays.push(index.to_string());
            }
        }
        if vdisplays.len() != len {
            session.set_option(
                virtual_display_key.to_owned(),
                vdisplays.join(",").to_owned(),
            );
        }
    }
}

// sessions mod is used to avoid the big lock of sessions' map.
pub mod sessions {

    use super::*;

    lazy_static::lazy_static! {
        // peer -> peer session, peer session -> ui sessions
        static ref SESSIONS: RwLock<HashMap<(String, ConnType), FlutterSession>> = Default::default();
    }

    #[inline]
    pub fn get_session_count(peer_id: String, conn_type: ConnType) -> usize {
        SESSIONS
            .read()
            .unwrap()
            .get(&(peer_id, conn_type))
            .map(|s| s.ui_handler.session_handlers.read().unwrap().len())
            .unwrap_or(0)
    }

    #[inline]
    pub fn get_peer_id_by_session_id(id: &SessionID, conn_type: ConnType) -> Option<String> {
        SESSIONS
            .read()
            .unwrap()
            .iter()
            .find_map(|((peer_id, t), s)| {
                if *t == conn_type
                    && s.ui_handler
                        .session_handlers
                        .read()
                        .unwrap()
                        .contains_key(id)
                {
                    Some(peer_id.clone())
                } else {
                    None
                }
            })
    }

    #[inline]
    pub fn get_session_by_session_id(id: &SessionID) -> Option<FlutterSession> {
        SESSIONS
            .read()
            .unwrap()
            .values()
            .find(|s| {
                s.ui_handler
                    .session_handlers
                    .read()
                    .unwrap()
                    .contains_key(id)
            })
            .cloned()
    }

    #[inline]
    pub fn get_session_by_peer_id(peer_id: String, conn_type: ConnType) -> Option<FlutterSession> {
        SESSIONS.read().unwrap().get(&(peer_id, conn_type)).cloned()
    }

    pub fn close_other_connections_on_remote_desktop_window_close(desktop: &FlutterSession) {
        if !LocalConfig::get_bool_option(
            keys::OPTION_ALLOW_CLOSE_OTHER_CONNECTIONS_ON_REMOTE_DESKTOP_WINDOW_CLOSE,
        ) || !desktop.is_default()
        {
            return;
        }
        let peer_id = desktop.get_id();
        let sessions: Vec<_> = SESSIONS
            .read()
            .unwrap()
            .iter()
            .filter(|((id, conn_type), _)| id == &peer_id && *conn_type != ConnType::DEFAULT_CONN)
            .map(|(_, session)| session.clone())
            .collect();
        for session in sessions {
            session.close();
            session
                .ui_handler
                .push_event::<&str>("close_connection", &[], &[]);
        }
    }

    #[inline]
    pub fn remove_session_by_session_id(id: &SessionID) -> Option<FlutterSession> {
        let mut remove_peer_key = None;
        for (peer_key, s) in SESSIONS.write().unwrap().iter_mut() {
            let mut write_lock = s.ui_handler.session_handlers.write().unwrap();
            let remove_ret = write_lock.remove(id);
            match remove_ret {
                Some(_) => {
                    if write_lock.is_empty() {
                        remove_peer_key = Some(peer_key.clone());
                    } else {
                        check_remove_unused_displays(None, id, s, &write_lock);
                    }
                    break;
                }
                None => {}
            }
        }
        let s = SESSIONS.write().unwrap().remove(&remove_peer_key?);
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        update_session_count_to_server();
        s
    }

    /// Close every client session, returning how many peer sessions were closed.
    ///
    /// Used when the UI is gone but the process keeps running, e.g. the Android
    /// task is swiped away from recents while a foreground service keeps the
    /// process alive. The orphaned `io_loop` would otherwise keep answering
    /// `TestDelay`, so the peer never hits its inactivity timeout and the
    /// session stays established with no way to close it.
    #[cfg(any(target_os = "android", target_os = "ios"))]
    pub fn close_all_sessions() -> usize {
        // Release held keys before draining: the release path sends through
        // `get_cur_session()`, which resolves against SESSIONS, so draining
        // first would take TO_RELEASE and then silently drop every key-up,
        // leaving the key stuck on the controlled side. A no-op when nothing
        // is held.
        crate::keyboard::release_remote_keys("map");
        // Drain so the map lock is released before closing each session.
        let sessions: Vec<FlutterSession> = SESSIONS
            .write()
            .unwrap()
            .drain()
            .map(|(_, session)| session)
            .collect();
        for session in sessions.iter() {
            let session_ids: Vec<SessionID> = session
                .ui_handler
                .session_handlers
                .read()
                .unwrap()
                .keys()
                .cloned()
                .collect();
            for session_id in session_ids {
                session.close_event_stream(session_id);
            }
            session.close();
        }
        sessions.len()
    }

    /// Check if removing a session by session_id would result in removing the entire peer.
    ///
    /// Returns:
    /// - `true`: The session exists and removing it would leave the peer with no other sessions,
    ///           so the entire peer would be removed (equivalent to `remove_session_by_session_id` returning `Some`)
    /// - `false`: The session doesn't exist, or it exists but the peer has other sessions,
    ///            so the peer would not be removed (equivalent to `remove_session_by_session_id` returning `None`)
    #[inline]
    pub fn would_remove_peer_by_session_id(id: &SessionID) -> bool {
        for (_peer_key, s) in SESSIONS.read().unwrap().iter() {
            let read_lock = s.ui_handler.session_handlers.read().unwrap();
            if read_lock.contains_key(id) {
                // Found the session, check if it's the only one for this peer
                return read_lock.len() == 1;
            }
        }
        // Session not found
        false
    }

    fn check_remove_unused_displays(
        current: Option<usize>,
        session_id: &SessionID,
        session: &FlutterSession,
        handlers: &HashMap<SessionID, SessionHandler>,
    ) {
        // Set capture displays if some are not used any more.
        let mut remains_displays = HashSet::new();
        if let Some(current) = current {
            remains_displays.insert(current);
        }
        for (k, h) in handlers.iter() {
            if k == session_id {
                continue;
            }
            remains_displays.extend(
                h.renderer
                    .map_display_sessions
                    .read()
                    .unwrap()
                    .keys()
                    .cloned(),
            );
        }
        if !remains_displays.is_empty() {
            session.capture_displays(
                vec![],
                vec![],
                remains_displays.iter().map(|d| *d as i32).collect(),
            );
        }
    }

    /// Mark this UI session as displaying local UVC. Stop the remote video
    /// subscription only when the peer supports it and no other UI session
    /// still needs the shared stream. Audio and control services are untouched.
    pub fn set_local_uvc_video_paused(id: &SessionID, paused: bool) -> bool {
        let Some(session) = get_session_by_session_id(id) else { return false; };
        let pi = session.ui_handler.peer_info.read().unwrap().clone();

        // There is one native UVC capture slot. A second window must not take
        // ownership of it, but it may continue using the remote video stream.
        let mut capture_guard = LOCAL_UVC_CAPTURE.lock().unwrap();
        let Some(capture) = capture_guard.as_mut() else { return false; };
        if capture.owner.is_some() && capture.owner.as_ref() != Some(id) {
            return false;
        }

        let mut handlers = session.ui_handler.session_handlers.write().unwrap();
        let single_ui_session = handlers.len() == 1;
        let Some(handler) = handlers.get_mut(id) else { return false; };
        if paused {
            if handler.local_uvc_active {
                return true;
            }
            let can_pause_remote = get_version_number(&pi.version) >= get_version_number("1.5.0")
                && single_ui_session;
            handler.local_uvc_active = true;
            handler.local_uvc_video_paused = can_pause_remote;
            capture.owner = Some(id.clone());
            drop(handlers);
            drop(capture_guard);
            if can_pause_remote {
                session.capture_displays(vec![], vec![], vec![]);
            }
        } else if handler.local_uvc_active {
            let was_paused = handler.local_uvc_video_paused;
            handler.local_uvc_active = false;
            handler.local_uvc_video_paused = false;
            let displays: Vec<i32> = if was_paused {
                if handler.displays.contains(&usize::MAX) {
                    // kAllDisplayValue (-1) is stored as usize::MAX. Re-subscribe
                    // each real monitor rather than sending the invalid sentinel.
                    (0..pi.displays.len()).map(|display| display as i32).collect()
                } else {
                    handler.displays.iter().map(|display| *display as i32).collect()
                }
            } else {
                Vec::new()
            };
            let was_recording = capture.recording_requested.swap(false, Ordering::Relaxed);
            *capture.recording_context.lock().unwrap() = None;
            let pending_screenshot = capture.screenshot_request.lock().unwrap().take();
            // Keep the native capture owner until local_uvc_stop_for_session()
            // releases the capture slot. Clearing it here would make the
            // subsequent owner-checked stop a no-op.
            drop(handlers);
            drop(capture_guard);
            if was_recording {
                session.ui_handler.update_record_status(false);
            }
            if let Some(sid) = pending_screenshot {
                session.ui_handler.handle_screenshot_resp(
                    sid.to_string(),
                    "UVC preview stopped before the screenshot was ready".to_owned(),
                );
            }
            if was_paused {
                session.capture_displays(vec![], vec![], displays.clone());
                for display in displays {
                    session.refresh_video(display);
                }
            }
        }
        true
    }

    pub fn session_switch_display(is_desktop: bool, session_id: SessionID, value: Vec<i32>) {
        for s in SESSIONS.read().unwrap().values() {
            let mut write_lock = s.ui_handler.session_handlers.write().unwrap();
            if let Some(h) = write_lock.get_mut(&session_id) {
                h.displays = value.iter().map(|x| *x as usize).collect::<_>();
                #[cfg(not(any(target_os = "android", target_os = "ios")))]
                let displays_refresh = value.clone();
                if value.len() == 1 {
                    // Switch display.
                    // This operation will also cause the peer to send a switch display message.
                    // The switch display message will contain `SupportedResolutions`, which is useful when changing resolutions.
                    s.switch_display(value[0]);
                    // Reset the valid flag of the display.
                    s.next_rgba(value[0] as usize);

                    if !is_desktop {
                        s.capture_displays(vec![], vec![], value);
                    } else {
                        // Check if other displays are needed.
                        if value.len() == 1 {
                            check_remove_unused_displays(
                                Some(value[0] as _),
                                &session_id,
                                &s,
                                &write_lock,
                            );
                        }
                    }
                } else {
                    // Try capture all displays.
                    s.capture_displays(vec![], vec![], value);
                }
                // When switching display, we also need to send "Refresh display" message.
                // On the controlled side:
                // 1. If this display is not currently captured -> Refresh -> Message "Refresh display" is not required.
                // One more key frame (first frame) will be sent because the refresh message.
                // 2. If this display is currently captured -> Not refresh -> Message "Refresh display" is required.
                // Without the message, the control side cannot see the latest display image.
                #[cfg(not(any(target_os = "android", target_os = "ios")))]
                {
                    let is_support_multi_ui_session = crate::common::is_support_multi_ui_session(
                        &s.ui_handler.peer_info.read().unwrap().version,
                    );
                    if is_support_multi_ui_session {
                        for display in displays_refresh.iter() {
                            s.refresh_video(*display);
                        }
                    }
                }
                break;
            }
        }
    }

    #[inline]
    pub fn insert_session(session_id: SessionID, conn_type: ConnType, session: FlutterSession) {
        SESSIONS
            .write()
            .unwrap()
            .entry((session.get_id(), conn_type))
            .or_insert(session)
            .ui_handler
            .session_handlers
            .write()
            .unwrap()
            .insert(session_id, Default::default());
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        update_session_count_to_server();
    }

    #[inline]
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    fn update_session_count_to_server() {
        crate::ipc::update_controlling_session_count(SESSIONS.read().unwrap().len()).ok();
    }

    #[inline]
    pub fn insert_peer_session_id(
        peer_id: String,
        conn_type: ConnType,
        session_id: SessionID,
        displays: Vec<i32>,
    ) -> bool {
        if let Some(s) = SESSIONS.read().unwrap().get(&(peer_id, conn_type)) {
            let mut h = SessionHandler::default();
            h.displays = displays.iter().map(|x| *x as usize).collect::<_>();
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            let is_support_multi_ui_session = crate::common::is_support_multi_ui_session(
                &s.ui_handler.peer_info.read().unwrap().version,
            );
            #[cfg(any(target_os = "android", target_os = "ios"))]
            let is_support_multi_ui_session = false;
            h.renderer.is_support_multi_ui_session = is_support_multi_ui_session;
            let _ = s
                .ui_handler
                .session_handlers
                .write()
                .unwrap()
                .insert(session_id, h);
            // If the session is a single display session, it may be a software rgba rendered display.
            // If this is the second time the display is opened, the old valid flag may be true.
            if displays.len() == 1 {
                s.ui_handler.next_rgba(displays[0] as usize);
            }
            true
        } else {
            false
        }
    }

    #[inline]
    pub fn get_sessions() -> Vec<FlutterSession> {
        SESSIONS.read().unwrap().values().cloned().collect()
    }

    #[inline]
    #[cfg(not(target_os = "ios"))]
    pub fn has_sessions_running(conn_type: ConnType) -> bool {
        SESSIONS.read().unwrap().iter().any(|((_, r#type), s)| {
            *r#type == conn_type && s.session_handlers.read().unwrap().len() != 0
        })
    }

    #[inline]
    #[cfg(not(target_os = "ios"))]
    pub fn has_connected_sessions_running(conn_type: ConnType) -> bool {
        SESSIONS.read().unwrap().iter().any(|((_, r#type), s)| {
            *r#type == conn_type
                && s.session_handlers.read().unwrap().len() != 0
                && s.connection_round_state.lock().unwrap().is_connected()
        })
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use hbb_common::{config::OVERWRITE_LOCAL_SETTINGS, tokio::sync::mpsc};

        #[test]
        fn closing_last_desktop_window_stops_same_peer_connections_before_ui_cleanup() {
            let mut receivers = Vec::new();
            let (desktop_id, display_id) = (SessionID::new_v4(), SessionID::new_v4());
            for (id, kind) in [
                ("close-test-a", ConnType::DEFAULT_CONN),
                ("close-test-a", ConnType::FILE_TRANSFER),
                ("close-test-a", ConnType::PORT_FORWARD),
                ("close-test-a", ConnType::RDP),
                ("close-test-a", ConnType::VIEW_CAMERA),
                ("close-test-a", ConnType::TERMINAL),
                ("close-test-b", ConnType::FILE_TRANSFER),
            ] {
                let session = FlutterSession::default();
                let mut lc = session.lc.write().unwrap();
                lc.initialize(id.into(), kind, None, false, None, None, None, "");
                drop(lc);
                let (tx, rx) = mpsc::unbounded_channel();
                *session.sender.write().unwrap() = Some(tx);
                if kind == ConnType::DEFAULT_CONN {
                    let mut handlers = session.session_handlers.write().unwrap();
                    handlers.insert(desktop_id, Default::default());
                    handlers.insert(display_id, Default::default());
                }
                SESSIONS.write().unwrap().insert((id.into(), kind), session);
                receivers.push((id, kind, rx));
            }
            let option = keys::OPTION_ALLOW_CLOSE_OTHER_CONNECTIONS_ON_REMOTE_DESKTOP_WINDOW_CLOSE;
            let previous = OVERWRITE_LOCAL_SETTINGS
                .read()
                .unwrap()
                .get(option)
                .cloned();
            let desktop = get_session_by_session_id(&desktop_id).unwrap();
            for value in ["", "N"] {
                OVERWRITE_LOCAL_SETTINGS
                    .write()
                    .unwrap()
                    .insert(option.into(), value.into());
                close_other_connections_on_remote_desktop_window_close(&desktop);
                assert!(receivers
                    .iter_mut()
                    .all(|(_, _, rx)| rx.try_recv().is_err()));
            }
            OVERWRITE_LOCAL_SETTINGS
                .write()
                .unwrap()
                .insert(option.into(), "Y".into());
            crate::flutter_ffi::session_close(display_id);
            for (_, kind, rx) in &mut receivers {
                assert!(*kind == ConnType::DEFAULT_CONN || rx.try_recv().is_err());
            }
            crate::flutter_ffi::session_close(desktop_id);
            for (id, kind, mut rx) in receivers {
                let closed = matches!(rx.try_recv(), Ok(Data::Close));
                assert_eq!(closed, id == "close-test-a", "{id} {kind:?}");
                SESSIONS.write().unwrap().remove(&(id.into(), kind));
            }
            let mut options = OVERWRITE_LOCAL_SETTINGS.write().unwrap();
            if let Some(previous) = previous {
                options.insert(option.into(), previous);
            } else {
                options.remove(option);
            }
        }
    }
}

pub(super) mod async_tasks {
    use hbb_common::{bail, tokio, ResultType};
    use std::{
        collections::HashMap,
        sync::{
            mpsc::{sync_channel, SyncSender},
            Arc, Mutex,
        },
    };

    type TxQueryOnlines = SyncSender<Vec<String>>;
    lazy_static::lazy_static! {
        static ref TX_QUERY_ONLINES: Arc<Mutex<Option<TxQueryOnlines>>> = Default::default();
    }

    #[inline]
    pub fn start_flutter_async_runner() {
        std::thread::spawn(start_flutter_async_runner_);
    }

    #[allow(dead_code)]
    pub fn stop_flutter_async_runner() {
        let _ = TX_QUERY_ONLINES.lock().unwrap().take();
    }

    #[tokio::main(flavor = "current_thread")]
    async fn start_flutter_async_runner_() {
        // Only one task is allowed to run at the same time.
        let (tx_onlines, rx_onlines) = sync_channel::<Vec<String>>(1);
        TX_QUERY_ONLINES.lock().unwrap().replace(tx_onlines);

        loop {
            match rx_onlines.recv() {
                Ok(ids) => {
                    crate::client::peer_online::query_online_states(ids, handle_query_onlines).await
                }
                _ => {
                    // unreachable!
                    break;
                }
            }
        }
    }

    pub fn query_onlines(ids: Vec<String>) -> ResultType<()> {
        if let Some(tx) = TX_QUERY_ONLINES.lock().unwrap().as_ref() {
            // Ignore if the channel is full.
            let _ = tx.try_send(ids)?;
        } else {
            bail!("No tx_query_onlines");
        }
        Ok(())
    }

    fn handle_query_onlines(onlines: Vec<String>, offlines: Vec<String>) {
        let data = HashMap::from([
            ("name", "callback_query_onlines".to_owned()),
            ("onlines", onlines.join(",")),
            ("offlines", offlines.join(",")),
        ]);
        let _res = super::push_global_event(
            super::APP_TYPE_MAIN,
            serde_json::ser::to_string(&data).unwrap_or("".to_owned()),
        );
    }
}
