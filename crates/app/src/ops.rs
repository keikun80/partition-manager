//! Preview, extend and recover workflows.
//!
//! Extending is split in two so callers can confirm in between:
//! [`preview`] (read-only, no lock) shows what would happen; after the user
//! confirms, [`prepare_extend`] locks the volume and re-plans, and
//! [`PreparedExtend::run`] performs it.

use std::fmt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use exfat_core::device::BlockDevice;
use exfat_core::exfat::boot::{BootSector, IN_PROGRESS_NAME};
use exfat_core::exfat::{Volume, check};
use exfat_core::grow::{self, GrowPlan, Stage, Transaction, WriteData};
use exfat_core::journal::{Journal, JournalFile, JournalHeader};

use crate::format::human;
use crate::target::{self, Dev, OpenOptions, Opened, TargetSpec, Window, parent_dir};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SizeSpec {
    /// All free space after the partition (or to the end of the image).
    Max,
    Bytes(u64),
}

#[derive(Clone, Debug)]
pub enum Event {
    Message(String),
    /// Before each write; `done` counts bytes of the writes already performed.
    Progress { done: u64, total: u64, stage: Stage, what: String },
}

#[derive(Clone, Debug)]
pub enum PreviewKind {
    Grow { plan: GrowPlan, tx: Transaction },
    /// A previous run grew the file system but not the partition.
    PartitionOnly { fs_bytes: u64, partition_bytes: u64 },
}

#[derive(Clone, Debug)]
pub struct Preview {
    pub label: String,
    /// The preview read a mounted volume through the raw disk.
    pub mounted: bool,
    pub kind: PreviewKind,
}

impl Preview {
    pub fn new_volume_bytes(&self) -> u64 {
        match &self.kind {
            PreviewKind::Grow { plan, .. } => plan.new_volume_length * plan.old.bytes_per_sector(),
            PreviewKind::PartitionOnly { fs_bytes, .. } => *fs_bytes,
        }
    }
}

/// A failure after which the volume may need `recover` with `journal`.
#[derive(Debug)]
pub struct ExtendError {
    pub message: String,
    pub journal: Option<PathBuf>,
}

impl fmt::Display for ExtendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ExtendError {}

fn target_sectors<D: BlockDevice>(vol: &Volume<D>, size: SizeSpec) -> Result<Option<u64>> {
    match size {
        SizeSpec::Max => Ok(None),
        SizeSpec::Bytes(bytes) => {
            let bps = vol.boot().bytes_per_sector();
            if bytes % bps != 0 {
                bail!("size must be a multiple of the sector size ({bps} B)");
            }
            Ok(Some(bytes / bps))
        }
    }
}

fn analyze<D: BlockDevice>(vol: &mut Volume<D>, partition_len: Option<u64>, size: SizeSpec) -> Result<PreviewKind> {
    if let Some(part) = partition_len
        && vol.boot().volume_bytes() > part
    {
        let fs_bytes = vol.boot().volume_bytes();
        if !check(vol)?.is_clean() {
            bail!("the file system is larger than its partition and fails the consistency check; not touching it");
        }
        return Ok(PreviewKind::PartitionOnly { fs_bytes, partition_bytes: part });
    }
    let plan = grow::plan(vol, target_sectors(vol, size)?)?;
    let tx = grow::build_transaction(vol, &plan)?;
    Ok(PreviewKind::Grow { plan, tx })
}

/// Read-only: what extending `spec` to `size` would do.
pub fn preview(spec: &TargetSpec, size: SizeSpec) -> Result<Preview> {
    let mut o = target::open(spec, &OpenOptions { window: Window::ToFreeEnd, ..OpenOptions::READ_ONLY })?;
    let mounted = o.is_mounted_unlocked();
    let partition_len = o.partition_len();
    let mut vol = Volume::open(&mut o.dev)?;
    let kind = analyze(&mut vol, partition_len, size)?;
    Ok(Preview { label: o.label.clone(), mounted, kind })
}

#[derive(Clone, Copy, Debug)]
pub struct Fault {
    /// Stop just before the N-th journaled (commit) write.
    pub crash_after: usize,
    /// Perform the first half of that write first.
    pub torn: bool,
}

#[derive(Clone, Debug)]
pub struct ExtendOptions {
    pub size: SizeSpec,
    pub journal: PathBuf,
    pub force_dismount: bool,
    /// Test-only crash simulation.
    pub fault: Option<Fault>,
}

/// Validates a journal path that does not need the target opened.
pub fn check_journal_path(spec: &TargetSpec, journal: &Path) -> Result<()> {
    if journal.exists() {
        bail!("journal {} already exists; use a new path (or run recover with it)", journal.display());
    }
    if let TargetSpec::Image { path, .. } = spec {
        let img = std::fs::canonicalize(path)?;
        if std::fs::canonicalize(parent_dir(journal))
            .is_ok_and(|d| d.join(journal.file_name().unwrap_or_default()) == img)
        {
            bail!("the journal cannot be the image itself");
        }
    }
    Ok(())
}

/// A locked, re-planned extend, ready to [`run`](Self::run).
pub struct PreparedExtend {
    opened: Opened,
    spec: TargetSpec,
    pub preview: Preview,
    journal: PathBuf,
    header: JournalHeader,
    fault: Option<Fault>,
}

/// Locks (and dismounts) the volume and plans the extend.
pub fn prepare_extend(spec: &TargetSpec, opts: &ExtendOptions) -> Result<PreparedExtend> {
    check_journal_path(spec, &opts.journal)?;
    let mut o = target::open(
        spec,
        &OpenOptions { writable: true, lock: true, force_dismount: opts.force_dismount, window: Window::ToFreeEnd },
    )?;
    o.check_journal_location(&opts.journal)?;
    let partition_len = o.partition_len();
    let label = o.label.clone();
    let offset = o.offset;
    let mut vol = Volume::open(&mut o.dev)?;
    let kind = analyze(&mut vol, partition_len, opts.size)?;
    let preview = Preview { label: label.clone(), mounted: false, kind };
    let header = JournalHeader {
        volume_serial: vol.boot().volume_serial,
        volume_offset: offset,
        volume_bytes: preview.new_volume_bytes(),
        old_boot_sector: vol.boot_region.raw[..512].to_vec(),
        description: format!("extend {label} ({})", spec.cli_args()),
    };
    drop(vol);
    Ok(PreparedExtend { opened: o, spec: spec.clone(), preview, journal: opts.journal.clone(), header, fault: opts.fault })
}

#[derive(Clone, Debug)]
pub struct ExtendOutcome {
    pub volume_bytes: u64,
    pub partition_extended: bool,
}

fn apply(
    dev: &mut Dev,
    t: &Transaction,
    j: &mut Journal,
    fault: Option<Fault>,
    on: &mut dyn FnMut(Event),
) -> exfat_core::Result<()> {
    let total = t.total_bytes(Stage::Prepare) + t.total_bytes(Stage::Commit);
    let mut done = 0u64;
    let mut commit_no = 0usize;
    grow::tx::apply(dev, t, |d, _, w| {
        on(Event::Progress { done, total, stage: w.stage, what: w.what.clone() });
        done += w.data.len();
        if w.stage != Stage::Commit {
            return Ok(());
        }
        j.record(d, w.offset, w.data.len())?;
        if let Some(f) = fault
            && commit_no == f.crash_after
        {
            if f.torn
                && let WriteData::Bytes(b) = &w.data
            {
                d.write_at(w.offset, &b[..b.len() / 2])?;
                d.flush()?;
            }
            return Err(exfat_core::Error::Aborted(format!(
                "injected crash before commit write {} ({})",
                f.crash_after, w.what
            )));
        }
        commit_no += 1;
        Ok(())
    })?;
    on(Event::Progress { done: total, total, stage: Stage::Commit, what: "done".into() });
    j.finish()
}

impl PreparedExtend {
    /// The commit-stage writes are journaled to the journal path given at
    /// preparation; on failure the error is an [`ExtendError`] naming it.
    pub fn run(self, on: &mut dyn FnMut(Event)) -> Result<ExtendOutcome> {
        let PreparedExtend { mut opened, spec, preview, journal, header, fault } = self;
        let args = spec.cli_args();
        let tx = match preview.kind {
            PreviewKind::PartitionOnly { fs_bytes, .. } => {
                opened.ensure_partition_len(fs_bytes)?;
                opened.finish()?;
                on(Event::Message(format!("partition extended to {}", human(fs_bytes))));
                return Ok(ExtendOutcome { volume_bytes: fs_bytes, partition_extended: true });
            }
            PreviewKind::Grow { tx, .. } => tx,
        };

        // All disk writes happen before the partition table changes: Windows
        // only lets us write a volume's sectors while it is locked, and
        // resizing the partition re-creates the volume (dropping the lock).
        // The added space is unallocated until then, so writing there is allowed.
        std::fs::create_dir_all(parent_dir(&journal)).ok();
        let mut j = Journal::create(&journal, &header).with_context(|| format!("creating journal {}", journal.display()))?;
        let recover_cmd = format!("partition-manager recover {args} --journal {}", journal.display());
        if let Err(e) = apply(&mut opened.dev, &tx, &mut j, fault, on) {
            return Err(ExtendError {
                message: format!("{e}\nthe volume may be inconsistent. Do not use it; restore it with:\n  {recover_cmd}"),
                journal: Some(journal),
            }
            .into());
        }
        on(Event::Message("checking the grown file system".into()));
        let (ok, size) = {
            let mut vol = Volume::open(&mut opened.dev)?;
            (check(&mut vol)?.is_clean(), vol.boot().volume_bytes())
        };
        if !ok {
            return Err(ExtendError {
                message: format!(
                    "the file system was grown but the post-check found errors; the partition was not changed. \
                     To undo:\n  {recover_cmd}"
                ),
                journal: Some(journal),
            }
            .into());
        }
        let partition_extended = match opened.ensure_partition_len(size) {
            Ok(changed) => changed,
            Err(e) => {
                return Err(ExtendError {
                    message: format!(
                        "{e:#}\nthe file system was grown but the partition could not be extended. Either retry with:\n  \
                         partition-manager extend {args} --journal <new journal>\nor undo with:\n  {recover_cmd}"
                    ),
                    journal: Some(journal),
                }
                .into());
            }
        };
        if partition_extended {
            on(Event::Message(format!("partition extended to {}", human(size))));
        }
        opened.finish()?;
        Ok(ExtendOutcome { volume_bytes: size, partition_extended })
    }
}

#[derive(Clone, Debug)]
pub struct JournalSummary {
    pub description: String,
    pub records: usize,
    pub saved_bytes: u64,
    /// The extend finished; there is nothing to recover.
    pub complete: bool,
    pub volume_offset: u64,
    pub volume_serial: u32,
    /// The target the journal was written for, when it can be read back.
    pub target: Option<TargetSpec>,
}

pub fn inspect_journal(path: &Path) -> Result<JournalSummary> {
    let jf = JournalFile::open(path).with_context(|| format!("reading journal {}", path.display()))?;
    let h = &jf.header;
    let target = h
        .description
        .rsplit_once('(')
        .and_then(|(_, rest)| rest.strip_suffix(')'))
        .and_then(TargetSpec::parse_cli_args);
    Ok(JournalSummary {
        description: h.description.clone(),
        records: jf.record_count(),
        saved_bytes: jf.saved_bytes(),
        complete: jf.complete,
        volume_offset: h.volume_offset,
        volume_serial: h.volume_serial,
        target,
    })
}

#[derive(Clone, Debug)]
pub struct RecoverOutcome {
    pub nothing_to_do: bool,
    pub volume_bytes: u64,
    pub clean: bool,
}

/// Rolls an interrupted extend back using its journal.
pub fn recover(spec: &TargetSpec, journal: &Path, force_dismount: bool, on: &mut dyn FnMut(Event)) -> Result<RecoverOutcome> {
    let mut jf = JournalFile::open(journal).with_context(|| format!("reading journal {}", journal.display()))?;
    let h = jf.header.clone();
    if jf.complete {
        return Ok(RecoverOutcome { nothing_to_do: true, volume_bytes: 0, clean: true });
    }
    let mut o = target::open(spec, &OpenOptions { writable: true, lock: true, force_dismount, window: Window::Partition })?;
    if h.volume_offset != o.offset {
        bail!("the journal is for a volume at offset {}, this one is at {}", h.volume_offset, o.offset);
    }
    let mut s0 = [0u8; 512];
    o.dev.read_at(0, &mut s0)?;
    if &s0[3..11] == IN_PROGRESS_NAME {
        // Interrupted commit: the serial field is still valid.
        let serial = u32::from_le_bytes(s0[100..104].try_into().unwrap());
        if serial != h.volume_serial {
            bail!("volume serial {serial:08X} does not match the journal ({:08X})", h.volume_serial);
        }
        on(Event::Message(format!("interrupted extend detected (serial {serial:08X})")));
    } else {
        match BootSector::parse(&s0) {
            Ok(b) if b.volume_serial != h.volume_serial => {
                bail!("volume serial {:08X} does not match the journal ({:08X})", b.volume_serial, h.volume_serial)
            }
            Ok(_) => {}
            Err(e) => on(Event::Message(format!("warning: current boot sector unreadable ({e}); continuing"))),
        }
    }
    on(Event::Message(format!("restoring {} saved records ({})", jf.record_count(), human(jf.saved_bytes()))));
    jf.rollback(&mut o.dev)?;
    let (clean, volume_bytes) = {
        let mut vol = Volume::open(&mut o.dev)?;
        (check(&mut vol)?.is_clean(), vol.boot().volume_bytes())
    };
    o.finish()?;
    Ok(RecoverOutcome { nothing_to_do: false, volume_bytes, clean })
}
