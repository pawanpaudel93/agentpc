//! GUID partition tables, as this computer changes them on a guest's disk.
#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

use std::os::unix::fs::FileExt;

use anyhow::{Context, Result, ensure};

/// A GUID partition table's entry, as far as it matters here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Partition {
    /// Its place in the table.
    pub index: usize,
    pub start: u64,
    pub size: u64,
}

pub const SECTOR: u64 = 512;

pub fn le32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

pub fn le64(b: &[u8], at: usize) -> u64 {
    u64::from(le32(b, at)) | u64::from(le32(b, at + 4)) << 32
}

/// A disk's GUID partition table: its header and entries.
pub struct Gpt {
    pub header: Vec<u8>,
    pub entries: Vec<u8>,
}

impl Gpt {
    /// Partition a blank `disk` of `size` bytes: partitions of these types and sizes, the last of
    /// which takes what is left.
    pub fn create(disk: &std::fs::File, size: u64, parts: &[([u8; 16], u64)]) -> Result<Partition> {
        const ENTRY: usize = 128;
        let mut ids = vec![0; 16 * (parts.len() + 1)];
        std::io::Read::read_exact(&mut std::fs::File::open("/dev/urandom")?, &mut ids)?;
        // As every random UUID says that it is one.
        for id in ids.chunks_mut(16) {
            id[7] = id[7] & 0x0f | 0x40;
            id[8] = id[8] & 0x3f | 0x80;
        }
        let mut header = vec![0; SECTOR as usize];
        header[..8].copy_from_slice(b"EFI PART");
        header[56..72].copy_from_slice(&ids[..16]);
        // Its version, its size, and the number and size of the entries.
        for (at, n) in [(8, 0x1_0000_u32), (12, 92), (80, 128), (84, ENTRY as u32)] {
            header[at..at + 4].copy_from_slice(&n.to_le_bytes());
        }
        // Where it is, the first sector for partitions, and where the entries are.
        for (at, n) in [(24, 1_u64), (40, 34), (72, 2)] {
            header[at..at + 8].copy_from_slice(&n.to_le_bytes());
        }
        let mut entries = vec![0; 128 * ENTRY];
        let mut start = 1 << 20;
        for (i, (kind, size)) in parts.iter().enumerate() {
            let e = &mut entries[i * ENTRY..(i + 1) * ENTRY];
            e[..16].copy_from_slice(kind);
            e[16..32].copy_from_slice(&ids[16 * (i + 1)..16 * (i + 2)]);
            e[32..40].copy_from_slice(&(start / SECTOR).to_le_bytes());
            // One that takes the rest has a sector until then.
            start += (*size).max(SECTOR);
            e[40..48].copy_from_slice(&(start / SECTOR - 1).to_le_bytes());
        }
        // What tools that only know older partition tables see: one partition of a type they don't.
        let mut old = [0; SECTOR as usize];
        old[446..462].copy_from_slice(&[0, 0, 2, 0, 0xee, 255, 255, 255, 1, 0, 0, 0, 0, 0, 0, 0]);
        let rest = u32::try_from(size / SECTOR - 1).unwrap_or(u32::MAX);
        old[458..462].copy_from_slice(&rest.to_le_bytes());
        old[510..].copy_from_slice(&[0x55, 0xaa]);
        disk.write_all_at(&old, 0)?;
        let mut table = Self { header, entries };
        let last = *table.partitions().last().context("no partition")?;
        table.grow(disk, last, size)
    }

    pub fn read(disk: &std::fs::File) -> Result<Self> {
        let mut header = vec![0; SECTOR as usize];
        disk.read_exact_at(&mut header, SECTOR)
            .context("read the disk's partition table")?;
        ensure!(
            &header[..8] == b"EFI PART",
            "the disk has no GUID partition table"
        );
        let size = le32(&header, 80) as usize * le32(&header, 84) as usize;
        ensure!(
            le32(&header, 84) >= 128 && (128..=1 << 20).contains(&size),
            "the disk's partition table is damaged"
        );
        let mut entries = vec![0; size];
        disk.read_exact_at(&mut entries, le64(&header, 72) * SECTOR)
            .context("read the disk's partition table")?;
        Ok(Self { header, entries })
    }

    pub fn partitions(&self) -> Vec<Partition> {
        self.entries
            .chunks(le32(&self.header, 84) as usize)
            .enumerate()
            .filter(|(_, e)| e.len() >= 48 && e[..16] != [0; 16])
            .filter_map(|(index, e)| {
                let (first, last) = (le64(e, 32), le64(e, 40));
                Some(Partition {
                    index,
                    start: first.checked_mul(SECTOR)?,
                    size: (last.checked_sub(first)? + 1).checked_mul(SECTOR)?,
                })
            })
            .collect()
    }

    /// Let the partition `p` end where a disk of `size` bytes does, as cloud images do at their
    /// first boot. Returns it with its new size.
    pub fn grow(&mut self, disk: &std::fs::File, p: Partition, size: u64) -> Result<Partition> {
        let sectors = size / SECTOR;
        let table = (self.entries.len() as u64).div_ceil(SECTOR);
        let last = sectors - table - 2;
        // A whole number of the file system's blocks.
        let end = (last + 1) / 8 * 8 - 1;
        let at = p.index * le32(&self.header, 84) as usize;
        self.entries[at + 40..at + 48].copy_from_slice(&end.to_le_bytes());
        self.header[32..40].copy_from_slice(&(sectors - 1).to_le_bytes());
        self.header[48..56].copy_from_slice(&last.to_le_bytes());
        let sum = crc32(&self.entries);
        self.header[88..92].copy_from_slice(&sum.to_le_bytes());
        let seal = |header: &mut [u8]| {
            header[16..20].fill(0);
            let sum = crc32(&header[..le32(header, 12).min(512) as usize]);
            header[16..20].copy_from_slice(&sum.to_le_bytes());
        };
        // The copy at the end of the disk names itself and the first one the other way round.
        let mut copy = self.header.clone();
        copy[24..32].copy_from_slice(&(sectors - 1).to_le_bytes());
        copy[32..40].copy_from_slice(&1u64.to_le_bytes());
        copy[72..80].copy_from_slice(&(sectors - 1 - table).to_le_bytes());
        seal(&mut copy);
        seal(&mut self.header);
        disk.write_all_at(&self.entries, (sectors - 1 - table) * SECTOR)?;
        disk.write_all_at(&copy, (sectors - 1) * SECTOR)?;
        disk.write_all_at(&self.entries, le64(&self.header, 72) * SECTOR)?;
        disk.write_all_at(&self.header, SECTOR)?;
        Ok(Partition {
            size: (end + 1) * SECTOR - p.start,
            ..p
        })
    }
}

pub fn crc32(data: &[u8]) -> u32 {
    !data.iter().fold(!0, |sum, b| {
        (0..8).fold(sum ^ u32::from(*b), |s, _| {
            s >> 1 ^ if s & 1 == 1 { 0xedb8_8320 } else { 0 }
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checksums_like_everyone_else() {
        assert_eq!(crc32(b"123456789"), 0xcbf4_3926);
    }

    #[test]
    fn partitions_a_blank_disk() {
        let path = std::env::temp_dir().join(format!("agentpc-gpt-{}", std::process::id()));
        let disk = std::fs::File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .unwrap();
        std::fs::remove_file(&path).unwrap();
        disk.set_len(64 << 20).unwrap();
        let last = Gpt::create(&disk, 64 << 20, &[([1; 16], 8 << 20), ([2; 16], 0)]).unwrap();
        let found = Gpt::read(&disk).unwrap().partitions();
        assert_eq!((found[0].start, found[0].size), (1 << 20, 8 << 20));
        assert_eq!((found[1], found[1].start), (last, 9 << 20));
        assert_eq!(found.len(), 2);
        assert!(last.start + last.size <= (64 << 20) - 33 * SECTOR);
        let mut old = [0; 512];
        disk.read_exact_at(&mut old, 0).unwrap();
        assert_eq!((old[450], &old[510..]), (0xee, &[0x55, 0xaa][..]));
    }
}
