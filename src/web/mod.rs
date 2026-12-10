//! Web mode: show the (virtual) monitor in a browser instead of the OpenDisplay
//! app. Meant for old iPads whose iOS no longer runs the app: Safari 12 is
//! enough. The PC serves a small page, the picture as JPEG frames (long-polled,
//! so a slow link just lowers the frame rate) and takes touch input back.
//! No H.264 and no WebSocket: both are unreliable on old Safari.

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use opendisplay_proto::control::{Scroll, Touch, TouchPhase};
use tracing::{debug, info, warn};
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::UI::WindowsAndMessaging::{CURSOR_SHOWING, CURSORINFO, GetCursorInfo};

use crate::capture::{Capturer, Grab};
use crate::desktop::OutputMode;
use crate::input::Injector;

const CLIENT_HTML: &str = include_str!("client.html");

pub struct WebConfig {
    pub display: String,
    /// Size of the virtual monitor (and of the JPEG), in pixels.
    pub width: u32,
    pub height: u32,
    /// Approximate width of the streamed picture; the GPU halves the monitor
    /// image until it is about this wide.
    pub picture_width: u32,
    /// Windows scaling of the virtual monitor (2.0 = 200%).
    pub scale: f64,
    pub port: u16,
    pub fps: u32,
    pub quality: u8,
    /// Access code; random when `None`.
    pub pin: Option<String>,
}

struct Frame {
    seq: u64,
    jpeg: Arc<Vec<u8>>,
}

struct Shared {
    frame: Mutex<Frame>,
    changed: Condvar,
    /// Milliseconds since `start` when a client last asked for a frame.
    last_poll: AtomicU64,
    start: Instant,
    key: String,
    input: Mutex<Sender<InputEvent>>,
}

enum InputEvent {
    Touch(Touch),
    Scroll(Scroll),
}

fn random_key() -> String {
    const ALPHABET: &[u8] = b"abcdefghjkmnpqrstuvwxyz23456789";
    let mut out = String::new();
    for i in 0..6u64 {
        let mut h = RandomState::new().build_hasher();
        h.write_u64(i);
        out.push(ALPHABET[(h.finish() % ALPHABET.len() as u64) as usize] as char);
    }
    out
}

/// This PC's address on the LAN (no packet is sent).
fn lan_ip() -> Option<IpAddr> {
    let s = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    s.connect((Ipv4Addr::new(192, 0, 2, 1), 9)).ok()?;
    Some(s.local_addr().ok()?.ip())
}

pub fn run(cfg: &WebConfig, stop: Arc<AtomicBool>) -> Result<()> {
    let mut backend = crate::app::backend(&cfg.display, None);
    let monitor = backend
        .ensure(&OutputMode { width: cfg.width, height: cfg.height, hz: 60, scale: cfg.scale })
        .context("preparing the monitor to stream")?;
    info!("web mode: streaming {} ({}) via {}", monitor.device_name, monitor.friendly, backend.name());

    let key = cfg.pin.clone().unwrap_or_else(random_key);
    let (itx, irx) = mpsc::channel::<InputEvent>();
    let shared = Arc::new(Shared {
        frame: Mutex::new(Frame { seq: 0, jpeg: Arc::new(Vec::new()) }),
        changed: Condvar::new(),
        last_poll: AtomicU64::new(0),
        start: Instant::now(),
        key: key.clone(),
        input: Mutex::new(itx),
    });

    let result = (|| -> Result<()> {
        let listener = TcpListener::bind(SocketAddr::from(([0, 0, 0, 0], cfg.port)))
            .with_context(|| format!("listening on port {}", cfg.port))?;
        listener.set_nonblocking(true)?;
        let host = lan_ip().map(|i| i.to_string()).unwrap_or_else(|| "<PC-Adresse>".into());
        println!("OpenDisplay Web: auf dem iPad in Safari oeffnen:");
        println!("    http://{host}:{}/?k={key}", cfg.port);
        println!("(Tipp: Teilen > Zum Home-Bildschirm, dann ohne Safari-Leiste. Beenden mit Strg+C.)");

        // Input thread: owns the injector (it is not Send).
        let rect = monitor.rect;
        let istop = stop.clone();
        let input_thread = std::thread::Builder::new().name("web-input".into()).spawn(move || {
            let mut inj = Injector::new(rect);
            while !istop.load(Ordering::Relaxed) {
                match irx.recv_timeout(Duration::from_millis(200)) {
                    Ok(InputEvent::Touch(t)) => inj.touch(&t),
                    Ok(InputEvent::Scroll(s)) => inj.scroll(&s),
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
            inj.release();
        })?;

        // Capture + encode thread.
        let cshared = shared.clone();
        let cstop = stop.clone();
        let device = monitor.device_name.clone();
        let (w, fps, quality) = (cfg.picture_width, cfg.fps.max(1), cfg.quality);
        let capture_thread = std::thread::Builder::new()
            .name("web-capture".into())
            .spawn(move || capture_loop(&device, rect, w, fps, quality, &cshared, &cstop))?;

        while !stop.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((stream, peer)) => {
                    debug!("web client {peer}");
                    let s = shared.clone();
                    let st = stop.clone();
                    let _ = std::thread::Builder::new()
                        .name("web-conn".into())
                        .spawn(move || {
                            if let Err(e) = serve(stream, &s, &st) {
                                debug!("web connection {peer}: {e:#}");
                            }
                        });
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(e) => {
                    warn!("accept: {e}");
                    std::thread::sleep(Duration::from_millis(200));
                }
            }
        }
        shared.changed.notify_all();
        let _ = capture_thread.join();
        let _ = input_thread.join();
        Ok(())
    })();
    backend.release();
    result
}

#[allow(clippy::too_many_arguments)]
fn capture_loop(device: &str, rect: RECT, out_w: u32, fps: u32, quality: u8, shared: &Shared, stop: &AtomicBool) {
    let interval = Duration::from_secs_f64(1.0 / fps as f64);
    let mut cap: Option<Capturer> = None;
    let mut reader: Option<Reader> = None;
    let mut bgra: Vec<u8> = Vec::new();
    let mut scratch: Vec<u8> = Vec::new();
    let mut dirty = false;
    let mut next_due = Instant::now();
    let mut last_cursor: Option<(i32, i32)> = None;
    while !stop.load(Ordering::Relaxed) {
        let Some(c) = cap.as_mut() else {
            match Capturer::new(device) {
                Ok(c) => {
                    info!("web capture on {} ({}x{})", c.gpu.adapter, c.width, c.height);
                    reader = None;
                    dirty = true;
                    cap = Some(c);
                }
                Err(e) => {
                    debug!("capture not ready: {e:#}");
                    std::thread::sleep(Duration::from_millis(500));
                }
            }
            continue;
        };
        match c.grab(20) {
            Ok(Grab::New) => dirty = true,
            Ok(Grab::Idle) => {}
            Err(e) => {
                debug!("capture lost: {e:#}");
                cap = None;
                continue;
            }
        }
        // Nobody watching: do not spend CPU on JPEGs.
        let idle_ms = shared.start.elapsed().as_millis() as u64 - shared.last_poll.load(Ordering::Relaxed);
        if idle_ms > 5000 {
            std::thread::sleep(Duration::from_millis(50));
            dirty = true;
            continue;
        }
        // The pointer is not part of the duplicated image: draw it ourselves.
        let cursor = cursor_in(rect);
        if cursor != last_cursor {
            dirty = true;
        }
        if !dirty || !c.have_frame || Instant::now() < next_due {
            continue;
        }
        dirty = false;
        last_cursor = cursor;
        let started = Instant::now();
        if reader.is_none() {
            match Reader::new(c, out_w) {
                Ok(r) => {
                    info!("web picture {}x{} (capture {}x{})", r.width, r.height, c.width, c.height);
                    reader = Some(r);
                }
                Err(e) => {
                    warn!("readback setup: {e:#}");
                    cap = None;
                    continue;
                }
            }
        }
        let rd = reader.as_ref().expect("reader");
        if let Err(e) = rd.read(c, &mut bgra) {
            debug!("read back: {e:#}");
            cap = None;
            continue;
        }
        let (data, dw, dh): (&[u8], u32, u32) = (&bgra, rd.width, rd.height);
        if let Some((cx, cy)) = cursor {
            let (rw, rh) = ((rect.right - rect.left).max(1) as i64, (rect.bottom - rect.top).max(1) as i64);
            let x = (cx as i64 * dw as i64 / rw) as i32;
            let y = (cy as i64 * dh as i64 / rh) as i32;
            scratch.clear();
            scratch.extend_from_slice(data);
            draw_cursor(&mut scratch, dw as i32, dh as i32, x, y);
        }
        let data: &[u8] = if cursor.is_some() { &scratch } else { data };
        let mut jpeg = Vec::with_capacity(200_000);
        let mut enc = jpeg_encoder::Encoder::new(&mut jpeg, quality);
        enc.set_sampling_factor(jpeg_encoder::SamplingFactor::F_2_2);
        if let Err(e) = enc.encode(data, dw as u16, dh as u16, jpeg_encoder::ColorType::Bgra) {
            warn!("jpeg: {e}");
            continue;
        }
        {
            let mut f = shared.frame.lock().unwrap();
            f.seq += 1;
            f.jpeg = Arc::new(jpeg);
        }
        shared.changed.notify_all();
        let took = started.elapsed();
        debug!("frame encoded in {} ms", took.as_millis());
        next_due = Instant::now() + interval.saturating_sub(took);
    }
}

/// The pointer position inside `rect` (monitor pixels), if it is visible there.
fn cursor_in(rect: RECT) -> Option<(i32, i32)> {
    let mut ci = CURSORINFO { cbSize: size_of::<CURSORINFO>() as u32, ..Default::default() };
    unsafe { GetCursorInfo(&mut ci).ok()? };
    if ci.flags.0 & CURSOR_SHOWING.0 == 0 {
        return None;
    }
    let (x, y) = (ci.ptScreenPos.x, ci.ptScreenPos.y);
    (x >= rect.left && x < rect.right && y >= rect.top && y < rect.bottom).then_some((x - rect.left, y - rect.top))
}

const ARROW: [&str; 16] = [
    "X..........",
    "XX.........",
    "XoX........",
    "XooX.......",
    "XoooX......",
    "XooooX.....",
    "XoooooX....",
    "XooooooX...",
    "XoooooooX..",
    "XooooooooX.",
    "XoooooXXXXX",
    "XooXooX....",
    "XoX.XooX...",
    "XX..XooX...",
    "X....XooX..",
    ".....XXXX..",
];

/// A white arrow with a black outline at (x, y) in a BGRA image, 2x size.
fn draw_cursor(img: &mut [u8], w: i32, h: i32, x: i32, y: i32) {
    const S: i32 = 2;
    for (ry, row) in ARROW.iter().enumerate() {
        for (rx, c) in row.bytes().enumerate() {
            let v = match c {
                b'X' => 0u8,
                b'o' => 255u8,
                _ => continue,
            };
            for dy in 0..S {
                for dx in 0..S {
                    let (px, py) = (x + rx as i32 * S + dx, y + ry as i32 * S + dy);
                    if px >= 0 && py >= 0 && px < w && py < h {
                        let o = ((py * w + px) * 4) as usize;
                        img[o] = v;
                        img[o + 1] = v;
                        img[o + 2] = v;
                    }
                }
            }
        }
    }
}

/// Reads the captured image back to the CPU, halved on the GPU (mip chain)
/// while it is much larger than `target_w`: a 2752x2064 virtual monitor would
/// otherwise cost ~22 MB of readback and JPEG work per frame.
struct Reader {
    level: u32,
    width: u32,
    height: u32,
    mip: Option<(ID3D11Texture2D, ID3D11ShaderResourceView)>,
    staging: ID3D11Texture2D,
}

impl Reader {
    fn new(cap: &Capturer, target_w: u32) -> Result<Self> {
        let mut level = 0u32;
        while level < 3
            && (cap.width >> (level + 1)) as f64 >= target_w as f64 * 0.9
            && (cap.height >> (level + 1)) >= 64
        {
            level += 1;
        }
        let (width, height) = ((cap.width >> level).max(1), (cap.height >> level).max(1));
        unsafe {
            let mut src = D3D11_TEXTURE2D_DESC::default();
            cap.frame.GetDesc(&mut src);
            let mip = if level > 0 {
                let desc = D3D11_TEXTURE2D_DESC {
                    MipLevels: 0,
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                    CPUAccessFlags: 0,
                    MiscFlags: D3D11_RESOURCE_MISC_GENERATE_MIPS.0 as u32,
                    ..src
                };
                let mut t = None;
                cap.gpu.device.CreateTexture2D(&desc, None, Some(&mut t))?;
                let t = t.context("no mip texture")?;
                let mut srv = None;
                cap.gpu.device.CreateShaderResourceView(&t, None, Some(&mut srv))?;
                Some((t, srv.context("no shader view")?))
            } else {
                None
            };
            let desc = D3D11_TEXTURE2D_DESC {
                Width: width,
                Height: height,
                MipLevels: 1,
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
                ..src
            };
            let mut st = None;
            cap.gpu.device.CreateTexture2D(&desc, None, Some(&mut st))?;
            Ok(Self { level, width, height, mip, staging: st.context("no staging texture")? })
        }
    }

    /// Copy the latest image into `out` (tightly packed BGRA, `width`x`height`).
    fn read(&self, cap: &Capturer, out: &mut Vec<u8>) -> Result<()> {
        let (w, h) = (self.width as usize, self.height as usize);
        unsafe {
            match &self.mip {
                Some((tex, srv)) => {
                    cap.gpu.context.CopySubresourceRegion(tex, 0, 0, 0, 0, &cap.frame, 0, None);
                    cap.gpu.context.GenerateMips(srv);
                    cap.gpu.context.CopySubresourceRegion(&self.staging, 0, 0, 0, 0, tex, self.level, None);
                }
                None => cap.gpu.context.CopyResource(&self.staging, &cap.frame),
            }
            let mut map = D3D11_MAPPED_SUBRESOURCE::default();
            cap.gpu.context.Map(&self.staging, 0, D3D11_MAP_READ, 0, Some(&mut map))?;
            out.resize(w * h * 4, 0);
            for y in 0..h {
                let row = std::slice::from_raw_parts((map.pData as *const u8).add(y * map.RowPitch as usize), w * 4);
                out[y * w * 4..(y + 1) * w * 4].copy_from_slice(row);
            }
            cap.gpu.context.Unmap(&self.staging, 0);
        }
        Ok(())
    }
}

// ---- a minimal HTTP/1.1 server ----------------------------------------------

struct Request {
    method: String,
    path: String,
    query: String,
    body: Vec<u8>,
}

fn read_request(r: &mut BufReader<TcpStream>) -> Result<Option<Request>> {
    let mut line = String::new();
    if r.read_line(&mut line)? == 0 {
        return Ok(None);
    }
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let target = parts.next().unwrap_or("/").to_string();
    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p.to_string(), q.to_string()),
        None => (target, String::new()),
    };
    let mut len = 0usize;
    loop {
        let mut h = String::new();
        if r.read_line(&mut h)? == 0 {
            return Ok(None);
        }
        let h = h.trim_end();
        if h.is_empty() {
            break;
        }
        if let Some((k, v)) = h.split_once(':') {
            if k.eq_ignore_ascii_case("content-length") {
                len = v.trim().parse().unwrap_or(0);
            }
        }
    }
    let mut body = vec![0u8; len.min(64 * 1024)];
    r.read_exact(&mut body)?;
    Ok(Some(Request { method, path, query, body }))
}

fn query_get<'a>(q: &'a str, name: &str) -> Option<&'a str> {
    q.split('&').find_map(|kv| kv.split_once('=').filter(|(k, _)| *k == name).map(|(_, v)| v))
}

fn respond(w: &mut TcpStream, status: &str, ctype: &str, extra: &str, body: &[u8]) -> std::io::Result<()> {
    write!(
        w,
        "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nCache-Control: no-store\r\n{extra}Connection: keep-alive\r\n\r\n",
        body.len()
    )?;
    w.write_all(body)?;
    w.flush()
}

fn key_ok(given: Option<&str>, key: &str) -> bool {
    let g = given.unwrap_or("").as_bytes();
    let k = key.as_bytes();
    g.len() == k.len() && g.iter().zip(k).fold(0u8, |a, (x, y)| a | (x ^ y)) == 0
}

fn serve(stream: TcpStream, shared: &Shared, stop: &AtomicBool) -> Result<()> {
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(Duration::from_secs(120)))?;
    let mut writer = stream.try_clone()?;
    let mut reader = BufReader::new(stream);
    while !stop.load(Ordering::Relaxed) {
        let Some(req) = read_request(&mut reader)? else { return Ok(()) };
        let authorized = key_ok(query_get(&req.query, "k"), &shared.key);
        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/") if authorized => {
                let page = CLIENT_HTML.replace("__KEY__", &shared.key);
                respond(&mut writer, "200 OK", "text/html; charset=utf-8", "", page.as_bytes())?;
            }
            ("GET", "/" | "/f" | "/s") | ("POST", "/i") if !authorized => {
                respond(&mut writer, "403 Forbidden", "text/plain", "", b"wrong access code")?;
            }
            ("GET", "/s") => {
                // Endless multipart stream: Safari decodes it natively, and a
                // slow client just makes the writes (and so the frames) wait.
                write!(
                    writer,
                    "HTTP/1.1 200 OK\r\nContent-Type: multipart/x-mixed-replace; boundary=odframe\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n"
                )?;
                let mut last = 0u64;
                while !stop.load(Ordering::Relaxed) {
                    let jpeg = {
                        let mut f = shared.frame.lock().unwrap();
                        let deadline = Instant::now() + Duration::from_secs(1);
                        shared.last_poll.store(shared.start.elapsed().as_millis() as u64, Ordering::Relaxed);
                        while f.seq <= last && !stop.load(Ordering::Relaxed) {
                            let Some(left) = deadline.checked_duration_since(Instant::now()) else { break };
                            f = shared.changed.wait_timeout(f, left).unwrap().0;
                        }
                        if f.seq <= last || f.jpeg.is_empty() {
                            None
                        } else {
                            last = f.seq;
                            Some(f.jpeg.clone())
                        }
                    };
                    let Some(jpeg) = jpeg else {
                        shared.last_poll.store(shared.start.elapsed().as_millis() as u64, Ordering::Relaxed);
                        continue;
                    };
                    write!(writer, "--odframe\r\nContent-Type: image/jpeg\r\nContent-Length: {}\r\n\r\n", jpeg.len())?;
                    writer.write_all(&jpeg)?;
                    writer.write_all(b"\r\n")?;
                    writer.flush()?;
                }
                return Ok(());
            }
            ("GET", "/f") => {
                let since: u64 = query_get(&req.query, "s").and_then(|s| s.parse().ok()).unwrap_or(0);
                let deadline = Instant::now() + Duration::from_secs(5);
                let mut f = shared.frame.lock().unwrap();
                shared.last_poll.store(shared.start.elapsed().as_millis() as u64, Ordering::Relaxed);
                while f.seq <= since && !stop.load(Ordering::Relaxed) {
                    let Some(left) = deadline.checked_duration_since(Instant::now()) else { break };
                    f = shared.changed.wait_timeout(f, left).unwrap().0;
                    shared.last_poll.store(shared.start.elapsed().as_millis() as u64, Ordering::Relaxed);
                }
                if f.seq > since && !f.jpeg.is_empty() {
                    let (seq, jpeg) = (f.seq, f.jpeg.clone());
                    drop(f);
                    let extra = format!("X-Seq: {seq}\r\nAccess-Control-Expose-Headers: X-Seq\r\n");
                    respond(&mut writer, "200 OK", "image/jpeg", &extra, &jpeg)?;
                } else {
                    drop(f);
                    respond(&mut writer, "204 No Content", "text/plain", "", b"")?;
                }
            }
            ("POST", "/i") => {
                let text = String::from_utf8_lossy(&req.body);
                let tx = shared.input.lock().unwrap().clone();
                for line in text.lines() {
                    if let Some(ev) = parse_input(line) {
                        let _ = tx.send(ev);
                    }
                }
                respond(&mut writer, "204 No Content", "text/plain", "", b"")?;
            }
            _ => respond(&mut writer, "404 Not Found", "text/plain", "", b"not found")?,
        }
    }
    Ok(())
}

/// `b|m|e|c x y` (touch began/moved/ended/cancelled, normalised) or `s dx dy`.
fn parse_input(line: &str) -> Option<InputEvent> {
    let mut it = line.split_whitespace();
    let kind = it.next()?;
    let a: f64 = it.next()?.parse().ok()?;
    let b: f64 = it.next()?.parse().ok()?;
    if !a.is_finite() || !b.is_finite() {
        return None;
    }
    let phase = match kind {
        "b" => TouchPhase::Began,
        "m" => TouchPhase::Moved,
        "e" => TouchPhase::Ended,
        "c" => TouchPhase::Cancelled,
        "s" => return Some(InputEvent::Scroll(Scroll { dx: a.clamp(-2000.0, 2000.0), dy: b.clamp(-2000.0, 2000.0) })),
        _ => return None,
    };
    Some(InputEvent::Touch(Touch { phase, x: a, y: b, t: None }))
}
