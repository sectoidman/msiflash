//! msiflash CLI entrypoint. Read-only by default; every flash path is gated
//! behind explicit operator confirmation plus the subsystem's spec preconditions.

use clap::Parser;
use msiflash::{
    cli::{Cli, Cmd, HubCmd, McuCmd, ScalerCmd},
    hub, mcu, scaler_ops, ui,
    util::Result,
};
use std::process::ExitCode;

fn run() -> Result<()> {
    let cli = Cli::parse();
    match cli.cmd {
        Cmd::Scaler { cmd } => match cmd {
            ScalerCmd::Backup { out, full, target } => {
                scaler_ops::backup(out.as_deref(), full, target.serial.as_deref())
            }
            ScalerCmd::Info { isp, target } => scaler_ops::info(isp, target.serial.as_deref()),
            ScalerCmd::CheckImage { image } => scaler_ops::check_image(&image),
            ScalerCmd::Verify {
                image,
                full,
                slot,
                target,
            } => scaler_ops::verify(&image, full, slot, target.serial.as_deref()),
            ScalerCmd::Flash {
                image,
                backup,
                no_backup,
                from_slot,
                yes,
                target,
            } => scaler_ops::flash(
                &image,
                backup.as_deref(),
                no_backup,
                from_slot,
                target.serial.as_deref(),
                yes,
            ),
        },
        Cmd::Hub { cmd } => match cmd {
            HubCmd::Backup { out, target } => hub::backup(out.as_deref(), target.serial.as_deref()),
            HubCmd::Info { target } => hub::info(target.serial.as_deref()),
            HubCmd::CheckImage { image } => hub::check_image(&image),
            HubCmd::Flash {
                image,
                backup,
                yes,
                target,
            } => hub::flash_pd(&image, backup.as_deref(), target.serial.as_deref(), yes),
        },
        Cmd::Mcu { cmd } => match cmd {
            McuCmd::Info { target } => mcu::info(target.serial.as_deref()),
            McuCmd::LdromInfo { yes, target } => mcu::ldrom_info(target.serial.as_deref(), yes),
            McuCmd::CheckImage { image } => mcu::check_image(&image),
            McuCmd::Flash { image, yes, target } => mcu::flash(&image, target.serial.as_deref(), yes),
        },
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            ui::error(&e.to_string());
            if msiflash::util::is_cancelled() {
                ExitCode::from(130)
            } else {
                ExitCode::FAILURE
            }
        }
    }
}
