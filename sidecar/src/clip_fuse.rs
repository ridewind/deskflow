use crate::file_hub::{ClipManifest, FileHub};
use fuser::{
    BackgroundSession, FileAttr, FileType, Filesystem, MountOption, ReplyAttr, ReplyData,
    ReplyDirectory, ReplyEntry, Request,
};
use std::collections::{HashMap, VecDeque};
use std::ffi::OsStr;
use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const TTL: Duration = Duration::from_secs(1);
const MAX_MOUNTED_CLIPS: usize = 3;

#[derive(Clone)]
struct FuseNode {
    ino: u64,
    parent: u64,
    name: String,
    is_dir: bool,
    size: u64,
    mtime: SystemTime,
    clip_id: u64,
    file_id: u32,
    children: HashMap<String, u64>,
}

struct FuseTree {
    nodes: HashMap<u64, FuseNode>,
    clip_order: VecDeque<(u64, u64)>, // (clip_id, dir_ino)
    next_ino: u64,
    uid: u32,
    gid: u32,
}

impl FuseTree {
    fn new() -> Self {
        let uid = unsafe { libc::geteuid() };
        let gid = unsafe { libc::getegid() };
        let mut nodes = HashMap::new();
        nodes.insert(
            1,
            FuseNode {
                ino: 1,
                parent: 1,
                name: String::new(),
                is_dir: true,
                size: 0,
                mtime: SystemTime::now(),
                clip_id: 0,
                file_id: 0,
                children: HashMap::new(),
            },
        );
        Self {
            nodes,
            clip_order: VecDeque::new(),
            next_ino: 2,
            uid,
            gid,
        }
    }

    fn alloc_ino(&mut self) -> u64 {
        let ino = self.next_ino;
        self.next_ino += 1;
        ino
    }

    fn remove_subtree(&mut self, ino: u64) {
        if let Some(node) = self.nodes.remove(&ino) {
            for (_, child_ino) in node.children {
                self.remove_subtree(child_ino);
            }
        }
    }

    /// Insert a remote clip manifest under `/<clip_id>/...` and return top-level relative paths
    /// (relative to mountpoint, e.g. `12345/report.pdf`).
    fn register_manifest(&mut self, manifest: &ClipManifest) -> Vec<String> {
        // If same clip_id already exists, evict it first
        if let Some(pos) = self
            .clip_order
            .iter()
            .position(|(cid, _)| *cid == manifest.clip_id)
        {
            let (cid, old_ino) = self.clip_order.remove(pos).unwrap();
            if let Some(root) = self.nodes.get_mut(&1) {
                root.children.remove(&cid.to_string());
            }
            self.remove_subtree(old_ino);
        }

        let clip_dir_name = manifest.clip_id.to_string();
        let clip_dir_ino = self.alloc_ino();
        let now = SystemTime::now();
        self.nodes.insert(
            clip_dir_ino,
            FuseNode {
                ino: clip_dir_ino,
                parent: 1,
                name: clip_dir_name.clone(),
                is_dir: true,
                size: 0,
                mtime: now,
                clip_id: manifest.clip_id,
                file_id: 0,
                children: HashMap::new(),
            },
        );
        if let Some(root) = self.nodes.get_mut(&1) {
            root.children.insert(clip_dir_name.clone(), clip_dir_ino);
            root.mtime = now;
        }

        let mut top_level_names: Vec<String> = Vec::new();
        let mut seen_top: HashMap<String, bool> = HashMap::new();

        for entry in &manifest.entries {
            let parts: Vec<&str> = entry
                .rel
                .split('/')
                .filter(|s| !s.is_empty() && *s != "." && *s != "..")
                .collect();
            if parts.is_empty() {
                continue;
            }
            if !seen_top.contains_key(parts[0]) {
                seen_top.insert(parts[0].to_string(), true);
                top_level_names.push(format!("{}/{}", clip_dir_name, parts[0]));
            }

            let mtime = if entry.mtime > 0 {
                UNIX_EPOCH + Duration::from_secs(entry.mtime as u64)
            } else {
                now
            };

            let mut parent_ino = clip_dir_ino;
            for (idx, part) in parts.iter().enumerate() {
                let is_last = idx + 1 == parts.len();
                let existing = self
                    .nodes
                    .get(&parent_ino)
                    .and_then(|p| p.children.get(*part).copied());

                if let Some(child_ino) = existing {
                    if is_last && !entry.is_dir {
                        if let Some(node) = self.nodes.get_mut(&child_ino) {
                            node.is_dir = false;
                            node.size = entry.size;
                            node.mtime = mtime;
                            node.file_id = entry.id;
                        }
                    }
                    parent_ino = child_ino;
                } else {
                    let new_ino = self.alloc_ino();
                    let node_is_dir = if is_last { entry.is_dir } else { true };
                    self.nodes.insert(
                        new_ino,
                        FuseNode {
                            ino: new_ino,
                            parent: parent_ino,
                            name: (*part).to_string(),
                            is_dir: node_is_dir,
                            size: if node_is_dir { 0 } else { entry.size },
                            mtime,
                            clip_id: manifest.clip_id,
                            file_id: if is_last { entry.id } else { 0 },
                            children: HashMap::new(),
                        },
                    );
                    if let Some(p) = self.nodes.get_mut(&parent_ino) {
                        p.children.insert((*part).to_string(), new_ino);
                    }
                    parent_ino = new_ino;
                }
            }
        }

        self.clip_order.push_back((manifest.clip_id, clip_dir_ino));
        while self.clip_order.len() > MAX_MOUNTED_CLIPS {
            if let Some((old_cid, old_ino)) = self.clip_order.pop_front() {
                if let Some(root) = self.nodes.get_mut(&1) {
                    root.children.remove(&old_cid.to_string());
                }
                self.remove_subtree(old_ino);
            }
        }

        top_level_names
    }

    fn attr_for(&self, node: &FuseNode) -> FileAttr {
        FileAttr {
            ino: node.ino,
            size: node.size,
            blocks: (node.size + 511) / 512,
            atime: node.mtime,
            mtime: node.mtime,
            ctime: node.mtime,
            crtime: node.mtime,
            kind: if node.is_dir {
                FileType::Directory
            } else {
                FileType::RegularFile
            },
            perm: if node.is_dir { 0o755 } else { 0o644 },
            nlink: if node.is_dir { 2 } else { 1 },
            uid: self.uid,
            gid: self.gid,
            rdev: 0,
            blksize: 65536,
            flags: 0,
        }
    }
}

struct DeskflowClipFs {
    tree: Arc<RwLock<FuseTree>>,
    hub: Arc<FileHub>,
}

impl Filesystem for DeskflowClipFs {
    fn lookup(&mut self, _req: &Request<'_>, parent: u64, name: &OsStr, reply: ReplyEntry) {
        let Some(name_str) = name.to_str() else {
            reply.error(libc::ENOENT);
            return;
        };
        let tree = self.tree.read().unwrap();
        let Some(parent_node) = tree.nodes.get(&parent) else {
            reply.error(libc::ENOENT);
            return;
        };
        let Some(&child_ino) = parent_node.children.get(name_str) else {
            reply.error(libc::ENOENT);
            return;
        };
        let Some(child) = tree.nodes.get(&child_ino) else {
            reply.error(libc::ENOENT);
            return;
        };
        reply.entry(&TTL, &tree.attr_for(child), 0);
    }

    fn getattr(&mut self, _req: &Request<'_>, ino: u64, _fh: Option<u64>, reply: ReplyAttr) {
        let tree = self.tree.read().unwrap();
        match tree.nodes.get(&ino) {
            Some(node) => reply.attr(&TTL, &tree.attr_for(node)),
            None => reply.error(libc::ENOENT),
        }
    }

    fn readdir(
        &mut self,
        _req: &Request<'_>,
        ino: u64,
        _fh: u64,
        offset: i64,
        mut reply: ReplyDirectory,
    ) {
        let tree = self.tree.read().unwrap();
        let Some(node) = tree.nodes.get(&ino) else {
            reply.error(libc::ENOENT);
            return;
        };
        if !node.is_dir {
            reply.error(libc::ENOTDIR);
            return;
        }

        let mut entries: Vec<(u64, FileType, String)> = Vec::with_capacity(node.children.len() + 2);
        entries.push((ino, FileType::Directory, ".".to_string()));
        entries.push((node.parent, FileType::Directory, "..".to_string()));

        let mut sorted_children: Vec<(&String, &u64)> = node.children.iter().collect();
        sorted_children.sort_by(|a, b| a.0.cmp(b.0));
        for (name, &child_ino) in sorted_children {
            if let Some(child) = tree.nodes.get(&child_ino) {
                let kind = if child.is_dir {
                    FileType::Directory
                } else {
                    FileType::RegularFile
                };
                entries.push((child_ino, kind, name.clone()));
            }
        }

        for (i, (e_ino, kind, name)) in entries.into_iter().enumerate().skip(offset as usize) {
            if reply.add(e_ino, (i + 1) as i64, kind, name) {
                break;
            }
        }
        reply.ok();
    }

    fn read(
        &mut self,
        _req: &Request<'_>,
        ino: u64,
        _fh: u64,
        offset: i64,
        size: u32,
        _flags: i32,
        _lock_owner: Option<u64>,
        reply: ReplyData,
    ) {
        if offset < 0 {
            reply.error(libc::EINVAL);
            return;
        }
        let (clip_id, file_id, file_size) = {
            let tree = self.tree.read().unwrap();
            let Some(node) = tree.nodes.get(&ino) else {
                reply.error(libc::ENOENT);
                return;
            };
            if node.is_dir {
                reply.error(libc::EISDIR);
                return;
            }
            (node.clip_id, node.file_id, node.size)
        };

        if (offset as u64) >= file_size {
            reply.data(&[]);
            return;
        }

        match self
            .hub
            .read_remote_range(clip_id, file_id, file_size, offset as u64, size as usize)
        {
            Ok(bytes) => reply.data(&bytes),
            Err(e) => {
                eprintln!("[clip-fuse] remote read error ino={ino} off={offset}: {e}");
                reply.error(libc::EIO);
            }
        }
    }
}

pub struct FuseClipManager {
    mountpoint: PathBuf,
    tree: Arc<RwLock<FuseTree>>,
    hub: Arc<FileHub>,
    session: Option<BackgroundSession>,
}

impl FuseClipManager {
    pub fn new(hub: Arc<FileHub>) -> Self {
        let uid = unsafe { libc::geteuid() };
        let mountpoint = PathBuf::from(format!("/tmp/deskflow-clip-{uid}"));
        Self {
            mountpoint,
            tree: Arc::new(RwLock::new(FuseTree::new())),
            hub,
            session: None,
        }
    }

    pub fn ensure_mounted(&mut self) -> Result<(), String> {
        if self.session.is_some() {
            return Ok(());
        }
        // Clean up any stale FUSE mount from a previous abrupt exit
        let mp_str = self.mountpoint.to_string_lossy().to_string();
        let _ = Command::new("fusermount3").args(["-uz", &mp_str]).output();
        let _ = Command::new("fusermount").args(["-uz", &mp_str]).output();

        fs::create_dir_all(&self.mountpoint)
            .map_err(|e| format!("failed to create mountpoint {}: {e}", self.mountpoint.display()))?;

        let fs = DeskflowClipFs {
            tree: self.tree.clone(),
            hub: self.hub.clone(),
        };
        let options = [
            MountOption::RO,
            MountOption::FSName("deskflow-clip".to_string()),
            MountOption::NoAtime,
        ];
        match fuser::spawn_mount2(fs, &self.mountpoint, &options) {
            Ok(session) => {
                eprintln!("[clip-fuse] mounted virtual clipboard FS at {}", self.mountpoint.display());
                self.session = Some(session);
                Ok(())
            }
            Err(e) => Err(format!(
                "failed to mount FUSE at {}: {e}",
                self.mountpoint.display()
            )),
        }
    }

    pub fn mount_remote_manifest(&mut self, manifest: &ClipManifest) -> Result<Vec<String>, String> {
        self.ensure_mounted()?;
        let rel_paths = self.tree.write().unwrap().register_manifest(manifest);
        let abs_paths = rel_paths
            .into_iter()
            .map(|r| self.mountpoint.join(r).to_string_lossy().to_string())
            .collect();
        Ok(abs_paths)
    }

    pub fn unmount(&mut self) {
        self.session = None;
        let mp_str = self.mountpoint.to_string_lossy().to_string();
        let _ = Command::new("fusermount3").args(["-uz", &mp_str]).output();
        let _ = Command::new("fusermount").args(["-uz", &mp_str]).output();
    }
}
