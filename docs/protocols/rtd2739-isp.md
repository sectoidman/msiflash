# MSI MPG 272UX — clean-room firmware protocol guide

**Audience:** an implementation team working only from this protocol guide,
public manufacturer packages, and measurements from its own monitor.
**Purpose:** describe the externally visible USB/I²C protocol well enough to
implement a native loader without referring to any vendor implementation.
**Status:** read/dump path and full dual-slot A/B update path (`FW.010` Slot A
-> `FW.021` Slot B) both live-validated end-to-end on the target; writes must
remain gated behind explicit user confirmation and backup verification.

> **Clean-room distribution rule**
>
> This document is self-contained and limited to protocol behavior, hardware
> identifiers, file formats, validation results, and safety requirements.
> Descriptive operation names below are local labels, not names of vendor
> routines. Keep the guide self-contained: do not supplement it with details or
> references tied to proprietary implementations.

## 1. Evidence and safety boundaries

### 1.1 Evidence labels

| Label | Meaning |
|---|---|
| CONFIRMED | Observed on the target, or computed directly from the target dump and public V021 package. |
| PROVISIONAL | Interoperability behavior documented for research but not sufficiently validated on the target. |
| INFERENCE | A conclusion supported by evidence but not directly demonstrated. |
| OPEN | Missing information. An implementation must refuse rather than guess. |

### 1.2 Non-negotiable rules

1. Read-only by default. Every write-shaped tunnel record requires an explicit
   phase, operation class, slave, and positive whitelist.
2. Distinguish control, MCU-register, scaler-F4/F5, and raw-SPI operations. The
   same byte has different meanings in those classes.
3. Never issue write-enable, erase, program, reset, user-flag, or auto-switch
   operations during backup or protocol validation.
4. Use bounded retries and stop on NACK, timeout, malformed response, or
   unexpected content. Do not override a safety refusal mid-run.
5. Never overwrite an existing dump. Preserve raw logs, hashes, and validation
   metadata.
6. Runtime ISP state survives closing and reopening the HID device. After a
   failed setup attempt, use a clean power cycle before starting another setup
   session. Do not repeatedly replay setup against shifted responses.
7. Although the A/B update sequence in §11 has been live-validated end-to-end,
   every implementation must keep write operations gated behind explicit user
   confirmation, a verified 8 MiB backup, and strict inactive-slot boundary
   checks.

## 2. Target, firmware geometry, and identity

### 2.1 Hardware identity

- Monitor: MSI MPG 272UX OLED; EDID product code `0x4CD7`.
- Scaler: RTD2739 family, runtime scaler-type value `0x47`.
- USB VID:PID: `1462:3FA4`, USB Interface 0 (`bInterfaceNumber == 00`).
  On live hardware, Interface 0's HID report descriptor begins
  `05 01 09 00 A1 01 85 01 ...` and declares Report IDs `0x01`, `0x02`, `0x04`,
  `0x05`, `0x11`, `0x72`, and `0x30` (do **not** filter for `06 E0 FF`; select
  by `bInterfaceNumber == 0` and optionally verify Report IDs `0x01` and `0x05`
  are declared).
- ISP tunnel: write slave `0x94`, read slave `0x95`.
- Control port B: write slave `0x6E`, read slave `0x6F` (always responds in normal mode; used to wake control port A).
- Control port A: write slave `0x6A`, read slave `0x6B` (dormant until awakened by `0x6E` `[71 81 AA 34]`; carries the `CA` dual-slot queries and switches back with `[71 01]`, see §4.1).
- Flash: GD25Q64C, JEDEC manufacturer/device bytes `C8 40 17`, 64 Mbit / 8 MiB.

Resolve the HID node after every enumeration. Do not reuse a cached
`/dev/hidrawN` assignment across disconnects. Coordinate concurrent host access
with an advisory process lock (e.g. `flock`) so only one session drives the
tunnel at a time.

### 2.2 Flash and package sizes are different

| Object | Size | 64 KiB banks |
|---|---:|---:|
| Physical GD25Q64C / complete backup | `0x800000` = 8 MiB | 128 |
| Public V021 update payload | `0x380000` = 3,670,016 bytes | 56 |
| Additional physical area in the complete backup | `0x480000` = 4.5 MiB | 72 |

The physical flash uses a dual-slot A/B layout with an immutable bank-0
bootloader and bank-1 slot flags:

| Region | Physical address | 64 KiB banks | Role |
|---|---|---:|---|
| Bootloader | `0x000000–0x00FFFF` | `0` (1) | Immutable dual-slot boot code (contains A/B slot table at `0x00A62C`) |
| Slot flags | `0x010000–0x01FFFF` | `1` (1) | Slot A flag at `0x01E304` (sector 14); Slot B flag at `0x01F304` (sector 15) |
| Slot A | `0x020000–0x39FFFF` | `2–57` (56) | Active `FW.010` image (`source bank N -> physical bank N + 2`; bank 57 = EDID) |
| Slot B | `0x3A0000–0x71FFFF` | `58–113` (56) | Inactive update slot (currently all `0xFF`; `source bank N -> physical bank N + 58`) |
| Unused | `0x720000–0x7AFFFF` | `114–122` (9) | Blank `0xFF`, outside both A/B slots |
| Persistent NVRAM / config | `0x7B0000`, `0x7D0000`, `0x7F0000` | `123, 125, 127` | Non-application persistent regions (outside both A/B slots; always preserve) |

The roles of banks `123`, `125`, and `127` remain OPEN, and they lie outside
both 56-bank update slots. Their presence does not authorize reading or writing
other firmware domains, and V021 must not be padded to 8 MiB for comparison or
rollback.

Bank 0 stores the two-slot partition table as two consecutive 20-byte records
of ten little-endian `uint16` fields at offsets `0x00A62C` (Slot A) and
`0x00A640` (Slot B):

| Field (`u16le` index) | Slot A (`0x00A62C`) | Slot B (`0x00A640`) | Meaning |
|---|---:|---:|---|
| `0` | `0x0001` | `0x0001` | Flag bank (`1`) |
| `1` | `0xE304` | `0xF304` | Flag offset within bank (`0x01E304` / `0x01F304`) |
| `2` | `0x0005` | `0x0005` | Flag length in bytes (`5`) |
| `3` | `0x0002` | `0x003A` | First physical bank (`2` / `58`) |
| `4` | `0x0039` | `0x0071` | Last physical bank inclusive (`57` / `113`) |
| `5` | `0x000E` | `0x000F` | Flag 4 KiB sector index (`14` / `15`) |
| `6` | `0x000E` | `0x000F` | Last flag 4 KiB sector inclusive (`14` / `15`) |
| `7` | `0xE000` | `0xF000` | Flag 4 KiB sector base offset in bank 1 |
| `8` | `0xE309` | `0xF309` | End of flag (`flag_offset + flag_len`) |
| `9` | `0xFFFF` | `0xFFFF` | Record terminator |

A writer should parse both records from a verified backup and require the live
`CA 02` / `CA 04` query (§4.1) to agree with the inactive slot entry before
allowing any erase or write.

### 2.3 Fixed per-slot identity header at `+0x00F800` (CONFIRMED LIVE)

Every 56-bank scaler slot stores a fixed-offset, `0xFF`-delimited identity
record at **slot-relative offset `+0x00F800`** inside bank 0 of the slot:

- Physical flash address for a slot starting at `start_bank`:
  `((start_bank as u32) << 16) + 0xF800` (Slot A: `0x02F800`; Slot B:
  `0x3AF800`).
- Offline 56-bank update image offset: `0x00F800`.

Reading 48 bytes at `(start_bank << 16) + 0xF800` identifies both active and
inactive slots (and offline `.bin` payloads) without scanning the full 3.5 MiB
slot. Splitting the record on `0xFF` yields:

| Field index | Content | Slot A (`FW.010` at `0x02F800`) | Slot B (`FW.021` at `0x3AF800`) |
|---:|---|---|---|
| `0` | 3-byte ASCII firmware version digits (`+0x00..+0x02`) | `"010"` (`FW.010`) | `"021"` (`FW.021`) |
| `1` | 1-byte format/series tag (`+0x04`) | `0x02` | `0x02` |
| `2` | ASCII model name | `"MPG272UX OLED"` | `"MPG272UX OLED"` |
| `3` | ASCII panel name | `"SDC QMC265AA01-D01"` | `"SDC QMC265AA01-D01"` |
| `4` | Optional 1-byte model index (present in newer builds) | empty (`0xFF`) | `0xAF` |

By contrast, the full OSD menu banner strings (`"FW.010 20250103"` at slot-rel
`0x11E844` / physical `0x13E844`, `"FW.021 20250919"` at slot-rel `0x126454`)
move between builds as code size changes; always use `+0x00F800` for fixed
per-slot version parsing and pre-flash image model validation. If a slot is
blank (`0xFF`), all 48 bytes read back `0xFF`.

## 3. HID transport

### 3.1 Record format

All normal tunnel traffic uses 64-byte hidraw records with report ID `0x05`.
The ID is already byte zero of the tunnel header; do not prepend it again.

For a logical write payload `P` to an even slave `S`:

```text
05 01 00 S count_lo count_hi 00 00 P... zero-padding to 64 bytes
```

The eight-byte header leaves at most 56 payload bytes in a record. Preserve
the report ID when reading responses.

A normal response echoes the header shape:

- byte 6 is operation status: `1` = ACK, `0` = NACK;
- read data starts at byte 8;
- a response with an unexpected size, report ID, slave/header shape, or status
  is an abort condition, not usable data.

### 3.2 Read requests and multi-record framing

Issue a single write-shaped request to read slave `S|1`, with `01 00` in header
bytes 1 and 2 and the requested length in the 16-bit little-endian count field
(bytes 4 and 5). For a multi-record read, the device responds with
`ceil(length / 56)` packets carrying packet count in byte 1 and zero-based
packet index in byte 2, with up to 56 data bytes per response:

- packet 0 echoes slave, 16-bit length, and status `ucResult` in bytes 3–6
  (for a 256-byte read: `05 05 00 95 00 01 01 00`);
- continuation packets (index `>= 1`) zero bytes 3–7
  (`05 05 <idx> 00 00 00 00 00`); check `ucResult` only on packet 0.

Concatenate data from bytes 8+ of each packet and truncate to the requested
length.

Use a five-second timeout for an individual HID request. Engine-idle waits are
limited to 20,000 polls with a two-millisecond delay between unsuccessful
polls, and channel entry is limited to the two attempts specified in §5.1.
Do not add automatic retries to erase or program operations.

Both 56-byte single-record reads and 256-byte five-record reads are
live-validated on this target (4 KiB streaming: 5.89 KiB/s with 56-byte reads,
7.78 KiB/s with 256-byte reads; byte-identical to the completed 8 MiB backup).

### 3.3 Three operation classes

Do not mistake write-shaped records for flash mutations.

**MCU-register access**

```text
write_mcu(reg, value): write payload [reg, value] to 0x94
read_mcu(reg, N):      write payload [reg] to 0x94, then read N bytes from 0x95
```

**Scaler F4/F5 access**

For a paged register `0xPPRR`, select page `PP` when necessary:

```text
[F4 9F] [F5 PP]
```

Then:

```text
read:  [F4 RR] [F5], followed by one-byte read from 0x95
write: [F4 RR] [F5 value]
```

Page `0xFF` bypasses page selection. Cache pages only until a NACK, error, or
reopen; any of those invalidates the cache and pending write authorization.

**Raw SPI**

Raw-SPI packets are a separate operation class and are not needed for the
validated backup procedure. Do not enable them without deriving and reviewing
a GD25Q64C-specific policy.

### 3.4 Read-modify-write

Unless otherwise stated, a read-modify-write is:

```text
new = (old & mask) | value
```

A policy must authorize the register, mask, requested value, and possible
result. Every RMW register must also be readable.

## 4. Control-channel setup

### 4.1 Dual-slot control wake-up and slot query (CONFIRMED live on hardware)

Slave `0x6A`/`0x6B` does not ACK until awakened by a four-byte DDC/CI command
on `0x6E` (`[0x71, 0x81, 0xAA, 0x34]`, where `0x34 = 0x6E ^ 0x71 ^ 0x81 ^ 0xAA`).
All `CA` control queries then go to **`0x6A`/`0x6B`**, not `0x6E`/`0x6F`, with a
200 ms delay between each write and its read:

| Step | Slave (w/r) | Write | Read length | Validation / Decoding |
|---|---|---|---:|---|
| Wake debug slave | `0x6E` | `71 81 AA 34` | — | Sleep 200 ms |
| Probe debug slave | `0x6A`/`0x6B` | `23` | 1 | Require ACK on `0x6A`/`0x6B` (observed `00`) |
| Enable ISP channel | `0x6A`/`0x6B` | `CA 01` then `CA` | 2 | Require `[CA, 00]` (observed `CA 00`) |
| Query start bank | `0x6A`/`0x6B` | `CA 02` then `CA` | 5 | Require `r[0]==CA`; `start_bank=(r[2]<<8)\|r[1]`, `fw_code_size=r[3]` (observed `CA 3A 00 38 00` -> bank `58`, size `56`) |
| Query user flag addr | `0x6A`/`0x6B` | `CA 04` then `CA` | 5 | Require `r[0]==CA`; `user_flag_addr=BE32(r[1..4])` (observed `CA 00 01 F3 04` -> `0x0001F304`) |
| Switch debug port back | `0x6A` then `0x6E`/`0x6F` | `71 01` on `0x6A`, sleep 200 ms, `23` on `0x6E` | 1 | Require ACK on `0x6E`/`0x6F` (observed `01`) |

Earlier target probes sent `CA` queries to `0x6E`/`0x6F` instead of waking
`0x6A`/`0x6B` first, producing shifted non-`CA` responses that must never be
used for update mapping. Live execution on the installed Slot-A target
confirmed inactive Slot B (`start_bank=58`, `fw_code_size=56`,
`user_flag_addr=0x01F304`), matching bank 0's partition table exactly, while
leaving the display in normal mode with unchanged EDID.

### 4.2 Zero-ISP running version queries (`1462:3FA4`, Report ID `0x01`, CONFIRMED LIVE)

To read the currently running scaler firmware version **without** entering ISP
mode (zero MCU halt, zero `0x6E`/`0x6A` wake, zero display blanking), send a
64-byte HID output report on `1462:3FA4` Interface 0 using **Report ID `0x01`**
(ASCII GET command terminated by `0x0D`, zero-padded to 64 bytes):

```text
OUT: [0x01] [ASCII command] [0x0D] [0x00 ...]  (64 bytes)
IN:  [0x01] [ASCII reply]   [0x0D or 0x00 ...] (64 bytes)
```

Live-confirmed read-only queries on `FW.021` (EDID unchanged, zero blanking):

| OUT command (`+ 0x0D`) | Live IN reply prefix | Meaning |
|---|---|---|
| `58001<0` | `5b001<0021\r` | Running scaler FW version (`"021"` -> `FW.021`), CR-terminated |
| `5800130` | `5b00130<ASCII>\r` | Per-unit monitor serial number (variable-length printable ASCII up to `0x0D`; **no** length prefix, CR `0x0D`-terminated, zero-padded to 64 B; may be blank/default on RMA boards) |
| `5800140` | `5b0014000\xaf\r` | Monitor model index byte (`0xAF` = MPG 272UX / 272URX OLED), CR-terminated |
| `5800150` | `5b00150V21\r` | Controller / board revision string (`"V21"`), CR-terminated |
| `58001?0` | `5b001?0\x12SDC QMC265AA01-D01` | 1-byte length prefix (`0x12` = 18) + panel model string (zero-padded, **no** `\r`) |

Notes on `0x6A`/`0x6B` debug-mode alternatives:
- `CA 09` (read 11 bytes on `0x6B`) returns only internal boot-table metadata
  (`CA 09 01 01 02 FF FF FF FF 00 FF`), **not** MSI's firmware version string.
- `C9 02` is not implemented on this firmware.
- Use Report ID `0x01` `58001<0\r` for zero-ISP running version readout, and
  combine it with §4.1 (`CA 02`/`CA 04`) when a non-ISP status summary is
  desired.

### 4.3 Legacy backup-mode control setup (CONFIRMED for read-only backup)

The completed 8 MiB read-only backup used `0x6E`/`0x6F` directly with
`[05 00]`, `[CA 00]`, `[CA 1E 00]`, `[CA]`, followed by `[CA 02]`/`[CA]` (5-byte
read) and `[CA 04]`/`[CA]` (5-byte read), accepting a leading `00` or `CA` and
preserving the raw responses without decoding slot fields. Do not decode
start-bank or user-flag fields from non-`CA` responses.

## 5. ISP entry and target identification

Perform these operations in order.

### 5.1 Enable and verify the MCU ISP channel

```text
write_mcu(0x6F, 0x81)
status = read_mcu(0x6F, 1)
```

Accept only when `status & 0x80` is set. At most two attempts are permitted;
otherwise abort.

### 5.2 Identify the scaler through F4/F5 registers

Read registers `0x0000` and `0x000F`. The target returned `D4/12`.

For the RTD2739-compatible class used here, accept only:

```text
(id0 == 0x14 OR ((id0 & 0xC0) == 0xC0 AND (id0 & 0x3F) == 0x14))
AND (idf & 0xF0) == 0x10
```

This maps to scaler type `0x47`. An exact `id0=0x14` comparison would
incorrectly reject the target. Other models or mappings are out of scope.

### 5.3 Conditional scaler-register branches

Read `R = read_scaler(0x6666)` and `R2 = read_scaler(0x6C66)` in their
respective branches. These are runtime values; do not substitute values from a
previous session.

```text
R = read_scaler(0x6666)
if R & 0x08:
    if R & 0x04:
        rmw_scaler(0x7F50, 0xBE, 0x40)
    else:
        write_scaler(0x1024, 0x03 if R & 0x01 else 0x04)
        rmw_scaler(0x7F53, 0xFC, 0x01 if R & 0x02 else 0x02)
        rmw_scaler(0x7F50, 0x7A, 0x84)
    rmw_scaler(0x6668, 0xFE, 0x01)

R2 = read_scaler(0x6C66)
if R2 & 0x08:
    if R2 & 0x04:
        rmw_scaler(0x7F90, 0xBF, 0x40)
    else:
        write_scaler(0x109D, 0x03 if R2 & 0x01 else 0x04)
        rmw_scaler(0x7F94, 0xFC, 0x01 if R2 & 0x02 else 0x02)
        rmw_scaler(0x7F90, 0x7A, 0x84)
    rmw_scaler(0x6C68, 0xFE, 0x01)
```

In the completed target session both source registers were zero, so no
conditional write group ran. That is a session observation, not a universal
default.

## 6. Flash identification

Run both identification sequences after ISP entry. Every wait is bounded and
requires `(read_mcu(0x60, 1) & 0x01) == 0`; this is the idle state, not `1`.

### 6.1 JEDEC identification and release from power-down

```text
write_mcu(0x60, 0x60)
write_mcu(0x61, 0x9F)
write_mcu(0x60, 0x47)
wait_idle_60()

id[0] = read_mcu(0x67, 1)
id[1] = read_mcu(0x68, 1)
id[2] = read_mcu(0x69, 1)

write_mcu(0x60, 0x5A)
write_mcu(0x61, 0xAB)
write_mcu(0x64, 0)
write_mcu(0x65, 0)
write_mcu(0x66, 0)
write_mcu(0x60, 0x5B)
wait_idle_60()
id[3] = read_mcu(0x67, 1)
```

### 6.2 Legacy identification

Repeat the initial JEDEC command and three-byte ID read, but not the
release-from-power-down sequence:

```text
write_mcu(0x60, 0x60)
write_mcu(0x61, 0x9F)
write_mcu(0x60, 0x47)
wait_idle_60()
read_mcu(0x67, 1)
read_mcu(0x68, 1)
read_mcu(0x69, 1)
```

Then perform the legacy identification:

```text
write_mcu(0x60, 0x5C)
write_mcu(0x61, 0x90)
write_mcu(0x64, 0)
write_mcu(0x65, 0)
write_mcu(0x66, 0)
write_mcu(0x60, 0x5D)
wait_idle_60()
read_mcu(0x67, 1)             # discard
legacy_last = read_mcu(0x68, 1)
```

The validated target returned the eight-byte sequence:

```text
C8 40 17 16 C8 40 17 16
```

These are two four-byte groups in operation order. Each starts with the three
JEDEC bytes and ends with the value returned by the query that follows it;
the second group's final byte comes from the legacy `0x90` query.

Require `C8 40 17` before reading firmware. If identification differs, stop;
do not reuse the geometry or opcode policy for another part.

## 7. Sequential flash-read protocol

### 7.1 Address setup and priming

For linear address `A`, compute the predecessor because the read engine
pre-increments:

```text
P      = (A - 1) & 0xFFFFFFFF
bank   = (P >> 16) & 0xFF
offset = P & 0xFFFF
```

For `A=0`, this deliberately produces bank `0xFF`, offset `0xFFFF`, or linear
predecessor `0xFFFFFF`. Validate its wrap to zero with an overlapping read;
do not silently discard byte zero.

Then perform:

```text
write_mcu(0x64, bank)
write_mcu(0x65, offset >> 8)
write_mcu(0x66, offset & 0xFF)
write_mcu(0x6A, 0x03)
new_6C = read_mcu(0x6C, 1) & 0x3F
write_mcu(0x6C, new_6C)
read_mcu(0x70, 1)             # prime and discard
```

### 7.2 Sequential data reads

After one setup and prime, issue consecutive `read_mcu(0x70, N)` requests with
`1 <= N <= 256` (56-byte single-record or 256-byte five-record reads),
concatenating the returned bytes.

A 4 KiB setup block using this method matched conservative per-56-byte setup
and read operations byte-for-byte. Restrict each setup block to 4 KiB unless a
larger block is separately validated. Enforce:

```text
0 <= A < 0x800000
1 <= total_length <= remaining_bytes_to_0x800000
```

Do not use extended addressing, inferred register meanings, or a raw-SPI read
shortcut for this GD25Q64C path.

### 7.3 Address-zero overlap

Before a zero-based dump:

```text
x = read_at(1, 1)
y = read_at(0, 2)
require x[0] == y[1]
```

Failure is a stop condition. A dump beginning at address one is not a complete
rollback artifact.

## 8. Backup validation and content oracles

A complete backup requires all of the following:

1. Full `0x000000–0x7FFFFF` coverage with no output overwrite.
2. SHA-256 and a machine-readable metadata sidecar.
3. Address-zero overlap.
4. Repeat 4 KiB at every 1 MiB boundary and the final 4 KiB, comparing every
   byte with the original dump.
5. Search the image for the live 384-byte EDID rather than assuming its
   location. Compare the external live EDID before and after the session.
6. Refuse to label the result a validated rollback image if any check fails.

Known EDID layouts:

| Content | V021 | Running FW.010 |
|---|---:|---:|
| Monitor EDID copy 1 | `0x370000` | `0x390000` |
| Monitor EDID copy 2 | `0x374000` | `0x394000` |
| Panel EDID | `0x118260` | `0x130718` |

The baseline monitor EDID occurs twice and matches byte-for-byte in both known
copies. Uniform `00` or `FF` output is not proof of a successful firmware read.

## 9. Completed target backup

The completed target backup artifact has these properties:

- Size: 8,388,608 bytes.
- SHA-256:
  `25b2ba3e3308edbed61ddd2b9a12856d9f723776493240ae11a39665cac80b57`.
- Address-zero overlap: passed.
- Every repeat-read window: passed.
- Baseline EDID at `0x390000` and `0x394000`: matched.
- Live EDID after dumping: unchanged.
- No write-enable, erase, program, reset, user-flag, or auto-switch operation
  was sent.

The full session log is preserved alongside the backup artifact.

## 10. Comparison with the public V021 payload

The comparison is a sanity check, not an independent proof of every byte.

- Same-offset equality in the manufacturer-sized window: **47.733%**.
- Identical `00`/`FF` padding accounts for **46.944 percentage points**, so the
  raw figure is mostly blank space and is not code similarity.
- There are 23 identical same-offset 64 KiB banks at `0x200000–0x36FFFF`; all
  are `FF` in both images.
- Two early code runs are exact: 6,816 bytes at `0x0005DC–0x00207B` and 265
  bytes at `0x00207D–0x002185`, totaling 7,081 bytes.
- Exactly 109 nonblank 256-byte pages match somewhere in the other image,
  generally at shifted offsets. No nonblank 4 KiB-aligned block matched exactly.
- Model, panel, and scaler identifiers agree:
  `MPG272UX OLED`, `SDC QMC265AA01-D01`, and `RTD2739-YUF-CG`.
- The monitor EDID shift is `+0x20000`; the panel EDID appears at another
  offset, demonstrating that fixed-offset comparison misses shared data.
- Official V011/V013/V018 packages repeat the same bank-55→57 relationship
  and `+0x20000` initial model-table shift, matching the bank-0 Slot A record
  (`start_bank = 2`, mapping source bank `N` to physical bank `N + 2`).
- Installed bank 1 contains only the two 5-byte A/B slot flags defined by the
  bank-0 table (`0x01E304`: `AA AA AA FF AA`, active Slot A; `0x01F304`:
  `FF FF FF 55 AA`, inactive Slot B). They are slot-selection flags updated by
  the flashing commit step and boot code, not source-image bytes to copy.
- Banks 123, 125, and 127 share no nonblank 256-byte page with V021. Bank 127
  contains legacy `Gigabyte M32U` EDID material and is not trial-write space.

The comparison evidence table accompanying the backup records the exact offsets
and hashes for each result in this section.

## 11. End-to-end A/B update procedure (CONFIRMED LIVE)

The full dual-slot A/B update flow below was live-validated end-to-end on the
target monitor (upgrading active Slot A `FW.010` to `FW.021` in Slot B banks
`58..113` in 694.6 s with full 64 KiB read-back verification per non-blank
bank, followed by automatic Bank-0 boot-slot switch confirmed by post-boot
`CA 02` -> `start_bank = 2` and `CA 04` -> `0x01E304`). Implementers must
still enforce explicit operator confirmation, backup verification, and strict
slot-boundary checks before permitting writes.

### 11.1 High-level A/B update order

1. Run §4.1 on a clean power-cycled target to obtain live `start_bank`,
   `fw_code_size`, and `user_flag_addr`, and confirm they match the inactive
   slot from bank 0's partition table (Slot B: `58`, `56`, `0x01F304` when Slot
   A is active). Map every source bank `N` (`0..55`) to `N + start_bank`.
2. Enter ISP mode (§5) and confirm scaler `0x47` and flash `GD25Q64C` (`C8 40 17`).
3. Verify 3-byte addressing: read MCU `0x77`, write `0x77 &= 0xDF`, and require
   `(0x77 & 0x08) == 0`. Read and save GD25Q64C status registers (`SR1`/`SR2`/
   `SR3` via `0x60=0x42`, `0x61=op`, `0x60=0x43`, poll `(0x60 & 0x01) == 0`,
   read `0x67` for opcodes `0x05, 0x35, 0x15` — live target reads `0xFC, 0x00,
   0x20`). Save and release the hardware `#WP` pin via
   `rmw_scaler(0x109B, 0xF0, 0x01)` and `rmw_scaler(0x223B, 0xFE, 0x01)`
   (**CONFIRMED LIVE**: `0x223B` defaults to `0x00` holding `#WP` LOW while
   `SR1` has `SRP0=1`; WRSR is silently ignored by the flash until `#WP` is
   driven HIGH).
4. Unprotect GD25Q64C status registers (`SR1=0x00, SR2=0x00`, preserving
   factory `SR3=0x20` drive-strength bits, via opcodes `0x01, 0x31, 0x11`:
   `write_mcu(0x60, 0x68)`, `write_mcu(0x61, op)`, `write_mcu(0x64, val)`,
   `write_mcu(0x60, 0x69)`, poll `(0x60 & 0x01) == 0`) and read back `SR1`/`SR2`
   requiring `0x00, 0x00` (**CONFIRMED LIVE**).
5. Clear the inactive slot's 5-byte flag at `user_flag_addr` before erasing any
   firmware bank (**CONFIRMED LIVE**): read 5 bytes; if not all `0xFF`, read
   the containing 4 KiB sector (`user_flag_addr & 0xFFFFF000`), verify no
   unrelated data needs preservation (or clear only the 5 flag bytes to `0xFF`),
   sector-erase that 4 KiB sector (`write_mcu(0x64, bank)`,
   `write_mcu(0x65, sector << 4)`, `write_mcu(0x66, 0)`, `write_mcu(0x60, 0xB8)`,
   `write_mcu(0x61, 0x20)`, `write_mcu(0x60, 0xB9)`, poll `(0x60 & 0x01) == 0`,
   verify range CRC `0x09`), and reprogram any preserved non-`FF` bytes if
   present.
6. Erase, program, and verify every mapped bank in descending bank order
   (`start_bank + 55` down to `start_bank`), including both hardware range CRC
   and full 64 KiB byte-for-byte read-back on every non-blank bank before
   continuing (**CONFIRMED LIVE**). Never touch bank 0, the active slot, or
   banks `123`, `125`, and `127`.
7. Commit the inactive slot by programming the 5-byte user flag
   `[0xAA, 0xFF, 0xAA, 0xFF, 0xFF]` (`page_length = 5`, `0x71 = 4`) at
   `user_flag_addr` and verifying both 5-byte read-back and range CRC (`0x14`)
   (**CONFIRMED LIVE**).
8. Re-protect GD25Q64C status registers (`SR1=0xFC, SR2=0x00`, restoring saved
   `SR3=0x20`, via the same `0x01, 0x31, 0x11` WRSR sequence; verify
   `(SR1 & 0xFC) == 0xFC` because `WEL`/`WIP` bits 1–0 are volatile), then
   restore saved `0x223B` and `0x109B` (`#WP` LOW) (**CONFIRMED LIVE**).
9. For non-resetting exit (e.g. single-bank testing without flag commit), clear
   ISP mode via `rmw_mcu(0x6F, 0x7F, 0x00)`, wait 200 ms, and verify `0x6E`
   ACK (**CONFIRMED LIVE**, resumes normal mode with zero display blanking).
   For a full slot-switch update, trigger MCU reset / auto-switch via
   `rmw_mcu(0xEE, 0xFD, 0x02)` (sets bit 1 of MCU `0xEE`; note the final HID
   write may return an immediate USB disconnect/I/O error as the monitor resets,
   **CONFIRMED LIVE**), wait at least 5–6 s for reboot, re-run §4.1 (`CA 02` /
   `CA 04` now point to the opposite slot), verify live EDID, and advise an OSD
   settings reset + AC power cycle per manufacturer update guidance.

Because bank 0 and the active slot remain untouched and the new slot's flag is
written only in step 7 after full read-back verification, a power loss during
steps 5–6 leaves the active slot bootable.

### 11.2 64 KiB bank-erase and range-CRC operations (CONFIRMED LIVE on blank Bank 58)

The following MCU operations were live-verified on inactive blank Bank 58
(`0x3A0000`, 0.124 s erase, range CRC `0xDE`, full `0xFF` read-back):

```text
write_mcu(0x64, bank)
write_mcu(0x65, 0)
write_mcu(0x66, 0)
write_mcu(0x60, 0xB8)
write_mcu(0x61, 0xD8)
write_mcu(0x60, 0xB9)
```

`0xB8/0xB9` are engine commands and `0xD8` is carried as engine data; do not
interpret the whole packet as a raw-SPI opcode sequence.

After triggering erase, poll `(read_mcu(0x60, 1) & 0x01) == 0` with a bounded
timeout (up to 20,000 polls at 2 ms, fatal on I/O error or timeout). Then read
the complete 64 KiB region and require every byte to be `0xFF`.

The range checksum operation programs 24-bit start registers `0x64` (bits 23–16),
`0x65` (bits 15–8), and `0x66` (bits 7–0) and inclusive 24-bit end registers
`0x72` (bits 23–16), `0x73` (bits 15–8), and `0x74` (bits 7–0), applies
`rmw_mcu(0x6F, 0xFF, 0x04)`, polls `(read_mcu(0x6F, 1) & 0x04) == 0`, reads
`0x75`, and compares the result with the CRC below.

The integrity algorithm is CRC-8 with polynomial `0x07`, initial value zero, no
reflection, and no final XOR:

```text
crc = 0
for byte in data:
    crc ^= byte
    repeat 8 times:
        crc = ((crc << 1) & 0xFF) XOR (0x07 if crc & 0x80 else 0)
```

Required self-test vectors:
- ASCII `123456789` -> `0xF4`
- 65,536 erased `0xFF` bytes (64 KiB bank erase check) -> `0xDE`
- 4,096 erased `0xFF` bytes (4 KiB flag sector erase check, opcode `0x20`) -> `0x09`

These are pure CRC-8 constants, not device status codes. Full byte comparison
remains required even when the CRC matches.

### 11.3 Page-program operations (CONFIRMED LIVE on blank Bank 58)

Initialization, once:

```text
write_mcu(0x6D, 0x02)
```

Process 256-byte-aligned pages, allowing a short first or final page. Skip a
page only when every byte is `0xFF`; otherwise program the whole page,
including trailing `0xFF` bytes.

For each page:

```text
wait until (read_mcu(0x6F, 1) & 0x10) == 0x10, bounded to 20,000 iterations
write_mcu(0x71, page_length - 1)
stream page_data through the 0x70 ISP data channel
wait until (read_mcu(0x6F, 1) & 0x20) == 0, bounded to 20,000 iterations
write_mcu(0x64, address >> 16)
write_mcu(0x65, address >> 8)
write_mcu(0x66, address & 0xFF)
rmw_mcu(0x6F, 0xFF, 0x20)
wait until (read_mcu(0x6F, 1) & 0x20) == 0, bounded to 20,000 iterations
read the page back and compare every byte
```

Preserve the data-before-address order. Bit 4 indicates write-buffer readiness;
bit 5 indicates a programming operation in progress and must be clear both
before programming the address/trigger and before verifying or reading back.

The current non-feature USB transport splits the logical write
`L = [0x70] + page_data` (total length `N = 1 + page_length`) into
`pkt_cnt = ceil(N / 56)` 64-byte HID output reports:

```text
report 0 (index 0):
  05 pkt_cnt 00 94 (N & 0xFF) ((N >> 8) & 0xFF) 00 00 L[0..55]
report i (1 <= i < pkt_cnt):
  05 pkt_cnt i  94 00         00                00 00 L[i*56 .. min((i+1)*56, N)-1]
  (zero-padded to 64 bytes)
```

Notes on wire framing:
- byte 3 keeps slave `0x94` on every report;
- bytes 4–5 carry 16-bit little-endian `N` on report 0 only and `00 00` on
  continuation reports (`i >= 1`);
- send all `pkt_cnt` output reports in index order, then read one final 64-byte
  input report and require `byte[6] == 1` (ACK).

For a complete 256-byte page (`N = 257 = 0x0101`), `pkt_cnt = 5` (report 0
header `05 05 00 94 01 01 00 00`, reports 1–4 headers `05 05 <1..4> 94 00 00 00 00`).
Full 56-bank live flashing (`FW.021`, 7,807 non-`FF` pages across banks
`113..58`) confirmed 100% hardware range CRC and byte-for-byte read-back match
at ~22.1 s per full 256-page bank (write + 64 KiB read-back). For the user-flag
commit (`[0xAA, 0xFF, 0xAA, 0xFF, 0xFF]` at `user_flag_addr`), use the same
page-program sequence with `page_length = 5` (`0x71 = 4`, `N = 6`, single
report; **CONFIRMED LIVE**, verified read-back `AA FF AA FF FF` and range CRC
`0x14`). Do not treat a multi-report page write as multiple page operations.

The checksum routine is applied to the first page and to the complete bank;
both can be computed using the CRC in §11.2. Every programmed page still
requires independent byte-for-byte read-back before any user-flag or
boot-selection change.

### 11.4 Mandatory write-safety gates

Keep write operations disabled by default. An implementation must refuse to
emit hardware `#WP` release, WRSR unprotect, sector/bank erase, page program,
user-flag commit, or `0xEE` reset unless all of the following hold:

- explicit operator write confirmation for the target image and slot;
- verified 8 MiB backup and baseline EDID already saved;
- live `CA 02` / `CA 04` query matches the inactive slot in Bank 0's table;
- hard address bounds block Bank 0, the active slot, and banks `123`/`125`/`127`;
- all 56 banks pass both hardware range CRC and full 64 KiB byte-for-byte
  read-back before committing `[0xAA, 0xFF, 0xAA, 0xFF, 0xFF]` at
  `user_flag_addr` or triggering `0xEE` bit 1.

## 12. Requirements for a future writer

A future update implementation needs all of these before authorization:

1. The verified 8 MiB rollback image plus independent live and panel EDID
   backups.
2. Image-specific bank mapping, including every erase, program, flag, and
   boot-selection mutation.
3. Model, panel, scaler, and flash identification checks before any write.
4. A separately reviewed write policy with exact operation classes, registers,
   values, address ranges, and GD25Q64C rules.
5. Independent page-by-page read-back verification in addition to the recovered
   CRC-8; a matching checksum alone is insufficient.
6. A recovery-capable writer and tested power-loss strategy; the backup tool is
   not itself a recovery flasher.
7. Final verification before user-flag or auto-switch operations, followed by
   post-reboot identity and EDID checks.
8. A separate explicit approval for the exact image and target unit.

## 13. Error handling

- On NACK, timeout, malformed response, or content mismatch: stop and preserve
  the partial log and artifact.
- Invalidate cached pages and queued write authorizations after errors.
- Never retry erase or program automatically.
- Resume a read only in the same identified ISP session, or restart setup from
  a clean power cycle.
- Do not continue guessed commands after a failed or unauthorized write.
- Power-cycle before normal use after an ISP session.

## 14. Minimum implementation tests

Offline tests must cover:

- HID record encoding, report ID, size, status, and header validation;
- 56-byte and 256-byte multi-record read handling, timeout, and NACK injection;
- page selection, cache invalidation, and exact F4/F5 authorization;
- separation of control, MCU-register, scaler, and raw-SPI classes;
- positive phase/slave/payload/register/value/RMW whitelists;
- predecessor address arithmetic and address-zero overlap;
- priming behavior and sequential 56-byte and 256-byte reads;
- full 8 MiB range checks and no output overwrite;
- repeat-read and EDID oracles;
- CRC-8 vectors, erased-bank `0xDE`, indexed long-write splitting and ACKs;
- explicit bounded completion polls (`0x60` bit 0, `0x6F` bits 2, 4, and 5);
- failure injection proving that no later operation is emitted after an error;
- proof that backup mode cannot emit write-enable, erase, program, reset,
  user-flag, or auto-switch operations.

Live tests require explicit confirmation even when their flash effect is
read-only, because setup changes runtime controller state.

## 15. Remaining open questions

1. Exact runtime roles of out-of-slot banks `123`, `125`, and `127` (always
   preserved by A/B updates).
2. EDID programming and all other update procedures outside the RTD2739 path.
3. GD25Q64C raw-SPI policy derivation if that separate class is ever needed.

An OPEN item is a stop condition, not an invitation to use a plausible value.

## 16. Public hardware references

- GigaDevice GD25Q64C product page:
  https://www.gigadevice.com/product/flash/spi-nor-flash/gd25q64c.html
- GD25Q64C datasheet:
  https://www.mouser.com/datasheet/2/870/gd25q64c_v3_2_20210513-1668107.pdf
- Public scaler update packages used for cross-version comparisons (`V011`,
  `V013`, `V018`, and `V021` / `FW.021 20250919`).
- ChromiumOS Realtek updater source (independent shared-register-family
  completion and full-read-back model):
  https://chromium.googlesource.com/chromiumos/third_party/fwupd/+/refs/heads/factory-brya-15231.B/plugins/realtek-mst/fu-realtek-mst-device.c
- Public RTD2660 programming source (older-family CRC and range-operation
  corroboration only):
  https://github.com/klirichek/RTD-2660-Programmer/blob/master/pyprog.py

These public references cover flash geometry and standard SPI-NOR behavior.
The two Realtek links are corroborating references for related controllers, not
proof of this target's exact update map or permission to write. The RTD2739
tunnel and ISP register protocol above is specified directly by its externally
visible operations; no other implementation artifact is needed.
