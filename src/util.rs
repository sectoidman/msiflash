//! Shared helpers: hashing, hex, little/big-endian readers, no-overwrite
//! output, operator confirmation, metadata sidecars.

use sha2::{Digest, Sha256};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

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