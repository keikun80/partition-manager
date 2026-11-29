//! A small exFAT formatter that also populates a directory tree.
//!
//! Intended for building test images with controlled layouts (cluster size,
//! FAT slack, fragmentation, contiguous "NoFatChain" files). It is not meant
//! to replace the OS formatter.

use crate::device::BlockDevice;
use crate::exfat::bitmap::Bitmap;
use crate::exfat::boot::{BOOT_REGION_SECTORS, BootRegion, BootSector, MAX_CLUSTER_COUNT};
use crate::exfat::dir::*;
use crate::exfat::fat::{FAT_END_OF_CHAIN, FAT_MEDIA_DESCRIPTOR};
use crate::exfat::upcase::{Upcase, name_hash, table_checksum};
use crate::exfat::util::*;
use crate::{Error, Result};

#[derive(Clone, Debug)]
pub struct MkfsOptions {
    pub bytes_per_sector_shift: u8,
    pub sectors_per_cluster_shift: u8,
    /// FAT offset in sectors (>= 24).
    pub fat_offset: u32,
    /// Extra sectors added to the FAT beyond what the volume needs.
    pub fat_slack_sectors: u32,
    /// Cluster heap offset is rounded up to a multiple of this (sectors; 0 = none).
    pub heap_alignment: u32,
    pub volume_serial: u32,
    /// Leave a free cluster after every cluster of FAT-chained data, so chains
    /// are non-contiguous.
    pub fragment: bool,
}

impl Default for MkfsOptions {
    fn default() -> Self {
        Self {
            bytes_per_sector_shift: 9,
            sectors_per_cluster_shift: 3,
            fat_offset: 128,
            fat_slack_sectors: 0,
            heap_alignment: 128,
            volume_serial: 0x1234_5678,
            fragment: false,
        }
    }
}

#[derive(Clone, Debug)]
pub enum Node {
    File { name: String, data: Vec<u8>, contiguous: bool },
    Dir { name: String, children: Vec<Node> },
}

impl Node {
    pub fn file(name: &str, data: Vec<u8>) -> Self {
        Node::File { name: name.into(), data, contiguous: false }
    }
    pub fn contiguous_file(name: &str, data: Vec<u8>) -> Self {
        Node::File { name: name.into(), data, contiguous: true }
    }
    pub fn dir(name: &str, children: Vec<Node>) -> Self {
        Node::Dir { name: name.into(), children }
    }
    fn name(&self) -> &str {
        match self {
            Node::File { name, .. } | Node::Dir { name, .. } => name,
        }
    }
}

struct Allocator {
    next: u64,
    last: u64,
    fragment: bool,
    fat: Vec<u32>,
    bitmap: Bitmap,
}

impl Allocator {
    fn take(&mut self, n: u64, chained: bool) -> Result<Vec<u32>> {
        let step = if self.fragment && chained { 2 } else { 1 };
        let mut v = Vec::with_capacity(n as usize);
        for _ in 0..n {
            if self.next > self.last {
                return Err(Error::Unsupported("volume full while populating the image".into()));
            }
            v.push(self.next as u32);
            self.bitmap.set(self.next as u32, true);
            self.next += step;
        }
        if chained && !v.is_empty() {
            for w in v.windows(2) {
                self.fat[w[0] as usize] = w[1];
            }
            self.fat[*v.last().unwrap() as usize] = FAT_END_OF_CHAIN;
        }
        Ok(v)
    }
}

struct Laid<'a> {
    name: Vec<u16>,
    is_dir: bool,
    clusters: Vec<u32>,
    no_fat_chain: bool,
    data_length: u64,
    data: Option<&'a [u8]>,
    children: Vec<Laid<'a>>,
}

fn set_entries(name: &str) -> usize {
    2 + name.encode_utf16().count().div_ceil(15)
}

fn dir_clusters(children: &[Node], extra_entries: usize, cs: u64) -> u64 {
    let bytes = (extra_entries + children.iter().map(|c| set_entries(c.name())).sum::<usize>()) * ENTRY_SIZE;
    (bytes as u64).div_ceil(cs).max(1)
}

fn layout<'a>(node: &'a Node, al: &mut Allocator, cs: u64) -> Result<Laid<'a>> {
    let name: Vec<u16> = node.name().encode_utf16().collect();
    if name.is_empty() || name.len() > 255 {
        return Err(Error::Unsupported(format!("invalid file name length: {:?}", node.name())));
    }
    Ok(match node {
        Node::File { data, contiguous, .. } => {
            let n = (data.len() as u64).div_ceil(cs);
            let clusters = al.take(n, !contiguous)?;
            Laid {
                name,
                is_dir: false,
                no_fat_chain: *contiguous && n > 0,
                clusters,
                data_length: data.len() as u64,
                data: Some(data),
                children: Vec::new(),
            }
        }
        Node::Dir { children, .. } => {
            let n = dir_clusters(children, 0, cs);
            let clusters = al.take(n, true)?;
            let kids = children.iter().map(|c| layout(c, al, cs)).collect::<Result<Vec<_>>>()?;
            Laid { name, is_dir: true, no_fat_chain: false, clusters, data_length: n * cs, data: None, children: kids }
        }
    })
}

fn build_set(l: &Laid, up: &Upcase) -> Vec<u8> {
    let ne = l.name.len().div_ceil(15);
    let sc = 1 + ne;
    let mut b = vec![0u8; (1 + sc) * ENTRY_SIZE];
    b[0] = ET_FILE;
    b[1] = sc as u8;
    put16(&mut b, 4, if l.is_dir { ATTR_DIRECTORY } else { ATTR_ARCHIVE });
    {
        let s = &mut b[32..64];
        s[0] = ET_STREAM;
        s[1] = FLAG_ALLOCATION_POSSIBLE | if l.no_fat_chain { FLAG_NO_FAT_CHAIN } else { 0 };
        s[3] = l.name.len() as u8;
        put16(s, 4, name_hash(&l.name, up));
        put64(s, 8, l.data_length);
        put32(s, 20, l.clusters.first().copied().unwrap_or(0));
        put64(s, 24, l.data_length);
    }
    for i in 0..ne {
        let e = &mut b[(2 + i) * ENTRY_SIZE..(3 + i) * ENTRY_SIZE];
        e[0] = ET_NAME;
        for (j, &ch) in l.name[i * 15..l.name.len().min((i + 1) * 15)].iter().enumerate() {
            put16(e, 2 + j * 2, ch);
        }
    }
    let sum = entry_set_checksum(&b);
    put16(&mut b, 2, sum);
    b
}

fn write_clusters<D: BlockDevice + ?Sized>(dev: &mut D, boot: &BootSector, clusters: &[u32], data: &[u8]) -> Result<()> {
    let cs = boot.cluster_size() as usize;
    for (i, &c) in clusters.iter().enumerate() {
        let mut buf = vec![0u8; cs];
        let start = i * cs;
        if start < data.len() {
            let end = data.len().min(start + cs);
            buf[..end - start].copy_from_slice(&data[start..end]);
        }
        dev.write_at(boot.cluster_byte_offset(c), &buf)?;
    }
    Ok(())
}

fn write_tree<D: BlockDevice + ?Sized>(dev: &mut D, boot: &BootSector, l: &Laid, up: &Upcase) -> Result<()> {
    if l.is_dir {
        let content: Vec<u8> = l.children.iter().flat_map(|c| build_set(c, up)).collect();
        write_clusters(dev, boot, &l.clusters, &content)?;
        for c in &l.children {
            write_tree(dev, boot, c, up)?;
        }
    } else if let Some(data) = l.data {
        write_clusters(dev, boot, &l.clusters, data)?;
    }
    Ok(())
}

/// Formats the whole device as one exFAT volume and writes `tree` into its root.
pub fn format<D: BlockDevice + ?Sized>(dev: &mut D, opts: &MkfsOptions, tree: &[Node]) -> Result<BootSector> {
    let bs = opts.bytes_per_sector_shift;
    let ss = opts.sectors_per_cluster_shift;
    if !(9..=12).contains(&bs) || ss as u32 > 25 - bs as u32 {
        return Err(Error::Unsupported("invalid sector/cluster size".into()));
    }
    let bps = 1u64 << bs;
    let cs = bps << ss;
    let vol = dev.len() / bps;
    let fat_offset = opts.fat_offset.max(BOOT_REGION_SECTORS as u32 * 2) as u64;
    if vol <= fat_offset + 16 {
        return Err(Error::Unsupported("device too small".into()));
    }
    // Size the FAT for an upper bound of the cluster count, so it always suffices.
    let cc_upper = ((vol - fat_offset) >> ss).min(MAX_CLUSTER_COUNT as u64);
    let fat_len = ((cc_upper + 2) * 4).div_ceil(bps) + opts.fat_slack_sectors as u64;
    let mut heap = fat_offset + fat_len;
    if opts.heap_alignment > 1 {
        heap = heap.next_multiple_of(opts.heap_alignment as u64);
    }
    if heap >= vol {
        return Err(Error::Unsupported("device too small for the FAT".into()));
    }
    let cc = ((vol - heap) >> ss).min(MAX_CLUSTER_COUNT as u64) as u32;
    if cc < 4 {
        return Err(Error::Unsupported("device too small".into()));
    }

    let mut fat = vec![0u32; cc as usize + 2];
    fat[0] = FAT_MEDIA_DESCRIPTOR;
    fat[1] = FAT_END_OF_CHAIN;
    let mut al = Allocator { next: 2, last: cc as u64 + 1, fragment: opts.fragment, fat, bitmap: Bitmap::new_empty(cc) };

    let bitmap_len = Bitmap::bytes_needed(cc);
    let bitmap_clusters = al.take(bitmap_len.div_ceil(cs), true)?;
    let up_bytes = Upcase::ascii_table_bytes();
    let up = Upcase::parse(&up_bytes)?;
    let up_clusters = al.take((up_bytes.len() as u64).div_ceil(cs), true)?;
    let root_clusters = al.take(dir_clusters(tree, 3, cs), true)?;
    let laid = tree.iter().map(|n| layout(n, &mut al, cs)).collect::<Result<Vec<_>>>()?;

    let used = al.bitmap.count_set();
    let boot = BootSector {
        partition_offset: 0,
        volume_length: vol,
        fat_offset: fat_offset as u32,
        fat_length: fat_len as u32,
        cluster_heap_offset: heap as u32,
        cluster_count: cc,
        first_cluster_of_root: root_clusters[0],
        volume_serial: opts.volume_serial,
        fs_revision: 0x0100,
        volume_flags: 0,
        bytes_per_sector_shift: bs,
        sectors_per_cluster_shift: ss,
        number_of_fats: 1,
        drive_select: 0x80,
        percent_in_use: (used * 100 / cc as u64) as u8,
    };

    // Boot regions.
    let mut raw = vec![0u8; BOOT_REGION_SECTORS * bps as usize];
    for s in 1..=8 {
        let end = (s + 1) * bps as usize;
        raw[end - 4..end].copy_from_slice(&[0x00, 0x00, 0x55, 0xAA]);
    }
    let mut region = BootRegion { raw, boot: boot.clone() };
    region.sync();
    dev.write_at(0, &region.raw)?;
    dev.write_at(BOOT_REGION_SECTORS as u64 * bps, &region.raw)?;

    // FAT region (whole region, so stale data never survives).
    let mut fat_bytes = vec![0u8; (fat_len * bps) as usize];
    for (i, e) in al.fat.iter().enumerate() {
        put32(&mut fat_bytes, i * 4, *e);
    }
    dev.write_at(fat_offset * bps, &fat_bytes)?;

    // Root directory: bitmap, up-case, empty label, then the tree.
    let mut root = Vec::new();
    let mut e = [0u8; ENTRY_SIZE];
    e[0] = ET_BITMAP;
    put32(&mut e, 20, bitmap_clusters[0]);
    put64(&mut e, 24, bitmap_len);
    root.extend_from_slice(&e);
    let mut e = [0u8; ENTRY_SIZE];
    e[0] = ET_UPCASE;
    put32(&mut e, 4, table_checksum(&up_bytes));
    put32(&mut e, 20, up_clusters[0]);
    put64(&mut e, 24, up_bytes.len() as u64);
    root.extend_from_slice(&e);
    let mut e = [0u8; ENTRY_SIZE];
    e[0] = ET_LABEL;
    root.extend_from_slice(&e);
    for l in &laid {
        root.extend(build_set(l, &up));
    }
    write_clusters(dev, &boot, &root_clusters, &root)?;
    write_clusters(dev, &boot, &bitmap_clusters, &al.bitmap.bytes)?;
    write_clusters(dev, &boot, &up_clusters, &up_bytes)?;
    for l in &laid {
        write_tree(dev, &boot, l, &up)?;
    }
    dev.flush()?;
    Ok(boot)
}
