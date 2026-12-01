use crate::protocol::{read_frame, ClientControlRequest, ClientInputEvent};
use softbuffer::{Context, Surface};
use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::num::NonZeroU32;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalPosition};
use winit::event::{ElementState, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{KeyCode, PhysicalKey};
use winit::window::{Window, WindowAttributes, WindowId};

#[derive(Debug)]
enum UserEvent {
    OpenWindow {
        transfer_id: u32,
        host: String,
        port: u16,
        title: String,
        w: u32,
        h: u32,
        entry_x: i32,
        entry_y: i32,
    },
    CloseWindow {
        transfer_id: u32,
    },
    FrameReady {
        transfer_id: u32,
    },
}

struct SharedFramebuffer {
    width: u32,
    height: u32,
    pixels_xrgb: Vec<u32>,
}

struct ProxyWindowState {
    transfer_id: u32,
    window: Rc<Window>,
    surface: Surface<Rc<Window>, Rc<Window>>,
    framebuffer: Arc<Mutex<SharedFramebuffer>>,
    stop: Arc<AtomicBool>,
    cursor_x: i32,
    cursor_y: i32,
    last_move_sent: Instant,
}

struct ClientApp {
    proxy: EventLoopProxy<UserEvent>,
    ipc_writer: Arc<Mutex<Option<TcpStream>>>,
    windows_by_id: HashMap<WindowId, ProxyWindowState>,
    id_by_transfer: HashMap<u32, WindowId>,
}

impl ClientApp {
    fn emit_input(&self, event: ClientInputEvent) {
        let Ok(mut line) = serde_json::to_string(&event) else {
            return;
        };
        line.push('\n');
        let mut guard = self.ipc_writer.lock().unwrap();
        if let Some(stream) = guard.as_mut() {
            if stream.write_all(line.as_bytes()).is_err() || stream.flush().is_err() {
                *guard = None;
            }
        }
    }

    fn close_transfer(&mut self, transfer_id: u32) {
        if let Some(win_id) = self.id_by_transfer.remove(&transfer_id) {
            if let Some(state) = self.windows_by_id.remove(&win_id) {
                state.stop.store(true, Ordering::Relaxed);
            }
        }
    }

    fn redraw_window(&mut self, win_id: WindowId) {
        let Some(state) = self.windows_by_id.get_mut(&win_id) else {
            return;
        };
        let fb = state.framebuffer.lock().unwrap();
        let w = fb.width;
        let h = fb.height;
        if w == 0 || h == 0 || fb.pixels_xrgb.len() != (w as usize) * (h as usize) {
            return;
        }
        let (Some(nw), Some(nh)) = (NonZeroU32::new(w), NonZeroU32::new(h)) else {
            return;
        };
        if state.surface.resize(nw, nh).is_err() {
            return;
        }
        if let Ok(mut buffer) = state.surface.buffer_mut() {
            let count = buffer.len().min(fb.pixels_xrgb.len());
            buffer[..count].copy_from_slice(&fb.pixels_xrgb[..count]);
            let _ = buffer.present();
        }
    }
}

impl ApplicationHandler<UserEvent> for ClientApp {
    fn resumed(&mut self, _event_loop: &ActiveEventLoop) {}

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: UserEvent) {
        match event {
            UserEvent::OpenWindow {
                transfer_id,
                host,
                port,
                title,
                w,
                h,
                entry_x,
                entry_y,
            } => {
                self.close_transfer(transfer_id);

                let width = w.max(64);
                let height = h.max(64);
                let pos_x = entry_x.max(0);
                let pos_y = (entry_y - (height as i32 / 2)).max(0);

                let attrs = WindowAttributes::default()
                    .with_title(format!("{title} [Deskflow]"))
                    .with_inner_size(LogicalSize::new(width as f64, height as f64))
                    .with_position(PhysicalPosition::new(pos_x, pos_y))
                    .with_decorations(false)
                    .with_resizable(false);

                let window = match event_loop.create_window(attrs) {
                    Ok(win) => Rc::new(win),
                    Err(e) => {
                        eprintln!("[sidecar-client] failed to create proxy window: {e}");
                        return;
                    }
                };

                let context = match Context::new(window.clone()) {
                    Ok(ctx) => ctx,
                    Err(e) => {
                        eprintln!("[sidecar-client] softbuffer context error: {e}");
                        return;
                    }
                };
                let surface = match Surface::new(&context, window.clone()) {
                    Ok(s) => s,
                    Err(e) => {
                        eprintln!("[sidecar-client] softbuffer surface error: {e}");
                        return;
                    }
                };

                let fb = Arc::new(Mutex::new(SharedFramebuffer {
                    width,
                    height,
                    pixels_xrgb: vec![0x001E1E1E; (width as usize) * (height as usize)],
                }));
                let stop = Arc::new(AtomicBool::new(false));
                let win_id = window.id();

                self.id_by_transfer.insert(transfer_id, win_id);
                self.windows_by_id.insert(
                    win_id,
                    ProxyWindowState {
                        transfer_id,
                        window,
                        surface,
                        framebuffer: Arc::clone(&fb),
                        stop: Arc::clone(&stop),
                        cursor_x: 0,
                        cursor_y: 0,
                        last_move_sent: Instant::now(),
                    },
                );

                let proxy = self.proxy.clone();
                let addr = format!("{host}:{port}");
                thread::spawn(move || {
                    stream_receiver_loop(transfer_id, &addr, fb, stop, proxy);
                });

                self.redraw_window(win_id);
                eprintln!(
                    "[sidecar-client] opened borderless proxy window id={transfer_id} {width}x{height} -> {host}:{port}"
                );
            }
            UserEvent::CloseWindow { transfer_id } => {
                self.close_transfer(transfer_id);
            }
            UserEvent::FrameReady { transfer_id } => {
                if let Some(&win_id) = self.id_by_transfer.get(&transfer_id) {
                    if let Some(state) = self.windows_by_id.get(&win_id) {
                        state.window.request_redraw();
                    }
                }
            }
        }
    }

    fn window_event(
        &mut self,
        _event_loop: &ActiveEventLoop,
        window_id: WindowId,
        event: WindowEvent,
    ) {
        match event {
            WindowEvent::RedrawRequested => {
                self.redraw_window(window_id);
            }
            WindowEvent::CloseRequested => {
                if let Some(state) = self.windows_by_id.get(&window_id) {
                    let tid = state.transfer_id;
                    self.emit_input(ClientInputEvent::WindowClosed { transfer_id: tid });
                    self.close_transfer(tid);
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                let mut to_emit = None;
                if let Some(state) = self.windows_by_id.get_mut(&window_id) {
                    state.cursor_x = position.x.round() as i32;
                    state.cursor_y = position.y.round() as i32;
                    // Coalesce high-frequency mouse moves to ~120Hz to keep reverse IPC snappy.
                    if state.last_move_sent.elapsed() >= Duration::from_millis(8) {
                        state.last_move_sent = Instant::now();
                        to_emit = Some(ClientInputEvent::MouseMove {
                            transfer_id: state.transfer_id,
                            x: state.cursor_x,
                            y: state.cursor_y,
                        });
                    }
                }
                if let Some(ev) = to_emit {
                    self.emit_input(ev);
                }
            }
            WindowEvent::MouseInput {
                state: btn_state,
                button,
                ..
            } => {
                let btn_id = match button {
                    MouseButton::Left => 1,
                    MouseButton::Middle => 2,
                    MouseButton::Right => 3,
                    MouseButton::Back => 4,
                    MouseButton::Forward => 5,
                    _ => 0,
                };
                if btn_id != 0 {
                    if let Some(state) = self.windows_by_id.get(&window_id) {
                        self.emit_input(ClientInputEvent::MouseButton {
                            transfer_id: state.transfer_id,
                            button: btn_id,
                            down: btn_state == ElementState::Pressed,
                            x: state.cursor_x,
                            y: state.cursor_y,
                        });
                    }
                }
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let (dx, dy) = match delta {
                    MouseScrollDelta::LineDelta(x, y) => ((x * 120.0) as i32, (y * 120.0) as i32),
                    MouseScrollDelta::PixelDelta(p) => (p.x as i32, p.y as i32),
                };
                if let Some(state) = self.windows_by_id.get(&window_id) {
                    self.emit_input(ClientInputEvent::MouseWheel {
                        transfer_id: state.transfer_id,
                        dx,
                        dy,
                        x: state.cursor_x,
                        y: state.cursor_y,
                    });
                }
            }
            WindowEvent::KeyboardInput { event: key_ev, .. } => {
                if let PhysicalKey::Code(code) = key_ev.physical_key {
                    if let Some(vk) = keycode_to_win_vk(code) {
                        if let Some(state) = self.windows_by_id.get(&window_id) {
                            self.emit_input(ClientInputEvent::Key {
                                transfer_id: state.transfer_id,
                                vk,
                                down: key_ev.state == ElementState::Pressed,
                            });
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

fn stream_receiver_loop(
    transfer_id: u32,
    addr: &str,
    fb: Arc<Mutex<SharedFramebuffer>>,
    stop: Arc<AtomicBool>,
    proxy: EventLoopProxy<UserEvent>,
) {
    let mut stream = match TcpStream::connect(addr) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("[sidecar-client] failed to connect to {addr}: {e}");
            return;
        }
    };
    let _ = stream.set_nodelay(true);
    if let Err(e) = stream.write_all(&transfer_id.to_le_bytes()) {
        eprintln!("[sidecar-client] failed to send transferId handshake: {e}");
        return;
    }

    while !stop.load(Ordering::Relaxed) {
        let frame = match read_frame(&mut stream) {
            Ok(f) => f,
            Err(e) => {
                if !stop.load(Ordering::Relaxed) {
                    eprintln!("[sidecar-client] stream ended id={transfer_id}: {e}");
                }
                break;
            }
        };

        {
            let mut guard = fb.lock().unwrap();
            let fw = frame.width as u32;
            let fh = frame.height as u32;
            if guard.width != fw || guard.height != fh {
                guard.width = fw;
                guard.height = fh;
                guard.pixels_xrgb.resize((fw as usize) * (fh as usize), 0);
            }

            let stride = fw as usize;
            for (tx, ty, tw, th, bgra) in frame.tiles {
                let tx = tx as usize;
                let ty = ty as usize;
                let tw = tw as usize;
                let th = th as usize;
                for row in 0..th {
                    let dst_y = ty + row;
                    if dst_y >= fh as usize {
                        break;
                    }
                    let src_row = row * tw * 4;
                    let dst_row = dst_y * stride + tx;
                    for col in 0..tw {
                        if tx + col >= stride {
                            break;
                        }
                        let s = src_row + col * 4;
                        let b = bgra[s] as u32;
                        let g = bgra[s + 1] as u32;
                        let r = bgra[s + 2] as u32;
                        guard.pixels_xrgb[dst_row + col] = (r << 16) | (g << 8) | b;
                    }
                }
            }
        }

        let _ = proxy.send_event(UserEvent::FrameReady { transfer_id });
    }
}

pub fn run_client(control_addr: &str) -> io::Result<()> {
    let event_loop = EventLoop::<UserEvent>::with_user_event()
        .build()
        .map_err(|e| io::Error::new(io::ErrorKind::Other, format!("winit event loop error: {e}")))?;
    event_loop.set_control_flow(ControlFlow::Wait);

    let proxy = event_loop.create_proxy();
    let ipc_writer: Arc<Mutex<Option<TcpStream>>> = Arc::new(Mutex::new(None));
    let ipc_writer_bg = Arc::clone(&ipc_writer);
    let addr_owned = control_addr.to_string();

    thread::spawn(move || {
        let listener = match TcpListener::bind(&addr_owned) {
            Ok(l) => l,
            Err(e) => {
                eprintln!("[sidecar-client] failed to bind {addr_owned}: {e}");
                return;
            }
        };
        eprintln!("[sidecar-client] control listener bound on {addr_owned}");

        for incoming in listener.incoming() {
            let Ok(stream) = incoming else {
                continue;
            };
            let _ = stream.set_nodelay(true);
            if let Ok(cloned) = stream.try_clone() {
                *ipc_writer_bg.lock().unwrap() = Some(cloned);
            }

            let reader = BufReader::new(stream);
            for line in reader.lines() {
                let Ok(line) = line else {
                    break;
                };
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                match serde_json::from_str::<ClientControlRequest>(trimmed) {
                    Ok(ClientControlRequest::OpenWindow {
                        transfer_id,
                        host,
                        port,
                        title,
                        w,
                        h,
                        entry_x,
                        entry_y,
                    }) => {
                        let _ = proxy.send_event(UserEvent::OpenWindow {
                            transfer_id,
                            host,
                            port,
                            title,
                            w,
                            h,
                            entry_x,
                            entry_y,
                        });
                    }
                    Ok(ClientControlRequest::CloseWindow { transfer_id }) => {
                        let _ = proxy.send_event(UserEvent::CloseWindow { transfer_id });
                    }
                    Err(e) => {
                        eprintln!("[sidecar-client] invalid control json: {e}");
                    }
                }
            }
        }
    });

    let mut app = ClientApp {
        proxy: event_loop.create_proxy(),
        ipc_writer,
        windows_by_id: HashMap::new(),
        id_by_transfer: HashMap::new(),
    };

    event_loop
        .run_app(&mut app)
        .map_err(|e| io::Error::new(io::ErrorKind::Other, format!("winit run_app error: {e}")))
}

fn keycode_to_win_vk(code: KeyCode) -> Option<u16> {
    Some(match code {
        KeyCode::KeyA => 0x41,
        KeyCode::KeyB => 0x42,
        KeyCode::KeyC => 0x43,
        KeyCode::KeyD => 0x44,
        KeyCode::KeyE => 0x45,
        KeyCode::KeyF => 0x46,
        KeyCode::KeyG => 0x47,
        KeyCode::KeyH => 0x48,
        KeyCode::KeyI => 0x49,
        KeyCode::KeyJ => 0x4A,
        KeyCode::KeyK => 0x4B,
        KeyCode::KeyL => 0x4C,
        KeyCode::KeyM => 0x4D,
        KeyCode::KeyN => 0x4E,
        KeyCode::KeyO => 0x4F,
        KeyCode::KeyP => 0x50,
        KeyCode::KeyQ => 0x51,
        KeyCode::KeyR => 0x52,
        KeyCode::KeyS => 0x53,
        KeyCode::KeyT => 0x54,
        KeyCode::KeyU => 0x55,
        KeyCode::KeyV => 0x56,
        KeyCode::KeyW => 0x57,
        KeyCode::KeyX => 0x58,
        KeyCode::KeyY => 0x59,
        KeyCode::KeyZ => 0x5A,
        KeyCode::Digit0 => 0x30,
        KeyCode::Digit1 => 0x31,
        KeyCode::Digit2 => 0x32,
        KeyCode::Digit3 => 0x33,
        KeyCode::Digit4 => 0x34,
        KeyCode::Digit5 => 0x35,
        KeyCode::Digit6 => 0x36,
        KeyCode::Digit7 => 0x37,
        KeyCode::Digit8 => 0x38,
        KeyCode::Digit9 => 0x39,
        KeyCode::Enter => 0x0D,
        KeyCode::Escape => 0x1B,
        KeyCode::Backspace => 0x08,
        KeyCode::Tab => 0x09,
        KeyCode::Space => 0x20,
        KeyCode::Minus => 0xBD,
        KeyCode::Equal => 0xBB,
        KeyCode::BracketLeft => 0xDB,
        KeyCode::BracketRight => 0xDD,
        KeyCode::Backslash => 0xDC,
        KeyCode::Semicolon => 0xBA,
        KeyCode::Quote => 0xDE,
        KeyCode::Backquote => 0xC0,
        KeyCode::Comma => 0xBC,
        KeyCode::Period => 0xBE,
        KeyCode::Slash => 0xBF,
        KeyCode::CapsLock => 0x14,
        KeyCode::F1 => 0x70,
        KeyCode::F2 => 0x71,
        KeyCode::F3 => 0x72,
        KeyCode::F4 => 0x73,
        KeyCode::F5 => 0x74,
        KeyCode::F6 => 0x75,
        KeyCode::F7 => 0x76,
        KeyCode::F8 => 0x77,
        KeyCode::F9 => 0x78,
        KeyCode::F10 => 0x79,
        KeyCode::F11 => 0x7A,
        KeyCode::F12 => 0x7B,
        KeyCode::Insert => 0x2D,
        KeyCode::Home => 0x24,
        KeyCode::PageUp => 0x21,
        KeyCode::Delete => 0x2E,
        KeyCode::End => 0x23,
        KeyCode::PageDown => 0x22,
        KeyCode::ArrowRight => 0x27,
        KeyCode::ArrowLeft => 0x25,
        KeyCode::ArrowDown => 0x28,
        KeyCode::ArrowUp => 0x26,
        KeyCode::ShiftLeft => 0xA0,
        KeyCode::ShiftRight => 0xA1,
        KeyCode::ControlLeft => 0xA2,
        KeyCode::ControlRight => 0xA3,
        KeyCode::AltLeft => 0xA4,
        KeyCode::AltRight => 0xA5,
        KeyCode::SuperLeft => 0x5B,
        KeyCode::SuperRight => 0x5C,
        _ => return None,
    })
}
