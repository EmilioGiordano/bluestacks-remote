//! BlueStacks window capture, conversion and H.264 encoding, all on the GPU:
//! frames never go through the CPU.
//!
//! A single thread serves a message queue. If the client falls behind, frames are
//! skipped *before* encoding: the reference chain stays intact, so no keyframe is
//! ever needed to recover.

use std::{
    collections::VecDeque,
    mem::ManuallyDrop,
    sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail};
use windows::{
    Foundation::TypedEventHandler,
    Graphics::{
        Capture::{Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession},
        DirectX::{Direct3D11::IDirect3DDevice, DirectXPixelFormat},
        SizeInt32,
    },
    Win32::{
        Foundation::{HMODULE, HWND, LPARAM, RECT},
        Graphics::{
            Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0},
            Direct3D11::*,
            Dwm::{DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute},
            Dxgi::{Common::*, IDXGIDevice},
        },
        Media::MediaFoundation::*,
        System::{
            Com::{COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree},
            Variant::VARIANT,
            WinRT::{
                Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess},
                Graphics::Capture::IGraphicsCaptureItemInterop,
            },
        },
        UI::WindowsAndMessaging::{
            EnumChildWindows, EnumWindows, GetClassNameW, GetWindowRect, GetWindowThreadProcessId, IsIconic,
            IsWindowVisible, SW_SHOWNOACTIVATE, ShowWindow,
        },
    },
    core::{BOOL, GUID, Interface},
};

use crate::log;

#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Params {
    pub ceiling: u32, // bits/s chosen by the user
    pub auto: bool,
    pub fps: u32,
    pub size: u32, // longest side, 0 = window size
}

pub enum Msg {
    Frame,
    NeedInput(u32),
    HaveOutput(u32),
    EncoderFailed(u32, String),
    Ack(u32),
    Key,
    Params(Params),
    WindowClosed,
    Stop,
}

pub enum Event {
    Session { width: u32, height: u32 },
    Bitrate(u32),
    Packet { key: bool, pts: u64, data: Vec<u8> },
    Failed(String),
}

pub struct Video {
    tx: Sender<Msg>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Video {
    pub fn start(params: Params, sink: impl Fn(Event) + Send + 'static) -> Self {
        let (tx, rx) = channel();
        let own = tx.clone();
        let thread = std::thread::Builder::new()
            .name("video".into())
            .spawn(move || {
                if let Err(e) = run(params, own, rx, &sink) {
                    sink(Event::Failed(format!("{e:#}")));
                }
            })
            .expect("could not create the video thread");
        Self { tx, thread: Some(thread) }
    }

    pub fn send(&self, msg: Msg) {
        let _ = self.tx.send(msg);
    }
}

impl Drop for Video {
    fn drop(&mut self) {
        let _ = self.tx.send(Msg::Stop);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

// ---------------------------------------------------------------- window

/// Child window where BlueStacks draws the Android screen.
const RENDER_CLASS: &str = "BlueStacksApp";

#[derive(Clone, Copy)]
pub struct Window {
    pub top: HWND,
    pub render: HWND,
}

pub fn find_window() -> Result<Window> {
    unsafe extern "system" fn child(hwnd: HWND, out: LPARAM) -> BOOL {
        let mut name = [0u16; 64];
        let n = unsafe { GetClassNameW(hwnd, &mut name) } as usize;
        if String::from_utf16_lossy(&name[..n]) == RENDER_CLASS {
            unsafe { *(out.0 as *mut HWND) = hwnd };
            return false.into();
        }
        true.into()
    }
    unsafe extern "system" fn top(hwnd: HWND, out: LPARAM) -> BOOL {
        let mut render = HWND::default();
        unsafe {
            if IsWindowVisible(hwnd).as_bool() {
                let _ = EnumChildWindows(Some(hwnd), Some(child), LPARAM(&mut render as *mut _ as isize));
            }
            if !render.is_invalid() {
                *(out.0 as *mut Option<Window>) = Some(Window { top: hwnd, render });
                return false.into();
            }
        }
        true.into()
    }
    let mut found: Option<Window> = None;
    let _ = unsafe { EnumWindows(Some(top), LPARAM(&mut found as *mut _ as isize)) };
    found.ok_or_else(|| anyhow!("BlueStacks window not found. Is it open?"))
}

pub fn window_pid(w: Window) -> u32 {
    let mut pid = 0;
    unsafe { GetWindowThreadProcessId(w.top, Some(&mut pid)) };
    pid
}

/// Rectangle of the Android screen within the captured image.
fn crop(w: Window, content: SizeInt32) -> Option<RECT> {
    let (mut outer, mut inner) = (RECT::default(), RECT::default());
    unsafe {
        DwmGetWindowAttribute(w.top, DWMWA_EXTENDED_FRAME_BOUNDS, &mut outer as *mut _ as _, size_of::<RECT>() as u32)
            .ok()?;
        GetWindowRect(w.render, &mut inner).ok()?;
    }
    let mut r = RECT {
        left: inner.left - outer.left,
        top: inner.top - outer.top,
        right: inner.right - outer.left,
        bottom: inner.bottom - outer.top,
    };
    // H.264 requires even dimensions: cropping a pixel avoids rescaling (and blurring) everything.
    r.right -= (r.right - r.left) & 1;
    r.bottom -= (r.bottom - r.top) & 1;
    // While resizing, the image and the window may not match.
    let ok = r.left >= 0 && r.top >= 0 && r.right <= content.Width && r.bottom <= content.Height;
    (ok && r.right - r.left >= 64 && r.bottom - r.top >= 64).then_some(r)
}

fn output_size(w: u32, h: u32, max: u32) -> (u32, u32) {
    let scale = if max == 0 { 1.0 } else { (max as f64 / w.max(h) as f64).min(1.0) };
    let even = |v: u32| ((v as f64 * scale).round() as u32 & !1).max(2);
    (even(w), even(h))
}

// ---------------------------------------------------------------- GPU

struct Gpu {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    video: ID3D11VideoDevice,
    video_context: ID3D11VideoContext1,
    manager: IMFDXGIDeviceManager,
    winrt: IDirect3DDevice,
}

impl Gpu {
    fn new() -> Result<Self> {
        unsafe {
            let (mut device, mut context) = (None, None);
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                Some(&[D3D_FEATURE_LEVEL_11_0]),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .context("could not use the GPU")?;
            let (device, context): (ID3D11Device, ID3D11DeviceContext) = (device.unwrap(), context.unwrap());
            // The encoder uses the same device from its own threads.
            let _ = device.cast::<ID3D11Multithread>()?.SetMultithreadProtected(true);
            let dxgi: IDXGIDevice = device.cast()?;
            let _ = dxgi.SetGPUThreadPriority(7); // the game uses the same GPU
            let (mut token, mut manager) = (0, None);
            MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
            let manager: IMFDXGIDeviceManager = manager.unwrap();
            manager.ResetDevice(&device, token)?;
            Ok(Self {
                video: device.cast()?,
                video_context: context.cast()?,
                winrt: CreateDirect3D11DeviceFromDXGIDevice(&dxgi)?.cast()?,
                manager,
                device,
                context,
            })
        }
    }
}

/// Crops, scales and converts BGRA → NV12 with the video processor.
struct Converter {
    processor: ID3D11VideoProcessor,
    enumerator: ID3D11VideoProcessorEnumerator,
    ring: Vec<(ID3D11Texture2D, ID3D11VideoProcessorOutputView)>,
    next: usize,
    source: (u32, u32),
    size: (u32, u32),
}

impl Converter {
    fn new(gpu: &Gpu, source: (u32, u32), size: (u32, u32), fps: u32) -> Result<Self> {
        unsafe {
            let rate = DXGI_RATIONAL { Numerator: fps, Denominator: 1 };
            let enumerator = gpu.video.CreateVideoProcessorEnumerator(&D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputFrameRate: rate,
                InputWidth: source.0,
                InputHeight: source.1,
                OutputFrameRate: rate,
                OutputWidth: size.0,
                OutputHeight: size.1,
                Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
            })?;
            let processor = gpu.video.CreateVideoProcessor(&enumerator, 0)?;
            let c = &gpu.video_context;
            c.VideoProcessorSetStreamFrameFormat(&processor, 0, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE);
            c.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
            c.VideoProcessorSetStreamColorSpace1(&processor, 0, DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709);
            c.VideoProcessorSetOutputColorSpace1(&processor, DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709);
            let full = RECT { left: 0, top: 0, right: size.0 as i32, bottom: size.1 as i32 };
            c.VideoProcessorSetStreamDestRect(&processor, 0, true, Some(&full));
            c.VideoProcessorSetOutputTargetRect(&processor, true, Some(&full));

            let mut ring = Vec::new();
            for _ in 0..6 {
                let mut tex = None;
                gpu.device.CreateTexture2D(
                    &D3D11_TEXTURE2D_DESC {
                        Width: size.0,
                        Height: size.1,
                        MipLevels: 1,
                        ArraySize: 1,
                        Format: DXGI_FORMAT_NV12,
                        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                        Usage: D3D11_USAGE_DEFAULT,
                        BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_VIDEO_ENCODER.0) as u32,
                        ..Default::default()
                    },
                    None,
                    Some(&mut tex),
                )?;
                let tex: ID3D11Texture2D = tex.unwrap();
                let mut view = None;
                gpu.video.CreateVideoProcessorOutputView(
                    &tex,
                    &enumerator,
                    &D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                        ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                        ..Default::default()
                    },
                    Some(&mut view),
                )?;
                ring.push((tex, view.unwrap()));
            }
            Ok(Self { processor, enumerator, ring, next: 0, source, size })
        }
    }

    fn convert(&mut self, gpu: &Gpu, input: &ID3D11Texture2D, rect: RECT) -> Result<ID3D11Texture2D> {
        unsafe {
            let mut view = None;
            gpu.video.CreateVideoProcessorInputView(
                input,
                &self.enumerator,
                &D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                    ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                    ..Default::default()
                },
                Some(&mut view),
            )?;
            gpu.video_context.VideoProcessorSetStreamSourceRect(&self.processor, 0, true, Some(&rect));
            let (texture, out) = &self.ring[self.next];
            self.next = (self.next + 1) % self.ring.len();
            let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                pInputSurface: ManuallyDrop::new(view),
                ..Default::default()
            };
            let done = gpu.video_context.VideoProcessorBlt(&self.processor, out, 0, std::slice::from_ref(&stream));
            ManuallyDrop::drop(&mut stream.pInputSurface);
            done?;
            gpu.context.Flush();
            Ok(texture.clone())
        }
    }
}

// ---------------------------------------------------------------- encoder

struct Encoder {
    mft: IMFTransform,
    codec: ICodecAPI,
    generation: u32,
    credits: u32, // frames the encoder asked for and has not been given yet
    header: Vec<u8>,
}

/// AMD's driver accepts changing only the mean bitrate but ignores it: the maximum
/// and the buffer must change too. The small buffer (50 ms) spreads bits evenly
/// across frames, which is what avoids latency spikes.
unsafe fn set_rate(codec: &ICodecAPI, bitrate: u32) {
    for (key, value) in [
        (&CODECAPI_AVEncCommonMaxBitRate, bitrate),
        (&CODECAPI_AVEncCommonBufferSize, bitrate / 20),
        (&CODECAPI_AVEncCommonMeanBitRate, bitrate),
    ] {
        if let Err(e) = unsafe { codec.SetValue(key, &value.into()) } {
            log!("encoder: could not set the bitrate ({})", e.message());
        }
    }
}

fn pack(hi: u32, lo: u32) -> u64 {
    (hi as u64) << 32 | lo as u64
}

impl Encoder {
    fn new(gpu: &Gpu, size: (u32, u32), fps: u32, bitrate: u32, generation: u32, tx: Sender<Msg>) -> Result<Self> {
        let info = |guid| MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: guid };
        let (mut list, mut count) = (std::ptr::null_mut(), 0);
        let mut last = anyhow!("no hardware H.264 encoder");
        unsafe {
            MFTEnumEx(
                MFT_CATEGORY_VIDEO_ENCODER,
                MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
                Some(&info(MFVideoFormat_NV12)),
                Some(&info(MFVideoFormat_H264)),
                &mut list,
                &mut count,
            )?;
            let found: Vec<IMFActivate> = (0..count as usize).filter_map(|i| std::ptr::read(list.add(i))).collect();
            CoTaskMemFree(Some(list as _));
            for activate in found {
                match Self::open(&activate, gpu, size, fps, bitrate, generation, tx.clone()) {
                    Ok(e) => return Ok(e),
                    Err(e) => last = e.context("the hardware encoder failed"),
                }
            }
        }
        Err(last)
    }

    unsafe fn open(
        activate: &IMFActivate,
        gpu: &Gpu,
        size: (u32, u32),
        fps: u32,
        bitrate: u32,
        generation: u32,
        tx: Sender<Msg>,
    ) -> Result<Self> {
        unsafe {
            let mft: IMFTransform = activate.ActivateObject()?;
            mft.GetAttributes()?.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
            mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, gpu.manager.as_raw() as usize)?;
            let codec: ICodecAPI = mft.cast()?;
            let set = |name: &str, key: &GUID, value: VARIANT| {
                if let Err(e) = codec.SetValue(key, &value) {
                    log!("encoder: {name} not available ({})", e.message());
                }
            };
            set("low latency", &CODECAPI_AVLowLatencyMode, true.into());
            set(
                "constant bitrate",
                &CODECAPI_AVEncCommonRateControlMode,
                (eAVEncCommonRateControlMode_CBR.0 as u32).into(),
            );
            set_rate(&codec, bitrate);
            set("no B-frames", &CODECAPI_AVEncMPVDefaultBPictureCount, 0u32.into());
            // Keyframes are requested explicitly; periodic ones would only add spikes.
            set("GOP", &CODECAPI_AVEncMPVGOPSize, (fps * 60).into());

            let color = |t: &IMFMediaType| -> windows::core::Result<()> {
                t.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32)?;
                t.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32)?;
                t.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
                t.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)
            };
            let video_type = |subtype: &GUID| -> windows::core::Result<IMFMediaType> {
                let t = MFCreateMediaType()?;
                t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                t.SetGUID(&MF_MT_SUBTYPE, subtype)?;
                t.SetUINT64(&MF_MT_FRAME_SIZE, pack(size.0, size.1))?;
                t.SetUINT64(&MF_MT_FRAME_RATE, pack(fps, 1))?;
                t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1))?;
                t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
                color(&t)?;
                Ok(t)
            };
            let output = video_type(&MFVideoFormat_H264)?;
            output.SetUINT32(&MF_MT_AVG_BITRATE, bitrate)?;
            output.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_High.0 as u32)?;
            mft.SetOutputType(0, &output, 0).context("output type")?;
            mft.SetInputType(0, &video_type(&MFVideoFormat_NV12)?, 0).context("input type")?;

            let events: IMFMediaEventGenerator = mft.cast()?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;

            struct Pump(IMFMediaEventGenerator);
            unsafe impl Send for Pump {} // async MFTs can be used from any thread
            let pump = Pump(events);
            std::thread::Builder::new().name("encoder".into()).spawn(move || {
                let pump = pump;
                // GetEvent fails on Shutdown: that is how this thread ends.
                while let Ok(event) = pump.0.GetEvent(MF_EVENT_FLAG_NONE) {
                    let msg = match event.GetType().map(|t| MF_EVENT_TYPE(t as i32)) {
                        Ok(t) if t == METransformNeedInput => Msg::NeedInput(generation),
                        Ok(t) if t == METransformHaveOutput => Msg::HaveOutput(generation),
                        Ok(t) if t == MEError => {
                            let why = event.GetStatus().map(|s| s.message()).unwrap_or_default();
                            Msg::EncoderFailed(generation, why)
                        }
                        _ => continue,
                    };
                    if tx.send(msg).is_err() {
                        break;
                    }
                }
            })?;
            Ok(Self { mft, codec, generation, credits: 0, header: Vec::new() })
        }
    }

    fn set_bitrate(&self, bitrate: u32) {
        unsafe { set_rate(&self.codec, bitrate) }
    }

    fn submit(&mut self, texture: &ID3D11Texture2D, pts_us: u64, fps: u32, key: bool) -> Result<()> {
        unsafe {
            if key {
                let one: VARIANT = 1u32.into();
                self.codec.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &one)?;
            }
            let buffer = MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, texture, 0, false)?;
            buffer.SetCurrentLength(buffer.cast::<IMF2DBuffer>()?.GetContiguousLength()?)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(pts_us as i64 * 10)?;
            sample.SetSampleDuration(10_000_000 / fps as i64)?;
            self.mft.ProcessInput(0, &sample, 0)?;
            self.credits -= 1;
            Ok(())
        }
    }

    /// Returns (keyframe, pts in µs, Annex B), or None if the format changed.
    fn receive(&mut self) -> Result<Option<(bool, u64, Vec<u8>)>> {
        unsafe {
            let mut out = MFT_OUTPUT_DATA_BUFFER::default();
            let mut status = 0;
            let done = self.mft.ProcessOutput(0, std::slice::from_mut(&mut out), &mut status);
            let sample = ManuallyDrop::take(&mut out.pSample);
            drop(ManuallyDrop::take(&mut out.pEvents));
            if let Err(e) = done {
                if e.code() == MF_E_TRANSFORM_STREAM_CHANGE {
                    let t = self.mft.GetOutputAvailableType(0, 0)?;
                    self.mft.SetOutputType(0, &t, 0)?;
                    return Ok(None);
                }
                return Err(e.into());
            }
            let sample = sample.context("the encoder returned no data")?;
            let key = sample.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) != 0;
            let pts = sample.GetSampleTime()? as u64 / 10;
            let buffer = sample.ConvertToContiguousBuffer()?;
            let (mut ptr, mut len) = (std::ptr::null_mut(), 0);
            buffer.Lock(&mut ptr, None, Some(&mut len))?;
            let mut data = std::slice::from_raw_parts(ptr, len as usize).to_vec();
            buffer.Unlock()?;
            if key && !has_sps(&data) {
                if self.header.is_empty() {
                    let t = self.mft.GetOutputCurrentType(0)?;
                    let mut header = vec![0u8; t.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER)? as usize];
                    t.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut header, None)?;
                    self.header = header;
                }
                data.splice(0..0, self.header.iter().copied());
            }
            Ok(Some((key, pts, data)))
        }
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        unsafe {
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            if let Ok(s) = self.mft.cast::<IMFShutdown>() {
                let _ = s.Shutdown();
            }
        }
    }
}

fn has_sps(data: &[u8]) -> bool {
    data[..data.len().min(256)].windows(4).any(|w| w[..3] == [0, 0, 1] && w[3] & 0x1f == 7)
}

// ---------------------------------------------------------------- network

/// Tracks sent but unacknowledged frames and decides whether to send another.
struct Link {
    sent: VecDeque<Instant>,
    acked: u32,
    rtts: VecDeque<(Instant, Duration)>,
    ceiling: u32,
    auto: bool,
    bitrate: u32,
    skipped: u32,
    passed: u32,
    last_eval: Instant,
    calm: u32,
    failed: Option<(u32, Instant)>, // bitrate that saturated the link
}

const MIN_BITRATE: u32 = 1_000_000;
/// Delay tolerated over the base ping before frames start being skipped.
const LATENCY_BUDGET: Duration = Duration::from_millis(45);

impl Link {
    fn new(p: Params) -> Self {
        Self {
            sent: VecDeque::new(),
            acked: 0,
            rtts: VecDeque::new(),
            ceiling: p.ceiling,
            auto: p.auto,
            bitrate: p.ceiling,
            skipped: 0,
            passed: 0,
            last_eval: Instant::now(),
            calm: 0,
            failed: None,
        }
    }

    fn ack(&mut self, count: u32) {
        let now = Instant::now();
        for _ in 0..count.wrapping_sub(self.acked).min(self.sent.len() as u32) {
            let t = self.sent.pop_front().unwrap();
            self.rtts.push_back((now, now - t));
        }
        self.acked = count;
        while self.rtts.front().is_some_and(|(t, _)| now - *t > Duration::from_secs(10)) {
            self.rtts.pop_front();
        }
    }

    fn open(&mut self) -> bool {
        let Some(oldest) = self.sent.front().map(|t| t.elapsed()) else { return true };
        if oldest > Duration::from_secs(2) {
            self.sent.clear(); // lost acks
            return true;
        }
        let base = self.rtts.iter().map(|r| r.1).min().unwrap_or(Duration::from_millis(60));
        oldest < base + LATENCY_BUDGET
    }

    /// Adjusts the bitrate once per second. Returns the new one if it changed.
    fn evaluate(&mut self) -> Option<u32> {
        if self.last_eval.elapsed() < Duration::from_secs(1) {
            return None;
        }
        self.last_eval = Instant::now();
        let (skipped, total) = (self.skipped, self.skipped + self.passed);
        (self.skipped, self.passed) = (0, 0);
        if !self.auto || total < 10 {
            return None;
        }
        let target = if skipped * 10 > total {
            self.calm = 0;
            self.failed = Some((self.bitrate, Instant::now()));
            (self.bitrate as u64 * 7 / 10) as u32
        } else {
            self.calm += 1;
            if self.calm < 3 || skipped > 0 {
                return None;
            }
            let up = (self.bitrate as u64 * 115 / 100) as u32;
            // Do not retry a bitrate that just failed.
            match self.failed {
                Some((bad, when)) if up as u64 * 10 >= bad as u64 * 9 && when.elapsed() < Duration::from_secs(30) => return None,
                _ => up,
            }
        };
        let target = target.clamp(MIN_BITRATE.min(self.ceiling), self.ceiling);
        (target != self.bitrate).then(|| {
            self.bitrate = target;
            target
        })
    }
}

// ---------------------------------------------------------------- thread

struct Capture {
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    size: SizeInt32,
}

impl Capture {
    fn new(gpu: &Gpu, window: Window, tx: Sender<Msg>) -> Result<Self> {
        let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
        let item: GraphicsCaptureItem = unsafe { interop.CreateForWindow(window.top)? };
        let size = item.Size()?;
        let format = DirectXPixelFormat::B8G8R8A8UIntNormalized;
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(&gpu.winrt, format, 3, size)?;
        let on_frame = tx.clone();
        pool.FrameArrived(&TypedEventHandler::new(move |_, _| {
            let _ = on_frame.send(Msg::Frame);
            Ok(())
        }))?;
        item.Closed(&TypedEventHandler::new(move |_, _| {
            let _ = tx.send(Msg::WindowClosed);
            Ok(())
        }))?;
        let session = pool.CreateCaptureSession(&item)?;
        // Optional: not available in every Windows version.
        let _ = session.SetIsCursorCaptureEnabled(false);
        let _ = session.SetIsBorderRequired(false);
        let _ = session.SetMinUpdateInterval(windows::Foundation::TimeSpan { Duration: 40_000 });
        session.StartCapture()?;
        Ok(Self { pool, session, size })
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}

fn run(mut params: Params, tx: Sender<Msg>, rx: Receiver<Msg>, sink: &impl Fn(Event)) -> Result<()> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        MFStartup(MF_VERSION, MFSTARTUP_LITE)?;
    }
    let window = find_window()?;
    unsafe {
        if IsIconic(window.top).as_bool() {
            let _ = ShowWindow(window.top, SW_SHOWNOACTIVATE);
        }
    }
    let gpu = Gpu::new()?;
    let mut capture = Capture::new(&gpu, window, tx.clone())?;
    let mut link = Link::new(params);
    let mut converter: Option<Converter> = None;
    let mut encoder: Option<Encoder> = None;
    let mut generation = 0;
    let mut pending: Option<Direct3D11CaptureFrame> = None; // newest frame not encoded yet
    let mut last: Option<ID3D11Texture2D> = None; // last encoded frame, to repeat it
    let mut want_key = true;
    let start = Instant::now();
    let mut due = start;
    let mut timing = Timing::default();

    loop {
        let msg = match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(m) => Some(m),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => return Ok(()),
        };
        match msg {
            Some(Msg::Stop) => return Ok(()),
            Some(Msg::WindowClosed) => bail!("the BlueStacks window was closed"),
            Some(Msg::EncoderFailed(g, why)) if g == generation => bail!("the encoder failed: {why}"),
            Some(Msg::Ack(n)) => link.ack(n),
            Some(Msg::Key) => want_key = true,
            Some(Msg::Params(p)) => {
                if (p.fps, p.size) != (params.fps, params.size) {
                    // Restarting the capture guarantees a frame even if the game is still.
                    (encoder, converter, pending, last) = (None, None, None, None);
                    capture = Capture::new(&gpu, window, tx.clone())?;
                }
                params = p;
                (link.ceiling, link.auto, link.bitrate) = (p.ceiling, p.auto, p.ceiling);
                if let Some(e) = &encoder {
                    e.set_bitrate(p.ceiling);
                }
                sink(Event::Bitrate(p.ceiling));
            }
            Some(Msg::Frame) => {
                while let Ok(f) = capture.pool.TryGetNextFrame() {
                    if pending.replace(f).is_some() {
                        link.skipped += !link.open() as u32;
                    }
                }
            }
            Some(Msg::NeedInput(g)) => {
                if let Some(e) = encoder.as_mut().filter(|e| e.generation == g) {
                    e.credits += 1;
                }
            }
            Some(Msg::HaveOutput(g)) => {
                if let Some(e) = encoder.as_mut().filter(|e| e.generation == g) {
                    if let Some((key, pts, data)) = e.receive()? {
                        timing.add((start.elapsed().as_micros() as u64).saturating_sub(pts), data.len());
                        link.sent.push_back(Instant::now());
                        link.passed += 1;
                        sink(Event::Packet { key, pts, data });
                    }
                }
            }
            _ => {}
        }
        if let Some(b) = link.evaluate() {
            if let Some(e) = &encoder {
                e.set_bitrate(b);
            }
            sink(Event::Bitrate(b));
        }

        // Is there something to encode, and is this a good time?
        let now = Instant::now();
        if !(pending.is_some() || (want_key && last.is_some())) || !link.open() {
            continue;
        }
        if pending.is_some() && now + Duration::from_millis(4) < due {
            continue; // above the requested FPS
        }
        if encoder.as_ref().is_some_and(|e| e.credits == 0) {
            continue;
        }

        if let Some(frame) = &pending {
            let content = frame.ContentSize()?;
            if content != capture.size {
                capture.size = content;
                pending = None;
                let format = DirectXPixelFormat::B8G8R8A8UIntNormalized;
                capture.pool.Recreate(&gpu.winrt, format, 3, content)?;
                continue;
            }
            let Some(rect) = crop(window, content) else {
                pending = None;
                continue;
            };
            let source = ((rect.right - rect.left) as u32, (rect.bottom - rect.top) as u32);
            let size = output_size(source.0, source.1, params.size);
            if converter.as_ref().is_none_or(|c| c.source != source) {
                let resized = converter.as_ref().is_none_or(|c| c.size != size);
                last = None;
                converter = Some(Converter::new(&gpu, source, size, params.fps)?);
                if resized || encoder.is_none() {
                    generation += 1;
                    drop(encoder.take());
                    encoder = Some(Encoder::new(&gpu, size, params.fps, link.bitrate, generation, tx.clone())?);
                    want_key = true;
                    sink(Event::Session { width: size.0, height: size.1 });
                    continue; // the encoder has not asked for its first frame yet
                }
            }
            let access: IDirect3DDxgiInterfaceAccess = frame.Surface()?.cast()?;
            let texture: ID3D11Texture2D = unsafe { access.GetInterface()? };
            last = Some(converter.as_mut().unwrap().convert(&gpu, &texture, rect)?);
            pending = None;
            let interval = Duration::from_secs(1) / params.fps;
            due = if now > due + interval { now + interval } else { due + interval };
        }
        if let (Some(e), Some(texture)) = (encoder.as_mut(), &last) {
            e.submit(texture, (now - start).as_micros() as u64, params.fps, want_key)?;
            want_key = false;
        }
    }
}

/// Conversion + encoding time summary, every 10 s.
#[derive(Default)]
struct Timing {
    samples: Vec<u64>,
    bytes: usize,
    since: Option<Instant>,
}

impl Timing {
    fn add(&mut self, micros: u64, bytes: usize) {
        self.samples.push(micros);
        self.bytes += bytes;
        let since = *self.since.get_or_insert_with(Instant::now);
        let secs = since.elapsed().as_secs_f64();
        if secs >= 10.0 {
            self.samples.sort_unstable();
            let n = self.samples.len();
            log!(
                "[pc] {:.1} fps, {:.2} Mbps, convert+encode {:.1} ms (p95 {:.1})",
                n as f64 / secs,
                self.bytes as f64 * 8.0 / secs / 1e6,
                self.samples[n / 2] as f64 / 1e3,
                self.samples[n * 95 / 100] as f64 / 1e3
            );
            *self = Self { since: Some(Instant::now()), ..Default::default() };
        }
    }
}
