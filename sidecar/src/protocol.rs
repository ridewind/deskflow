use serde::{Deserialize, Serialize};
use std::io::{self, Read, Write};

pub const DEFAULT_SERVER_CONTROL_ADDR: &str = "127.0.0.1:24810";
pub const DEFAULT_SERVER_STREAM_ADDR: &str = "0.0.0.0:24820";
pub const DEFAULT_CLIENT_CONTROL_ADDR: &str = "127.0.0.1:24811";

pub const FRAME_MAGIC: [u8; 4] = *b"DFRM";
pub const FRAME_FLAG_KEYFRAME: u16 = 0x0001;
pub const FRAME_FLAG_CLOSED: u16 = 0x0002;
pub const FRAME_FLAG_MINIMIZED: u16 = 0x0004;
pub const FRAME_FLAG_MAXIMIZED: u16 = 0x0008;
pub const TILE_SIZE: usize = 64;

#[derive(Debug, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum ServerControlRequest {
    StartStream {
        #[serde(rename = "transferId")]
        transfer_id: u32,
        hwnd: u64,
        x: i32,
        y: i32,
        w: u32,
        h: u32,
        #[serde(default = "default_dpi")]
        dpi: u32,
    },
    StopStream {
        #[serde(rename = "transferId")]
        transfer_id: u32,
    },
    ClipExportFiles {
        paths: Vec<String>,
    },
    ClipReadAndExportFiles,
}

#[derive(Debug, Serialize)]
pub struct ServerControlResponse {
    pub ok: bool,
    #[serde(rename = "transferId")]
    pub transfer_id: u32,
    #[serde(rename = "streamPort", skip_serializing_if = "Option::is_none")]
    pub stream_port: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum ClientControlRequest {
    OpenWindow {
        #[serde(rename = "transferId")]
        transfer_id: u32,
        host: String,
        port: u16,
        title: String,
        w: u32,
        h: u32,
        #[serde(rename = "entryX", default)]
        entry_x: i32,
        #[serde(rename = "entryY", default)]
        entry_y: i32,
    },
    CloseWindow {
        #[serde(rename = "transferId")]
        transfer_id: u32,
    },
    RestoreAll,
    FileHubConnect {
        host: String,
        #[serde(default = "default_file_hub_port")]
        port: u16,
    },
    ClipExportFiles {
        paths: Vec<String>,
    },
    ClipMountRemote {
        manifest: crate::file_hub::ClipManifest,
    },
    Ping,
    Shutdown,
}

fn default_file_hub_port() -> u16 {
    crate::file_hub::DEFAULT_FILE_HUB_PORT
}

#[derive(Debug, Serialize, Clone)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum ClientInputEvent {
    MouseMove {
        #[serde(rename = "transferId")]
        transfer_id: u32,
        x: i32,
        y: i32,
    },
    MouseButton {
        #[serde(rename = "transferId")]
        transfer_id: u32,
        button: u8,
        down: bool,
        x: i32,
        y: i32,
    },
    MouseWheel {
        #[serde(rename = "transferId")]
        transfer_id: u32,
        dx: i32,
        dy: i32,
        x: i32,
        y: i32,
    },
    Key {
        #[serde(rename = "transferId")]
        transfer_id: u32,
        vk: u16,
        down: bool,
    },
    Text {
        #[serde(rename = "transferId")]
        transfer_id: u32,
        text: String,
    },
    Resize {
        #[serde(rename = "transferId")]
        transfer_id: u32,
        w: u32,
        h: u32,
    },
    Unminimize {
        #[serde(rename = "transferId")]
        transfer_id: u32,
    },
    RestoreWindow {
        #[serde(rename = "transferId")]
        transfer_id: u32,
    },
    WindowClosed {
        #[serde(rename = "transferId")]
        transfer_id: u32,
    },
}

fn default_dpi() -> u32 {
    96
}

pub struct DirtyTile {
    pub tx: u16,
    pub ty: u16,
    pub tw: u16,
    pub th: u16,
    pub compressed_bgra: Vec<u8>,
}

pub fn write_frame<W: Write>(
    writer: &mut W,
    width: u16,
    height: u16,
    flags: u16,
    tiles: &[DirtyTile],
) -> io::Result<()> {
    let mut header = [0u8; 12];
    header[0..4].copy_from_slice(&FRAME_MAGIC);
    header[4..6].copy_from_slice(&width.to_le_bytes());
    header[6..8].copy_from_slice(&height.to_le_bytes());
    header[8..10].copy_from_slice(&(tiles.len() as u16).to_le_bytes());
    header[10..12].copy_from_slice(&flags.to_le_bytes());
    writer.write_all(&header)?;

    for tile in tiles {
        let mut tile_hdr = [0u8; 12];
        tile_hdr[0..2].copy_from_slice(&tile.tx.to_le_bytes());
        tile_hdr[2..4].copy_from_slice(&tile.ty.to_le_bytes());
        tile_hdr[4..6].copy_from_slice(&tile.tw.to_le_bytes());
        tile_hdr[6..8].copy_from_slice(&tile.th.to_le_bytes());
        tile_hdr[8..12].copy_from_slice(&(tile.compressed_bgra.len() as u32).to_le_bytes());
        writer.write_all(&tile_hdr)?;
        writer.write_all(&tile.compressed_bgra)?;
    }

    writer.flush()
}

pub struct DecodedFrame {
    pub width: u16,
    pub height: u16,
    pub flags: u16,
    pub tiles: Vec<(u16, u16, u16, u16, Vec<u8>)>,
}

pub fn read_frame<R: Read>(reader: &mut R) -> io::Result<DecodedFrame> {
    let mut header = [0u8; 12];
    reader.read_exact(&mut header)?;
    if header[0..4] != FRAME_MAGIC {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid frame magic"));
    }

    let width = u16::from_le_bytes([header[4], header[5]]);
    let height = u16::from_le_bytes([header[6], header[7]]);
    let tile_count = u16::from_le_bytes([header[8], header[9]]) as usize;
    let flags = u16::from_le_bytes([header[10], header[11]]);
    let mut tiles = Vec::with_capacity(tile_count);

    for _ in 0..tile_count {
        let mut tile_hdr = [0u8; 12];
        reader.read_exact(&mut tile_hdr)?;
        let tx = u16::from_le_bytes([tile_hdr[0], tile_hdr[1]]);
        let ty = u16::from_le_bytes([tile_hdr[2], tile_hdr[3]]);
        let tw = u16::from_le_bytes([tile_hdr[4], tile_hdr[5]]);
        let th = u16::from_le_bytes([tile_hdr[6], tile_hdr[7]]);
        let comp_len = u32::from_le_bytes([tile_hdr[8], tile_hdr[9], tile_hdr[10], tile_hdr[11]]) as usize;

        let mut comp = vec![0u8; comp_len];
        reader.read_exact(&mut comp)?;
        let raw_len = (tw as usize) * (th as usize) * 4;
        let bgra = lz4_flex::decompress(&comp, raw_len)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("lz4 decode failed: {e}")))?;
        tiles.push((tx, ty, tw, th, bgra));
    }

    Ok(DecodedFrame {
        width,
        height,
        flags,
        tiles,
    })
}
