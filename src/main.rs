//! msiflash CLI. Read-only by default; every flash path is gated behind
//! explicit operator confirmation plus the subsystem's spec preconditions.

use clap::{Parser, Subcommand};
use msiflash::{
    hub, mcu,
    models::ModelId,
    scaler_ops::{self, SlotChoice},
    ui,
    util::Result,
};
use std::path::PathBuf;
use std::process::ExitCode;

#[derive(Parser)]
#[command(
    name = "msiflash",
    about = "Firmware tool for MSI MPG QD-OLED monitors (MPG 272URX; MPG 322URX EXPERIMENTAL)",
    long_about = "Firmware backup, inspection, validation, and gated flashing for MSI MPG QD-OLED\n\
        monitors.\n\n\
        Supported models (auto-detected on USB; prompts if multiple are connected):\n  \
        - mpg272urx: MSI MPG 272URX QD-OLED (live-verified on hardware)\n  \
        - mpg322urx: MSI MPG 322URX QD-OLED [EXPERIMENTAL]\n    \
          WARNING: MPG 322URX support is EXPERIMENTAL and unverified on live hardware.\n    \
          Flash/write operations on MPG 322URX are enabled at your own risk; cross-model\n    \
          images are still refused.",
    version
)]
struct Cli {
    /// Monitor model (default: auto-detect connected monitor; prompt if multiple are attached)
    #[arg(long, global = true, value_enum)]
    model: Option<ModelId>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// RTD2739 scaler (8 MiB GD25Q64C, dual-slot A/B; MPG 322URX EXPERIMENTAL)
    Scaler {
        #[command(subcommand)]
        cmd: ScalerCmd,
    },
    /// VL817 + VL103R USB-C hub & PD (256 KiB Share-SPI; PD only; MPG 322URX EXPERIMENTAL)
    Hub {
        #[command(subcommand)]
        cmd: HubCmd,
    },
    /// NUC1261SE4AE control/ALED/UART MCU (APROM-only; MPG 322URX EXPERIMENTAL)
    Mcu {
        #[command(subcommand)]
        cmd: McuCmd,
    },
}

#[derive(Subcommand)]
enum ScalerCmd {
    /// Show running firmware & dual-slot status (non-intrusive live query by default)
    #[command(
        long_about = "Inspect RTD2739 scaler firmware and dual-slot A/B state.\n\n\
            Modes:\n  \
            - Default (live query, non-intrusive; no screen blank/reset):\n    \
              Queries the running firmware over HID Report ID 0x05 (`CA` commands on\n    \
              debug slave 0x6E/0x6A) for the inactive-slot target (`start_bank`,\n    \
              `fw_code_size`, `user_flag_addr`) and over HID Report ID 0x01 ASCII GET\n    \
              commands for the running FW version, model index, controller, and panel.\n    \
              Does not halt the scaler MCU or read raw flash, so it shows only the\n    \
              running slot's version.\n\n  \
            - --isp (ISP flash read; WARNING: briefly blanks/resets the screen):\n    \
              Runs the live queries first, then enters Realtek ISP mode (0x94/0x95,\n    \
              halting the MCU), verifies scaler 0x47 + GD25Q64C JEDEC, and reads\n    \
              146 bytes directly from SPI flash (40-byte bank-0 partition table, both\n    \
              5-byte A/B commit flags, and both 48-byte +0x00F800 slot headers) to\n    \
              display both Slot A and Slot B FW versions and cross-check live `CA`\n    \
              replies against bank 0."
    )]
    Info {
        /// Also enter ISP to read bank-0 table, flags & both Slot A/B versions (WARNING: briefly blanks screen)
        #[arg(long)]
        isp: bool,
    },
    /// Read-only backup of active slot (56 banks, ~7.5 min) or full 8 MiB flash (--full, ~18 min)
    #[command(
        long_about = "Read-only backup of the RTD2739's GD25Q64C SPI flash (run under\n\
            `systemd-inhibit --what=sleep:idle`).\n\
            WARNING: enters ISP mode, which briefly blanks/resets the screen.\n\n\
            Modes:\n  \
            - Default (active slot, 3.5 MiB / 56 banks, ~7.5 min):\n    \
              Queries the live active slot (A or B) and dumps its 56 banks verbatim\n    \
              into a manufacturer-format 0x380000 image that can be flashed directly\n    \
              for rollback. Validated with 56/56 hardware bank CRC-8s, 4 repeat-read\n    \
              4 KiB windows, +0x00F800 header check, and live EDID match.\n\n  \
            - --full (entire 8 MiB chip, 128 banks, ~18 min):\n    \
              Dumps all of 0x000000..0x7FFFFF (bank 0, both slots, flags, NVRAM) for\n    \
              archival or external SPI clip recovery. Validated with chip ID, byte-0\n    \
              overlap, 8 x 4 KiB repeat-read windows, uniform-byte check, and live\n    \
              EDID oracle.\n\n\
            Outputs <out>, <out>.edid, and <out>.json atomically without overwriting."
    )]
    Backup {
        /// Output dump path (default: ./scaler_backup_<UTC>.bin; must not exist)
        out: Option<PathBuf>,
        /// Back up the entire 8 MiB SPI flash instead of the active 56-bank slot (~18 min)
        #[arg(long)]
        full: bool,
    },
    /// Offline validation of a 56-bank scaler image or 8 MiB backup dump
    CheckImage {
        /// 56-bank update payload / active-slot backup (0x380000) or 8 MiB dump
        image: PathBuf,
    },
    /// Verify live SPI flash against a 56-bank image or 8 MiB dump (fast CRC default, --full byte-for-byte)
    #[command(
        long_about = "Read-only verification of the RTD2739's GD25Q64C SPI flash against a local\n\
            image (56-bank payload/active-slot backup or full 8 MiB dump).\n\
            WARNING: enters ISP mode, which briefly blanks/resets the screen.\n\n\
            Modes:\n  \
            - Default (fast, ~2-5 s): checks the target slot's +0x00F800 identity\n    \
              header and runs hardware range CRC-8 on every 64 KiB bank (56 banks for\n    \
              a slot image, or all 128 banks for an 8 MiB dump).\n  \
            - --full (byte-for-byte, ~7.5 min slot / ~18 min full 8 MiB): reads every\n    \
              byte back from flash, checks SHA-256, and reports exact diff count and\n    \
              first differing address."
    )]
    Verify {
        /// 56-bank image (0x380000) or full 8 MiB dump (0x800000)
        image: PathBuf,
        /// Compare every byte instead of fast hardware bank CRC-8s (~7.5 min slot / ~18 min 8 MiB)
        #[arg(long)]
        full: bool,
        /// Target slot (default: live active slot for 56-bank images, all 128 banks for 8 MiB dumps)
        #[arg(long, value_enum)]
        slot: Option<SlotChoice>,
    },
    /// Gated A/B update of the inactive slot (auto-saves active-slot backup unless --backup or --no-backup)
    #[command(
        long_about = "Gated A/B firmware update for the RTD2739 scaler (writes inactive 56-bank slot\n\
            only; active slot, bank 0, and banks 123/125/127 are never touched).\n\n\
            Accepted <IMAGE> inputs:\n  \
            - Manufacturer 56-bank update payload or active-slot backup (0x380000).\n  \
            - 8 MiB backup dump (8,388,608 bytes) for rollback: automatically uses the\n    \
              active slot recorded in its validated .json sidecar, or pass\n    \
              --from-slot a|b to pick a specific slot explicitly.\n\n\
            Backup behavior before erase (56-bank active-slot or 8 MiB dumps accepted):\n  \
            - Omit --backup (default): auto-saves a verified active-slot 56-bank\n    \
              backup to ./scaler_backup_<UTC>.bin first (~7.5 min + ~11-12 min flash).\n  \
            - Pass --backup <new-path>: saves the verified active-slot backup first.\n  \
            - Pass --backup <existing>: verifies and reuses an existing 56-bank or\n    \
              8 MiB backup (~11-12 min flash only).\n  \
            - Pass --no-backup: skip backup and rely on A/B redundancy only (still\n    \
              reads and cross-checks live bank-0 table & EDID; ~11-12 min).\n\n\
            Run under `systemd-inhibit --what=sleep:idle`."
    )]
    Flash {
        /// 56-bank update payload / active-slot backup (0x380000) or 8 MiB dump
        image: PathBuf,
        /// Backup path (omit to auto-save, new path to save there, or existing verified backup to reuse)
        #[arg(long)]
        backup: Option<PathBuf>,
        /// Skip backup and rely on A/B redundancy only (still checks live bank-0 table & EDID)
        #[arg(long, conflicts_with = "backup")]
        no_backup: bool,
        /// For 8 MiB rollback dumps only: pick Slot A or B (default: sidecar's active_slot)
        #[arg(long, value_enum)]
        from_slot: Option<SlotChoice>,
        /// Non-interactive confirmation (otherwise type FLASH at the prompt)
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Subcommand)]
enum HubCmd {
    /// Show VL817 chip ID, SPI status, hub headers, and primary (0x20000) + fallback (0x28000) PD versions
    Info,
    /// Read-only backup of the entire 256 KiB Share-SPI flash (VL817 hub + primary & fallback PD slots)
    Backup {
        /// Output dump path (default: ./vl103r_backup_<UTC>.bin; must not exist)
        out: Option<PathBuf>,
    },
    /// Offline validation of a VL103R PD image (32 KiB slot, MSI 256 KiB combined image, or hub backup)
    CheckImage {
        /// MSI 256 KiB combined hub/PD image, standalone 32 KiB PD image, or hub backup
        image: PathBuf,
    },
    /// Gated USB-C PD update (flashes primary slot 0x20000..0x27FFF only; VL817 hub & Copy B untouched)
    #[command(
        long_about = "Gated USB-C PD firmware update for the VL103R controller.\n\n\
            The VL103R always boots its primary slot (0x20000..0x27FFF) first and falls\n\
            back to Copy B (0x28000..0x2FFFF) if primary is invalid. This command updates\n\
            ONLY the primary slot and never modifies the VL817 USB hub firmware\n\
            (0x00000..0x1FFFF) or Copy B fallback.\n\n\
            A verified 256 KiB full-chip backup is mandatory before any erase:\n  \
            - Omit --backup (default): auto-saves a verified backup to\n    \
              ./vl103r_backup_<UTC>.bin first.\n  \
            - Pass --backup <new-path>: saves the verified backup to that path first.\n  \
            - Pass --backup <existing>: verifies and reuses an existing backup (also\n    \
              used for recovery after an interrupted flash).\n\n\
            To roll back, pass your pre-update backup as both <IMAGE> and --backup.\n\
            After flashing, perform a full AC power cycle so the VL103R reloads from\n\
            0x20000."
    )]
    Flash {
        /// MSI 256 KiB combined hub/PD image, standalone 32 KiB PD image, or hub backup
        image: PathBuf,
        /// Backup path (omit to auto-save, new path to save there, or existing verified backup to reuse)
        #[arg(long)]
        backup: Option<PathBuf>,
        /// Non-interactive confirmation (otherwise type FLASH at the prompt)
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Subcommand)]
enum McuCmd {
    /// Show APROM/LDROM version, board tag, APROM checksum, and PDID (read-only 0xB0/0xB2)
    Info,
    /// Gated read-only LDROM probe: CONFIG0/CONFIG1, LDROM version, PDID (reboots MCU, no flash writes)
    #[command(
        long_about = "Read-only round-trip through the NUC1261SE4AE LDROM bootloader (0416:3F00).\n\n\
            Zero flash writes or erases are performed. Reboots the MCU briefly (~2 s USB\n\
            disconnect on 1462:3FA4; display output is unaffected), reads CONFIG0/CONFIG1,\n\
            LDROM version, and PDID, then unconditionally issues CMD_RUN_APROM (0xAB) to\n\
            return to normal mode and verifies the scaler 0x6E bridge.\n\n\
            Requires 0416:3F00 udev permissions (install udev/72-msi-mpg272ux.rules first)."
    )]
    LdromInfo {
        /// Non-interactive confirmation (otherwise type BOOT at the prompt)
        #[arg(long)]
        yes: bool,
    },
    /// Offline validation of a NUC1261 APROM image (size, vectors, model marker & USB descriptor)
    CheckImage {
        /// APROM image (<= 129,024 bytes, model index 0xAF/0xAE, 1462:3FA4 descriptor)
        image: PathBuf,
    },
    /// Gated APROM-only update (LDROM/CONFIG never touched; auto-recovers 0416:3F00; one-way)
    #[command(
        long_about = "Gated APROM-only firmware update for the NUC1261SE4AE control/ALED/UART MCU.\n\n\
            LDROM and hardware CONFIG0/CONFIG1 words are never modified. If the MCU is\n\
            already sitting in LDROM bootloader mode (0416:3F00), this command attaches\n\
            directly and recovers it.\n\n\
            WARNING: one-way update — NuMicro LDROM cannot read back existing APROM.\n\
            Archive a known-good APROM binary before upgrading."
    )]
    Flash {
        /// APROM image (<= 129,024 bytes, model index 0xAF/0xAE, 1462:3FA4 descriptor)
        image: PathBuf,
        /// Non-interactive confirmation (otherwise type FLASH at the prompt)
        #[arg(long)]
        yes: bool,
    },
}

fn run() -> Result<()> {
    let cli = Cli::parse();
    let model = cli.model;
    match cli.cmd {
        Cmd::Scaler { cmd } => match cmd {
            ScalerCmd::Backup { out, full } => scaler_ops::backup(out.as_deref(), full, model),
            ScalerCmd::Info { isp } => scaler_ops::info(isp, model),
            ScalerCmd::CheckImage { image } => scaler_ops::check_image(&image, model),
            ScalerCmd::Verify { image, full, slot } => {
                scaler_ops::verify(&image, full, slot, model)
            }
            ScalerCmd::Flash {
                image,
                backup,
                no_backup,
                from_slot,
                yes,
            } => scaler_ops::flash(&image, backup.as_deref(), no_backup, from_slot, model, yes),
        },
        Cmd::Hub { cmd } => match cmd {
            HubCmd::Backup { out } => hub::backup(out.as_deref(), model),
            HubCmd::Info => hub::info(model),
            HubCmd::CheckImage { image } => hub::check_image(&image, model),
            HubCmd::Flash { image, backup, yes } => {
                hub::flash_pd(&image, backup.as_deref(), model, yes)
            }
        },
        Cmd::Mcu { cmd } => match cmd {
            McuCmd::Info => mcu::info(model),
            McuCmd::LdromInfo { yes } => mcu::ldrom_info(model, yes),
            McuCmd::CheckImage { image } => mcu::check_image(&image, model),
            McuCmd::Flash { image, yes } => mcu::flash(&image, model, yes),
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
