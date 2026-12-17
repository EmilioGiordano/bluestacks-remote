//! HTTP + WebSocket. Serves one client at a time: the last one to connect wins.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use anyhow::{Context, Result};
use axum::{
    Router,
    body::Bytes,
    extract::{
        Query, State, WebSocketUpgrade,
        ws::{Message, WebSocket},
    },
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
    serve::ListenerExt,
};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::sync::{Notify, mpsc};

use crate::{
    audio::Audio,
    control::Touch,
    log,
    video::{self, Event, Msg, Params, Video},
};

const BITRATES: [u32; 14] = [
    1_000_000, 1_500_000, 2_500_000, 4_000_000, 6_000_000, 8_000_000, 12_000_000, 16_000_000, 20_000_000, 30_000_000,
    40_000_000, 60_000_000, 80_000_000, 120_000_000,
];
const FPS: [u32; 3] = [30, 45, 60];
const SIZES: [u32; 5] = [854, 1280, 1600, 1920, 0];

const WS_VIDEO: u8 = 1;
const WS_AUDIO: u8 = 2;
const WS_TOUCH: u8 = 0x10;
const WS_ACK: u8 = 0x11;

pub fn nearest_bitrate(v: u32) -> u32 {
    BITRATES.into_iter().min_by_key(|b| b.abs_diff(v)).unwrap()
}

pub fn valid(p: &Params) -> bool {
    FPS.contains(&p.fps) && SIZES.contains(&p.size) && BITRATES.contains(&p.ceiling)
}

type Settings = (Params, bool); // and whether it wants audio

/// Applies the settings sent by a client; if any is invalid, none are applied.
fn merge((p, audio): Settings, number: impl Fn(&str) -> Option<u32>) -> Settings {
    let new = Params {
        ceiling: number("bitrate").unwrap_or(p.ceiling),
        fps: number("fps").unwrap_or(p.fps),
        size: number("size").unwrap_or(p.size),
        auto: number("auto").map_or(p.auto, |v| v != 0),
    };
    if valid(&new) { (new, number("audio").map_or(audio, |v| v != 0)) } else { (p, audio) }
}

struct App {
    token: Mutex<String>,
    touches: mpsc::UnboundedSender<Touch>,
    defaults: Params,
    current: Mutex<Arc<Notify>>,     // tells the previous client it was replaced
    streaming: tokio::sync::Mutex<()>, // only one captures at a time
}

pub async fn serve(port: u16, token: String, params: Params, touches: mpsc::UnboundedSender<Touch>) -> Result<()> {
    let listener = tokio::net::TcpListener::bind(("0.0.0.0", port))
        .await
        .with_context(|| format!("could not use port {port}. Is another instance running?"))?
        .tap_io(|s| {
            let _ = s.set_nodelay(true);
        });
    println!("\n{}\n BlueStacks Remote is ready\n Password: {token}", "=".repeat(56));
    for ip in local_ips() {
        println!("   http://{ip}:{port}/");
    }
    println!("{}\n", "=".repeat(56));

    let app = Arc::new(App {
        token: Mutex::new(token),
        touches,
        defaults: params,
        current: Mutex::new(Arc::new(Notify::new())),
        streaming: tokio::sync::Mutex::new(()),
    });
    let file = |kind: &'static str, body: &'static [u8]| {
        get(move || async move { ([(header::CONTENT_TYPE, kind), (header::CACHE_CONTROL, "no-cache")], body) })
    };
    let router = Router::new()
        .route("/", file("text/html; charset=utf-8", include_bytes!("../web/index.html")))
        .route("/static/app.js", file("text/javascript; charset=utf-8", include_bytes!("../web/app.js")))
        .route("/static/stream.js", file("text/javascript; charset=utf-8", include_bytes!("../web/stream.js")))
        .route("/static/sky.js", file("text/javascript; charset=utf-8", include_bytes!("../web/sky.js")))
        .route("/static/title.woff2", file("font/woff2", include_bytes!("../web/title.woff2")))
        .route("/static/style.css", file("text/css; charset=utf-8", include_bytes!("../web/style.css")))
        .route("/favicon.ico", file("image/x-icon", include_bytes!("../assets/icon.ico")))
        .route("/static/icon-192.png", file("image/png", include_bytes!("../web/icon-192.png")))
        .route("/static/icon-512.png", file("image/png", include_bytes!("../web/icon-512.png")))
        .route("/static/manifest.json", file("application/manifest+json", include_bytes!("../web/manifest.json")))
        .route("/ws", get(upgrade))
        .with_state(app);
    axum::serve(listener, router)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
            std::process::exit(0);
        })
        .await?;
    Ok(())
}

/// IPs of the interfaces used to reach the network.
fn local_ips() -> Vec<String> {
    // Connecting a UDP socket sends nothing: it only picks the outgoing interface.
    let ip = std::net::UdpSocket::bind("0.0.0.0:0").and_then(|s| {
        s.connect("192.0.2.1:9")?;
        s.local_addr()
    });
    ip.map(|a| vec![a.ip().to_string()]).unwrap_or_default()
}

/// Changes the password and saves it for next time.
fn change_token(app: &App, new: &str) -> Result<()> {
    let new = new.trim();
    if !(8..=64).contains(&new.chars().count()) || new.chars().any(char::is_control) {
        anyhow::bail!("Use between 8 and 64 characters.");
    }
    crate::save_token(new)?;
    *app.token.lock().unwrap() = new.to_string();
    log!("password changed");
    Ok(())
}

fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0, |d, (x, y)| d | (x ^ y)) == 0
}

async fn upgrade(
    State(app): State<Arc<App>>,
    Query(query): Query<HashMap<String, String>>,
    ws: WebSocketUpgrade,
) -> Response {
    if !query.get("token").is_some_and(|t| same(t, &app.token.lock().unwrap())) {
        return (StatusCode::UNAUTHORIZED, "invalid token").into_response();
    }
    // Each device brings its own quality: the PC's does not stick to the phone.
    let settings = merge((app.defaults, true), |key| query.get(key)?.parse().ok());
    ws.max_message_size(1 << 16).on_upgrade(move |socket| client(app, socket, settings))
}

fn media(kind: u8, flags: u8, pts: u64, data: &[u8]) -> Message {
    let mut out = Vec::with_capacity(10 + data.len());
    out.extend([kind, flags]);
    out.extend(pts.to_be_bytes());
    out.extend(data);
    Message::Binary(Bytes::from(out))
}

fn text(v: Value) -> Message {
    Message::Text(v.to_string().into())
}

fn state((p, audio): Settings, bitrate: u32) -> Message {
    text(json!({
        "t": "state", "auto": p.auto, "bitrate": bitrate, "ceiling": p.ceiling, "fps": p.fps, "size": p.size,
        "audio": audio, "options": { "bitrates": BITRATES, "fps": FPS, "sizes": SIZES },
    }))
}

fn start_audio(tx: &mpsc::UnboundedSender<Message>) -> Option<Audio> {
    let pid = video::window_pid(video::find_window().ok()?);
    let tx = tx.clone();
    Some(Audio::start(pid, move |pts, data| {
        let _ = tx.send(media(WS_AUDIO, 0, pts, &data));
    }))
}

fn start_video(settings: &Arc<Mutex<Settings>>, tx: &mpsc::UnboundedSender<Message>) -> Video {
    let (settings, tx) = (settings.clone(), tx.clone());
    let params = settings.lock().unwrap().0;
    Video::start(params, move |event| {
        let _ = tx.send(match event {
            Event::Packet { key, pts, data } => media(WS_VIDEO, key as u8 * 3, pts, &data),
            Event::Session { width, height } => {
                log!("video {width}x{height}");
                text(json!({ "t": "session", "w": width, "h": height }))
            }
            Event::Bitrate(b) => state(*settings.lock().unwrap(), b),
            Event::Failed(why) => {
                log!("video stopped: {why}");
                text(json!({ "t": "failed", "msg": why }))
            }
        });
    })
}

async fn client(app: Arc<App>, socket: WebSocket, mut settings: Settings) {
    let replaced = Arc::new(Notify::new());
    std::mem::replace(&mut *app.current.lock().unwrap(), replaced.clone()).notify_one();
    let _turn = app.streaming.lock().await; // wait for the previous client to release the capture
    log!("client connected");

    let (mut sink, mut stream) = socket.split();
    let (tx, mut rx) = mpsc::unbounded_channel::<Message>();
    let writer = tokio::spawn(async move {
        while let Some(m) = rx.recv().await {
            if sink.send(m).await.is_err() {
                break;
            }
        }
        let _ = sink.close().await;
    });

    let shared = Arc::new(Mutex::new(settings));
    let _ = tx.send(state(settings, settings.0.ceiling));
    let mut video = start_video(&shared, &tx);
    let mut audio = settings.1.then(|| start_audio(&tx)).flatten();
    let mut down: HashMap<u8, Touch> = HashMap::new();

    loop {
        let message = tokio::select! {
            m = stream.next() => m,
            _ = replaced.notified() => {
                let _ = tx.send(text(json!({ "t": "replaced" })));
                break;
            }
            _ = tx.closed() => break,
        };
        match message {
            Some(Ok(Message::Binary(b))) => match *b {
                [WS_ACK, a, b, c, d] => video.send(Msg::Ack(u32::from_be_bytes([a, b, c, d]))),
                [WS_TOUCH, action @ 0..=3, pointer, x1, x2, y1, y2] => {
                    let (x, y) = (u16::from_be_bytes([x1, x2]), u16::from_be_bytes([y1, y2]));
                    let touch = Touch { action, pointer, x, y };
                    if matches!(action, 1 | 3) {
                        down.remove(&pointer);
                    } else {
                        down.insert(pointer, touch);
                    }
                    let _ = app.touches.send(touch);
                }
                _ => {}
            },
            Some(Ok(Message::Text(t))) => {
                let Ok(m) = serde_json::from_str::<Value>(&t) else { continue };
                match m["t"].as_str() {
                    Some("ping") => {
                        let _ = tx.send(text(json!({ "t": "pong", "c": m["c"] })));
                    }
                    Some("keyframe") => video.send(Msg::Key),
                    Some("restart") => {
                        drop(video);
                        video = start_video(&shared, &tx);
                        if settings.1 {
                            audio = None; // release the capture before requesting another
                            audio = audio.or_else(|| start_audio(&tx));
                        }
                    }
                    Some("password") => {
                        let done = change_token(&app, m["new"].as_str().unwrap_or(""));
                        let error = done.err().map(|e| format!("{e:#}"));
                        let _ = tx.send(text(json!({ "t": "password", "error": error })));
                    }
                    Some("log") => {
                        let line: String = m["m"].as_str().unwrap_or("").chars().take(400).collect();
                        log!("[client] {}", line.escape_debug());
                    }
                    Some("set") => {
                        let new = merge(settings, |key| match &m[key] {
                            Value::Bool(b) => Some(*b as u32),
                            v => v.as_u64().map(|v| v as u32),
                        });
                        if new.1 != settings.1 {
                            audio = if new.1 { start_audio(&tx) } else { None };
                        }
                        settings = new;
                        *shared.lock().unwrap() = settings;
                        video.send(Msg::Params(settings.0));
                    }
                    _ => {}
                }
            }
            Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
            _ => {}
        }
    }
    // If it dropped with a finger down, lift it so the character does not keep walking.
    for (_, t) in down {
        let _ = app.touches.send(Touch { action: 1, ..t });
    }
    let _ = tokio::task::spawn_blocking(move || drop((video, audio))).await;
    drop(tx);
    let _ = tokio::time::timeout(std::time::Duration::from_secs(1), writer).await;
    log!("client disconnected");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_settings() {
        let base = (Params { ceiling: 12_000_000, auto: true, fps: 60, size: 1280 }, true);
        let pick = |list: &'static [(&str, u32)]| move |k: &str| list.iter().find(|e| e.0 == k).map(|e| e.1);
        assert_eq!(merge(base, |_| None), base);
        let (p, audio) = merge(base, pick(&[("size", 0), ("bitrate", 80_000_000), ("audio", 0)]));
        assert_eq!((p.size, p.ceiling, p.fps, audio), (0, 80_000_000, 60, false));
        assert_eq!(merge(base, pick(&[("size", 0), ("bitrate", 7)])), base);
    }
}
