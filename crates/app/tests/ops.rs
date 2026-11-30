use std::path::{Path, PathBuf};

use exfat_app::ops::{self, Event, ExtendError, ExtendOptions, Fault, PreviewKind, SizeSpec};
use exfat_app::target::TargetSpec;
use exfat_core::device::FileDevice;
use exfat_core::exfat::{Volume, check};
use exfat_core::mkfs::{self, MkfsOptions, Node};

fn tmp(name: &str) -> PathBuf {
    let p = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = std::fs::remove_file(&p);
    p
}

/// A 16 MiB exFAT image with files, grown to `total` bytes of space.
fn image(name: &str, total: u64) -> TargetSpec {
    let path = tmp(name);
    std::fs::File::create(&path).unwrap().set_len(16 << 20).unwrap();
    let mut dev = FileDevice::open(&path, true).unwrap();
    let tree = vec![
        Node::file("a.bin", (0..300_000u32).map(|i| i as u8).collect()),
        Node::dir("d", vec![Node::contiguous_file("c.bin", vec![7; 50_000])]),
    ];
    mkfs::format(&mut dev, &MkfsOptions { heap_alignment: 0, ..Default::default() }, &tree).unwrap();
    drop(dev);
    std::fs::OpenOptions::new().write(true).open(&path).unwrap().set_len(total).unwrap();
    TargetSpec::Image { path, offset: 0 }
}

fn reopen(spec: &TargetSpec) -> Volume<FileDevice> {
    let TargetSpec::Image { path, .. } = spec else { unreachable!() };
    Volume::open(FileDevice::open(path, false).unwrap()).unwrap()
}

fn assert_files(spec: &TargetSpec) {
    let mut v = reopen(spec);
    assert!(check(&mut v).unwrap().is_clean());
    assert_eq!(v.read_file("/a.bin").unwrap(), (0..300_000u32).map(|i| i as u8).collect::<Vec<_>>());
    assert_eq!(v.read_file("/d/c.bin").unwrap(), vec![7; 50_000]);
}

#[test]
fn preview_then_extend_with_progress() {
    let spec = image("ops-extend.img", 64 << 20);
    let p = ops::preview(&spec, SizeSpec::Max).unwrap();
    assert_eq!(p.new_volume_bytes(), 64 << 20);
    assert!(matches!(p.kind, PreviewKind::Grow { .. }));

    let journal = tmp("ops-extend.jnl");
    let opts = ExtendOptions { size: SizeSpec::Max, journal: journal.clone(), force_dismount: false, fault: None };
    let prepared = ops::prepare_extend(&spec, &opts).unwrap();
    let mut last = (0, 0);
    let mut events = 0;
    let out = prepared
        .run(&mut |e| {
            if let Event::Progress { done, total, .. } = e {
                assert!(done >= last.0 && done <= total);
                last = (done, total);
                events += 1;
            }
        })
        .unwrap();
    assert_eq!(out.volume_bytes, 64 << 20);
    assert!(events > 3);
    assert_eq!(last.0, last.1);
    assert_files(&spec);
    assert!(ops::inspect_journal(&journal).unwrap().complete);
    // Reusing a journal path is refused.
    assert!(ops::prepare_extend(&spec, &opts).is_err());
}

#[test]
fn explicit_size_must_be_sector_aligned() {
    let spec = image("ops-size.img", 64 << 20);
    assert!(ops::preview(&spec, SizeSpec::Bytes((32 << 20) + 1)).is_err());
    let p = ops::preview(&spec, SizeSpec::Bytes(32 << 20)).unwrap();
    assert_eq!(p.new_volume_bytes(), 32 << 20);
}

#[test]
fn interrupted_extend_reports_journal_and_recovers() {
    let spec = image("ops-crash.img", 64 << 20);
    let journal = tmp("ops-crash.jnl");
    let opts = ExtendOptions {
        size: SizeSpec::Max,
        journal: journal.clone(),
        force_dismount: false,
        fault: Some(Fault { crash_after: 4, torn: true }),
    };
    let err = ops::prepare_extend(&spec, &opts).unwrap().run(&mut |_| {}).unwrap_err();
    let ee = err.downcast_ref::<ExtendError>().expect("an ExtendError");
    assert_eq!(ee.journal.as_deref(), Some(journal.as_path()));
    assert!(ee.message.contains("partition-manager recover --image"));

    let summary = ops::inspect_journal(&journal).unwrap();
    assert!(!summary.complete);
    assert_eq!(summary.target.as_ref(), Some(&spec));

    let out = ops::recover(&spec, &journal, false, &mut |_| {}).unwrap();
    assert!(!out.nothing_to_do && out.clean);
    assert_eq!(out.volume_bytes, 16 << 20);
    assert_files(&spec);
}
