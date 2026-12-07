use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::net::{Shutdown, TcpListener, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const DEFAULT_FILE_HUB_PORT: u16 = 24821;
#[allow(dead_code)]
pub const DEFAULT_FILE_HUB_BIND: &str = "0.0.0.0:24821";

const MSG_READ_REQ: u8 = 1;
const MSG_READ_RESP: u8 = 2;
const MSG_PING: u8 = 3;
const MSG_PONG: u8 = 4;

const MAX_RETAINED_CLIPS: usize = 4;
const MAX_EXPORT_ENTRIES: usize = 50_000;
const CACHE_BLOCK_SIZE: u64 = 1024 * 1024; // 1 MiB read-ahead block
const CACHE_MAX_BLOCKS: usize = 6; // 6 MiB cache
const MAX_RPC_CHUNK: usize = 2 * 1024 * 1024; // 2 MiB hard cap per RPC frame

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClipFileEntry {
    pub id: u32,
    pub rel: String,
    pub is_dir: bool,
    pub size: u64,
    pub mtime: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClipManifest {
    pub clip_id: u64,
    pub origin: String,
    pub entries: Vec<ClipFileEntry>,
}

struct LocalClipBundle {
    clip_id: u64,
    files: HashMap<u32, PathBuf>,
}

struct LocalClipStore {
    bundles: VecDeque<LocalClipBundle>,
    next_clip_id: u64,
}

impl LocalClipStore {
    fn new() -> Self {
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(1);
        Self {
            bundles: VecDeque::new(),
            next_clip_id: now_ms,
        }
    }

    fn export_paths(&mut self, paths: &[String], origin: &str) -> ClipManifest {
        self.next_clip_id = self.next_clip_id.wrapping_add(1).max(1);
        let clip_id = self.next_clip_id;

        let mut entries = Vec::new();
        let mut files = HashMap::new();
        let mut used_top_names = HashSet::new();
        let mut next_id: u32 = 0;

        for raw_path in paths {
            if entries.len() >= MAX_EXPORT_ENTRIES {
                break;
            }
            let p = PathBuf::from(raw_path);
            let meta = match fs::metadata(&p) {
                Ok(m) => m,
                Err(_) => continue,
            };

            let base_name = p
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .filter(|n| !n.is_empty() && n != "." && n != "..")
                .unwrap_or_else(|| format!("item_{next_id}"));

            let mut top_name = base_name.clone();
            let mut suffix = 2u32;
            while used_top_names.contains(&top_name) {
                top_name = format!("{base_name}_{suffix}");
                suffix += 1;
            }
            used_top_names.insert(top_name.clone());

            Self::walk_path(
                &p,
                &meta,
                &top_name,
                &mut next_id,
                &mut entries,
                &mut files,
            );
        }

        self.bundles.push_back(LocalClipBundle { clip_id, files });
        while self.bundles.len() > MAX_RETAINED_CLIPS {
            self.bundles.pop_front();
        }

        ClipManifest {
            clip_id,
            origin: origin.to_string(),
            entries,
        }
    }

    fn walk_path(
        abs_path: &Path,
        meta: &fs::Metadata,
        rel_path: &str,
        next_id: &mut u32,
        entries: &mut Vec<ClipFileEntry>,
        files: &mut HashMap<u32, PathBuf>,
    ) {
        if entries.len() >= MAX_EXPORT_ENTRIES {
            return;
        }
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);

        let id = *next_id;
        *next_id += 1;

        if meta.is_dir() {
            entries.push(ClipFileEntry {
                id,
                rel: rel_path.to_string(),
                is_dir: true,
                size: 0,
                mtime,
            });

            if let Ok(read_dir) = fs::read_dir(abs_path) {
                let mut children: Vec<(String, PathBuf)> = read_dir
                    .filter_map(|e| e.ok())
                    .map(|e| (e.file_name().to_string_lossy().to_string(), e.path()))
                    .collect();
                children.sort_by(|a, b| a.0.cmp(&b.0));

                for (name, child_path) in children {
                    if entries.len() >= MAX_EXPORT_ENTRIES {
                        break;
                    }
                    // Skip symlinks to avoid infinite directory cycles
                    let child_meta = match fs::symlink_metadata(&child_path) {
                        Ok(m) if !m.file_type().is_symlink() => m,
                        _ => continue,
                    };
                    let child_rel = format!("{rel_path}/{name}");
                    Self::walk_path(
                        &child_path,
                        &child_meta,
                        &child_rel,
                        next_id,
                        entries,
                        files,
                    );
                }
            }
        } else if meta.is_file() {
            entries.push(ClipFileEntry {
                id,
                rel: rel_path.to_string(),
                is_dir: false,
                size: meta.len(),
                mtime,
            });
            files.insert(id, abs_path.to_path_buf());
        }
    }

    fn resolve_file(&self, clip_id: u64, file_id: u32) -> Option<PathBuf> {
        for b in self.bundles.iter().rev() {
            if b.clip_id == clip_id {
                return b.files.get(&file_id).cloned();
            }
        }
        None
    }
}

struct CachedBlock {
    clip_id: u64,
    file_id: u32,
    block_offset: u64,
    data: Arc<Vec<u8>>,
}

struct ReadCache {
    blocks: VecDeque<CachedBlock>,
}

impl ReadCache {
    fn new() -> Self {
        Self {
            blocks: VecDeque::with_capacity(CACHE_MAX_BLOCKS + 1),
        }
    }

    fn get(&mut self, clip_id: u64, file_id: u32, block_offset: u64) -> Option<Arc<Vec<u8>>> {
        if let Some(pos) = self.blocks.iter().position(|b| {
            b.clip_id == clip_id && b.file_id == file_id && b.block_offset == block_offset
        }) {
            let block = self.blocks.remove(pos).unwrap();
            let data = block.data.clone();
            self.blocks.push_back(block);
            return Some(data);
        }
        None
    }

    fn insert(&mut self, clip_id: u64, file_id: u32, block_offset: u64, data: Arc<Vec<u8>>) {
        if let Some(pos) = self.blocks.iter().position(|b| {
            b.clip_id == clip_id && b.file_id == file_id && b.block_offset == block_offset
        }) {
            self.blocks.remove(pos);
        }
        self.blocks.push_back(CachedBlock {
            clip_id,
            file_id,
            block_offset,
            data,
        });
        while self.blocks.len() > CACHE_MAX_BLOCKS {
            self.blocks.pop_front();
        }
    }
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

struct HubConnection {
    writer: Mutex<TcpStream>,
    pending: Mutex<HashMap<u64, mpsc::Sender<io::Result<Vec<u8>>>>>,
    next_req_id: AtomicU64,
    last_rx_ms: AtomicU64,
    alive: AtomicBool,
}

impl HubConnection {
    fn send_frame(&self, msg_type: u8, payload: &[u8]) -> io::Result<()> {
        let frame_len = (1 + payload.len()) as u32;
        let mut hdr = [0u8; 5];
        hdr[0..4].copy_from_slice(&frame_len.to_le_bytes());
        hdr[4] = msg_type;
        let mut w = self.writer.lock().unwrap();
        w.write_all(&hdr)?;
        if !payload.is_empty() {
            w.write_all(payload)?;
        }
        w.flush()
    }

    fn read_raw(&self, clip_id: u64, file_id: u32, offset: u64, length: u32) -> io::Result<Vec<u8>> {
        if !self.alive.load(Ordering::Acquire) {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "file hub disconnected",
            ));
        }
        let req_id = self.next_req_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel();
        {
            let mut map = self.pending.lock().unwrap();
            map.insert(req_id, tx);
        }

        let mut payload = [0u8; 28];
        payload[0..8].copy_from_slice(&req_id.to_le_bytes());
        payload[8..16].copy_from_slice(&clip_id.to_le_bytes());
        payload[16..20].copy_from_slice(&file_id.to_le_bytes());
        payload[20..28].copy_from_slice(&offset.to_le_bytes());
        let mut full = [0u8; 32];
        full[0..28].copy_from_slice(&payload);
        full[28..32].copy_from_slice(&length.to_le_bytes());

        if let Err(e) = self.send_frame(MSG_READ_REQ, &full) {
            let mut map = self.pending.lock().unwrap();
            map.remove(&req_id);
            self.alive.store(false, Ordering::Release);
            return Err(e);
        }

        match rx.recv_timeout(Duration::from_secs(30)) {
            Ok(res) => res,
            Err(_) => {
                {
                    let mut map = self.pending.lock().unwrap();
                    map.remove(&req_id);
                }
                self.close_all_pending();
                Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "file hub read timed out",
                ))
            }
        }
    }

    fn close_all_pending(&self) {
        self.alive.store(false, Ordering::Release);
        if let Ok(w) = self.writer.lock() {
            let _ = w.shutdown(Shutdown::Both);
        }
        let mut map = self.pending.lock().unwrap();
        for (_, tx) in map.drain() {
            let _ = tx.send(Err(io::Error::new(
                io::ErrorKind::ConnectionReset,
                "file hub closed",
            )));
        }
    }
}

pub struct FileHub {
    local_store: Arc<Mutex<LocalClipStore>>,
    active_conn: Arc<Mutex<Option<Arc<HubConnection>>>>,
    read_cache: Mutex<ReadCache>,
    target_addr: Arc<Mutex<Option<String>>>,
}

impl FileHub {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            local_store: Arc::new(Mutex::new(LocalClipStore::new())),
            active_conn: Arc::new(Mutex::new(None)),
            read_cache: Mutex::new(ReadCache::new()),
            target_addr: Arc::new(Mutex::new(None)),
        })
    }

    pub fn export_local_paths(&self, paths: &[String], origin: &str) -> ClipManifest {
        let mut store = self.local_store.lock().unwrap();
        store.export_paths(paths, origin)
    }

    /// Server mode (Windows): accept incoming connections from Ubuntu sidecar.
    #[allow(dead_code)]
    pub fn start_listener(self: &Arc<Self>, bind_addr: &str) {
        let hub = self.clone();
        let addr = bind_addr.to_string();
        std::thread::spawn(move || {
            let listener = match TcpListener::bind(&addr) {
                Ok(l) => {
                    eprintln!("[file-hub] listening on {addr}");
                    l
                }
                Err(e) => {
                    eprintln!("[file-hub] failed to bind {addr}: {e}");
                    return;
                }
            };
            for stream in listener.incoming() {
                match stream {
                    Ok(sock) => {
                        let peer = sock
                            .peer_addr()
                            .map(|a| a.to_string())
                            .unwrap_or_else(|_| "unknown".into());
                        eprintln!("[file-hub] peer connected from {peer}");
                        hub.attach_stream(sock);
                    }
                    Err(e) => {
                        eprintln!("[file-hub] accept error: {e}");
                        std::thread::sleep(Duration::from_millis(200));
                    }
                }
            }
        });
    }

    /// Client mode (Ubuntu): maintain persistent outbound connection to Windows file hub.
    #[allow(dead_code)]
    pub fn set_remote_target(self: &Arc<Self>, host: &str, port: u16) {
        let addr = format!("{host}:{port}");
        let mut need_spawn = false;
        {
            let mut tgt = self.target_addr.lock().unwrap();
            if tgt.is_none() {
                need_spawn = true;
            }
            *tgt = Some(addr.clone());
        }
        // Deskflow client just completed handshake (e.g. after Windows wake from sleep):
        // drop any potentially half-open/stale socket so the connector establishes a fresh one immediately.
        if let Some(old) = self.active_conn.lock().unwrap().take() {
            eprintln!("[file-hub] resetting existing connection on handshake to {addr}");
            old.close_all_pending();
        }
        eprintln!("[file-hub] target set to {addr}");
        if need_spawn {
            let hub = self.clone();
            std::thread::spawn(move || {
                loop {
                    let current_target = hub.target_addr.lock().unwrap().clone();
                    let Some(target) = current_target else {
                        std::thread::sleep(Duration::from_millis(500));
                        continue;
                    };
                    let already_alive = hub
                        .active_conn
                        .lock()
                        .unwrap()
                        .as_ref()
                        .map(|c| c.alive.load(Ordering::Acquire))
                        .unwrap_or(false);
                    if already_alive {
                        std::thread::sleep(Duration::from_secs(1));
                        continue;
                    }
                    let connected = target
                        .to_socket_addrs()
                        .ok()
                        .and_then(|mut it| it.next())
                        .and_then(|sa| TcpStream::connect_timeout(&sa, Duration::from_secs(3)).ok());
                    match connected {
                        Some(sock) => {
                            eprintln!("[file-hub] connected to {target}");
                            hub.attach_stream(sock);
                        }
                        None => {
                            std::thread::sleep(Duration::from_secs(2));
                        }
                    }
                }
            });
        }
    }

    fn attach_stream(self: &Arc<Self>, stream: TcpStream) {
        let _ = stream.set_nodelay(true);
        let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
        let _ = stream.set_read_timeout(Some(Duration::from_secs(40)));
        let reader_stream = match stream.try_clone() {
            Ok(s) => s,
            Err(e) => {
                eprintln!("[file-hub] clone stream failed: {e}");
                return;
            }
        };

        let conn = Arc::new(HubConnection {
            writer: Mutex::new(stream),
            pending: Mutex::new(HashMap::new()),
            next_req_id: AtomicU64::new(1),
            last_rx_ms: AtomicU64::new(now_unix_ms()),
            alive: AtomicBool::new(true),
        });

        {
            let mut active = self.active_conn.lock().unwrap();
            if let Some(old) = active.replace(conn.clone()) {
                old.close_all_pending();
            }
        }

        // Keepalive ping + liveness watchdog thread (detects half-open TCP after host sleep/wake)
        let ping_conn = conn.clone();
        std::thread::spawn(move || {
            while ping_conn.alive.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_secs(10));
                if !ping_conn.alive.load(Ordering::Acquire) {
                    break;
                }
                let idle_ms = now_unix_ms().saturating_sub(ping_conn.last_rx_ms.load(Ordering::Acquire));
                if idle_ms > 35_000 {
                    eprintln!("[file-hub] keepalive timed out ({idle_ms}ms without peer traffic), closing");
                    ping_conn.close_all_pending();
                    break;
                }
                if ping_conn.send_frame(MSG_PING, &[]).is_err() {
                    ping_conn.close_all_pending();
                    break;
                }
            }
        });

        // Reader loop
        let local_store = self.local_store.clone();
        let conn_reader = conn.clone();
        std::thread::spawn(move || {
            Self::reader_loop(reader_stream, conn_reader, local_store);
        });
    }

    fn reader_loop(
        mut stream: TcpStream,
        conn: Arc<HubConnection>,
        local_store: Arc<Mutex<LocalClipStore>>,
    ) {
        let mut hdr = [0u8; 5];
        while stream.read_exact(&mut hdr).is_ok() {
            conn.last_rx_ms.store(now_unix_ms(), Ordering::Release);
            let frame_len = u32::from_le_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as usize;
            let msg_type = hdr[4];
            if frame_len == 0 || frame_len > MAX_RPC_CHUNK + 64 {
                eprintln!("[file-hub] invalid frame_len={frame_len}, closing");
                break;
            }
            let payload_len = frame_len - 1;
            let mut payload = vec![0u8; payload_len];
            if payload_len > 0 && stream.read_exact(&mut payload).is_err() {
                break;
            }

            match msg_type {
                MSG_READ_REQ if payload.len() >= 32 => {
                    let req_id = u64::from_le_bytes(payload[0..8].try_into().unwrap());
                    let clip_id = u64::from_le_bytes(payload[8..16].try_into().unwrap());
                    let file_id = u32::from_le_bytes(payload[16..20].try_into().unwrap());
                    let offset = u64::from_le_bytes(payload[20..28].try_into().unwrap());
                    let length =
                        (u32::from_le_bytes(payload[28..32].try_into().unwrap()) as usize)
                            .min(MAX_RPC_CHUNK);

                    let path_opt = local_store.lock().unwrap().resolve_file(clip_id, file_id);
                    let conn_reply = conn.clone();
                    // Serve disk I/O off the reader thread so bidirectional replies never stall
                    std::thread::spawn(move || {
                        let mut resp = Vec::with_capacity(9 + length.min(65536));
                        resp.extend_from_slice(&req_id.to_le_bytes());
                        match path_opt.and_then(|p| read_local_slice(&p, offset, length).ok()) {
                            Some(data) => {
                                resp.push(0); // OK
                                resp.extend_from_slice(&data);
                            }
                            None => {
                                resp.push(1); // Error / not found
                            }
                        }
                        let _ = conn_reply.send_frame(MSG_READ_RESP, &resp);
                    });
                }
                MSG_READ_RESP if payload.len() >= 9 => {
                    let req_id = u64::from_le_bytes(payload[0..8].try_into().unwrap());
                    let status = payload[8];
                    let tx_opt = conn.pending.lock().unwrap().remove(&req_id);
                    if let Some(tx) = tx_opt {
                        if status == 0 {
                            let _ = tx.send(Ok(payload[9..].to_vec()));
                        } else {
                            let _ = tx.send(Err(io::Error::new(
                                io::ErrorKind::NotFound,
                                "remote file read error",
                            )));
                        }
                    }
                }
                MSG_PING => {
                    let _ = conn.send_frame(MSG_PONG, &[]);
                }
                MSG_PONG => {}
                _ => {}
            }
        }
        conn.close_all_pending();
        eprintln!("[file-hub] connection closed");
    }

    /// High-throughput read with 1 MiB read-ahead block cache.
    pub fn read_remote_range(
        &self,
        clip_id: u64,
        file_id: u32,
        file_size: u64,
        offset: u64,
        len: usize,
    ) -> io::Result<Vec<u8>> {
        if offset >= file_size || len == 0 {
            return Ok(Vec::new());
        }
        let to_read = ((file_size - offset) as usize).min(len);
        let mut out = Vec::with_capacity(to_read);
        let mut cur = offset;
        let end = offset + to_read as u64;

        while cur < end {
            let block_offset = (cur / CACHE_BLOCK_SIZE) * CACHE_BLOCK_SIZE;
            let in_block = (cur - block_offset) as usize;
            let block_data = {
                let cached = self.read_cache.lock().unwrap().get(clip_id, file_id, block_offset);
                if let Some(d) = cached {
                    d
                } else {
                    let conn = self
                        .active_conn
                        .lock()
                        .unwrap()
                        .clone()
                        .ok_or_else(|| {
                            io::Error::new(
                                io::ErrorKind::NotConnected,
                                "file hub not connected to peer",
                            )
                        })?;
                    let fetch_len =
                        ((file_size - block_offset).min(CACHE_BLOCK_SIZE)) as u32;
                    let fetched = Arc::new(conn.read_raw(clip_id, file_id, block_offset, fetch_len)?);
                    self.read_cache.lock().unwrap().insert(
                        clip_id,
                        file_id,
                        block_offset,
                        fetched.clone(),
                    );
                    fetched
                }
            };

            if in_block >= block_data.len() {
                break;
            }
            let avail = block_data.len() - in_block;
            let take = avail.min((end - cur) as usize);
            out.extend_from_slice(&block_data[in_block..in_block + take]);
            cur += take as u64;
        }

        Ok(out)
    }
}

fn read_local_slice(path: &Path, offset: u64, length: usize) -> io::Result<Vec<u8>> {
    let mut f = File::open(path)?;
    f.seek(SeekFrom::Start(offset))?;
    let mut buf = vec![0u8; length];
    let mut total = 0usize;
    while total < length {
        match f.read(&mut buf[total..]) {
            Ok(0) => break,
            Ok(n) => total += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    buf.truncate(total);
    Ok(buf)
}

#[allow(dead_code)]
pub const DEFAULT_LOCAL_READ_PROXY_ADDR: &str = "127.0.0.1:24812";

impl FileHub {
    /// Local binary read proxy for Windows C++ COM IStream (127.0.0.1:24812).
    /// Request:  [clip_id: u64][file_id: u32][file_size: u64][offset: u64][len: u32] (32 bytes LE)
    /// Response: [status: u8 (0=OK, 1=ERR)][nbytes: u32 LE][data...]
    #[allow(dead_code)]
    pub fn start_local_read_proxy(self: &Arc<Self>, bind_addr: &str) {
        let hub = self.clone();
        let addr = bind_addr.to_string();
        std::thread::spawn(move || {
            let listener = match TcpListener::bind(&addr) {
                Ok(l) => {
                    eprintln!("[file-hub] local read proxy bound on {addr}");
                    l
                }
                Err(e) => {
                    eprintln!("[file-hub] failed to bind local read proxy {addr}: {e}");
                    return;
                }
            };
            for incoming in listener.incoming() {
                if let Ok(mut sock) = incoming {
                    let hub_c = hub.clone();
                    std::thread::spawn(move || {
                        let _ = sock.set_nodelay(true);
                        let mut req = [0u8; 32];
                        while sock.read_exact(&mut req).is_ok() {
                            let clip_id = u64::from_le_bytes(req[0..8].try_into().unwrap());
                            let file_id = u32::from_le_bytes(req[8..12].try_into().unwrap());
                            let file_size = u64::from_le_bytes(req[12..20].try_into().unwrap());
                            let offset = u64::from_le_bytes(req[20..28].try_into().unwrap());
                            let len = (u32::from_le_bytes(req[28..32].try_into().unwrap()) as usize)
                                .min(MAX_RPC_CHUNK);
                            match hub_c.read_remote_range(clip_id, file_id, file_size, offset, len) {
                                Ok(data) => {
                                    let mut hdr = [0u8; 5];
                                    hdr[0] = 0;
                                    hdr[1..5].copy_from_slice(&(data.len() as u32).to_le_bytes());
                                    if sock.write_all(&hdr).is_err()
                                        || (!data.is_empty() && sock.write_all(&data).is_err())
                                        || sock.flush().is_err()
                                    {
                                        break;
                                    }
                                }
                                Err(_) => {
                                    let hdr = [1u8, 0, 0, 0, 0];
                                    if sock.write_all(&hdr).is_err() || sock.flush().is_err() {
                                        break;
                                    }
                                }
                            }
                        }
                    });
                }
            }
        });
    }
}
