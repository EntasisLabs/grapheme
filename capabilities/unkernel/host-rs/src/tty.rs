//! `kwtty` host client over `kwvsock` port 1022:
//! - `exec_command`: runs a guest command with pipes (stdout/stderr/stdin/exit_code),
//!   enforcing hard deadlines across both stdin writes and output reads and capping
//!   captured output to protect host memory.
//! - `run_interactive_pty`: attaches an interactive PTY shell to the host terminal
//!   with raw mode, `SIGWINCH` resize forwarding (restoring previous handler on exit),
//!   and clean stream shutdown.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use crate::vsock::{VsockHost, VsockStream};

pub const TTY_PORT: u32 = 1022;
const TTY_VERSION: u16 = 1;
const TTY_MAX_WRITE: usize = 4096;
const MAX_EXEC_CAPTURE_BYTES: usize = 16 * 1024 * 1024; // 16 MiB per stream

const TTY_FLAG_CRITICAL: u8 = 1;
const TTY_OPT_CRITICAL: u8 = 0x80;

const TTY_OPEN: u8 = 1;
const TTY_DATA: u8 = 2;
const TTY_RESIZE: u8 = 3;
const TTY_EXIT: u8 = 4;
const TTY_ERROR: u8 = 5;
const TTY_EOF: u8 = 7;
const TTY_STDERR: u8 = 8;

const TTY_OPT_TERM: u8 = 1;
const TTY_OPT_ENV: u8 = 2;
const TTY_OPT_ARG: u8 = 3;
const TTY_OPT_CWD: u8 = 4;
const TTY_OPT_PIPES: u8 = 5;
const TTY_OPT_USER: u8 = 7;

pub struct ExecRequest {
    pub cmd: String,
    pub args: Vec<String>,
    pub cwd: Option<String>,
    pub env: BTreeMap<String, String>,
    pub input: Option<Vec<u8>>,
    pub user: Option<String>,
    pub timeout_ms: u64,
}

pub struct ExecOutput {
    pub exit_code: i32,
    pub signal: Option<u8>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub duration_ms: u128,
}

fn push_tlv(buf: &mut Vec<u8>, tag: u8, critical: bool, value: &[u8]) -> Result<(), String> {
    let len = u16::try_from(value.len())
        .map_err(|_| format!("kwtty option {tag} exceeds 65535 bytes"))?;
    buf.push(if critical {
        tag | TTY_OPT_CRITICAL
    } else {
        tag
    });
    buf.extend_from_slice(&len.to_le_bytes());
    buf.extend_from_slice(value);
    Ok(())
}

fn send_frame_deadline(
    stream: &VsockStream,
    ftype: u8,
    flags: u8,
    payload: &[u8],
    deadline: Option<Instant>,
) -> Result<(), String> {
    let len = u16::try_from(payload.len()).map_err(|_| {
        format!(
            "kwtty frame payload exceeds 65535 bytes ({})",
            payload.len()
        )
    })?;
    let mut frame = Vec::with_capacity(4 + payload.len());
    frame.push(ftype);
    frame.push(flags);
    frame.extend_from_slice(&len.to_le_bytes());
    frame.extend_from_slice(payload);
    stream.write_all_deadline(&frame, deadline)
}

fn send_frame(stream: &VsockStream, ftype: u8, flags: u8, payload: &[u8]) -> Result<(), String> {
    send_frame_deadline(stream, ftype, flags, payload, None)
}

fn read_frame_deadline(
    stream: &VsockStream,
    deadline: Option<Instant>,
) -> Result<Option<(u8, u8, Vec<u8>)>, String> {
    let mut hdr = [0u8; 4];
    if !stream.read_exact_deadline(&mut hdr, deadline)? {
        return Ok(None);
    }
    let ftype = hdr[0];
    let flags = hdr[1];
    let len = u16::from_le_bytes([hdr[2], hdr[3]]) as usize;
    let mut payload = vec![0u8; len];
    if len > 0 && !stream.read_exact_deadline(&mut payload, deadline)? {
        return Ok(None);
    }
    Ok(Some((ftype, flags, payload)))
}

fn read_frame(stream: &VsockStream) -> Result<Option<(u8, u8, Vec<u8>)>, String> {
    read_frame_deadline(stream, None)
}

fn encode_resize_payload(cols: u16, rows: u16) -> [u8; 8] {
    let mut buf = [0u8; 8];
    buf[0..2].copy_from_slice(&rows.to_le_bytes());
    buf[2..4].copy_from_slice(&cols.to_le_bytes());
    buf
}

fn connect_kwtty(vsock: &Arc<VsockHost>, timeout: Duration) -> Result<VsockStream, String> {
    let deadline = Instant::now() + timeout;
    vsock.wait_ready(timeout);
    loop {
        let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
            return Err("timed out waiting for guest kwtty on vsock port 1022".to_string());
        };
        match vsock.connect(TTY_PORT, rem.min(Duration::from_millis(500))) {
            Ok(stream) => return Ok(stream),
            Err(_) => {
                thread::sleep(Duration::from_millis(40));
            }
        }
    }
}

pub fn exec_command(vsock: &Arc<VsockHost>, req: &ExecRequest) -> Result<ExecOutput, String> {
    let started = Instant::now();
    let timeout = Duration::from_millis(req.timeout_ms.max(500));
    let deadline = started + timeout;
    let stream = connect_kwtty(vsock, timeout)?;

    let mut open_payload = Vec::new();
    open_payload.extend_from_slice(&TTY_VERSION.to_le_bytes());
    open_payload.extend_from_slice(&24u16.to_le_bytes());
    open_payload.extend_from_slice(&80u16.to_le_bytes());
    open_payload.extend_from_slice(&0u16.to_le_bytes());
    open_payload.extend_from_slice(&0u16.to_le_bytes());

    push_tlv(&mut open_payload, TTY_OPT_PIPES, true, &[])?;
    push_tlv(&mut open_payload, TTY_OPT_ARG, true, req.cmd.as_bytes())?;
    for arg in &req.args {
        push_tlv(&mut open_payload, TTY_OPT_ARG, true, arg.as_bytes())?;
    }
    if let Some(cwd) = req.cwd.as_deref()
        && !cwd.is_empty()
    {
        push_tlv(&mut open_payload, TTY_OPT_CWD, true, cwd.as_bytes())?;
    }
    for (k, v) in &req.env {
        push_tlv(
            &mut open_payload,
            TTY_OPT_ENV,
            false,
            format!("{k}={v}").as_bytes(),
        )?;
    }
    let user_str = req.user.as_deref().unwrap_or("");
    let user_critical = !matches!(user_str, "" | "root" | "0");
    push_tlv(
        &mut open_payload,
        TTY_OPT_USER,
        user_critical,
        user_str.as_bytes(),
    )?;

    send_frame_deadline(
        &stream,
        TTY_OPEN,
        TTY_FLAG_CRITICAL,
        &open_payload,
        Some(deadline),
    )?;

    let Some((ftype, _flags, payload)) = read_frame_deadline(&stream, Some(deadline))? else {
        return Err("kwtty closed before OPENED".to_string());
    };
    if ftype == TTY_ERROR {
        return Err(String::from_utf8_lossy(&payload).into_owned());
    }
    if ftype != TTY_OPEN {
        return Err(format!("unexpected kwtty frame {ftype} before OPENED"));
    }

    // Send stdin input (respecting deadline) and close stdin with EOF.
    if let Some(input) = req.input.as_deref() {
        for chunk in input.chunks(TTY_MAX_WRITE) {
            send_frame_deadline(&stream, TTY_DATA, 0, chunk, Some(deadline)).map_err(|e| {
                if e.contains("timed out") {
                    stream.close();
                    format!(
                        "command '{}' timed out while writing stdin after {}ms",
                        req.cmd,
                        timeout.as_millis()
                    )
                } else {
                    e
                }
            })?;
        }
    }
    send_frame_deadline(&stream, TTY_EOF, 0, &[], Some(deadline))?;

    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let mut exit_code = 1;
    let mut signal = None;

    while let Some((ftype, _flags, payload)) = read_frame_deadline(&stream, Some(deadline))
        .map_err(|e| {
            if e.contains("timed out") {
                stream.close();
                format!(
                    "command '{}' timed out after {}ms",
                    req.cmd,
                    timeout.as_millis()
                )
            } else {
                e
            }
        })?
    {
        match ftype {
            TTY_DATA => {
                if stdout.len() < MAX_EXEC_CAPTURE_BYTES {
                    let take = payload.len().min(MAX_EXEC_CAPTURE_BYTES - stdout.len());
                    stdout.extend_from_slice(&payload[..take]);
                }
            }
            TTY_STDERR => {
                if stderr.len() < MAX_EXEC_CAPTURE_BYTES {
                    let take = payload.len().min(MAX_EXEC_CAPTURE_BYTES - stderr.len());
                    stderr.extend_from_slice(&payload[..take]);
                }
            }
            TTY_EXIT => {
                if payload.len() >= 2 {
                    let how = payload[0];
                    let code = payload[1];
                    if how == 0 {
                        exit_code = i32::from(code);
                    } else {
                        exit_code = 128 + i32::from(code);
                        signal = Some(code);
                    }
                }
                break;
            }
            TTY_ERROR => {
                return Err(String::from_utf8_lossy(&payload).into_owned());
            }
            _ => {}
        }
    }

    Ok(ExecOutput {
        exit_code,
        signal,
        stdout,
        stderr,
        duration_ms: started.elapsed().as_millis(),
    })
}

#[cfg(unix)]
static WINCH_PENDING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

#[cfg(unix)]
extern "C" fn on_sigwinch(_sig: libc::c_int) {
    WINCH_PENDING.store(true, std::sync::atomic::Ordering::SeqCst);
}

#[cfg(unix)]
struct WinchGuard {
    prev: libc::sighandler_t,
}

#[cfg(unix)]
impl WinchGuard {
    fn install() -> Self {
        WINCH_PENDING.store(false, std::sync::atomic::Ordering::SeqCst);
        let prev = unsafe {
            libc::signal(
                libc::SIGWINCH,
                on_sigwinch as *const () as libc::sighandler_t,
            )
        };
        Self { prev }
    }
}

#[cfg(unix)]
impl Drop for WinchGuard {
    fn drop(&mut self) {
        unsafe {
            libc::signal(libc::SIGWINCH, self.prev);
        }
    }
}

pub fn run_interactive_pty(
    vsock: &Arc<VsockHost>,
    cwd: Option<&str>,
    user: Option<&str>,
) -> Result<i32, String> {
    let stream = Arc::new(connect_kwtty(vsock, Duration::from_secs(30))?);
    let (mut last_cols, mut last_rows) = terminal_size().unwrap_or((80, 24));

    let mut open_payload = Vec::new();
    open_payload.extend_from_slice(&TTY_VERSION.to_le_bytes());
    open_payload.extend_from_slice(&last_rows.to_le_bytes());
    open_payload.extend_from_slice(&last_cols.to_le_bytes());
    open_payload.extend_from_slice(&0u16.to_le_bytes());
    open_payload.extend_from_slice(&0u16.to_le_bytes());
    push_tlv(&mut open_payload, TTY_OPT_TERM, false, b"xterm-256color")?;
    if let Some(cwd) = cwd.filter(|s| !s.is_empty()) {
        push_tlv(&mut open_payload, TTY_OPT_CWD, true, cwd.as_bytes())?;
    }
    let user_str = user.unwrap_or("");
    let user_critical = !matches!(user_str, "" | "root" | "0");
    push_tlv(
        &mut open_payload,
        TTY_OPT_USER,
        user_critical,
        user_str.as_bytes(),
    )?;

    send_frame(&stream, TTY_OPEN, TTY_FLAG_CRITICAL, &open_payload)?;
    let Some((ftype, _, payload)) = read_frame(&stream)? else {
        return Err("kwtty closed before OPENED".to_string());
    };
    if ftype == TTY_ERROR {
        return Err(String::from_utf8_lossy(&payload).into_owned());
    }

    let _raw_guard = RawTermGuard::enter();
    #[cfg(unix)]
    let _winch_guard = WinchGuard::install();
    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));

    #[cfg(unix)]
    {
        let stream_winch = Arc::clone(&stream);
        let done_winch = Arc::clone(&done);
        let _winch_thread = thread::spawn(move || {
            while !done_winch.load(std::sync::atomic::Ordering::Relaxed) {
                if WINCH_PENDING.swap(false, std::sync::atomic::Ordering::SeqCst)
                    && let Some((cols, rows)) = terminal_size()
                    && (cols != last_cols || rows != last_rows)
                {
                    last_cols = cols;
                    last_rows = rows;
                    let payload = encode_resize_payload(cols, rows);
                    if send_frame(&stream_winch, TTY_RESIZE, 0, &payload).is_err() {
                        break;
                    }
                }
                thread::sleep(Duration::from_millis(50));
            }
        });
    }

    let stream_in = Arc::clone(&stream);
    let _in_thread = thread::spawn(move || {
        let mut stdin = std::io::stdin();
        let mut buf = [0u8; 1024];
        loop {
            match stdin.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    // Ctrl-] (0x1d) quits cleanly
                    if n == 1 && buf[0] == 0x1d {
                        stream_in.close();
                        break;
                    }
                    if send_frame(&stream_in, TTY_DATA, 0, &buf[..n]).is_err() {
                        break;
                    }
                }
            }
        }
    });

    let mut exit_code = 0;
    let mut stdout = std::io::stdout();
    while let Some((ftype, _, payload)) = read_frame(&stream)? {
        match ftype {
            TTY_DATA => {
                let _ = stdout.write_all(&payload);
                let _ = stdout.flush();
            }
            TTY_EXIT => {
                if payload.len() >= 2 {
                    exit_code = if payload[0] == 0 {
                        i32::from(payload[1])
                    } else {
                        128 + i32::from(payload[1])
                    };
                }
                break;
            }
            TTY_ERROR => {
                done.store(true, std::sync::atomic::Ordering::Relaxed);
                stream.close();
                return Err(String::from_utf8_lossy(&payload).into_owned());
            }
            _ => {}
        }
    }
    done.store(true, std::sync::atomic::Ordering::Relaxed);
    stream.close();
    Ok(exit_code)
}

#[cfg(unix)]
fn terminal_size() -> Option<(u16, u16)> {
    unsafe {
        let mut ws: libc::winsize = std::mem::zeroed();
        if libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut ws) == 0
            && ws.ws_col > 0
            && ws.ws_row > 0
        {
            return Some((ws.ws_col, ws.ws_row));
        }
    }
    None
}

#[cfg(not(unix))]
fn terminal_size() -> Option<(u16, u16)> {
    None
}

struct RawTermGuard {
    #[cfg(unix)]
    orig: Option<libc::termios>,
}

impl RawTermGuard {
    fn enter() -> Self {
        #[cfg(unix)]
        unsafe {
            if libc::isatty(libc::STDIN_FILENO) != 1 {
                return Self { orig: None };
            }
            let mut orig: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(libc::STDIN_FILENO, &mut orig) != 0 {
                return Self { orig: None };
            }
            let mut raw = orig;
            libc::cfmakeraw(&mut raw);
            let _ = libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &raw);
            Self { orig: Some(orig) }
        }
        #[cfg(not(unix))]
        Self {}
    }
}

impl Drop for RawTermGuard {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(orig) = self.orig {
            unsafe {
                let _ = libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &orig);
            }
        }
    }
}
