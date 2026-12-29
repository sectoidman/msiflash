# MSI MPG QD-OLED Family — Clean-Room Implementation Handoff

## 1. Clean-room export boundary

Export **only** these ten files into a fresh, separate repository or archive
for the implementation team:

- Root docs:
  - `docs/HANDOFF.md` (this file)
  - `docs/models.md` (cross-model matrix, auto-detection rules, and write gates)
- Shared chip wire protocols (`docs/protocols/`):
  - `docs/protocols/rtd2739-isp.md` (Realtek RTD2739 scaler ISP & dual-slot flash)
  - `docs/protocols/vli-vl817-vl103r.md` (VIA Labs VL817 + VL103R Share-SPI)
  - `docs/protocols/nuc1261-isp.md` (Nuvoton NUC1261SE4AE control/ALED/UART MCU)
  - `docs/protocols/mystic-light-rid72.md` (Mystic Light RGB — reference only; OpenRGB)
- Per-model profiles & offline test vectors:
  - `docs/mpg272urx/profile.md` (MSI MPG 272URX QD-OLED — all 3 chips live-validated)
  - `docs/mpg272urx/test-vectors.json` (moved from `docs/test-vectors.json`)
  - `docs/mpg322urx/profile.md` (MSI MPG 322URX QD-OLED — statically validated; writes blocked pending live probe)
  - `docs/mpg322urx/test-vectors.json`

Do **not** include any vendor packages, extracted binaries, dumps, proprietary
reverse-engineering artifacts, or earlier prototype scripts from the research
workspace.

## 2. Target deliverable and scope

**Target architecture:** a **standalone Linux CLI tool** with an explicit
static per-model profile table (`docs/models.md`), read-only backup / inspection
/ profile-probing first, and gated flashing per model and per subsystem behind
explicit operator confirmation.

| Subsystem | USB IDs | Implementation scope | Current live validation |
|---|---|---|---|
| RTD2739 scaler (`docs/protocols/rtd2739-isp.md`) | `1462:3FA4` (IF0, RID `0x05`) | **In scope** — backup, dual-slot inspection, gated Slot A/B flash | `mpg272urx` **end-to-end live-confirmed** (`FW.010` -> `FW.021`); `mpg322urx` static only (writes blocked) |
| VL817 + VL103R USB-C hub/PD (`docs/protocols/vli-vl817-vl103r.md`) | `2109:0817`, `2109:2817`, `2109:8817` | **In scope** — 256 KiB Share-SPI backup, VL103R primary-slot (`0x20000`) update; **hard-block** `0x00000–0x1FFFF` | `mpg272urx` **end-to-end live-confirmed** (`10.151.6.33` -> `10.151.7.33`); `mpg322urx` identical 256 KiB image (writes blocked pending live topology probe) |
| NUC1261SE4AE control/ALED/UART MCU (`docs/protocols/nuc1261-isp.md`) | `1462:3FA4` (IF0, RID `0x01`) -> `0416:3F00` | **In scope** — APROM/LDROM/PDID queries, gated APROM-only NuMicro ISP update | `mpg272urx` **end-to-end live-confirmed** (`V6.0` -> `V6.1`, 4.9 s); `mpg322urx` static only (writes blocked pending live `ldrom-info`) |
| Mystic Light rear RGB (`docs/protocols/mystic-light-rid72.md`) | `1462:3FA4` (IF0, RID `0x72`) | **Out of scope for CLI** — handled by upstream OpenRGB (`RGBController_MSIMonitor72`, July 2026+) | `mpg272urx` layout 34 (`0x22`) + `GET_FEATURE 0x72` live-confirmed |
| Ordinary OSD controls (DDC/CI & RID `0x11`) | DisplayPort/HDMI DDC/CI; `1462:3FA4` RID `0x11` | **Out of scope** — covered by `ddcutil` and public community tooling | Not tested |
| Back-panel joystick MCU | N/A | **Out of scope** — no firmware package distributed | Not tested |

## 3. Linux udev rules (unprivileged access)

Install under `/etc/udev/rules.d/72-msi-mpg272ux.rules` (or
`/usr/lib/udev/rules.d/` via package) and reload with
`udevadm control --reload-rules && udevadm trigger`:

```udev
# MSI MPG QD-OLED — NUC1261 HID bridge (APROM + LDROM ISP) and VL817 USB hub
SUBSYSTEM=="hidraw", ATTRS{idVendor}=="1462", ATTRS{idProduct}=="3fa4", TAG+="uaccess"
SUBSYSTEM=="usb",    ATTR{idVendor}=="1462",  ATTR{idProduct}=="3fa4",  TAG+="uaccess"
SUBSYSTEM=="hidraw", ATTRS{idVendor}=="0416", ATTRS{idProduct}=="3f00", TAG+="uaccess"
SUBSYSTEM=="usb",    ATTR{idVendor}=="0416",  ATTR{idProduct}=="3f00",  TAG+="uaccess"
SUBSYSTEM=="usb",    ATTR{idVendor}=="2109",  ATTR{idProduct}=="0817",  TAG+="uaccess"
SUBSYSTEM=="usb",    ATTR{idVendor}=="2109",  ATTR{idProduct}=="2817",  TAG+="uaccess"
```

Note: `2109:0817` and `2109:2817` are generic VIA Labs VID:PIDs; verify the
monitor's downstream topology (`1462:3FA4` attached to `2109:2817`, paired via
sysfs `port/peer/device` to `2109:0817`) and chip registers (`0xF88E == 0x38`,
`0xF88F == 0x35`) before opening the Share-SPI interface.

## 4. Multi-model architecture & read-only `probe` command

1. **Offline unit tests:** iterate over every model directory's
   `test-vectors.json` (`docs/mpg272urx/test-vectors.json`,
   `docs/mpg322urx/test-vectors.json`), and include cross-model refusal tests
   proving an `mpg322urx` image is rejected on an `mpg272urx` monitor and vice
   versa.
2. **Per-model profile table (`docs/models.md`):** replace hardcoded
   `mpg272urx` constants with a static `ModelProfile` table carrying per-model,
   per-subsystem `write_validated` flags. Auto-detect the connected monitor via
   zero-ISP Report ID `0x01` (`5800140` + `58001?0`) cross-checked against MSI
   DRM EDID product code.
3. **Strictly read-only `probe` subcommand (for onboarding new units such as
   `mpg322urx`):**
   - Must **never** construct write authorization or emit any WRSR, `#WP`
     write, erase, program, or reset command.
   - Collects a single sanitized JSON summary (never querying monitor serial
     `5800130`):
     - USB topology (`1462:3FA4` parent/port, `2109:2817`/`0817` sysfs peer,
       `1462:3FA4` IF0 report descriptor length & Report IDs);
     - Connected MSI DRM EDID manufacturer/product codes (`mfg == 0x6936`);
     - Zero-ISP RID `0x01` queries (`58001<0`, `5800140`, `5800150`, `58001?0`)
       and live `CA 01`/`CA 02`/`CA 04`;
     - MCU `0xB0`/`0xB2` (and optional `--ldrom` read-only `0xA0 -> 0416:3F00
       -> 0xA2 -> 0xAB` round-trip for `CONFIG0`/`CONFIG1`);
     - Hub `0xF88E`/`0xF88F`, `RDSR`, JEDEC, `HD1`/`HD2`, actual VL103R `idh...`
       board tag, and Copy A/B versions/CRCs (when `2109:0817` is present);
     - Optional `--isp` read-only scaler metadata: scaler ID (`0x0000`/`0x000F`),
       SPI JEDEC ID (without rejecting non-`GD25Q64C`), live `SR1/SR2/SR3`
       (`0x05`/`0x35`/`0x15` — read-only!), live `0x109B`/`0x223B`, Bank-0 scan
       for the two 20-byte `SlotRecord`s matching live `CA 02`/`CA 04`, both
       Bank-1 flags and `+0x00F800` slot headers, 4 MiB vs 8 MiB address-wrap
       check (`0x000000` vs `0x400000`), and 128-bank hardware range-CRC map
       identifying all non-`0xFF` out-of-slot banks, followed by non-resetting
       `0x6F` bit-7 clear exit.
4. **Promoting a new model to write-enabled:** keep `flash` hard-blocked for
   any model with `write_validated = false` until its live probe checklist (and
   a Stage-A blank-bank `#WP`/WRSR test for scaler writes) passes on real
   hardware and its `docs/<model>/profile.md` is updated.
