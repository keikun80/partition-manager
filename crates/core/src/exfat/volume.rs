//! An opened exFAT volume: boot region, FAT, bitmap and up-case table in memory.

use super::bitmap::Bitmap;
use super::boot::{BootRegion, BootSector};
use super::dir::{Allocation, DirItem, EntrySet, parse_directory};
use super::fat::Fat;
use super::upcase::Upcase;
use crate::device::BlockDevice;
use crate::error::corrupt;
use crate::{Error, Result};

pub struct Volume<D: BlockDevice> {
    pub dev: D,
    pub boot_region: BootRegion,
    pub fat: Fat,
    pub bitmap: Bitmap,
    pub bitmap_alloc: Allocation,
    pub upcase: Upcase,
    pub upcase_alloc: Allocation,
    pub upcase_checksum: u32,
    pub root_clusters: Vec<u32>,
}

/// Clusters of an allocation. For FAT chains this is the whole chain, which may
/// differ in length from what DataLength implies (callers check that).
pub fn allocation_clusters(fat: &Fat, boot: &BootSector, a: &Allocation) -> Result<Vec<u32>> {
    if a.data_length == 0 {
        return Ok(Vec::new());
    }
    if a.first_cluster == 0 {
        return corrupt(format!("allocation of {} bytes has FirstCluster 0", a.data_length));
    }
    if a.no_fat_chain {
        let n = a.data_length.div_ceil(boot.cluster_size());
        let last = a.first_cluster as u64 + n - 1;
        if !boot.is_valid_cluster(a.first_cluster) || last > boot.cluster_count as u64 + 1 {
            return corrupt(format!(
                "contiguous allocation {}..={last} is outside the cluster heap",
                a.first_cluster
            ));
        }
        Ok((a.first_cluster..=last as u32).collect())
    } else {
        fat.chain(a.first_cluster)
    }
}

/// Reads clusters in order, merging physically contiguous runs into single reads.
pub fn read_clusters<D: BlockDevice + ?Sized>(dev: &mut D, boot: &BootSector, clusters: &[u32]) -> Result<Vec<u8>> {
    let cs = boot.cluster_size() as usize;
    let mut out = vec![0u8; clusters.len() * cs];
    let mut i = 0;
    while i < clusters.len() {
        let mut j = i + 1;
        while j < clusters.len() && clusters[j] == clusters[j - 1] + 1 {
            j += 1;
        }
        dev.read_at(boot.cluster_byte_offset(clusters[i]), &mut out[i * cs..j * cs])?;
        i = j;
    }
    Ok(out)
}

fn read_allocation<D: BlockDevice + ?Sized>(dev: &mut D, boot: &BootSector, fat: &Fat, a: &Allocation) -> Result<Vec<u8>> {
    let mut clusters = allocation_clusters(fat, boot, a)?;
    let n = a.data_length.div_ceil(boot.cluster_size()) as usize;
    if clusters.len() < n {
        return corrupt(format!(
            "allocation at cluster {} has {} clusters, {n} needed",
            a.first_cluster,
            clusters.len()
        ));
    }
    clusters.truncate(n);
    let mut data = read_clusters(dev, boot, &clusters)?;
    data.truncate(a.data_length as usize);
    Ok(data)
}

impl<D: BlockDevice> Volume<D> {
    pub fn open(mut dev: D) -> Result<Self> {
        let boot_region = BootRegion::read_main(&mut dev)?;
        if !boot_region.checksum_ok() {
            return corrupt("main boot region checksum mismatch");
        }
        let boot = boot_region.boot.clone();
        boot.validate()?;
        if dev.len() < boot.volume_bytes() {
            return corrupt(format!(
                "device ({} bytes) is smaller than the volume ({} bytes)",
                dev.len(),
                boot.volume_bytes()
            ));
        }
        let fat = Fat::read(&mut dev, &boot)?;
        let root_clusters = fat.chain(boot.first_cluster_of_root)?;
        let root = read_clusters(&mut dev, &boot, &root_clusters)?;
        let items = parse_directory(&root)?;

        let active = boot.active_fat();
        let bitmap_alloc = items
            .iter()
            .find_map(|it| match it {
                DirItem::Bitmap { alloc, flags } if flags & 1 == active => Some(alloc.clone()),
                _ => None,
            })
            .ok_or_else(|| Error::Corrupt("root directory has no allocation bitmap entry".into()))?;
        let (upcase_alloc, upcase_checksum) = items
            .iter()
            .find_map(|it| match it {
                DirItem::Upcase { alloc, table_checksum } => Some((alloc.clone(), *table_checksum)),
                _ => None,
            })
            .ok_or_else(|| Error::Corrupt("root directory has no up-case table entry".into()))?;

        let bitmap_bytes = read_allocation(&mut dev, &boot, &fat, &bitmap_alloc)?;
        let bitmap = Bitmap::from_bytes(bitmap_bytes, boot.cluster_count)?;
        let upcase_bytes = read_allocation(&mut dev, &boot, &fat, &upcase_alloc)?;
        let upcase = Upcase::parse(&upcase_bytes)?;

        Ok(Self { dev, boot_region, fat, bitmap, bitmap_alloc, upcase, upcase_alloc, upcase_checksum, root_clusters })
    }

    pub fn into_device(self) -> D {
        self.dev
    }

    pub fn boot(&self) -> &BootSector {
        &self.boot_region.boot
    }

    pub fn cluster_size(&self) -> u64 {
        self.boot().cluster_size()
    }

    pub fn allocation_clusters(&self, a: &Allocation) -> Result<Vec<u32>> {
        allocation_clusters(&self.fat, self.boot(), a)
    }

    pub fn read_clusters(&mut self, clusters: &[u32]) -> Result<Vec<u8>> {
        read_clusters(&mut self.dev, &self.boot_region.boot, clusters)
    }

    /// Reads exactly DataLength bytes of an allocation.
    pub fn read_allocation(&mut self, a: &Allocation) -> Result<Vec<u8>> {
        read_allocation(&mut self.dev, &self.boot_region.boot, &self.fat, a)
    }

    pub fn root_items(&mut self) -> Result<Vec<DirItem>> {
        let clusters = self.root_clusters.clone();
        parse_directory(&self.read_clusters(&clusters)?)
    }

    fn dir_items(&mut self, dir: Option<&EntrySet>) -> Result<Vec<DirItem>> {
        match dir {
            None => self.root_items(),
            Some(set) => {
                let stream = set.stream.clone().unwrap();
                parse_directory(&self.read_allocation(&stream)?)
            }
        }
    }

    fn names_equal(&self, a: &[u16], b: &[u16]) -> bool {
        a.len() == b.len() && a.iter().zip(b).all(|(&x, &y)| self.upcase.to_upper(x) == self.upcase.to_upper(y))
    }

    /// Looks up a `/`-separated path (case-insensitive). `""` or `"/"` is the root
    /// and returns `None`.
    pub fn lookup(&mut self, path: &str) -> Result<Option<EntrySet>> {
        let mut cur: Option<EntrySet> = None;
        for part in path.split(['/', '\\']).filter(|p| !p.is_empty()) {
            if let Some(c) = &cur
                && !c.is_dir()
            {
                return Err(Error::Corrupt(format!("{} is not a directory", c.name)));
            }
            let want: Vec<u16> = part.encode_utf16().collect();
            let found = self.dir_items(cur.as_ref())?.into_iter().find_map(|it| match it {
                DirItem::Set(s) if s.is_file_entry() && self.names_equal(&s.name_utf16, &want) => Some(s),
                _ => None,
            });
            match found {
                Some(s) => cur = Some(s),
                None => {
                    return Err(Error::Io(std::io::Error::new(
                        std::io::ErrorKind::NotFound,
                        format!("{path}: not found"),
                    )));
                }
            }
        }
        Ok(cur)
    }

    /// Lists the file/directory entries of a directory.
    pub fn list(&mut self, path: &str) -> Result<Vec<EntrySet>> {
        let dir = self.lookup(path)?;
        if let Some(d) = &dir
            && !d.is_dir()
        {
            return corrupt(format!("{path} is not a directory"));
        }
        Ok(self
            .dir_items(dir.as_ref())?
            .into_iter()
            .filter_map(|it| match it {
                DirItem::Set(s) if s.is_file_entry() => Some(s),
                _ => None,
            })
            .collect())
    }

    /// Reads a file's contents (bytes past ValidDataLength read as zero).
    pub fn read_file(&mut self, path: &str) -> Result<Vec<u8>> {
        let set = self
            .lookup(path)?
            .ok_or_else(|| Error::Corrupt("the root is not a file".into()))?;
        if set.is_dir() {
            return corrupt(format!("{path} is a directory"));
        }
        let stream = set.stream.clone().unwrap();
        let mut data = self.read_allocation(&stream)?;
        let valid = (set.valid_data_length as usize).min(data.len());
        data[valid..].fill(0);
        Ok(data)
    }
}
