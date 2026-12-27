//! Pure-Rust 9P2000.L file server over `kwvsock` port 564, directly enforcing
//! `grapheme_runtime::PolicyGuard` (`fs.read:*` / `fs.write:*`) on every access.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::thread;

use grapheme_runtime::PolicyGuard;

use crate::vsock::{VsockHost, VsockStream};

pub const P9_PORT: u32 = 564;
const P9_VERSION: &str = "9P2000.L";
const MAX_MSIZE: u32 = 128 * 1024;

// 9P2000.L message types (reply = req + 1, except Rlerror = 7).
const RLERROR: u8 = 7;
const TSTATFS: u8 = 8;
const TLOPEN: u8 = 12;
const TLCREATE: u8 = 14;
const TGETATTR: u8 = 24;
const TSETATTR: u8 = 26;
const TREADDIR: u8 = 40;
const TFSYNC: u8 = 50;
const TMKDIR: u8 = 72;
const TRENAMEAT: u8 = 74;
const TUNLINKAT: u8 = 76;
const TVERSION: u8 = 100;
const TATTACH: u8 = 104;
const TFLUSH: u8 = 108;
const TWALK: u8 = 110;
const TREAD: u8 = 116;
const TWRITE: u8 = 118;
const TCLUNK: u8 = 120;
const TREMOVE: u8 = 122;

const QTDIR: u8 = 0x80;
const QTFILE: u8 = 0x00;
const DT_DIR: u8 = 4;
const DT_REG: u8 = 8;

const O_ACCMODE: u32 = 3;
const O_WRONLY: u32 = 1;
const O_RDWR: u32 = 2;
const O_TRUNC: u32 = 0o1000;
const AT_REMOVEDIR: u32 = 0x200;

const EPERM: u32 = 1;
const ENOENT: u32 = 2;
const EIO: u32 = 5;
const EBADF: u32 = 9;
const EACCES: u32 = 13;
const EEXIST: u32 = 17;
const ENOTDIR: u32 = 20;
const EISDIR: u32 = 21;
const EINVAL: u32 = 22;
const EROFS: u32 = 30;
const EOPNOTSUPP: u32 = 95;

const V9FS_MAGIC: u32 = 0x0102_1997;

#[derive(Debug, Clone)]
pub struct P9Export {
    pub name: String,
    pub guest_path: String,
    pub host_root: PathBuf,
    pub read_only: bool,
}

struct FidState {
    export_idx: usize,
    path: PathBuf,
    file: Option<File>,
}

pub fn start_p9_server(vsock: &Arc<VsockHost>, exports: Vec<P9Export>, policy: Arc<PolicyGuard>) {
    let rx = vsock.listen(P9_PORT);
    let exports = Arc::new(exports);
    thread::spawn(move || {
        while let Ok(stream) = rx.recv() {
            let exports_c = Arc::clone(&exports);
            let policy_c = Arc::clone(&policy);
            thread::spawn(move || {
                let _ = serve_connection(stream, &exports_c, &policy_c);
            });
        }
    });
}

fn serve_connection(
    stream: VsockStream,
    exports: &[P9Export],
    policy: &PolicyGuard,
) -> Result<(), String> {
    let mut msize = MAX_MSIZE;
    let mut fids: HashMap<u32, FidState> = HashMap::new();

    loop {
        let mut hdr = [0u8; 7];
        if !stream.read_exact(&mut hdr)? {
            return Ok(());
        }
        let size = u32::from_le_bytes(hdr[0..4].try_into().unwrap()) as usize;
        let mtype = hdr[4];
        let tag = u16::from_le_bytes([hdr[5], hdr[6]]);
        if size < 7 || size > (MAX_MSIZE as usize) * 2 {
            return Err(format!("invalid 9p message size {size}"));
        }
        let body_len = size - 7;
        let mut body = vec![0u8; body_len];
        if body_len > 0 && !stream.read_exact(&mut body)? {
            return Ok(());
        }

        let reply = handle_msg(mtype, &body, &mut msize, &mut fids, exports, policy);
        let (rep_type, rep_body) = match reply {
            Ok((t, b)) => (t, b),
            Err(errno) => (RLERROR, errno.to_le_bytes().to_vec()),
        };

        let total_len = (7 + rep_body.len()) as u32;
        let mut out = Vec::with_capacity(total_len as usize);
        out.extend_from_slice(&total_len.to_le_bytes());
        out.push(rep_type);
        out.extend_from_slice(&tag.to_le_bytes());
        out.extend_from_slice(&rep_body);
        stream.write_all(&out)?;
    }
}

fn handle_msg(
    mtype: u8,
    body: &[u8],
    msize: &mut u32,
    fids: &mut HashMap<u32, FidState>,
    exports: &[P9Export],
    policy: &PolicyGuard,
) -> Result<(u8, Vec<u8>), u32> {
    let mut rd = Reader::new(body);
    match mtype {
        TVERSION => {
            let req_msize = rd.u32()?;
            let _ver = rd.str()?;
            *msize = req_msize.min(MAX_MSIZE).max(4096);
            let mut out = Writer::new();
            out.u32(*msize);
            out.str(P9_VERSION);
            Ok((TVERSION + 1, out.buf))
        }
        TATTACH => {
            let fid = rd.u32()?;
            let _afid = rd.u32()?;
            let _uname = rd.str()?;
            let aname = rd.str()?;
            let (idx, exp) = exports
                .iter()
                .enumerate()
                .find(|(_, e)| e.name == aname)
                .ok_or(ENOENT)?;
            let root = fs::canonicalize(&exp.host_root).map_err(io_errno)?;
            policy.check_fs_read(&root).map_err(|_| EACCES)?;
            let qid = qid_for_path(&root)?;
            fids.insert(
                fid,
                FidState {
                    export_idx: idx,
                    path: root,
                    file: None,
                },
            );
            let mut out = Writer::new();
            out.qid(&qid);
            Ok((TATTACH + 1, out.buf))
        }
        TWALK => {
            let fid = rd.u32()?;
            let newfid = rd.u32()?;
            let nwname = rd.u16()? as usize;
            let (export_idx, base_path) = {
                let st = fids.get(&fid).ok_or(EBADF)?;
                (st.export_idx, st.path.clone())
            };
            let exp = &exports[export_idx];
            let root = fs::canonicalize(&exp.host_root).map_err(io_errno)?;

            let mut cur = base_path;
            let mut qids = Vec::with_capacity(nwname);
            for _ in 0..nwname {
                let name = rd.str()?;
                if name.is_empty() || name.contains('/') {
                    if qids.is_empty() {
                        return Err(ENOENT);
                    }
                    break;
                }
                let next = if name == "." {
                    cur.clone()
                } else if name == ".." {
                    cur.parent()
                        .filter(|p| p.starts_with(&root))
                        .map(Path::to_path_buf)
                        .unwrap_or_else(|| root.clone())
                } else {
                    cur.join(name)
                };
                match fs::canonicalize(&next) {
                    Ok(canon) if canon.starts_with(&root) => {
                        if policy.check_fs_read(&canon).is_err() {
                            if qids.is_empty() {
                                return Err(EACCES);
                            }
                            break;
                        }
                        let q = qid_for_path(&canon)?;
                        qids.push(q);
                        cur = canon;
                    }
                    _ => {
                        if qids.is_empty() {
                            return Err(ENOENT);
                        }
                        break;
                    }
                }
            }
            if qids.len() == nwname {
                fids.insert(
                    newfid,
                    FidState {
                        export_idx,
                        path: cur,
                        file: None,
                    },
                );
            }
            let mut out = Writer::new();
            out.u16(qids.len() as u16);
            for q in &qids {
                out.qid(q);
            }
            Ok((TWALK + 1, out.buf))
        }
        TGETATTR => {
            let fid = rd.u32()?;
            let req_mask = rd.u64()?;
            let path = fids.get(&fid).ok_or(EBADF)?.path.clone();
            let meta = fs::metadata(&path).map_err(io_errno)?;
            let qid = qid_from_meta(&path, &meta);
            let mut out = Writer::new();
            out.u64(req_mask & 0x7ff);
            out.qid(&qid);
            let mode: u32 = if meta.is_dir() { 0o040_755 } else { 0o100_644 };
            out.u32(mode);
            out.u32(1000); // uid
            out.u32(1000); // gid
            out.u64(1); // nlink
            out.u64(0); // rdev
            out.u64(meta.len());
            out.u64(4096); // blksize
            out.u64(meta.len().div_ceil(512)); // blocks
            let mtime_sec = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0);
            for _ in 0..3 {
                out.u64(mtime_sec);
                out.u64(0);
            }
            // btime_sec, btime_nsec, gen, data_version (4 u64 fields)
            for _ in 0..4 {
                out.u64(0);
            }
            Ok((TGETATTR + 1, out.buf))
        }
        TSETATTR => {
            let fid = rd.u32()?;
            let valid = rd.u32()?;
            let _mode = rd.u32()?;
            let _uid = rd.u32()?;
            let _gid = rd.u32()?;
            let size = rd.u64()?;
            let st = fids.get(&fid).ok_or(EBADF)?;
            let exp = &exports[st.export_idx];
            if exp.read_only {
                return Err(EROFS);
            }
            policy.check_fs_write(&st.path).map_err(|_| EACCES)?;
            if (valid & 0x0008) != 0 {
                // P9_SETATTR_SIZE
                let f = OpenOptions::new()
                    .write(true)
                    .open(&st.path)
                    .map_err(io_errno)?;
                f.set_len(size).map_err(io_errno)?;
            }
            Ok((TSETATTR + 1, Vec::new()))
        }
        TLOPEN => {
            let fid = rd.u32()?;
            let flags = rd.u32()?;
            let st = fids.get_mut(&fid).ok_or(EBADF)?;
            let exp = &exports[st.export_idx];
            let acc = flags & O_ACCMODE;
            let want_write = acc == O_WRONLY || acc == O_RDWR || (flags & O_TRUNC) != 0;
            if want_write {
                if exp.read_only {
                    return Err(EROFS);
                }
                policy.check_fs_write(&st.path).map_err(|_| EACCES)?;
            } else {
                policy.check_fs_read(&st.path).map_err(|_| EACCES)?;
            }
            let meta = fs::metadata(&st.path).map_err(io_errno)?;
            let qid = qid_from_meta(&st.path, &meta);
            if !meta.is_dir() {
                let f = OpenOptions::new()
                    .read(acc != O_WRONLY)
                    .write(want_write)
                    .truncate((flags & O_TRUNC) != 0)
                    .open(&st.path)
                    .map_err(io_errno)?;
                st.file = Some(f);
            }
            let mut out = Writer::new();
            out.qid(&qid);
            out.u32((*msize).saturating_sub(24));
            Ok((TLOPEN + 1, out.buf))
        }
        TLCREATE => {
            let fid = rd.u32()?;
            let name = rd.str()?;
            let flags = rd.u32()?;
            let _mode = rd.u32()?;
            let _gid = rd.u32()?;
            let st = fids.get_mut(&fid).ok_or(EBADF)?;
            let exp = &exports[st.export_idx];
            if exp.read_only {
                return Err(EROFS);
            }
            validate_child_name(&name)?;
            let target = st.path.join(&name);
            policy.check_fs_write(&target).map_err(|_| EACCES)?;
            let f = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate((flags & O_TRUNC) != 0)
                .open(&target)
                .map_err(io_errno)?;
            let qid = qid_for_path(&target)?;
            st.path = target;
            st.file = Some(f);
            let mut out = Writer::new();
            out.qid(&qid);
            out.u32((*msize).saturating_sub(24));
            Ok((TLCREATE + 1, out.buf))
        }
        TREAD => {
            let fid = rd.u32()?;
            let offset = rd.u64()?;
            let count = rd.u32()?.min((*msize).saturating_sub(24)) as usize;
            let st = fids.get(&fid).ok_or(EBADF)?;
            let file = st.file.as_ref().ok_or(EISDIR)?;
            let mut buf = vec![0u8; count];
            let n = read_at_partial(file, offset, &mut buf).map_err(io_errno)?;
            buf.truncate(n);
            let mut out = Writer::new();
            out.u32(buf.len() as u32);
            out.buf.extend_from_slice(&buf);
            Ok((TREAD + 1, out.buf))
        }
        TWRITE => {
            let fid = rd.u32()?;
            let offset = rd.u64()?;
            let count = rd.u32()? as usize;
            let data = rd.bytes(count)?;
            let st = fids.get(&fid).ok_or(EBADF)?;
            let exp = &exports[st.export_idx];
            if exp.read_only {
                return Err(EROFS);
            }
            let file = st.file.as_ref().ok_or(EISDIR)?;
            let n = write_at_partial(file, offset, data).map_err(io_errno)?;
            let mut out = Writer::new();
            out.u32(n as u32);
            Ok((TWRITE + 1, out.buf))
        }
        TREADDIR => {
            let fid = rd.u32()?;
            let offset = rd.u64()? as usize;
            let count = rd.u32()?.min((*msize).saturating_sub(24)) as usize;
            let st = fids.get(&fid).ok_or(EBADF)?;
            let mut entries: Vec<(String, PathBuf, bool)> = Vec::new();
            entries.push((".".to_string(), st.path.clone(), true));
            entries.push(("..".to_string(), st.path.clone(), true));
            let mut children: Vec<(String, PathBuf, bool)> = Vec::new();
            for item in fs::read_dir(&st.path).map_err(io_errno)? {
                let Ok(ent) = item else { continue };
                let Some(name) = ent.file_name().to_str().map(str::to_string) else {
                    continue;
                };
                let p = ent.path();
                let is_dir = ent.file_type().map(|t| t.is_dir()).unwrap_or(false);
                children.push((name, p, is_dir));
            }
            children.sort_by(|a, b| a.0.cmp(&b.0));
            entries.extend(children);

            let mut data = Writer::new();
            for (idx, (name, path, is_dir)) in entries.iter().enumerate().skip(offset) {
                let entry_len = 13 + 8 + 1 + 2 + name.len();
                if data.buf.len() + entry_len > count {
                    break;
                }
                let qid = qid_for_path(path).unwrap_or(Qid {
                    qtype: if *is_dir { QTDIR } else { QTFILE },
                    version: 0,
                    path: hash_path(path),
                });
                data.qid(&qid);
                data.u64((idx + 1) as u64);
                data.u8(if *is_dir { DT_DIR } else { DT_REG });
                data.str(name);
            }
            let mut out = Writer::new();
            out.u32(data.buf.len() as u32);
            out.buf.extend_from_slice(&data.buf);
            Ok((TREADDIR + 1, out.buf))
        }
        TMKDIR => {
            let fid = rd.u32()?;
            let name = rd.str()?;
            let st = fids.get(&fid).ok_or(EBADF)?;
            let exp = &exports[st.export_idx];
            if exp.read_only {
                return Err(EROFS);
            }
            validate_child_name(&name)?;
            let target = st.path.join(&name);
            policy.check_fs_write(&target).map_err(|_| EACCES)?;
            fs::create_dir(&target).map_err(io_errno)?;
            let qid = qid_for_path(&target)?;
            let mut out = Writer::new();
            out.qid(&qid);
            Ok((TMKDIR + 1, out.buf))
        }
        TUNLINKAT => {
            let fid = rd.u32()?;
            let name = rd.str()?;
            let flags = rd.u32()?;
            let st = fids.get(&fid).ok_or(EBADF)?;
            let exp = &exports[st.export_idx];
            if exp.read_only {
                return Err(EROFS);
            }
            validate_child_name(&name)?;
            let target = st.path.join(&name);
            policy.check_fs_write(&target).map_err(|_| EACCES)?;
            if (flags & AT_REMOVEDIR) != 0 {
                fs::remove_dir(&target).map_err(io_errno)?;
            } else {
                fs::remove_file(&target).map_err(io_errno)?;
            }
            Ok((TUNLINKAT + 1, Vec::new()))
        }
        TREMOVE => {
            let fid = rd.u32()?;
            let Some(st) = fids.remove(&fid) else {
                return Err(EBADF);
            };
            let exp = &exports[st.export_idx];
            if exp.read_only {
                return Err(EROFS);
            }
            policy.check_fs_write(&st.path).map_err(|_| EACCES)?;
            if st.path.is_dir() {
                fs::remove_dir(&st.path).map_err(io_errno)?;
            } else {
                fs::remove_file(&st.path).map_err(io_errno)?;
            }
            Ok((TREMOVE + 1, Vec::new()))
        }
        TRENAMEAT => {
            let olddir = rd.u32()?;
            let oldname = rd.str()?;
            let newdir = rd.u32()?;
            let newname = rd.str()?;
            let old_st = fids.get(&olddir).ok_or(EBADF)?;
            let new_st = fids.get(&newdir).ok_or(EBADF)?;
            if exports[old_st.export_idx].read_only || exports[new_st.export_idx].read_only {
                return Err(EROFS);
            }
            validate_child_name(&oldname)?;
            validate_child_name(&newname)?;
            let src = old_st.path.join(&oldname);
            let dst = new_st.path.join(&newname);
            policy.check_fs_write(&src).map_err(|_| EACCES)?;
            policy.check_fs_write(&dst).map_err(|_| EACCES)?;
            fs::rename(&src, &dst).map_err(io_errno)?;
            Ok((TRENAMEAT + 1, Vec::new()))
        }
        TSTATFS => {
            let mut out = Writer::new();
            out.u32(V9FS_MAGIC);
            out.u32(4096); // bsize
            out.u64(1024 * 1024); // blocks
            out.u64(512 * 1024); // bfree
            out.u64(512 * 1024); // bavail
            out.u64(100_000); // files
            out.u64(50_000); // ffree
            out.u64(0); // fsid
            out.u32(255); // namelen
            Ok((TSTATFS + 1, out.buf))
        }
        TFSYNC => {
            let fid = rd.u32()?;
            if let Some(st) = fids.get(&fid)
                && let Some(file) = st.file.as_ref()
            {
                let _ = file.sync_data();
            }
            Ok((TFSYNC + 1, Vec::new()))
        }
        TFLUSH => Ok((TFLUSH + 1, Vec::new())),
        TCLUNK => {
            let fid = rd.u32()?;
            fids.remove(&fid);
            Ok((TCLUNK + 1, Vec::new()))
        }
        _ => Err(EOPNOTSUPP),
    }
}

fn validate_child_name(name: &str) -> Result<(), u32> {
    if name.is_empty() || name == "." || name == ".." || name.contains('/') || name.contains('\0') {
        return Err(EINVAL);
    }
    let mut comps = Path::new(name).components();
    match (comps.next(), comps.next()) {
        (Some(Component::Normal(_)), None) => Ok(()),
        _ => Err(EINVAL),
    }
}

fn read_at_partial(file: &File, offset: u64, dst: &mut [u8]) -> std::io::Result<usize> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileExt;
        file.read_at(dst, offset)
    }
    #[cfg(not(unix))]
    {
        use std::io::{Read, Seek, SeekFrom};
        let mut f = file.try_clone()?;
        f.seek(SeekFrom::Start(offset))?;
        f.read(dst)
    }
}

fn write_at_partial(file: &File, offset: u64, src: &[u8]) -> std::io::Result<usize> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileExt;
        file.write_at(src, offset)
    }
    #[cfg(not(unix))]
    {
        use std::io::{Seek, SeekFrom, Write};
        let mut f = file.try_clone()?;
        f.seek(SeekFrom::Start(offset))?;
        f.write(src)
    }
}

struct Qid {
    qtype: u8,
    version: u32,
    path: u64,
}

fn qid_for_path(p: &Path) -> Result<Qid, u32> {
    let meta = fs::metadata(p).map_err(io_errno)?;
    Ok(qid_from_meta(p, &meta))
}

fn qid_from_meta(p: &Path, meta: &fs::Metadata) -> Qid {
    let qtype = if meta.is_dir() { QTDIR } else { QTFILE };
    let version = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as u32)
        .unwrap_or(0);
    Qid {
        qtype,
        version,
        path: hash_path(p),
    }
}

fn hash_path(p: &Path) -> u64 {
    // FNV-1a 64-bit hash for stable inode numbers.
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in p.to_string_lossy().as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

fn io_errno(err: std::io::Error) -> u32 {
    match err.kind() {
        std::io::ErrorKind::NotFound => ENOENT,
        std::io::ErrorKind::PermissionDenied => EACCES,
        std::io::ErrorKind::AlreadyExists => EEXIST,
        std::io::ErrorKind::NotADirectory => ENOTDIR,
        std::io::ErrorKind::IsADirectory => EISDIR,
        std::io::ErrorKind::InvalidInput => EINVAL,
        _ => err.raw_os_error().map(|c| c as u32).unwrap_or(EIO),
    }
}

struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }
    fn bytes(&mut self, n: usize) -> Result<&'a [u8], u32> {
        if self.pos + n > self.buf.len() {
            return Err(EINVAL);
        }
        let s = &self.buf[self.pos..self.pos + n];
        self.pos += n;
        Ok(s)
    }
    fn u16(&mut self) -> Result<u16, u32> {
        Ok(u16::from_le_bytes(self.bytes(2)?.try_into().unwrap()))
    }
    fn u32(&mut self) -> Result<u32, u32> {
        Ok(u32::from_le_bytes(self.bytes(4)?.try_into().unwrap()))
    }
    fn u64(&mut self) -> Result<u64, u32> {
        Ok(u64::from_le_bytes(self.bytes(8)?.try_into().unwrap()))
    }
    fn str(&mut self) -> Result<String, u32> {
        let len = self.u16()? as usize;
        let b = self.bytes(len)?;
        std::str::from_utf8(b)
            .map(str::to_string)
            .map_err(|_| EPERM)
    }
}

struct Writer {
    buf: Vec<u8>,
}

impl Writer {
    fn new() -> Self {
        Self { buf: Vec::new() }
    }
    fn u8(&mut self, v: u8) {
        self.buf.push(v);
    }
    fn u16(&mut self, v: u16) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }
    fn u32(&mut self, v: u32) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }
    fn u64(&mut self, v: u64) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }
    fn str(&mut self, s: &str) {
        self.u16(s.len() as u16);
        self.buf.extend_from_slice(s.as_bytes());
    }
    fn qid(&mut self, q: &Qid) {
        self.u8(q.qtype);
        self.u32(q.version);
        self.u64(q.path);
    }
}
