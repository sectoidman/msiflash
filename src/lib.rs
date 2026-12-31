//! msiflash — Linux firmware tool for MSI MPG QD-OLED monitors
//! (MPG 272URX QD-OLED and experimental MPG 322URX QD-OLED).
//! Implemented from the clean-room protocol documentation in docs/.

pub mod cli;
pub mod hidraw;
pub mod hub;
pub mod mcu;
pub mod models;
pub mod scaler;
pub mod scaler_ops;
pub mod ui;
pub mod util;