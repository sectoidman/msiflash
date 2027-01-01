//! NUC1261SE4AE control/ALED/UART MCU (docs/protocols/nuc1261-isp.md).
//!
//! APROM-mode queries (report 0x01 on 1462:3FA4), read-only LDROM round-trip,
//! and gated APROM-only NuMicro ISP update (including direct LDROM recovery
//! when 0416:3F00 is already present). LDROM and CONFIG0/CONFIG1 are never
//! written; CMD_ERASE_ALL is deliberately not implemented.

use crate::hidraw::{self, HidIo, Hidraw};
use crate::models::{self, ModelProfile};
use crate::scaler::{Tunnel, IFACE, PID, REQUIRED_REPORT_IDS, VID};
use crate::ui;
use crate::util::{self, be32, err, le16, le32, Result};
use std::fs;
use std::io;
use std::path::Path;
use std::thread::sleep;
use std::time::Duration;

pub const LDROM_VID: u16 = 0x0416;
pub const LDROM_PID: u16 = 0x3F00;
pub const PDID_NUC1261SE4AE: u32 = 0x01205206;
pub const MAX_APROM: usize = 129_024; // 0x1F800, below live CONFIG1 data-flash base
pub const MODEL_INDEX: u8 = 0xAF; // MPG 272UX / 272URX OLED

const APROM_TIMEOUT: Duration = Duration::from_millis(1000);
const LDROM_TIMEOUT: Duration = Duration::from_millis(1000);
const PROG_TIMEOUT: Duration = Duration::from_secs(10); // continuation flash writes
const ERASE_TIMEOUT: Duration = Duration::from_secs(25); // packet 0 erases APROM
const CONNECT_RETRIES: u32 = 5;
#[cfg(not(test))]
const CONNECT_RETRY_DELAY: Duration = Duration::from_millis(200);
#[cfg(test)]
const CONNECT_RETRY_DELAY: Duration = Duration::ZERO;

// ---------------------------------------------------------------------------
// APROM-mode queries (report ID 0x01)
// ---------------------------------------------------------------------------

pub fn aprom_query(io: &mut dyn HidIo, cmd: u8) -> io::Result<[u8; 64]> {
    if !matches!(cmd, 0xB0 | 0xB2) {
        return Err(err("only read-only APROM queries 0xB0/0xB2 are allowed here"));
    }
    let mut pkt = [0xFFu8; 64];
    pkt[0] = 0x01;
    pkt[1] = cmd;
    io.write(&pkt)?;
    let mut r = [0u8; 64];
    let n = io.read(&mut r, APROM_TIMEOUT)?;
    if n != 64 || r[0] != 0x01 || r[1] != 0x5A {
        return Err(err(format!(
            "bad APROM query response (n={n}, id={:#04x}, ack={:#04x})",
            r[0], r[1]
        )));
    }
    Ok(r)
}

#[derive(Debug, Clone, Copy)]
pub struct B0Info {
    pub aprom_ver: u8,
    pub board_tag: u8,
    pub ldrom_ver: u8,
    pub aprom_checksum: u32,
}

pub fn parse_b0(r: &[u8; 64]) -> B0Info {
    B0Info {
        aprom_ver: r[2],
        board_tag: r[3],
        ldrom_ver: r[4],
        aprom_checksum: be32(&r[9..13]),
    }
}

pub fn parse_b2(r: &[u8; 64]) -> u32 {
    be32(&r[2..6])
}

// ---------------------------------------------------------------------------
// APROM image validation (§2)
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub struct ApromImage {
    pub version: u8,
    pub model_index: u8,
    pub len: usize,
}

fn check_aprom_common(img: &[u8]) -> io::Result<()> {
    if img.len() > MAX_APROM || img.len() < 0x100 {
        return Err(err(format!(
            "APROM image size {} outside 0x100..={MAX_APROM}",
            img.len()
        )));
    }
    let sp = le32(&img[0..4]);
    if !(0x20000000..=0x20005000).contains(&sp) || !sp.is_multiple_of(4) {
        return Err(err(format!(
            "initial SP {sp:#010x} not in SRAM 0x20000000..0x20005000"
        )));
    }
    let reset = le32(&img[4..8]);
    if reset & 1 == 0 || (reset & !1) >= img.len() as u32 {
        return Err(err(format!(
            "Reset_Handler {reset:#010x} not a Thumb address within APROM"
        )));
    }
    for off in (8..0x40).step_by(4) {
        let v = le32(&img[off..off + 4]);
        if v != 0 && v & 1 == 0 {
            return Err(err(format!(
                "exception vector at {off:#x} lacks Thumb bit"
            )));
        }
    }
    // USB device descriptor: 18-byte descriptor (0x12, type 0x01) carrying
    // VID 0x1462 / PID 0x3FA4 at descriptor offset 8..11.
    let desc_ok = img.windows(12).any(|w| {
        w[0] == 0x12
            && w[1] == 0x01
            && w[8] == 0x62
            && w[9] == 0x14
            && w[10] == 0xA4
            && w[11] == 0x3F
    });
    if !desc_ok {
        return Err(err("no 1462:3FA4 USB device descriptor found in image"));
    }
    Ok(())
}

/// Validate a candidate APROM image against an explicit expected `model_index`.
pub fn validate_aprom_for(img: &[u8], expected_model_index: u8) -> io::Result<ApromImage> {
    check_aprom_common(img)?;
    // Model-index scan: "Inde" + model byte; version byte follows at +8.
    let mut found = None;
    for pos in util::find_all(img, b"Inde") {
        if pos + 8 < img.len() && img[pos + 4] == expected_model_index {
            found = Some((img[pos + 4], img[pos + 8]));
            break;
        }
    }
    let (model_index, version) = found.ok_or_else(|| {
        err(format!(
            "no \"Inde\" signature with expected model index {expected_model_index:#04x}"
        ))
    })?;
    Ok(ApromImage {
        version,
        model_index,
        len: img.len(),
    })
}

/// Validate an APROM image and auto-identify which supported `ModelProfile` it targets.
pub fn detect_aprom_profile(img: &[u8]) -> io::Result<(ApromImage, &'static ModelProfile)> {
    check_aprom_common(img)?;
    for pos in util::find_all(img, b"Inde") {
        if pos + 8 < img.len() {
            let idx = img[pos + 4];
            if let Some(p) = models::match_by_aprom_index(idx) {
                return Ok((
                    ApromImage {
                        version: img[pos + 8],
                        model_index: idx,
                        len: img.len(),
                    },
                    p,
                ));
            }
        }
    }
    Err(err(
        "no \"Inde\" signature matching any supported MSI monitor model index (0xAF / 0xAE)",
    ))
}

/// Validate an APROM image against the MPG 272URX profile (`0xAF`).
pub fn validate_aprom(img: &[u8]) -> io::Result<ApromImage> {
    validate_aprom_for(img, MODEL_INDEX)
}

pub fn aprom_sum16(img: &[u8]) -> u16 {
    img.iter().fold(0u16, |a, &b| a.wrapping_add(b as u16))
}

// ---------------------------------------------------------------------------
// LDROM NuMicro USB-HID ISP framing (§4.1)
// ---------------------------------------------------------------------------

pub fn ldrom_packet(cmd: u32, packno: u32, payload: &[u8]) -> io::Result<[u8; 64]> {
    if payload.len() > 56 {
        return Err(err("LDROM payload max 56 bytes"));
    }
    let mut p = [0u8; 64];
    p[0..4].copy_from_slice(&cmd.to_le_bytes());
    p[4..8].copy_from_slice(&packno.to_le_bytes());
    p[8..8 + payload.len()].copy_from_slice(payload);
    Ok(p)
}

pub fn packet_checksum(p: &[u8; 64]) -> u16 {
    p.iter().fold(0u16, |a, &b| a.wrapping_add(b as u16))
}

pub fn verify_response(req: &[u8; 64], resp: &[u8; 64]) -> io::Result<()> {
    if le16(&resp[0..2]) != packet_checksum(req) {
        return Err(err(
            "LDROM response checksum mismatch — aborting (no guessed resend)",
        ));
    }
    if resp[2..4] != [0, 0] {
        return Err(err("LDROM response reserved bytes nonzero"));
    }
    if le32(&resp[4..8]) != le32(&req[4..8]).wrapping_add(1) {
        return Err(err("LDROM response packet number mismatch — aborting"));
    }
    Ok(())
}

pub struct Ldrom<'a> {
    io: &'a mut dyn HidIo,
    packno: u32,
}

impl<'a> Ldrom<'a> {
    pub fn new(io: &'a mut dyn HidIo) -> Self {
        Self { io, packno: 1 }
    }

    fn exchange(&mut self, cmd: u32, payload: &[u8], timeout: Duration) -> io::Result<[u8; 64]> {
        let pkt = ldrom_packet(cmd, self.packno, payload)?;
        // hidraw: unnumbered reports need a leading 0x00 report ID (65 bytes).
        let mut w = [0u8; 65];
        w[1..].copy_from_slice(&pkt);
        self.io.write(&w)?;
        let mut r = [0u8; 64];
        let n = self.io.read(&mut r, timeout)?;
        if n != 64 {
            return Err(err(format!("LDROM response size {n} != 64")));
        }
        verify_response(&pkt, &r)?;
        self.packno += 2;
        Ok(r)
    }

    /// Retry `CMD_CONNECT` several times on timeout to tolerate USB enumeration
    /// settle time; checksum/framing/other errors abort immediately.
    pub fn connect(&mut self) -> io::Result<()> {
        for attempt in 0..CONNECT_RETRIES {
            match self.exchange(0xAE, &[], LDROM_TIMEOUT) {
                Ok(_) => return Ok(()),
                Err(e) if e.kind() == io::ErrorKind::TimedOut && attempt + 1 < CONNECT_RETRIES => {
                    sleep(CONNECT_RETRY_DELAY);
                }
                Err(e) => return Err(e),
            }
        }
        unreachable!()
    }

    pub fn sync(&mut self) -> io::Result<()> {
        self.exchange(0xA4, &self.packno.to_le_bytes(), LDROM_TIMEOUT)
            .map(|_| ())
    }

    pub fn fwver(&mut self) -> io::Result<u8> {
        Ok(self.exchange(0xA6, &[], LDROM_TIMEOUT)?[8])
    }

    pub fn devid(&mut self) -> io::Result<u32> {
        Ok(le32(&self.exchange(0xB1, &[], LDROM_TIMEOUT)?[8..12]))
    }

    pub fn config(&mut self) -> io::Result<(u32, u32)> {
        let r = self.exchange(0xA2, &[], LDROM_TIMEOUT)?;
        Ok((le32(&r[8..12]), le32(&r[12..16])))
    }

    /// Reboot into APROM; no response is expected.
    pub fn run_aprom(&mut self) -> io::Result<()> {
        let pkt = ldrom_packet(0xAB, self.packno, &[])?;
        let mut w = [0u8; 65];
        w[1..].copy_from_slice(&pkt);
        self.io.write(&w)
    }

    /// Stream a validated APROM image; returns the device-reported sum16.
    /// Only called from the gated flash orchestrator.
    pub(crate) fn update_aprom(&mut self, img: &[u8]) -> io::Result<u16> {
        let mut payload = Vec::with_capacity(56);
        payload.extend_from_slice(&0u32.to_le_bytes()); // start_addr = 0
        payload.extend_from_slice(&(img.len() as u32).to_le_bytes());
        payload.extend_from_slice(&img[..48]);
        let sp = ui::spinner("Erasing APROM & writing first 48 B (up to 25 s)…");
        self.exchange(0xA0, &payload, ERASE_TIMEOUT)?;
        sp.finish();
        let pb = ui::bytes_bar(img.len() as u64, "APROM");
        pb.set_position(48);
        let mut off = 48;
        let mut last = [0u8; 64];
        while off < img.len() {
            let n = (img.len() - off).min(56);
            last = match self.exchange(0x00000000, &img[off..off + n], PROG_TIMEOUT) {
                Ok(r) => r,
                Err(e) => {
                    pb.finish_and_clear();
                    return Err(e);
                }
            };
            off += n;
            pb.set_position(off as u64);
        }
        pb.finish_and_clear();
        let sum = le16(&last[8..10]);
        if sum != aprom_sum16(img) {
            return Err(err(format!(
                "device APROM sum16 {sum:#06x} != image sum16 {:#06x}",
                aprom_sum16(img)
            )));
        }
        Ok(sum)
    }
}

// ---------------------------------------------------------------------------
// Orchestration
// ---------------------------------------------------------------------------

/// Scaler bridge health probe after returning to APROM: wake control port A
/// (requires 0x6E ACK) and switch back to normal mode.
fn scaler_probe(io: &mut dyn HidIo) -> io::Result<()> {
    let _sig = util::defer_interrupts(util::InterruptMode::Lockout);
    let mut t = Tunnel::new(io);
    t.control_wake()?;
    t.control_restore()
}

/// Send 0xA0 bootloader entry, close the old 1462:3FA4 handle before waiting,
/// and wait for 0416:3F00 at the same physical USB port to become accessible.
fn enter_ldrom(mut hid: Hidraw, usb_port: Option<&str>) -> Result<Hidraw> {
    let mut pkt = [0u8; 64];
    pkt[0] = 0x01;
    pkt[1] = 0xA0;
    hid.write(&pkt)?;
    drop(hid);
    sleep(Duration::from_secs(2));
    Ok(hidraw::wait_and_open_for(
        LDROM_VID,
        LDROM_PID,
        None,
        &[],
        usb_port,
        Duration::from_secs(10),
    )?)
}

/// Read-only LDROM query session: always emits `CMD_RUN_APROM` on both success
/// and failure so the MCU is never stranded in LDROM.
pub(crate) fn ldrom_query_and_return(io: &mut dyn HidIo) -> io::Result<(u8, u32, u32, u32)> {
    let mut ld = Ldrom::new(io);
    let res = (|| -> io::Result<(u8, u32, u32, u32)> {
        ld.connect()?;
        ld.sync()?;
        let fwver = ld.fwver()?;
        let pdid = ld.devid()?;
        if pdid != PDID_NUC1261SE4AE {
            return Err(err(format!("LDROM PDID {pdid:#010x} != NUC1261SE4AE")));
        }
        let (config0, config1) = ld.config()?;
        Ok((fwver, pdid, config0, config1))
    })();
    match res {
        Ok(vals) => {
            ld.run_aprom()?;
            Ok(vals)
        }
        Err(e) => {
            let _ = ld.run_aprom();
            Err(e)
        }
    }
}

/// LDROM flash session: validates PDID, CONFIG0 (CBS/DFEN), and CONFIG1 size
/// limit before writing. On pre-write failure in normal mode (`!recovery_mode`),
/// returns to APROM so the MCU isn't stranded. On mid-write failure, leaves the
/// MCU in LDROM `0416:3F00` so the operator can immediately re-flash.
pub(crate) fn ldrom_flash_and_return(
    io: &mut dyn HidIo,
    img: &[u8],
    recovery_mode: bool,
) -> io::Result<u16> {
    let mut ld = Ldrom::new(io);
    let pre = (|| -> io::Result<(u32, u32)> {
        ld.connect()?;
        ld.sync()?;
        let ld_pdid = ld.devid()?;
        if ld_pdid != PDID_NUC1261SE4AE {
            return Err(err(format!("LDROM PDID {ld_pdid:#010x} mismatch — refusing")));
        }
        let (config0, config1) = ld.config()?;
        if (config0 & 0xC0) != 0x40 {
            return Err(err(format!(
                "CONFIG0 {config0:#010x}: CBS != 01 (LDROM boot) — cold-boot recovery not confirmed, refusing"
            )));
        }
        if config0 & 1 != 0 {
            return Err(err(format!(
                "CONFIG0 {config0:#010x}: DFEN != 0 — unexpected data-flash layout, refusing"
            )));
        }
        if img.len() > config1 as usize {
            return Err(err(format!(
                "image {} bytes exceeds CONFIG1 APROM limit {config1}",
                img.len()
            )));
        }
        Ok((config0, config1))
    })();
    let (config0, config1) = match pre {
        Ok(c) => c,
        Err(e) => {
            if !recovery_mode {
                let _ = ld.run_aprom();
            }
            return Err(e);
        }
    };
    ui::step(&format!(
        "CONFIG0={config0:#010x}  CONFIG1={config1:#010x}  ·  streaming {} bytes…",
        ui::commas(img.len())
    ));
    let dev_sum = ld.update_aprom(img).inspect_err(|_| {
        ui::warn("APROM update failed mid-stream; MCU remains in LDROM (0416:3f00) — re-run `msiflash mcu flash` to recover");
    })?;
    ld.run_aprom()?;
    Ok(dev_sum)
}

fn fmt_ver(v: u8) -> String {
    format!("V{}.{} ({v:#04x})", v >> 4, v & 0xF)
}

fn mcu_base_rows(b0: &B0Info, pdid: u32, ldrom_fwver: Option<u8>) -> Vec<(&'static str, String)> {
    let pdid_str = if pdid == PDID_NUC1261SE4AE {
        format!("{pdid:#010x}  {}", ui::badge_ok("NUC1261SE4AE"))
    } else {
        format!("{pdid:#010x}  {}", ui::badge_err("UNEXPECTED"))
    };
    let ldrom_str = match ldrom_fwver {
        Some(v) if v != b0.ldrom_ver => format!(
            "{v:#04x}  {}",
            ui::badge_warn(&format!("APROM reported {:#04x}", b0.ldrom_ver))
        ),
        Some(v) => format!("{v:#04x}"),
        None => format!("{:#04x}", b0.ldrom_ver),
    };
    vec![
        ("APROM Version", ui::accent(fmt_ver(b0.aprom_ver))),
        (
            "Board Tag",
            format!("{:#04x}{}", b0.board_tag, if b0.board_tag == 0x22 { "  (M22)" } else { "" }),
        ),
        ("LDROM Version", ldrom_str),
        ("APROM Sum16", format!("{:#010x}", b0.aprom_checksum)),
        ("PDID", pdid_str),
    ]
}

pub fn info(serial_opt: Option<&str>) -> Result<()> {
    let _lock = hidraw::session_lock()?;
    let mon = match models::select_monitor(serial_opt) {
        Ok(m) => m,
        Err(e) => {
            if hidraw::find(LDROM_VID, LDROM_PID, None, &[]).is_ok() {
                return Err(err(
                    "1462:3fa4 not found, but MCU is present in LDROM bootloader mode (0416:3f00) — run `msiflash mcu flash <image>` to recover",
                ).into());
            }
            return Err(e);
        }
    };
    let _sig = util::defer_interrupts(util::InterruptMode::Lockout);
    let mut hid = Hidraw::open(&mon.hidraw)?;
    let b0 = parse_b0(&aprom_query(&mut hid, 0xB0)?);
    let pdid = parse_b2(&aprom_query(&mut hid, 0xB2)?);
    let mut rows = vec![("Model", models::format_model_label(mon.profile))];
    rows.extend(mcu_base_rows(&b0, pdid, None));
    ui::card("NUC1261SE4AE · Control / ALED / UART MCU", &rows);
    if pdid != PDID_NUC1261SE4AE {
        return Err(err("unexpected MCU part").into());
    }
    Ok(())
}

/// Read-only LDROM round-trip (§4.2a): reboot to bootloader, query, return.
/// No flash writes; USB re-enumerates, DisplayPort unaffected.
pub fn ldrom_info(serial_opt: Option<&str>, yes: bool) -> Result<()> {
    let _lock = hidraw::session_lock()?;
    let mon = models::select_monitor(serial_opt)?;
    let mut confirm_rows = vec![
        ("Model", models::format_model_label(mon.profile)),
        ("Action", "Reboot MCU into LDROM bootloader (0416:3f00) and back".into()),
        ("Flash Impact", ui::badge_ok("read-only · zero flash writes")),
        ("Side Effect", "USB re-enumerates briefly; DisplayPort video unaffected".into()),
        ("Permissions", "Requires udev access for 0416:3f00 (udev/72-msi-mpg272ux.rules)".into()),
    ];
    if mon.profile.experimental {
        confirm_rows.push((
            "Warning",
            ui::badge_warn("EXPERIMENTAL model — unverified on live hardware; proceed at your own risk"),
        ));
    }
    ui::confirm_card(
        yes,
        "BOOT",
        "Gated Operation · NUC1261 LDROM Round-Trip",
        &confirm_rows,
    )?;
    let _sig = util::defer_interrupts(util::InterruptMode::Lockout);
    let mut hid = Hidraw::open(&mon.hidraw)?;
    let b0_before = parse_b0(&aprom_query(&mut hid, 0xB0)?);
    let pdid_before = parse_b2(&aprom_query(&mut hid, 0xB2)?);

    let sp = ui::spinner("Rebooting MCU into LDROM (0416:3f00) & querying config…");
    let mut ld_hid = enter_ldrom(hid, mon.hidraw.usb_port.as_deref())?;
    let query_res = ldrom_query_and_return(&mut ld_hid);
    drop(ld_hid); // close disconnected LDROM handle before waiting for APROM
    sp.finish();
    let (fwver, pdid, config0, config1) = query_res?;

    let sp2 = ui::spinner("Waiting for 1462:3fa4 to return & probing scaler bridge…");
    let mut mon_hid = hidraw::wait_and_open_for(
        VID,
        PID,
        Some(IFACE),
        REQUIRED_REPORT_IDS,
        mon.hidraw.usb_port.as_deref(),
        Duration::from_secs(15),
    )?;
    let b0_after = parse_b0(&aprom_query(&mut mon_hid, 0xB0)?);
    let pdid_after = parse_b2(&aprom_query(&mut mon_hid, 0xB2)?);
    scaler_probe(&mut mon_hid)?;
    sp2.finish();

    let cbs = (config0 >> 6) & 3;
    let cbs_str = if cbs == 1 {
        format!("{cbs}  {}", ui::badge_ok("LDROM boot (cold-boot recovery enabled)"))
    } else {
        format!("{cbs}  {}", ui::badge_err("UNEXPECTED"))
    };
    let dfen = config0 & 1;
    let dfen_str = if dfen == 0 {
        format!("{dfen}  {}", ui::badge_ok("data flash enabled"))
    } else {
        format!("{dfen}  {}", ui::badge_err("UNEXPECTED"))
    };
    let unchanged = b0_after.aprom_ver == b0_before.aprom_ver
        && b0_after.aprom_checksum == b0_before.aprom_checksum
        && pdid_after == pdid_before;
    let roundtrip_str = if unchanged {
        ui::badge_ok("APROM unchanged · scaler 0x6E ACK")
    } else {
        ui::badge_err("APROM state changed across round-trip")
    };

    let mut rows = vec![("Model", models::format_model_label(mon.profile))];
    rows.extend(mcu_base_rows(&b0_after, pdid, Some(fwver)));
    rows.extend([
        ("CONFIG0 / 1", format!("{config0:#010x}  /  {config1:#010x}")),
        ("CBS (7:6)", cbs_str),
        ("DFEN (bit 0)", dfen_str),
        ("Max APROM", format!("{} bytes ({config1:#x})", ui::commas(config1 as usize))),
        ("Round-Trip", roundtrip_str),
    ]);
    ui::card("NUC1261SE4AE · Control / ALED / UART MCU (LDROM Verified)", &rows);
    if !unchanged {
        return Err(err("APROM state changed across read-only round-trip — investigate").into());
    }
    Ok(())
}

pub fn check_image(path: &Path) -> Result<()> {
    let img = fs::read(path)?;
    let (meta, profile) = detect_aprom_profile(&img)?;
    let sum = aprom_sum16(&img);
    ui::card(
        "NUC1261SE4AE · APROM Image Validation",
        &[
            ("File", ui::bold(path.display())),
            ("Target Model", models::format_model_label(profile)),
            ("Size", format!("{} bytes (<= {} max)", ui::commas(meta.len), ui::commas(MAX_APROM))),
            ("APROM Version", ui::accent(fmt_ver(meta.version))),
            ("Model Index", format!("{:#04x}  {}", meta.model_index, ui::badge_ok("Inde marker matched"))),
            ("USB Descriptor", format!("1462:3fa4  {}", ui::badge_ok("present"))),
            ("Vectors", ui::badge_ok("valid Cortex-M0 SP/Reset/Thumb")),
            ("APROM Sum16", format!("{sum:#06x}")),
            ("SHA-256", util::sha256_hex(&img)),
            ("Status", ui::badge_ok("valid APROM image")),
        ],
    );
    Ok(())
}

/// Gated APROM-only update (§4.3). Supports normal APROM-to-LDROM entry on
/// `1462:3FA4` AND automatic LDROM recovery when `0416:3F00` is already present.
/// LDROM and CONFIG are never modified.
pub fn flash(image_path: &Path, serial_opt: Option<&str>, yes: bool) -> Result<()> {
    // Offline pre-check: validate image structure & identify target model with zero USB I/O.
    let img = fs::read(image_path)?;
    let (v, img_profile) = detect_aprom_profile(&img)?;
    let sha = util::sha256_hex(&img);
    let sum = aprom_sum16(&img);

    let _lock = hidraw::session_lock()?;
    let (mut ld_hid, recovery_mode, target_profile, usb_syspath, _sig) =
        if !hidraw::find_all(VID, PID, Some(IFACE), REQUIRED_REPORT_IDS).is_empty() {
            let mon = models::select_monitor(serial_opt)?;
            if img_profile.id != mon.profile.id {
                return Err(err(format!(
                    "cross-model refusal: image is for {} ({:#04x}), connected monitor is {} ({:#04x})",
                    img_profile.slug, img_profile.model_index, mon.profile.slug, mon.profile.model_index
                ))
                .into());
            }
            let mut hid = Hidraw::open(&mon.hidraw)?;
            let b0 = parse_b0(&aprom_query(&mut hid, 0xB0)?);
            let pdid = parse_b2(&aprom_query(&mut hid, 0xB2)?);
            if pdid != PDID_NUC1261SE4AE {
                return Err(err(format!("PDID {pdid:#010x} != NUC1261SE4AE — refusing")).into());
            }
            let mut rows = vec![
                ("Model", models::format_model_label(mon.profile)),
                ("Image", format!("{}  ({} bytes)", ui::bold(image_path.display()), ui::commas(img.len()))),
                ("SHA-256", sha.clone()),
                ("Version", format!("{}  →  {}", fmt_ver(b0.aprom_ver), ui::accent(fmt_ver(v.version)))),
                ("Expected Sum16", format!("{sum:#06x}")),
                ("Scope", "APROM only · LDROM & CONFIG0/1 are never modified".into()),
                ("Warning", ui::badge_warn("One-way — LDROM cannot read back APROM; archive current bin first")),
                ("Permissions", "Requires udev access for 0416:3f00 (udev/72-msi-mpg272ux.rules)".into()),
            ];
            if mon.profile.experimental {
                rows.push((
                    "Experimental",
                    ui::badge_warn("EXPERIMENTAL model — unverified on live hardware; proceed at your own risk"),
                ));
            }
            ui::confirm_card(
                yes,
                "FLASH",
                "Gated Operation · NUC1261 APROM Flash",
                &rows,
            )?;
            let sig = util::defer_interrupts(util::InterruptMode::Lockout);
            let sp = ui::spinner("Rebooting MCU into LDROM (0416:3f00)…");
            let ld = enter_ldrom(hid, mon.hidraw.usb_port.as_deref())?;
            sp.finish();
            (ld, false, mon.profile, mon.hidraw.usb_port, sig)
        } else if let Ok(ld_dev) = hidraw::find(LDROM_VID, LDROM_PID, None, &[]) {
            let (prof, edid_verified) = models::select_profile_for_ldrom(img_profile)?;
            if img_profile.id != prof.id {
                return Err(err(format!(
                    "cross-model refusal: image is for {} ({:#04x}), connected monitor EDID is {} ({:#04x})",
                    img_profile.slug, img_profile.model_index, prof.slug, prof.model_index
                ))
                .into());
            }
            let model_str = if edid_verified {
                models::format_model_label(prof)
            } else {
                format!(
                    "{}  {}",
                    models::format_model_label(prof),
                    ui::badge_warn("from image — no live EDID visible to cross-check")
                )
            };
            let mut rows = vec![
                ("Model", model_str),
                ("Device", ui::badge_warn("0416:3f00 LDROM already active (1462:3fa4 absent)")),
                ("Image", format!("{}  ({} bytes)", ui::bold(image_path.display()), ui::commas(img.len()))),
                ("SHA-256", sha.clone()),
                ("Target Version", ui::accent(fmt_ver(v.version))),
                ("Expected Sum16", format!("{sum:#06x}")),
                ("Scope", "APROM only · LDROM & CONFIG0/1 are never modified".into()),
            ];
            if prof.experimental {
                rows.push((
                    "Experimental",
                    ui::badge_warn("EXPERIMENTAL model — unverified on live hardware; proceed at your own risk"),
                ));
            }
            ui::confirm_card(
                yes,
                "FLASH",
                "LDROM Recovery · NUC1261 APROM Flash",
                &rows,
            )?;
            let sig = util::defer_interrupts(util::InterruptMode::Lockout);
            (Hidraw::open(&ld_dev)?, true, prof, ld_dev.usb_port, sig)
        } else {
            return Err(err(
                "neither 1462:3fa4 (APROM) nor 0416:3f00 (LDROM recovery) hidraw device found",
            )
            .into());
        };

    let dev_sum = ldrom_flash_and_return(&mut ld_hid, &img, recovery_mode)?;
    drop(ld_hid); // close disconnected LDROM handle before waiting for APROM

    let sp = ui::spinner("Waiting for 1462:3fa4 to reboot & verifying scaler bridge…");
    let mut mon_hid = hidraw::wait_and_open_for(
        VID,
        PID,
        Some(IFACE),
        REQUIRED_REPORT_IDS,
        usb_syspath.as_deref(),
        Duration::from_secs(15),
    )?;
    let b0a = parse_b0(&aprom_query(&mut mon_hid, 0xB0)?);
    let pdid_a = parse_b2(&aprom_query(&mut mon_hid, 0xB2)?);
    scaler_probe(&mut mon_hid)?;
    sp.finish();
    if b0a.aprom_ver != v.version
        || b0a.aprom_checksum != dev_sum as u32
        || pdid_a != PDID_NUC1261SE4AE
    {
        return Err(err(format!(
            "post-update verification failed: ver={:#04x} checksum={:#010x} pdid={pdid_a:#010x}",
            b0a.aprom_ver, b0a.aprom_checksum
        ))
        .into());
    }
    ui::card(
        "NUC1261SE4AE · APROM Update Complete",
        &[
            ("Model", models::format_model_label(target_profile)),
            ("APROM Version", ui::accent(fmt_ver(b0a.aprom_ver))),
            ("Checksum", format!("{:#06x}  {}", b0a.aprom_checksum, ui::badge_ok("matched"))),
            ("PDID", format!("{pdid_a:#010x}  {}", ui::badge_ok("NUC1261SE4AE"))),
            ("Scaler Bridge", ui::badge_ok("0x6E control ACK OK")),
        ],
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// Offline LDROM flow + orchestrator tests.
// ---------------------------------------------------------------------------

#[cfg(test)]
#[path = "tests/mcu.rs"]
mod tests;
