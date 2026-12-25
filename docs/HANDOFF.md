# MSI MPG 272UX OLED — Clean-Room Implementation Handoff

## 1. Clean-room export boundary

Export **only** these seven files into a fresh, separate repository or archive
for the implementation team:

- `docs/HANDOFF.md` (this file)
- `docs/REVIEW-FEEDBACK.md` (clean-room review feedback on `msiflash` v0.1.0 + errata notes)
- `docs/test-vectors.json` (offline parser & checksum test vectors)
- `docs/scaler/protocol.md` (RTD2739 scaler ISP & dual-slot flash spec)
- `docs/usb-c-hub/protocol.md` (VIA Labs VL817 + VL103R Share-SPI spec)
- `docs/aled-uart/protocol.md` (Nuvoton NUC1261SE4AE control/ALED/UART MCU spec)
- `docs/lighting/protocol.md` (Mystic Light RGB spec — kept for posterity; see §2)

Do **not** include any vendor packages, extracted binaries, dumps, proprietary
reverse-engineering artifacts, or earlier prototype scripts from the research
workspace.

## 2. Target deliverable and scope

**Target architecture:** a **standalone Linux CLI tool** (read-only backup and
verification first, gated flashing per subsystem behind explicit confirmation).

| Subsystem | USB IDs | Implementation scope | Live status |
|---|---|---|---|
| RTD2739 scaler (`docs/scaler/protocol.md`) | `1462:3FA4` (IF0, RID `0x05`) | **In scope** — backup, dual-slot inspection, gated Slot A/B flash | **End-to-end live-confirmed** (`FW.010` Slot A -> `FW.021` Slot B in 694.6 s: `CA` query, `#WP`, WRSR, 4 KiB flag clear, 56-bank write + byte verify, `[AA FF AA FF FF]` commit, `0xEE` reset, post-boot `CA 02` -> Slot A `start_bank=2`) |
| VL817 + VL103R USB-C hub/PD (`docs/usb-c-hub/protocol.md`) | `2109:0817`, `2109:2817`, `2109:8817` | **In scope** — 256 KiB Share-SPI backup, VL103R primary-slot (`0x20000`) update; **hard-block** `0x00000–0x1FFFF` by default | Full 256 KiB read, `RDSR=0x00`, and end-to-end VL103R `0x20000` update + AC reload (`10.151.6.33` -> `10.151.7.33`) live-confirmed |
| NUC1261SE4AE control/ALED/UART MCU (`docs/aled-uart/protocol.md`) | `1462:3FA4` (IF0, RID `0x01`) -> `0416:3F00` | **In scope** — APROM/LDROM/PDID queries, gated APROM-only NuMicro ISP update | **End-to-end live-confirmed** (`V6.0` `0x60` -> `V6.1` `0x61`, 63,928 B / 1,142 packets in 4.9 s, checksum `0x4C4A`, serial `A02025091502`, `CONFIG0=0xFFFFFB7E` LDROM-boot, `CONFIG1=0x0001F800`) |
| Mystic Light rear RGB (`docs/lighting/protocol.md`) | `1462:3FA4` (IF0, RID `0x72`) | **Out of scope for CLI** — handled by upstream OpenRGB (`RGBController_MSIMonitor72`, July 2026+); spec retained for posterity | Layout 34 (`0x22`) + `GET_FEATURE 0x72` live-confirmed |
| Ordinary OSD controls (DDC/CI & RID `0x11`) | DisplayPort/HDMI DDC/CI; `1462:3FA4` RID `0x11` | **Out of scope** — covered by `ddcutil` and public community tooling | Not tested |
| Back-panel joystick MCU | N/A | **Out of scope** — no firmware package distributed for this model | Not tested |

## 3. Linux udev rules (unprivileged access)

Install under `/etc/udev/rules.d/72-msi-mpg272ux.rules` and reload with
`udevadm control --reload-rules && udevadm trigger`:

```udev
# MSI MPG 272UX OLED — NUC1261 HID bridge (APROM + LDROM ISP) and VL817 USB hub
SUBSYSTEM=="hidraw", ATTRS{idVendor}=="1462", ATTRS{idProduct}=="3fa4", TAG+="uaccess"
SUBSYSTEM=="usb",    ATTR{idVendor}=="1462",  ATTR{idProduct}=="3fa4",  TAG+="uaccess"
SUBSYSTEM=="hidraw", ATTRS{idVendor}=="0416", ATTRS{idProduct}=="3f00", TAG+="uaccess"
SUBSYSTEM=="usb",    ATTR{idVendor}=="0416",  ATTR{idProduct}=="3f00",  TAG+="uaccess"
SUBSYSTEM=="usb",    ATTR{idVendor}=="2109",  ATTR{idProduct}=="0817",  TAG+="uaccess"
SUBSYSTEM=="usb",    ATTR{idVendor}=="2109",  ATTR{idProduct}=="2817",  TAG+="uaccess"
```

Note: `2109:0817` and `2109:2817` are generic VIA Labs VID:PIDs; verify the
monitor's downstream topology (`1462:3FA4` attached to `2109:2817`) and chip
registers (`0xF88E == 0x38`, `0xF88F == 0x35`) before opening the Share-SPI
interface.

## 4. Mandatory bring-up order and unvalidated-live write gates

Build and verify the CLI in strict stages using `docs/test-vectors.json` first:

1. **Offline unit tests:** pass every CRC-8, CRC-16/USB, DDC/CI checksum,
   bank-0 A/B table, 5-report `0x70` header, SPI address encoding, and LDROM
   16-bit checksum vector in `docs/test-vectors.json`.
2. **Read-only hardware verification:** implement and test full backups for
   RTD2739 (8 MiB), VL817+VL103R (256 KiB), and NUC1261 (`0xB0`/`0xB2`) with
   an advisory `flock` lock across `1462:3FA4` operations.
3. **Live validation summary and remaining write gate:**
   - **Scaler (`RTD2739`):** **fully live-confirmed end-to-end** (`FW.010` ->
     `FW.021` into Slot B banks `58..113`, 694.6 s: `CA` query, `#WP` release
     `0x109B`/`0x223B`, WRSR unprotect/re-protect `SR1=0xFC`/`SR3=0x20`, 4 KiB
     `0x20` flag clear CRC `0x09`, 56-bank 5-report `0x70` program + 64 KiB
     byte verify, 5-byte `[AA FF AA FF FF]` commit CRC `0x14`, `0xEE` bit-1
     reset, and post-boot switch confirmed by `CA 02` -> `start_bank=2`,
     `CA 04` -> `0x01E304`).
   - **USB-C Hub/PD (`VL817 + VL103R`):** **fully live-confirmed end-to-end**
     (primary-slot `0x20000–0x27FFF` erase/write, 256 KiB byte-for-byte
     read-back verify `0x0A970621` -> `0x0A970721` `CRC-16/USB 0x3211`,
     post-AC-power-cycle reload `10.151.7.33` live, and USB-C PD laptop
     charging confirmed). Never erase `0x00000–0x1FFFF` (`1462:3FA4` hangs
     behind `2109:2817` Port 4) and confirm valid fallback at `0x28000–0x2FFFF`
     beforehand.
   - **Control/ALED MCU (`NUC1261SE4AE`):** **fully live-confirmed
     end-to-end** (`0xB0`/`0xB2`, `0xA0` -> `0416:3F00`, `CONFIG0 = 0xFFFFFB7E`
     LDROM cold-boot recovery, `CONFIG1 = 0x0001F800` max APROM = 129,024 B,
     and full `CMD_UPDATE_APROM` `V6.0` -> `V6.1` 63,928 B / 1,142 packets in
     4.9 s -> `CMD_RUN_APROM` -> `1462:3FA4` serial `A02025091502`, APROM
     `0x61`, checksum `0x4C4A`, scaler `0x6E` ACK=1). Never modify LDROM or
     `CONFIG0`/`CONFIG1`, and note LDROM cannot read back APROM flash.
