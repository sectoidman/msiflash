# Model Profile — MSI MPG 272URX QD-OLED (`mpg272urx`)

**Status:** All three updatable subsystems (`scaler`, `hub` VL103R PD, and `mcu`
NUC1261 APROM) are **end-to-end live-validated** on target hardware.

- **Chip protocols:** [rtd2739-isp.md](../protocols/rtd2739-isp.md),
  [vli-vl817-vl103r.md](../protocols/vli-vl817-vl103r.md),
  [nuc1261-isp.md](../protocols/nuc1261-isp.md),
  [mystic-light-rid72.md](../protocols/mystic-light-rid72.md)
- **Test vectors:** `docs/mpg272urx/test-vectors.json`

## 1. Identity (CONFIRMED LIVE)

| Field | Value |
|---|---|
| Retail model | MSI MPG 272URX QD-OLED |
| EDID manufacturer / product | `0x6936` (`MSI`) / `0x4CD7` (`MPG272UX OLED`) |
| `+0x00F800` model / panel / tag | `"MPG272UX OLED"` / `"SDC QMC265AA01-D01"` / `0x02` |
| Model index (`5800140`, `+0xF827`, MCU `'Inde'+4`) | `0xAF` (optional / `0xFF` in `FW.010` scaler `+0xF827`) |
| Controller revision (`5800150`) | `"V21"` |

## 2. RTD2739 Scaler (CONFIRMED LIVE END-TO-END)

| Parameter | Value |
|---|---|
| Silicon | `RTD2739-YUF-CG` (`0x0000 = 0xD4`, `0x000F = 0x12`, type `0x47`) |
| SPI flash | GigaDevice `GD25Q64C` (`C8 40 17 16`), 8 MiB (`0x800000`, 128 banks) |
| Payload size | `0x380000` (3,670,016 B = 56 banks) |
| Bank-0 A/B table offsets | Slot A `0x00A62C`, Slot B `0x00A640` |
| Slot A geometry | Banks `2..57`, flag Bank 1 sector `14` (`0x01E000`), flag `@ 0x01E304` (5 B), identity `@ 0x02F800` |
| Slot B geometry | Banks `58..113`, flag Bank 1 sector `15` (`0x01F000`), flag `@ 0x01F304` (5 B), identity `@ 0x3AF800` |
| Out-of-slot preserved banks | Bank `0` (bootloader), Bank `1` (active slot flag), Banks `123`, `125`, `127` |
| Hardware `#WP` registers | `0x109B` (`mask 0xF0, val 0x01`), `0x223B` (`mask 0xFE, val 0x01`; restore `0x223B` before `0x109B`) |
| Factory status registers | `SR1 = 0xFC`, `SR2 = 0x00`, `SR3 = 0x20` (preserve `SR3` across WRSR unprotect/re-protect) |
| Verified packages | `FW.010` (Slot A factory), `FW.021` (`sum16 = 0xD9B0`, live-flashed to Slot B in 694.6 s and booted) |

## 3. VL817 + VL103R USB-C Hub / PD (CONFIRMED LIVE END-TO-END)

| Parameter | Value |
|---|---|
| USB devices | `2109:0817` (VL817 USB3, `bcdDevice 8.33`), `2109:2817` (VL817 USB2, Port 4 -> `1462:3FA4`, Port 5 -> `2109:8817`), `2109:8817` (VL103R Billboard) |
| Hub chip ID | `0xF88E = 0x38`, `0xF88F = 0x35` |
| Share-SPI flash | `GD25Q20C` (JEDEC prefix `C8 40`), 256 KiB (`0x40000`) |
| Hub tag (`0x00000–0x1FFFF`, HARD-BLOCKED) | `idh3538_C0______idc0097_ids1003_` |
| VL103R PD board tag (`0x20000` / `0x28000`) | `idh3552_A0______idc0097_ids0021_` |
| Verified PD transition | `0x0A970621` (`10.151.6.33`, CRC-16 `0x6446`) -> `0x0A970721` (`10.151.7.33`, CRC-16 `0x3211`) live-flashed, AC-reloaded, and USB-C PD charging verified |

## 4. NUC1261SE4AE Control / ALED / UART MCU (CONFIRMED LIVE END-TO-END)

| Parameter | Value |
|---|---|
| USB IDs | `1462:3FA4` (IF0 `bInterfaceNumber == 00`, 150 B HID descriptor) -> `0416:3F00` (NuMicro LDROM) |
| Silicon / PDID | `NUC1261SE4AE` (`0x01205206`) |
| LDROM / layout versions | LDROM `0x15`, Mystic Light layout `0x22` (34, 9 rear LEDs; handled by OpenRGB) |
| Live `CONFIG0` / `CONFIG1` | `CONFIG0 = 0xFFFFFB7E` (`CBS=01` Boot from LDROM, unlocked, Data Flash enabled), `CONFIG1 = 0x0001F800` (max APROM = 129,024 B) |
| Verified APROM transition | `V6.0` (`0x60`, checksum `0x00000594`) -> `V6.1` (`0x61`, 63,928 B, `sum16 = 0x4C4A`, serial `A02025091502`) live-flashed in 4.9 s |
