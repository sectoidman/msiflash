//! Static per-model profile table (docs/models.md), DRM EDID scanning,
//! non-intrusive monitor auto-detection, and interactive multi-monitor selection.

use crate::hidraw::{self, Hidraw, HidrawInfo};
use crate::scaler::{query_running_info, RunningInfo, SlotIdentity, IFACE, PID, REQUIRED_REPORT_IDS, VID};
use crate::ui;
use crate::util::{self, err, Result};
use std::fs;
use std::io::{self, IsTerminal, Write};
use std::path::Path;
use std::thread::sleep;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum ModelId {
    /// MSI MPG 272URX QD-OLED (live-verified)
    Mpg272urx,
    /// MSI MPG 322URX QD-OLED (EXPERIMENTAL — unverified on live hardware)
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
    pub hub_monitor_port: Option<&'static str>,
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
    hub_monitor_port: Some("4"),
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
    hub_monitor_port: None,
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

/// Print an upfront experimental banner whenever an unverified profile is active.
pub fn warn_if_experimental(p: &ModelProfile) {
    if p.experimental {
        ui::warn(&format!(
            "EXPERIMENTAL target: {} ({}) — unverified on live hardware; proceed at your own risk",
            p.retail_name, p.slug
        ));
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

pub fn all_msi_edids() -> Vec<DrmEdid> {
    all_msi_edids_in(Path::new("/sys/class/drm"))
}

pub fn live_edid_for(profile: &ModelProfile) -> io::Result<Vec<u8>> {
    all_msi_edids()
        .into_iter()
        .find(|e| e.mfg == profile.edid_mfg && e.product_code == profile.edid_product)
        .map(|e| e.raw)
        .ok_or_else(|| {
            err(format!(
                "no live EDID for {} (mfg {:#06x} product {:#06x}) found in /sys/class/drm (is the monitor connected via DP/HDMI?)",
                profile.retail_name, profile.edid_mfg, profile.edid_product
            ))
        })
}

/// DisplayPort link retraining can lag USB HID re-enumeration after reset;
/// poll briefly for the baseline EDID before flagging a mismatch.
pub fn wait_live_edid_for(
    profile: &ModelProfile,
    expected: &[u8],
    timeout: Duration,
) -> Option<Vec<u8>> {
    let start = Instant::now();
    let mut last = None;
    loop {
        if let Ok(edid) = live_edid_for(profile) {
            if edid == expected {
                return Some(edid);
            }
            last = Some(edid);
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
    pub edid_matched: bool,
}

fn usb_port_label(info: &HidrawInfo) -> String {
    info.usb_syspath
        .as_ref()
        .and_then(|p| p.file_name())
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "unknown".into())
}

/// Enumerate every connected `1462:3FA4` IF0 hidraw node and identify it via
/// non-intrusive RID `0x01` queries (`58001<0`, `5800140`, `5800150`, `58001?0`).
/// Returns `(supported_monitors, unrecognized_descriptions)`.
pub fn detect_monitors() -> Result<(Vec<DetectedMonitor>, Vec<String>)> {
    let nodes = hidraw::find_all(VID, PID, Some(IFACE), REQUIRED_REPORT_IDS);
    let edids = all_msi_edids();
    let mut supported = Vec::new();
    let mut unknown = Vec::new();

    for info in nodes {
        let mut hid = Hidraw::open(&info)?;
        let running = query_running_info(&mut hid).map_err(|e| {
            err(format!(
                "failed to identify monitor on {} ({e})",
                info.node.display()
            ))
        })?;
        match match_by_live(running.model_index, &running.panel) {
            Some(p) => {
                let edid_matched = check_edid_consistency(p, &edids)?;
                supported.push(DetectedMonitor {
                    profile: p,
                    hidraw: info,
                    running,
                    edid_matched,
                });
            }
            None => {
                unknown.push(format!(
                    "{} (model_index={:#04x}, panel={:?}, fw=FW.{})",
                    info.node.display(),
                    running.model_index,
                    running.panel,
                    running.fw_version
                ));
            }
        }
    }
    Ok((supported, unknown))
}

/// Auto-detect and select the target monitor:
/// - If `--model` is supplied, narrows to connected monitors of that model (erroring
///   if none match).
/// - If exactly one supported monitor matches, uses it automatically.
/// - If multiple supported monitors match, prompts the user interactively on a TTY
///   (or refuses off-TTY with instructions to pass `--model`).
pub fn select_monitor(explicit: Option<ModelId>) -> Result<DetectedMonitor> {
    let (mut mons, unknown) = detect_monitors()?;
    if let Some(id) = explicit {
        let want = profile(id);
        let found_models: Vec<&str> = mons.iter().map(|m| m.profile.slug).collect();
        mons.retain(|m| m.profile.id == id);
        if mons.is_empty() {
            let detail = if found_models.is_empty() {
                "no supported MSI monitor detected on USB (1462:3fa4)".into()
            } else {
                format!(
                    "requested --model {}, but connected monitor(s) are: {}",
                    want.slug,
                    found_models.join(", ")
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

    warn_if_experimental(chosen.profile);
    if !chosen.edid_matched {
        ui::warn(&format!(
            "no matching MSI DRM EDID ({:#06x}) visible in /sys/class/drm — proceeding on HID identity",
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
            (
                label,
                format!(
                    "{}  ·  FW.{}  ·  {} (usb {})",
                    format_model_label(m.profile),
                    m.running.fw_version,
                    m.hidraw.node.display(),
                    usb_port_label(&m.hidraw)
                ),
            )
        })
        .collect();
    ui::card("Multiple Supported Monitors Detected", &rows);
    if !io::stdin().is_terminal() {
        return Err(err(
            "multiple supported monitors connected and stdin is not a terminal — pass --model <mpg272urx|mpg322urx>",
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
/// already sitting in `0416:3F00` LDROM bootloader mode: uses `--model` when
/// provided, otherwise falls back to connected MSI DRM EDID(s) (which remain
/// active while the MCU is in LDROM).
pub fn select_profile_for_ldrom(explicit: Option<ModelId>) -> Result<&'static ModelProfile> {
    if let Some(id) = explicit {
        let p = profile(id);
        warn_if_experimental(p);
        return Ok(p);
    }
    let mut matched: Vec<&'static ModelProfile> = Vec::new();
    for e in all_msi_edids() {
        if let Some(p) = match_by_edid(e.mfg, e.product_code) {
            if !matched.iter().any(|x| x.id == p.id) {
                matched.push(p);
            }
        }
    }
    let chosen = match matched.len() {
        0 => {
            return Err(err(
                "MCU is in LDROM recovery (0416:3f00) and no supported MSI DRM EDID was found — pass --model <mpg272urx|mpg322urx>",
            )
            .into());
        }
        1 => matched[0],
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
                    "multiple MSI monitors visible in LDROM recovery — pass --model <mpg272urx|mpg322urx>",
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
            matched[idx - 1]
        }
    };
    warn_if_experimental(chosen);
    Ok(chosen)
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
}
