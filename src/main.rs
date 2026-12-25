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
    /// VL817 + VL103R Share-SPI (256 KiB, read-only; PD updates via fwupd)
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
    /// Full 8 MiB backup with §8 validation, SHA-256 sidecar and live EDID save
    Backup {
        /// Output dump path (must not exist; .json sidecar and .edid are written alongside)
        out: PathBuf,
    },
    /// Dual-slot inspection: live CA query, bank-0 table, slot flags (enters ISP; may briefly reset display)
    Inspect,
    /// Gated A/B update of the inactive slot (requires a validated backup)
    Flash {
        /// 56-bank update payload (exactly 0x380000 bytes, e.g. public V021)
        image: PathBuf,
        /// Validated 8 MiB backup dump (with .json sidecar and .edid)
        #[arg(long)]
        backup: PathBuf,
        /// Explicit non-interactive confirmation (otherwise type FLASH at the prompt)
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Subcommand)]
enum HubCmd {
    /// Full 256 KiB Share-SPI backup with header/CRC validation
    Backup {
        /// Output dump path (must not exist; .json sidecar written alongside)
        out: PathBuf,
    },
    /// Chip identity, SPI status, hub headers and PD slot versions/CRCs
    Info,
    /// Offline-validate a 32 KiB VL103R PD image before handing it to fwupd
    CheckImage { image: PathBuf },
}

#[derive(Subcommand)]
enum McuCmd {
    /// APROM/LDROM version, APROM checksum and PDID (read-only 0xB0/0xB2)
    Info,
    /// Read-only LDROM round-trip: CONFIG0/CONFIG1, fwver, PDID (reboots MCU, no flash writes)
    LdromInfo {
        #[arg(long)]
        yes: bool,
    },
    /// Gated APROM-only update (LDROM/CONFIG never touched; auto-recovers 0416:3f00; one-way)
    Flash {
        /// APROM image (<= 129024 bytes, model index 0xAF, 1462:3FA4 descriptor)
        image: PathBuf,
        #[arg(long)]
        yes: bool,
    },
}

fn run() -> Result<()> {
    let cli = Cli::parse();
    match cli.cmd {
        Cmd::Scaler { cmd } => match cmd {
            ScalerCmd::Backup { out } => scaler_ops::backup(&out),
            ScalerCmd::Inspect => scaler_ops::inspect(),
            ScalerCmd::Flash { image, backup, yes } => scaler_ops::flash(&image, &backup, yes),
        },
        Cmd::Hub { cmd } => match cmd {
            HubCmd::Backup { out } => hub::backup(&out),
            HubCmd::Info => hub::info(),
            HubCmd::CheckImage { image } => hub::check_image(&image),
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