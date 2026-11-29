use exfat_core::Error;
use exfat_core::device::MemDevice;
use exfat_core::exfat::{Volume, check};
use exfat_core::grow::{self, GrowKind, Stage, tx};
use exfat_core::journal::{Journal, JournalFile, JournalHeader};
use exfat_core::mkfs::{self, MkfsOptions, Node};

fn pattern(len: usize, seed: u8) -> Vec<u8> {
    (0..len).map(|i| (i as u8).wrapping_mul(37).wrapping_add(seed).rotate_left(seed as u32 % 7)).collect()
}

/// Files laid out (in order) from the start of the heap, so the first ones
/// land in the area that relocation turns into FAT.
fn tree() -> Vec<Node> {
    vec![
        Node::file("first.bin", pattern(100_000, 1)),
        Node::contiguous_file("contig_low.bin", pattern(20_000, 2)),
        Node::dir(
            "dir",
            vec![
                Node::file("n1.txt", pattern(5_000, 3)),
                Node::dir("inner", vec![Node::file("n2.bin", pattern(64_000, 4))]),
                Node::file("long name that needs several file name entries.txt", pattern(3, 5)),
            ],
        ),
        Node::file("filler.bin", pattern(400_000, 6)),
        Node::contiguous_file("contig_high.bin", pattern(50_000, 7)),
        Node::file("empty", Vec::new()),
        Node::file("tail.txt", pattern(777, 8)),
    ]
}

fn verify(vol: &mut Volume<MemDevice>) {
    let r = check(vol).unwrap();
    assert!(r.is_clean(), "errors: {:?}", r.errors);
    assert!(r.warnings.is_empty(), "warnings: {:?}", r.warnings);
    assert_eq!(r.files, 9);
    assert_eq!(r.dirs, 3);
    assert_eq!(r.lost_clusters, 0);
    for (p, len, seed) in [
        ("/first.bin", 100_000, 1),
        ("/contig_low.bin", 20_000, 2),
        ("/dir/n1.txt", 5_000, 3),
        ("/dir/inner/n2.bin", 64_000, 4),
        ("/dir/long name that needs several file name entries.txt", 3, 5),
        ("/filler.bin", 400_000, 6),
        ("/contig_high.bin", 50_000, 7),
        ("/empty", 0, 0),
        ("/tail.txt", 777, 8),
    ] {
        assert_eq!(vol.read_file(p).unwrap(), pattern(len, seed), "{p}");
    }
}

fn image(size: usize, extra: usize, opts: &MkfsOptions) -> MemDevice {
    let mut dev = MemDevice::new(size);
    mkfs::format(&mut dev, opts, &tree()).unwrap();
    dev.data.resize(size + extra, 0x5A);
    dev
}

fn shift_of(kind: GrowKind) -> u32 {
    match kind {
        GrowKind::RelocateFat { shift_clusters, .. } => shift_clusters,
        GrowKind::Simple => panic!("expected relocation"),
    }
}

#[test]
fn relocation_grow_4k_clusters() {
    let opts = MkfsOptions { heap_alignment: 0, ..Default::default() };
    let mut vol = Volume::open(image(8 << 20, 120 << 20, &opts)).unwrap();
    verify(&mut vol);
    let low_first = vol.lookup("/contig_low.bin").unwrap().unwrap().stream.unwrap().first_cluster;
    let high_first = vol.lookup("/contig_high.bin").unwrap().unwrap().stream.unwrap().first_cluster;
    let p = grow::plan(&mut vol, None).unwrap();
    let k = shift_of(p.kind);
    assert!(low_first < k + 2 && high_first >= k + 2, "layout assumption: k={k} low={low_first} high={high_first}");

    let mut vol = grow::grow(vol, None).unwrap();
    assert_eq!(vol.boot().volume_length, (128u64 << 20) / 512);
    assert_eq!(vol.boot().cluster_heap_offset, p.new_cluster_heap_offset);
    verify(&mut vol);
    // The low contiguous file became a FAT chain; the high one stays contiguous.
    assert!(!vol.lookup("/contig_low.bin").unwrap().unwrap().stream.unwrap().no_fat_chain);
    let hs = vol.lookup("/contig_high.bin").unwrap().unwrap().stream.unwrap();
    assert!(hs.no_fat_chain);
    assert_eq!(hs.first_cluster, high_first - k);
}

#[test]
fn relocation_various_geometries() {
    for (bps, spc, fragment, size, extra) in [
        (9u8, 0u8, true, 4usize << 20, 60usize << 20),
        (9, 1, false, 8 << 20, 200 << 20),
        (12, 0, true, 16 << 20, 240 << 20),
        (9, 5, true, 32 << 20, 480 << 20),
    ] {
        let opts = MkfsOptions {
            bytes_per_sector_shift: bps,
            sectors_per_cluster_shift: spc,
            fragment,
            heap_alignment: 0,
            ..Default::default()
        };
        let mut vol = Volume::open(image(size, extra, &opts)).unwrap();
        let p = grow::plan(&mut vol, None).unwrap();
        shift_of(p.kind);
        let mut vol = grow::grow(vol, None).unwrap();
        assert_eq!(vol.boot().volume_bytes(), (size + extra) as u64, "bps={bps} spc={spc}");
        verify(&mut vol);
        // A second relocation on top of the first.
        let mut dev = vol.into_device();
        dev.data.resize(dev.data.len() * 3, 0x77);
        let mut vol = grow::grow(Volume::open(dev).unwrap(), None).unwrap();
        verify(&mut vol);
    }
}

#[test]
fn aligned_heap_stays_aligned() {
    let opts = MkfsOptions { heap_alignment: 2048, sectors_per_cluster_shift: 0, ..Default::default() };
    let mut vol = Volume::open(image(16 << 20, 240 << 20, &opts)).unwrap();
    let p = grow::plan(&mut vol, None).unwrap();
    shift_of(p.kind);
    assert_eq!(p.new_cluster_heap_offset % 2048, 0);
    let mut vol = grow::grow(vol, None).unwrap();
    verify(&mut vol);
}

fn journal_path(name: &str) -> std::path::PathBuf {
    let p = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("{name}.jnl"));
    let _ = std::fs::remove_file(&p);
    p
}

fn header(vol: &Volume<MemDevice>) -> JournalHeader {
    JournalHeader {
        volume_serial: vol.boot().volume_serial,
        volume_offset: 0,
        volume_bytes: 0,
        old_boot_sector: vol.boot_region.raw[..512].to_vec(),
        description: "test".into(),
    }
}

/// Interrupts the journaled transaction at every commit write (optionally
/// after tearing that write in half) and checks that rollback restores the
/// old volume byte for byte.
fn crash_matrix(opts: &MkfsOptions, size: usize, extra: usize, torn: bool, name: &str) {
    let base = image(size, extra, opts);
    // Everything up to the end of the old cluster heap must be restored exactly
    // (the prepare stage may only write past it).
    let old_bytes = {
        let v = Volume::open(base.clone()).unwrap();
        v.boot().cluster_byte_offset(v.boot().cluster_count + 2) as usize
    };
    let mut vol = Volume::open(base.clone()).unwrap();
    let p = grow::plan(&mut vol, None).unwrap();
    let t = grow::build_transaction(&mut vol, &p).unwrap();
    let commits: Vec<usize> = (0..t.writes.len()).filter(|&i| t.writes[i].stage == Stage::Commit).collect();
    assert!(commits.len() >= 4);
    let h = header(&vol);

    for &stop in &commits {
        let mut dev = base.clone();
        let path = journal_path(&format!("{name}-{stop}"));
        let mut j = Journal::create(&path, &h).unwrap();
        let r = tx::apply(&mut dev, &t, |d, i, w| {
            if w.stage == Stage::Commit {
                j.record(d, w.offset, w.data.len())?;
            }
            if i == stop {
                if torn && let exfat_core::grow::WriteData::Bytes(b) = &w.data {
                    let half = b.len() / 2;
                    d.data[w.offset as usize..w.offset as usize + half].copy_from_slice(&b[..half]);
                }
                return Err(Error::Aborted("injected crash".into()));
            }
            Ok(())
        });
        assert!(r.is_err());
        drop(j);
        // Once the first commit write happened, the half-updated volume must
        // not be mountable (it would otherwise be written to before recovery).
        // (A torn final write can complete the boot sector, since all its fields
        // sit in the first half; then the volume must be fully grown and clean.)
        if stop != commits[0]
            && let Ok(mut v) = Volume::open(dev.clone())
        {
            assert!(torn && stop == *commits.last().unwrap(), "half-updated volume opens after stopping at write {stop}");
            assert_eq!(v.boot().volume_length, p.new_volume_length);
            verify(&mut v);
        }
        let mut jf = JournalFile::open(&path).unwrap();
        assert!(!jf.complete);
        jf.rollback(&mut dev).unwrap();
        assert!(dev.data[..old_bytes] == base.data[..old_bytes], "old volume differs after rollback at write {stop}");
        let mut v = Volume::open(dev).unwrap();
        assert_eq!(v.boot(), &p.old);
        verify(&mut v);
        let _ = std::fs::remove_file(&path);
    }
}

#[test]
fn rollback_after_crash_relocation() {
    let opts = MkfsOptions { heap_alignment: 0, ..Default::default() };
    crash_matrix(&opts, 8 << 20, 56 << 20, false, "reloc");
    crash_matrix(&opts, 8 << 20, 56 << 20, true, "reloc-torn");
}

#[test]
fn rollback_after_crash_simple() {
    let opts = MkfsOptions { sectors_per_cluster_shift: 0, fat_slack_sectors: 4096, ..Default::default() };
    crash_matrix(&opts, 8 << 20, 8 << 20, true, "simple");
}

#[test]
fn interrupted_volume_is_hidden_until_recovered() {
    let opts = MkfsOptions { heap_alignment: 0, ..Default::default() };
    let base = image(8 << 20, 24 << 20, &opts);
    let mut vol = Volume::open(base.clone()).unwrap();
    let p = grow::plan(&mut vol, None).unwrap();
    let t = grow::build_transaction(&mut vol, &p).unwrap();
    let last = t.writes.len() - 1; // the main boot region
    let path = journal_path("hidden");
    let mut j = Journal::create(&path, &header(&vol)).unwrap();
    let mut dev = base.clone();
    let r = tx::apply(&mut dev, &t, |d, i, w| {
        if w.stage == Stage::Commit {
            j.record(d, w.offset, w.data.len())?;
        }
        if i == last { Err(Error::Aborted("crash".into())) } else { Ok(()) }
    });
    assert!(r.is_err());
    drop(j);
    // Neither boot region looks like exFAT, so nothing mounts it.
    assert_eq!(&dev.data[3..11], b"EXFATGRW");
    assert_eq!(&dev.data[12 * 512 + 3..12 * 512 + 11], b"EXFAT   "); // backup already rewritten
    assert!(matches!(Volume::open(dev.clone()), Err(Error::Precondition(_))));
    JournalFile::open(&path).unwrap().rollback(&mut dev).unwrap();
    let mut vol = Volume::open(dev).unwrap();
    assert_eq!(vol.boot(), &p.old);
    verify(&mut vol);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn completed_journal_is_marked_done() {
    let opts = MkfsOptions { heap_alignment: 0, ..Default::default() };
    let mut vol = Volume::open(image(8 << 20, 24 << 20, &opts)).unwrap();
    let p = grow::plan(&mut vol, None).unwrap();
    let t = grow::build_transaction(&mut vol, &p).unwrap();
    let path = journal_path("done");
    let mut j = Journal::create(&path, &header(&vol)).unwrap();
    let mut dev = vol.into_device();
    grow::apply_journaled(&mut dev, &t, &mut j).unwrap();
    let jf = JournalFile::open(&path).unwrap();
    assert!(jf.complete);
    assert_eq!(jf.saved_bytes(), t.total_bytes(Stage::Commit));
    let mut vol = Volume::open(dev).unwrap();
    verify(&mut vol);
    let _ = std::fs::remove_file(&path);
}
