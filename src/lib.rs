//! msiflash — Linux firmware tool for the MSI MPG 272UX OLED.
//! Implemented from the clean-room protocol documentation in docs/.

pub mod hidraw;
pub mod hub;
pub mod mcu;
pub mod scaler;
pub mod scaler_ops;
pub mod ui;
pub mod util;