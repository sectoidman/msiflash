//! Offline interactive UI preview for `msiflash` (zero USB/HID access).
//! Not compiled into or shipped with the `msiflash` binary.
//!
//! Run with:
//!   cargo run --example ui_preview -- [scaler|hub|mcu|all] [--interactive] [--fast]

use std::thread::sleep;
use std::time::Duration;

use msiflash::ui;

fn pause(ms: u64, fast: bool) {
    if !fast {
        // 3x scale keeps full `make preview` around ~24 s so spinners/bars are easy to inspect.
        sleep(Duration::from_millis(ms * 3));
    }
}

fn confirm(interactive: bool, token: &str, title: &str, rows: &[(&str, String)]) {
    if interactive {
        if let Err(e) = ui::confirm_card(false, token, title, rows) {
            ui::error(&format!("cancelled: {e}"));
            std::process::exit(0);
        }
    } else {
        ui::warn_card(title, rows);
    }
}

fn demo_scaler(interactive: bool, fast: bool) {
    ui::card(
        "Multiple Supported Monitors Detected",
        &[
            ("[1]", "MSI MPG 272URX QD-OLED  ·  S/N AA0A000000000  ·  FW.021  ·  /dev/hidraw3 (usb 1-2.1.4)".into()),
            (
                "[2]",
                format!(
                    "MSI MPG 322URX QD-OLED  {}  ·  S/N BB0B000000000  ·  FW.024  ·  /dev/hidraw7 (usb 1-3.1.4)",
                    ui::badge_warn("EXPERIMENTAL")
                ),
            ),
        ],
    );

    ui::warn("entering ISP mode — screen will briefly blank/reset");
    let pb_v = ui::steps_bar(56, "Verify CRCs");
    for bank in 58..=113 {
        pb_v.set_message(format!("bank {bank:>3}"));
        pause(12, fast);
        pb_v.inc(1);
    }
    pb_v.finish_and_clear();

    ui::card(
        "RTD2739 Scaler · Flash Verification",
        &[
            ("Model", "MSI MPG 272URX QD-OLED".into()),
            ("Image", ui::bold("FW.021.bin")),
            ("Target", "Slot B (banks 58..113 · active)".into()),
            ("Mode", "fast hardware range CRC-8 (56 banks)".into()),
            ("Flash Header", format!("FW.021  {}", ui::badge_ok("+0x00F800 header matches"))),
            ("Result", ui::badge_ok("all 56/56 hardware bank CRC-8s matched")),
        ],
    );

    confirm(
        interactive,
        "FLASH",
        "Gated Operation · RTD2739 Scaler A/B Flash",
        &[
            ("Model", format!("MSI MPG 322URX QD-OLED  {}", ui::badge_warn("EXPERIMENTAL"))),
            ("Image", format!("{}  (56-bank update payload)", ui::bold("V024.bin"))),
            (
                "Payload ID",
                format!("{}  ·  MPG322UX OLED  ·  SDC QMC315AA01-D01", ui::accent("FW.024")),
            ),
            ("SHA-256", "d02b5abb341079d3e726a13e8b8ccf6cb2c39be46e1443c1d0e0a436ee9c1345".into()),
            ("Target", "inactive slot (live CA; active slot & bank 0 locked)".into()),
            ("Backup", "./scaler_backup_20261225_094500Z.bin  (will auto-save verified active-slot 56-bank backup first)".into()),
            ("Runtime", "~19 min (~7.5 min active-slot backup + ~11–12 min flash) · use `systemd-inhibit --what=sleep:idle`".into()),
            ("Warning", ui::badge_warn("EXPERIMENTAL model — unverified on live hardware; proceed at your own risk")),
        ],
    );

    let sp = ui::spinner("Querying active slot, entering ISP & verifying scaler / GD25Q64C…");
    pause(600, fast);
    sp.finish();

    let pb_bak = ui::bytes_bar(56 * 65_536, "Slot A 3.5 MiB");
    for _ in 0..28 {
        pb_bak.inc(131_072);
        pause(25, fast);
    }
    pb_bak.finish_and_clear();

    ui::step("Target Slot B (banks 58..113, flag 0x01f304)  ·  saved SR fc/00/20");

    let pb = ui::steps_bar(56, "Scaler A/B");
    for (done, bank) in (58..=113).rev().enumerate() {
        if done == 20 {
            pb.suspend(|| {
                use std::io::{self, Write};
                ui::warn("WARNING ! interrupt received during flash — pausing after current bank to confirm abort…");
                ui::danger_card(
                    "FLASH INTERRUPTED IN PROGRESS",
                    &[
                        (
                            "State",
                            ui::badge_err(
                                "Slot B is partially written (20/56 banks) — will be left CORRUPTED / unbootable",
                            ),
                        ),
                        (
                            "Safe Side",
                            "Active Slot A & Bank 0 are untouched; boot flag has NOT been written".into(),
                        ),
                        (
                            "If Aborted",
                            "Flash write-protection (SR/#WP) will be restored and ISP exited cleanly".into(),
                        ),
                    ],
                );
                if interactive {
                    eprint!(
                        "  {} ",
                        ui::bold("REALLY abort flash and leave Slot B corrupted? [y/N]:")
                    );
                    let _ = io::stderr().flush();
                    let mut line = String::new();
                    let _ = io::stdin().read_line(&mut line);
                    if matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
                        let sp_res = ui::spinner("Re-protecting flash SR1/SR2/SR3 & restoring #WP…");
                        pause(400, fast);
                        sp_res.finish();
                        ui::error("scaler flash aborted by user — Slot B incomplete, SR/#WP restored and ISP exited cleanly");
                        std::process::exit(130);
                    }
                } else {
                    eprint!(
                        "  {} ",
                        ui::bold("REALLY abort flash and leave Slot B corrupted? [y/N]:")
                    );
                    let _ = io::stderr().flush();
                    pause(900, fast);
                    eprintln!("n");
                }
                ui::step("Resuming scaler flash…");
            });
        }
        pb.set_message(format!("bank {bank:>3} · verified ✓"));
        pause(25, fast);
        pb.inc(1);
    }
    pb.finish_and_clear();

    let sp2 = ui::spinner("Reset issued · waiting for monitor reboot & HID re-enumeration…");
    pause(700, fast);
    sp2.finish();

    ui::card(
        "RTD2739 Scaler · A/B Update Complete",
        &[
            ("Model", "MSI MPG 272URX QD-OLED".into()),
            ("Boot Switch", ui::badge_ok("confirmed (next target: bank 2, flag 0x01e304)")),
            ("Running FW", ui::badge_ok("FW.021 confirmed live")),
            ("Live EDID", ui::badge_ok("matches baseline")),
            ("Backup", "./scaler_backup_20261225_094500Z.bin".into()),
            ("Next Step", "Reset OSD settings and AC power cycle the monitor".into()),
        ],
    );
}

fn demo_hub(interactive: bool, fast: bool) {
    confirm(
        interactive,
        "FLASH",
        "Gated Operation · VL103R USB-C PD Flash",
        &[
            ("Model", "MSI MPG 272URX QD-OLED".into()),
            ("Image", format!("{}  (32 KiB PD slice @0x20000 from 256 KiB image)", ui::bold("pd_0721.bin"))),
            ("Payload", format!("{}  ·  CRC 0x3211  {}", ui::accent("10.151.7.33"), ui::badge_ok("valid"))),
            ("SHA-256", "9a1c3f88d2e1b4076e95b7a0c12d84f019a2e8c7f3b5a60d1e2f3a4b5c6d7e8f".into()),
            ("Target", "0x20000..0x27FFF primary PD slot ONLY (VL817 hub & Copy B fallback untouched)".into()),
            ("Backup", "./vl103r_backup_20261225_094500Z.bin  (will auto-save verified 256 KiB dump first)".into()),
            ("Reload", "Full AC power cycle required afterwards (no USB soft replug 0xF6)".into()),
        ],
    );

    let pb_er = ui::steps_bar(8, "PD erase");
    for s in 0..8 {
        pb_er.set_message(format!("sector {:#07x}", 0x20000 + s * 0x1000));
        pause(80, fast);
        pb_er.inc(1);
    }
    pb_er.finish_and_clear();

    let pb_wr = ui::steps_bar(512, "PD program");
    for i in 1..=512 {
        if i % 16 == 0 || i == 512 {
            pb_wr.set_message(if i == 512 { "chunk 0 (final)".into() } else { format!("chunk {i}/512") });
            pb_wr.set_position(i);
            pause(25, fast);
        }
    }
    pb_wr.finish_and_clear();

    ui::card(
        "VL103R · USB-C PD Flash Complete",
        &[
            ("Model", "MSI MPG 272URX QD-OLED".into()),
            ("Topology", "1462:3fa4 on 2109:2817 Port 4  ·  VL817 USB3 peer OK".into()),
            ("Primary PD", format!("10.151.6.33  ->  {}", ui::accent("10.151.7.33"))),
            ("CRC-16/USB", format!("0x3211  {}", ui::badge_ok("verified byte-for-byte"))),
            ("VL817 Hub", ui::badge_ok("0x00000..0x1FFFF unchanged (0 byte diffs)")),
            ("Fallback PD", ui::badge_ok("0x28000..0x2FFFF unchanged (10.151.6.33)")),
            ("Backup", "./vl103r_backup_20261225_094500Z.bin".into()),
            ("Next Step", "Perform a full AC power cycle of the monitor so VL103R reloads from 0x20000".into()),
        ],
    );
}

fn demo_mcu(interactive: bool, fast: bool) {
    confirm(
        interactive,
        "BOOT",
        "Gated Operation · MCU LDROM Round-Trip",
        &[
            ("Action", "Read-only LDROM probe (zero flash writes/erases)".into()),
            ("Side Effect", "Temporarily reboots MCU into 0416:3F00 (~2 s USB disconnect)".into()),
            ("Exit", "Always issues CMD_RUN_APROM (0xAB) to return to normal mode".into()),
        ],
    );

    let sp = ui::spinner("Rebooting MCU into LDROM (0416:3F00) & querying CONFIG0/1…");
    pause(650, fast);
    sp.finish();

    ui::card(
        "NUC1261SE4AE · Control / ALED / UART MCU (LDROM Verified)",
        &[
            ("APROM Version", ui::accent("V6.0 (0x60)")),
            ("Board Tag", "0x22  (M22)".into()),
            ("LDROM Version", "0x15".into()),
            ("APROM Sum16", "0x00000594".into()),
            ("PDID", format!("0x01205206  {}", ui::badge_ok("NUC1261SE4AE"))),
            ("CONFIG0 / 1", "0xfffffb7e  /  0x0001f800".into()),
            ("CBS (7:6)", format!("1  {}", ui::badge_ok("LDROM boot (cold-boot recovery enabled)"))),
            ("DFEN (bit 0)", format!("0  {}", ui::badge_ok("data flash enabled"))),
            ("Max APROM", "129,024 bytes (0x1f800)".into()),
            ("Round-Trip", ui::badge_ok("APROM unchanged · scaler 0x6E ACK")),
        ],
    );

    confirm(
        interactive,
        "FLASH",
        "Gated Operation · NUC1261 APROM Flash",
        &[
            ("Model", "MSI MPG 272URX QD-OLED".into()),
            ("Image", format!("{}  (63,928 bytes)", ui::bold("MPG272URX_UART_ALED_M22_V6_1.bin"))),
            ("SHA-256", "7c4e91f0a8b3d25e1094c6f8a2b1d0e9f7c6a5b4d3e2f1a0b9c8d7e6f5a4b3c2".into()),
            ("Version", format!("V6.0 (0x60)  →  {}", ui::accent("V6.1 (0x61)"))),
            ("Expected Sum16", "0x4c4a".into()),
            ("Scope", "APROM only · LDROM & CONFIG0/1 are never modified".into()),
            ("Warning", ui::badge_warn("One-way — LDROM cannot read back APROM; archive current bin first")),
            ("Permissions", "Requires udev access for 0416:3f00 (udev/72-msi-mpg272ux.rules)".into()),
        ],
    );

    let pb = ui::bytes_bar(63_928, "APROM flash");
    for _ in 0..32 {
        pb.inc(2048);
        pause(25, fast);
    }
    pb.finish_and_clear();

    ui::card(
        "NUC1261SE4AE · APROM Update Complete",
        &[
            ("Model", "MSI MPG 272URX QD-OLED".into()),
            ("APROM Version", ui::accent("V6.1 (0x61)")),
            ("Checksum", format!("0x4c4a  {}", ui::badge_ok("matched"))),
            ("PDID", format!("0x01205206  {}", ui::badge_ok("NUC1261SE4AE"))),
            ("Scaler Bridge", ui::badge_ok("0x6E control ACK OK")),
        ],
    );
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "-h" || a == "--help") {
        eprintln!("Usage: cargo run --example ui_preview -- [scaler|hub|mcu|all] [--interactive] [--fast]");
        eprintln!("Offline simulated UI preview (zero USB/HID access; not shipped in `msiflash`).");
        return;
    }
    let interactive = args.iter().any(|a| a == "--interactive");
    let fast = args.iter().any(|a| a == "--fast");
    let target = args
        .iter()
        .find(|a| !a.starts_with('-'))
        .map(String::as_str)
        .unwrap_or("all");

    ui::note("UI preview mode — simulated output only (zero USB/HID traffic)");
    match target {
        "scaler" => demo_scaler(interactive, fast),
        "hub" => demo_hub(interactive, fast),
        "mcu" => demo_mcu(interactive, fast),
        "all" => {
            demo_scaler(interactive, fast);
            demo_hub(interactive, fast);
            demo_mcu(interactive, fast);
        }
        other => {
            ui::error(&format!("unknown target '{other}' (expected scaler, hub, mcu, or all)"));
            std::process::exit(2);
        }
    }
}
