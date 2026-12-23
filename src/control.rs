//! Touch input: runs scrcpy-server on Android with only the control channel and
//! keeps it alive, reconnecting if BlueStacks restarts.
//!
//! It is never asked for video: on BlueStacks Desktop 16, capturing the screen
//! from inside Android hangs the compositor.

use std::{
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpStream,
    process::Command,
    sync::mpsc,
    time::{sleep, timeout},
};

use crate::log;

const SERVER: &[u8] = include_bytes!("../assets/scrcpy-server-v5.1");
const SERVER_VERSION: &str = "5.1";
const DEVICE_PATH: &str = "/data/local/tmp/bsremote-rs-server.jar";
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Clone, Copy)]
pub struct Touch {
    pub action: u8, // 0 = down, 1 = up, 2 = move, 3 = cancel
    pub pointer: u8,
    pub x: u16, // 0..=65535 across the screen
    pub y: u16,
}

#[derive(Clone)]
pub struct Adb {
    pub exe: PathBuf,
    pub serial: String,
}

impl Adb {
    /// Finds the adb bundled with BlueStacks, in any of its variants.
    pub fn locate() -> Option<PathBuf> {
        let mut found: Vec<PathBuf> = ["C:\\Program Files", "C:\\Program Files (x86)"]
            .iter()
            .filter_map(|d| std::fs::read_dir(d).ok())
            .flatten()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with("BlueStacks"))
            .map(|e| e.path().join("HD-Adb.exe"))
            .filter(|p| p.is_file())
            .collect();
        found.sort();
        found.pop()
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut c = Command::new(&self.exe);
        c.args(args).stdin(Stdio::null()).creation_flags(CREATE_NO_WINDOW).kill_on_drop(true);
        c
    }

    async fn run(&self, args: &[&str]) -> Result<String> {
        let out = timeout(Duration::from_secs(20), self.command(args).output())
            .await
            .map_err(|_| anyhow!("adb {}: no response", args[0]))?
            .context("could not run adb")?;
        let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if !out.status.success() {
            bail!("adb {}: {} {text}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim());
        }
        Ok(text)
    }

    async fn device(&self, args: &[&str]) -> Result<String> {
        self.run(&[&["-s", &self.serial], args].concat()).await
    }

    async fn connect(&self) -> Result<()> {
        if self.serial.contains(':') {
            self.run(&["connect", &self.serial]).await?;
        }
        let state = self.device(&["get-state"]).await.unwrap_or_default();
        if state != "device" {
            bail!("{} is not responding. Is BlueStacks open with ADB enabled?", self.serial);
        }
        Ok(())
    }
}

/// Starts the channel in the background. Touches are dropped while disconnected.
pub fn spawn(adb: Adb) -> mpsc::UnboundedSender<Touch> {
    let (tx, mut rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let jar = std::env::temp_dir().join("bsremote-rs-server.jar");
        let mut last = String::new();
        loop {
            match session(&adb, &jar, &mut rx).await {
                Ok(()) => return, // the program is shutting down
                Err(e) => {
                    let text = format!("{e:#}");
                    if text != last {
                        log!("touch disconnected: {text}");
                        last = text;
                    }
                }
            }
            sleep(Duration::from_millis(1500)).await;
            while rx.try_recv().is_ok() {}
        }
    });
    tx
}

async fn session(adb: &Adb, jar: &Path, rx: &mut mpsc::UnboundedReceiver<Touch>) -> Result<()> {
    adb.connect().await?;
    let (width, height) = screen_size(&adb.device(&["shell", "wm size"]).await?)?;
    tokio::fs::write(jar, SERVER).await?;
    // Every time: scrcpy-server deletes its own file on startup.
    adb.device(&["push", &jar.to_string_lossy(), DEVICE_PATH]).await?;

    let scid = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.subsec_nanos() & 0x7fff_ffff;
    // BlueStacks' adb (1.0.36) does not report the port it assigns for "tcp:0".
    let port = std::net::TcpListener::bind("127.0.0.1:0")?.local_addr()?.port();
    let local = format!("tcp:{port}");
    adb.device(&["forward", &local, &format!("localabstract:scrcpy_{scid:08x}")]).await?;
    let result = talk(adb, scid, port, (width, height), rx).await;
    let _ = adb.device(&["forward", "--remove", &local]).await;
    result
}

async fn talk(
    adb: &Adb,
    scid: u32,
    port: u16,
    size: (u16, u16),
    rx: &mut mpsc::UnboundedReceiver<Touch>,
) -> Result<()> {
    let server = format!(
        "CLASSPATH={DEVICE_PATH} app_process / com.genymobile.scrcpy.Server {SERVER_VERSION} scid={scid:08x} \
         log_level=info tunnel_forward=true video=false audio=false control=true clipboard_autosync=false \
         power_on=false stay_awake=false"
    );
    let mut child = adb
        .command(&["-s", &adb.serial, "shell", &server])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("could not run adb")?;
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    tokio::spawn(async move {
        while let Ok(Some(line)) = lines.next_line().await {
            if !line.trim().is_empty() {
                log!("[android] {}", line.trim());
            }
        }
    });

    let mut stream = first_connection(port).await?;
    stream.set_nodelay(true)?;
    let mut name = [0u8; 64];
    stream.read_exact(&mut name).await?;
    log!("touch connected ({}x{})", size.0, size.1);
    while rx.try_recv().is_ok() {}

    // The resolution can change while connected (BlueStacks settings, "wm size"): keep it current.
    let current = Arc::new(AtomicU32::new(pack(size)));
    let watcher = {
        let (adb, current) = (adb.clone(), current.clone());
        tokio::spawn(async move {
            loop {
                sleep(Duration::from_secs(2)).await;
                let Ok(text) = adb.device(&["shell", "wm size"]).await else { continue };
                let Ok(now) = screen_size(&text) else { continue };
                if current.swap(pack(now), Ordering::Relaxed) != pack(now) {
                    log!("touch resolution now {}x{}", now.0, now.1);
                }
            }
        })
    };
    let _stop_watcher = AbortOnDrop(watcher);

    let (mut reader, mut writer) = stream.split();
    let mut discard = [0u8; 1024];
    let mut out = Vec::with_capacity(32 * 8);
    let mut marked = std::time::Instant::now() - Duration::from_secs(1);
    loop {
        tokio::select! {
            biased;
            touch = rx.recv() => {
                let Some(touch) = touch else { return Ok(()) };
                out.clear();
                let size = unpack(current.load(Ordering::Relaxed));
                encode(touch, size, &mut out);
                while let Ok(more) = rx.try_recv() {
                    encode(more, size, &mut out);
                }
                writer.write_all(&out).await?;
                if marked.elapsed() > Duration::from_millis(500) {
                    marked = std::time::Instant::now();
                    mark_touch();
                }
            }
            n = reader.read(&mut discard) => {
                if n? == 0 {
                    bail!("Android closed the channel");
                }
            }
        }
    }
}

/// adb accepts the connection even if the server is not listening yet: the first
/// byte confirms there is someone on the other side.
async fn first_connection(port: u16) -> Result<TcpStream> {
    for _ in 0..100 {
        if let Ok(mut s) = TcpStream::connect(("127.0.0.1", port)).await {
            let mut byte = [0u8; 1];
            if let Ok(Ok(_)) = timeout(Duration::from_secs(2), s.read_exact(&mut byte)).await {
                return Ok(s);
            }
        }
        sleep(Duration::from_millis(100)).await;
    }
    bail!("scrcpy-server did not respond")
}

/// Scripts that drive the game too (TAM-Automation) read this file's time to leave the
/// screen alone while the player is using it: %LOCALAPPDATA%\bluestacks-remote\last-touch.
fn mark_touch() {
    let Some(dir) = std::env::var_os("LOCALAPPDATA").map(|d| PathBuf::from(d).join("bluestacks-remote")) else { return };
    tokio::spawn(async move {
        let _ = tokio::fs::create_dir_all(&dir).await;
        let _ = tokio::fs::write(dir.join("last-touch"), b"").await;
    });
}

fn pack((w, h): (u16, u16)) -> u32 {
    (w as u32) << 16 | h as u32
}

fn unpack(v: u32) -> (u16, u16) {
    ((v >> 16) as u16, v as u16)
}

struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn screen_size(text: &str) -> Result<(u16, u16)> {
    // "Physical size: 1920x1080"; if there is an "Override size", it comes last and wins.
    let last = text.lines().rev().find_map(|l| {
        let (w, h) = l.split_once("size:")?.1.trim().split_once('x')?;
        Some((w.parse().ok()?, h.parse().ok()?))
    });
    last.with_context(|| format!("could not parse the Android resolution: {text}"))
}

/// scrcpy's INJECT_TOUCH_EVENT message (32 bytes).
fn encode(t: Touch, (width, height): (u16, u16), out: &mut Vec<u8>) {
    let scale = |v: u16, max: u16| (v as u32 * (max as u32 - 1) + 32767) / 65535;
    let pressure: u16 = if matches!(t.action, 1 | 3) { 0 } else { 0xffff };
    out.extend([2, t.action]);
    out.extend((t.pointer as u64).to_be_bytes());
    out.extend(scale(t.x, width).to_be_bytes());
    out.extend(scale(t.y, height).to_be_bytes());
    out.extend(width.to_be_bytes());
    out.extend(height.to_be_bytes());
    out.extend(pressure.to_be_bytes());
    out.extend([0u8; 8]); // mouse buttons
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn touch_message_layout() {
        let mut out = Vec::new();
        encode(Touch { action: 0, pointer: 3, x: 65535, y: 0 }, (1920, 1080), &mut out);
        assert_eq!(out.len(), 32);
        assert_eq!(out[..10], [2, 0, 0, 0, 0, 0, 0, 0, 0, 3]);
        assert_eq!(out[10..14], 1919u32.to_be_bytes());
        assert_eq!(out[14..18], 0u32.to_be_bytes());
        assert_eq!(out[18..24], [7, 128, 4, 56, 255, 255]);
    }

    #[test]
    fn override_size_wins() {
        assert_eq!(screen_size("Physical size: 1920x1080").unwrap(), (1920, 1080));
        assert_eq!(screen_size("Physical size: 1920x1080\r\nOverride size: 1280x720\r\n").unwrap(), (1280, 720));
        assert!(screen_size("error").is_err());
    }
}
