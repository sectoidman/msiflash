//! Shared helpers: hashing, hex, little/big-endian readers, no-overwrite
//! output, operator confirmation, metadata sidecars.

use sha2::{Digest, Sha256};
use std::fs;
use std::io::{self, IsTerminal, Write};
use std::path::Path;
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

/// Explicit operator confirmation for gated operations. `--yes` is the
/// non-interactive form of the same explicit confirmation; without a
/// terminal and without `--yes`, refuse.
pub fn confirm(yes: bool, what: &str) -> Result<()> {
    eprintln!("{what}");
    if yes {
        return Ok(());
    }
    if !io::stdin().is_terminal() {
        return Err(err("refusing gated operation: no terminal for confirmation (use --yes to confirm explicitly)").into());
    }
    eprint!("type FLASH to confirm: ");
    io::stderr().flush()?;
    let mut line = String::new();
    io::stdin().read_line(&mut line)?;
    if line.trim() != "FLASH" {
        return Err(err("confirmation declined").into());
    }
    Ok(())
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