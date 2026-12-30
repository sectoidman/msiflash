# Model Profile — MSI MPG 322URX QD-OLED (`mpg322urx`)

**Status:** **READ-ONLY LIVE-CONFIRMED** across all three subsystems on a physical
MPG 322URX unit (running `FW.024` from Slot B, `FW.010` in Slot A). USB-C hub
hardware (`2109:2817` Port 4, VL817 `0x38`/`0x35`, `GD25Q20C`, `HD1`/`HD2`,
VL103R board tag) is identical to `mpg272urx`. Remaining unconfirmed items:
full 8 MiB out-of-slot banks, `0416:3F00` LDROM `CONFIG0`/`CONFIG1`, and live
scaler/MCU write paths (§5).

- **Chip protocols:** [rtd2739-isp.md](../protocols/rtd2739-isp.md),
  [vli-vl817-vl103r.md](../protocols/vli-vl817-vl103r.md),
  [nuc1261-isp.md](../protocols/nuc1261-isp.md),
  [mystic-light-rid72.md](../protocols/mystic-light-rid72.md)
- **Test vectors:** `docs/mpg322urx/test-vectors.json`

## 1. Identity (CONFIRMED LIVE)

| Field | Value | Source |
|---|---|---|
| Retail model | MSI MPG 322URX QD-OLED | Public firmware packages + live unit |
| EDID manufacturer / product | `0x6936` (`MSI`) / `0x4DD2` (`MPG322UX OLED`) | Bank 55 (`+0x370000`) of both `V011` and `V024` (0 diffs) |
| `+0x00F800` model / panel / tag | `"MPG322UX OLED"` / `"SDC QMC315AA01-D01"` / `0x02` | `+0x00F800` of `V011`/`V024` + live Slot A/B headers |
| Model index (`+0xF827`, MCU `'Inde'+4`) | `0xAE` (optional / `0xFF` in `V011` `+0xF827`) | `V024` `+0xF827`, MCU `V6.0` `+0x00C4`, live `5800140` |
| Live RID `0x01` replies (`58001<0`/`140`/`150`/`1?0`/`130`) | `FW.024` / `0xAE` / `V21` / `"SDC QMC315AA01-D01"` / per-unit serial | **CONFIRMED LIVE** |

## 2. RTD2739 Scaler (READ-ONLY GEOMETRY CONFIRMED LIVE — WRITES PENDING)

| Parameter | Value | Status |
|---|---|---|
| Silicon / ISP ID | `RTD2739-YUF-CG` · `0x0000=0xD4`, `0x000F=0x12` (type `0x47`) | **CONFIRMED LIVE** |
| Payload size | `0x380000` (3,670,016 B = 56 banks) | **CONFIRMED LIVE** (`CA 02`: `fw_code_size=56`) |
| Non-`0xFF` bank layout | `0..29, 55` (`V011`, 31 banks); `0..30, 55` (`V024`, 32 banks) | Confirmed offline |
| Verified package checksums (`sum16`) | `V011 = 0x8803` (`20250205`), `V024 = 0x1FDE` (`20250919`) | Confirmed offline |
| SPI flash JEDEC & total size | `GD25Q64C` (`c8401716c8401716`), 8 MiB | **CONFIRMED LIVE** |
| Bank-0 A/B table offset & slot banks | `0x00A62C`/`0x00A640`, Slot A `2..57` (`@0x01E304`), Slot B `58..113` (`@0x01F304`) | **CONFIRMED LIVE** |
| Live A/B flags & `CA` cross-check | Slot A (`FW.010`): `aa aa aa 55 aa` TARGET; Slot B (`FW.024`): `aa aa aa ff aa` ACTIVE; `CA` `(2, 56, 0x01E304)` | **CONFIRMED LIVE** (non-resetting ISP exit restored display cleanly) |
| Out-of-slot preserved banks | Candidate: `0`, `1`, `123`, `125`, `127` | Pending 8 MiB full dump |
| Hardware `#WP` registers & factory SRs | `SR1=0xFC`, `SR2=0x00`, `SR3=0x20`; `0x109B=0x01`, `0x223B=0x00` | Read-only **CONFIRMED LIVE**; live `#WP`/WRSR write test pending |

## 3. VL817 + VL103R USB-C Hub / PD (CONFIRMED LIVE — IDENTICAL TO `mpg272urx`)

MSI distributes the **exact same bit-for-bit 256 KiB Share-SPI update binary**
(`SHA-256 d3b4276d3151081028311a38f225e58f2872c70767738eed7c57efbbb6ca119`) for
both `MPG 322URX` and `MPG 272URX`, and live inspection confirmed identical
silicon, topology, headers, and board tags:

| Parameter | Value | Status |
|---|---|---|
| Live USB topology | `1462:3FA4` on `2109:2817` **Port 4**; VL817 `0xF88E=0x38`, `0xF88F=0x35` | **CONFIRMED LIVE** (tested over USB 2.0 `2109:2817` direct) |
| Share-SPI flash & hub headers | `GD25Q20C` (`c8 40 12 c8`, `RDSR=0x00`); `HD1 @0x00000` & `HD2 @0x01000` (`dev=0x0538`, `+0x78ec`, CRC OK) | **CONFIRMED LIVE** |
| Hub tag (`0x00000–0x1FFFF`, HARD-BLOCKED) | `idh3538_C0______idc0097_ids1003_` | Confirmed from shared 256 KiB image |
| VL103R PD board tag (`0x20000` / `0x28000`) | `idh3552_A0______idc0097_ids0021_` | **CONFIRMED LIVE** (both Primary & Fallback) |
| Live factory PD observed (`0x20000` & `0x28000`) | `10.151.4.33` (`0x0A970421`), `CRC-16/USB = 0xDC9F` | **CONFIRMED LIVE** |
| Package PD version / CRC-16/USB | `0x0A970721` (`10.151.7.33`) / `0x3211` | Confirmed from shared 256 KiB image |

## 4. NUC1261SE4AE Control / ALED / UART MCU (APROM LIVE-CONFIRMED — LDROM PENDING)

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
| Live `0xB0` / `0xB2` (APROM) | `APROM = V5.9 (0x59)`, `Board Tag = 0x22 (M22)`, `LDROM = 0x15`, `Sum16 = 0x000098D1`, `PDID = 0x01205206` | **CONFIRMED LIVE** |
| Live `0416:3F00` LDROM `CONFIG0`/`CONFIG1` | Candidate: `CONFIG0 = 0xFFFFFB7E`, `CONFIG1 = 0x0001F800` | **PENDING LIVE LDROM PROBE** |

## 5. Remaining unconfirmed live observations (`mpg322urx`)

1. **Read-only observations remaining:**
   - Live OS EDID (`0x6936`/`0x4DD2`) readback on Linux/macOS.
   - Out-of-slot non-`0xFF` banks (`0`, `1`, `123`, `125`, `127`) from a full 8 MiB scaler dump.
   - `0416:3F00` LDROM `CMD_READ_CONFIG` (`CONFIG0 == 0xFFFFFB7E`, `CONFIG1 == 0x0001F800`) with clean `CMD_RUN_APROM (0xAB)` return.
2. **Live write-path confirmation:**
   - Scaler live `#WP` release (`0x109B`/`0x223B`), WRSR unprotect/re-protect, and A/B slot switch on physical `mpg322urx` silicon.
   - MCU APROM update via `0416:3F00` LDROM (`V5.9 -> V6.0`).
