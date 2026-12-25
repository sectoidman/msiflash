//! msiflash CLI. Read-only by default; every flash path is gated behind
//! explicit operator confirmation plus the subsystem's spec preconditions.

use clap::{Parser, Subcommand};
use msiflash::{hub, mcu, scaler_ops, ui, util::Result};
use std::path::PathBuf;
use std::process::ExitCode;

#[derive(Parser)]
#[command(
    name = "msiflash",
    about = "Clean-room firmware tool for the MSI MPG 272UX OLED (read-only by default; writes gated)",
    version
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// RTD2739 scaler (8 MiB GD25Q64C, dual-slot A/B)
    Scaler {
        #[command(subcommand)]
        cmd: ScalerCmd,
    },
    /// USB-C hub & PD Share-SPI (256 KiB backup/info; flashes USB-C PD firmware only)
    Hub {
        #[command(subcommand)]
        cmd: HubCmd,
    },
    /// NUC1261SE4AE control/ALED/UART MCU (APROM-only updates)
    Mcu {
        #[command(subcommand)]
        cmd: McuCmd,
    },
}

#[derive(Subcommand)]
enum ScalerCmd {
    /// Full 8 MiB backup with integrity validation, SHA-256 sidecar and live EDID save
    #[command(
        long_about = "Full read-only 8 MiB (0x000000..0x7FFFFF) backup of the RTD2739's GD25Q64C\n\
            SPI flash (~18 min; run under `systemd-inhibit --what=sleep:idle`).\n\n\
            Validation performed before marking the .json sidecar validated:\n  \
            - Chip identity: confirms RTD2739 scaler (0x47) and GD25Q64C flash\n    \
              JEDEC (C8 40 17).\n  \
            - Address-zero overlap: checks read(0, 2)[1] == read(1, 1)[0] so the\n    \
              0xFFFFFF pre-increment wrap cannot silently drop byte 0.\n  \
            - Repeat-read windows: re-reads 8 x 4 KiB windows (every 1 MiB boundary\n    \
              0x100000..0x700000 + final 4 KiB 0x7FF000) and verifies a byte-for-byte\n    \
              match against the dump.\n  \
            - Content oracles: rejects uniform 0x00/0xFF output, locates the live\n    \
              384-byte monitor EDID from /sys/class/drm inside the dump, and confirms\n    \
              the live EDID is unchanged before and after.\n  \
            - Atomic outputs: writes <out>, <out>.edid, and <out>.json (SHA-256 +\n    \
              check record) without overwriting existing files."
    )]
    Backup {
        /// Output dump path (defaults to ./scaler_backup_<YYYYMMDD_HHMMSS>Z.bin; must not exist)
        out: Option<PathBuf>,
    },
    /// Dual-slot inspection: live running FW & slot status (non-intrusive by default)
    #[command(
        long_about = "Inspect RTD2739 scaler firmware and dual-slot A/B state.\n\n\
            Modes:\n  \
            - Default (live query, non-intrusive; no screen reset):\n    \
              Queries the running firmware over HID Report ID 0x05 (`CA` commands on\n    \
              debug slave 0x6E/0x6A) for the inactive-slot target (`start_bank`,\n    \
              `fw_code_size`, `user_flag_addr`) and over HID Report ID 0x01 ASCII GET\n    \
              commands for the running FW version, model index, controller, and panel.\n    \
              Does not halt the scaler MCU or read raw flash, so it shows only the\n    \
              running slot's version.\n\n  \
            - --isp (ISP flash read; WARNING: briefly resets the screen):\n    \
              Runs the live queries first, then enters Realtek ISP mode (0x94/0x95,\n    \
              halting the MCU), verifies scaler 0x47 + GD25Q64C JEDEC, and reads\n    \
              146 bytes directly from SPI flash (40-byte bank-0 partition table, both\n    \
              5-byte A/B commit flags, and both 48-byte +0x00F800 slot headers) to\n    \
              display both Slot A and Slot B FW versions and cross-check live `CA`\n    \
              replies against bank 0."
    )]
    Inspect {
        /// Also enter ISP to read bank-0 table, slot flags & both Slot A/B flash FW versions (WARNING: will briefly reset the screen)
        #[arg(long)]
        isp: bool,
    },
    /// Gated A/B update of the inactive slot (auto-saves verified 8 MiB backup unless --backup is given)
    #[command(
        long_about = "Gated A/B firmware update for the RTD2739 scaler (writes inactive 56-bank slot\n\
            only; active slot, bank 0, and banks 123/125/127 are never touched).\n\n\
            A verified 8 MiB full-chip backup is mandatory before any erase:\n  \
            - Omit --backup (default): auto-saves a verified 8 MiB backup to\n    \
              scaler_backup_<YYYYMMDD_HHMMSS>Z.bin first (~18 min + ~11-12 min flash).\n  \
            - Pass --backup <new-path>: saves the verified 8 MiB backup there first.\n  \
            - Pass --backup <existing>: verifies and reuses an existing backup\n    \
              (~11-12 min flash only).\n\n\
            Run under `systemd-inhibit --what=sleep:idle`."
    )]
    Flash {
        /// 56-bank update payload (exactly 0x380000 bytes, e.g. public V021)
        image: PathBuf,
        /// Backup path: omit to auto-save scaler_backup_<UTC>.bin, pass a new path to save there, or pass an existing verified backup to reuse
        #[arg(long)]
        backup: Option<PathBuf>,
        /// Explicit non-interactive confirmation (otherwise type FLASH at the prompt)
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Subcommand)]
enum HubCmd {
    /// Read-only backup of the entire 256 KiB Share-SPI flash (VL817 hub + primary & fallback PD slots)
    Backup {
        /// Output dump path (defaults to ./vl103r_backup_<YYYYMMDD_HHMMSS>Z.bin; must not exist)
        out: Option<PathBuf>,
    },
    /// Show VL817 chip ID, SPI status, hub headers, and primary (0x20000) + fallback (0x28000) PD versions
    Info,
    /// Offline validation of a VL103R PD image (32 KiB slot, MSI 256 KiB combined image, or hub backup)
    CheckImage { image: PathBuf },
    /// Gated USB-C PD update (flashes primary slot 0x20000..0x27FFF only; VL817 hub & Copy B fallback untouched)
    #[command(
        long_about = "Gated USB-C PD firmware update for the VL103R controller.\n\n\
            The VL103R always boots its primary slot (0x20000..0x27FFF) first and falls\n\
            back to Copy B (0x28000..0x2FFFF) if primary is invalid. This command updates\n\
            ONLY the primary slot and never modifies the VL817 USB hub firmware\n\
            (0x00000..0x1FFFF) or Copy B fallback.\n\n\
            A verified 256 KiB full-chip backup is mandatory before any erase:\n  \
            - Omit --backup (default): auto-saves a verified backup to\n    \
              vl103r_backup_<YYYYMMDD_HHMMSS>Z.bin first.\n  \
            - Pass --backup <new-path>: saves the verified backup to that path first.\n  \
            - Pass --backup <existing>: verifies and reuses an existing backup (also\n    \
              used for recovery after an interrupted flash).\n\n\
            To roll back, pass your pre-update backup as both <IMAGE> and --backup.\n\
            After flashing, perform a full AC power cycle so the VL103R reloads from\n\
            0x20000."
    )]
    Flash {
        /// MSI 256 KiB combined hub/PD image, standalone 32 KiB PD image, or pre-update hub backup
        image: PathBuf,
        /// Backup path: omit to auto-save vl103r_backup_<UTC>.bin, pass a new path to save there, or pass an existing verified backup to reuse
        #[arg(long)]
        backup: Option<PathBuf>,
        /// Explicit non-interactive confirmation (otherwise type FLASH at the prompt)
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Subcommand)]
enum McuCmd {
    /// APROM/LDROM version, APROM checksum and PDID (read-only 0xB0/0xB2)
    Info,
    /// Read-only LDROM round-trip: CONFIG0/CONFIG1, LDROM version, PDID (reboots MCU, no flash writes)
    LdromInfo {
        /// Explicit non-interactive confirmation (otherwise type BOOT at the prompt)
        #[arg(long)]
        yes: bool,
    },
    /// Gated APROM-only update (LDROM/CONFIG never touched; auto-recovers 0416:3f00; one-way)
    Flash {
        /// APROM image (<= 129024 bytes, model index 0xAF, 1462:3FA4 descriptor)
        image: PathBuf,
        /// Explicit non-interactive confirmation (otherwise type FLASH at the prompt)
        #[arg(long)]
        yes: bool,
    },
}

fn run() -> Result<()> {
    let cli = Cli::parse();
    match cli.cmd {
        Cmd::Scaler { cmd } => match cmd {
            ScalerCmd::Backup { out } => scaler_ops::backup(out.as_deref()),
            ScalerCmd::Inspect { isp } => scaler_ops::inspect(isp),
            ScalerCmd::Flash { image, backup, yes } => scaler_ops::flash(&image, backup.as_deref(), yes),
        },
        Cmd::Hub { cmd } => match cmd {
            HubCmd::Backup { out } => hub::backup(out.as_deref()),
            HubCmd::Info => hub::info(),
            HubCmd::CheckImage { image } => hub::check_image(&image),
            HubCmd::Flash { image, backup, yes } => hub::flash_pd(&image, backup.as_deref(), yes),
        },
        Cmd::Mcu { cmd } => match cmd {
            McuCmd::Info => mcu::info(),
            McuCmd::LdromInfo { yes } => mcu::ldrom_info(yes),
            McuCmd::Flash { image, yes } => mcu::flash(&image, yes),
        },
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            ui::error(&e.to_string());
            ExitCode::FAILURE
        }
    }
}