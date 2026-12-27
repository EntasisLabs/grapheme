//! `kwvsock` host transport (net/vmw_vsock/kwvsock.c): virtio-vsock stream sockets
//! between the Rust host (CID 2) and the Linux guest (negotiated CID, default 3).
//!
//! Hardened protocol invariants:
//! - Handles `VSOCK_OP_CREDIT_REQUEST` (op 7) with immediate `CREDIT_UPDATE`.
//! - Never zeros `peer_buf_alloc` on `SHUTDOWN` half-closes.
//! - Serializes per-stream writes (`write_lock`) so concurrent `TTY_DATA` and
//!   `TTY_RESIZE` frames cannot interleave or reorder.
//! - Supports `write_all_deadline` and `read_with_deadline` for hard exec timeouts.
//! - Caps `rx_buf` and `to_guest` queues and rejects duplicate active connection keys.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::{Duration, Instant};

pub const VSOCK_HOST_CID: u64 = 2;
pub const VSOCK_GUEST_CID: u64 = 3;
pub const VSOCK_HEADER_SIZE: usize = 44;

const VSOCK_TYPE_STREAM: u16 = 1;
const VSOCK_OP_REQUEST: u16 = 1;
const VSOCK_OP_RESPONSE: u16 = 2;
const VSOCK_OP_RST: u16 = 3;
const VSOCK_OP_SHUTDOWN: u16 = 4;
const VSOCK_OP_RW: u16 = 5;
const VSOCK_OP_CREDIT_UPDATE: u16 = 6;
const VSOCK_OP_CREDIT_REQUEST: u16 = 7;

const SHUTDOWN_RCV: u32 = 1;
const SHUTDOWN_SEND: u32 = 2;

const HOST_BUF_ALLOC: u32 = 256 * 1024;
const MAX_RX_BUF: usize = (HOST_BUF_ALLOC as usize) * 2;
const MAX_PAYLOAD_CHUNK: usize = 32 * 1024;
const MAX_TO_GUEST_PACKETS: usize = 2048;

pub const IRQ_VSOCK: u32 = 1 << 6;

#[derive(Debug, Clone, Copy)]
struct VsockHdr {
    src_cid: u64,
    dst_cid: u64,
    src_port: u32,
    dst_port: u32,
    #[allow(dead_code)]
    len: u32,
    sock_type: u16,
    op: u16,
    flags: u32,
    buf_alloc: u32,
    fwd_cnt: u32,
}

impl VsockHdr {
    fn decode(buf: &[u8]) -> Option<Self> {
        if buf.len() < VSOCK_HEADER_SIZE {
            return None;
        }
        Some(Self {
            src_cid: u64::from_le_bytes(buf[0..8].try_into().unwrap()),
            dst_cid: u64::from_le_bytes(buf[8..16].try_into().unwrap()),
            src_port: u32::from_le_bytes(buf[16..20].try_into().unwrap()),
            dst_port: u32::from_le_bytes(buf[20..24].try_into().unwrap()),
            len: u32::from_le_bytes(buf[24..28].try_into().unwrap()),
            sock_type: u16::from_le_bytes(buf[28..30].try_into().unwrap()),
            op: u16::from_le_bytes(buf[30..32].try_into().unwrap()),
            flags: u32::from_le_bytes(buf[32..36].try_into().unwrap()),
            buf_alloc: u32::from_le_bytes(buf[36..40].try_into().unwrap()),
            fwd_cnt: u32::from_le_bytes(buf[40..44].try_into().unwrap()),
        })
    }

    fn encode_packet(&self, payload: &[u8]) -> Vec<u8> {
        let mut pkt = vec![0u8; VSOCK_HEADER_SIZE + payload.len()];
        pkt[0..8].copy_from_slice(&self.src_cid.to_le_bytes());
        pkt[8..16].copy_from_slice(&self.dst_cid.to_le_bytes());
        pkt[16..20].copy_from_slice(&self.src_port.to_le_bytes());
        pkt[20..24].copy_from_slice(&self.dst_port.to_le_bytes());
        pkt[24..28].copy_from_slice(&(payload.len() as u32).to_le_bytes());
        pkt[28..30].copy_from_slice(&self.sock_type.to_le_bytes());
        pkt[30..32].copy_from_slice(&self.op.to_le_bytes());
        pkt[32..36].copy_from_slice(&self.flags.to_le_bytes());
        pkt[36..40].copy_from_slice(&self.buf_alloc.to_le_bytes());
        pkt[40..44].copy_from_slice(&self.fwd_cnt.to_le_bytes());
        if !payload.is_empty() {
            pkt[VSOCK_HEADER_SIZE..].copy_from_slice(payload);
        }
        pkt
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ConnPhase {
    Connecting,
    Open,
    Closed,
}

struct ConnState {
    guest_cid: u64,
    max_chunk: usize,
    local_port: u32,
    remote_port: u32,
    phase: ConnPhase,
    reset: bool,
    peer_eof: bool,
    local_eof: bool,
    rx_buf: VecDeque<u8>,
    fwd_cnt: u32,
    sent_fwd: u32,
    peer_buf_alloc: u32,
    peer_fwd_cnt: u32,
    tx_cnt: u32,
}

impl ConnState {
    fn credit(&self) -> u32 {
        let in_flight = self.tx_cnt.wrapping_sub(self.peer_fwd_cnt);
        self.peer_buf_alloc.saturating_sub(in_flight)
    }
}

struct VsockInner {
    guest_cid: u64,
    rx_max: usize,
    ready: bool,
    next_ephemeral_port: u32,
    to_guest: VecDeque<Vec<u8>>,
    conns: HashMap<(u32, u32), Arc<ConnHandle>>,
    listeners: HashMap<u32, mpsc::Sender<VsockStream>>,
}

struct ConnHandle {
    state: Mutex<ConnState>,
    write_lock: Mutex<()>,
    cv: Condvar,
}

pub struct VsockHost {
    inner: Mutex<VsockInner>,
    ready_cv: Condvar,
    raise_irq: Arc<dyn Fn() + Send + Sync>,
}

impl VsockHost {
    pub fn new(raise_irq: Arc<dyn Fn() + Send + Sync>) -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(VsockInner {
                guest_cid: VSOCK_GUEST_CID,
                rx_max: 65536,
                ready: false,
                next_ephemeral_port: 40000,
                to_guest: VecDeque::new(),
                conns: HashMap::new(),
                listeners: HashMap::new(),
            }),
            ready_cv: Condvar::new(),
            raise_irq,
        })
    }

    pub fn on_init(&self, guest_cid: u32, rx_max: u32) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.guest_cid = u64::from(guest_cid);
        g.rx_max = (rx_max as usize).max(VSOCK_HEADER_SIZE + 4096);
        g.ready = true;
        self.ready_cv.notify_all();
    }

    pub fn wait_ready(&self, timeout: Duration) -> bool {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let deadline = Instant::now() + timeout;
        while !g.ready {
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            let (ng, _) = self
                .ready_cv
                .wait_timeout(g, rem)
                .unwrap_or_else(|e| e.into_inner());
            g = ng;
        }
        true
    }

    pub fn next_to_guest_len(&self) -> i32 {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.to_guest.front().map(|p| p.len() as i32).unwrap_or(0)
    }

    pub fn pop_to_guest(&self, dst: Option<&mut [u8]>) -> i32 {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(pkt) = g.to_guest.front() else {
            return 0;
        };
        if let Some(buf) = dst {
            if pkt.len() > buf.len() {
                return -22; // -EINVAL: caller buffer too small; keep packet queued
            }
            let pkt = g.to_guest.pop_front().unwrap();
            let n = pkt.len();
            buf[..n].copy_from_slice(&pkt);
            n as i32
        } else {
            let pkt = g.to_guest.pop_front().unwrap();
            pkt.len() as i32
        }
    }

    pub fn close_all(&self) {
        let handles: Vec<Arc<ConnHandle>> = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            g.listeners.clear();
            g.conns.drain().map(|(_, h)| h).collect()
        };
        for h in handles {
            let mut st = h.state.lock().unwrap_or_else(|e| e.into_inner());
            st.phase = ConnPhase::Closed;
            st.peer_eof = true;
            st.local_eof = true;
            h.cv.notify_all();
        }
        self.ready_cv.notify_all();
    }

    fn enqueue_packet(&self, pkt: Vec<u8>) {
        {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if g.to_guest.len() >= MAX_TO_GUEST_PACKETS {
                return;
            }
            g.to_guest.push_back(pkt);
        }
        (self.raise_irq)();
    }

    pub fn listen(self: &Arc<Self>, local_port: u32) -> mpsc::Receiver<VsockStream> {
        let (tx, rx) = mpsc::channel();
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.listeners.insert(local_port, tx);
        rx
    }

    pub fn connect(
        self: &Arc<Self>,
        remote_port: u32,
        timeout: Duration,
    ) -> Result<VsockStream, String> {
        let (local_port, guest_cid, handle) = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let mut local_port = g.next_ephemeral_port;
            while g.conns.contains_key(&(local_port, remote_port)) {
                local_port = local_port.wrapping_add(1).max(40000);
            }
            g.next_ephemeral_port = local_port.wrapping_add(1).max(40000);
            let max_chunk = g
                .rx_max
                .saturating_sub(VSOCK_HEADER_SIZE)
                .clamp(1024, MAX_PAYLOAD_CHUNK);
            let handle = Arc::new(ConnHandle {
                state: Mutex::new(ConnState {
                    guest_cid: g.guest_cid,
                    max_chunk,
                    local_port,
                    remote_port,
                    phase: ConnPhase::Connecting,
                    reset: false,
                    peer_eof: false,
                    local_eof: false,
                    rx_buf: VecDeque::new(),
                    fwd_cnt: 0,
                    sent_fwd: 0,
                    peer_buf_alloc: 0,
                    peer_fwd_cnt: 0,
                    tx_cnt: 0,
                }),
                write_lock: Mutex::new(()),
                cv: Condvar::new(),
            });
            g.conns
                .insert((local_port, remote_port), Arc::clone(&handle));
            (local_port, g.guest_cid, handle)
        };

        let hdr = VsockHdr {
            src_cid: VSOCK_HOST_CID,
            dst_cid: guest_cid,
            src_port: local_port,
            dst_port: remote_port,
            len: 0,
            sock_type: VSOCK_TYPE_STREAM,
            op: VSOCK_OP_REQUEST,
            flags: 0,
            buf_alloc: HOST_BUF_ALLOC,
            fwd_cnt: 0,
        };
        self.enqueue_packet(hdr.encode_packet(&[]));

        let deadline = Instant::now() + timeout;
        let mut st = handle.state.lock().unwrap_or_else(|e| e.into_inner());
        while st.phase == ConnPhase::Connecting {
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                st.phase = ConnPhase::Closed;
                drop(st);
                self.remove_conn(local_port, remote_port);
                return Err(format!("vsock connect to port {remote_port} timed out"));
            };
            let (nst, _) = handle
                .cv
                .wait_timeout(st, rem)
                .unwrap_or_else(|e| e.into_inner());
            st = nst;
        }
        if st.phase != ConnPhase::Open {
            drop(st);
            self.remove_conn(local_port, remote_port);
            return Err(format!("vsock connect to port {remote_port} refused (RST)"));
        }
        drop(st);
        Ok(VsockStream {
            host: Arc::clone(self),
            handle,
        })
    }

    fn remove_conn(&self, local_port: u32, remote_port: u32) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.conns.remove(&(local_port, remote_port));
    }

    pub fn on_guest_packet(self: &Arc<Self>, hdr_bytes: &[u8], payload: &[u8]) {
        let Some(h) = VsockHdr::decode(hdr_bytes) else {
            return;
        };
        if h.sock_type != VSOCK_TYPE_STREAM {
            return;
        }
        let key = (h.dst_port, h.src_port);

        if h.op == VSOCK_OP_REQUEST {
            let accepted = {
                let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                // Reject duplicate active key so existing connections are never orphaned.
                if g.conns.contains_key(&key) {
                    None
                } else if let Some(tx) = g.listeners.get(&h.dst_port).cloned() {
                    let max_chunk = g
                        .rx_max
                        .saturating_sub(VSOCK_HEADER_SIZE)
                        .clamp(1024, MAX_PAYLOAD_CHUNK);
                    let handle = Arc::new(ConnHandle {
                        state: Mutex::new(ConnState {
                            guest_cid: g.guest_cid,
                            max_chunk,
                            local_port: h.dst_port,
                            remote_port: h.src_port,
                            phase: ConnPhase::Open,
                            reset: false,
                            peer_eof: false,
                            local_eof: false,
                            rx_buf: VecDeque::new(),
                            fwd_cnt: 0,
                            sent_fwd: 0,
                            peer_buf_alloc: h.buf_alloc,
                            peer_fwd_cnt: h.fwd_cnt,
                            tx_cnt: 0,
                        }),
                        write_lock: Mutex::new(()),
                        cv: Condvar::new(),
                    });
                    g.conns.insert(key, Arc::clone(&handle));
                    Some((tx, handle, g.guest_cid))
                } else {
                    None
                }
            };
            if let Some((tx, handle, guest_cid)) = accepted {
                let resp = VsockHdr {
                    src_cid: VSOCK_HOST_CID,
                    dst_cid: guest_cid,
                    src_port: h.dst_port,
                    dst_port: h.src_port,
                    len: 0,
                    sock_type: VSOCK_TYPE_STREAM,
                    op: VSOCK_OP_RESPONSE,
                    flags: 0,
                    buf_alloc: HOST_BUF_ALLOC,
                    fwd_cnt: 0,
                };
                self.enqueue_packet(resp.encode_packet(&[]));
                let _ = tx.send(VsockStream {
                    host: Arc::clone(self),
                    handle,
                });
            } else {
                let rst = VsockHdr {
                    src_cid: VSOCK_HOST_CID,
                    dst_cid: h.src_cid,
                    src_port: h.dst_port,
                    dst_port: h.src_port,
                    len: 0,
                    sock_type: VSOCK_TYPE_STREAM,
                    op: VSOCK_OP_RST,
                    flags: 0,
                    buf_alloc: 0,
                    fwd_cnt: 0,
                };
                self.enqueue_packet(rst.encode_packet(&[]));
            }
            return;
        }

        let handle = {
            let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            g.conns.get(&key).cloned()
        };
        let Some(handle) = handle else {
            if h.op != VSOCK_OP_RST {
                let rst = VsockHdr {
                    src_cid: VSOCK_HOST_CID,
                    dst_cid: h.src_cid,
                    src_port: h.dst_port,
                    dst_port: h.src_port,
                    len: 0,
                    sock_type: VSOCK_TYPE_STREAM,
                    op: VSOCK_OP_RST,
                    flags: 0,
                    buf_alloc: 0,
                    fwd_cnt: 0,
                };
                self.enqueue_packet(rst.encode_packet(&[]));
            }
            return;
        };

        let mut reply_pkt: Option<Vec<u8>> = None;
        let mut remove_after = false;

        {
            let mut st = handle.state.lock().unwrap_or_else(|e| e.into_inner());
            // Only update peer flow-control window on ops that carry valid credit fields.
            if matches!(
                h.op,
                VSOCK_OP_RESPONSE | VSOCK_OP_RW | VSOCK_OP_CREDIT_UPDATE | VSOCK_OP_CREDIT_REQUEST
            ) && h.buf_alloc > 0
            {
                st.peer_buf_alloc = h.buf_alloc;
                st.peer_fwd_cnt = h.fwd_cnt;
            }
            match h.op {
                VSOCK_OP_RESPONSE => {
                    if st.phase == ConnPhase::Connecting {
                        st.phase = ConnPhase::Open;
                    }
                }
                VSOCK_OP_RW => {
                    if !payload.is_empty() {
                        if st.rx_buf.len().saturating_add(payload.len()) > MAX_RX_BUF {
                            // Peer violated flow-control buffer allocation: reset cleanly.
                            st.phase = ConnPhase::Closed;
                            st.reset = true;
                            st.peer_eof = true;
                            remove_after = true;
                            let rst = VsockHdr {
                                src_cid: VSOCK_HOST_CID,
                                dst_cid: st.guest_cid,
                                src_port: st.local_port,
                                dst_port: st.remote_port,
                                len: 0,
                                sock_type: VSOCK_TYPE_STREAM,
                                op: VSOCK_OP_RST,
                                flags: 0,
                                buf_alloc: 0,
                                fwd_cnt: 0,
                            };
                            reply_pkt = Some(rst.encode_packet(&[]));
                        } else {
                            st.rx_buf.extend(payload);
                        }
                    }
                }
                VSOCK_OP_CREDIT_UPDATE => {}
                VSOCK_OP_CREDIT_REQUEST => {
                    st.sent_fwd = st.fwd_cnt;
                    let upd = VsockHdr {
                        src_cid: VSOCK_HOST_CID,
                        dst_cid: st.guest_cid,
                        src_port: st.local_port,
                        dst_port: st.remote_port,
                        len: 0,
                        sock_type: VSOCK_TYPE_STREAM,
                        op: VSOCK_OP_CREDIT_UPDATE,
                        flags: 0,
                        buf_alloc: HOST_BUF_ALLOC,
                        fwd_cnt: st.fwd_cnt,
                    };
                    reply_pkt = Some(upd.encode_packet(&[]));
                }
                VSOCK_OP_SHUTDOWN => {
                    if (h.flags & SHUTDOWN_SEND) != 0 {
                        st.peer_eof = true;
                    }
                    if (h.flags & SHUTDOWN_RCV) != 0 {
                        st.local_eof = true;
                    }
                }
                VSOCK_OP_RST => {
                    st.phase = ConnPhase::Closed;
                    st.reset = true;
                    st.peer_eof = true;
                    remove_after = true;
                }
                _ => {}
            }
            handle.cv.notify_all();
        }

        if remove_after {
            self.remove_conn(key.0, key.1);
        }
        if let Some(pkt) = reply_pkt {
            self.enqueue_packet(pkt);
        }
    }
}

pub struct VsockStream {
    host: Arc<VsockHost>,
    handle: Arc<ConnHandle>,
}

impl VsockStream {
    pub fn read_with_deadline(
        &self,
        dst: &mut [u8],
        deadline: Option<Instant>,
    ) -> Result<usize, String> {
        let mut st = self.handle.state.lock().unwrap_or_else(|e| e.into_inner());
        while st.rx_buf.is_empty() && !st.peer_eof && st.phase == ConnPhase::Open {
            if let Some(dl) = deadline {
                let Some(rem) = dl.checked_duration_since(Instant::now()) else {
                    return Err("vsock read timed out".to_string());
                };
                let (nst, _) = self
                    .handle
                    .cv
                    .wait_timeout(st, rem)
                    .unwrap_or_else(|e| e.into_inner());
                st = nst;
            } else {
                st = self.handle.cv.wait(st).unwrap_or_else(|e| e.into_inner());
            }
        }
        if st.rx_buf.is_empty() {
            return Ok(0);
        }
        let n = dst.len().min(st.rx_buf.len());
        for b in dst.iter_mut().take(n) {
            *b = st.rx_buf.pop_front().unwrap();
        }
        st.fwd_cnt = st.fwd_cnt.wrapping_add(n as u32);
        let need_credit = st.fwd_cnt.wrapping_sub(st.sent_fwd) >= HOST_BUF_ALLOC / 4;
        let maybe_hdr = if need_credit && st.phase == ConnPhase::Open {
            st.sent_fwd = st.fwd_cnt;
            Some(VsockHdr {
                src_cid: VSOCK_HOST_CID,
                dst_cid: st.guest_cid,
                src_port: st.local_port,
                dst_port: st.remote_port,
                len: 0,
                sock_type: VSOCK_TYPE_STREAM,
                op: VSOCK_OP_CREDIT_UPDATE,
                flags: 0,
                buf_alloc: HOST_BUF_ALLOC,
                fwd_cnt: st.fwd_cnt,
            })
        } else {
            None
        };
        drop(st);
        if let Some(hdr) = maybe_hdr {
            self.host.enqueue_packet(hdr.encode_packet(&[]));
        }
        Ok(n)
    }

    pub fn read_exact(&self, dst: &mut [u8]) -> Result<bool, String> {
        self.read_exact_deadline(dst, None)
    }

    pub fn read_exact_deadline(
        &self,
        mut dst: &mut [u8],
        deadline: Option<Instant>,
    ) -> Result<bool, String> {
        while !dst.is_empty() {
            let n = self.read_with_deadline(dst, deadline)?;
            if n == 0 {
                return Ok(false);
            }
            dst = &mut dst[n..];
        }
        Ok(true)
    }

    pub fn write_all(&self, src: &[u8]) -> Result<(), String> {
        self.write_all_deadline(src, None)
    }

    pub fn write_all_deadline(
        &self,
        mut src: &[u8],
        deadline: Option<Instant>,
    ) -> Result<(), String> {
        // Serialize multi-chunk writes per stream so concurrent callers cannot interleave frames.
        let _write_guard = self
            .handle
            .write_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        while !src.is_empty() {
            let (hdr, chunk) = {
                let mut st = self.handle.state.lock().unwrap_or_else(|e| e.into_inner());
                let mut asked_credit = false;
                while st.credit() == 0 && st.phase == ConnPhase::Open && !st.local_eof {
                    if !asked_credit {
                        asked_credit = true;
                        let creq = VsockHdr {
                            src_cid: VSOCK_HOST_CID,
                            dst_cid: st.guest_cid,
                            src_port: st.local_port,
                            dst_port: st.remote_port,
                            len: 0,
                            sock_type: VSOCK_TYPE_STREAM,
                            op: VSOCK_OP_CREDIT_REQUEST,
                            flags: 0,
                            buf_alloc: HOST_BUF_ALLOC,
                            fwd_cnt: st.fwd_cnt,
                        };
                        self.host.enqueue_packet(creq.encode_packet(&[]));
                    }
                    if let Some(dl) = deadline {
                        let Some(rem) = dl.checked_duration_since(Instant::now()) else {
                            return Err("vsock write timed out".to_string());
                        };
                        let (nst, _) = self
                            .handle
                            .cv
                            .wait_timeout(st, rem)
                            .unwrap_or_else(|e| e.into_inner());
                        st = nst;
                    } else {
                        st = self.handle.cv.wait(st).unwrap_or_else(|e| e.into_inner());
                    }
                }
                if st.phase != ConnPhase::Open || st.local_eof {
                    return Err("vsock stream closed".to_string());
                }
                let take = src.len().min(st.credit() as usize).min(st.max_chunk);
                let chunk = src[..take].to_vec();
                st.tx_cnt = st.tx_cnt.wrapping_add(take as u32);
                st.sent_fwd = st.fwd_cnt;
                let hdr = VsockHdr {
                    src_cid: VSOCK_HOST_CID,
                    dst_cid: st.guest_cid,
                    src_port: st.local_port,
                    dst_port: st.remote_port,
                    len: take as u32,
                    sock_type: VSOCK_TYPE_STREAM,
                    op: VSOCK_OP_RW,
                    flags: 0,
                    buf_alloc: HOST_BUF_ALLOC,
                    fwd_cnt: st.fwd_cnt,
                };
                (hdr, chunk)
            };
            self.host.enqueue_packet(hdr.encode_packet(&chunk));
            src = &src[chunk.len()..];
        }
        Ok(())
    }

    pub fn close(&self) {
        let (guest_cid, local_port, remote_port, should_rst) = {
            let mut st = self.handle.state.lock().unwrap_or_else(|e| e.into_inner());
            let was_open = st.phase != ConnPhase::Closed;
            st.phase = ConnPhase::Closed;
            st.peer_eof = true;
            st.local_eof = true;
            self.handle.cv.notify_all();
            (st.guest_cid, st.local_port, st.remote_port, was_open)
        };
        if should_rst {
            let rst = VsockHdr {
                src_cid: VSOCK_HOST_CID,
                dst_cid: guest_cid,
                src_port: local_port,
                dst_port: remote_port,
                len: 0,
                sock_type: VSOCK_TYPE_STREAM,
                op: VSOCK_OP_RST,
                flags: 0,
                buf_alloc: 0,
                fwd_cnt: 0,
            };
            self.host.enqueue_packet(rst.encode_packet(&[]));
        }
        self.host.remove_conn(local_port, remote_port);
    }
}

impl Drop for VsockStream {
    fn drop(&mut self) {
        self.close();
    }
}
