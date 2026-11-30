# Plan: NTFS, FAT32 and FAT16 support

Status (2026-11-30): planned, not started. exFAT grow (stages 1–5) is done and verified on real VHDs,
including the GUI. Order: **NTFS → FAT32 → FAT16**.

## Reused as is
- `exfat-win`: volume lock/dismount, drive layout IOCTLs, partition extend, elevation.
- `exfat-core`: `BlockDevice`, `journal` (undo journal + recover), `grow::tx` (Prepare/Commit
  transaction, fault-injection hook).
- `exfat-app`: `TargetSpec`, `Opened`, events/progress, journal location check.
- GUI: disk map, preview, confirm, progress, recover panel. CLI commands stay the same.
- `scripts/e2e-vhd.ps1`: add scenarios per file system.

## Step 0: make the workflow file-system generic
- Detect the FS from the first sector (`exfat_app::disks::fs_name` already does this).
- In `exfat-app/ops.rs`, dispatch `preview` / `prepare_extend` / `run` / `recover` on the FS kind
  instead of calling `Volume::open` (exFAT) directly. Probably a small enum `FsKind { ExFat, Fat, Ntfs }`
  and per-FS plan types inside `PreviewKind` (keep exFAT's `GrowPlan` untouched).
- `PartEntry::growable()` should accept the new file systems.
- Consider renaming crates later (`exfat-*` → generic); not required.

## Step 1: NTFS (small)
- Windows grows NTFS natively: extend the partition (existing code), then call
  `FSCTL_EXTEND_VOLUME` on the **mounted** volume handle with the new sector count. No lock,
  no dismount, no journal.
- Preview: current/new size only (`PreviewKind::PartitionOnly`-like).
- Refuse: BitLocker-locked volumes; anything after the partition that is not free space
  (existing free_after check already covers this).
- E2E: `Format-Volume -FileSystem NTFS` scenario, check with `chkdsk` + hash compare.

## Step 2: FAT32 (medium — similar size to exFAT stages 2–3)
Detailed research and design (spec, fastfat behaviour, GNU parted's method): see
[fat32-grow-research.md](fat32-grow-research.md). Chosen in-progress marker: non-zero `BPB_FSVer`
(to be confirmed on a real VHD first).

New module `core/src/fat/` (boot/BPB, FAT, dir walk, check, mkfs for tests, grow plan/exec).

Differences from exFAT:
- No allocation bitmap: free = FAT entry 0. No set checksums, no up-case table, no NoFatChain.
- Usually **2 FAT copies** (`BPB_NumFATs`): both grow, so relocation is needed sooner.
  Plan: `needFat = ceil((newCC + 2) * 4 / BPS)`; simple path if `NumFATs * needFat` fits before
  the data region, else shift the data region by k clusters (iterate like exFAT, keep alignment).
- Cluster renumbering must fix: 8.3 entries' `FstClusHI/LO` (split 16/16), every directory's
  `.` and `..` entries (`..` = 0 when parent is root), `BPB_RootClus`.
- Update: `BPB_TotSec32`, `BPB_FATSz32`, FSInfo (`FSI_Free_Count` → recompute or 0xFFFFFFFF,
  `FSI_Nxt_Free`), backup boot sector (`BPB_BkBootSec`, usually 6) and its FSInfo copy.
- Cluster count must stay in FAT32 range (≥ 65525, < 0x0FFFFFF5); FAT entries are 28-bit
  (keep the top 4 bits when rewriting).
- Bad clusters 0x0FFFFFF7 must be kept (same as exFAT).
- **Open question:** how to hide an interrupted volume from Windows (exFAT used the
  `EXFATGRW` FileSystemName). FAT is recognised from the BPB, not `BS_FilSysType`.
  Candidates: zero the 0x55AA signature or the jump byte during commit, restore at the end.
  Must be verified on a real VHD (does Windows show RAW? does recover restore it?).
- Write order like exFAT: backup boot first, main boot sector last.
- Tests: FAT32 mkfs in core + image tests incl. crash matrix; E2E with
  `Format-Volume -FileSystem FAT32` (Windows formats ≤ 32 GB, enough for tests).

## Step 3: FAT16 (small after FAT32)
- FAT type is defined by cluster count: FAT16 must stay ≤ 65524 clusters. Max grow target is
  65524 × cluster size (2 GB at 32 KB clusters, 4 GB at 64 KB). Clamp `--size max` to that
  and say so in the preview. Converting to FAT32 is out of scope.
- Fixed root directory region (`BPB_RootEntCnt`) sits between the FATs and the data region:
  growing the FAT moves the root directory region too (relocation path).
- `BPB_TotSec16` vs `BPB_TotSec32`, no FSInfo, no backup boot sector.
- FAT12: not planned.

## Verification per step
- `cargo test`, clippy clean.
- User runs `scripts/e2e-vhd.ps1` elevated (Claude's shell is not elevated), then a GUI run on a VHD.
