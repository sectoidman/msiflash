# MSI MPG QD-OLED Family — Clean-Room Hardware & Protocol Reference

## 1. Clean-room export boundary

Export **only** these ten files into a fresh, separate repository or archive:

- Root docs:
  - `docs/HANDOFF.md` (this index, subsystem inventory, udev rules, and hardware caveats)
  - `docs/models.md` (cross-model hardware matrix and validation status)
- Shared chip wire protocols (`docs/protocols/`):
  - `docs/protocols/rtd2739-isp.md` (Realtek RTD2739 scaler ISP & dual-slot flash)
  - `docs/protocols/vli-vl817-vl103r.md` (VIA Labs VL817 + VL103R Share-SPI)
  - `docs/protocols/nuc1261-isp.md` (Nuvoton NUC1261SE4AE control/ALED/UART MCU)
  - `docs/protocols/mystic-light-rid72.md` (Mystic Light RGB — reference only; handled by OpenRGB)
- Per-model hardware profiles & offline test vectors:
  - `docs/mpg272urx/profile.md` (MSI MPG 272URX QD-OLED — all 3 chips live-validated)
  - `docs/mpg272urx/test-vectors.json`
  - `docs/mpg322urx/profile.md` (MSI MPG 322URX QD-OLED — read-only live-confirmed across all 3 chips; hub identical; scaler/MCU writes & LDROM pending)
  - `docs/mpg322urx/test-vectors.json`

Do **not** include any vendor packages, extracted binaries, dumps, proprietary
reverse-engineering artifacts, or earlier prototype scripts from the research
workspace.

## 2. Subsystem inventory and live validation status

| Subsystem | USB IDs | Protocol doc | Live validation status |
|---|---|---|---|
| RTD2739 scaler | `1462:3FA4` (IF0, RID `0x05`) | `docs/protocols/rtd2739-isp.md` | `mpg272urx` **end-to-end live-confirmed** (`FW.010` -> `FW.021`); `mpg322urx` **read-only live-confirmed** (`GD25Q64C`, `@0x00A62C`, `SR`/`#WP`, `FW.010`/`FW.024`; writes pending) |
| VL817 + VL103R USB-C hub/PD | `2109:0817`, `2109:2817`, `2109:8817` | `docs/protocols/vli-vl817-vl103r.md` | `mpg272urx` **end-to-end live-confirmed** (`10.151.6.33` -> `10.151.7.33`, both USB3 `0817` & USB2 `2817` direct); `mpg322urx` **read-only live-confirmed** (identical Port 4, VL817 `38/35`, `GD25Q20C`, `HD1`/`HD2`, PD tag) |
| NUC1261SE4AE control/ALED/UART MCU | `1462:3FA4` (IF0, RID `0x01`) -> `0416:3F00` | `docs/protocols/nuc1261-isp.md` | `mpg272urx` **end-to-end live-confirmed** (`V6.0` -> `V6.1`, 4.9 s); `mpg322urx` **APROM live-confirmed** (`V5.9`, `Board=0x22`, `LDROM=0x15`, `PDID=0x01205206`; LDROM `CONFIG0/1` & writes pending) |
| Mystic Light rear RGB | `1462:3FA4` (IF0, RID `0x72`) | `docs/protocols/mystic-light-rid72.md` | `mpg272urx` layout 34 (`0x22`) + `GET_FEATURE 0x72` live-confirmed (reference only; upstream OpenRGB `RGBController_MSIMonitor72`) |
| Ordinary OSD controls | DisplayPort/HDMI DDC/CI; `1462:3FA4` RID `0x11` | Out of scope (`ddcutil` / community tools) | Not tested |
| Back-panel joystick MCU | N/A | Out of scope (no public firmware distributed) | Not tested |

## 3. Linux udev rules (unprivileged access)

```udev
# MSI MPG QD-OLED — NUC1261 HID bridge (APROM + LDROM ISP) and VL817 USB hub
SUBSYSTEM=="hidraw", ATTRS{idVendor}=="1462", ATTRS{idProduct}=="3fa4", TAG+="uaccess"
SUBSYSTEM=="usb",    ATTR{idVendor}=="1462",  ATTR{idProduct}=="3fa4",  TAG+="uaccess"
SUBSYSTEM=="hidraw", ATTRS{idVendor}=="0416", ATTRS{idProduct}=="3f00", TAG+="uaccess"
SUBSYSTEM=="usb",    ATTR{idVendor}=="0416",  ATTR{idProduct}=="3f00",  TAG+="uaccess"
SUBSYSTEM=="usb",    ATTR{idVendor}=="2109",  ATTR{idProduct}=="0817",  TAG+="uaccess"
SUBSYSTEM=="usb",    ATTR{idVendor}=="2109",  ATTR{idProduct}=="2817",  TAG+="uaccess"
```

`2109:0817` and `2109:2817` are generic VIA Labs VID:PIDs shared by unrelated
hubs. On these monitors, `1462:3FA4` attaches downstream of `2109:2817`, whose
physical USB 3.0 companion (`2109:0817`) is exposed in Linux sysfs via
`/sys/bus/usb/devices/<hub2>/port/peer/device`, with VL817 chip ID registers
`0xF88E == 0x38` and `0xF88F == 0x35`.

## 4. Hardware facts and caveats across units and models

- **Per-unit serial numbers (`5800130` vs USB / EDID):**
  - `1462:3FA4` USB string serial (`A02025091502`), `2109:8817` Billboard
    serial (`0000000000000001`), and Bank-55 EDID serial (`01 01 01 01`) are
    all static across units of the same model.
  - Report ID `0x01` `5800130\r` (`docs/protocols/rtd2739-isp.md` §4.2) returns
    a real per-unit printable ASCII serial (CR `0x0D`-terminated, variable
    length, no length prefix), though factory-repaired/RMA boards can return a
    blank or default value.
  - `5800130` is only available in normal APROM mode (`1462:3FA4`); it is not
    available while the MCU is in `0416:3F00` LDROM mode, and it identifies the
    USB device only (two identical monitors still expose byte-identical EDIDs
    on their DisplayPort/HDMI DRM connectors).
- **Shared VL817 hub topology:** `1462:3FA4` sits downstream of `2109:2817`;
  regions `0x00000–0x1FFFF` of the Share-SPI flash hold the VL817 hub firmware
  and are separate from the VL103R PD slots (`0x20000–0x27FFF` primary,
  `0x28000–0x2FFFF` fallback).
- **NUC1261 APROM read-out:** Standard NuMicro LDROM (`0416:3F00`) does not
  provide an APROM read-out command; LDROM and `CONFIG0`/`CONFIG1` hold the
  hardware cold-boot LDROM recovery configuration (`CONFIG0 = 0xFFFFFB7E`).
- **Remaining unconfirmed hardware items on `mpg322urx`:** Read-only live
  inspection on a physical `mpg322urx` confirmed identical silicon, JEDEC IDs
  (`GD25Q64C` / `GD25Q20C`), Bank-0 table offset (`0x00A62C`), `SR`/`#WP`
  values (`fc/00/20`, `0x109B=0x01`/`0x223B=0x00`), hub Port 4 topology, and
  `PDID = 0x01205206` / `LDROM = 0x15`. Still unverified live: OS EDID
  (`0x4DD2`), out-of-slot preserved banks (full 8 MiB dump), `0416:3F00` LDROM
  `CONFIG0`/`CONFIG1`, and live scaler/MCU write paths. See
  `docs/mpg322urx/profile.md` §5.
