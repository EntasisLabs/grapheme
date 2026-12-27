//! `kwblk` block device host (drivers/block/kwblk.c) for `unkernel.wasm`.
//!
//! Serves read-only distro images (`alpine.erofs`, `debian.erofs`) and read-write
//! ext4 data disks synchronously via `pread` / `pwrite`, with strict checked
//! guest-memory and scatter-gather bounds validation.

use std::fs::{File, OpenOptions};
use std::path::Path;

const OP_READ: u32 = 0;
const OP_WRITE: u32 = 1;
const OP_FLUSH: u32 = 2;
const OP_DISCARD: u32 = 3;
const OP_WRITE_ZEROES: u32 = 4;

const F_RO: u32 = 1;
const F_FLUSH: u32 = 2;

const EIO: i32 = 5;
const ENODEV: i32 = 19;
const EINVAL: i32 = 22;
const EROFS: i32 = 30;
const EOPNOTSUPP: i32 = 95;

const REQ_SEGS: usize = 32;
const MAX_SEGS: usize = 256;

pub struct BlockDisk {
    file: File,
    pub size: u64,
    pub read_only: bool,
    pub block_size: u32,
}

impl BlockDisk {
    pub fn open(path: &Path, read_only: bool) -> Result<Self, String> {
        let mut opts = OpenOptions::new();
        opts.read(true).write(!read_only);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.custom_flags(libc::O_NOFOLLOW);
        }
        let file = opts
            .open(path)
            .map_err(|e| format!("open disk '{}': {e}", path.display()))?;
        let meta = file
            .metadata()
            .map_err(|e| format!("stat disk '{}': {e}", path.display()))?;
        if !meta.is_file() {
            return Err(format!("disk '{}' must be a regular file", path.display()));
        }
        Ok(Self {
            file,
            size: meta.len(),
            read_only,
            block_size: 512,
        })
    }

    fn read_at(&self, offset: u64, dst: &mut [u8]) -> std::io::Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::FileExt;
            self.file.read_exact_at(dst, offset)
        }
        #[cfg(not(unix))]
        {
            use std::io::{Read, Seek, SeekFrom};
            let mut f = self.file.try_clone()?;
            f.seek(SeekFrom::Start(offset))?;
            f.read_exact(dst)
        }
    }

    fn write_at(&self, offset: u64, src: &[u8]) -> std::io::Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::FileExt;
            self.file.write_all_at(src, offset)
        }
        #[cfg(not(unix))]
        {
            use std::io::{Seek, SeekFrom, Write};
            let mut f = self.file.try_clone()?;
            f.seek(SeekFrom::Start(offset))?;
            f.write_all(src)
        }
    }

    fn flush(&self) -> std::io::Result<()> {
        self.file.sync_data()
    }
}

#[derive(Default)]
pub struct BlockHost {
    disks: Vec<BlockDisk>,
}

impl BlockHost {
    pub fn new(disks: Vec<BlockDisk>) -> Self {
        Self { disks }
    }

    pub fn info(&self, dev: u32, mem: &mut [u8], info_ptr: u64) -> i32 {
        let Some(disk) = self.disks.get(dev as usize) else {
            return -ENODEV;
        };
        let Ok(ptr) = usize::try_from(info_ptr) else {
            return -EINVAL;
        };
        let Some(dst) = ptr.checked_add(16).and_then(|end| mem.get_mut(ptr..end)) else {
            return -EIO;
        };
        let mut flags = F_FLUSH;
        if disk.read_only {
            flags |= F_RO;
        }
        dst[0..8].copy_from_slice(&disk.size.to_le_bytes());
        dst[8..12].copy_from_slice(&flags.to_le_bytes());
        dst[12..16].copy_from_slice(&disk.block_size.to_le_bytes());
        0
    }

    pub fn submit(&self, mem: &mut [u8], req_ptr: u64) -> i32 {
        let Ok(req_p) = usize::try_from(req_ptr) else {
            return -EINVAL;
        };
        let Some(hdr) = req_p
            .checked_add(REQ_SEGS)
            .and_then(|end| mem.get(req_p..end))
        else {
            return -EIO;
        };
        let dev = u32::from_le_bytes(hdr[0..4].try_into().unwrap());
        let op = u32::from_le_bytes(hdr[4..8].try_into().unwrap());
        let sector = u64::from_le_bytes(hdr[8..16].try_into().unwrap());
        let bytes = u64::from_le_bytes(hdr[16..24].try_into().unwrap());
        let nseg = u32::from_le_bytes(hdr[24..28].try_into().unwrap()) as usize;

        let Some(disk) = self.disks.get(dev as usize) else {
            return -ENODEV;
        };
        let Some(off) = sector.checked_mul(512) else {
            return -EIO;
        };
        if op != OP_FLUSH {
            let Some(end_off) = off.checked_add(bytes) else {
                return -EIO;
            };
            if end_off > disk.size {
                return -EIO;
            }
        }

        match op {
            OP_READ | OP_WRITE => {
                if op == OP_WRITE && disk.read_only {
                    return -EROFS;
                }
                if nseg > MAX_SEGS {
                    return -EINVAL;
                }
                // Pre-validate every scatter-gather segment (bounds + total byte count) before I/O.
                let mut segs = Vec::with_capacity(nseg);
                let mut total_seg_bytes = 0u64;
                for i in 0..nseg {
                    let Some(seg_off) = i
                        .checked_mul(16)
                        .and_then(|o| req_p.checked_add(REQ_SEGS + o))
                    else {
                        return -EIO;
                    };
                    let Some(seg_bytes) = seg_off.checked_add(16).and_then(|e| mem.get(seg_off..e))
                    else {
                        return -EIO;
                    };
                    let addr_u64 = u64::from_le_bytes(seg_bytes[0..8].try_into().unwrap());
                    let len_u64 = u64::from_le_bytes(seg_bytes[8..16].try_into().unwrap());
                    let (Ok(addr), Ok(len)) = (usize::try_from(addr_u64), usize::try_from(len_u64))
                    else {
                        return -EIO;
                    };
                    if addr.checked_add(len).is_none_or(|end| end > mem.len()) {
                        return -EIO;
                    }
                    total_seg_bytes = match total_seg_bytes.checked_add(len_u64) {
                        Some(t) => t,
                        None => return -EIO,
                    };
                    segs.push((addr, len));
                }
                if total_seg_bytes != bytes
                    || off
                        .checked_add(total_seg_bytes)
                        .is_none_or(|e| e > disk.size)
                {
                    return -EIO;
                }

                let mut cur_off = off;
                for (addr, len) in segs {
                    let res = if op == OP_READ {
                        disk.read_at(cur_off, &mut mem[addr..addr + len])
                    } else {
                        disk.write_at(cur_off, &mem[addr..addr + len])
                    };
                    if res.is_err() {
                        return -EIO;
                    }
                    cur_off += len as u64;
                }
                0
            }
            OP_FLUSH => {
                if disk.read_only {
                    return 0;
                }
                if disk.flush().is_err() { -EIO } else { 0 }
            }
            OP_DISCARD | OP_WRITE_ZEROES => -EOPNOTSUPP,
            _ => -EOPNOTSUPP,
        }
    }
}
