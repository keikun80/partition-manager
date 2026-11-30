use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand};
use exfat_app::format::{human, parse_size};
use exfat_app::ops::{self, Event, ExtendOptions, Fault, Preview, PreviewKind, SizeSpec};
use exfat_app::target::{self, Dev, OpenOptions, TargetSpec};
use exfat_core::device::FileDevice;
use exfat_core::exfat::{Volume, check};
use exfat_core::grow::{GrowKind, GrowPlan, Stage};
use exfat_core::mkfs::{self, MkfsOptions};

#[derive(Parser)]
#[command(name = "partition-manager", version, about = "inhauslab Partition Manager: grow exFAT partitions into adjacent free space")]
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
        /// Journal file written by the interrupted extend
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

#[derive(Args, Clone)]
struct Target {
    /// Image file containing an exFAT volume
    #[arg(long, conflicts_with_all = ["disk", "part"])]
    image: Option<PathBuf>,
    /// Byte offset of the volume inside the image (e.g. a partition start)
    #[arg(long, default_value_t = 0)]
    offset: u64,
    /// Physical disk number (see `list`)
    #[arg(long, requires = "part")]
    disk: Option<u32>,
    /// Partition number on that disk (see `list`)
    #[arg(long, requires = "disk")]
    part: Option<u32>,
}

impl Target {
    fn spec(&self) -> Result<TargetSpec> {
        match (&self.image, self.disk, self.part) {
            (Some(path), _, _) => Ok(TargetSpec::Image { path: path.clone(), offset: self.offset }),
            (None, Some(disk), Some(part)) => Ok(TargetSpec::Disk { disk, part }),
            _ => bail!("specify --image <file> or --disk <n> --part <m>"),
        }
    }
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

impl GrowArgs {
    fn size(&self) -> Result<SizeSpec> {
        if self.size.eq_ignore_ascii_case("max") { Ok(SizeSpec::Max) } else { Ok(SizeSpec::Bytes(parse_size(&self.size)?)) }
    }
}

const MOUNTED_NOTE: &str = "note: the volume is mounted; raw reads may miss changes Windows has not flushed yet\n";

fn info(t: &Target) -> Result<ExitCode> {
    let o = target::open(&t.spec()?, &OpenOptions::READ_ONLY)?;
    if o.is_mounted_unlocked() {
        println!("{MOUNTED_NOTE}");
    }
    let label = o.label.clone();
    let vol = Volume::open(o.dev)?;
    let b = vol.boot();
    let used = vol.bitmap.count_set();
    println!("Target             : {label}");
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

fn run_check(t: &Target) -> Result<ExitCode> {
    let o = target::open(&t.spec()?, &OpenOptions::READ_ONLY)?;
    if o.is_mounted_unlocked() {
        println!("{MOUNTED_NOTE}");
    }
    let mut vol: Volume<Dev> = Volume::open(o.dev)?;
    let r = check(&mut vol)?;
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
    if r.is_clean() {
        println!("OK: no errors found");
        Ok(ExitCode::SUCCESS)
    } else {
        println!("FAILED");
        Ok(ExitCode::from(1))
    }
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

fn print_preview(p: &Preview, list_writes: bool) {
    println!("Target        : {}", p.label);
    match &p.kind {
        PreviewKind::PartitionOnly { fs_bytes, partition_bytes } => {
            println!(
                "The file system ({}) is already larger than its partition ({}); only the partition will be extended.",
                human(*fs_bytes),
                human(*partition_bytes)
            );
        }
        PreviewKind::Grow { plan, tx } => {
            print_plan(plan);
            println!(
                "Writes        : {} ({} journaled)",
                human(tx.total_bytes(Stage::Prepare) + tx.total_bytes(Stage::Commit)),
                human(tx.total_bytes(Stage::Commit))
            );
            if list_writes {
                println!();
                for w in &tx.writes {
                    println!("  {:?}\t@{:#014x}\t{:>12} B\t{}", w.stage, w.offset, w.data.len(), w.what);
                }
            }
        }
    }
}

fn run_plan(g: &GrowArgs) -> Result<ExitCode> {
    let p = ops::preview(&g.target.spec()?, g.size()?)?;
    if p.mounted {
        println!("{MOUNTED_NOTE}");
    }
    print_preview(&p, false);
    Ok(ExitCode::SUCCESS)
}

fn confirm(prompt: &str) -> Result<bool> {
    print!("{prompt} [y/N] ");
    std::io::stdout().flush()?;
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    Ok(matches!(line.trim(), "y" | "Y" | "yes"))
}

fn print_event(e: Event) {
    if let Event::Message(m) = e {
        println!("{m}");
    }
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
    let spec = g.target.spec()?;
    let size = g.size()?;
    if dry_run {
        let p = ops::preview(&spec, size)?;
        if p.mounted {
            println!("{MOUNTED_NOTE}");
        }
        print_preview(&p, true);
        return Ok(ExitCode::SUCCESS);
    }
    let opts = ExtendOptions {
        size,
        journal: journal.cloned().expect("required by clap"),
        force_dismount,
        fault: fault.inject_crash_after.map(|n| Fault { crash_after: n, torn: fault.inject_torn }),
    };
    let prepared = ops::prepare_extend(&spec, &opts)?;
    print_preview(&prepared.preview, false);
    if !yes && !confirm("\nProceed? Back up important data first.")? {
        println!("cancelled");
        return Ok(ExitCode::from(1));
    }
    let out = prepared.run(&mut print_event)?;
    println!("done: volume is now {}, check OK", human(out.volume_bytes));
    Ok(ExitCode::SUCCESS)
}

fn run_recover(t: &Target, journal: &std::path::Path, yes: bool, force_dismount: bool) -> Result<ExitCode> {
    let s = ops::inspect_journal(journal)?;
    println!("Journal       : {}", s.description);
    println!("Saved data    : {} records, {}", s.records, human(s.saved_bytes));
    if s.complete {
        println!("The operation completed; nothing to recover.");
        return Ok(ExitCode::SUCCESS);
    }
    if !yes && !confirm("Restore the volume to its state before the extend?")? {
        println!("cancelled");
        return Ok(ExitCode::from(1));
    }
    let out = ops::recover(&t.spec()?, journal, force_dismount, &mut print_event)?;
    println!("restored: volume is {}, check {}", human(out.volume_bytes), if out.clean { "OK" } else { "FAILED" });
    Ok(if out.clean { ExitCode::SUCCESS } else { ExitCode::from(1) })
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
    let mut dev = FileDevice::open(image, true).with_context(|| format!("opening {}", image.display()))?;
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
    let disks = exfat_app::disks::list_disks()?;
    for d in &disks {
        println!("Disk {}: {} ({}, {} B sectors)", d.number, human(d.size), d.style, d.sector_size);
        for p in &d.partitions {
            println!(
                "  part {:<3} {:>12} at {:>12}  {:<6} {:<16}{} free after: {:>12}  {}",
                p.number,
                human(p.length),
                human(p.start),
                p.fs,
                p.type_label,
                if p.logical { " logical" } else { "" },
                if p.free_after > 0 { human(p.free_after) } else { "-".into() },
                p.mount_points.join(" "),
            );
        }
    }
    if disks.is_empty() {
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
