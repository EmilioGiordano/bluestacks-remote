//! Audio: captures only what BlueStacks plays (WASAPI process loopback) and
//! encodes it as Opus in 10 ms frames.

use std::{
    mem::ManuallyDrop,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::Duration,
};

use anyhow::{Context, Result, bail};
use unsafe_libopus as opus;
use windows::{
    Win32::{
        Foundation::{CloseHandle, WAIT_OBJECT_0},
        Media::{Audio::*, Multimedia::WAVE_FORMAT_IEEE_FLOAT},
        System::{
            Com::{BLOB, COINIT_MULTITHREADED, CoInitializeEx, StructuredStorage::PROPVARIANT},
            Threading::{CreateEventW, WaitForSingleObject},
            Variant::VT_BLOB,
        },
    },
    core::{HRESULT, IUnknown, Interface, Ref, implement},
};

use crate::log;

const RATE: u32 = 48_000;
const CHANNELS: usize = 2;
const FRAME: usize = 480; // 10 ms
const BITRATE: i32 = 128_000;

pub struct Audio {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Audio {
    /// `sink` receives (pts in µs, Opus packet).
    pub fn start(pid: u32, sink: impl Fn(u64, Vec<u8>) + Send + 'static) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let thread = std::thread::Builder::new()
            .name("audio".into())
            .spawn(move || {
                if let Err(e) = run(pid, &flag, &sink) {
                    log!("audio stopped: {e:#}");
                }
            })
            .ok();
        Self { stop, thread }
    }
}

impl Drop for Audio {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[implement(IActivateAudioInterfaceCompletionHandler)]
struct Activated(mpsc::Sender<()>);

impl IActivateAudioInterfaceCompletionHandler_Impl for Activated_Impl {
    fn ActivateCompleted(&self, _: Ref<IActivateAudioInterfaceAsyncOperation>) -> windows::core::Result<()> {
        let _ = self.0.send(());
        Ok(())
    }
}

/// Audio client that listens only to `pid` and its child processes.
unsafe fn process_loopback(pid: u32) -> Result<IAudioClient> {
    unsafe {
        let mut params = AUDIOCLIENT_ACTIVATION_PARAMS {
            ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
            ..Default::default()
        };
        params.Anonymous.ProcessLoopbackParams = AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
            TargetProcessId: pid,
            ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
        };
        // No Drop: it would try to free `params`, which lives on the stack.
        let mut variant = ManuallyDrop::new(PROPVARIANT::default());
        {
            let inner = &mut *variant.Anonymous.Anonymous;
            inner.vt = VT_BLOB;
            inner.Anonymous.blob = BLOB { cbSize: size_of_val(&params) as u32, pBlobData: &mut params as *mut _ as _ };
        }
        let (tx, rx) = mpsc::channel();
        let handler: IActivateAudioInterfaceCompletionHandler = Activated(tx).into();
        let op = ActivateAudioInterfaceAsync(
            VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
            &IAudioClient::IID,
            Some(&*variant),
            &handler,
        )?;
        rx.recv_timeout(Duration::from_secs(5)).context("Windows did not activate the audio capture")?;
        let (mut result, mut unknown): (HRESULT, Option<IUnknown>) = (HRESULT(0), None);
        op.GetActivateResult(&mut result, &mut unknown)?;
        result.ok()?;
        Ok(unknown.context("empty audio capture")?.cast()?)
    }
}

struct Encoder(*mut opus::OpusEncoder);

impl Encoder {
    fn new() -> Result<Self> {
        unsafe {
            let mut error = 0;
            let st = opus::opus_encoder_create(
                RATE as i32,
                CHANNELS as i32,
                opus::OPUS_APPLICATION_RESTRICTED_LOWDELAY,
                &mut error,
            );
            if st.is_null() || error != 0 {
                bail!("could not create the Opus encoder ({error})");
            }
            opus::opus_encoder_ctl!(st, opus::OPUS_SET_BITRATE_REQUEST, BITRATE);
            Ok(Self(st))
        }
    }

    fn encode(&mut self, pcm: &[f32]) -> Option<Vec<u8>> {
        debug_assert_eq!(pcm.len(), FRAME * CHANNELS);
        let mut out = vec![0u8; 1275];
        let n = unsafe {
            opus::opus_encode_float(self.0, pcm.as_ptr(), FRAME as i32, out.as_mut_ptr(), out.len() as i32)
        };
        (n > 0).then(|| {
            out.truncate(n as usize);
            out
        })
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        unsafe { opus::opus_encoder_destroy(self.0) }
    }
}

fn run(pid: u32, stop: &AtomicBool, sink: &impl Fn(u64, Vec<u8>)) -> Result<()> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let client = process_loopback(pid)?;
        let align = (CHANNELS * 4) as u16;
        let format = WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_IEEE_FLOAT as u16,
            nChannels: CHANNELS as u16,
            nSamplesPerSec: RATE,
            nAvgBytesPerSec: RATE * align as u32,
            nBlockAlign: align,
            wBitsPerSample: 32,
            cbSize: 0,
        };
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
            200_000, // 20 ms
            0,
            &format,
            None,
        )?;
        let event = CreateEventW(None, false, false, None)?;
        client.SetEventHandle(event)?;
        let capture: IAudioCaptureClient = client.GetService()?;
        client.Start()?;

        let mut encoder = Encoder::new()?;
        let mut pcm: Vec<f32> = Vec::with_capacity(FRAME * CHANNELS * 8);
        let mut frames = 0u64;
        while !stop.load(Ordering::Relaxed) {
            if WaitForSingleObject(event, 200) != WAIT_OBJECT_0 {
                continue;
            }
            while capture.GetNextPacketSize()? > 0 {
                let (mut data, mut count, mut flags) = (std::ptr::null_mut(), 0, 0);
                capture.GetBuffer(&mut data, &mut count, &mut flags, None, None)?;
                let samples = count as usize * CHANNELS;
                if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 {
                    pcm.resize(pcm.len() + samples, 0.0);
                } else {
                    pcm.extend_from_slice(std::slice::from_raw_parts(data as *const f32, samples));
                }
                capture.ReleaseBuffer(count)?;
            }
            let mut used = 0;
            for block in pcm.chunks_exact(FRAME * CHANNELS) {
                if let Some(packet) = encoder.encode(block) {
                    sink(frames * FRAME as u64 * 1_000_000 / RATE as u64, packet);
                }
                frames += 1;
                used += block.len();
            }
            pcm.drain(..used);
        }
        let _ = client.Stop();
        let _ = CloseHandle(event);
        Ok(())
    }
}
