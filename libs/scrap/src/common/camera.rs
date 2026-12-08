use std::{
    io,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
};

#[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
use nokhwa::{
    pixel_format::RgbAFormat,
    query,
    utils::{ApiBackend, CameraFormat, CameraIndex, FrameFormat, RequestedFormat, RequestedFormatType},
    Camera,
};

use base::message_proto::{DisplayInfo, Resolution};

#[cfg(feature = "vram")]
use crate::AdapterDevice;

use crate::common::{bail, ResultType};
use crate::{Frame, TraitCapturer};
#[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
use crate::{PixelBuffer, Pixfmt};

pub const PRIMARY_CAMERA_IDX: usize = 0;

// A local screenshot request must be able to obtain an unchanged camera frame.
// CameraCapturer normally suppresses duplicate frames to avoid needless texture
// updates; this one-shot flag bypasses that check for the next decoded frame.
static FORCE_NEXT_FRAME: AtomicBool = AtomicBool::new(false);
lazy_static::lazy_static! {
    static ref SYNC_CAMERA_DISPLAYS: Arc<Mutex<Vec<DisplayInfo>>> = Arc::new(Mutex::new(Vec::new()));
}

#[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
const CAMERA_NOT_SUPPORTED: &str = "This platform doesn't support camera yet";

pub struct Cameras;

// pre-condition
pub fn primary_camera_exists() -> bool {
    Cameras::exists(PRIMARY_CAMERA_IDX)
}

/// nokhwa's AVFoundation query uses `AVCaptureDeviceDiscoverySession`, which exists only on
/// macOS 10.15+. Without it `class!` panics, and the release profile aborts the process.
#[cfg(target_os = "macos")]
pub fn is_camera_supported() -> bool {
    objc::runtime::Class::get("AVCaptureDeviceDiscoverySession").is_some()
}

/// AVFoundation requires the camera permission to be requested (and granted) before any
/// other nokhwa call. Blocks up to 30s while the system prompt is shown.
#[cfg(target_os = "macos")]
fn ensure_macos_camera_permission() -> ResultType<()> {
    if nokhwa::nokhwa_check() {
        return Ok(());
    }
    let (tx, rx) = std::sync::mpsc::channel();
    let tx = Mutex::new(tx);
    nokhwa::nokhwa_initialize(move |granted| {
        if let Ok(tx) = tx.lock() {
            let _ = tx.send(granted);
        }
    });
    match rx.recv_timeout(std::time::Duration::from_secs(30)) {
        Ok(true) => Ok(()),
        Ok(false) => bail!("Camera permission denied"),
        Err(_) => bail!("Timed out waiting for camera permission"),
    }
}

#[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
impl Cameras {
    /// Request one frame even if it is pixel-identical to the previous frame.
    pub fn request_next_frame() {
        FORCE_NEXT_FRAME.store(true, Ordering::Release);
    }

    /// Return stable device identifiers in the same order as the current enumeration.
    /// On Windows, CameraInfo::misc() is the Media Foundation symbolic link; the
    /// numeric CameraIndex is only an enumeration position and changes when devices
    /// are added, removed, or reordered.
    pub fn get_camera_ids() -> ResultType<Vec<String>> {
        #[cfg(target_os = "macos")]
        if !is_camera_supported() {
            return Ok(Vec::new());
        }
        #[cfg(target_os = "macos")]
        ensure_macos_camera_permission()?;
        match query(ApiBackend::Auto) {
            Ok(cameras) => Ok(cameras
                .iter()
                .map(|camera| {
                    #[cfg(target_os = "windows")]
                    {
                        camera.misc().to_owned()
                    }
                    #[cfg(not(target_os = "windows"))]
                    {
                        format!("{:?}", camera.index())
                    }
                })
                .collect()),
            Err(e) => bail!("Query cameras error: {}", e),
        }
    }

    /// Enumerate camera display information using the same implementation as
    /// all_info_with_ids, discarding the stable identifiers for legacy callers.
    pub fn all_info() -> ResultType<Vec<DisplayInfo>> {
        Self::all_info_with_ids().map(|(displays, _)| displays)
    }

    pub fn all_info_with_ids() -> ResultType<(Vec<DisplayInfo>, Vec<String>)> {
        #[cfg(target_os = "macos")]
        if !is_camera_supported() {
            return Ok(Vec::new());
        }
        #[cfg(target_os = "macos")]
        ensure_macos_camera_permission()?;
        match query(ApiBackend::Auto) {
            Ok(cameras) => {
                let camera_ids = cameras
                    .iter()
                    .map(|camera| {
                        #[cfg(target_os = "windows")]
                        { camera.misc().to_owned() }
                        #[cfg(not(target_os = "windows"))]
                        { format!("{:?}", camera.index()) }
                    })
                    .collect::<Vec<_>>();
                let mut camera_displays = SYNC_CAMERA_DISPLAYS.lock().unwrap();
                camera_displays.clear();
                // FIXME: nokhwa returns duplicate info for one physical camera on linux for now.
                // issue: https://github.com/l1npengtul/nokhwa/issues/171
                // Use only one camera as a temporary hack.
                cfg_if::cfg_if! {
                    if #[cfg(target_os = "linux")] {
                        let Some(info) = cameras.first() else {
                            bail!("No camera found")
                        };
                        // Use index (0) camera as main camera, fallback to the first camera if index (0) is not available.
                        // But maybe we also need to check index (1) or the lowest index camera.
                        //
                        // https://askubuntu.com/questions/234362/how-to-fix-this-problem-where-sometimes-dev-video0-becomes-automatically-dev
                        // https://github.com/rustdesk/rustdesk/pull/12010#issue-3125329069
                        let mut camera_index = info.index().clone();
                        if !matches!(camera_index, CameraIndex::Index(0)) {
                            if cameras.iter().any(|cam| matches!(cam.index(), CameraIndex::Index(0))) {
                                camera_index = CameraIndex::Index(0);
                            }
                        }
                        let camera = Self::create_camera(&camera_index)?;
                        let resolution = camera.resolution();
                        let (width, height) = (resolution.width() as i32, resolution.height() as i32);
                        camera_displays.push(DisplayInfo {
                            x: 0,
                            y: 0,
                            name: info.human_name().clone(),
                            width,
                            height,
                            online: true,
                            cursor_embedded: false,
                            scale:1.0,
                            original_resolution: Some(Resolution {
                                width,
                                height,
                                ..Default::default()
                            }).into(),
                            ..Default::default()
                        });
                    } else {
                        let mut x = 0;
                        for info in &cameras {
                            #[cfg(target_os = "windows")]
                            let camera_index = CameraIndex::String(info.misc());
                            #[cfg(not(target_os = "windows"))]
                            let camera_index = info.index().clone();
                            let camera = Self::create_camera(&camera_index)?;
                            let resolution = camera.resolution();
                            let (width, height) = (resolution.width() as i32, resolution.height() as i32);
                            camera_displays.push(DisplayInfo {
                                x,
                                y: 0,
                                name: info.human_name().clone(),
                                width,
                                height,
                                online: true,
                                cursor_embedded: false,
                                scale:1.0,
                                original_resolution: Some(Resolution {
                                    width,
                                    height,
                                    ..Default::default()
                                }).into(),
                                ..Default::default()
                            });
                            x += width;
                        }
                    }
                }
                Ok((camera_displays.clone(), camera_ids))
            }
            Err(e) => {
                bail!("Query cameras error: {}", e)
            }
        }
    }

    pub fn exists(index: usize) -> bool {
        #[cfg(target_os = "macos")]
        if !is_camera_supported() || !nokhwa::nokhwa_check() {
            return false;
        }
        match query(ApiBackend::Auto) {
            Ok(cameras) => index < cameras.len(),
            _ => return false,
        }
    }

    fn create_camera(index: &CameraIndex) -> ResultType<Camera> {
        Self::create_camera_with_format(index, None)
    }

    fn create_camera_with_format(
        index: &CameraIndex,
        selected_format: Option<CameraFormat>,
    ) -> ResultType<Camera> {
        #[cfg(target_os = "macos")]
        if !is_camera_supported() {
            bail!("Camera is not supported on this macOS version");
        }
        #[cfg(target_os = "macos")]
        if !nokhwa::nokhwa_check() {
            bail!("Camera permission not granted");
        }

        let format_type = match selected_format {
            Some(format) => RequestedFormatType::Exact(format),
            None if cfg!(target_os = "linux") => RequestedFormatType::None,
            None => RequestedFormatType::AbsoluteHighestResolution,
        };
        let result = Camera::new(
            index.clone(),
            RequestedFormat::new::<RgbAFormat>(format_type),
        );
        match result {
            Ok(camera) => Ok(camera),
            Err(e) => bail!("create camera{} error:  {}", index, e),
        }
    }

    pub fn get_camera_resolution(index: usize) -> ResultType<Resolution> {
        let index = CameraIndex::Index(index as u32);
        let camera = Self::create_camera(&index)?;
        let resolution = camera.resolution();
        Ok(Resolution {
            width: resolution.width() as i32,
            height: resolution.height() as i32,
            ..Default::default()
        })
    }

    /// Return all camera modes that can be decoded into the RGBA preview texture.
    pub fn get_camera_formats(index: usize) -> ResultType<Vec<CameraFormat>> {
        Self::get_camera_formats_for_index(CameraIndex::Index(index as u32))
    }

    /// Enumerate formats for a selected device. Windows uses the Media Foundation
    /// symbolic link so a camera reorder cannot silently change the selected device.
    pub fn get_camera_formats_for_device(
        index: usize,
        stable_id: &str,
    ) -> ResultType<Vec<CameraFormat>> {
        #[cfg(target_os = "windows")]
        let camera_index = if stable_id.is_empty() {
            CameraIndex::Index(index as u32)
        } else {
            CameraIndex::String(stable_id.to_owned())
        };
        #[cfg(not(target_os = "windows"))]
        let camera_index = {
            let _ = stable_id;
            CameraIndex::Index(index as u32)
        };
        Self::get_camera_formats_for_index(camera_index)
    }

    fn get_camera_formats_for_index(index: CameraIndex) -> ResultType<Vec<CameraFormat>> {
        let mut camera = Self::create_camera(&index)?;
        let mut formats = camera.compatible_camera_formats()?;
        formats.retain(|format| {
            matches!(
                format.format(),
                FrameFormat::MJPEG | FrameFormat::YUYV | FrameFormat::NV12 | FrameFormat::RAWRGB
            )
        });
        formats.sort_by_key(|format| {
            (
                format.width(),
                format.height(),
                format.frame_rate(),
                format.format(),
            )
        });
        formats.dedup_by(|a, b| {
            a.width() == b.width()
                && a.height() == b.height()
                && a.frame_rate() == b.frame_rate()
                && a.format() == b.format()
        });
        Ok(formats)
    }


    pub fn get_sync_cameras() -> Vec<DisplayInfo> {
        SYNC_CAMERA_DISPLAYS.lock().unwrap().clone()
    }

    pub fn get_capturer(current: usize) -> ResultType<Box<dyn TraitCapturer>> {
        Ok(Box::new(CameraCapturer::new(current)?))
    }

    /// Create a capturer using an explicitly selected camera mode.
    pub fn get_capturer_with_format(
        current: usize,
        stable_id: &str,
        width: u32,
        height: u32,
        fps: u32,
        pixel_format: &str,
    ) -> ResultType<Box<dyn TraitCapturer>> {
        let frame_format = match pixel_format.parse::<FrameFormat>() {
            Ok(format) => format,
            Err(e) => bail!("Invalid UVC pixel format: {e}"),
        };
        let format = CameraFormat::new_from(width, height, frame_format, fps);
        #[cfg(target_os = "windows")]
        let camera_index = if stable_id.is_empty() {
            CameraIndex::Index(current as u32)
        } else {
            CameraIndex::String(stable_id.to_owned())
        };
        #[cfg(not(target_os = "windows"))]
        let camera_index = {
            let _ = stable_id;
            CameraIndex::Index(current as u32)
        };
        Ok(Box::new(CameraCapturer::new_with_format(camera_index, format)?))
    }

}

#[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
impl Cameras {
    pub fn all_info_with_ids() -> ResultType<(Vec<DisplayInfo>, Vec<String>)> {
        Ok((Vec::new(), Vec::new()))
    }

    pub fn all_info() -> ResultType<Vec<DisplayInfo>> {
        return Ok(Vec::new());
    }

    pub fn exists(_index: usize) -> bool {
        false
    }

    pub fn get_camera_resolution(_index: usize) -> ResultType<Resolution> {
        bail!(CAMERA_NOT_SUPPORTED);
    }

    pub fn get_sync_cameras() -> Vec<DisplayInfo> {
        vec![]
    }

    pub fn get_capturer(_current: usize) -> ResultType<Box<dyn TraitCapturer>> {
        bail!(CAMERA_NOT_SUPPORTED);
    }
}

#[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
pub struct CameraCapturer {
    camera: Camera,
    data: Vec<u8>,
    last_data: Vec<u8>, // for faster compare and copy
}

#[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
pub struct CameraCapturer;

impl CameraCapturer {
    #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
    fn new(current: usize) -> ResultType<Self> {
        let index = CameraIndex::Index(current as u32);
        let camera = Cameras::create_camera(&index)?;
        Ok(CameraCapturer {
            camera,
            data: Vec::new(),
            last_data: Vec::new(),
        })
    }

    #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
    fn new_with_format(index: CameraIndex, format: CameraFormat) -> ResultType<Self> {
        let camera = Cameras::create_camera_with_format(&index, Some(format))?;
        Ok(CameraCapturer {
            camera,
            data: Vec::new(),
            last_data: Vec::new(),
        })
    }


    #[allow(dead_code)]
    #[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
    fn new(_current: usize) -> ResultType<Self> {
        bail!(CAMERA_NOT_SUPPORTED);
    }
}

impl TraitCapturer for CameraCapturer {
    #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
    fn frame<'a>(&'a mut self, _timeout: std::time::Duration) -> std::io::Result<Frame<'a>> {
        // TODO: move this check outside `frame`.
        if !self.camera.is_stream_open() {
            if let Err(e) = self.camera.open_stream() {
                return Err(io::Error::new(
                    io::ErrorKind::Other,
                    format!("Camera open stream error: {}", e),
                ));
            }
        }
        match self.camera.frame() {
            Ok(buffer) => {
                match buffer.decode_image::<RgbAFormat>() {
                    Ok(decoded) => {
                        self.data = decoded.as_raw().to_vec();
                        if FORCE_NEXT_FRAME.swap(false, Ordering::AcqRel) {
                            self.last_data.clone_from(&self.data);
                        } else {
                            crate::would_block_if_equal(&mut self.last_data, &self.data)?;
                        }
                        cfg_if::cfg_if! {
                            if #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))] {
                                Ok(Frame::PixelBuffer(PixelBuffer::new(
                                    &self.data,
                                    Pixfmt::RGBA,
                                    decoded.width() as usize,
                                    decoded.height() as usize,
                                )))
                            } else {
                                Err(io::Error::new(
                                    io::ErrorKind::Other,
                                    format!("Camera is not supported on this platform yet"),
                                ))
                            }
                        }
                    }
                    Err(e) => Err(io::Error::new(
                        io::ErrorKind::Other,
                        format!("Camera frame decode error: {}", e),
                    )),
                }
            }
            Err(e) => Err(io::Error::new(
                io::ErrorKind::Other,
                format!("Camera frame error: {}", e),
            )),
        }
    }

    #[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
    fn frame<'a>(&'a mut self, _timeout: std::time::Duration) -> std::io::Result<Frame<'a>> {
        Err(io::Error::new(
            io::ErrorKind::Other,
            CAMERA_NOT_SUPPORTED.to_string(),
        ))
    }

    #[cfg(windows)]
    fn is_gdi(&self) -> bool {
        true
    }

    #[cfg(windows)]
    fn set_gdi(&mut self) -> bool {
        true
    }

    #[cfg(feature = "vram")]
    fn device(&self) -> AdapterDevice {
        AdapterDevice::default()
    }

    #[cfg(feature = "vram")]
    fn set_output_texture(&mut self, _texture: bool) {}
}
