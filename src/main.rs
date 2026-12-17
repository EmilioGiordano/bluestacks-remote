//! BlueStacks Remote: streams BlueStacks to a phone's browser.

mod audio;
mod control;
mod server;
mod video;

use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use windows::Win32::{
    Media::timeBeginPeriod,
    System::Threading::{GetCurrentProcess, HIGH_PRIORITY_CLASS, SetPriorityClass},
    UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext},
};

#[macro_export]
macro_rules! log {
    ($($arg:tt)*) => {{
        use std::io::Write;
        #[allow(unused_unsafe)]
        let t = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
        let line = format!("{:02}:{:02}:{:02} {}", t.wHour, t.wMinute, t.wSecond, format_args!($($arg)*));
        let mut out = std::io::stdout().lock();
        let _ = writeln!(out, "{line}");
        let _ = out.flush();
        if let Some(mut file) = $crate::LOG_FILE.get() {
            let _ = writeln!(file, "{line}");
        }
    }};
}

/// Copy of the log in `agent.log`, next to the executable. Starts over on every run.
pub static LOG_FILE: std::sync::OnceLock<std::fs::File> = std::sync::OnceLock::new();

const HELP: &str = "\
Usage: bluestacks-remote [options]

  --device SERIAL   BlueStacks instance (default 127.0.0.1:6610)
  --adb PATH        adb to use (default: the one bundled with BlueStacks)
  --port N          HTTP port (default 8765)
  --token PASSWORD  password (default: the one in token.txt, next to the executable)
  --bitrate MBPS    default maximum bitrate (default 12)
  --fps 30|45|60    (default 60)
  --size N          longest side of the video, 0 = window size (default 1280)
";

struct Args {
    device: String,
    adb: Option<PathBuf>,
    port: u16,
    token: Option<String>,
    params: video::Params,
}

fn parse() -> Result<Args> {
    let mut a = Args {
        device: "127.0.0.1:6610".into(),
        adb: None,
        port: 8765,
        token: None,
        params: video::Params { ceiling: 12_000_000, auto: true, fps: 60, size: 1280 },
    };
    let mut it = std::env::args().skip(1);
    while let Some(key) = it.next() {
        if matches!(key.as_str(), "-h" | "--help") {
            print!("{HELP}");
            std::process::exit(0);
        }
        let value = it.next().with_context(|| format!("missing value for {key}\n\n{HELP}"))?;
        match key.as_str() {
            "--device" => a.device = value,
            "--adb" => a.adb = Some(value.into()),
            "--port" => a.port = value.parse().context("--port")?,
            "--token" => a.token = Some(value),
            "--bitrate" => {
                let mbps: f64 = value.parse().context("--bitrate")?;
                a.params.ceiling = server::nearest_bitrate((mbps * 1e6) as u32);
            }
            "--fps" => a.params.fps = value.parse().context("--fps")?,
            "--size" => a.params.size = value.parse().context("--size")?,
            _ => bail!("unknown option: {key}\n\n{HELP}"),
        }
    }
    if !server::valid(&a.params) {
        bail!("unsupported --fps or --size value\n\n{HELP}");
    }
    Ok(a)
}

/// Password stored next to the executable; creates one if there is none.
fn stored_token() -> Result<String> {
    if let Ok(t) = std::fs::read_to_string(token_path()?)
        && !t.trim().is_empty()
    {
        return Ok(t.trim().to_string());
    }
    let id = windows::core::GUID::new()?; // random (UUID v4)
    let token = format!("kunai-{:08x}", id.data1);
    save_token(&token)?;
    Ok(token)
}

fn token_path() -> Result<PathBuf> {
    Ok(std::env::current_exe()?.with_file_name("token.txt"))
}

pub fn save_token(token: &str) -> Result<()> {
    let path = token_path()?;
    std::fs::write(&path, token).with_context(|| format!("could not save {}", path.display()))
}

fn main() {
    let result = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(Into::into)
        .and_then(|rt| rt.block_on(start()));
    if let Err(e) = result {
        eprintln!("Error: {e:#}");
        // When started with a double click, the window would close before the error can be read.
        if std::env::args().len() == 1 {
            eprintln!("\nPress Enter to exit.");
            let _ = std::io::stdin().read_line(&mut String::new());
        }
        std::process::exit(1);
    }
}

async fn start() -> Result<()> {
    let args = parse()?;
    unsafe {
        // With Windows display scaling, coordinates must be real pixels.
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let _ = SetPriorityClass(GetCurrentProcess(), HIGH_PRIORITY_CLASS);
        timeBeginPeriod(1);
    }
    let exe = args.adb.or_else(control::Adb::locate).context("HD-Adb.exe not found; set its path with --adb")?;
    let token = match args.token {
        Some(t) => t,
        None => stored_token()?,
    };
    if let Ok(file) = std::env::current_exe().and_then(|p| std::fs::File::create(p.with_file_name("agent.log"))) {
        let _ = LOG_FILE.set(file);
    }
    let touches = control::spawn(control::Adb { exe, serial: args.device });
    server::serve(args.port, token, args.params, touches).await
}
