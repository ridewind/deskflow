mod file_hub;
mod protocol;

#[cfg(windows)]
mod capture_win;
#[cfg(windows)]
mod server;

#[cfg(target_os = "linux")]
mod clip_fuse;
#[cfg(target_os = "linux")]
mod client;

fn print_usage() {
    eprintln!("deskflow-window-sidecar v0.2.2");
    eprintln!("Usage:");
    eprintln!("  Windows server mode:  deskflow-window-sidecar --mode server [--control 127.0.0.1:24810] [--stream 0.0.0.0:24820]");
    eprintln!("  Ubuntu client mode:   deskflow-window-sidecar --mode client [--control 127.0.0.1:24811]");
    eprintln!("  Release all windows:  deskflow-window-sidecar --mode release [--control 127.0.0.1:24811]");
}

#[cfg(windows)]
fn enable_dpi_awareness() {
    use windows::Win32::UI::HiDpi::{
        SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
    };
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

fn send_release_all(control_addr: &str) -> std::io::Result<()> {
    use std::io::Write;
    use std::net::TcpStream;
    let mut stream = TcpStream::connect(control_addr)?;
    let _ = stream.set_nodelay(true);
    stream.write_all(b"{\"cmd\":\"restore_all\"}\n")?;
    stream.flush()
}

fn main() {
    #[cfg(windows)]
    enable_dpi_awareness();

    let args: Vec<String> = std::env::args().collect();
    let mut mode: Option<String> = None;
    let mut control_addr: Option<String> = None;
    let mut stream_addr: Option<String> = None;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--mode" if i + 1 < args.len() => {
                mode = Some(args[i + 1].clone());
                i += 2;
            }
            "--control" if i + 1 < args.len() => {
                control_addr = Some(args[i + 1].clone());
                i += 2;
            }
            "--stream" if i + 1 < args.len() => {
                stream_addr = Some(args[i + 1].clone());
                i += 2;
            }
            "-h" | "--help" => {
                print_usage();
                return;
            }
            other => {
                eprintln!("Unknown argument: {other}");
                print_usage();
                std::process::exit(1);
            }
        }
    }

    let selected = mode.unwrap_or_else(|| {
        if cfg!(windows) {
            "server".to_string()
        } else {
            "client".to_string()
        }
    });

    match selected.as_str() {
        #[cfg(windows)]
        "server" => {
            let ctrl = control_addr.unwrap_or_else(|| protocol::DEFAULT_SERVER_CONTROL_ADDR.to_string());
            let stream = stream_addr.unwrap_or_else(|| protocol::DEFAULT_SERVER_STREAM_ADDR.to_string());
            if let Err(e) = server::run_server(&ctrl, &stream) {
                eprintln!("[sidecar-server] fatal error: {e}");
                std::process::exit(1);
            }
        }
        #[cfg(target_os = "linux")]
        "client" => {
            let ctrl = control_addr.unwrap_or_else(|| protocol::DEFAULT_CLIENT_CONTROL_ADDR.to_string());
            if let Err(e) = client::run_client(&ctrl) {
                eprintln!("[sidecar-client] fatal error: {e}");
                std::process::exit(1);
            }
        }
        "release" => {
            let ctrl = control_addr.unwrap_or_else(|| protocol::DEFAULT_CLIENT_CONTROL_ADDR.to_string());
            if let Err(e) = send_release_all(&ctrl) {
                eprintln!("[sidecar-release] failed to notify {ctrl}: {e}");
                std::process::exit(1);
            }
        }
        other => {
            eprintln!("Mode '{other}' is not supported on this operating system.");
            print_usage();
            std::process::exit(1);
        }
    }
}
