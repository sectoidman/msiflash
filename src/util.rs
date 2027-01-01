//! Shared helpers: hashing, hex, little/big-endian readers, no-overwrite
//! output, operator confirmation, metadata sidecars.

use sha2::{Digest, Sha256};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static CANCELLED: AtomicBool = AtomicBool::new(false);
static GUARD_DEPTH: AtomicUsize = AtomicUsize::new(0);
static INTERRUPT_MODE: AtomicU8 = AtomicU8::new(0);

/// How `SIGINT`/`SIGTERM` behaves while an `InterruptGuard` is held.
/// Signals are never allowed to force-kill mid-session; every hardware op
/// finishes or reaches a clean recovery point (`exit_isp_nonreset`, `SR`/`#WP`
/// restore, `CMD_RUN_APROM`).
#[derive(Clone, Copy)]
#[repr(u8)]
pub enum InterruptMode {
    /// Short critical op (~1–5 s): ignore Ctrl-C until the op finishes cleanly.
    Lockout = 0,
    /// Multi-minute read-only op: cancel at the next 4 KiB read and exit ISP cleanly.
    Read = 1,
    /// Multi-minute scaler flash: pause between banks to confirm abort before restoring SR/#WP.
    ScalerFlash = 2,
}

#[cfg(test)]
std::thread_local! {
    static TEST_CANCELLED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(not(test))]
extern "C" fn on_signal(_sig: libc::c_int) {
    let first = !CANCELLED.swap(true, Ordering::SeqCst);
    let msg: &[u8] = match INTERRUPT_MODE.load(Ordering::Relaxed) {
        1 => {
            if first {
                b"\n  ! interrupt received \xe2\x80\x94 finishing current read and exiting ISP cleanly, please wait\xe2\x80\xa6\n"
            } else {
                b"\n  ! still exiting ISP cleanly \xe2\x80\x94 please wait\xe2\x80\xa6\n"
            }
        }
        2 => {
            if first {
                b"\n  ! WARNING ! interrupt received during flash \xe2\x80\x94 pausing after current bank to confirm abort\xe2\x80\xa6\n"
            } else {
                b"\n  ! WARNING ! finishing current bank before prompting \xe2\x80\x94 please wait\xe2\x80\xa6\n"
            }
        }
        _ => b"\n  ! interrupt deferred \xe2\x80\x94 finishing critical hardware operation, please wait\xe2\x80\xa6\n",
    };
    unsafe {
        let _ = libc::write(libc::STDERR_FILENO, msg.as_ptr().cast(), msg.len());
    }
}

/// RAII guard that catches `SIGINT`/`SIGTERM` for the duration of a hardware
/// session so cleanup (`exit_isp_nonreset`, `SR`/`#WP` restore, `CMD_RUN_APROM`)
/// always runs instead of leaving the monitor halted or wedged.
pub struct InterruptGuard {
    prev_mode: u8,
    #[cfg(not(test))]
    installed: bool,
    #[cfg(not(test))]
    prev_int: libc::sigaction,
    #[cfg(not(test))]
    prev_term: libc::sigaction,
}

pub fn defer_interrupts(mode: InterruptMode) -> InterruptGuard {
    let prev_mode = INTERRUPT_MODE.swap(mode as u8, Ordering::SeqCst);
    #[cfg(test)]
    {
        GUARD_DEPTH.fetch_add(1, Ordering::SeqCst);
        InterruptGuard { prev_mode }
    }
    #[cfg(not(test))]
    {
        let mut prev_int: libc::sigaction = unsafe { std::mem::zeroed() };
        let mut prev_term: libc::sigaction = unsafe { std::mem::zeroed() };
        let installed = GUARD_DEPTH.fetch_add(1, Ordering::SeqCst) == 0;
        if installed {
            unsafe {
                let mut act: libc::sigaction = std::mem::zeroed();
                libc::sigemptyset(&mut act.sa_mask);
                act.sa_sigaction = on_signal as *const () as usize;
                act.sa_flags = libc::SA_RESTART;
                libc::sigaction(libc::SIGINT, &act, &mut prev_int);
                libc::sigaction(libc::SIGTERM, &act, &mut prev_term);
            }
        }
        InterruptGuard {
            prev_mode,
            installed,
            prev_int,
            prev_term,
        }
    }
}

impl Drop for InterruptGuard {
    fn drop(&mut self) {
        INTERRUPT_MODE.store(self.prev_mode, Ordering::SeqCst);
        GUARD_DEPTH.fetch_sub(1, Ordering::SeqCst);
        #[cfg(not(test))]
        if self.installed {
            unsafe {
                libc::sigaction(libc::SIGINT, &self.prev_int, std::ptr::null_mut());
                libc::sigaction(libc::SIGTERM, &self.prev_term, std::ptr::null_mut());
            }
        }
    }
}

pub fn is_cancelled() -> bool {
    #[cfg(test)]
    if TEST_CANCELLED.with(|c| c.get()) {
        return true;
    }
    CANCELLED.load(Ordering::Relaxed)
}

/// Atomically consume a pending interrupt flag (used by `scaler flash` to pause
/// and prompt the user, allowing the flash to resume cleanly if they decline).
pub fn take_cancelled() -> bool {
    #[cfg(test)]
    if TEST_CANCELLED.with(|c| c.replace(false)) {
        return true;
    }
    CANCELLED.swap(false, Ordering::SeqCst)
}

/// Re-mark cancellation after the user confirms an abort so `main()` exits 130.
pub fn mark_cancelled() {
    #[cfg(test)]
    TEST_CANCELLED.with(|c| c.set(true));
    #[cfg(not(test))]
    CANCELLED.store(true, Ordering::SeqCst);
}

pub fn check_cancelled() -> io::Result<()> {
    if is_cancelled() {
        Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "cancelled by user (Ctrl-C) — exited cleanly",
        ))
    } else {
        Ok(())
    }
}

#[cfg(test)]
pub(crate) fn set_test_cancelled(v: bool) {
    TEST_CANCELLED.with(|c| c.set(v));
}

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

pub fn err(msg: impl Into<String>) -> io::Error {
    io::Error::other(msg.into())
}

pub fn sha256_hex(data: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(data);
    hex(&h.finalize())
}

pub fn hex(data: &[u8]) -> String {
    data.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn parse_hex(s: &str) -> std::result::Result<Vec<u8>, String> {
    let compact: String = s.chars().filter(|c| !c.is_whitespace()).collect();
    if !compact.len().is_multiple_of(2) {
        return Err("odd hex length".into());
    }
    (0..compact.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&compact[i..i + 2], 16).map_err(|e| e.to_string()))
        .collect()
}

pub fn le16(b: &[u8]) -> u16 {
    u16::from_le_bytes([b[0], b[1]])
}
pub fn be16(b: &[u8]) -> u16 {
    u16::from_be_bytes([b[0], b[1]])
}
pub fn le32(b: &[u8]) -> u32 {
    u32::from_le_bytes([b[0], b[1], b[2], b[3]])
}
pub fn be32(b: &[u8]) -> u32 {
    u32::from_be_bytes([b[0], b[1], b[2], b[3]])
}

pub fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Append a suffix (e.g. ".json", ".edid", ".partial") without replacing
/// existing dot-separated segments in the filename.
pub fn append_ext(path: &Path, suffix: &str) -> PathBuf {
    let mut s = path.as_os_str().to_os_string();
    s.push(suffix);
    PathBuf::from(s)
}

/// Write a file, refusing to overwrite anything that already exists
/// (spec: never overwrite an existing dump).
pub fn write_new(path: &Path, data: &[u8]) -> io::Result<()> {
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?;
    f.write_all(data)
}

/// All offsets where `needle` occurs in `haystack`.
pub fn find_all(haystack: &[u8], needle: &[u8]) -> Vec<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return Vec::new();
    }
    haystack
        .windows(needle.len())
        .enumerate()
        .filter_map(|(i, w)| (w == needle).then_some(i))
        .collect()
}

/// Machine-readable validation metadata written next to every dump.
#[derive(serde::Serialize, serde::Deserialize)]
pub struct Sidecar {
    pub tool: String,
    pub subsystem: String,
    pub size: u64,
    pub sha256: String,
    pub unix_time: u64,
    pub validated: bool,
    pub checks: serde_json::Value,
}

impl Sidecar {
    pub fn new(subsystem: &str, data: &[u8], validated: bool, checks: serde_json::Value) -> Self {
        Self {
            tool: format!("msiflash {}", env!("CARGO_PKG_VERSION")),
            subsystem: subsystem.into(),
            size: data.len() as u64,
            sha256: sha256_hex(data),
            unix_time: unix_now(),
            validated,
            checks,
        }
    }

    pub fn load(path: &Path) -> Result<Self> {
        Ok(serde_json::from_str(&fs::read_to_string(path)?)?)
    }
}

/// Collision-free UTC-timestamped default backup path (`<prefix>_YYYYMMDD_HHMMSSZ.bin`),
/// advancing `_1`, `_2`, ... if the target or any sidecar suffix already exists.
pub fn default_backup_path_in(
    dir: &Path,
    prefix: &str,
    unix_secs: u64,
    sidecars: &[&str],
) -> PathBuf {
    let days = (unix_secs / 86_400) as i64;
    let tod = unix_secs % 86_400;
    let (h, m, s) = (tod / 3600, (tod % 3600) / 60, tod % 60);
    // Howard Hinnant's civil-from-days algorithm (UTC).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mo = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if mo <= 2 { y + 1 } else { y };
    let stem = format!("{prefix}_{y:04}{mo:02}{d:02}_{h:02}{m:02}{s:02}Z");
    for n in 0u32.. {
        let name = if n == 0 {
            format!("{stem}.bin")
        } else {
            format!("{stem}_{n}.bin")
        };
        let cand = dir.join(name);
        if !cand.exists() && sidecars.iter().all(|ext| !append_ext(&cand, ext).exists()) {
            return cand;
        }
    }
    unreachable!()
}

pub fn default_backup_path(prefix: &str, sidecars: &[&str]) -> PathBuf {
    default_backup_path_in(Path::new("."), prefix, unix_now(), sidecars)
}