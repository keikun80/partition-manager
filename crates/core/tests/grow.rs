use exfat_core::Error;
use exfat_core::device::MemDevice;
use exfat_core::exfat::{Volume, check};
use exfat_core::grow::{self, GrowKind, Stage, tx};
use exfat_core::mkfs::{self, MkfsOptions, Node};

fn pattern(len: usize, seed: u8) -> Vec<u8> {
    (0..len).map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed)).collect()
}

fn tree() -> Vec<Node> {
    vec![
        Node::file("a.bin", pattern(70_000, 1)),
        Node::contiguous_file("contig.bin", pattern(33_333, 2)),
        Node::file("empty", Vec::new()),
        Node::dir("sub", vec![Node::file("b.txt", pattern(1_234, 3)), Node::dir("deep", vec![])]),
    ]
}

fn verify_files(vol: &mut Volume<MemDevice>) {
    assert_eq!(vol.read_file("/a.bin").unwrap(), pattern(70_000, 1));
    assert_eq!(vol.read_file("/contig.bin").unwrap(), pattern(33_333, 2));
    assert_eq!(vol.read_file("/empty").unwrap(), b"");
    assert_eq!(vol.read_file("/sub/b.txt").unwrap(), pattern(1_234, 3));
}

fn assert_clean(vol: &mut Volume<MemDevice>) {
    let r = check(vol).unwrap();
    assert!(r.is_clean(), "errors: {:?}", r.errors);
    assert!(r.warnings.is_empty(), "warnings: {:?}", r.warnings);
    assert_eq!(r.lost_clusters, 0);
}

/// Formats `size` bytes, then appends `extra` bytes of fresh space.
fn image(size: usize, extra: usize, opts: &MkfsOptions) -> MemDevice {
    let mut dev = MemDevice::new(size);
    mkfs::format(&mut dev, opts, &tree()).unwrap();
    dev.data.resize(size + extra, 0xA5); // garbage, like an unwiped disk
    dev
}

#[test]
fn simple_grow_to_device_end() {
    // 512 B clusters: one bitmap cluster covers only 4096 clusters, so the
    // bitmap chain must gain clusters.
    let opts = MkfsOptions { sectors_per_cluster_shift: 0, fat_slack_sectors: 2048, fragment: true, ..Default::default() };
    let mut vol = Volume::open(image(8 << 20, 24 << 20, &opts)).unwrap();
    let old_cc = vol.boot().cluster_count;
    let p = grow::plan(&mut vol, None).unwrap();
    assert_eq!(p.kind, GrowKind::Simple);
    assert!(p.bitmap_clusters_new > p.bitmap_clusters_old);

    let mut vol = grow::grow(vol, None).unwrap();
    let b = vol.boot().clone();
    assert_eq!(b.volume_length, (32 << 20) / 512);
    assert_eq!(b.cluster_count, ((b.volume_length - b.cluster_heap_offset as u64) as u32));
    assert!(b.cluster_count > old_cc * 3);
    assert_clean(&mut vol);
    verify_files(&mut vol);
}

#[test]
fn simple_grow_without_new_bitmap_clusters() {
    let opts = MkfsOptions { fat_slack_sectors: 64, ..Default::default() };
    let mut vol = Volume::open(image(16 << 20, 1 << 20, &opts)).unwrap();
    let p = grow::plan(&mut vol, None).unwrap();
    assert_eq!(p.kind, GrowKind::Simple);
    assert_eq!(p.bitmap_clusters_new, p.bitmap_clusters_old);
    let mut vol = grow::grow(vol, None).unwrap();
    assert_clean(&mut vol);
    verify_files(&mut vol);
}

#[test]
fn grow_to_explicit_target_then_again() {
    let opts = MkfsOptions { fat_slack_sectors: 512, ..Default::default() };
    let dev = image(16 << 20, 16 << 20, &opts);
    let vol = Volume::open(dev).unwrap();
    let target = (24u64 << 20) / 512;
    let mut vol = grow::grow(vol, Some(target)).unwrap();
    assert_eq!(vol.boot().volume_length, target);
    assert_clean(&mut vol);
    let mut vol = grow::grow(vol, None).unwrap();
    assert_eq!(vol.boot().volume_length, (32u64 << 20) / 512);
    assert_clean(&mut vol);
    verify_files(&mut vol);
}

#[test]
fn fat_without_room_needs_relocation() {
    // No slack and a 4x growth: the FAT cannot describe the new clusters.
    let opts = MkfsOptions { heap_alignment: 0, ..Default::default() };
    let mut vol = Volume::open(image(16 << 20, 48 << 20, &opts)).unwrap();
    let p = grow::plan(&mut vol, None).unwrap();
    assert!(matches!(p.kind, GrowKind::RelocateFat { .. }));
    assert!(p.simple_limit_sectors < p.new_volume_length);
    // Growing exactly to the simple limit does not need relocation.
    let limit = p.simple_limit_sectors;
    let p2 = grow::plan(&mut vol, Some(limit)).unwrap();
    assert_eq!(p2.kind, GrowKind::Simple);
    let mut vol = grow::grow(vol, Some(limit)).unwrap();
    assert_clean(&mut vol);
    verify_files(&mut vol);
}

#[test]
fn nothing_to_do_and_dirty_are_refused() {
    let mut dev = MemDevice::new(16 << 20);
    mkfs::format(&mut dev, &MkfsOptions::default(), &tree()).unwrap();
    let mut vol = Volume::open(dev.clone()).unwrap();
    assert!(matches!(grow::plan(&mut vol, None), Err(Error::Precondition(_))));

    dev.data.resize(32 << 20, 0);
    dev.data[106] |= 0x2; // VolumeDirty (not covered by the checksum)
    let mut vol = Volume::open(dev).unwrap();
    assert!(matches!(grow::plan(&mut vol, None), Err(Error::Precondition(_))));
}

#[test]
fn crash_during_prepare_leaves_old_volume_intact() {
    let opts = MkfsOptions { sectors_per_cluster_shift: 0, fat_slack_sectors: 2048, ..Default::default() };
    let base = image(8 << 20, 8 << 20, &opts);
    let mut vol = Volume::open(base.clone()).unwrap();
    let p = grow::plan(&mut vol, None).unwrap();
    let t = grow::build_transaction(&mut vol, &p).unwrap();
    let prepare = t.writes.iter().take_while(|w| w.stage == Stage::Prepare).count();
    assert!(prepare >= 1);
    for stop in 0..=prepare {
        let mut dev = base.clone();
        let r = tx::apply(&mut dev, &t, |_, i, _| {
            if i == stop { Err(Error::Aborted("injected crash".into())) } else { Ok(()) }
        });
        assert!(r.is_err());
        let mut vol = Volume::open(dev).unwrap();
        assert_eq!(vol.boot(), &p.old, "boot changed when stopping at write {stop}");
        assert_clean(&mut vol);
        verify_files(&mut vol);
    }
}
