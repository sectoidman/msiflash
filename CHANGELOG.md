# Changelog

All notable changes to `msiflash` are documented in this file.

## [0.4.2] - 2026-12-31

### Changed
- Refactored tests out of application source files.
- Wrote state machine fault injection testing to try and catch race conditions in the future.

### Fixed
- Fixed `Tunnel::isp_enter()` so a timeout/NACK on the status readback after `0x6F=0x81` ACKed runs `exit_isp_nonreset()` instead of stranding the scaler in ISP (caught by new stateful fault-injection tests across scaler, MCU, and hub sessions).

## [0.4.1] - 2026-12-31

### Changed
- Added a danger card with appropriate scariness for mid-flash interrupt confirmation, updated `examples/ui_preview.rs` (runs for longer + simulated mid-flash interrupt prompt), and refreshed package descriptions and CLI help text.

### Fixed
- Removed a redundant post-ISP `query_running_info` RID `0x01` call in `scaler info --isp` that could race the scaler's post-ISP wakeup/re-init and cause a spurious 5 s `HID read timeout` (reuses `mon.running` already queried before entering ISP, matching `scaler info`).
- Handled `SIGINT`/`SIGTERM` (Ctrl-C) gracefully: short critical operations (`info`, `hub flash`, `mcu` LDROM/flash, and scaler `0x6E`/`0x6A` port switches) are uninterruptible, long read-only scaler operations (`backup`, `verify --full`) exit ISP cleanly at the next 4 KiB read, and `scaler flash` pauses between banks (takes up to ~20–25 seconds) to warn and ask for confirmation before leaving the inactive slot in a corrupted state.

## [0.4.0] - 2026-12-30

### Added
- **macOS support (Apple Silicon & Intel):** unified HID transport on `hidapi 2.6` (`linux-native-basic-udev` on Linux preserving the static-pie binary; `macos-shared-device` IOKit on macOS), cross-platform `nusb` USB topology resolution, macOS `ioreg` EDID lookup (`IOMobileFramebuffer` / `IODisplayConnect`), and `caffeinate -i` sleep-inhibit hints.
- **MSI MPG 322URX QD-OLED (`mpg322urx`) support:** auto-detected alongside MPG 272URX with cross-model image and backup refusal. Hub hardware (`2109:2817` Port 4, VL817 `38/35`, `GD25Q20C`, VL103R board tag) is live-confirmed identical; `scaler` and `mcu` write paths remain marked `EXPERIMENTAL` but with high confidence they are correct.
- **Multi-monitor selection:** interactive picker displaying model, per-unit serial (`5800130`), FW version, and USB port when multiple monitors are attached, plus `--serial <sn>` on all online USB subcommands and a `Serial` row in `scaler info`.
- **USB 2.0 direct (`2109:2817`) hub fallback:** `hub info`, `hub backup`, and `hub flash` fall back automatically to the monitor's own `2109:2817` USB 2.0 hub when no `2109:0817` USB 3.0 companion is present (e.g. single-cable USB-C 4-lane DP Alt Mode); live-verified byte-for-byte identical for both reads and primary PD writes.
- **At-risk EDID fallback:** `scaler backup` and `scaler flash` warn clearly and let the user proceed at-risk when the OS or display adapter does not expose raw EDID (recorded as `"edid_available": false` in the `.json` sidecar).
- **Build-time shell completions:** `make` and `PKGBUILD` generate `bash`, `zsh`, and `fish` completions via `examples/gen_completions.rs`.
- **GitHub Actions CI:** `.github/workflows/ci.yml` runs `make && make test` on both `ubuntu-latest` and `macos-latest`.

### Changed
- Extracted clap CLI definitions into `src/cli.rs` and scoped `--serial` to online USB subcommands only (offline `check-image` commands reject `--serial`).
- Removed `EXPERIMENTAL` banners and warnings from `hub` commands now that hub hardware is confirmed identical across MPG 272URX and MPG 322URX.
- Updated `docs/` with live-confirmed MPG 322URX read-only observations and live-verified `2109:2817` USB 2.0 hub read/write parity.

### Fixed
- Used checked `u16` arithmetic in `scaler::parse_slot` to avoid debug overflow panics on arbitrary Bank-0 bytes.
- Pinned `mcu` LDROM reboot/re-enumeration (`enter_ldrom`) to the selected monitor's USB port when multiple monitors are attached.

## [0.3.0] - 2026-12-25

**Note - First public release**

### Added
- `scaler verify <image> [--full] [--slot a|b]` (fast hardware bank CRC-8 default or byte-for-byte verification).
- Non-intrusive live `scaler info` default (no screen blanking) alongside `scaler info --isp` for bank-0 table, flags, protection registers, and both A/B slot versions.
- Default active-slot 56-bank `scaler backup` (~7.5 min) alongside `--full` 8 MiB archival dump (~18 min), auto-backup defaults on `scaler flash` and `hub flash`, `--from-slot a|b` rollback from 8 MiB dumps, and `--no-backup` on `scaler flash`.
- `mcu ldrom-info` gated read-only LDROM round-trip probe (`CONFIG0`/`CONFIG1`, LDROM version, PDID, unconditional `CMD_RUN_APROM` return).
- Offline UI preview (`examples/ui_preview.rs`, `make preview`).
- `Makefile` (static-pie Linux build + udev install/uninstall), Arch `PKGBUILD`, and `GPL-3.0-or-later` `LICENSE`.

### Changed
- Standardized subcommand ordering (`info`, `backup`, `check-image`, `verify`, `flash`) and aligned `--help` documentation across all subsystems.

## [0.2.0] - 2026-12-24

### Added
- Styled terminal UI (`src/ui.rs`: rounded summary/confirmation cards, status badges, spinners, and progress bars).
- Expanded protocol write fences, recovery paths, and offline spec-vector tests.

## [0.1.0] - 2026-12-24

### Added
- Initial clean-room Linux implementation of `msiflash` for MSI MPG 272URX QD-OLED across RTD2739 scaler, VL817 + VL103R USB-C hub/PD, and NUC1261SE4AE control/ALED/UART MCU.
- Linux `udev/72-msi-mpg272ux.rules` and clean-room protocol documentation under `docs/`.
