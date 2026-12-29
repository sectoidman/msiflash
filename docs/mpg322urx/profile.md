# Model Profile — MSI MPG 322URX QD-OLED (`mpg322urx`)

**Status:** **STATICALLY VALIDATED ONLY — WRITES BLOCKED** across all three
subsystems until a live unit completes the read-only probe checklist (§5) and
(for scaler writes) a single-bank Stage-A `#WP`/WRSR check.

- **Chip protocols:** [rtd2739-isp.md](../protocols/rtd2739-isp.md),
  [vli-vl817-vl103r.md](../protocols/vli-vl817-vl103r.md),
  [nuc1261-isp.md](../protocols/nuc1261-isp.md),
  [mystic-light-rid72.md](../protocols/mystic-light-rid72.md)
- **Test vectors:** `docs/mpg322urx/test-vectors.json`

## 1. Identity (CONFIRMED FROM PUBLIC FIRMWARE IMAGES)

| Field | Value | Source |
|---|---|---|
| Retail model | MSI MPG 322URX QD-OLED | Public firmware packages |
| EDID manufacturer / product | `0x6936` (`MSI`) / `0x4DD2` (`MPG322UX OLED`) | Bank 55 (`+0x370000`) of both `V011` and `V024` (0 diffs) |
| `+0x00F800` model / panel / tag | `"MPG322UX OLED"` / `"SDC QMC315AA01-D01"` / `0x02` | `+0x00F800` of both `V011` and `V024` |
| Model index (`+0xF827`, MCU `'Inde'+4`) | `0xAE` (optional / `0xFF` in `V011` `+0xF827`) | `V024` `+0xF827` and MCU `V6.0` `+0x00C4` |
| Expected live `5800140` / `58001?0` | `0xAE` / `"SDC QMC315AA01-D01"` | **PENDING LIVE PROBE** |

## 2. RTD2739 Scaler (STATICALLY VALIDATED — LIVE GEOMETRY PENDING)

| Parameter | Value | Status |
|---|---|---|
| Silicon | `RTD2739-YUF-CG` | Confirmed in `V011` and `V024` |
| Payload size | `0x380000` (3,670,016 B = 56 banks) | Confirmed in both `V011` and `V024` |
| Non-`0xFF` bank layout | `0..29, 55` (`V011`, 31 banks); `0..30, 55` (`V024`, 32 banks) | Confirmed offline |
| Verified package checksums (`sum16`) | `V011 = 0x8803` (`20250205`), `V024 = 0x1FDE` (`20250919`) | Confirmed offline |
| SPI flash JEDEC & total size | Candidate: `GD25Q64C` (`C8 40 17`), 8 MiB | **PENDING LIVE PROBE** |
| Bank-0 A/B table offset & slot banks | Candidate: `0x00A62C`/`0x00A640`, slots `2..57`/`58..113` | **PENDING LIVE PROBE** |
| Out-of-slot preserved banks | Candidate: `0`, `1`, `123`, `125`, `127` | **PENDING LIVE PROBE** |
| Hardware `#WP` registers & factory SRs | Candidate: `0x109B`/`0x223B`, `SR1=0xFC/SR2=0x00/SR3=0x20` | **PENDING LIVE PROBE + STAGE-A** |

## 3. VL817 + VL103R USB-C Hub / PD (IDENTICAL PACKAGE — LIVE TOPOLOGY PENDING)

MSI distributes the **exact same bit-for-bit 256 KiB Share-SPI update binary**
(`SHA-256 d3b4276d3151081028311a38f225e58f2872c70767738eed7c57efbbb6ca119`) for
both `MPG 322URX` and `MPG 272URX`:

| Parameter | Value | Status |
|---|---|---|
| Hub tag (`0x00000–0x1FFFF`, HARD-BLOCKED) | `idh3538_C0______idc0097_ids1003_` | Confirmed from shared 256 KiB image |
| VL103R PD board tag (`0x20000` / `0x28000`) | `idh3552_A0______idc0097_ids0021_` | Confirmed from shared 256 KiB image |
| Package PD version / CRC-16/USB | `0x0A970721` (`10.151.7.33`) / `0x3211` | Confirmed from shared 256 KiB image |
| Live USB topology (`2109:0817`/`2817` + `1462:3FA4`) & `GD25Q20C` | Must match live `hub info` before enabling writes | **PENDING LIVE PROBE** |

## 4. NUC1261SE4AE Control / ALED / UART MCU (STATICALLY VALIDATED — LIVE LDROM PENDING)

`MPG322URX_UART_ALED_M22_V6_0.bin` is **63,928 bytes** and matches the
`mpg272urx` `V6.1` APROM across 99.90% of its bytes (identical ARM Cortex-M0
vectors `SP = 0x20001D80` / `Reset = 0x000000E1`, identical `'Inde'` header
offset `0x00C0`, identical `1462:3FA4` USB descriptor, identical **150-byte HID
report descriptor**, identical `0xB0` layout byte `0x22` = 34, and identical
`5800140` bridge handler; only 64 bytes differ: `model_index = 0xAE`, version
`0x60`, `"322"` USB string, and 59 bytes of LED timing constants):

| Parameter | Value | Status |
|---|---|---|
| Verified APROM package (`V6.0`) | 63,928 B (`0xF9B8`), `sum16 = 0x4B08`, `model_index = 0xAE`, version `0x60`, serial `A02025091502` | Confirmed offline |
| Live `0xB0`/`0xB2` PDID & `0416:3F00` `CONFIG0`/`CONFIG1` | Candidate: `PDID = 0x01205206`, `CONFIG0 = 0xFFFFFB7E`, `CONFIG1 = 0x0001F800` | **PENDING LIVE PROBE** |

## 5. Required live verification checklist before promoting to write-enabled

1. **Read-only probe (`msiflash probe` — zero flash writes):**
   - Confirm USB topology (`2109:0817`/`2817`/`8817` + `1462:3FA4` IF0), DRM
     EDID `0x6936`/`0x4DD2`, and Report ID `0x01` `58001<0`, `5800140 == 0xAE`,
     `5800150`, `58001?0 == "SDC QMC315AA01-D01"`.
   - Confirm live `CA 01`/`CA 02`/`CA 04`, scaler ID (`D4/12`), SPI JEDEC ID,
     8 MiB size (no 4 MiB wrap), live `SR1/SR2/SR3`, live `0x109B`/`0x223B`,
     exact Bank-0 A/B table offset and slot records, both `+0x00F800` headers,
     and non-`0xFF` out-of-slot bank map (via 128-bank hardware CRC).
   - Confirm `hub info` (`0xF88E/0xF88F == 0x38/0x35`, `GD25Q20C`, live PD board
     tag `idh3552_A0______idc0097_ids0021_`, valid Copy B fallback).
   - Confirm `mcu info` + read-only `mcu ldrom-info` (`PDID == 0x01205206`,
     `CONFIG0 == 0xFFFFFB7E`, `CONFIG1 == 0x0001F800`, clean `0xAB` return).
2. **Gated Stage-A scaler write test (required before enabling `scaler flash`):**
   - After a verified full 8 MiB backup, execute a single-bank write + read-back
     verify + 64 KiB `0xD8` erase + SR/`#WP` restore + non-resetting `0x6F` exit
     on one blank inactive-slot bank to confirm `#WP` release (`0x109B`/`0x223B`)
     and WRSR on live `mpg322urx` silicon.
