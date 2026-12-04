use crate::capture_win::{CaptureError, CaptureStatus, WindowCapturer};
use crate::file_hub::{FileHub, DEFAULT_FILE_HUB_BIND, DEFAULT_LOCAL_READ_PROXY_ADDR};
use crate::protocol::{
    write_frame, DirtyTile, ServerControlRequest, ServerControlResponse, FRAME_FLAG_CLOSED,
    FRAME_FLAG_KEYFRAME, FRAME_FLAG_MAXIMIZED, FRAME_FLAG_MINIMIZED, TILE_SIZE,
};
use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Clone)]
struct StreamSession {
    transfer_id: u32,
    hwnd: u64,
    x: i32,
    y: i32,
    w: u32,
    h: u32,
    stop: Arc<AtomicBool>,
}

type SessionMap = Arc<Mutex<HashMap<u32, StreamSession>>>;

pub fn run_server(control_addr: &str, stream_addr: &str) -> io::Result<()> {
    let sessions: SessionMap = Arc::new(Mutex::new(HashMap::new()));
    let file_hub = FileHub::new();
    file_hub.start_listener(DEFAULT_FILE_HUB_BIND);
    file_hub.start_local_read_proxy(DEFAULT_LOCAL_READ_PROXY_ADDR);
    let stream_listener = TcpListener::bind(stream_addr)?;
    let stream_port = stream_listener.local_addr()?.port();
    eprintln!("[sidecar-server] stream listener bound on {stream_addr} (port {stream_port})");

    let sessions_for_stream = Arc::clone(&sessions);
    thread::spawn(move || {
        for incoming in stream_listener.incoming() {
            match incoming {
                Ok(stream) => {
                    let map = Arc::clone(&sessions_for_stream);
                    thread::spawn(move || {
                        if let Err(e) = handle_stream_client(stream, map) {
                            eprintln!("[sidecar-server] stream client ended: {e}");
                        }
                    });
                }
                Err(e) => eprintln!("[sidecar-server] stream accept error: {e}"),
            }
        }
    });

    let control_listener = TcpListener::bind(control_addr)?;
    eprintln!("[sidecar-server] control listener bound on {control_addr}");

    for incoming in control_listener.incoming() {
        match incoming {
            Ok(stream) => {
                let map = Arc::clone(&sessions);
                let hub = Arc::clone(&file_hub);
                thread::spawn(move || {
                    if let Err(e) = handle_control_client(stream, map, hub, stream_port) {
                        eprintln!("[sidecar-server] control client ended: {e}");
                    }
                });
            }
            Err(e) => eprintln!("[sidecar-server] control accept error: {e}"),
        }
    }

    Ok(())
}

fn handle_control_client(
    stream: TcpStream,
    sessions: SessionMap,
    file_hub: Arc<FileHub>,
    stream_port: u16,
) -> io::Result<()> {
    let _ = stream.set_nodelay(true);
    let mut writer = stream.try_clone()?;
    let reader = BufReader::new(stream);

    for line in reader.lines() {
        let line = line?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let resp = match serde_json::from_str::<ServerControlRequest>(trimmed) {
            Ok(ServerControlRequest::StartStream {
                transfer_id,
                hwnd,
                x,
                y,
                w,
                h,
                dpi,
            }) => {
                eprintln!(
                    "[sidecar-server] start_stream id={transfer_id} hwnd=0x{hwnd:x} rect=({x},{y} {w}x{h}) dpi={dpi}"
                );
                let mut map = sessions.lock().unwrap();
                if let Some(old) = map.remove(&transfer_id) {
                    old.stop.store(true, Ordering::Relaxed);
                }
                map.insert(
                    transfer_id,
                    StreamSession {
                        transfer_id,
                        hwnd,
                        x,
                        y,
                        w,
                        h,
                        stop: Arc::new(AtomicBool::new(false)),
                    },
                );
                ServerControlResponse {
                    ok: true,
                    transfer_id,
                    stream_port: Some(stream_port),
                    error: None,
                }
            }
            Ok(ServerControlRequest::StopStream { transfer_id }) => {
                eprintln!("[sidecar-server] stop_stream id={transfer_id}");
                let mut map = sessions.lock().unwrap();
                if let Some(old) = map.remove(&transfer_id) {
                    old.stop.store(true, Ordering::Relaxed);
                }
                ServerControlResponse {
                    ok: true,
                    transfer_id,
                    stream_port: None,
                    error: None,
                }
            }
            Ok(ServerControlRequest::ClipExportFiles { paths }) => {
                let manifest = file_hub.export_local_paths(&paths, "windows");
                eprintln!(
                    "[sidecar-server] clip_export_files clip_id={} entries={}",
                    manifest.clip_id,
                    manifest.entries.len()
                );
                let mut out = serde_json::json!({
                    "ok": true,
                    "manifest": manifest
                })
                .to_string();
                out.push('\n');
                writer.write_all(out.as_bytes())?;
                writer.flush()?;
                continue;
            }
            Ok(ServerControlRequest::ClipReadAndExportFiles) => {
                let paths = read_clipboard_hdrop_paths();
                let resp_json = if paths.is_empty() {
                    serde_json::json!({ "ok": false, "error": "no CF_HDROP paths on user clipboard" })
                } else {
                    let manifest = file_hub.export_local_paths(&paths, "windows");
                    eprintln!(
                        "[sidecar-server] clip_read_and_export_files clip_id={} paths={} entries={}",
                        manifest.clip_id,
                        paths.len(),
                        manifest.entries.len()
                    );
                    serde_json::json!({
                        "ok": true,
                        "manifest": manifest
                    })
                };
                let mut out = resp_json.to_string();
                out.push('\n');
                writer.write_all(out.as_bytes())?;
                writer.flush()?;
                continue;
            }
            Err(e) => ServerControlResponse {
                ok: false,
                transfer_id: 0,
                stream_port: None,
                error: Some(format!("invalid control json: {e}")),
            },
        };

        let mut out = serde_json::to_string(&resp).unwrap_or_else(|_| "{\"ok\":false}".to_string());
        out.push('\n');
        writer.write_all(out.as_bytes())?;
        writer.flush()?;
    }

    Ok(())
}

fn handle_stream_client(mut stream: TcpStream, sessions: SessionMap) -> io::Result<()> {
    let _ = stream.set_nodelay(true);
    let mut id_buf = [0u8; 4];
    stream.read_exact(&mut id_buf)?;
    let transfer_id = u32::from_le_bytes(id_buf);

    let mut session = None;
    for _ in 0..25 {
        {
            let map = sessions.lock().unwrap();
            if let Some(s) = map.get(&transfer_id) {
                session = Some(s.clone());
                break;
            }
        }
        thread::sleep(Duration::from_millis(10));
    }

    let Some(session) = session else {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("no active stream session for transferId={transfer_id}"),
        ));
    };

    eprintln!(
        "[sidecar-server] streaming id={} hwnd=0x{:x} to {:?}",
        session.transfer_id,
        session.hwnd,
        stream.peer_addr()
    );

    let mut capturer = WindowCapturer::new(session.hwnd, session.x, session.y, session.w, session.h)
        .map_err(|e| io::Error::new(io::ErrorKind::Other, e))?;

    let mut curr_frame: Vec<u8> = Vec::new();
    let mut prev_frame: Vec<u8> = Vec::new();
    let mut prev_w: u16 = 0;
    let mut prev_h: u16 = 0;
    let mut was_minimized = false;
    let mut was_maximized = false;
    let mut tile_buf: Vec<u8> = Vec::with_capacity(TILE_SIZE * TILE_SIZE * 4);
    let frame_interval = Duration::from_millis(16);

    while !session.stop.load(Ordering::Relaxed) {
        let t0 = Instant::now();
        let (w, h, maximized) = match capturer.capture_bgra(&mut curr_frame) {
            Ok(CaptureStatus::Frame {
                width,
                height,
                maximized,
            }) => {
                if was_minimized {
                    was_minimized = false;
                    // Force keyframe after unminimize.
                    prev_frame.clear();
                }
                (width, height, maximized)
            }
            Ok(CaptureStatus::Minimized) => {
                if !was_minimized {
                    was_minimized = true;
                    eprintln!("[sidecar-server] window minimized id={transfer_id}, notifying client");
                    write_frame(&mut stream, 0, 0, FRAME_FLAG_MINIMIZED, &[])?;
                }
                thread::sleep(Duration::from_millis(50));
                continue;
            }
            Ok(CaptureStatus::NoChange) => {
                continue;
            }
            Err(CaptureError::WindowClosed) => {
                eprintln!("[sidecar-server] window closed/hidden id={transfer_id}, notifying client");
                let _ = write_frame(&mut stream, 0, 0, FRAME_FLAG_CLOSED, &[]);
                sessions.lock().unwrap().remove(&transfer_id);
                return Ok(());
            }
            Err(CaptureError::Other(e)) => {
                eprintln!("[sidecar-server] capture error id={transfer_id}: {e}");
                thread::sleep(Duration::from_millis(50));
                continue;
            }
        };

        let is_keyframe = w != prev_w || h != prev_h || prev_frame.len() != curr_frame.len();
        let max_state_changed = maximized != was_maximized;
        let mut dirty_tiles = Vec::new();

        let stride = (w as usize) * 4;
        let mut ty = 0usize;
        while ty < h as usize {
            let th = TILE_SIZE.min((h as usize) - ty);
            let mut tx = 0usize;
            while tx < w as usize {
                let tw = TILE_SIZE.min((w as usize) - tx);
                let mut changed = is_keyframe;

                if !changed {
                    for row in 0..th {
                        let off = (ty + row) * stride + tx * 4;
                        let end = off + tw * 4;
                        if curr_frame[off..end] != prev_frame[off..end] {
                            changed = true;
                            break;
                        }
                    }
                }

                if changed {
                    tile_buf.clear();
                    for row in 0..th {
                        let off = (ty + row) * stride + tx * 4;
                        let end = off + tw * 4;
                        tile_buf.extend_from_slice(&curr_frame[off..end]);
                    }
                    let compressed = lz4_flex::compress(&tile_buf);
                    dirty_tiles.push(DirtyTile {
                        tx: tx as u16,
                        ty: ty as u16,
                        tw: tw as u16,
                        th: th as u16,
                        compressed_bgra: compressed,
                    });
                }

                tx += TILE_SIZE;
            }
            ty += TILE_SIZE;
        }

        if !dirty_tiles.is_empty() || max_state_changed {
            let mut flags = if is_keyframe { FRAME_FLAG_KEYFRAME } else { 0u16 };
            if maximized {
                flags |= FRAME_FLAG_MAXIMIZED;
            }
            write_frame(&mut stream, w, h, flags, &dirty_tiles)?;
            prev_frame.clear();
            prev_frame.extend_from_slice(&curr_frame);
            prev_w = w;
            prev_h = h;
            was_maximized = maximized;
        }

        let elapsed = t0.elapsed();
        if elapsed < frame_interval {
            thread::sleep(frame_interval - elapsed);
        }
    }

    let _ = write_frame(&mut stream, 0, 0, FRAME_FLAG_CLOSED, &[]);
    Ok(())
}

fn read_clipboard_hdrop_paths() -> Vec<String> {
    use windows::Win32::System::DataExchange::{CloseClipboard, GetClipboardData, OpenClipboard};
    use windows::Win32::UI::Shell::{DragQueryFileW, HDROP};

    const CF_HDROP: u32 = 15;
    let mut paths = Vec::new();
    unsafe {
        let mut opened = false;
        for _ in 0..5 {
            if OpenClipboard(None).is_ok() {
                opened = true;
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        if !opened {
            return paths;
        }
        if let Ok(handle) = GetClipboardData(CF_HDROP) {
            if !handle.is_invalid() && !handle.0.is_null() {
                let hdrop = HDROP(handle.0);
                let count = DragQueryFileW(hdrop, 0xFFFF_FFFF, None);
                for i in 0..count {
                    let len = DragQueryFileW(hdrop, i, None);
                    if len == 0 {
                        continue;
                    }
                    let mut buf = vec![0u16; (len as usize) + 1];
                    let copied = DragQueryFileW(hdrop, i, Some(&mut buf));
                    if copied > 0 {
                        let s = String::from_utf16_lossy(&buf[..copied as usize]);
                        if !s.is_empty() {
                            paths.push(s);
                        }
                    }
                }
            }
        }
        let _ = CloseClipboard();
    }
    paths
}
