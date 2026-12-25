//! msiflash — clean-room Linux firmware tool for the MSI MPG 272UX OLED.
//! Implemented solely from docs/ (the reverse-engineering team's sanitized
//! handoff); no vendor code or artifacts were consulted.

pub mod hidraw;
pub mod hub;
pub mod mcu;
pub mod scaler;
pub mod scaler_ops;
pub mod ui;
pub mod util;