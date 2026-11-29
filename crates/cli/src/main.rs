mod target;

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand};
use exfat_core::device::{BlockDevice, FileDevice};
use exfat_core::exfat::boot::{BootSector, IN_PROGRESS_NAME};
use exfat_core::exfat::{Volume, check};
use exfat_core::grow::{self, GrowKind, GrowPlan, Stage};
use exfat_core::journal::{Journal, JournalFile, JournalHeader};
use exfat_core::mkfs::{self, MkfsOptions};

use target::{Dev, OpenOptions, Target, Window};

#[derive(Parser)]
#[command(name = "exfat-grow", version, about = "Grow exFAT partitions into adjacent free space")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// List disks, partitions and the free space after each partition
    List,
    /// Show exFAT volume information
    Info(Target),
    /// Read-only consistency check
    Check(Target),
    /// Show what growing would do, without writing anything
    Plan(GrowArgs),
    /// Grow the volume (and its partition) into the free space after it
    Extend {
        #[command(flatten)]
        grow: GrowArgs,
        /// Undo journal file to create (must be on a different disk)
        #[arg(long, required_unless_present = "dry_run")]
        journal: Option<PathBuf>,
        /// List the writes and stop
        #[arg(long)]
        dry_run: bool,
        /// Do not ask for confirmation
        #[arg(long)]
        yes: bool,
        /// Dismount the volume even if programs have files open on it
        #[arg(long)]
        force_dismount: bool,
        #[command(flatten)]
        fault: FaultArgs,
    },
    /// Undo an interrupted extend using its journal
    Recover {
        #[command(flatten)]
        target: Target,
        #[arg(long)]
        journal: PathBuf,
        /// Do not ask for confirmation
        #[arg(long)]
        yes: bool,
        /// Dismount the volume even if programs have files open on it
        #[arg(long)]
        force_dismount: bool,
    },
    /// Create an empty exFAT image file (development/test aid)
    Mkfs {
        #[arg(long)]
        image: PathBuf,
        /// Image size, e.g. 256M, 4G
        #[arg(long)]
        size: String,
        /// Cluster size, e.g. 512, 4K, 128K
        #[arg(long, default_value = "4K")]
        cluster: String,
        /// Extra FAT sectors beyond what the volume needs
        #[arg(long, default_value_t = 0)]
        fat_slack: u32,
        /// Overwrite an existing file
        #[arg(long)]
        force: bool,
    },
}

/// Test-only crash simulation (needs the `fault-injection` build feature).
#[derive(Args)]
struct FaultArgs {
    /// Stop just before the N-th journaled (commit) write, as if the power failed
    #[arg(long, hide = true)]
    inject_crash_after: Option<usize>,
    /// With --inject-crash-after: perform the first half of that write first
    #[arg(long, hide = true, requires = "inject_crash_after")]
    inject_torn: bool,
}

#[derive(Args)]
struct GrowArgs {
    #[command(flatten)]
    target: Target,
    /// New volume size: "max" (all free space after it) or a size like 64G
    #[arg(long, default_value = "max")]
    size: String,
}

fn parse_size(s: &str) -> Result<u64> {
    let s = s.trim();
    let (num, mul) = match s.chars().last().map(|c| c.to_ascii_uppercase()) {
        Some('K') => (&s[..s.len() - 1], 1u64 << 10),
        Some('M') => (&s[..s.len() - 1], 1 << 20),
        Some('G') => (&s[..s.len() - 1], 1 << 30),
        Some('T') => (&s[..s.len() - 1], 1 << 40),
        _ => (s, 1),
    };
    let n: u64 = num.parse().with_context(|| format!("invalid size {s:?}"))?;
    n.checked_mul(mul).context("size overflows")
}

fn human(bytes: u64) -> String {
    let units = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = bytes as f64;
    let mut u = 0;
    while v >= 1024.0 && u + 1 < units.len() {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 { format!("{bytes} B") } else { format!("{v:.2} {}", units[u]) }
}

const READ_ONLY: OpenOptions = OpenOptions { writable: false, lock: false, force_dismount: false, window: Window::Partition };

fn info(t: &Target) -> Result<ExitCode> {
    let o = target::open(t, &READ_ONLY)?;
    o.note_if_mounted();
    let vol = Volume::open(o.dev)?;
    let b = vol.boot();
    let used = vol.bitmap.count_set();
    println!("Target             : {}", o.label);
    println!("Volume size        : {} ({} sectors)", human(b.volume_bytes()), b.volume_length);
    println!("Sector / cluster   : {} B / {}", b.bytes_per_sector(), human(b.cluster_size()));
    println!("FAT                : offset {} sectors, length {} sectors, {} FAT(s)", b.fat_offset, b.fat_length, b.number_of_fats);
    println!("Cluster heap       : offset {} sectors, {} clusters", b.cluster_heap_offset, b.cluster_count);
    let fat_capacity = (b.fat_length as u64 * b.bytes_per_sector() / 4).saturating_sub(2);
    println!("FAT capacity       : {fat_capacity} clusters (slack {})", fat_capacity - b.cluster_count as u64);
    println!("Root directory     : cluster {}", b.first_cluster_of_root);
    println!("Used               : {} clusters ({})", used, human(used * b.cluster_size()));
    println!("Serial / revision  : {:08X} / {}.{:02}", b.volume_serial, b.fs_revision >> 8, b.fs_revision & 0xFF);
    println!("Flags              : {:#06x}", b.volume_flags);
    Ok(ExitCode::SUCCESS)
}

fn print_report(vol: &mut Volume<Dev>) -> Result<bool> {
    let r = check(vol)?;
    for w in &r.warnings {
        println!("warning: {w}");
    }
    for e in &r.errors {
        println!("error: {e}");
    }
    if r.suppressed_errors > 0 {
        println!("error: ... and {} more", r.suppressed_errors);
    }
    println!("{} directories, {} files, {} clusters in use, {} lost", r.dirs, r.files, r.used_clusters, r.lost_clusters);
    Ok(r.is_clean())
}

fn run_check(t: &Target) -> Result<ExitCode> {
    let o = target::open(t, &READ_ONLY)?;
    o.note_if_mounted();
    let mut vol = Volume::open(o.dev)?;
    if print_report(&mut vol)? {
        println!("OK: no errors found");
        Ok(ExitCode::SUCCESS)
    } else {
        println!("FAILED");
        Ok(ExitCode::from(1))
    }
}

fn target_sectors<D: BlockDevice>(vol: &Volume<D>, size: &str) -> Result<Option<u64>> {
    if size.eq_ignore_ascii_case("max") {
        return Ok(None);
    }
    let bytes = parse_size(size)?;
    let bps = vol.boot().bytes_per_sector();
    if bytes % bps != 0 {
        bail!("size must be a multiple of the sector size ({bps} B)");
    }
    Ok(Some(bytes / bps))
}

fn print_plan(p: &GrowPlan) {
    let o = &p.old;
    let bps = o.bytes_per_sector();
    println!("Volume size   : {} -> {}", human(o.volume_bytes()), human(p.new_volume_length * bps));
    println!("Clusters      : {} -> {} (+{})", o.cluster_count, p.new_cluster_count, human(p.added_bytes()));
    println!("FAT length    : {} -> {} sectors", o.fat_length, p.new_fat_length);
    println!("Bitmap        : {} -> {} clusters", p.bitmap_clusters_old, p.bitmap_clusters_new);
    match p.kind {
        GrowKind::Simple => println!("Method        : simple (FAT already has room)"),
        GrowKind::RelocateFat { shift_clusters, moved_clusters } => {
            println!("Method        : FAT relocation (cluster heap moves by {shift_clusters} clusters)");
            println!("Data moved    : {moved_clusters} clusters ({})", human(moved_clusters * o.cluster_size()));
            println!("Simple limit  : {} without relocation", human(p.simple_limit_sectors * bps));
            if p.lost_clusters > 0 {
                println!("Note          : {} lost clusters will be freed", p.lost_clusters);
            }
        }
    }
}

fn run_plan(g: &GrowArgs) -> Result<ExitCode> {
    let o = target::open(&g.target, &OpenOptions { window: Window::ToFreeEnd, ..READ_ONLY })?;
    o.note_if_mounted();
    println!("Target        : {}", o.label);
    let mut vol = Volume::open(o.dev)?;
    let target = target_sectors(&vol, &g.size)?;
    let p = grow::plan(&mut vol, target)?;
    print_plan(&p);
    Ok(ExitCode::SUCCESS)
}

fn confirm(prompt: &str) -> Result<bool> {
    print!("{prompt} [y/N] ");
    std::io::stdout().flush()?;
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    Ok(matches!(line.trim(), "y" | "Y" | "yes"))
}

fn check_journal_path(t: &Target, j: &Path) -> Result<()> {
    if j.exists() {
        bail!("journal {} already exists; use a new path (or run recover with it)", j.display());
    }
    if let Some(img) = &t.image {
        let img = std::fs::canonicalize(img)?;
        let dir = j.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
        if std::fs::canonicalize(dir).is_ok_and(|d| d.join(j.file_name().unwrap_or_default()) == img) {
            bail!("the journal cannot be the image itself");
        }
    }
    Ok(())
}

/// Applies the transaction with journaling, optionally simulating a crash.
fn apply(dev: &mut Dev, t: &grow::Transaction, j: &mut Journal, fault: &FaultArgs) -> exfat_core::Result<()> {
    let Some(stop) = fault.inject_crash_after else {
        return grow::apply_journaled(dev, t, j);
    };
    let mut commit_no = 0usize;
    grow::tx::apply(dev, t, |d, _, w| {
        if w.stage != Stage::Commit {
            return Ok(());
        }
        j.record(d, w.offset, w.data.len())?;
        if commit_no == stop {
            if fault.inject_torn
                && let grow::WriteData::Bytes(b) = &w.data
            {
                d.write_at(w.offset, &b[..b.len() / 2])?;
                d.flush()?;
            }
            return Err(exfat_core::Error::Aborted(format!("injected crash before commit write {stop} ({})", w.what)));
        }
        commit_no += 1;
        Ok(())
    })?;
    j.finish()
}

fn run_extend(
    g: &GrowArgs,
    journal: Option<&PathBuf>,
    dry_run: bool,
    yes: bool,
    force_dismount: bool,
    fault: &FaultArgs,
) -> Result<ExitCode> {
    if fault.inject_crash_after.is_some() && !cfg!(feature = "fault-injection") {
        bail!("crash injection needs a build with --features fault-injection");
    }
    if let Some(j) = journal {
        check_journal_path(&g.target, j)?;
    }
    let opts = OpenOptions { writable: !dry_run, lock: !dry_run, force_dismount, window: Window::ToFreeEnd };
    let mut o = target::open(&g.target, &opts)?;
    if dry_run {
        o.note_if_mounted();
    }
    if let Some(j) = journal {
        o.check_journal_location(j)?;
    }
    println!("Target        : {}", o.label);
    // Work on the device window through a reference, keeping `o` for the partition update.
    let part_len = o.partition_len();
    let mut vol = Volume::open(&mut o.dev)?;
    if let Some(part_len) = part_len
        && vol.boot().volume_bytes() > part_len
    {
        // A previous run grew the file system but not the partition.
        let fs_bytes = vol.boot().volume_bytes();
        println!("The file system ({}) is already larger than its partition ({}).", human(fs_bytes), human(part_len));
        let ok = check(&mut vol)?.is_clean();
        drop(vol);
        if !ok {
            bail!("the file system check failed; not touching the partition");
        }
        if dry_run {
            println!("would extend the partition to {}", human(fs_bytes));
            return Ok(ExitCode::SUCCESS);
        }
        if !yes && !confirm("Extend the partition to match?")? {
            println!("cancelled");
            return Ok(ExitCode::from(1));
        }
        o.ensure_partition_len(fs_bytes)?;
        o.finish()?;
        println!("done: partition extended to {}", human(fs_bytes));
        return Ok(ExitCode::SUCCESS);
    }
    let target = target_sectors(&vol, &g.size)?;
    let p = grow::plan(&mut vol, target)?;
    print_plan(&p);
    let t = grow::build_transaction(&mut vol, &p)?;
    println!(
        "Writes        : {} ({} journaled)",
        human(t.total_bytes(Stage::Prepare) + t.total_bytes(Stage::Commit)),
        human(t.total_bytes(Stage::Commit))
    );
    if dry_run {
        println!();
        for w in &t.writes {
            println!("  {:?}\t@{:#014x}\t{:>12} B\t{}", w.stage, w.offset, w.data.len(), w.what);
        }
        return Ok(ExitCode::SUCCESS);
    }
    if !yes && !confirm("\nProceed? Back up important data first.")? {
        println!("cancelled");
        return Ok(ExitCode::from(1));
    }
    let header = JournalHeader {
        volume_serial: p.old.volume_serial,
        volume_offset: o.offset,
        volume_bytes: p.new_volume_length * p.old.bytes_per_sector(),
        old_boot_sector: vol.boot_region.raw[..512].to_vec(),
        description: format!("extend {} ({})", o.label, g.target.describe()),
    };
    drop(vol);

    // All disk writes happen before the partition table changes: Windows only
    // lets us write a volume's sectors while it is locked, and resizing the
    // partition re-creates the volume (dropping the lock). The added space is
    // unallocated until then, so writing there is allowed.
    let jpath = journal.expect("required by clap");
    let mut j = Journal::create(jpath, &header).with_context(|| format!("creating journal {}", jpath.display()))?;
    if let Err(e) = apply(&mut o.dev, &t, &mut j, fault) {
        bail!(
            "{e}\nthe volume may be inconsistent. Do not use it; restore it with:\n  exfat-grow recover {} --journal {}",
            g.target.describe(),
            jpath.display()
        );
    }
    let mut vol = Volume::open(&mut o.dev)?;
    let ok = check(&mut vol)?.is_clean();
    let size = vol.boot().volume_bytes();
    drop(vol);
    if !ok {
        bail!(
            "the file system was grown but the post-check found errors; the partition was not changed. To undo:\n  \
             exfat-grow recover {} --journal {}",
            g.target.describe(),
            jpath.display()
        );
    }
    match o.ensure_partition_len(size) {
        Ok(true) => println!("partition extended to {}", human(size)),
        Ok(false) => {}
        Err(e) => bail!(
            "{e:#}\nthe file system was grown but the partition could not be extended. Either retry with:\n  \
             exfat-grow extend {} --journal <new journal>\nor undo with:\n  exfat-grow recover {} --journal {}",
            g.target.describe(),
            g.target.describe(),
            jpath.display()
        ),
    }
    o.finish()?;
    println!("done: volume is now {}, check OK", human(size));
    Ok(ExitCode::SUCCESS)
}

fn run_recover(t: &Target, journal: &PathBuf, yes: bool, force_dismount: bool) -> Result<ExitCode> {
    let mut jf = JournalFile::open(journal).with_context(|| format!("reading journal {}", journal.display()))?;
    let h = jf.header.clone();
    println!("Journal       : {}", h.description);
    println!("Saved data    : {} records, {}", jf.record_count(), human(jf.saved_bytes()));
    if jf.complete {
        println!("The operation completed; nothing to recover.");
        return Ok(ExitCode::SUCCESS);
    }
    let mut o = target::open(t, &OpenOptions { writable: true, lock: true, force_dismount, window: Window::Partition })?;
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
        println!("Volume        : interrupted extend detected (serial {serial:08X})");
    } else {
        match BootSector::parse(&s0) {
            Ok(b) if b.volume_serial != h.volume_serial => {
                bail!("volume serial {:08X} does not match the journal ({:08X})", b.volume_serial, h.volume_serial)
            }
            Ok(_) => {}
            Err(e) => println!("warning: current boot sector unreadable ({e}); continuing"),
        }
    }
    if !yes && !confirm("Restore the volume to its state before the extend?")? {
        println!("cancelled");
        return Ok(ExitCode::from(1));
    }
    jf.rollback(&mut o.dev)?;
    let mut vol = Volume::open(&mut o.dev)?;
    let ok = check(&mut vol)?.is_clean();
    let size = vol.boot().volume_bytes();
    drop(vol);
    o.finish()?;
    println!("restored: volume is {}, check {}", human(size), if ok { "OK" } else { "FAILED" });
    Ok(if ok { ExitCode::SUCCESS } else { ExitCode::from(1) })
}

fn run_mkfs(image: &PathBuf, size: &str, cluster: &str, fat_slack: u32, force: bool) -> Result<ExitCode> {
    let size = parse_size(size)?;
    let cluster = parse_size(cluster)?;
    if !cluster.is_power_of_two() || !(512..=32 << 20).contains(&cluster) {
        bail!("cluster size must be a power of two between 512 B and 32 MiB");
    }
    if image.exists() && !force {
        bail!("{} already exists (use --force to overwrite)", image.display());
    }
    let f = std::fs::File::create(image)?;
    f.set_len(size)?;
    drop(f);
    let mut dev = FileDevice::open(image, true)?;
    let opts = MkfsOptions {
        sectors_per_cluster_shift: (cluster.trailing_zeros() - 9) as u8,
        fat_slack_sectors: fat_slack,
        ..Default::default()
    };
    let b = mkfs::format(&mut dev, &opts, &[])?;
    println!("formatted {}: {} clusters of {}", image.display(), b.cluster_count, human(b.cluster_size()));
    Ok(ExitCode::SUCCESS)
}

#[cfg(windows)]
fn run_list() -> Result<ExitCode> {
    use exfat_win::disk::PhysicalDisk;
    use exfat_win::layout::Style;

    fn fs_name(s: &[u8]) -> &'static str {
        match () {
            _ if &s[3..11] == b"EXFAT   " => "exFAT",
            _ if &s[3..11] == b"NTFS    " => "NTFS",
            _ if &s[3..7] == b"ReFS" => "ReFS",
            _ if &s[82..87] == b"FAT32" => "FAT32",
            _ if &s[54..59] == b"FAT16" || &s[54..59] == b"FAT12" => "FAT",
            _ => "-",
        }
    }

    let volumes = exfat_win::volume::list_volumes().unwrap_or_default();
    let mut found = 0;
    for n in 0..64 {
        let mut disk = match PhysicalDisk::open(n, false) {
            Ok(d) => d,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e.into()),
        };
        found += 1;
        let layout = disk.layout()?;
        let style = match layout.style() {
            Style::Mbr => "MBR",
            Style::Gpt => "GPT",
            Style::Raw => "RAW",
        };
        println!("Disk {n}: {} ({style}, {} B sectors)", human(disk.size), disk.sector_size);
        for p in layout.partitions() {
            let mut s = [0u8; 512];
            let fs = if disk.read_at(p.start, &mut s).is_ok() { fs_name(&s) } else { "?" };
            let free = layout.free_end(&p, disk.size, disk.sector_size as u64) - p.end();
            let mounts = volumes
                .iter()
                .find(|v| v.extents.iter().any(|e| e.disk == n && e.start == p.start))
                .map(|v| v.mount_points.join(" "))
                .unwrap_or_default();
            let logical = if layout.is_logical(&p) { " logical" } else { "" };
            println!(
                "  part {:<3} {:>12} at {:>12}  {:<6} {:<16}{logical} free after: {:>12}  {mounts}",
                p.number,
                human(p.length),
                human(p.start),
                fs,
                p.type_label(),
                if free > 0 { human(free) } else { "-".into() },
            );
        }
    }
    if found == 0 {
        println!("no disks found");
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(not(windows))]
fn run_list() -> Result<ExitCode> {
    bail!("listing disks is only supported on Windows")
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let res = match &cli.cmd {
        Cmd::List => run_list(),
        Cmd::Info(t) => info(t),
        Cmd::Check(t) => run_check(t),
        Cmd::Plan(g) => run_plan(g),
        Cmd::Extend { grow, journal, dry_run, yes, force_dismount, fault } => {
            run_extend(grow, journal.as_ref(), *dry_run, *yes, *force_dismount, fault)
        }
        Cmd::Recover { target, journal, yes, force_dismount } => run_recover(target, journal, *yes, *force_dismount),
        Cmd::Mkfs { image, size, cluster, fat_slack, force } => run_mkfs(image, size, cluster, *fat_slack, *force),
    };
    match res {
        Ok(code) => code,
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::from(2)
        }
    }
}
