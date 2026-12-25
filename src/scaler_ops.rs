//! Scaler backup, dual-slot inspection, and gated A/B flash orchestration.

use crate::hidraw::{self, HidIo, Hidraw};
use crate::scaler::*;
use crate::ui;
use crate::util::{self, err, Result, Sidecar};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::thread::sleep;
use std::time::{Duration, Instant};

/// Live monitor EDID from the DRM subsystem, matched by EDID product code
/// 0x4CD7 (spec §2.1). Never assume a flash offset for it.
pub fn live_edid() -> io::Result<Vec<u8>> {
    let rd = fs::read_dir("/sys/class/drm").map_err(|e| err(format!("no DRM sysfs: {e}")))?;
    for ent in rd.flatten() {
        let p = ent.path().join("edid");
        let Ok(blob) = fs::read(&p) else { continue };
        if blob.len() >= 128
            && blob[..8] == [0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x00]
            && util::le16(&blob[10..12]) == 0x4CD7
        {
            return Ok(blob);
        }
    }
    Err(err("no live EDID with product code 0x4CD7 found in /sys/class/drm (is the monitor connected via DP/HDMI?)"))
}

/// DisplayPort link retraining can lag USB HID re-enumeration after an `0xEE`
/// reset; poll briefly for the baseline EDID before flagging a mismatch.
fn wait_live_edid(expected: &[u8], timeout: Duration) -> Option<Vec<u8>> {
    let start = Instant::now();
    let mut last = None;
    loop {
        if let Ok(edid) = live_edid() {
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

/// Resolve a companion sidecar/EDID path for an existing backup: prefer the
/// appended form (`<backup>.json`), falling back to `<backup>.with_extension`
/// for dumps saved by v0.1.0.
fn find_companion(backup: &Path, suffix: &str) -> PathBuf {
    let appended = util::append_ext(backup, suffix);
    if appended.exists() {
        return appended;
    }
    let legacy = backup.with_extension(suffix.trim_start_matches('.'));
    if legacy.exists() {
        return legacy;
    }
    appended
}

fn backup_with_hid(hid: &mut Hidraw, out: &Path) -> Result<(Vec<u8>, Vec<u8>)> {
    let sidecar_path = util::append_ext(out, ".json");
    let edid_path = util::append_ext(out, ".edid");
    for p in [out, &sidecar_path, &edid_path] {
        if p.exists() {
            return Err(err(format!("refusing to overwrite existing {}", p.display())).into());
        }
    }
    let mut t = Tunnel::new(hid);

    let sp = ui::spinner("Entering ISP & verifying scaler / GD25Q64C / byte-0 overlap…");
    let legacy_raw = t.legacy_control_setup()?;
    t.isp_enter()?;
    let setup = (|| -> io::Result<((u8, u8), [u8; 8])> {
        let sid = t.identify_scaler()?;
        t.scaler_branches()?;
        let fid = t.identify_flash()?;
        t.address_zero_overlap()?;
        Ok((sid, fid))
    })();
    sp.finish();
    let (sid, fid) = match setup {
        Ok(v) => v,
        Err(e) => {
            let _ = t.exit_isp_nonreset();
            return Err(e.into());
        }
    };

    let edid_before = live_edid().ok();
    let mut dump: Vec<u8> = Vec::with_capacity(FLASH_SIZE as usize);
    let pb = ui::bytes_bar(FLASH_SIZE as u64, "Scaler 8 MiB");
    let read_result = (|| -> io::Result<()> {
        for off in (0..FLASH_SIZE).step_by(4096) {
            let d = t.read_range(off, 4096)?;
            dump.extend_from_slice(&d);
            pb.inc(4096);
        }
        Ok(())
    })();
    pb.finish_and_clear();
    if let Err(e) = read_result {
        let _ = t.exit_isp_nonreset();
        if !dump.is_empty() {
            let partial = util::append_ext(out, ".partial");
            let _ = util::write_new(&partial, &dump);
            ui::warn(&format!("partial dump preserved at {}", partial.display()));
        }
        return Err(e.into());
    }

    // Repeat-read windows: every 1 MiB boundary and the final 4 KiB (§8.4).
    // Errors here must not discard the completed dump — record and persist.
    let sp2 = ui::spinner("Verifying 8 repeat-read windows (every 1 MiB + final 4 KiB)…");
    let mut repeat_failures = Vec::new();
    let mut repeat_error: Option<String> = None;
    for off in (0x100000..0x800000u32).step_by(0x100000).chain([0x7FF000]) {
        match t.read_range(off, 4096) {
            Ok(r) => {
                if r != dump[off as usize..off as usize + 4096] {
                    repeat_failures.push(format!("{off:#x}"));
                }
            }
            Err(e) => {
                repeat_error = Some(e.to_string());
                break;
            }
        }
    }

    let not_uniform = !(dump.iter().all(|&b| b == 0x00) || dump.iter().all(|&b| b == 0xFF));
    let edid_offsets: Vec<usize> = edid_before
        .as_ref()
        .map(|e| util::find_all(&dump, e))
        .unwrap_or_default();

    let exit_result = t.exit_isp_nonreset();
    sp2.finish();
    let edid_after = live_edid().ok();
    let edid_unchanged = match (&edid_before, &edid_after) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    };

    let validated = repeat_error.is_none()
        && repeat_failures.is_empty()
        && not_uniform
        && !edid_offsets.is_empty()
        && edid_unchanged;

    let checks = serde_json::json!({
        "address_zero_overlap": true,
        "repeat_window_failures": repeat_failures,
        "repeat_read_error": repeat_error,
        "isp_exit_ok": exit_result.is_ok(),
        "not_uniform": not_uniform,
        "edid_found": !edid_offsets.is_empty(),
        "edid_offsets": edid_offsets.iter().map(|o| format!("{o:#x}")).collect::<Vec<_>>(),
        "edid_sha256": edid_before.as_ref().map(|e| util::sha256_hex(e)),
        "edid_file": edid_path.file_name().map(|n| n.to_string_lossy().into_owned()),
        "live_edid_unchanged": edid_unchanged,
        "scaler_id": [sid.0, sid.1],
        "flash_id": util::hex(&fid),
        "legacy_ca_raw": legacy_raw,
        "no_write_ops": true,
    });
    let sidecar = Sidecar::new("scaler-rtd2739", &dump, validated, checks);
    util::write_new(out, &dump)?;
    if let Some(e) = &edid_before {
        util::write_new(&edid_path, e)?;
    }
    util::write_new(&sidecar_path, serde_json::to_vec_pretty(&sidecar)?.as_slice())?;

    let repeat_str = if repeat_error.is_none() && repeat_failures.is_empty() {
        ui::badge_ok("8/8 windows matched")
    } else {
        ui::badge_err("repeat-read mismatch/error")
    };
    let edid_str = if !edid_offsets.is_empty() && edid_unchanged {
        let offs = edid_offsets
            .iter()
            .map(|o| format!("{o:#x}"))
            .collect::<Vec<_>>()
            .join(", ");
        ui::badge_ok(&format!("matched at {offs} · live EDID unchanged"))
    } else {
        ui::badge_err("EDID not found or changed")
    };
    let status = if validated {
        ui::badge_ok("validated rollback image (all integrity checks passed)")
    } else {
        ui::badge_err("NOT validated — see sidecar")
    };

    ui::card(
        "RTD2739 Scaler · 8 MiB Flash Backup",
        &[
            ("Output", ui::bold(out.display())),
            ("Sidecar", sidecar_path.display().to_string()),
            ("EDID File", if edid_before.is_some() { edid_path.display().to_string() } else { ui::dim("not available") }),
            ("Size", format!("{} bytes (8 MiB · 128 banks)", ui::commas(dump.len()))),
            ("SHA-256", ui::accent(&sidecar.sha256)),
            ("Hardware", format!("scaler {:02x}/{:02x}  ·  GD25Q64C {}", sid.0, sid.1, util::hex(&fid))),
            ("Repeat Check", repeat_str),
            ("EDID Oracle", edid_str),
            ("Status", status),
        ],
    );
    exit_result?;
    if validated {
        Ok((dump, edid_before.expect("validated requires edid_before")))
    } else {
        Err(err("backup saved but NOT a validated rollback image — see sidecar checks").into())
    }
}

pub fn backup(out: Option<&Path>) -> Result<()> {
    let out = out
        .map(Path::to_path_buf)
        .unwrap_or_else(|| util::default_backup_path("scaler_backup", &[".json", ".edid"]));
    let sidecar_path = util::append_ext(&out, ".json");
    let edid_path = util::append_ext(&out, ".edid");
    for p in [&out, &sidecar_path, &edid_path] {
        if p.exists() {
            return Err(err(format!("refusing to overwrite existing {}", p.display())).into());
        }
    }
    ui::note("full 8 MiB backup takes ~18 min — consider running under `systemd-inhibit --what=sleep:idle`");
    let _lock = hidraw::session_lock()?;
    let info = hidraw::find(VID, PID, Some(IFACE), REQUIRED_REPORT_IDS)?;
    let mut hid = Hidraw::open(&info)?;
    backup_with_hid(&mut hid, &out)?;
    Ok(())
}

fn fmt_slot_ver(id: &Option<SlotIdentity>) -> String {
    match id {
        Some(i) => format!("FW.{}", i.fw_version),
        None => "(blank)".into(),
    }
}

pub fn inspect(use_isp: bool) -> Result<()> {
    let _lock = hidraw::session_lock()?;
    let info = hidraw::find(VID, PID, Some(IFACE), REQUIRED_REPORT_IDS)?;
    let mut hid = Hidraw::open(&info)?;

    let sp = ui::spinner(if use_isp {
        "Querying live CA, per-slot flash headers (146 B) & running FW…"
    } else {
        "Querying live dual-slot status & running FW…"
    });
    // Run the 0x6E/0x6A CA query before Report ID 0x01 ASCII queries so
    // MCU-to-scaler 58001* traffic cannot collide with the debug-port wake.
    let (start, size, flag) = Tunnel::new(&mut hid).dual_slot_query()?;

    if !use_isp {
        let running = query_running_info(&mut hid)?;
        sp.finish();
        let slot_summary = match (start, flag) {
            (58, 0x01F304) => format!("Slot A {}  ·  Slot B {}", ui::badge_ok("ACTIVE"), ui::accent("TARGET")),
            (2, 0x01E304) => format!("Slot B {}  ·  Slot A {}", ui::badge_ok("ACTIVE"), ui::accent("TARGET")),
            _ => ui::badge_warn("non-standard CA slot mapping"),
        };
        ui::card(
            "RTD2739 Scaler · Dual-Slot Status",
            &[
                (
                    "Running FW",
                    format!(
                        "{}  ·  controller {}  ·  model {:#04x}",
                        ui::accent(format!("FW.{}", running.fw_version)),
                        running.controller,
                        running.model_index
                    ),
                ),
                ("Panel", running.panel),
                ("Live CA", format!("start_bank={start}  fw_code_size={size}  flag={flag:#08x}")),
                ("Slots", slot_summary),
                ("Mode", ui::badge_ok("live query (pass --isp to read both slot versions; briefly resets screen)")),
            ],
        );
        return Ok(());
    }

    let mut t = Tunnel::new(&mut hid);
    t.isp_enter()?;
    let res = (|| -> io::Result<_> {
        let sid = t.identify_scaler()?;
        t.scaler_branches()?;
        let fid = t.identify_flash()?;
        // Read only the 40 B A/B table, two 5 B flags, and two 48 B +0x00F800
        // identity headers (146 B total, ~85 ms halted in ISP).
        let table = t.read_range(TABLE_A_OFFSET as u32, 40)?;
        let a = parse_slot(&table[0..20])?;
        let b = parse_slot(&table[20..40])?;
        check_geometry(&a, &b)?;
        let fa = t.read_range(a.flag_addr(), a.flag_len as usize)?;
        let fb = t.read_range(b.flag_addr(), b.flag_len as usize)?;
        let raw_a = t.read_range(slot_identity_addr(a.start_bank), SLOT_IDENTITY_LEN)?;
        let raw_b = t.read_range(slot_identity_addr(b.start_bank), SLOT_IDENTITY_LEN)?;
        let id_a = parse_slot_identity(&raw_a)?;
        let id_b = parse_slot_identity(&raw_b)?;
        Ok((sid, fid, a, b, fa, fb, id_a, id_b))
    })();
    let exit_res = t.exit_isp_nonreset();
    let (sid, fid, a, b, fa, fb, id_a, id_b) = res?;
    exit_res?;
    let running = query_running_info(&mut hid)?;
    sp.finish();

    let inactive = if start == a.start_bank && flag == a.flag_addr() {
        "A"
    } else if start == b.start_bank && flag == b.flag_addr() {
        "B"
    } else {
        return Err(err("live CA query matches neither bank-0 slot entry").into());
    };
    let active = if inactive == "A" { "B" } else { "A" };
    let active_id = if active == "A" { &id_a } else { &id_b };
    let cross_check = match active_id {
        Some(id) if id.fw_version == running.fw_version => {
            ui::badge_ok(&format!("bank-0 table, live CA & running FW.{} all agree", running.fw_version))
        }
        Some(id) => ui::badge_warn(&format!(
            "bank-0 table agrees with CA, but active slot says FW.{} vs running FW.{}",
            id.fw_version, running.fw_version
        )),
        None => ui::badge_warn("bank-0 table agrees with CA, but active slot +0xF800 header is blank"),
    };

    ui::card(
        "RTD2739 Scaler · Dual-Slot Inspection",
        &[
            (
                "Running FW",
                format!(
                    "{}  ·  controller {}  ·  model {:#04x}",
                    ui::accent(format!("FW.{}", running.fw_version)),
                    running.controller,
                    running.model_index
                ),
            ),
            ("Panel", running.panel),
            ("Scaler ID", format!("{:02x}/{:02x}  {}", sid.0, sid.1, ui::dim("(RTD2739 class, type 0x47)"))),
            ("SPI Flash", format!("{}  {}", util::hex(&fid), ui::dim("(GD25Q64C · 8 MiB)"))),
            (
                "Slot A",
                format!(
                    "{}  banks {:>2}..{:<3}  flag @{:#08x}  [{}]  {}",
                    ui::bold(format!("{:<7}", fmt_slot_ver(&id_a))),
                    a.start_bank,
                    a.end_bank,
                    a.flag_addr(),
                    ui::hex_spaced(&fa),
                    if active == "A" { ui::badge_ok("ACTIVE") } else { ui::accent("TARGET") }
                ),
            ),
            (
                "Slot B",
                format!(
                    "{}  banks {:>2}..{:<3}  flag @{:#08x}  [{}]  {}",
                    ui::bold(format!("{:<7}", fmt_slot_ver(&id_b))),
                    b.start_bank,
                    b.end_bank,
                    b.flag_addr(),
                    ui::hex_spaced(&fb),
                    if active == "B" { ui::badge_ok("ACTIVE") } else { ui::accent("TARGET") }
                ),
            ),
            ("Live CA", format!("start_bank={start}  fw_code_size={size}  flag={flag:#08x}")),
            ("Cross-Check", cross_check),
        ],
    );
    Ok(())
}

fn verify_existing_backup(backup_path: &Path) -> Result<(SlotRecord, SlotRecord, Vec<u8>)> {
    let backup = fs::read(backup_path)?;
    if backup.len() != FLASH_SIZE as usize {
        return Err(err("backup is not a full 8 MiB image").into());
    }
    let sidecar_path = find_companion(backup_path, ".json");
    let sidecar = Sidecar::load(&sidecar_path)?;
    if !sidecar.validated || sidecar.sha256 != util::sha256_hex(&backup) || sidecar.size != backup.len() as u64 {
        return Err(err("backup sidecar missing/invalid or hash mismatch — refusing to flash").into());
    }
    let edid_path = sidecar
        .checks
        .get("edid_file")
        .and_then(|v| v.as_str())
        .and_then(|name| backup_path.parent().map(|dir| dir.join(name)))
        .filter(|p| p.exists())
        .unwrap_or_else(|| find_companion(backup_path, ".edid"));
    let baseline_edid = fs::read(&edid_path)
        .map_err(|_| err(format!("baseline EDID {} missing — refusing to flash", edid_path.display())))?;
    if sidecar.checks.get("edid_sha256").and_then(|v| v.as_str()) != Some(util::sha256_hex(&baseline_edid).as_str()) {
        return Err(err("baseline EDID does not match sidecar hash").into());
    }
    let a = parse_slot(&backup[TABLE_A_OFFSET..TABLE_A_OFFSET + 20])?;
    let b = parse_slot(&backup[TABLE_B_OFFSET..TABLE_B_OFFSET + 20])?;
    check_geometry(&a, &b)?;
    Ok((a, b, baseline_edid))
}

pub fn flash(image_path: &Path, backup_opt: Option<&Path>, yes: bool) -> Result<()> {
    // --- Offline gate 1: validated 56-bank payload --------------------------
    let image = fs::read(image_path)?;
    if image.len() != 56 * BANK_SIZE as usize {
        return Err(err(format!(
            "update payload must be exactly 56 banks ({} bytes, e.g. public V021 0x380000); never pad to 8 MiB",
            56 * BANK_SIZE
        )).into());
    }
    let img_id = validate_scaler_image(&image)?;
    let image_sha = util::sha256_hex(&image);

    // --- Offline gate 2: reuse existing verified backup or plan auto-backup --
    let (backup_path, existing, backup_row, runtime_row) = match backup_opt {
        Some(p) if p.exists() => {
            let verified = verify_existing_backup(p)?;
            (
                p.to_path_buf(),
                Some(verified),
                format!("{}  {}", p.display(), ui::badge_ok("existing verified")),
                "~11–12 min · run under `systemd-inhibit --what=sleep:idle`".into(),
            )
        }
        Some(p) => {
            for ext in [".json", ".edid"] {
                let c = util::append_ext(p, ext);
                if c.exists() {
                    return Err(err(format!("refusing to overwrite existing {}", c.display())).into());
                }
            }
            (
                p.to_path_buf(),
                None,
                format!("{}  (will save verified 8 MiB dump first)", p.display()),
                "~30 min (~18 min backup + ~11–12 min flash) · use `systemd-inhibit --what=sleep:idle`".into(),
            )
        }
        None => {
            let p = util::default_backup_path("scaler_backup", &[".json", ".edid"]);
            (
                p.clone(),
                None,
                format!("{}  (will auto-save verified 8 MiB dump first)", p.display()),
                "~30 min (~18 min backup + ~11–12 min flash) · use `systemd-inhibit --what=sleep:idle`".into(),
            )
        }
    };

    ui::confirm_card(
        yes,
        "FLASH",
        "Gated Operation · RTD2739 Scaler A/B Flash",
        &[
            ("Image", format!("{}  ({} bytes · 56 banks)", ui::bold(image_path.display()), ui::commas(image.len()))),
            (
                "Payload ID",
                format!(
                    "{}  ·  {}  ·  {}",
                    ui::accent(format!("FW.{}", img_id.fw_version)),
                    img_id.model,
                    img_id.panel
                ),
            ),
            ("SHA-256", image_sha),
            ("Target", "inactive slot (live CA; active slot & bank 0 locked)".into()),
            ("Backup", backup_row),
            ("Runtime", runtime_row),
        ],
    )?;

    // --- Live gates + optional backup + ISP flash + reset -------------------
    let _lock = hidraw::session_lock()?;
    let info = hidraw::find(VID, PID, Some(IFACE), REQUIRED_REPORT_IDS)?;
    let mut hid = Hidraw::open(&info)?;
    let took_backup = existing.is_none();
    let (a, b, baseline_edid) = match existing {
        Some(v) => v,
        None => {
            let (dump, edid) = backup_with_hid(&mut hid, &backup_path)?;
            let a = parse_slot(&dump[TABLE_A_OFFSET..TABLE_A_OFFSET + 20])?;
            let b = parse_slot(&dump[TABLE_B_OFFSET..TABLE_B_OFFSET + 20])?;
            check_geometry(&a, &b)?;
            (a, b, edid)
        }
    };
    let prev_active = match flash_session(&mut hid, &image, &a, &b) {
        Ok(v) => v,
        Err(e) => {
            if took_backup {
                ui::note(&format!(
                    "verified 8 MiB backup is saved at {} — pass `--backup {}` on retry to skip re-dumping",
                    backup_path.display(),
                    backup_path.display()
                ));
            }
            return Err(e.into());
        }
    };
    drop(hid);

    let sp = ui::spinner("Reset issued · waiting for monitor reboot & HID re-enumeration…");
    sleep(Duration::from_secs(6));
    let mut hid2 = hidraw::wait_and_open(
        VID,
        PID,
        Some(IFACE),
        REQUIRED_REPORT_IDS,
        Duration::from_secs(20),
    )?;
    let (start2, _size2, flag2) = Tunnel::new(&mut hid2).dual_slot_query()?;
    let running2 = query_running_info(&mut hid2).ok();
    sp.finish();
    if start2 != prev_active.start_bank || flag2 != prev_active.flag_addr() {
        return Err(err(format!(
            "post-boot CA query ({start2}, {flag2:#x}) does not point at the previous active slot — boot switch NOT confirmed"
        )).into());
    }
    let sp2 = ui::spinner("Waiting for DisplayPort EDID link retrain…");
    let edid_now = wait_live_edid(&baseline_edid, Duration::from_secs(10));
    sp2.finish();
    let edid_ok = edid_now.as_deref() == Some(baseline_edid.as_slice());
    let edid_str = if edid_ok {
        ui::badge_ok("matches baseline")
    } else {
        ui::badge_err("MISMATCH — inspect before further use")
    };
    let fw_str = match &running2 {
        Some(r) if r.fw_version == img_id.fw_version => {
            ui::badge_ok(&format!("FW.{} confirmed live", r.fw_version))
        }
        Some(r) => ui::badge_warn(&format!(
            "running FW.{} (expected FW.{})",
            r.fw_version, img_id.fw_version
        )),
        None => ui::dim("not reported"),
    };
    ui::card(
        "RTD2739 Scaler · A/B Update Complete",
        &[
            ("Boot Switch", ui::badge_ok(&format!("confirmed (next target: bank {start2}, flag {flag2:#08x})"))),
            ("Running FW", fw_str),
            ("Live EDID", edid_str),
            ("Backup", backup_path.display().to_string()),
            ("Next Step", "Reset OSD settings and AC power cycle the monitor".into()),
        ],
    );
    if !edid_ok {
        return Err(err("post-update EDID differs from baseline").into());
    }
    Ok(())
}

/// Core live A/B flash sequence over an open HID tunnel. Separated from device
/// discovery/re-enumeration so offline tests exercise the exact write, restore,
/// and error-recovery path end to end. Returns the previously active slot
/// (which becomes the inactive slot after reboot).
pub(crate) fn flash_session(
    io: &mut dyn HidIo,
    image: &[u8],
    a: &SlotRecord,
    b: &SlotRecord,
) -> io::Result<SlotRecord> {
    let mut t = Tunnel::new(io);
    let sp = ui::spinner("Querying dual-slot status & verifying target identity…");
    let (start, size, flag_addr) = t.dual_slot_query()?;
    let (inactive, active) = if start == a.start_bank && flag_addr == a.flag_addr() {
        (a, b)
    } else if start == b.start_bank && flag_addr == b.flag_addr() {
        (b, a)
    } else {
        return Err(err("live CA 02/04 does not match the inactive slot in bank 0's table — refusing"));
    };
    if size as u32 != inactive.bank_count() || inactive.bank_count() != 56 {
        return Err(err("fw_code_size / slot geometry mismatch — refusing"));
    }
    let slot_name = if inactive.start_bank == a.start_bank { "A" } else { "B" };
    t.isp_enter()?;
    let prep = (|| -> io::Result<_> {
        t.identify_scaler()?;
        t.scaler_branches()?;
        t.identify_flash()?;
        t.set_write_phase();
        let auth = WriteAuth::new();
        t.three_byte_check(&auth)?;
        let sr = (
            t.read_sr(&auth, 0x05)?,
            t.read_sr(&auth, 0x35)?,
            t.read_sr(&auth, 0x15)?,
        );
        let wp = t.wp_release(&auth)?;
        Ok((auth, sr, wp))
    })();
    sp.finish();
    let (auth, sr, wp) = match prep {
        Ok(v) => v,
        Err(e) => {
            let _ = t.exit_isp_nonreset();
            return Err(e);
        }
    };
    ui::step(&format!(
        "Target Slot {slot_name} (banks {}..{}, flag {flag_addr:#08x})  ·  saved SR {:02x}/{:02x}/{:02x}",
        inactive.start_bank, inactive.end_bank, sr.0, sr.1, sr.2
    ));
    if (sr.0 & 0xFC) != 0xFC {
        ui::warn(&format!("SR1 was {:#04x} on entry (unprotected?); will re-protect to 0xFC", sr.0));
    }

    // Unprotect + flash body run under mandatory SR/#WP restore on both paths.
    let body = (|| -> io::Result<()> {
        t.sr_unprotect(&auth, sr.2)?;
        flash_body(&mut t, &auth, image, inactive, flag_addr)
    })();

    // Restore hardware protection on BOTH success and error paths (§11.1.8).
    // Attempt both independently so an SR error still drives #WP low.
    let sp_res = ui::spinner("Re-protecting flash SR1/SR2/SR3 & restoring #WP…");
    let r_sr = t.sr_reprotect(&auth, sr);
    let r_wp = t.wp_restore(&auth, wp);
    let restore = r_sr.and(r_wp);
    sp_res.finish();

    if let Err(e) = body {
        let _ = t.exit_isp_nonreset();
        return Err(e);
    }
    if let Err(e) = restore {
        let _ = t.exit_isp_nonreset();
        return Err(e);
    }

    t.reset_mcu(&auth)?;
    Ok(*active)
}

fn flash_body(
    t: &mut Tunnel,
    auth: &WriteAuth,
    image: &[u8],
    inactive: &SlotRecord,
    flag_addr: u32,
) -> io::Result<()> {
    let slot_range = inactive.addr_range();

    // Initialize page-program engine (0x6D = 0x02) before ANY program_page,
    // including flag-sector preservation writes in Step 5.
    t.program_init(auth)?;

    // Step 5: clear the inactive slot flag before erasing any firmware bank.
    let flag = t.read_range(flag_addr, 5)?;
    if flag != [0xFF; 5] {
        let sp = ui::spinner("Clearing inactive slot flag sector…");
        let sector_base = flag_addr & 0xFFFFF000;
        let sector = t.read_range(sector_base, 4096)?;
        let fo = (flag_addr - sector_base) as usize;
        let mut preserved = sector;
        preserved[fo..fo + 5].fill(0xFF);
        let has_preserved = preserved.iter().any(|&b| b != 0xFF);
        t.erase_flag_sector(auth, flag_addr, inactive.flag_sector)?;
        let crc = t.range_crc(auth, sector_base, sector_base + 4095)?;
        if crc != 0x09 {
            return Err(err(format!("flag sector erase CRC {crc:#04x} != 0x09")));
        }
        let erased = t.read_range(sector_base, 4096)?;
        if erased.iter().any(|&b| b != 0xFF) {
            return Err(err("flag sector not fully erased"));
        }
        if has_preserved {
            for p in 0..16u32 {
                let page = &preserved[p as usize * 256..(p as usize + 1) * 256];
                if page.iter().any(|&b| b != 0xFF) {
                    t.program_page(auth, sector_base + p * 256, page, (sector_base, sector_base + 4096))?;
                }
            }
            let rb = t.read_range(sector_base, 4096)?;
            if rb != preserved {
                return Err(err("flag sector preserved bytes read-back mismatch"));
            }
        }
        if t.read_range(flag_addr, 5)? != [0xFF; 5] {
            return Err(err("flag bytes not cleared to FF"));
        }
        sp.finish();
    }

    // Step 6: erase/program/verify every mapped bank, descending.
    let total_banks = (inactive.end_bank - inactive.start_bank + 1) as u64;
    let pb = ui::steps_bar(total_banks, "Scaler A/B");
    let loop_res = (|| -> io::Result<()> {
        for bank in (inactive.start_bank..=inactive.end_bank).rev() {
            let src = (bank - inactive.start_bank) as usize;
            let img = &image[src * BANK_SIZE as usize..(src + 1) * BANK_SIZE as usize];
            let addr = bank as u32 * BANK_SIZE;
            pb.set_message(format!("bank {bank:>3} · erasing"));
            t.erase_bank(auth, bank, slot_range)?;
            let crc = t.range_crc(auth, addr, addr + BANK_SIZE - 1)?;
            if crc != 0xDE {
                return Err(err(format!("bank {bank} erase CRC {crc:#04x} != 0xDE")));
            }
            // Edge read-back on erase (first + last 256 B); full 64 KiB read-back
            // runs after programming each non-blank bank.
            if t.read_range(addr, 256)?.iter().any(|&b| b != 0xFF)
                || t.read_range(addr + BANK_SIZE - 256, 256)?.iter().any(|&b| b != 0xFF)
            {
                return Err(err(format!("bank {bank} edge read-back not erased to FF")));
            }
            if img.iter().all(|&b| b == 0xFF) {
                pb.set_message(format!("bank {bank:>3} · blank ✓"));
                pb.inc(1);
                continue;
            }
            let mut first_page = true;
            for p in 0..256u32 {
                let page = &img[p as usize * 256..(p as usize + 1) * 256];
                if page.iter().all(|&b| b == 0xFF) {
                    continue; // skip only fully-FF pages
                }
                if p % 16 == 0 || first_page {
                    pb.set_message(format!("bank {bank:>3} · prog {p}/256"));
                }
                let pa = addr + p * 256;
                t.program_page(auth, pa, page, slot_range)?;
                if first_page {
                    let pc = t.range_crc(auth, pa, pa + 255)?;
                    if pc != crc8(page) {
                        return Err(err(format!("bank {bank} first-page CRC mismatch")));
                    }
                    first_page = false;
                }
            }
            pb.set_message(format!("bank {bank:>3} · verifying 64 KiB"));
            let rb = t.read_range(addr, BANK_SIZE as usize)?;
            if rb != img {
                return Err(err(format!("bank {bank} full read-back mismatch")));
            }
            let bc = t.range_crc(auth, addr, addr + BANK_SIZE - 1)?;
            if bc != crc8(img) {
                return Err(err(format!("bank {bank} range CRC {bc:#04x} != image CRC {:#04x}", crc8(img))));
            }
            pb.set_message(format!("bank {bank:>3} · verified ✓"));
            pb.inc(1);
        }
        Ok(())
    })();
    pb.finish_and_clear();
    loop_res?;

    // Step 7: commit only after every bank passed CRC and byte verification.
    let sp = ui::spinner(&format!("Committing 5-byte slot flag at {flag_addr:#08x}…"));
    t.commit_flag(auth, flag_addr)?;
    sp.finish();
    ui::step(&format!("Slot flag committed & verified at {flag_addr:#08x}"));
    Ok(())
}

// ---------------------------------------------------------------------------
// Offline orchestrator tests (REVIEW-FEEDBACK §3.3): exercise flash_session()
// end to end over MockHid, covering happy path, flag-sector preservation,
// SR/#WP restore ordering, and error-path recovery including exit_isp_nonreset.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scaler::tests::MockHid;

    fn slots() -> (SlotRecord, SlotRecord) {
        let ra = util::parse_hex("01 00 04 e3 05 00 02 00 39 00 0e 00 0e 00 00 e0 09 e3 ff ff").unwrap();
        let rb = util::parse_hex("01 00 04 f3 05 00 3a 00 71 00 0f 00 0f 00 00 f0 09 f3 ff ff").unwrap();
        (parse_slot(&ra).unwrap(), parse_slot(&rb).unwrap())
    }

    fn script_prep(m: &MockHid) {
        // dual_slot_query: Slot A active -> inactive Slot B (bank 58, 56 banks, 0x01F304)
        m.ack(0x6E); // wake
        m.ack(0x6A); // probe
        m.read_resp(0x6B, &[0x00]);
        m.ack(0x6A); m.ack(0x6A); m.read_resp(0x6B, &[0xCA, 0x00]); // CA 01
        m.ack(0x6A); m.ack(0x6A); m.read_resp(0x6B, &[0xCA, 0x3A, 0x00, 0x38, 0x00]); // CA 02
        m.ack(0x6A); m.ack(0x6A); m.read_resp(0x6B, &[0xCA, 0x00, 0x01, 0xF3, 0x04]); // CA 04
        m.ack(0x6A); // restore 71 01
        m.ack(0x6E); // restore 23
        m.read_resp(0x6F, &[0x01]);
        // isp_enter
        m.mwrite();
        m.mread(&[0x81]);
        // identify_scaler (page 0 select + 0000, same page 000F)
        m.script_read_scaler(true, 0xD4);
        m.script_read_scaler(false, 0x12);
        // scaler_branches (page 0x66, page 0x6C, both 0)
        m.script_read_scaler(true, 0x00);
        m.script_read_scaler(true, 0x00);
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
        m.mread(&[0xC8]); m.mread(&[0x16]);
        // three_byte_check (RMW 0x77 + read 0x77)
        m.mread(&[0x00]); m.mwrite();
        m.mread(&[0x00]);
        // read SR1/SR2/SR3
        m.script_read_sr(0xFC);
        m.script_read_sr(0x00);
        m.script_read_sr(0x20);
        // wp_release: read 0x109B (page 0x10), read 0x223B (page 0x22),
        // rmw 0x109B (page 0x10), rmw 0x223B (page 0x22)
        m.script_read_scaler(true, 0x00);
        m.script_read_scaler(true, 0x00);
        m.script_rmw_scaler(true, 0x00);
        m.script_rmw_scaler(true, 0x00);
    }

    fn script_sr_unprotect(m: &MockHid) {
        m.mwrite(); // 0x62 = 0x06
        m.mread(&[0x06]); // read 0x62
        for _ in 0..3 { m.script_wrsr(); }
        m.script_read_sr(0x00);
        m.script_read_sr(0x00);
    }

    fn script_restore(m: &MockHid, wp_select_first: bool) {
        // sr_reprotect: 3 WRSR + 3 RDSR
        for _ in 0..3 { m.script_wrsr(); }
        m.script_read_sr(0xFC);
        m.script_read_sr(0x00);
        m.script_read_sr(0x20);
        // wp_restore: 0x223B then 0x109B
        m.script_rmw_scaler(wp_select_first, 0x01);
        m.script_rmw_scaler(true, 0x01);
    }

    fn script_exit_isp_nonreset(m: &MockHid) {
        m.mread(&[0x81]); // RMW 0x6F read
        m.mwrite(); // RMW 0x6F write
        m.ack(0x6E); // 0x6E [0x23]
        m.read_resp(0x6F, &[0x01]);
    }

    #[test]
    fn flash_session_full_happy_path_and_flag_preservation_order() {
        let (a, b) = slots();
        let mut image = vec![0xFFu8; 56 * BANK_SIZE as usize];
        // Make bank 58 (source bank 0) non-blank with one non-FF page
        let mut page0 = [0xFFu8; 256];
        page0[0] = 0x5A;
        page0[1] = 0xA5;
        image[0..256].copy_from_slice(&page0);

        let m = MockHid::new();
        script_prep(&m);
        script_sr_unprotect(&m);
        // program_init (0x6D = 0x02)
        m.mwrite();
        // Step 5: non-FF flag AND a preserved byte at offset 0x000 in sector 15
        let mut orig_sector = vec![0xFFu8; 4096];
        orig_sector[0] = 0x77; // preserved byte in page 0
        orig_sector[0x304..0x309].copy_from_slice(&[0xFF, 0xFF, 0xFF, 0x55, 0xAA]);
        let mut preserved = orig_sector.clone();
        preserved[0x304..0x309].fill(0xFF);
        m.script_read_range(&orig_sector[0x304..0x309]); // read 5 flag bytes
        m.script_read_range(&orig_sector); // read 4 KiB sector
        for _ in 0..6 { m.mwrite(); } // erase_flag_sector
        m.idle();
        m.script_range_crc(0x09);
        m.script_read_range(&[0xFF; 4096]); // erased 4 KiB check
        m.script_program_page(); // preserved page 0 write
        m.script_read_range(&preserved); // 4 KiB preserved read-back
        m.script_read_range(&[0xFF; 5]); // flag bytes cleared check
        // Step 6: 56 banks descending (113..=58); 113..=59 blank, 58 has 1 non-FF page
        for bank in (58..=113u16).rev() {
            for _ in 0..6 { m.mwrite(); } // erase_bank
            m.idle();
            m.script_range_crc(0xDE);
            m.script_read_range(&[0xFF; 256]); // leading edge
            m.script_read_range(&[0xFF; 256]); // trailing edge
            if bank == 58 {
                m.script_program_page();
                m.script_range_crc(crc8(&page0)); // first-page CRC
                let bank_img = &image[0..BANK_SIZE as usize];
                m.script_read_range(bank_img); // full 64 KiB read-back
                m.script_range_crc(crc8(bank_img)); // full-bank CRC
            }
        }
        // Step 7: commit_flag
        m.script_program_page();
        m.script_read_range(&COMMIT_FLAG);
        m.script_range_crc(0x14);
        // Step 8: sr_reprotect + wp_restore (cached page is still 0x22 from wp_release!)
        script_restore(&m, false);
        // Step 9: reset_mcu (read 0xEE + write 0xEE + ack)
        m.mread(&[0x00]);
        m.mwrite();

        let mut io = m.clone();
        let next_inactive = flash_session(&mut io, &image, &a, &b).unwrap();
        assert_eq!(next_inactive, a, "previously active Slot A becomes inactive after switch");

        let w = m.writes();
        // Verify mandatory sequence ordering:
        let pos_wren = w.iter().position(|x| x[3] == 0x94 && x[4] == 2 && x[8] == 0x62 && x[9] == 0x06).unwrap();
        let pos_wrsr_unp = w.iter().position(|x| x[3] == 0x94 && x[4] == 2 && x[8] == 0x61 && x[9] == 0x01).unwrap();
        let pos_prog_init = w.iter().position(|x| x[3] == 0x94 && x[4] == 2 && x[8] == 0x6D && x[9] == 0x02).unwrap();
        let pos_first_long_write = w.iter().position(|x| x[3] == 0x94 && x[8] == 0x70 && x[4] > 1).unwrap();
        let pos_reset = w.iter().position(|x| x[3] == 0x94 && x[4] == 2 && x[8] == 0xEE && x[9] == 0x02).unwrap();
        assert!(pos_wren < pos_wrsr_unp, "0x62=0x06 must precede WRSR unprotect");
        assert!(pos_wrsr_unp < pos_prog_init, "WRSR unprotect must precede program_init");
        assert!(pos_prog_init < pos_first_long_write, "program_init (0x6D=0x02) must precede flag preservation writes");
        assert!(pos_first_long_write < pos_reset);
        // No exit_isp_nonreset (0x6F cleared to 0x01) on normal reset path
        assert!(!w.iter().any(|x| x[3] == 0x94 && x[4] == 2 && x[8] == 0x6F && (x[9] & 0x80) == 0));
    }

    #[test]
    fn flash_session_error_restores_sr_wp_and_exits_isp() {
        let (a, b) = slots();
        let image = vec![0xFFu8; 56 * BANK_SIZE as usize];
        let m = MockHid::new();
        script_prep(&m);
        script_sr_unprotect(&m);
        m.mwrite(); // program_init
        m.script_read_range(&[0xFF; 5]); // flag already FF (skip flag clear)
        // First bank (113) erase succeeds, but range CRC returns wrong value 0x00 != 0xDE
        for _ in 0..6 { m.mwrite(); }
        m.idle();
        m.script_range_crc(0x00);
        // Error recovery must run: sr_reprotect + wp_restore (0x223B before 0x109B) + exit_isp_nonreset
        // Page cache is still 0x22 (no transport error invalidated it), so 0x223B skips page select.
        script_restore(&m, false);
        script_exit_isp_nonreset(&m);

        let mut io = m.clone();
        let err = flash_session(&mut io, &image, &a, &b).unwrap_err();
        assert!(err.to_string().contains("0xDE"));

        let w = m.writes();
        // SR1 reprotect to 0xFC happened
        assert!(w.iter().any(|x| x[3] == 0x94 && x[4] == 2 && x[8] == 0x64 && x[9] == 0xFC));
        // exit_isp_nonreset ran (0x6F bit 7 cleared)
        assert!(w.iter().any(|x| x[3] == 0x94 && x[4] == 2 && x[8] == 0x6F && (x[9] & 0x80) == 0));
        // Never committed flag or reset MCU
        assert!(!w.iter().any(|x| x[3] == 0x94 && x[4] == 2 && x[8] == 0xEE));
        assert!(!w.iter().any(|x| x[3] == 0x94 && x[8] == 0x70 && x[4] == 6));
    }

    #[test]
    fn flash_session_sr_unprotect_failure_still_restores_and_exits() {
        let (a, b) = slots();
        let image = vec![0xFFu8; 56 * BANK_SIZE as usize];
        let m = MockHid::new();
        script_prep(&m);
        // sr_unprotect: 0x62=0x06 OK, WRSR runs, but SR1 read-back stays 0xFC -> error
        m.mwrite();
        m.mread(&[0x06]);
        for _ in 0..3 { m.script_wrsr(); }
        m.script_read_sr(0xFC); // failed to unprotect
        m.script_read_sr(0x00);
        // Recovery: sr_reprotect + wp_restore + exit_isp_nonreset
        script_restore(&m, false);
        script_exit_isp_nonreset(&m);

        let mut io = m.clone();
        assert!(flash_session(&mut io, &image, &a, &b).is_err());

        let w = m.writes();
        assert!(w.iter().any(|x| x[3] == 0x94 && x[4] == 2 && x[8] == 0x6F && (x[9] & 0x80) == 0));
        // No erase or program emitted
        assert!(!w.iter().any(|x| x[3] == 0x94 && x[4] == 2 && x[8] == 0x6D));
    }

    #[test]
    fn append_ext_preserves_dots_in_filenames() {
        let p = Path::new("/tmp/dump.2026.12");
        assert_eq!(util::append_ext(p, ".json"), PathBuf::from("/tmp/dump.2026.12.json"));
        assert_eq!(util::append_ext(p, ".edid"), PathBuf::from("/tmp/dump.2026.12.edid"));
    }
}