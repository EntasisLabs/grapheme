//! `kwblk` block device host (drivers/block/kwblk.c) for `unkernel.wasm`.
//!
//! Serves read-only distro images (`alpine.erofs`, `debian.erofs`) and read-write
//! ext4 data disks synchronously via `pread` / `pwrite`.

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
const EROFS: i32 = 30;
const EOPNOTSUPP: i32 = 95;

const REQ_SEGS: usize = 32;

pub struct BlockDisk {
    file: File,
    pub size: u64,
    pub read_only: bool,
    pub block_size: u32,
}

impl BlockDisk {
    pub fn open(path: &Path, read_only: bool) -> Result<Self, String> {
        let file = OpenOptions::new()
            .read(true)
            .write(!read_only)
            .open(path)
            .map_err(|e| format!("open disk '{}': {e}", path.display()))?;
        let meta = file
            .metadata()
            .map_err(|e| format!("stat disk '{}': {e}", path.display()))?;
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

    pub fn info(&self, dev: u32, mem: &mut [u8], info_ptr: usize) -> i32 {
        let Some(disk) = self.disks.get(dev as usize) else {
            return -ENODEV;
        };
        if info_ptr + 16 > mem.len() {
            return -EIO;
        }
        let mut flags = F_FLUSH;
        if disk.read_only {
            flags |= F_RO;
        }
        mem[info_ptr..info_ptr + 8].copy_from_slice(&disk.size.to_le_bytes());
        mem[info_ptr + 8..info_ptr + 12].copy_from_slice(&flags.to_le_bytes());
        mem[info_ptr + 12..info_ptr + 16].copy_from_slice(&disk.block_size.to_le_bytes());
        0
    }

    pub fn submit(&self, mem: &mut [u8], req_ptr: usize) -> i32 {
        if req_ptr + REQ_SEGS > mem.len() {
            return -EIO;
        }
        let dev = u32::from_le_bytes(mem[req_ptr..req_ptr + 4].try_into().unwrap());
        let op = u32::from_le_bytes(mem[req_ptr + 4..req_ptr + 8].try_into().unwrap());
        let sector = u64::from_le_bytes(mem[req_ptr + 8..req_ptr + 16].try_into().unwrap());
        let bytes = u64::from_le_bytes(mem[req_ptr + 16..req_ptr + 24].try_into().unwrap());
        let nseg = u32::from_le_bytes(mem[req_ptr + 24..req_ptr + 28].try_into().unwrap()) as usize;

        let Some(disk) = self.disks.get(dev as usize) else {
            return -ENODEV;
        };
        let off = sector.saturating_mul(512);
        if op != OP_FLUSH && off.saturating_add(bytes) > disk.size {
            return -EIO;
        }

        match op {
            OP_READ => {
                let mut cur_off = off;
                for i in 0..nseg {
                    let seg_p = req_ptr + REQ_SEGS + 16 * i;
                    if seg_p + 16 > mem.len() {
                        return -EIO;
                    }
                    let addr =
                        u64::from_le_bytes(mem[seg_p..seg_p + 8].try_into().unwrap()) as usize;
                    let len =
                        u64::from_le_bytes(mem[seg_p + 8..seg_p + 16].try_into().unwrap()) as usize;
                    if addr.saturating_add(len) > mem.len() {
                        return -EIO;
                    }
                    if disk.read_at(cur_off, &mut mem[addr..addr + len]).is_err() {
                        return -EIO;
                    }
                    cur_off += len as u64;
                }
                0
            }
            OP_WRITE => {
                if disk.read_only {
                    return -EROFS;
                }
                let mut cur_off = off;
                for i in 0..nseg {
                    let seg_p = req_ptr + REQ_SEGS + 16 * i;
                    if seg_p + 16 > mem.len() {
                        return -EIO;
                    }
                    let addr =
                        u64::from_le_bytes(mem[seg_p..seg_p + 8].try_into().unwrap()) as usize;
                    let len =
                        u64::from_le_bytes(mem[seg_p + 8..seg_p + 16].try_into().unwrap()) as usize;
                    if addr.saturating_add(len) > mem.len() {
                        return -EIO;
                    }
                    if disk.write_at(cur_off, &mem[addr..addr + len]).is_err() {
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
