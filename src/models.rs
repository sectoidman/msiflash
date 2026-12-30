//! Static per-model profile table (docs/models.md), DRM EDID scanning,
//! non-intrusive monitor auto-detection, and interactive multi-monitor selection.

use crate::hidraw::{self, Hidraw, HidrawInfo};
use crate::scaler::{
    query_monitor_serial, query_running_info, RunningInfo, SlotIdentity, IFACE, PID,
    REQUIRED_REPORT_IDS, VID,
};
use crate::ui;
use crate::util::{self, err, Result};
use std::fs;
use std::io::{self, IsTerminal, Write};
use std::path::Path;
use std::thread::sleep;
use std::time::{Duration, Instant};

#[cfg(target_os = "macos")]
pub const SLEEP_INHIBIT_HINT: &str = "caffeinate -i";
#[cfg(not(target_os = "macos"))]
pub const SLEEP_INHIBIT_HINT: &str = "systemd-inhibit --what=sleep:idle";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModelId {
    Mpg272urx,
    Mpg322urx,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModelProfile {
    pub id: ModelId,
    pub slug: &'static str,
    pub retail_name: &'static str,
    /// True when the profile has not yet been live-verified on target hardware.
    pub experimental: bool,
    pub edid_mfg: u16,
    pub edid_product: u16,
    pub scaler_model: &'static str,
    pub scaler_panel: &'static str,
    pub model_index: u8,
    pub table_a_offset: usize,
    /// Expected downstream port of `2109:2817` carrying `1462:3FA4`, or `None`
    /// if any direct downstream port of `2109:2817` is accepted.
    pub hub_monitor_port: Option<u8>,
    pub hub_board_tag: &'static [u8],
}

pub const MPG272URX: ModelProfile = ModelProfile {
    id: ModelId::Mpg272urx,
    slug: "mpg272urx",
    retail_name: "MSI MPG 272URX QD-OLED",
    experimental: false,
    edid_mfg: 0x6936,
    edid_product: 0x4CD7,
    scaler_model: "MPG272UX OLED",
    scaler_panel: "SDC QMC265AA01-D01",
    model_index: 0xAF,
    table_a_offset: 0x00A62C,
    hub_monitor_port: Some(4),
    hub_board_tag: b"idh3552_A0______idc0097_ids0021_",
};

pub const MPG322URX: ModelProfile = ModelProfile {
    id: ModelId::Mpg322urx,
    slug: "mpg322urx",
    retail_name: "MSI MPG 322URX QD-OLED",
    experimental: true,
    edid_mfg: 0x6936,
    edid_product: 0x4DD2,
    scaler_model: "MPG322UX OLED",
    scaler_panel: "SDC QMC315AA01-D01",
    model_index: 0xAE,
    table_a_offset: 0x00A62C,
    hub_monitor_port: Some(4),
    hub_board_tag: b"idh3552_A0______idc0097_ids0021_",
};

pub const MODELS: &[ModelProfile] = &[MPG272URX, MPG322URX];

pub fn profile(id: ModelId) -> &'static ModelProfile {
    match id {
        ModelId::Mpg272urx => &MPG272URX,
        ModelId::Mpg322urx => &MPG322URX,
    }
}

/// Match a connected monitor by its non-intrusive RID 0x01 `model_index` and `panel`.
/// Both fields must agree so an unknown or mismatched unit is refused.
pub fn match_by_live(model_index: u8, panel: &str) -> Option<&'static ModelProfile> {
    MODELS
        .iter()
        .find(|m| m.model_index == model_index && m.scaler_panel == panel)
}

pub fn match_by_edid(mfg: u16, product_code: u16) -> Option<&'static ModelProfile> {
    MODELS
        .iter()
        .find(|m| m.edid_mfg == mfg && m.edid_product == product_code)
}

pub fn match_by_scaler_header(id: &SlotIdentity) -> Option<&'static ModelProfile> {
    MODELS.iter().find(|m| {
        id.model == m.scaler_model
            && id.panel == m.scaler_panel
            && id.model_index.is_none_or(|idx| idx == m.model_index)
    })
}

pub fn match_by_aprom_index(model_index: u8) -> Option<&'static ModelProfile> {
    MODELS.iter().find(|m| m.model_index == model_index)
}

pub fn format_model_label(p: &ModelProfile) -> String {
    if p.experimental {
        format!("{}  {}", p.retail_name, ui::badge_warn("EXPERIMENTAL"))
    } else {
        p.retail_name.to_string()
    }
}

// ---------------------------------------------------------------------------
// DRM EDID scanning & cross-check
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct DrmEdid {
    pub connector: String,
    pub mfg: u16,
    pub product_code: u16,
    pub raw: Vec<u8>,
}

const EDID_HEADER: [u8; 8] = [0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x00];

pub fn all_msi_edids_in(drm_root: &Path) -> Vec<DrmEdid> {
    let mut out = Vec::new();
    let Ok(rd) = fs::read_dir(drm_root) else {
        return out;
    };
    for ent in rd.flatten() {
        let Ok(blob) = fs::read(ent.path().join("edid")) else {
            continue;
        };
        if blob.len() >= 128 && blob[..8] == EDID_HEADER {
            let mfg = util::le16(&blob[8..10]);
            let product_code = util::le16(&blob[10..12]);
            if mfg == 0x6936 {
                out.push(DrmEdid {
                    connector: ent.file_name().to_string_lossy().into_owned(),
                    mfg,
                    product_code,
                    raw: blob,
                });
            }
        }
    }
    out.sort_by(|a, b| a.connector.cmp(&b.connector));
    out
}

/// Parse MSI EDID hex blobs (`<00ffffffffffff00...>`) from macOS `ioreg` output
/// (`IOMobileFramebuffer` on Apple Silicon M1–M4 or `IODisplayConnect` on Intel).
pub fn parse_ioreg_edids(text: &str) -> Vec<DrmEdid> {
    let mut out = Vec::new();
    let mut idx = 0usize;
    for line in text.lines() {
        if !line.contains("EDID") {
            continue;
        }
        let Some(start) = line.find('<') else { continue };
        let Some(rel_end) = line[start + 1..].find('>') else { continue };
        let hex = &line[start + 1..start + 1 + rel_end];
        let Ok(blob) = util::parse_hex(hex) else { continue };
        if blob.len() >= 128 && blob[..8] == EDID_HEADER {
            let mfg = util::le16(&blob[8..10]);
            let product_code = util::le16(&blob[10..12]);
            if mfg == 0x6936 && !out.iter().any(|e: &DrmEdid| e.raw == blob) {
                idx += 1;
                out.push(DrmEdid {
                    connector: format!("ioreg-{idx}"),
                    mfg,
                    product_code,
                    raw: blob,
                });
            }
        }
    }
    out
}

#[cfg(target_os = "linux")]
pub fn all_msi_edids() -> Vec<DrmEdid> {
    all_msi_edids_in(Path::new("/sys/class/drm"))
}

#[cfg(target_os = "macos")]
pub fn all_msi_edids() -> Vec<DrmEdid> {
    let mut combined = String::new();
    for class in ["IOMobileFramebuffer", "IODisplayConnect"] {
        if let Ok(out) = std::process::Command::new("ioreg")
            .args(["-lw0", "-r", "-c", class])
            .output()
        {
            if out.status.success() {
                combined.push_str(&String::from_utf8_lossy(&out.stdout));
                combined.push('\n');
            }
        }
    }
    parse_ioreg_edids(&combined)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn all_msi_edids() -> Vec<DrmEdid> {
    Vec::new()
}

pub fn live_edids_for(profile: &ModelProfile) -> Vec<DrmEdid> {
    all_msi_edids()
        .into_iter()
        .filter(|e| e.mfg == profile.edid_mfg && e.product_code == profile.edid_product)
        .collect()
}

pub fn live_edid_for(profile: &ModelProfile) -> io::Result<Vec<u8>> {
    live_edids_for(profile)
        .into_iter()
        .next()
        .map(|e| e.raw)
        .ok_or_else(|| {
            err(format!(
                "no live EDID for {} (mfg {:#06x} product {:#06x}) found in /sys/class/drm (is the monitor connected via DP/HDMI?)",
                profile.retail_name, profile.edid_mfg, profile.edid_product
            ))
        })
}

/// DisplayPort link retraining can lag USB HID re-enumeration after reset;
/// poll briefly until every matching connector's EDID matches its pre-reset
/// snapshot (handling dual identical monitors where one connector stayed up).
pub fn wait_live_edids_for(
    profile: &ModelProfile,
    expected: &[DrmEdid],
    timeout: Duration,
) -> bool {
    let start = Instant::now();
    loop {
        let cur = live_edids_for(profile);
        let all_match = !expected.is_empty()
            && expected.iter().all(|exp| {
                cur.iter()
                    .find(|c| c.connector == exp.connector)
                    .is_some_and(|c| c.raw == exp.raw)
            });
        if all_match {
            return true;
        }
        if start.elapsed() >= timeout {
            return false;
        }
        sleep(Duration::from_millis(500));
    }
}

/// Poll briefly for a single baseline EDID (used when baseline came from a saved backup file).
pub fn wait_live_edid_for(
    profile: &ModelProfile,
    expected: &[u8],
    timeout: Duration,
) -> Option<Vec<u8>> {
    let start = Instant::now();
    let mut last = None;
    loop {
        let cur = live_edids_for(profile);
        if let Some(m) = cur.iter().find(|e| e.raw == expected) {
            return Some(m.raw.clone());
        }
        if let Some(first) = cur.into_iter().next() {
            last = Some(first.raw);
        }
        if start.elapsed() >= timeout {
            return last;
        }
        sleep(Duration::from_millis(500));
    }
}

/// Cross-check a HID-detected profile against connected MSI DRM EDIDs (docs/models.md).
/// Returns `Ok(true)` if a matching EDID is present, `Ok(false)` if no MSI EDIDs are
/// visible (e.g. USB-only connection), or `Err` if only a *different* supported MSI
/// monitor's EDID is connected (mismatch).
pub fn check_edid_consistency(profile: &ModelProfile, edids: &[DrmEdid]) -> io::Result<bool> {
    if edids
        .iter()
        .any(|e| e.mfg == profile.edid_mfg && e.product_code == profile.edid_product)
    {
        return Ok(true);
    }
    let other_known: Vec<String> = edids
        .iter()
        .filter_map(|e| match_by_edid(e.mfg, e.product_code))
        .map(|m| format!("{} ({:#06x})", m.slug, m.edid_product))
        .collect();
    if !other_known.is_empty() {
        return Err(err(format!(
            "HID reports {} ({:#04x} / {}), but connected MSI EDID only shows [{}] — refusing mismatched monitor",
            profile.slug,
            profile.model_index,
            profile.scaler_panel,
            other_known.join(", ")
        )));
    }
    Ok(false)
}

// ---------------------------------------------------------------------------
// Connected monitor detection & interactive selection
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct DetectedMonitor {
    pub profile: &'static ModelProfile,
    pub hidraw: HidrawInfo,
    pub running: RunningInfo,
    /// Per-unit monitor serial (`5800130`), queried only when disambiguating
    /// multiple monitors or matching `--serial` (never written into sidecars).
    pub serial: Option<String>,
    pub edid_matched: bool,
}

fn usb_port_label(info: &HidrawInfo) -> String {
    info.usb_port_label()
}

/// Enumerate every connected `1462:3FA4` IF0 hidraw node and identify it via
/// non-intrusive RID `0x01` queries (`58001<0`, `5800140`, `5800150`, `58001?0`),
/// plus `5800130` serial when `query_serial` is true (multiple monitors or `--serial`).
/// Returns `(supported_monitors, unrecognized_descriptions)`.
pub fn detect_monitors(query_serial: bool) -> Result<(Vec<DetectedMonitor>, Vec<String>)> {
    let nodes = hidraw::find_all(VID, PID, Some(IFACE), REQUIRED_REPORT_IDS);
    let need_serial = query_serial || nodes.len() > 1;
    let edids = all_msi_edids();
    let mut supported = Vec::new();
    let mut unknown = Vec::new();

    for info in nodes {
        let mut hid = Hidraw::open(&info)?;
        let running = query_running_info(&mut hid).map_err(|e| {
            err(format!(
                "failed to identify monitor on {} ({e})",
                info.display_path
            ))
        })?;
        let serial = if need_serial {
            query_monitor_serial(&mut hid).ok().flatten()
        } else {
            None
        };
        match match_by_live(running.model_index, &running.panel) {
            Some(p) => {
                let edid_matched = check_edid_consistency(p, &edids)?;
                supported.push(DetectedMonitor {
                    profile: p,
                    hidraw: info,
                    running,
                    serial,
                    edid_matched,
                });
            }
            None => {
                unknown.push(format!(
                    "{} (model_index={:#04x}, panel={:?}, fw=FW.{})",
                    info.display_path,
                    running.model_index,
                    running.panel,
                    running.fw_version
                ));
            }
        }
    }
    Ok((supported, unknown))
}

/// Auto-detect and select the target monitor (filtering by optional `--serial`,
/// or prompting interactively when multiple supported monitors are attached).
pub fn select_monitor(explicit_serial: Option<&str>) -> Result<DetectedMonitor> {
    let (mut mons, unknown) = detect_monitors(explicit_serial.is_some())?;
    if let Some(want_sn) = explicit_serial {
        let avail: Vec<String> = mons
            .iter()
            .map(|m| {
                m.serial
                    .clone()
                    .unwrap_or_else(|| format!("(no serial on usb {})", usb_port_label(&m.hidraw)))
            })
            .collect();
        mons.retain(|m| {
            m.serial
                .as_deref()
                .is_some_and(|s| s.eq_ignore_ascii_case(want_sn))
        });
        if mons.is_empty() {
            let detail = if avail.is_empty() {
                "no supported MSI monitor detected on USB (1462:3fa4)".into()
            } else {
                format!(
                    "no connected monitor with --serial {want_sn:?} (available: {})",
                    avail.join(", ")
                )
            };
            return Err(err(detail).into());
        }
    }

    let chosen = match mons.len() {
        0 => {
            if !unknown.is_empty() {
                return Err(err(format!(
                    "unsupported 1462:3fa4 monitor detected: {} — refusing",
                    unknown.join("; ")
                ))
                .into());
            }
            return Err(err(
                "no supported MSI monitor found (1462:3fa4; udev rules installed? USB upstream connected?)",
            )
            .into());
        }
        1 => mons.pop().unwrap(),
        _ => prompt_pick_monitor(mons)?,
    };

    if !chosen.edid_matched {
        ui::warn(&format!(
            "no matching MSI EDID ({:#06x}) exposed by OS — proceeding on HID identity",
            chosen.profile.edid_product
        ));
    }
    Ok(chosen)
}

fn prompt_pick_monitor(mut mons: Vec<DetectedMonitor>) -> Result<DetectedMonitor> {
    let rows: Vec<(&str, String)> = mons
        .iter()
        .enumerate()
        .map(|(i, m)| {
            let label: &'static str = match i {
                0 => "[1]",
                1 => "[2]",
                2 => "[3]",
                3 => "[4]",
                _ => "[*]",
            };
            let sn = m
                .serial
                .as_deref()
                .map(|s| format!("  ·  S/N {s}"))
                .unwrap_or_default();
            (
                label,
                format!(
                    "{}{sn}  ·  FW.{}  ·  {} (usb {})",
                    format_model_label(m.profile),
                    m.running.fw_version,
                    m.hidraw.display_path,
                    usb_port_label(&m.hidraw)
                ),
            )
        })
        .collect();
    ui::card("Multiple Supported Monitors Detected", &rows);
    if !io::stdin().is_terminal() {
        return Err(err(
            "multiple supported monitors connected and stdin is not a terminal — pass --serial <sn>",
        )
        .into());
    }
    let max = mons.len();
    eprint!("  Select monitor [1-{max}]: ");
    io::stderr().flush()?;
    let mut line = String::new();
    io::stdin().read_line(&mut line)?;
    let idx = line
        .trim()
        .parse::<usize>()
        .ok()
        .filter(|&n| n >= 1 && n <= max)
        .ok_or_else(|| err(format!("invalid selection {:?} (expected 1..={max})", line.trim())))?;
    Ok(mons.swap_remove(idx - 1))
}

/// Resolve the target model profile when `1462:3FA4` is absent and the MCU is
/// already sitting in `0416:3F00` LDROM bootloader mode: cross-checks connected
/// MSI DRM EDID(s) (which remain active while the MCU is in LDROM), returning
/// `(profile, edid_verified)`. If no MSI EDID is visible (USB-only recovery),
/// falls back to `image_profile` with `edid_verified = false` so the
/// confirmation card warns the operator before flashing.
pub fn select_profile_for_ldrom(
    image_profile: &'static ModelProfile,
) -> Result<(&'static ModelProfile, bool)> {
    let mut matched: Vec<&'static ModelProfile> = Vec::new();
    for e in all_msi_edids() {
        if let Some(p) = match_by_edid(e.mfg, e.product_code) {
            if !matched.iter().any(|x| x.id == p.id) {
                matched.push(p);
            }
        }
    }
    let (chosen, verified) = match matched.len() {
        0 => (image_profile, false),
        1 => (matched[0], true),
        _ => {
            let rows: Vec<(&str, String)> = matched
                .iter()
                .enumerate()
                .map(|(i, p)| {
                    let k: &'static str = match i {
                        0 => "[1]",
                        1 => "[2]",
                        _ => "[*]",
                    };
                    (k, format_model_label(p))
                })
                .collect();
            ui::card("LDROM Recovery · Multiple MSI Monitors Visible via EDID", &rows);
            if !io::stdin().is_terminal() {
                return Err(err(
                    "multiple MSI monitors visible via EDID in LDROM recovery and stdin is not a terminal — disconnect other MSI monitors or run interactively",
                )
                .into());
            }
            let max = matched.len();
            eprint!("  Select monitor [1-{max}]: ");
            io::stderr().flush()?;
            let mut line = String::new();
            io::stdin().read_line(&mut line)?;
            let idx = line
                .trim()
                .parse::<usize>()
                .ok()
                .filter(|&n| n >= 1 && n <= max)
                .ok_or_else(|| err("invalid selection"))?;
            (matched[idx - 1], true)
        }
    };
    Ok((chosen, verified))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_lookup_and_cross_model_mismatch() {
        assert_eq!(
            match_by_live(0xAF, "SDC QMC265AA01-D01").map(|m| m.id),
            Some(ModelId::Mpg272urx)
        );
        assert_eq!(
            match_by_live(0xAE, "SDC QMC315AA01-D01").map(|m| m.id),
            Some(ModelId::Mpg322urx)
        );
        // Crossed model_index vs panel must be refused.
        assert!(match_by_live(0xAF, "SDC QMC315AA01-D01").is_none());
        assert!(match_by_live(0xAE, "SDC QMC265AA01-D01").is_none());
        assert!(match_by_live(0x99, "SDC QMC265AA01-D01").is_none());

        assert_eq!(match_by_edid(0x6936, 0x4CD7).map(|m| m.id), Some(ModelId::Mpg272urx));
        assert_eq!(match_by_edid(0x6936, 0x4DD2).map(|m| m.id), Some(ModelId::Mpg322urx));
        assert!(match_by_edid(0x6936, 0x9999).is_none());
        assert!(!profile(ModelId::Mpg272urx).experimental);
        assert!(profile(ModelId::Mpg322urx).experimental);
    }

    #[test]
    fn edid_consistency_catches_cross_model_mismatch() {
        let e272 = DrmEdid {
            connector: "card1-DP-1".into(),
            mfg: 0x6936,
            product_code: 0x4CD7,
            raw: vec![0; 128],
        };
        let e322 = DrmEdid {
            connector: "card1-DP-2".into(),
            mfg: 0x6936,
            product_code: 0x4DD2,
            raw: vec![0; 128],
        };
        assert!(check_edid_consistency(&MPG272URX, std::slice::from_ref(&e272)).unwrap());
        assert!(check_edid_consistency(&MPG322URX, &[e272.clone(), e322.clone()]).unwrap());
        assert!(!check_edid_consistency(&MPG322URX, &[]).unwrap());
        // HID says 322URX, only 272URX EDID connected -> refuse!
        assert!(check_edid_consistency(&MPG322URX, &[e272]).is_err());
        // HID says 272URX, only 322URX EDID connected -> refuse!
        assert!(check_edid_consistency(&MPG272URX, &[e322]).is_err());
    }

    #[test]
    fn ioreg_edid_parser_handles_apple_silicon_and_intel_output() {
        let mut raw_322 = vec![0u8; 128];
        raw_322[..16].copy_from_slice(
            &util::parse_hex("00 ff ff ff ff ff ff 00 36 69 d2 4d 01 01 01 01").unwrap(),
        );
        let hex_322 = util::hex(&raw_322);
        let sample = format!(
            "  |   \"DisplayAttributes\" = {{}}\n\
             |   \"IODisplayEDID\" = <{hex_322}>\n\
             |   \"EDID\" = <{hex_322}>\n\
             |   \"OtherEDID\" = <00ffffffffffff0010ac000001010101{}>\n",
            "00".repeat(112)
        );
        let got = parse_ioreg_edids(&sample);
        assert_eq!(got.len(), 1); // deduplicated and filtered to MSI 0x6936
        assert_eq!((got[0].mfg, got[0].product_code, got[0].raw.len()), (0x6936, 0x4DD2, 128));
    }
}
