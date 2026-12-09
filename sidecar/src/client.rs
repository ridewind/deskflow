use crate::clip_fuse::FuseClipManager;
use crate::file_hub::FileHub;
use crate::protocol::{
    read_frame, ClientControlRequest, ClientInputEvent, FRAME_FLAG_CLOSED, FRAME_FLAG_MAXIMIZED,
    FRAME_FLAG_MINIMIZED,
};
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
use winit::dpi::{PhysicalPosition, PhysicalSize};
use winit::event::{ElementState, Ime, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{KeyCode, ModifiersState, PhysicalKey};
use winit::platform::wayland::WindowAttributesExtWayland;
use winit::platform::x11::WindowAttributesExtX11;
use winit::window::{CursorIcon, Icon, ResizeDirection, Window, WindowAttributes, WindowId};

// Top titlebar region intercepted locally for Ubuntu-side window dragging.
const TITLEBAR_DRAG_HEIGHT: i32 = 34;
// Keep top-right window control buttons (minimize/maximize/close) passed through to Windows.
const TITLEBAR_RIGHT_CONTROLS_WIDTH: i32 = 150;
// Border width (in physical pixels) for local borderless edge/corner resizing.
const RESIZE_BORDER: i32 = 8;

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
    RestoreAll,
    MinimizeWindow {
        transfer_id: u32,
    },
    MaximizeStateChanged {
        transfer_id: u32,
        maximized: bool,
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
    win_cursor_x: i32,
    win_cursor_y: i32,
    fb_cursor_x: i32,
    fb_cursor_y: i32,
    last_move_sent: Instant,
    last_resize_sent: Instant,
    last_requested_size: (u32, u32),
    normal_size: (u32, u32),
    last_drag_start: Option<Instant>,
    last_titlebar_click: Option<Instant>,
    modifiers: ModifiersState,
    has_moved_away_from_left: bool,
    suppress_next_left_up: bool,
    remote_minimized: bool,
    remote_maximized: bool,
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
                eprintln!("[sidecar-client] closed proxy window id={transfer_id}");
            }
        }
    }

    fn request_restore(&mut self, transfer_id: u32) {
        eprintln!("[sidecar-client] restoring window id={transfer_id} back to Windows");
        self.emit_input(ClientInputEvent::RestoreWindow { transfer_id });
        self.close_transfer(transfer_id);
    }

    /// Always size the softbuffer surface to the ACTUAL window inner_size(), never forcing the Wayland
    /// compositor back to a stale framebuffer size. This completely eliminates resize oscillation/flicker.
    fn redraw_window(&mut self, win_id: WindowId) {
        let Some(state) = self.windows_by_id.get_mut(&win_id) else {
            return;
        };
        let win_size = state.window.inner_size();
        let surf_w = win_size.width;
        let surf_h = win_size.height;
        if surf_w == 0 || surf_h == 0 {
            return;
        }

        let fb = state.framebuffer.lock().unwrap();
        let fb_w = fb.width;
        let fb_h = fb.height;
        if fb_w == 0 || fb_h == 0 || fb.pixels_xrgb.len() != (fb_w as usize) * (fb_h as usize) {
            return;
        }

        let (Some(nw), Some(nh)) = (NonZeroU32::new(surf_w), NonZeroU32::new(surf_h)) else {
            return;
        };
        if state.surface.resize(nw, nh).is_err() {
            return;
        }
        if let Ok(mut buffer) = state.surface.buffer_mut() {
            if surf_w == fb_w && surf_h == fb_h {
                // Fast 1:1 physical pixel path (crisp, zero scaling)
                let count = buffer.len().min(fb.pixels_xrgb.len());
                buffer[..count].copy_from_slice(&fb.pixels_xrgb[..count]);
            } else {
                // Transient state while user is dragging border/corner: blit top-left 1:1 without resizing window
                buffer.fill(0x001E1E1E);
                let copy_w = (surf_w.min(fb_w)) as usize;
                let copy_h = (surf_h.min(fb_h)) as usize;
                let dst_stride = surf_w as usize;
                let src_stride = fb_w as usize;
                for row in 0..copy_h {
                    let dst_off = row * dst_stride;
                    let src_off = row * src_stride;
                    buffer[dst_off..dst_off + copy_w]
                        .copy_from_slice(&fb.pixels_xrgb[src_off..src_off + copy_w]);
                }
            }
            let _ = buffer.present();
        }
    }
}

fn hit_test_resize_direction(x: i32, y: i32, w: i32, h: i32) -> Option<ResizeDirection> {
    if w <= RESIZE_BORDER * 2 || h <= RESIZE_BORDER * 2 {
        return None;
    }
    let left = x < RESIZE_BORDER;
    let right = x >= w - RESIZE_BORDER;
    // Keep top-right window close button clickable unless cursor is on the very top 3px edge.
    let top = y < (if x >= w - TITLEBAR_RIGHT_CONTROLS_WIDTH { 3 } else { RESIZE_BORDER });
    let bottom = y >= h - RESIZE_BORDER;

    match (left, right, top, bottom) {
        (true, _, true, _) => Some(ResizeDirection::NorthWest),
        (_, true, true, _) => Some(ResizeDirection::NorthEast),
        (true, _, _, true) => Some(ResizeDirection::SouthWest),
        (_, true, _, true) => Some(ResizeDirection::SouthEast),
        (true, _, _, _) => Some(ResizeDirection::West),
        (_, true, _, _) => Some(ResizeDirection::East),
        (_, _, true, _) => Some(ResizeDirection::North),
        (_, _, _, true) => Some(ResizeDirection::South),
        _ => None,
    }
}

fn cursor_for_resize_dir(dir: Option<ResizeDirection>) -> CursorIcon {
    match dir {
        Some(ResizeDirection::NorthWest) => CursorIcon::NwResize,
        Some(ResizeDirection::NorthEast) => CursorIcon::NeResize,
        Some(ResizeDirection::SouthWest) => CursorIcon::SwResize,
        Some(ResizeDirection::SouthEast) => CursorIcon::SeResize,
        Some(ResizeDirection::West) => CursorIcon::WResize,
        Some(ResizeDirection::East) => CursorIcon::EResize,
        Some(ResizeDirection::North) => CursorIcon::NResize,
        Some(ResizeDirection::South) => CursorIcon::SResize,
        None => CursorIcon::Default,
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
                let pos_x = entry_x.max(24);
                let pos_y = (entry_y - (height as i32 / 2)).max(24);

                let mut attrs = WindowAttributes::default()
                    .with_title(format!("{title} [Deskflow]"))
                    .with_inner_size(PhysicalSize::new(width, height))
                    .with_position(PhysicalPosition::new(pos_x, pos_y))
                    .with_decorations(false)
                    .with_resizable(true);
                attrs = WindowAttributesExtWayland::with_name(
                    attrs,
                    "org.deskflow.remote-window",
                    "org.deskflow.remote-window",
                );
                attrs = WindowAttributesExtX11::with_name(
                    attrs,
                    "org.deskflow.remote-window",
                    "org.deskflow.remote-window",
                );
                if let Some(icon) = build_remote_window_icon() {
                    attrs = attrs.with_window_icon(Some(icon));
                }

                let window = match event_loop.create_window(attrs) {
                    Ok(win) => Rc::new(win),
                    Err(e) => {
                        eprintln!("[sidecar-client] failed to create proxy window: {e}");
                        return;
                    }
                };

                window.set_ime_allowed(true);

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
                        win_cursor_x: 0,
                        win_cursor_y: 0,
                        fb_cursor_x: 0,
                        fb_cursor_y: 0,
                        last_move_sent: Instant::now(),
                        last_resize_sent: Instant::now(),
                        last_requested_size: (width, height),
                        normal_size: (width, height),
                        last_drag_start: None,
                        last_titlebar_click: None,
                        modifiers: ModifiersState::empty(),
                        has_moved_away_from_left: false,
                        suppress_next_left_up: false,
                        remote_minimized: false,
                        remote_maximized: false,
                    },
                );

                let proxy = self.proxy.clone();
                let addr = format!("{host}:{port}");
                thread::spawn(move || {
                    stream_receiver_loop(transfer_id, &addr, fb, stop, proxy);
                });

                self.redraw_window(win_id);
                let sf = self.windows_by_id.get(&win_id).map(|s| s.window.scale_factor()).unwrap_or(1.0);
                eprintln!(
                    "[sidecar-client] opened 1:1 resizable+IME proxy window id={transfer_id} {width}x{height} scale_factor={sf:.2} -> {host}:{port}"
                );
            }
            UserEvent::CloseWindow { transfer_id } => {
                self.close_transfer(transfer_id);
            }
            UserEvent::RestoreAll => {
                let ids: Vec<u32> = self.id_by_transfer.keys().copied().collect();
                for tid in ids {
                    self.request_restore(tid);
                }
            }
            UserEvent::MinimizeWindow { transfer_id } => {
                if let Some(&win_id) = self.id_by_transfer.get(&transfer_id) {
                    if let Some(state) = self.windows_by_id.get_mut(&win_id) {
                        state.remote_minimized = true;
                        state.window.set_minimized(true);
                    }
                }
            }
            UserEvent::MaximizeStateChanged {
                transfer_id,
                maximized,
            } => {
                if let Some(&win_id) = self.id_by_transfer.get(&transfer_id) {
                    if let Some(state) = self.windows_by_id.get_mut(&win_id) {
                        // Only maximize Ubuntu window when Windows enters zoomed state;
                        // Windows exits zoomed state right after Ubuntu sends exact maximized inner_size.
                        if maximized && !state.remote_maximized {
                            state.remote_maximized = true;
                            state.window.set_maximized(true);
                        } else if !maximized && !state.window.is_maximized() {
                            state.remote_maximized = false;
                        }
                    }
                }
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
            WindowEvent::Focused(true) => {
                let mut unmin_tid = None;
                if let Some(state) = self.windows_by_id.get_mut(&window_id) {
                    if state.remote_minimized {
                        state.remote_minimized = false;
                        unmin_tid = Some(state.transfer_id);
                    }
                }
                if let Some(tid) = unmin_tid {
                    self.emit_input(ClientInputEvent::Unminimize { transfer_id: tid });
                }
            }
            WindowEvent::CloseRequested => {
                if let Some(state) = self.windows_by_id.get(&window_id) {
                    let tid = state.transfer_id;
                    self.emit_input(ClientInputEvent::WindowClosed { transfer_id: tid });
                    self.close_transfer(tid);
                }
            }
            WindowEvent::Resized(new_size) => {
                let mut resize_ev = None;
                if let Some(state) = self.windows_by_id.get_mut(&window_id) {
                    let nw = new_size.width.max(200);
                    let nh = new_size.height.max(150);
                    let (prev_w, prev_h) = state.last_requested_size;
                    let delta_w = (nw as i32 - prev_w as i32).abs();
                    let delta_h = (nh as i32 - prev_h as i32).abs();

                    let is_max = state.window.is_maximized();
                    let big_jump = delta_w >= 80 || delta_h >= 80;
                    if (delta_w >= 4 || delta_h >= 4)
                        && (big_jump || state.last_resize_sent.elapsed() >= Duration::from_millis(80))
                    {
                        if !is_max {
                            state.normal_size = (nw, nh);
                        }
                        state.last_requested_size = (nw, nh);
                        state.last_resize_sent = Instant::now();
                        resize_ev = Some(ClientInputEvent::Resize {
                            transfer_id: state.transfer_id,
                            w: nw,
                            h: nh,
                        });
                    }
                    state.window.request_redraw();
                }
                if let Some(ev) = resize_ev {
                    self.emit_input(ev);
                }
            }
            WindowEvent::Ime(Ime::Commit(text)) => {
                if !text.is_empty() {
                    if let Some(state) = self.windows_by_id.get(&window_id) {
                        self.emit_input(ClientInputEvent::Text {
                            transfer_id: state.transfer_id,
                            text,
                        });
                    }
                }
            }
            WindowEvent::ModifiersChanged(new_mods) => {
                if let Some(state) = self.windows_by_id.get_mut(&window_id) {
                    state.modifiers = new_mods.state();
                }
            }
            WindowEvent::Moved(pos) => {
                let mut restore_tid = None;
                if let Some(state) = self.windows_by_id.get_mut(&window_id) {
                    if pos.x > 20 {
                        state.has_moved_away_from_left = true;
                    } else if pos.x <= 2 && state.has_moved_away_from_left {
                        restore_tid = Some(state.transfer_id);
                    }
                }
                if let Some(tid) = restore_tid {
                    self.request_restore(tid);
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                let mut to_emit = None;
                if let Some(state) = self.windows_by_id.get_mut(&window_id) {
                    let win_size = state.window.inner_size();
                    let wx = position.x.round() as i32;
                    let wy = position.y.round() as i32;
                    state.win_cursor_x = wx;
                    state.win_cursor_y = wy;

                    let resize_dir = hit_test_resize_direction(
                        wx,
                        wy,
                        win_size.width as i32,
                        win_size.height as i32,
                    );
                    state.window.set_cursor(cursor_for_resize_dir(resize_dir));

                    let fb = state.framebuffer.lock().unwrap();
                    state.fb_cursor_x = wx.clamp(0, (fb.width as i32).saturating_sub(1));
                    state.fb_cursor_y = wy.clamp(0, (fb.height as i32).saturating_sub(1));
                    drop(fb);

                    if resize_dir.is_none()
                        && state.last_move_sent.elapsed() >= Duration::from_millis(12)
                    {
                        state.last_move_sent = Instant::now();
                        to_emit = Some(ClientInputEvent::MouseMove {
                            transfer_id: state.transfer_id,
                            x: state.fb_cursor_x,
                            y: state.fb_cursor_y,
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
                if button == MouseButton::Left {
                    let mut restore_tid = None;
                    let mut handled_locally = false;

                    if let Some(state) = self.windows_by_id.get_mut(&window_id) {
                        let win_size = state.window.inner_size();
                        let ww = win_size.width as i32;
                        let wh = win_size.height as i32;
                        let wx = state.win_cursor_x;
                        let wy = state.win_cursor_y;

                        if btn_state == ElementState::Pressed {
                            // 1. Border/corner resize handled natively by Ubuntu compositor (no Windows fight!)
                            if let Some(dir) = hit_test_resize_direction(wx, wy, ww, wh) {
                                handled_locally = true;
                                state.suppress_next_left_up = true;
                                let _ = state.window.drag_resize_window(dir);
                            } else {
                                // 2. Maximize/Restore button (middle button in top-right 3-button cluster)
                                //    handled instantaneously by Ubuntu WM so maximize & unmaximize always toggle cleanly.
                                let in_maximize_btn = wy >= 0
                                    && wy < TITLEBAR_DRAG_HEIGHT
                                    && wx >= (ww - 96).max(0)
                                    && wx < (ww - 46).max(0);
                                if in_maximize_btn {
                                    handled_locally = true;
                                    state.suppress_next_left_up = true;
                                    let now_max = !state.window.is_maximized();
                                    if now_max {
                                        state.normal_size = (ww.max(200) as u32, wh.max(150) as u32);
                                        state.remote_maximized = true;
                                        state.window.set_maximized(true);
                                    } else {
                                        state.remote_maximized = false;
                                        state.window.set_maximized(false);
                                        let (nw, nh) = state.normal_size;
                                        let _ = state.window.request_inner_size(PhysicalSize::new(nw, nh));
                                    }
                                } else {
                                    // 3. Titlebar drag (or Alt+drag) handled locally on Ubuntu
                                    let in_titlebar_drag_zone = wy >= 0
                                        && wy < TITLEBAR_DRAG_HEIGHT
                                        && wx < (ww - TITLEBAR_RIGHT_CONTROLS_WIDTH).max(80);
                                    let alt_held = state.modifiers.alt_key();

                                    if in_titlebar_drag_zone || alt_held {
                                        handled_locally = true;
                                        state.suppress_next_left_up = true;

                                        let now = Instant::now();
                                        if in_titlebar_drag_zone
                                            && state
                                                .last_titlebar_click
                                                .map(|t| {
                                                    now.duration_since(t) <= Duration::from_millis(350)
                                                })
                                                .unwrap_or(false)
                                        {
                                            state.last_titlebar_click = None;
                                            restore_tid = Some(state.transfer_id);
                                        } else {
                                            state.last_titlebar_click = Some(now);
                                            state.last_drag_start = Some(now);
                                            let _ = state.window.drag_window();
                                        }
                                    }
                                }
                            }
                        } else if btn_state == ElementState::Released && state.suppress_next_left_up
                        {
                            state.suppress_next_left_up = false;
                            handled_locally = true;
                        }
                    }

                    if let Some(tid) = restore_tid {
                        self.request_restore(tid);
                        return;
                    }
                    if handled_locally {
                        return;
                    }
                }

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
                            x: state.fb_cursor_x,
                            y: state.fb_cursor_y,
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
                        x: state.fb_cursor_x,
                        y: state.fb_cursor_y,
                    });
                }
            }
            WindowEvent::KeyboardInput { event: key_ev, .. } => {
                if let PhysicalKey::Code(code) = key_ev.physical_key {
                    if key_ev.state == ElementState::Pressed && code == KeyCode::ArrowLeft {
                        let restore_tid = self.windows_by_id.get(&window_id).and_then(|s| {
                            if s.modifiers.control_key() && s.modifiers.shift_key() {
                                Some(s.transfer_id)
                            } else {
                                None
                            }
                        });
                        if let Some(tid) = restore_tid {
                            self.request_restore(tid);
                            return;
                        }
                    }

                    if key_ev.state == ElementState::Pressed {
                        if let Some(txt) = key_ev.text.as_ref() {
                            let s = txt.as_str();
                            if !s.is_empty() && s.chars().any(|c| !c.is_ascii()) {
                                if let Some(state) = self.windows_by_id.get(&window_id) {
                                    self.emit_input(ClientInputEvent::Text {
                                        transfer_id: state.transfer_id,
                                        text: s.to_string(),
                                    });
                                    return;
                                }
                            }
                        }
                    }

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
    let mut stream_opt = None;
    for attempt in 0..10 {
        match TcpStream::connect(addr) {
            Ok(s) => {
                stream_opt = Some(s);
                break;
            }
            Err(e) => {
                if attempt == 9 {
                    eprintln!("[sidecar-client] failed to connect to {addr}: {e}");
                    let _ = proxy.send_event(UserEvent::CloseWindow { transfer_id });
                    return;
                }
                thread::sleep(Duration::from_millis(30));
            }
        }
    }

    let mut stream = stream_opt.unwrap();
    let _ = stream.set_nodelay(true);
    if let Err(e) = stream.write_all(&transfer_id.to_le_bytes()) {
        eprintln!("[sidecar-client] failed to send transferId handshake: {e}");
        let _ = proxy.send_event(UserEvent::CloseWindow { transfer_id });
        return;
    }

    let mut last_maximized = false;

    while !stop.load(Ordering::Relaxed) {
        let frame = match read_frame(&mut stream) {
            Ok(f) => f,
            Err(e) => {
                if !stop.load(Ordering::Relaxed) {
                    eprintln!("[sidecar-client] stream ended id={transfer_id}: {e}");
                    let _ = proxy.send_event(UserEvent::CloseWindow { transfer_id });
                }
                break;
            }
        };

        if (frame.flags & FRAME_FLAG_CLOSED) != 0 {
            eprintln!("[sidecar-client] received remote window closed flag id={transfer_id}");
            let _ = proxy.send_event(UserEvent::CloseWindow { transfer_id });
            break;
        }

        if (frame.flags & FRAME_FLAG_MINIMIZED) != 0 {
            eprintln!("[sidecar-client] received remote window minimized flag id={transfer_id}");
            let _ = proxy.send_event(UserEvent::MinimizeWindow { transfer_id });
            continue;
        }

        let is_maximized = (frame.flags & FRAME_FLAG_MAXIMIZED) != 0;
        if is_maximized != last_maximized {
            last_maximized = is_maximized;
            let _ = proxy.send_event(UserEvent::MaximizeStateChanged {
                transfer_id,
                maximized: is_maximized,
            });
        }

        if frame.width > 0 && frame.height > 0 {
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

        let file_hub = FileHub::new();
        let fuse_mgr = Arc::new(Mutex::new(FuseClipManager::new(Arc::clone(&file_hub))));

        for incoming in listener.incoming() {
            let Ok(stream) = incoming else {
                continue;
            };
            let _ = stream.set_nodelay(true);
            let writer_slot = Arc::clone(&ipc_writer_bg);
            let proxy_bg = proxy.clone();
            let hub_bg = Arc::clone(&file_hub);
            let fuse_bg = Arc::clone(&fuse_mgr);

            thread::spawn(move || {
                let writer_clone = stream.try_clone().ok();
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
                            if let Some(ref w) = writer_clone {
                                if let Ok(w2) = w.try_clone() {
                                    *writer_slot.lock().unwrap() = Some(w2);
                                }
                            }
                            let _ = proxy_bg.send_event(UserEvent::OpenWindow {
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
                            let _ = proxy_bg.send_event(UserEvent::CloseWindow { transfer_id });
                        }
                        Ok(ClientControlRequest::RestoreAll) => {
                            eprintln!("[sidecar-client] received restore_all command");
                            let _ = proxy_bg.send_event(UserEvent::RestoreAll);
                        }
                        Ok(ClientControlRequest::FileHubConnect { host, port }) => {
                            hub_bg.set_remote_target(&host, port);
                            if let Some(ref w) = writer_clone {
                                if let Ok(mut w2) = w.try_clone() {
                                    let _ = w2.write_all(b"{\"ok\":true}\n");
                                    let _ = w2.flush();
                                }
                            }
                        }
                        Ok(ClientControlRequest::ClipExportFiles { paths }) => {
                            let manifest = hub_bg.export_local_paths(&paths, "linux");
                            let _ = writeln!(
                                io::stderr(),
                                "[sidecar-client] clip_export_files clip_id={} entries={}",
                                manifest.clip_id,
                                manifest.entries.len()
                            );
                            if let Some(ref w) = writer_clone {
                                if let Ok(mut w2) = w.try_clone() {
                                    let mut out = serde_json::json!({
                                        "ok": true,
                                        "manifest": manifest
                                    })
                                    .to_string();
                                    out.push('\n');
                                    let _ = w2.write_all(out.as_bytes());
                                    let _ = w2.flush();
                                }
                            }
                        }
                        Ok(ClientControlRequest::ClipMountRemote { manifest }) => {
                            let mount_res = {
                                let mut fm = fuse_bg.lock().unwrap_or_else(|e| e.into_inner());
                                fm.mount_remote_manifest(&manifest)
                            };
                            let resp_json = match mount_res {
                                Ok(paths) => {
                                    let _ = writeln!(
                                        io::stderr(),
                                        "[sidecar-client] clip_mount_remote clip_id={} mounted {} top-level items",
                                        manifest.clip_id,
                                        paths.len()
                                    );
                                    serde_json::json!({
                                        "ok": true,
                                        "paths": paths
                                    })
                                }
                                Err(e) => {
                                    let _ = writeln!(io::stderr(), "[sidecar-client] clip_mount_remote failed: {e}");
                                    serde_json::json!({
                                        "ok": false,
                                        "error": e
                                    })
                                }
                            };
                            if let Some(ref w) = writer_clone {
                                if let Ok(mut w2) = w.try_clone() {
                                    let mut out = resp_json.to_string();
                                    out.push('\n');
                                    let _ = w2.write_all(out.as_bytes());
                                    let _ = w2.flush();
                                }
                            }
                        }
                        Ok(ClientControlRequest::Ping) => {
                            if let Some(ref w) = writer_clone {
                                if let Ok(mut w2) = w.try_clone() {
                                    let _ = w2.write_all(b"{\"ok\":true}\n");
                                    let _ = w2.flush();
                                }
                            }
                        }
                        Ok(ClientControlRequest::Shutdown) => {
                            let _ = writeln!(io::stderr(), "[sidecar-client] received shutdown command");
                            if let Some(ref w) = writer_clone {
                                if let Ok(mut w2) = w.try_clone() {
                                    let _ = w2.write_all(b"{\"ok\":true}\n");
                                    let _ = w2.flush();
                                }
                            }
                            {
                                let mut fm = fuse_bg.lock().unwrap_or_else(|e| e.into_inner());
                                fm.unmount();
                            }
                            std::process::exit(0);
                        }
                        Err(e) => {
                            let _ = writeln!(io::stderr(), "[sidecar-client] invalid control json: {e}");
                        }
                    }
                }
            });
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

fn build_remote_window_icon() -> Option<Icon> {
    const SIZE: u32 = 32;
    let mut rgba = vec![0u8; (SIZE * SIZE * 4) as usize];
    for y in 0..SIZE {
        for x in 0..SIZE {
            let idx = ((y * SIZE + x) * 4) as usize;
            // Rounded blue badge with a crisp white window glyph inside
            let dx = (x as i32 - 16).abs();
            let dy = (y as i32 - 16).abs();
            let in_badge = dx <= 13 && dy <= 13 && (dx + dy) <= 23;
            if !in_badge {
                continue;
            }
            let in_window_frame = (x >= 7 && x <= 24 && y >= 8 && y <= 23);
            let is_border = in_window_frame && (x <= 8 || x >= 23 || y <= 11 || y >= 22);
            if is_border {
                rgba[idx] = 255;
                rgba[idx + 1] = 255;
                rgba[idx + 2] = 255;
                rgba[idx + 3] = 255;
            } else {
                // Deskflow accent blue (#2563EB)
                rgba[idx] = 37;
                rgba[idx + 1] = 99;
                rgba[idx + 2] = 235;
                rgba[idx + 3] = 255;
            }
        }
    }
    Icon::from_rgba(rgba, SIZE, SIZE).ok()
}
