use exfat_core::device::{BlockDevice, MemDevice};
use exfat_core::exfat::dir::{ET_FILE, ENTRY_SIZE};
use exfat_core::exfat::{Volume, check};
use exfat_core::mkfs::{self, MkfsOptions, Node};

fn pattern(len: usize, seed: u8) -> Vec<u8> {
    (0..len).map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed)).collect()
}

fn sample_tree() -> Vec<Node> {
    vec![
        Node::file("small.txt", b"hello exFAT".to_vec()),
        Node::file("empty.bin", Vec::new()),
        Node::contiguous_file("contig.bin", pattern(50_000, 1)),
        Node::file("a file with a rather long name exceeding fifteen chars.dat", pattern(20_000, 2)),
        Node::dir(
            "dir1",
            vec![
                Node::file("nested.bin", pattern(9_000, 3)),
                Node::dir("deeper", vec![Node::file("leaf.txt", b"leaf".to_vec())]),
                Node::dir("emptydir", vec![]),
            ],
        ),
    ]
}

fn build(len: usize, opts: &MkfsOptions) -> MemDevice {
    let mut dev = MemDevice::new(len);
    mkfs::format(&mut dev, opts, &sample_tree()).unwrap();
    dev
}

fn assert_clean(dev: MemDevice) -> Volume<MemDevice> {
    let mut vol = Volume::open(dev).unwrap();
    let r = check(&mut vol).unwrap();
    assert!(r.is_clean(), "errors: {:?}", r.errors);
    assert!(r.warnings.is_empty(), "warnings: {:?}", r.warnings);
    assert_eq!(r.files, 6);
    assert_eq!(r.dirs, 4);
    assert_eq!(r.lost_clusters, 0);
    vol
}

#[test]
fn clean_volumes_in_various_geometries() {
    for (bps_shift, spc_shift, fragment) in [(9, 0, false), (9, 3, true), (12, 0, true), (9, 6, false), (12, 5, true)] {
        let opts = MkfsOptions {
            bytes_per_sector_shift: bps_shift,
            sectors_per_cluster_shift: spc_shift,
            fragment,
            ..Default::default()
        };
        let vol = assert_clean(build(64 << 20, &opts));
        assert_eq!(vol.boot().bytes_per_sector_shift, bps_shift);
    }
}

#[test]
fn file_contents_round_trip() {
    let opts = MkfsOptions { fragment: true, ..Default::default() };
    let mut vol = assert_clean(build(32 << 20, &opts));
    assert_eq!(vol.read_file("/small.txt").unwrap(), b"hello exFAT");
    assert_eq!(vol.read_file("/EMPTY.BIN").unwrap(), b"");
    assert_eq!(vol.read_file("/contig.bin").unwrap(), pattern(50_000, 1));
    assert_eq!(
        vol.read_file("/a file with a rather long name exceeding fifteen chars.dat").unwrap(),
        pattern(20_000, 2)
    );
    assert_eq!(vol.read_file("/dir1/nested.bin").unwrap(), pattern(9_000, 3));
    assert_eq!(vol.read_file("dir1\\deeper\\leaf.txt").unwrap(), b"leaf");
    let names: Vec<String> = vol.list("/dir1").unwrap().into_iter().map(|s| s.name).collect();
    assert_eq!(names, ["nested.bin", "deeper", "emptydir"]);
}

#[test]
fn bad_boot_checksum_is_rejected() {
    let mut dev = build(16 << 20, &MkfsOptions::default());
    dev.data[100] ^= 0xFF; // VolumeSerialNumber, covered by the checksum
    assert!(Volume::open(dev).is_err());
}

#[test]
fn backup_boot_mismatch_is_reported() {
    let mut dev = build(16 << 20, &MkfsOptions::default());
    let backup = 12 * 512;
    dev.data[backup + 300] ^= 0xFF; // boot code byte of the backup only
    let mut vol = Volume::open(dev).unwrap();
    assert!(!check(&mut vol).unwrap().is_clean());
}

#[test]
fn cleared_bitmap_bit_is_reported() {
    let dev = build(16 << 20, &MkfsOptions::default());
    let mut vol = Volume::open(dev).unwrap();
    let set = vol.lookup("/dir1/nested.bin").unwrap().unwrap();
    let c = set.stream.unwrap().first_cluster;
    vol.bitmap.set(c, false);
    let r = check(&mut vol).unwrap();
    assert!(r.errors.iter().any(|e| e.contains(&format!("cluster {c} is in use"))), "{:?}", r.errors);
}

#[test]
fn cross_linked_chain_is_reported() {
    let dev = build(16 << 20, &MkfsOptions::default());
    let mut vol = Volume::open(dev).unwrap();
    let a = vol.lookup("/small.txt").unwrap().unwrap().stream.unwrap().first_cluster;
    let b = vol.lookup("/dir1/nested.bin").unwrap().unwrap().stream.unwrap().first_cluster;
    vol.fat.set(a, b); // small.txt now continues into nested.bin
    let r = check(&mut vol).unwrap();
    assert!(r.errors.iter().any(|e| e.contains("cross-linked")), "{:?}", r.errors);
}

#[test]
fn corrupt_entry_set_checksum_is_reported() {
    let mut dev = build(16 << 20, &MkfsOptions::default());
    let (root_off, cs) = {
        let vol = Volume::open(dev.clone()).unwrap();
        (vol.boot().cluster_byte_offset(vol.boot().first_cluster_of_root) as usize, vol.cluster_size() as usize)
    };
    let i = (0..cs / ENTRY_SIZE).find(|i| dev.data[root_off + i * ENTRY_SIZE] == ET_FILE).unwrap();
    dev.data[root_off + i * ENTRY_SIZE + 2] ^= 0x55;
    let mut vol = Volume::open(dev).unwrap();
    let r = check(&mut vol).unwrap();
    assert!(r.errors.iter().any(|e| e.contains("entry set checksum")), "{:?}", r.errors);
}

#[test]
fn lost_clusters_are_only_a_warning() {
    let dev = build(16 << 20, &MkfsOptions::default());
    let mut vol = Volume::open(dev).unwrap();
    let last = vol.boot().cluster_count + 1;
    vol.bitmap.set(last, true);
    let r = check(&mut vol).unwrap();
    assert!(r.is_clean(), "{:?}", r.errors);
    assert_eq!(r.lost_clusters, 1);
}

#[test]
fn device_smaller_than_volume_is_rejected() {
    let mut dev = build(16 << 20, &MkfsOptions::default());
    dev.data.truncate(8 << 20);
    assert!(Volume::open(&mut dev).is_err());
    let _ = dev.len();
}
