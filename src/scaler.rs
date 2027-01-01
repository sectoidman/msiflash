//! RTD2739 scaler I2C-over-HID ISP tunnel (docs/protocols/rtd2739-isp.md).
//!
//! Operation classes are kept separate: control (0x6E/0x6A DDC-style),
//! MCU-register (0x94/0x95), scaler F4/F5 paged registers. Raw-SPI is a
//! distinct class and is deliberately not implemented (spec OPEN item).
//!
//! Every write-shaped record passes a positive whitelist keyed by phase.
//! Destructive operations additionally require a `WriteAuth` token that only
//! the gated flash orchestrator can construct.

use crate::hidraw::HidIo;
use crate::util::{be32, err, le16};
use crc::{Algorithm, Crc};
use std::io;
use std::thread::sleep;
use std::time::Duration;

pub const VID: u16 = 0x1462;
pub const PID: u16 = 0x3FA4;
/// USB Interface 0 carries Report IDs 0x01 (MCU) and 0x05 (scaler ISP tunnel).
pub const IFACE: u8 = 0;
pub const REQUIRED_REPORT_IDS: &[u8] = &[0x01, 0x05];

pub const FLASH_SIZE: u32 = 0x800000;
pub const BANK_SIZE: u32 = 0x10000;
pub const TABLE_A_OFFSET: usize = 0x00A62C;
pub const TABLE_B_OFFSET: usize = 0x00A640;
pub const SLOT_IDENTITY_OFFSET: u32 = 0x00F800;
pub const SLOT_IDENTITY_LEN: usize = 48;
pub const EXPECTED_MODEL: &str = "MPG272UX OLED";
pub const EXPECTED_PANEL: &str = "SDC QMC265AA01-D01";
pub const EXPECTED_MODEL_INDEX: u8 = 0xAF;
pub const JEDEC_GD25Q64C: [u8; 3] = [0xC8, 0x40, 0x17];
pub const COMMIT_FLAG: [u8; 5] = [0xAA, 0xFF, 0xAA, 0xFF, 0xFF];

const HID_TIMEOUT: Duration = Duration::from_secs(5);
const POLL_DELAY: Duration = Duration::from_millis(2);
const MAX_POLLS: u32 = 20_000;
const CTRL_DELAY: Duration = Duration::from_millis(200);

/// CRC-8 per spec §11.2: poly 0x07, init 0, no reflection, no final XOR.
const CRC8_ALG: Algorithm<u8> = Algorithm {
    width: 8,
    poly: 0x07,
    init: 0x00,
    refin: false,
    refout: false,
    xorout: 0x00,
    check: 0xF4,
    residue: 0x00,
};
const CRC8: Crc<u8> = Crc::<u8>::new(&CRC8_ALG);

/// CRC-8, poly 0x07, init 0, no reflection, no final XOR (spec §11.2).
pub fn crc8(data: &[u8]) -> u8 {
    CRC8.checksum(data)
}

// ---------------------------------------------------------------------------
// Pure wire framing
// ---------------------------------------------------------------------------

/// Single-record write: `05 01 00 S count_lo count_hi 00 00 P...` (§3.1).
pub fn encode_write(slave: u8, payload: &[u8]) -> io::Result<[u8; 64]> {
    if payload.is_empty() || payload.len() > 56 {
        return Err(err("write payload must be 1..=56 bytes"));
    }
    let mut r = [0u8; 64];
    r[0] = 0x05;
    r[1] = 0x01;
    r[3] = slave;
    r[4..6].copy_from_slice(&(payload.len() as u16).to_le_bytes());
    r[8..8 + payload.len()].copy_from_slice(payload);
    Ok(r)
}

/// Write-shaped read request to slave `S|1`: `01 00` in bytes 1..2 and the
/// requested length in the 16-bit LE count field (bytes 4..5), no payload
/// (§3.2).
pub fn encode_read_request(slave: u8, len: u16) -> io::Result<[u8; 64]> {
    if len == 0 || len > 256 {
        return Err(err("read length must be 1..=256"));
    }
    let mut r = [0u8; 64];
    r[0] = 0x05;
    r[1] = 0x01;
    r[3] = slave;
    r[4..6].copy_from_slice(&len.to_le_bytes());
    Ok(r)
}

/// Indexed long-write split for the 0x70 ISP data channel (§11.3):
/// report 0 carries pkt_cnt/index/slave/16-bit LE total length; continuation
/// reports zero bytes 4..7. `logical` already includes the leading register.
pub fn encode_long_write(slave: u8, logical: &[u8]) -> Vec<[u8; 64]> {
    let n = logical.len();
    let pkt_cnt = n.div_ceil(56);
    (0..pkt_cnt)
        .map(|i| {
            let mut r = [0u8; 64];
            r[0] = 0x05;
            r[1] = pkt_cnt as u8;
            r[2] = i as u8;
            r[3] = slave;
            if i == 0 {
                r[4..6].copy_from_slice(&(n as u16).to_le_bytes());
            }
            let start = i * 56;
            let end = (start + 56).min(n);
            r[8..8 + (end - start)].copy_from_slice(&logical[start..end]);
            r
        })
        .collect()
}

/// Validate and concatenate a multi-record read response (§3.2).
pub fn assemble_read(slave: u8, len: usize, pkts: &[[u8; 64]]) -> io::Result<Vec<u8>> {
    let expect = len.div_ceil(56);
    if pkts.len() != expect {
        return Err(err(format!(
            "read response packet count {} != expected {expect}",
            pkts.len()
        )));
    }
    let mut out = Vec::with_capacity(len);
    for (i, p) in pkts.iter().enumerate() {
        if p[0] != 0x05 || p[1] != expect as u8 || p[2] != i as u8 {
            return Err(err("malformed read response header"));
        }
        if i == 0 {
            if p[3] != slave || le16(&p[4..6]) as usize != len {
                return Err(err("read response slave/length mismatch"));
            }
            if p[6] != 1 {
                return Err(err("read response NACK (ucResult != 1)"));
            }
        } else if p[3..8] != [0, 0, 0, 0, 0] {
            return Err(err("continuation packet bytes 3..7 must be zero"));
        }
        out.extend_from_slice(&p[8..]);
    }
    out.truncate(len);
    Ok(out)
}

/// Write ACK: report ID 0x05 and status byte 6 == 1 (§3.1, §11.3).
pub fn check_ack(rec: &[u8; 64]) -> io::Result<()> {
    if rec[0] != 0x05 {
        return Err(err("response report ID != 0x05"));
    }
    if rec[6] != 1 {
        return Err(err("write NACK (status byte 6 != 1)"));
    }
    Ok(())
}

/// Single-write ACK additionally echoes the slave in the header (§3.1:
/// unexpected slave/header shape is an abort condition).
fn check_ack_slave(rec: &[u8; 64], slave: u8) -> io::Result<()> {
    check_ack(rec)?;
    if rec[3] != slave {
        return Err(err("write ACK slave/header shape mismatch"));
    }
    Ok(())
}

/// DDC/CI-style control payload: body + XOR checksum over slave and body.
pub fn ddcci_payload(slave: u8, body: &[u8]) -> Vec<u8> {
    let ck = body.iter().fold(slave, |a, &b| a ^ b);
    let mut v = body.to_vec();
    v.push(ck);
    v
}

/// Read-engine predecessor address (§7.1): the engine pre-increments, so
/// A=0 deliberately wraps to bank 0xFF / offset 0xFFFF.
pub fn predecessor(a: u32) -> (u8, u16) {
    let p = a.wrapping_sub(1);
    (((p >> 16) & 0xFF) as u8, (p & 0xFFFF) as u16)
}

// ---------------------------------------------------------------------------
// Bank-0 A/B partition table
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SlotRecord {
    pub flag_bank: u16,
    pub flag_offset: u16,
    pub flag_len: u16,
    pub start_bank: u16,
    pub end_bank: u16,
    pub flag_sector: u16,
    pub flag_sector_last: u16,
    pub sector_base: u16,
    pub flag_end: u16,
    pub terminator: u16,
}

impl SlotRecord {
    pub fn flag_addr(&self) -> u32 {
        self.flag_bank as u32 * BANK_SIZE + self.flag_offset as u32
    }
    pub fn bank_count(&self) -> u32 {
        self.end_bank as u32 - self.start_bank as u32 + 1
    }
    pub fn addr_range(&self) -> (u32, u32) {
        (
            self.start_bank as u32 * BANK_SIZE,
            (self.end_bank as u32 + 1) * BANK_SIZE,
        )
    }
}

/// Parse one 20-byte record (ten u16le fields) and check internal
/// consistency. Layout values are cross-checked against the live CA query
/// by the flash orchestrator before any write.
pub fn parse_slot(rec: &[u8]) -> io::Result<SlotRecord> {
    if rec.len() != 20 {
        return Err(err("slot record must be 20 bytes"));
    }
    let mut f = [0u16; 10];
    for (i, slot) in f.iter_mut().enumerate() {
        *slot = le16(&rec[i * 2..i * 2 + 2]);
    }
    let s = SlotRecord {
        flag_bank: f[0],
        flag_offset: f[1],
        flag_len: f[2],
        start_bank: f[3],
        end_bank: f[4],
        flag_sector: f[5],
        flag_sector_last: f[6],
        sector_base: f[7],
        flag_end: f[8],
        terminator: f[9],
    };
    if s.terminator != 0xFFFF
        || s.flag_offset.checked_add(s.flag_len) != Some(s.flag_end)
        || s.flag_sector.checked_mul(0x1000) != Some(s.sector_base)
        || s.end_bank < s.start_bank
    {
        return Err(err("slot record inconsistent"));
    }
    Ok(s)
}

/// This monitor's confirmed geometry (spec §2.2). Any other layout is an
/// unknown device and must be refused, not guessed.
pub fn check_geometry(a: &SlotRecord, b: &SlotRecord) -> io::Result<()> {
    let ok = a.flag_bank == 1
        && b.flag_bank == 1
        && a.flag_len == 5
        && b.flag_len == 5
        && a.start_bank == 2
        && a.end_bank == 57
        && b.start_bank == 58
        && b.end_bank == 113
        && a.flag_sector == 14
        && b.flag_sector == 15
        && a.flag_offset == 0xE304
        && b.flag_offset == 0xF304;
    if !ok {
        return Err(err("bank-0 partition table does not match the confirmed dual-slot layout"));
    }
    Ok(())
}

/// Scan a 64 KiB Bank-0 image for two consecutive valid 20-byte `SlotRecord`s
/// where one slot matches the live `(ca_start, ca_flag)` inactive target.
/// Used by `scaler info --isp` on experimental models if the table moves from `0x00A62C`.
pub fn scan_bank0_table(
    bank0: &[u8],
    ca_start: u16,
    ca_flag: u32,
) -> Option<(usize, SlotRecord, SlotRecord)> {
    if bank0.len() < 40 {
        return None;
    }
    for off in (0..=bank0.len() - 40).step_by(2) {
        let Ok(a) = parse_slot(&bank0[off..off + 20]) else {
            continue;
        };
        let Ok(b) = parse_slot(&bank0[off + 20..off + 40]) else {
            continue;
        };
        if a.flag_bank != 1 || b.flag_bank != 1 || a.flag_len != 5 || b.flag_len != 5 {
            continue;
        }
        if a.bank_count() == 0 || b.bank_count() == 0 || a.end_bank >= b.start_bank {
            continue;
        }
        let matches_a = ca_start == a.start_bank && ca_flag == a.flag_addr();
        let matches_b = ca_start == b.start_bank && ca_flag == b.flag_addr();
        if matches_a || matches_b {
            return Some((off, a, b));
        }
    }
    None
}

pub fn decode_ca02(r: &[u8]) -> io::Result<(u16, u8)> {
    if r.len() < 5 || r[0] != 0xCA {
        return Err(err("malformed CA 02 reply"));
    }
    Ok((((r[2] as u16) << 8) | r[1] as u16, r[3]))
}

pub fn decode_ca04(r: &[u8]) -> io::Result<u32> {
    if r.len() < 5 || r[0] != 0xCA {
        return Err(err("malformed CA 04 reply"));
    }
    Ok(be32(&r[1..5]))
}

// ---------------------------------------------------------------------------
// Per-slot +0x00F800 identity header (§2.3) & live-query RID 0x01 commands (§4.2)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlotIdentity {
    pub fw_version: String,
    pub tag: u8,
    pub model: String,
    pub panel: String,
    pub model_index: Option<u8>,
}

pub fn slot_identity_addr(start_bank: u16) -> u32 {
    ((start_bank as u32) << 16) + SLOT_IDENTITY_OFFSET
}

/// Parse the fixed `+0x00F800` 0xFF-delimited slot identity record (§2.3).
/// Returns `Ok(None)` when the slot header is completely blank (all 0xFF).
pub fn parse_slot_identity(raw: &[u8]) -> io::Result<Option<SlotIdentity>> {
    if raw.is_empty() {
        return Err(err("slot identity slice is empty"));
    }
    if raw.iter().all(|&b| b == 0xFF) {
        return Ok(None);
    }
    let fields: Vec<&[u8]> = raw.split(|&b| b == 0xFF).collect();
    if fields.len() < 4
        || fields[0].len() != 3
        || fields[1].len() != 1
        || fields[2].is_empty()
        || fields[3].is_empty()
    {
        return Err(err("malformed +0x00F800 slot identity header"));
    }
    let fw_version = std::str::from_utf8(fields[0])
        .map_err(|_| err("non-UTF8 firmware version in +0x00F800 header"))?
        .to_string();
    if !fw_version.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return Err(err("invalid firmware version digits in +0x00F800 header"));
    }
    let tag = fields[1][0];
    let model = std::str::from_utf8(fields[2])
        .map_err(|_| err("non-UTF8 model name in +0x00F800 header"))?
        .to_string();
    let panel = std::str::from_utf8(fields[3])
        .map_err(|_| err("non-UTF8 panel name in +0x00F800 header"))?
        .to_string();
    // Treat a trailing multi-byte run (code immediately following the panel's 0xFF) as no model_index.
    let model_index = match fields.get(4).copied() {
        Some([b]) => Some(*b),
        _ => None,
    };
    Ok(Some(SlotIdentity {
        fw_version,
        tag,
        model,
        panel,
        model_index,
    }))
}

/// Offline pre-flash validation of a 56-bank scaler update payload's `+0x00F800`
/// identity header against a specific `ModelProfile`.
pub fn validate_scaler_image_for(
    image: &[u8],
    profile: &crate::models::ModelProfile,
) -> io::Result<SlotIdentity> {
    let start = SLOT_IDENTITY_OFFSET as usize;
    let end = start + SLOT_IDENTITY_LEN;
    if image.len() < end {
        return Err(err("scaler image too short for +0x00F800 identity header"));
    }
    let id = parse_slot_identity(&image[start..end])?
        .ok_or_else(|| err("scaler image +0x00F800 identity header is blank (0xFF)"))?;
    if id.model != profile.scaler_model {
        return Err(err(format!(
            "scaler image model {:?} != expected {:?} ({})",
            id.model, profile.scaler_model, profile.slug
        )));
    }
    if id.panel != profile.scaler_panel {
        return Err(err(format!(
            "scaler image panel {:?} != expected {:?} ({})",
            id.panel, profile.scaler_panel, profile.slug
        )));
    }
    if let Some(idx) = id.model_index {
        if idx != profile.model_index {
            return Err(err(format!(
                "scaler image model index {idx:#04x} != expected {:#04x} ({})",
                profile.model_index, profile.slug
            )));
        }
    }
    Ok(id)
}

/// Detect which supported `ModelProfile` a 56-bank scaler image belongs to.
pub fn detect_scaler_image_profile(
    image: &[u8],
) -> io::Result<(SlotIdentity, &'static crate::models::ModelProfile)> {
    let start = SLOT_IDENTITY_OFFSET as usize;
    let end = start + SLOT_IDENTITY_LEN;
    if image.len() < end {
        return Err(err("scaler image too short for +0x00F800 identity header"));
    }
    let id = parse_slot_identity(&image[start..end])?
        .ok_or_else(|| err("scaler image +0x00F800 identity header is blank (0xFF)"))?;
    let p = crate::models::match_by_scaler_header(&id).ok_or_else(|| {
        err(format!(
            "scaler image model={:?} panel={:?} index={:?} does not match any supported MSI monitor profile",
            id.model, id.panel, id.model_index
        ))
    })?;
    Ok((id, p))
}

/// Offline pre-flash validation against the MPG 272URX profile.
pub fn validate_scaler_image(image: &[u8]) -> io::Result<SlotIdentity> {
    validate_scaler_image_for(image, &crate::models::MPG272URX)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunningInfo {
    pub fw_version: String,
    pub model_index: u8,
    pub controller: String,
    pub panel: String,
}

/// Encode a 64-byte Report ID `0x01` ASCII GET command (`[0x01] + cmd + 0x0D + zeros`).
pub fn encode_rid01_get(cmd: &[u8]) -> io::Result<[u8; 64]> {
    if cmd.is_empty() || cmd.len() > 62 {
        return Err(err("RID 0x01 ASCII command length out of range"));
    }
    let mut pkt = [0u8; 64];
    pkt[0] = 0x01;
    pkt[1..1 + cmd.len()].copy_from_slice(cmd);
    pkt[1 + cmd.len()] = 0x0D;
    Ok(pkt)
}

fn decode_rid01_cr_reply(reply: &[u8], prefix: &[u8]) -> io::Result<Vec<u8>> {
    if reply.len() < 1 + prefix.len() + 1
        || reply[0] != 0x01
        || &reply[1..1 + prefix.len()] != prefix
    {
        return Err(err("malformed RID 0x01 reply prefix"));
    }
    let rest = &reply[1 + prefix.len()..];
    let end = rest
        .iter()
        .position(|&b| b == 0x0D)
        .ok_or_else(|| err("RID 0x01 reply missing CR (0x0D) terminator"))?;
    Ok(rest[..end].to_vec())
}

pub fn decode_rid01_fw_version(reply: &[u8]) -> io::Result<String> {
    let b = decode_rid01_cr_reply(reply, b"5b001<0")?;
    let s = std::str::from_utf8(&b).map_err(|_| err("non-UTF8 running FW version"))?;
    if s.is_empty() {
        return Err(err("empty running FW version"));
    }
    Ok(s.to_string())
}

pub fn decode_rid01_serial(reply: &[u8]) -> io::Result<Option<String>> {
    let b = decode_rid01_cr_reply(reply, b"5b00130")?;
    let s = std::str::from_utf8(&b)
        .map_err(|_| err("non-UTF8 monitor serial"))?
        .trim();
    if s.is_empty() || !s.bytes().all(|c| c.is_ascii_graphic()) {
        return Ok(None);
    }
    Ok(Some(s.to_string()))
}

pub fn query_monitor_serial(io: &mut dyn HidIo) -> io::Result<Option<String>> {
    decode_rid01_serial(&rid01_exchange(io, b"5800130")?)
}

pub fn decode_rid01_model_index(reply: &[u8]) -> io::Result<u8> {
    let b = decode_rid01_cr_reply(reply, b"5b00140")?;
    if b.len() != 3 || &b[..2] != b"00" {
        return Err(err("unexpected model index reply payload"));
    }
    Ok(b[2])
}

pub fn decode_rid01_controller(reply: &[u8]) -> io::Result<String> {
    let b = decode_rid01_cr_reply(reply, b"5b00150")?;
    let s = std::str::from_utf8(&b).map_err(|_| err("non-UTF8 controller string"))?;
    if s.is_empty() {
        return Err(err("empty controller string"));
    }
    Ok(s.to_string())
}

pub fn decode_rid01_panel(reply: &[u8]) -> io::Result<String> {
    let prefix = b"5b001?0";
    if reply.len() < 1 + prefix.len() + 1
        || reply[0] != 0x01
        || &reply[1..1 + prefix.len()] != prefix
    {
        return Err(err("malformed panel reply prefix"));
    }
    let len = reply[1 + prefix.len()] as usize;
    let start = 1 + prefix.len() + 1;
    if len == 0 || start + len > reply.len() {
        return Err(err("invalid length-prefixed panel string"));
    }
    std::str::from_utf8(&reply[start..start + len])
        .map(|s| s.to_string())
        .map_err(|_| err("non-UTF8 panel string"))
}

fn rid01_exchange(io: &mut dyn HidIo, cmd: &[u8]) -> io::Result<[u8; 64]> {
    let req = encode_rid01_get(cmd)?;
    io.write(&req)?;
    let mut r = [0u8; 64];
    let n = io.read(&mut r, HID_TIMEOUT)?;
    if n != 64 {
        return Err(err(format!("unexpected RID 0x01 response size {n}")));
    }
    Ok(r)
}

/// Live-query running scaler identity on 1462:3FA4 IF0 Report ID `0x01` (§4.2).
pub fn query_running_info(io: &mut dyn HidIo) -> io::Result<RunningInfo> {
    let fw_version = decode_rid01_fw_version(&rid01_exchange(io, b"58001<0")?)?;
    let model_index = decode_rid01_model_index(&rid01_exchange(io, b"5800140")?)?;
    let controller = decode_rid01_controller(&rid01_exchange(io, b"5800150")?)?;
    let panel = decode_rid01_panel(&rid01_exchange(io, b"58001?0")?)?;
    Ok(RunningInfo {
        fw_version,
        model_index,
        controller,
        panel,
    })
}

// ---------------------------------------------------------------------------
// Write authorization
// ---------------------------------------------------------------------------

/// Token proving the flash orchestrator passed every §11.4 gate.
/// Cannot be constructed outside this crate.
pub struct WriteAuth {
    _priv: (),
}

impl WriteAuth {
    pub(crate) fn new() -> Self {
        Self { _priv: () }
    }
}

/// Hard address blocklist: bank 0 (bootloader), banks 123/125/127 (OPEN
/// roles, always preserved), and anything outside the authorized range.
pub fn guard_range(addr: u32, len: u32, allowed: (u32, u32)) -> io::Result<()> {
    let end = addr.checked_add(len).ok_or_else(|| err("address overflow"))?;
    if addr < allowed.0 || end > allowed.1 || len == 0 {
        return Err(err(format!(
            "write range {addr:#x}..{end:#x} outside authorized {:#x}..{:#x}",
            allowed.0, allowed.1
        )));
    }
    for bank in [0u32, 123, 125, 127] {
        let b0 = bank * BANK_SIZE;
        if addr < b0 + BANK_SIZE && end > b0 {
            return Err(err(format!("write touches blocked bank {bank}")));
        }
    }
    Ok(())
}

// Positive whitelists -------------------------------------------------------

fn mcu_write_allowed(reg: u8, val: u8, write_phase: bool) -> bool {
    match reg {
        0x6F => val == 0x81, // ISP channel enable
        0x60 => {
            let read_ops = [0x60, 0x47, 0x5A, 0x5B, 0x5C, 0x5D, 0x42, 0x43];
            let write_ops = [0x68, 0x69, 0xB8, 0xB9];
            read_ops.contains(&val) || (write_phase && write_ops.contains(&val))
        }
        0x61 => {
            // Read-only ID + RDSR (0x05/0x35/0x15) opcodes; WRSR & erase remain write-gated.
            let read_ops = [0x9F, 0xAB, 0x90, 0x05, 0x35, 0x15];
            let write_ops = [0x01, 0x31, 0x11, 0xD8, 0x20];
            read_ops.contains(&val) || (write_phase && write_ops.contains(&val))
        }
        0x62 => write_phase && val == 0x06, // WREN opcode (§11.1 step 4)
        0x64..=0x66 => true, // address / data bytes
        0x6A => val == 0x03,        // sequential read opcode
        0x6C => val & 0xC0 == 0,    // masked read-engine control
        0x6D => write_phase && val == 0x02,
        0x71 => write_phase, // page_length - 1
        0x72..=0x74 => true, // range-CRC end address (read-only)
        0x77 | 0xEE => false, // only via authorized RMW below
        _ => false,
    }
}

fn mcu_rmw_allowed(reg: u8, mask: u8, val: u8, write_phase: bool) -> bool {
    match (reg, mask, val) {
        (0x6F, 0x7F, 0x00) => true, // non-resetting ISP exit
        (0x6F, 0xFF, 0x04) => true, // hardware range-CRC trigger (read-only)
        (0x6F, 0xFF, 0x20) => write_phase, // page program trigger
        (0x6C, 0x3F, _) => val & 0xC0 == 0,
        (0x77, 0xDF, 0x00) => write_phase,
        (0xEE, 0xFD, 0x02) => write_phase, // reset / auto-switch
        _ => false,
    }
}

fn mcu_read_allowed(reg: u8) -> bool {
    matches!(
        reg,
        0x6F | 0x60 | 0x62 | 0x67 | 0x68 | 0x69 | 0x6C | 0x70 | 0x75 | 0x77 | 0xEE
    )
}

fn control_write_allowed(slave: u8, payload: &[u8]) -> bool {
    match (slave, payload) {
        (0x6E, [0x71, 0x81, 0xAA, 0x34]) => true, // wake debug port A
        (0x6E, [0x23]) => true,                   // probe / restore probe
        (0x6E, [0x05, 0x00]) => true,             // legacy backup setup
        (0x6E, [0xCA, 0x00]) => true,
        (0x6E, [0xCA, 0x1E, 0x00]) => true,
        (0x6E, [0xCA]) => true,
        (0x6E, [0xCA, 0x02]) | (0x6E, [0xCA, 0x04]) => true,
        (0x6A, [0x23]) => true,
        (0x6A, [0x71, 0x01]) => true, // switch debug port back
        (0x6A, [0xCA]) => true,
        (0x6A, [0xCA, 0x01]) | (0x6A, [0xCA, 0x02]) | (0x6A, [0xCA, 0x04]) => true,
        _ => false,
    }
}

/// Scaler F4/F5 direct writes (§5.3 conditional branches only).
fn scaler_write_allowed(addr: u16, val: u8) -> bool {
    matches!((addr, val), (0x1024, 0x03..=0x04) | (0x109D, 0x03..=0x04))
}

/// Scaler RMW whitelist: (addr, mask, allowed values). `None` values means
/// any value within the mask's complement (restore of saved bytes).
fn scaler_rmw_allowed(addr: u16, mask: u8, val: u8, write_phase: bool) -> bool {
    match (addr, mask) {
        (0x7F50, 0xBE) => val == 0x40,
        (0x7F50, 0x7A) => val == 0x84,
        (0x7F53, 0xFC) => matches!(val, 0x01..=0x02),
        (0x6668, 0xFE) => val == 0x01,
        (0x7F90, 0xBF) => val == 0x40,
        (0x7F90, 0x7A) => val == 0x84,
        (0x7F94, 0xFC) => matches!(val, 0x01..=0x02),
        (0x6C68, 0xFE) => val == 0x01,
        // #WP release (val 0x01) and restore of saved low bits.
        (0x109B, 0xF0) => write_phase && val & 0xF0 == 0,
        (0x223B, 0xFE) => write_phase && val & 0xFE == 0,
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// Tunnel
// ---------------------------------------------------------------------------

pub struct Tunnel<'a> {
    io: &'a mut dyn HidIo,
    write_phase: bool,
    page: Option<u8>,
}

impl<'a> Tunnel<'a> {
    pub fn new(io: &'a mut dyn HidIo) -> Self {
        Self {
            io,
            write_phase: false,
            page: None,
        }
    }

    /// Enter the write phase only after every §11.4 gate has passed.
    pub(crate) fn set_write_phase(&mut self) {
        self.write_phase = true;
    }

    fn rx(&mut self) -> io::Result<[u8; 64]> {
        let mut b = [0u8; 64];
        let n = self.io.read(&mut b, HID_TIMEOUT)?;
        if n != 64 {
            return Err(err(format!("unexpected HID response size {n}")));
        }
        Ok(b)
    }

    fn invalidate(&mut self) {
        self.page = None;
    }

    /// Write-shaped record to a control or MCU slave, whitelist-checked.
    pub fn write_payload(&mut self, slave: u8, payload: &[u8]) -> io::Result<()> {
        let r = self.try_write_payload(slave, payload);
        if r.is_err() {
            self.invalidate();
        }
        r
    }

    fn try_write_payload(&mut self, slave: u8, payload: &[u8]) -> io::Result<()> {
        let ok = match slave {
            0x94 => {
                if payload.len() == 1 {
                    mcu_read_allowed(payload[0]) // read-request prime
                } else if payload.len() == 2 {
                    mcu_write_allowed(payload[0], payload[1], self.write_phase)
                } else {
                    false
                }
            }
            0x6E | 0x6A => control_write_allowed(slave, payload),
            _ => false,
        };
        if !ok {
            return Err(err(format!(
                "write to slave {slave:#04x} payload {:02x?} not authorized in current phase",
                payload
            )));
        }
        let rec = encode_write(slave, payload)?;
        self.io.write(&rec)?;
        let ack = self.rx()?;
        check_ack_slave(&ack, slave).map_err(|e| {
            err(format!(
                "{e} (slave {slave:#04x}, payload [{}])",
                crate::util::hex(payload)
            ))
        })
    }

    /// Multi-record read from an odd (read) slave.
    pub fn read_payload(&mut self, slave: u8, len: usize) -> io::Result<Vec<u8>> {
        let r = self.try_read_payload(slave, len);
        if r.is_err() {
            self.invalidate();
        }
        r
    }

    fn try_read_payload(&mut self, slave: u8, len: usize) -> io::Result<Vec<u8>> {
        let max = if slave == 0x95 { 256 } else { 16 };
        if !matches!(slave, 0x95 | 0x6F | 0x6B) || len == 0 || len > max {
            return Err(err(format!("read from slave {slave:#04x} len {len} not authorized")));
        }
        let req = encode_read_request(slave, len as u16)?;
        self.io.write(&req)?;
        let cnt = len.div_ceil(56);
        let mut pkts = Vec::with_capacity(cnt);
        for _ in 0..cnt {
            pkts.push(self.rx()?);
        }
        assemble_read(slave, len, &pkts)
    }

    // MCU-register class ----------------------------------------------------

    pub fn write_mcu(&mut self, reg: u8, val: u8) -> io::Result<()> {
        self.write_payload(0x94, &[reg, val])
    }

    pub fn read_mcu(&mut self, reg: u8, n: usize) -> io::Result<Vec<u8>> {
        if !mcu_read_allowed(reg) {
            return Err(err(format!("MCU register {reg:#04x} not readable")));
        }
        self.write_payload(0x94, &[reg])?;
        self.read_payload(0x95, n)
    }

    pub fn rmw_mcu(&mut self, reg: u8, mask: u8, val: u8) -> io::Result<()> {
        if !mcu_rmw_allowed(reg, mask, val, self.write_phase) {
            return Err(err(format!(
                "RMW MCU {reg:#04x} mask {mask:#04x} val {val:#04x} not authorized"
            )));
        }
        let old = self.read_mcu(reg, 1)?[0];
        let new = (old & mask) | val;
        // Authorization above covers register, mask, value and result class.
        self.io.write(&encode_write(0x94, &[reg, new])?)?;
        let ack = self.rx()?;
        check_ack_slave(&ack, 0x94)
    }

    // Scaler F4/F5 class ------------------------------------------------------

    fn select_page(&mut self, page: u8) -> io::Result<()> {
        if page == 0xFF || self.page == Some(page) {
            return Ok(());
        }
        self.io.write(&encode_write(0x94, &[0xF4, 0x9F])?)?;
        check_ack_slave(&self.rx()?, 0x94)?;
        self.io.write(&encode_write(0x94, &[0xF5, page])?)?;
        check_ack_slave(&self.rx()?, 0x94)?;
        self.page = Some(page);
        Ok(())
    }

    pub fn read_scaler(&mut self, addr: u16) -> io::Result<u8> {
        let r = self.try_read_scaler(addr);
        if r.is_err() {
            self.invalidate();
        }
        r
    }

    fn try_read_scaler(&mut self, addr: u16) -> io::Result<u8> {
        let (page, reg) = ((addr >> 8) as u8, (addr & 0xFF) as u8);
        self.select_page(page)?;
        self.io.write(&encode_write(0x94, &[0xF4, reg])?)?;
        check_ack_slave(&self.rx()?, 0x94)?;
        self.io.write(&encode_write(0x94, &[0xF5])?)?;
        check_ack_slave(&self.rx()?, 0x94)?;
        Ok(self.read_payload(0x95, 1)?[0])
    }

    pub fn write_scaler(&mut self, addr: u16, val: u8) -> io::Result<()> {
        if !scaler_write_allowed(addr, val) {
            return Err(err(format!("scaler write {addr:#06x}={val:#04x} not authorized")));
        }
        self.write_scaler_raw(addr, val)
    }

    fn write_scaler_raw(&mut self, addr: u16, val: u8) -> io::Result<()> {
        let r = (|| {
            let (page, reg) = ((addr >> 8) as u8, (addr & 0xFF) as u8);
            self.select_page(page)?;
            self.io.write(&encode_write(0x94, &[0xF4, reg])?)?;
            check_ack_slave(&self.rx()?, 0x94)?;
            self.io.write(&encode_write(0x94, &[0xF5, val])?)?;
            check_ack_slave(&self.rx()?, 0x94)
        })();
        if r.is_err() {
            self.invalidate();
        }
        r
    }

    pub fn rmw_scaler(&mut self, addr: u16, mask: u8, val: u8) -> io::Result<()> {
        if !scaler_rmw_allowed(addr, mask, val, self.write_phase) {
            return Err(err(format!(
                "RMW scaler {addr:#06x} mask {mask:#04x} val {val:#04x} not authorized"
            )));
        }
        let old = self.read_scaler(addr)?;
        self.write_scaler_raw(addr, (old & mask) | val)
    }

    // Control channel (§4.1 / §4.2) -------------------------------------------

    fn power_cycle_hint(e: io::Error) -> io::Error {
        io::Error::new(
            e.kind(),
            format!(
                "{e} — monitor control/ISP state may be stale from a prior interrupted session; power-cycle the monitor and retry"
            ),
        )
    }

    pub fn control_wake(&mut self) -> io::Result<()> {
        let payload = ddcci_payload(0x6E, &[0x71, 0x81, 0xAA]);
        self.write_payload(0x6E, &payload)
            .map_err(Self::power_cycle_hint)?;
        sleep(CTRL_DELAY);
        self.write_payload(0x6A, &[0x23])
            .map_err(Self::power_cycle_hint)?;
        sleep(CTRL_DELAY);
        self.read_payload(0x6B, 1)
            .map_err(Self::power_cycle_hint)?; // ACK required; data observed 00
        Ok(())
    }

    fn ca_query(&mut self, sub: u8, len: usize) -> io::Result<Vec<u8>> {
        self.write_payload(0x6A, &[0xCA, sub])?;
        sleep(CTRL_DELAY);
        self.write_payload(0x6A, &[0xCA])?;
        sleep(CTRL_DELAY);
        let r = self.read_payload(0x6B, len)?;
        if r[0] != 0xCA {
            return Err(Self::power_cycle_hint(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "CA {sub:02x} reply [{}] does not start with CA — never decode shifted responses",
                    crate::util::hex(&r)
                ),
            )));
        }
        Ok(r)
    }

    /// Full dual-slot query; returns (start_bank, fw_code_size, user_flag_addr)
    /// of the *inactive* slot as reported by the bootloader.
    /// Locks out interrupts across the 0x6E -> 0x6A -> 0x6E port switch so the
    /// monitor is never left stranded on debug slave 0x6A.
    pub fn dual_slot_query(&mut self) -> io::Result<(u16, u8, u32)> {
        let _sig = crate::util::defer_interrupts(crate::util::InterruptMode::Lockout);
        self.control_wake()?;
        let res = (|| -> io::Result<(u16, u8, u32)> {
            let r = self.ca_query(0x01, 2)?;
            if r != [0xCA, 0x00] {
                return Err(Self::power_cycle_hint(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "CA 01 returned [{}], expected [ca00]",
                        crate::util::hex(&r)
                    ),
                )));
            }
            let (start, size) = decode_ca02(&self.ca_query(0x02, 5)?)?;
            let flag = decode_ca04(&self.ca_query(0x04, 5)?)?;
            Ok((start, size, flag))
        })();
        match res {
            Ok(v) => {
                self.control_restore()?;
                Ok(v)
            }
            Err(e) => {
                // On a shifted reply (0x6A ACKed cleanly), switch debug port
                // back to 0x6E so the monitor isn't left stranded on 0x6A; on
                // NACK/timeout, stop immediately per §13.
                if e.kind() == io::ErrorKind::InvalidData {
                    let _ = self.control_restore();
                }
                Err(e)
            }
        }
    }

    pub fn control_restore(&mut self) -> io::Result<()> {
        self.write_payload(0x6A, &[0x71, 0x01])?;
        sleep(CTRL_DELAY);
        self.write_payload(0x6E, &[0x23])?;
        sleep(CTRL_DELAY);
        self.read_payload(0x6F, 1)?; // ACK required; observed 01
        Ok(())
    }

    /// Legacy backup-mode control setup (§4.3). Raw CA replies are preserved
    /// without decoding slot fields.
    pub fn legacy_control_setup(&mut self) -> io::Result<Vec<String>> {
        for p in [
            vec![0x05, 0x00],
            vec![0xCA, 0x00],
            vec![0xCA, 0x1E, 0x00],
            vec![0xCA],
        ] {
            self.write_payload(0x6E, &p)
                .map_err(Self::power_cycle_hint)?;
        }
        let mut raw = Vec::new();
        for sub in [0x02u8, 0x04] {
            self.write_payload(0x6E, &[0xCA, sub])
                .map_err(Self::power_cycle_hint)?;
            sleep(CTRL_DELAY);
            self.write_payload(0x6E, &[0xCA])
                .map_err(Self::power_cycle_hint)?;
            sleep(CTRL_DELAY);
            let r = self.read_payload(0x6F, 5)
                .map_err(Self::power_cycle_hint)?;
            if r[0] != 0x00 && r[0] != 0xCA {
                return Err(Self::power_cycle_hint(err(
                    "legacy CA reply has unexpected leading byte",
                )));
            }
            raw.push(crate::util::hex(&r));
        }
        Ok(raw)
    }

    // ISP entry and identification (§5, §6) ------------------------------------

    pub fn isp_enter(&mut self) -> io::Result<()> {
        for _ in 0..2 {
            self.write_mcu(0x6F, 0x81)?;
            let st = self.read_mcu(0x6F, 1)?[0];
            if st & 0x80 != 0 {
                return Ok(());
            }
        }
        Err(Self::power_cycle_hint(err(
            "ISP channel not enabled after 2 attempts",
        )))
    }

    pub fn identify_scaler(&mut self) -> io::Result<(u8, u8)> {
        let id0 = self.read_scaler(0x0000)?;
        let idf = self.read_scaler(0x000F)?;
        let ok = (id0 == 0x14 || ((id0 & 0xC0) == 0xC0 && (id0 & 0x3F) == 0x14))
            && (idf & 0xF0) == 0x10;
        if !ok {
            return Err(err(format!(
                "scaler ID {id0:#04x}/{idf:#04x} is not the RTD2739-compatible class (type 0x47)"
            )));
        }
        Ok((id0, idf))
    }

    /// Conditional scaler-register branches (§5.3), runtime values only.
    pub fn scaler_branches(&mut self) -> io::Result<()> {
        let r = self.read_scaler(0x6666)?;
        if r & 0x08 != 0 {
            if r & 0x04 != 0 {
                self.rmw_scaler(0x7F50, 0xBE, 0x40)?;
            } else {
                self.write_scaler(0x1024, if r & 0x01 != 0 { 0x03 } else { 0x04 })?;
                self.rmw_scaler(0x7F53, 0xFC, if r & 0x02 != 0 { 0x01 } else { 0x02 })?;
                self.rmw_scaler(0x7F50, 0x7A, 0x84)?;
            }
            self.rmw_scaler(0x6668, 0xFE, 0x01)?;
        }
        let r2 = self.read_scaler(0x6C66)?;
        if r2 & 0x08 != 0 {
            if r2 & 0x04 != 0 {
                self.rmw_scaler(0x7F90, 0xBF, 0x40)?;
            } else {
                self.write_scaler(0x109D, if r2 & 0x01 != 0 { 0x03 } else { 0x04 })?;
                self.rmw_scaler(0x7F94, 0xFC, if r2 & 0x02 != 0 { 0x01 } else { 0x02 })?;
                self.rmw_scaler(0x7F90, 0x7A, 0x84)?;
            }
            self.rmw_scaler(0x6C68, 0xFE, 0x01)?;
        }
        Ok(())
    }

    fn wait_idle_60(&mut self) -> io::Result<()> {
        self.poll_mcu(0x60, 0x01, false)
    }

    /// Bounded completion poll: 20,000 iterations, 2 ms between unsuccessful
    /// polls; fatal on I/O error or timeout (§3.2, §11.2).
    fn poll_mcu(&mut self, reg: u8, mask: u8, want_set: bool) -> io::Result<()> {
        for _ in 0..MAX_POLLS {
            let v = self.read_mcu(reg, 1)?[0];
            if ((v & mask) != 0) == want_set {
                return Ok(());
            }
            sleep(POLL_DELAY);
        }
        Err(err(format!("timeout waiting for MCU {reg:#04x} mask {mask:#04x}")))
    }

    /// Both flash identification sequences (§6) without rejecting unknown JEDEC
    /// parts (used by `scaler info --isp` to report non-GD25Q64C chips).
    pub fn identify_flash_raw(&mut self) -> io::Result<[u8; 8]> {
        let jedec = |t: &mut Self| -> io::Result<[u8; 3]> {
            t.write_mcu(0x60, 0x60)?;
            t.write_mcu(0x61, 0x9F)?;
            t.write_mcu(0x60, 0x47)?;
            t.wait_idle_60()?;
            Ok([
                t.read_mcu(0x67, 1)?[0],
                t.read_mcu(0x68, 1)?[0],
                t.read_mcu(0x69, 1)?[0],
            ])
        };
        let j1 = jedec(self)?;
        // Release from power-down.
        self.write_mcu(0x60, 0x5A)?;
        self.write_mcu(0x61, 0xAB)?;
        self.write_mcu(0x64, 0)?;
        self.write_mcu(0x65, 0)?;
        self.write_mcu(0x66, 0)?;
        self.write_mcu(0x60, 0x5B)?;
        self.wait_idle_60()?;
        let b3 = self.read_mcu(0x67, 1)?[0];
        // Legacy identification.
        let j2 = jedec(self)?;
        self.write_mcu(0x60, 0x5C)?;
        self.write_mcu(0x61, 0x90)?;
        self.write_mcu(0x64, 0)?;
        self.write_mcu(0x65, 0)?;
        self.write_mcu(0x66, 0)?;
        self.write_mcu(0x60, 0x5D)?;
        self.wait_idle_60()?;
        let _discard = self.read_mcu(0x67, 1)?;
        let last = self.read_mcu(0x68, 1)?[0];
        Ok([j1[0], j1[1], j1[2], b3, j2[0], j2[1], j2[2], last])
    }

    /// Both flash identification sequences (§6). Returns the eight-byte
    /// operation-order sequence; requires JEDEC C8 40 17 in both groups.
    pub fn identify_flash(&mut self) -> io::Result<[u8; 8]> {
        let fid = self.identify_flash_raw()?;
        if fid[0..3] != JEDEC_GD25Q64C || fid[4..7] != JEDEC_GD25Q64C {
            return Err(err(format!(
                "flash JEDEC {:02x?}/{:02x?} != GD25Q64C C8 40 17 — stopping",
                &fid[0..3],
                &fid[4..7]
            )));
        }
        Ok(fid)
    }

    /// Read-only SPI status register inspection (`0x05`, `0x35`, `0x15`).
    pub fn read_sr_ro(&mut self, op: u8) -> io::Result<u8> {
        if !matches!(op, 0x05 | 0x35 | 0x15) {
            return Err(err("bad RDSR opcode"));
        }
        self.write_mcu(0x60, 0x42)?;
        self.write_mcu(0x61, op)?;
        self.write_mcu(0x60, 0x43)?;
        self.wait_idle_60()?;
        Ok(self.read_mcu(0x67, 1)?[0])
    }

    // Sequential read engine (§7) ----------------------------------------------

    fn read_setup(&mut self, a: u32) -> io::Result<()> {
        let (bank, off) = predecessor(a);
        self.write_mcu(0x64, bank)?;
        self.write_mcu(0x65, (off >> 8) as u8)?;
        self.write_mcu(0x66, (off & 0xFF) as u8)?;
        self.write_mcu(0x6A, 0x03)?;
        let c = self.read_mcu(0x6C, 1)?[0] & 0x3F;
        self.write_mcu(0x6C, c)?;
        self.read_mcu(0x70, 1)?; // prime, discard
        Ok(())
    }

    /// Read `len` bytes at `a` in <=4 KiB setup blocks, 256-byte reads.
    pub fn read_range(&mut self, a: u32, len: usize) -> io::Result<Vec<u8>> {
        if a >= FLASH_SIZE || len == 0 || len > (FLASH_SIZE - a) as usize {
            return Err(err(format!(
                "read range {a:#x}+{len} outside 0..0x800000"
            )));
        }
        let mut out = Vec::with_capacity(len);
        let mut addr = a;
        let mut rem = len;
        while rem > 0 {
            let n = rem.min(4096);
            self.read_setup(addr)?;
            let mut got = 0;
            while got < n {
                let chunk = (n - got).min(256);
                out.extend_from_slice(&self.read_mcu(0x70, chunk)?);
                got += chunk;
            }
            addr += n as u32;
            rem -= n;
        }
        Ok(out)
    }

    /// Address-zero overlap check (§7.3): failure is a stop condition.
    pub fn address_zero_overlap(&mut self) -> io::Result<()> {
        let x = self.read_range(1, 1)?;
        let y = self.read_range(0, 2)?;
        if x[0] != y[1] {
            return Err(err("address-zero overlap failed — byte zero cannot be trusted"));
        }
        Ok(())
    }

    /// Non-resetting ISP exit (§11.1 step 9, first form).
    pub fn exit_isp_nonreset(&mut self) -> io::Result<()> {
        self.rmw_mcu(0x6F, 0x7F, 0x00)?;
        sleep(CTRL_DELAY);
        self.write_payload(0x6E, &[0x23])?;
        sleep(CTRL_DELAY);
        self.read_payload(0x6F, 1)?;
        Ok(())
    }

    // Gated write operations (§11) ----------------------------------------------

    pub fn three_byte_check(&mut self, _auth: &WriteAuth) -> io::Result<()> {
        self.rmw_mcu(0x77, 0xDF, 0x00)?;
        if self.read_mcu(0x77, 1)?[0] & 0x08 != 0 {
            return Err(err("flash not in 3-byte addressing mode"));
        }
        Ok(())
    }

    pub fn read_sr(&mut self, _auth: &WriteAuth, op: u8) -> io::Result<u8> {
        self.read_sr_ro(op)
    }

    fn wrsr(&mut self, _auth: &WriteAuth, op: u8, val: u8) -> io::Result<()> {
        if !matches!(op, 0x01 | 0x31 | 0x11) {
            return Err(err("bad WRSR opcode"));
        }
        self.write_mcu(0x60, 0x68)?;
        self.write_mcu(0x61, op)?;
        self.write_mcu(0x64, val)?;
        self.write_mcu(0x60, 0x69)?;
        self.wait_idle_60()
    }

    /// Release hardware #WP; returns saved (0x109B, 0x223B) for restore.
    pub fn wp_release(&mut self, auth: &WriteAuth) -> io::Result<(u8, u8)> {
        let a = self.read_scaler(0x109B)?;
        let b = self.read_scaler(0x223B)?;
        self.rmw_scaler(0x109B, 0xF0, 0x01)?;
        if let Err(e) = self.rmw_scaler(0x223B, 0xFE, 0x01) {
            let _ = self.rmw_scaler(0x109B, 0xF0, a & 0x0F); // roll back partial release
            return Err(e);
        }
        let _ = auth;
        Ok((a, b))
    }

    pub fn wp_restore(&mut self, _auth: &WriteAuth, saved: (u8, u8)) -> io::Result<()> {
        // Reverse of release order (spec §11.1 step 8): drive #WP low before
        // restoring the pin mux. Attempt both so a single failure leaves the
        // other register restored.
        let r1 = self.rmw_scaler(0x223B, 0xFE, saved.1 & 0x01);
        let r2 = self.rmw_scaler(0x109B, 0xF0, saved.0 & 0x0F);
        r1.and(r2)
    }

    pub fn sr_unprotect(&mut self, auth: &WriteAuth, sr3_saved: u8) -> io::Result<()> {
        // Ensure WREN opcode register 0x62 == 0x06 before any WRSR/erase/program.
        self.write_mcu(0x62, 0x06)?;
        let wren = self.read_mcu(0x62, 1)?[0];
        if wren != 0x06 {
            return Err(err(format!("WREN opcode reg 0x62 read-back {wren:#04x} != 0x06")));
        }
        self.wrsr(auth, 0x01, 0x00)?;
        self.wrsr(auth, 0x31, 0x00)?;
        self.wrsr(auth, 0x11, sr3_saved)?;
        let sr1 = self.read_sr(auth, 0x05)?;
        let sr2 = self.read_sr(auth, 0x35)?;
        if sr1 != 0x00 || sr2 != 0x00 {
            return Err(err(format!("WRSR unprotect read-back {sr1:#04x}/{sr2:#04x} != 00/00")));
        }
        Ok(())
    }

    pub fn sr_reprotect(&mut self, auth: &WriteAuth, sr: (u8, u8, u8)) -> io::Result<()> {
        // Always re-protect SR1 explicitly to 0xFC (SRP0 + BP bits) so an
        // unprotected state from an interrupted prior session is never restored.
        const PROTECTED_SR1: u8 = 0xFC;
        self.wrsr(auth, 0x01, PROTECTED_SR1)?;
        self.wrsr(auth, 0x31, sr.1)?;
        self.wrsr(auth, 0x11, sr.2)?;
        let sr1 = self.read_sr(auth, 0x05)?;
        let sr2 = self.read_sr(auth, 0x35)?;
        let sr3 = self.read_sr(auth, 0x15)?;
        // WEL/WIP (bits 1..0) are volatile; compare the protected bits.
        if (sr1 & 0xFC) != PROTECTED_SR1 {
            return Err(err(format!("SR1 re-protect read-back {sr1:#04x} != {PROTECTED_SR1:#04x}")));
        }
        if sr2 != sr.1 {
            return Err(err(format!("SR2 re-protect read-back {sr2:#04x} != saved {:#04x}", sr.1)));
        }
        if sr3 != sr.2 {
            return Err(err(format!("SR3 re-protect read-back {sr3:#04x} != saved {:#04x}", sr.2)));
        }
        Ok(())
    }

    pub fn erase_bank(&mut self, _auth: &WriteAuth, bank: u16, allowed: (u32, u32)) -> io::Result<()> {
        guard_range(bank as u32 * BANK_SIZE, BANK_SIZE, allowed)?;
        self.write_mcu(0x64, bank as u8)?;
        self.write_mcu(0x65, 0)?;
        self.write_mcu(0x66, 0)?;
        self.write_mcu(0x60, 0xB8)?;
        self.write_mcu(0x61, 0xD8)?;
        self.write_mcu(0x60, 0xB9)?;
        self.wait_idle_60()
    }

    /// 4 KiB sector erase; only ever used for the inactive slot's flag sector.
    pub fn erase_flag_sector(&mut self, _auth: &WriteAuth, flag_addr: u32, expected_sector: u16) -> io::Result<()> {
        let bank = (flag_addr >> 16) as u8;
        let sector = ((flag_addr & 0xFFFF) >> 12) as u8;
        if bank != 1 || sector != expected_sector as u8 {
            return Err(err("flag sector does not match the partition table"));
        }
        self.write_mcu(0x64, bank)?;
        self.write_mcu(0x65, sector << 4)?;
        self.write_mcu(0x66, 0)?;
        self.write_mcu(0x60, 0xB8)?;
        self.write_mcu(0x61, 0x20)?;
        self.write_mcu(0x60, 0xB9)?;
        self.wait_idle_60()
    }

    /// Hardware range CRC-8 over [start, end] inclusive (§11.2, read-only).
    pub fn range_crc(&mut self, start: u32, end: u32) -> io::Result<u8> {
        if end < start || end >= FLASH_SIZE {
            return Err(err("bad CRC range"));
        }
        self.write_mcu(0x64, (start >> 16) as u8)?;
        self.write_mcu(0x65, (start >> 8) as u8)?;
        self.write_mcu(0x66, start as u8)?;
        self.write_mcu(0x72, (end >> 16) as u8)?;
        self.write_mcu(0x73, (end >> 8) as u8)?;
        self.write_mcu(0x74, end as u8)?;
        self.rmw_mcu(0x6F, 0xFF, 0x04)?;
        self.poll_mcu(0x6F, 0x04, false)?;
        Ok(self.read_mcu(0x75, 1)?[0])
    }

    pub fn program_init(&mut self, _auth: &WriteAuth) -> io::Result<()> {
        self.write_mcu(0x6D, 0x02)
    }

    /// Page program (§11.3): data-before-address order and bounded bit polls.
    /// Callers verify written data via full-bank (or commit-flag) byte-for-byte
    /// read-back plus hardware range CRC rather than per-page read setups.
    pub fn program_page(
        &mut self,
        _auth: &WriteAuth,
        addr: u32,
        data: &[u8],
        allowed: (u32, u32),
    ) -> io::Result<()> {
        if data.is_empty() || data.len() > 256 {
            return Err(err("page length must be 1..=256"));
        }
        guard_range(addr, data.len() as u32, allowed)?;
        self.poll_mcu(0x6F, 0x10, true)?; // write buffer ready
        self.write_mcu(0x71, (data.len() - 1) as u8)?;
        // Stream [0x70] + data through the ISP data channel.
        let mut logical = Vec::with_capacity(data.len() + 1);
        logical.push(0x70);
        logical.extend_from_slice(data);
        for rec in encode_long_write(0x94, &logical) {
            self.io.write(&rec)?;
        }
        let ack = self.rx()?;
        check_ack(&ack)?;
        self.poll_mcu(0x6F, 0x20, false)?;
        self.write_mcu(0x64, (addr >> 16) as u8)?;
        self.write_mcu(0x65, (addr >> 8) as u8)?;
        self.write_mcu(0x66, addr as u8)?;
        self.rmw_mcu(0x6F, 0xFF, 0x20)?;
        self.poll_mcu(0x6F, 0x20, false)?;
        Ok(())
    }

    /// Commit the inactive slot: 5-byte flag, immediate byte-for-byte read-back
    /// and hardware range CRC 0x14.
    pub fn commit_flag(&mut self, auth: &WriteAuth, flag_addr: u32) -> io::Result<()> {
        self.program_page(auth, flag_addr, &COMMIT_FLAG, (flag_addr, flag_addr + 5))?;
        let rb = self.read_range(flag_addr, COMMIT_FLAG.len())?;
        if rb != COMMIT_FLAG {
            return Err(err(format!("commit flag read-back mismatch at {flag_addr:#x}")));
        }
        let crc = self.range_crc(flag_addr, flag_addr + 4)?;
        if crc != 0x14 {
            return Err(err(format!("commit flag range CRC {crc:#04x} != 0x14")));
        }
        Ok(())
    }

    /// MCU reset / auto-switch (bit 1 of 0xEE). The final HID write may fail
    /// with a USB disconnect as the monitor resets — that is expected.
    pub fn reset_mcu(&mut self, _auth: &WriteAuth) -> io::Result<()> {
        let old = self.read_mcu(0xEE, 1)?[0];
        let new = (old & 0xFD) | 0x02;
        match self.io.write(&encode_write(0x94, &[0xEE, new])?) {
            Ok(()) => {
                // Try to consume the ACK, but a disconnect here is normal.
                let _ = self.rx();
            }
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::BrokenPipe
                        | io::ErrorKind::ConnectionReset
                        | io::ErrorKind::Other
                        | io::ErrorKind::TimedOut
                ) => {}
            Err(e) => return Err(e),
        }
        Ok(())
    }
}
// ---------------------------------------------------------------------------
// Offline engine tests (spec §14): scripted mock HID, error injection,
// whitelist proofs, and gated write flows. No hardware.
// ---------------------------------------------------------------------------

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::rc::Rc;

    struct MockState {
        writes: Vec<Vec<u8>>,
        responses: VecDeque<io::Result<Vec<u8>>>,
        write_err: Option<io::ErrorKind>,
        write_err_after: usize,
    }

    /// Queue-scripted mock with shared state: the tunnel holds a clone while
    /// the test inspects the write log and scripts further responses.
    #[derive(Clone)]
    pub(crate) struct MockHid(Rc<RefCell<MockState>>);

    impl MockHid {
        pub(crate) fn new() -> Self {
            Self(Rc::new(RefCell::new(MockState {
                writes: Vec::new(),
                responses: VecDeque::new(),
                write_err: None,
                write_err_after: 0,
            })))
        }
        pub(crate) fn push(&self, b: &[u8]) {
            self.0.borrow_mut().responses.push_back(Ok(b.to_vec()));
        }
        pub(crate) fn ack(&self, slave: u8) {
            let mut r = [0u8; 64];
            r[0] = 0x05;
            r[3] = slave;
            r[6] = 1;
            self.push(&r);
        }
        pub(crate) fn nack(&self, slave: u8) {
            let mut r = [0u8; 64];
            r[0] = 0x05;
            r[3] = slave;
            r[6] = 0;
            self.push(&r);
        }
        pub(crate) fn read_resp(&self, slave: u8, data: &[u8]) {
            let cnt = data.len().div_ceil(56);
            for i in 0..cnt {
                let mut r = [0u8; 64];
                r[0] = 0x05;
                r[1] = cnt as u8;
                r[2] = i as u8;
                if i == 0 {
                    r[3] = slave;
                    r[4..6].copy_from_slice(&(data.len() as u16).to_le_bytes());
                    r[6] = 1;
                }
                let s = i * 56;
                let e = (s + 56).min(data.len());
                r[8..8 + (e - s)].copy_from_slice(&data[s..e]);
                self.push(&r);
            }
        }
        /// ACK for a write_mcu(reg, val).
        pub(crate) fn mwrite(&self) {
            self.ack(0x94);
        }
        /// ACK + read response for read_mcu(reg, n).
        pub(crate) fn mread(&self, data: &[u8]) {
            self.ack(0x94);
            self.read_resp(0x95, data);
        }
        pub(crate) fn idle(&self) {
            self.mread(&[0x00]);
        }
        /// Script one 4 KiB-block read setup (64/65/66/6A, 6C RMW, prime).
        pub(crate) fn setup(&self) {
            for _ in 0..4 {
                self.mwrite();
            }
            self.mread(&[0x00]); // 6C read
            self.mwrite(); // 6C write
            self.mread(&[0x00]); // prime
        }
        pub(crate) fn script_read_range(&self, data: &[u8]) {
            let mut off = 0;
            while off < data.len() {
                let n = (data.len() - off).min(4096);
                self.setup();
                let mut got = 0;
                while got < n {
                    let c = (n - got).min(256);
                    self.mread(&data[off + got..off + got + c]);
                    got += c;
                }
                off += n;
            }
        }
        /// Script one `program_page` (no read-back).
        pub(crate) fn script_program_page(&self) {
            self.mread(&[0x91]); // bit7 ISP on, bit4 write buffer ready
            self.mwrite(); // 0x71
            self.ack(0x94); // long-write final ACK
            self.mread(&[0x81]); // bit7 ISP on, bit5 clear
            for _ in 0..3 { self.mwrite(); } // address 64/65/66
            self.mread(&[0x81]); // RMW read of 6F (bit7 stays set)
            self.mwrite(); // trigger write (0xA1)
            self.mread(&[0x81]); // bit5 clear
        }
        /// Script one `range_crc` returning `crc`.
        pub(crate) fn script_range_crc(&self, crc: u8) {
            for _ in 0..6 { self.mwrite(); } // start/end 64/65/66/72/73/74
            self.mread(&[0x81]); // RMW read 6F (bit7 stays set)
            self.mwrite(); // RMW write 6F (0x85)
            self.mread(&[0x81]); // poll 6F bit2 clear
            self.mread(&[crc]); // read 75
        }
        /// Script one `read_sr` returning `val`.
        pub(crate) fn script_read_sr(&self, val: u8) {
            for _ in 0..3 { self.mwrite(); }
            self.idle();
            self.mread(&[val]);
        }
        /// Script one `wrsr`.
        pub(crate) fn script_wrsr(&self) {
            for _ in 0..4 { self.mwrite(); }
            self.idle();
        }
        /// Script one `read_scaler` (when `select_page` is true, includes F4 9F / F5 page).
        pub(crate) fn script_read_scaler(&self, select_page: bool, val: u8) {
            if select_page {
                self.ack(0x94);
                self.ack(0x94);
            }
            self.ack(0x94);
            self.ack(0x94);
            self.read_resp(0x95, &[val]);
        }
        /// Script one `rmw_scaler` (read + write on same page; select_page only on the read).
        pub(crate) fn script_rmw_scaler(&self, select_page: bool, old: u8) {
            self.script_read_scaler(select_page, old);
            self.ack(0x94);
            self.ack(0x94);
        }
        pub(crate) fn writes(&self) -> Vec<Vec<u8>> {
            self.0.borrow().writes.clone()
        }
        pub(crate) fn write_count(&self) -> usize {
            self.0.borrow().writes.len()
        }
        pub(crate) fn set_write_err_after(&self, k: io::ErrorKind, n: usize) {
            let mut s = self.0.borrow_mut();
            s.write_err = Some(k);
            s.write_err_after = n;
        }
    }

    impl HidIo for MockHid {
        fn write(&mut self, buf: &[u8]) -> io::Result<()> {
            let mut s = self.0.borrow_mut();
            if let Some(k) = s.write_err {
                if s.writes.len() >= s.write_err_after {
                    return Err(io::Error::new(k, "injected write failure"));
                }
            }
            s.writes.push(buf.to_vec());
            Ok(())
        }
        fn read(&mut self, buf: &mut [u8], _t: Duration) -> io::Result<usize> {
            let mut s = self.0.borrow_mut();
            match s.responses.pop_front() {
                Some(Ok(r)) => {
                    if r.len() > buf.len() {
                        return Err(err("mock response too large"));
                    }
                    buf[..r.len()].copy_from_slice(&r);
                    Ok(r.len())
                }
                Some(Err(e)) => Err(e),
                None => Err(io::Error::new(io::ErrorKind::TimedOut, "mock: no scripted response")),
            }
        }
    }

    #[test]
    fn read_phase_refuses_all_destructive_ops_without_io() {
        let m = MockHid::new();
        let mut io = m.clone();
        let mut t = Tunnel::new(&mut io);
        assert!(t.write_mcu(0x60, 0xB8).is_err());
        assert!(t.write_mcu(0x60, 0xB9).is_err());
        assert!(t.write_mcu(0x60, 0x68).is_err());
        assert!(t.write_mcu(0x60, 0x69).is_err());
        assert!(t.write_mcu(0x61, 0xD8).is_err());
        assert!(t.write_mcu(0x61, 0x20).is_err());
        assert!(t.write_mcu(0x61, 0x01).is_err());
        assert!(t.write_mcu(0x61, 0x31).is_err());
        assert!(t.write_mcu(0x61, 0x11).is_err());
        assert!(t.write_mcu(0x62, 0x06).is_err());
        assert!(t.write_mcu(0x6D, 0x02).is_err());
        assert!(t.write_mcu(0x71, 0x04).is_err());
        assert!(t.rmw_mcu(0xEE, 0xFD, 0x02).is_err());
        assert!(t.rmw_mcu(0x6F, 0xFF, 0x20).is_err());
        assert!(t.rmw_mcu(0x77, 0xDF, 0x00).is_err());
        assert!(t.rmw_scaler(0x109B, 0xF0, 0x01).is_err());
        assert!(t.rmw_scaler(0x223B, 0xFE, 0x01).is_err());
        assert!(t.write_scaler(0x7F50, 0x84).is_err());
        assert!(t.write_payload(0x94, &[0x70, 0xAA]).is_err());
        assert!(t.write_payload(0x6E, &[0x00]).is_err());
        assert!(t.write_payload(0x96, &[0x01]).is_err());
        assert!(t.read_payload(0x94, 1).is_err());
        assert_eq!(m.write_count(), 0, "refusals must happen before any I/O");
    }

    #[test]
    fn read_range_bounds_refused_without_io() {
        let m = MockHid::new();
        let mut io = m.clone();
        let mut t = Tunnel::new(&mut io);
        assert!(t.read_range(0x800000, 1).is_err());
        assert!(t.read_range(0x7FFFFF, 2).is_err());
        assert!(t.read_range(0, 0).is_err());
        assert!(t.read_range(0, 0x800001).is_err());
        assert_eq!(m.write_count(), 0);
    }

    #[test]
    fn read_range_sequential_and_predecessor_setup() {
        let m = MockHid::new();
        let data: Vec<u8> = (0..512u32).map(|i| (i % 251) as u8).collect();
        m.script_read_range(&data);
        let mut io = m.clone();
        let mut t = Tunnel::new(&mut io);
        assert_eq!(t.read_range(0, 512).unwrap(), data);
        let w = m.writes();
        assert_eq!(w[0][8..10], [0x64, 0xFF]);
        assert_eq!(w[1][8..10], [0x65, 0xFF]);
        assert_eq!(w[2][8..10], [0x66, 0xFF]);
        assert_eq!(w[3][8..10], [0x6A, 0x03]);
        assert!(w.iter().any(|r| r[8] == 0x70 && r[4] == 1 && r[5] == 0));
    }

    #[test]
    fn address_zero_overlap_pass_and_fail() {
        let m = MockHid::new();
        m.script_read_range(&[0x42]); // x = read_at(1,1)
        m.script_read_range(&[0x11, 0x42]); // y = read_at(0,2)
        let mut io = m.clone();
        let mut t = Tunnel::new(&mut io);
        assert!(t.address_zero_overlap().is_ok());

        let m = MockHid::new();
        m.script_read_range(&[0x42]);
        m.script_read_range(&[0x11, 0x99]); // mismatch
        let mut io = m.clone();
        let mut t = Tunnel::new(&mut io);
        assert!(t.address_zero_overlap().is_err());
    }

    #[test]
    fn nack_is_fatal_and_invalidates_page_cache() {
        let m = MockHid::new();
        // read_scaler(0x0000): page select (2 acks) + F4/F5 (2 acks) + read
        for _ in 0..4 {
            m.ack(0x94);
        }
        m.read_resp(0x95, &[0xD4]);
        let mut io = m.clone();
        let mut t = Tunnel::new(&mut io);
        assert_eq!(t.read_scaler(0x0000).unwrap(), 0xD4);
        let before = m.write_count();
        // next read on same page: NACK on the F4 write
        m.nack(0x94);
        assert!(t.read_scaler(0x000F).is_err());
        assert_eq!(m.write_count(), before + 1, "no operations after NACK");
        // cache invalidated: next read must re-select page 0
        for _ in 0..4 {
            m.ack(0x94);
        }
        m.read_resp(0x95, &[0x12]);
        assert_eq!(t.read_scaler(0x000F).unwrap(), 0x12);
        let w = m.writes();
        assert_eq!(w[before + 1][8..10], [0xF4, 0x9F], "page cache must be invalidated after error");
    }

    #[test]
    fn timeout_stops_immediately_no_retry() {
        let m = MockHid::new();
        m.ack(0x94); // enable write ACKs; status read times out (empty queue)
        let mut io = m.clone();
        let mut t = Tunnel::new(&mut io);
        let e = t.isp_enter().unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::TimedOut);
        // enable write + status read request only; no second attempt
        assert_eq!(m.write_count(), 2, "must not retry after timeout");
    }

    #[test]
    fn malformed_response_size_aborts() {
        let m = MockHid::new();
        m.push(&[0x05; 63]); // short record
        let mut io = m.clone();
        let mut t = Tunnel::new(&mut io);
        assert!(t.write_mcu(0x6F, 0x81).is_err());
    }

    #[test]
    fn page_cache_reused_until_error() {
        let m = MockHid::new();
        for _ in 0..4 {
            m.ack(0x94); // F4 9F, F5 00, F4 00, F5
        }
        m.read_resp(0x95, &[0xD4]);
        m.ack(0x94); // F4 0F (no page re-select)
        m.ack(0x94); // F5
        m.read_resp(0x95, &[0x12]);
        let mut io = m.clone();
        let mut t = Tunnel::new(&mut io);
        t.read_scaler(0x0000).unwrap();
        t.read_scaler(0x000F).unwrap();
        let selects = m.writes().iter().filter(|w| w[8..10] == [0xF4, 0x9F]).count();
        assert_eq!(selects, 1);
    }

    /// Script the full read-only backup setup + a 4 KiB read, then prove the
    /// write log contains no flash-mutating operation of any class.
    #[test]
    fn backup_mode_cannot_emit_write_ops() {
        let m = MockHid::new();
        // legacy control setup: 4 writes + 2 query pairs
        for _ in 0..4 {
            m.ack(0x6E);
        }
        for _ in 0..2 {
            m.ack(0x6E);
            m.ack(0x6E);
            m.read_resp(0x6F, &[0xCA, 0, 0, 0, 0]);
        }
        // isp_enter
        m.mwrite();
        m.mread(&[0x81]);
        // identify_scaler: page 0 select + two reads
        for _ in 0..4 {
            m.ack(0x94);
        }
        m.read_resp(0x95, &[0xD4]);
        m.ack(0x94);
        m.ack(0x94);
        m.read_resp(0x95, &[0x12]);
        // scaler_branches: reads of 0x6666 / 0x6C66, both zero
        for _ in 0..2 {
            for _ in 0..4 {
                m.ack(0x94);
            }
            m.read_resp(0x95, &[0x00]);
        }
        // identify_flash
        for _ in 0..3 { m.mwrite(); }
        m.idle();
        m.mread(&[0xC8]); m.mread(&[0x40]); m.mread(&[0x17]);
        for _ in 0..6 { m.mwrite(); }
        m.idle();
        m.mread(&[0x16]);
        for _ in 0..3 { m.mwrite(); }
        m.idle();
        m.mread(&[0xC8]); m.mread(&[0x40]); m.mread(&[0x17]);
        for _ in 0..6 { m.mwrite(); }
        m.idle();
        m.mread(&[0xC8]);
        m.mread(&[0x16]);
        // 4 KiB read
        m.script_read_range(&[0x42; 4096]);

        let mut io = m.clone();
        let mut t = Tunnel::new(&mut io);
        t.legacy_control_setup().unwrap();
        t.isp_enter().unwrap();
        t.identify_scaler().unwrap();
        t.scaler_branches().unwrap();
        let id = t.identify_flash().unwrap();
        assert_eq!(id, [0xC8, 0x40, 0x17, 0x16, 0xC8, 0x40, 0x17, 0x16]);
        assert_eq!(t.read_range(0, 4096).unwrap(), vec![0x42; 4096]);

        for w in m.writes() {
            assert_eq!(w[0], 0x05);
            assert_eq!(w[1], 0x01, "backup must never emit indexed long-write (program) reports");
            if w[3] == 0x94 {
                let n = w[4] as usize | ((w[5] as usize) << 8);
                if n == 2 {
                    let p = (w[8], w[9]);
                    let forbidden = [
                        (0x60, 0xB8), (0x60, 0xB9), (0x60, 0x68), (0x60, 0x69),
                        (0x61, 0xD8), (0x61, 0x20), (0x61, 0x01), (0x61, 0x31), (0x61, 0x11),
                        (0x6D, 0x02), (0xEE, 0x02),
                    ];
                    assert!(!forbidden.contains(&p), "forbidden op {p:02x?}");
                    assert!(!matches!(p.0, 0x62 | 0x71 | 0x72 | 0x73 | 0x74 | 0xEE));
                    if p.0 == 0x6F {
                        assert!(p.1 == 0x81 || p.1 & 0x24 == 0, "no CRC/program trigger in backup");
                    }
                }
            }
        }
    }

    #[test]
    fn gated_erase_bank_checks_bounds() {
        let m = MockHid::new();
        let mut io = m.clone();
        let mut t = Tunnel::new(&mut io);
        t.set_write_phase();
        let auth = WriteAuth::new();
        let slot_b = (0x3A0000u32, 0x720000u32);
        assert!(t.erase_bank(&auth, 0, slot_b).is_err());
        assert!(t.erase_bank(&auth, 2, slot_b).is_err());
        assert!(t.erase_bank(&auth, 123, (0, 0x800000)).is_err());
        assert_eq!(m.write_count(), 0);
        for _ in 0..6 { m.mwrite(); }
        m.idle();
        t.erase_bank(&auth, 58, slot_b).unwrap();
        let w = m.writes();
        assert_eq!(w[0][8..10], [0x64, 58]);
        assert_eq!(w[4][8..10], [0x61, 0xD8]);
    }

    #[test]
    fn gated_program_page_data_before_address() {
        let m = MockHid::new();
        let flag = COMMIT_FLAG;
        m.script_program_page();
        let mut io = m.clone();
        let mut t = Tunnel::new(&mut io);
        t.set_write_phase();
        let auth = WriteAuth::new();
        t.program_page(&auth, 0x3A0000, &flag, (0x3A0000, 0x720000)).unwrap();
        let w = m.writes();
        let pos71 = w.iter().position(|x| x[8] == 0x71).unwrap();
        let pos64 = w.iter().position(|x| x[8] == 0x64).unwrap();
        assert!(pos71 < pos64, "data-before-address order");
        let lw = w.iter().find(|x| x[4] == 6 && x[8] == 0x70).unwrap();
        assert_eq!(lw[..8], [0x05, 0x01, 0x00, 0x94, 0x06, 0x00, 0x00, 0x00]);
        assert_eq!(lw[9..14], flag);
        // no per-page read-back (0x6A=0x03 read setup must not appear)
        assert!(!w.iter().any(|x| x[8] == 0x6A && x[9] == 0x03));
        let before = m.write_count();
        assert!(t.program_page(&auth, 0x20000, &flag, (0x3A0000, 0x720000)).is_err());
        assert_eq!(m.write_count(), before);
    }

    #[test]
    fn commit_flag_readback_mismatch_is_fatal() {
        let m = MockHid::new();
        m.script_program_page();
        m.script_read_range(&[0x00; 5]); // wrong read-back
        let mut io = m.clone();
        let mut t = Tunnel::new(&mut io);
        t.set_write_phase();
        let auth = WriteAuth::new();
        assert!(t.commit_flag(&auth, 0x01F304).is_err());
    }

    #[test]
    fn commit_flag_readback_and_crc_checked() {
        let m = MockHid::new();
        let addr = 0x01F304u32;
        m.script_program_page();
        m.script_read_range(&COMMIT_FLAG);
        m.script_range_crc(0x14);
        let mut io = m.clone();
        let mut t = Tunnel::new(&mut io);
        t.set_write_phase();
        let auth = WriteAuth::new();
        t.commit_flag(&auth, addr).unwrap();
    }

    #[test]
    fn sr_unprotect_sets_wren_and_reprotect_checks_all_three() {
        let m = MockHid::new();
        // sr_unprotect: 0x62=0x06 + read 0x62 + 3 wrsr + 2 read_sr
        m.mwrite();
        m.mread(&[0x06]);
        for _ in 0..3 { m.script_wrsr(); }
        m.script_read_sr(0x00);
        m.script_read_sr(0x00);
        // sr_reprotect (even if saved SR1 was 0x00, must write 0xFC and verify SR1/SR2/SR3)
        for _ in 0..3 { m.script_wrsr(); }
        m.script_read_sr(0xFC);
        m.script_read_sr(0x00);
        m.script_read_sr(0x20);
        let mut io = m.clone();
        let mut t = Tunnel::new(&mut io);
        t.set_write_phase();
        let auth = WriteAuth::new();
        t.sr_unprotect(&auth, 0x20).unwrap();
        t.sr_reprotect(&auth, (0x00, 0x00, 0x20)).unwrap();
        let w = m.writes();
        // 0x62 = 0x06 emitted first, before WRSR 0x01
        let pos62 = w.iter().position(|x| x[8] == 0x62 && x[9] == 0x06).unwrap();
        let pos01 = w.iter().position(|x| x[8] == 0x61 && x[9] == 0x01).unwrap();
        assert!(pos62 < pos01);
        // SR1 reprotect explicitly writes 0xFC (not 0x00)
        assert!(w.iter().any(|x| x[8] == 0x64 && x[9] == 0xFC));
    }

    #[test]
    fn wp_restore_drives_223b_before_109b() {
        let m = MockHid::new();
        m.script_rmw_scaler(true, 0x01); // 0x223B (page 0x22)
        m.script_rmw_scaler(true, 0x01); // 0x109B (page 0x10)
        let mut io = m.clone();
        let mut t = Tunnel::new(&mut io);
        t.set_write_phase();
        let auth = WriteAuth::new();
        t.wp_restore(&auth, (0x00, 0x00)).unwrap();
        let pages: Vec<u8> = m
            .writes()
            .into_iter()
            .filter(|w| w[8] == 0xF5 && w[4] == 2)
            .map(|w| w[9])
            .collect();
        // First page select is 0x22, then 0x223B write; then page 0x10, then 0x109B write
        assert_eq!(pages[0], 0x22);
        assert_eq!(pages[2], 0x10);
    }

    #[test]
    fn reset_tolerates_usb_disconnect() {
        let m = MockHid::new();
        m.mread(&[0x00]); // read 0xEE
        m.set_write_err_after(io::ErrorKind::BrokenPipe, 2); // fail only the reset trigger write
        let mut io = m.clone();
        let mut t = Tunnel::new(&mut io);
        t.set_write_phase();
        let auth = WriteAuth::new();
        assert!(t.reset_mcu(&auth).is_ok());
    }

    #[test]
    fn wrsr_opcode_rejected() {
        let m = MockHid::new();
        let mut io = m.clone();
        let mut t = Tunnel::new(&mut io);
        t.set_write_phase();
        let auth = WriteAuth::new();
        assert!(t.read_sr(&auth, 0x9F).is_err());
        assert_eq!(m.write_count(), 0);
    }

    #[test]
    fn dual_slot_query_restores_port_on_shifted_reply_and_reports_hex() {
        let m = MockHid::new();
        // control_wake
        m.ack(0x6E);
        m.ack(0x6A);
        m.read_resp(0x6B, &[0x00]);
        // CA 01 returns shifted bytes [0x00, 0xCA]
        m.ack(0x6A);
        m.ack(0x6A);
        m.read_resp(0x6B, &[0x00, 0xCA]);
        // control_restore must still run
        m.ack(0x6A);
        m.ack(0x6E);
        m.read_resp(0x6F, &[0x01]);
        let mut io = m.clone();
        let mut t = Tunnel::new(&mut io);
        let e = t.dual_slot_query().unwrap_err();
        assert!(e.to_string().contains("CA 01 reply [00ca]"));
        assert!(e.to_string().contains("power-cycle the monitor"));
        assert!(m.writes().iter().any(|w| w[3] == 0x6A && w[8..10] == [0x71, 0x01]));
    }

    #[test]
    fn control_wake_nack_suggests_power_cycle() {
        let m = MockHid::new();
        m.nack(0x6E);
        let mut io = m.clone();
        let mut t = Tunnel::new(&mut io);
        let e = t.control_wake().unwrap_err();
        assert!(e.to_string().contains("slave 0x6e"));
        assert!(e.to_string().contains("power-cycle the monitor"));
        assert_eq!(m.write_count(), 1, "must stop immediately on NACK");
    }
}
