//! The one kind of qcow2 file agentpc makes itself: an empty disk on top of another one, which
//! is what a new VM starts from. It is four small tables, and `qemu-img create` takes longer to
//! start than they take to write.

use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use anyhow::{Context, Result, bail};

const CLUSTER_BITS: u32 = 16;
const CLUSTER: u64 = 1 << CLUSTER_BITS;
/// What one entry of the first table covers: a cluster of 8-byte entries, a cluster each.
const L1_COVERS: u64 = CLUSTER / 8 * CLUSTER;

/// The size of the disk in the qcow2 file `path`.
pub fn virtual_size(path: &Path) -> Result<u64> {
    use std::io::Read;
    // Magic, version, backing file (offset, size), cluster bits, size.
    let mut header = [0; 32];
    std::fs::File::open(path)
        .and_then(|mut f| f.read_exact(&mut header))
        .with_context(|| format!("read {}", path.display()))?;
    if &header[..4] != b"QFI\xfb" {
        bail!("{} is not a qcow2 file", path.display());
    }
    Ok(u64::from_be_bytes(header[24..].try_into()?))
}

/// Make `disk` an empty qcow2 disk on top of the qcow2 disk `backing`, a path relative to
/// `disk`'s directory: the file `qemu-img create -f qcow2 -b <backing> -F qcow2` makes.
pub fn create_overlay(disk: &Path, backing: &Path) -> Result<()> {
    let dir = disk.parent().context("a disk needs a directory")?;
    let size = virtual_size(&dir.join(backing))?;
    let tables = overlay(size, backing.as_os_str().as_bytes())?;
    // Never over a file that is there: it may be a disk in use.
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(disk)
        .and_then(|f| fill(f, disk, &tables))
        .with_context(|| format!("write {}", disk.display()))
}

/// Write `bytes` to `file`, just made at `path`; if that fails (a full volume), leave no half of it.
fn fill(mut file: std::fs::File, path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    file.write_all(bytes).inspect_err(|_| {
        let _ = std::fs::remove_file(path);
    })
}

/// The bytes of such a file: header, reference count table, reference counts, first table.
fn overlay(size: u64, backing: &[u8]) -> Result<Vec<u8>> {
    const HEADER: usize = 104;
    // Backing format, `qcow2`, padded to 8 bytes; then the end of the extensions.
    const EXTENSIONS: usize = 8 + 8 + 8;
    let name_at = HEADER + EXTENSIONS;
    // QEMU's own limit.
    if backing.is_empty() || backing.len() > 1023 {
        bail!("a disk can't be based on a file with such a name");
    }
    let l1_entries = size.div_ceil(L1_COVERS);
    let clusters = 3 + (l1_entries * 8).div_ceil(CLUSTER);
    // One cluster of 2-byte counts is enough for the tables of any disk of a petabyte.
    if clusters > CLUSTER / 2 {
        bail!("a disk of {size} bytes is too big");
    }
    let mut out = vec![0u8; (3 * CLUSTER + l1_entries * 8) as usize];
    let mut put = |at: usize, bytes: &[u8]| out[at..at + bytes.len()].copy_from_slice(bytes);
    put(0, b"QFI\xfb");
    put(4, &3u32.to_be_bytes()); // version
    put(8, &(name_at as u64).to_be_bytes());
    put(16, &(backing.len() as u32).to_be_bytes());
    put(20, &CLUSTER_BITS.to_be_bytes());
    put(24, &size.to_be_bytes());
    put(36, &(l1_entries as u32).to_be_bytes());
    put(40, &(3 * CLUSTER).to_be_bytes()); // first table
    put(48, &CLUSTER.to_be_bytes()); // reference count table
    put(56, &1u32.to_be_bytes()); // its clusters
    put(96, &4u32.to_be_bytes()); // 2^4 bits a count
    put(100, &(HEADER as u32).to_be_bytes());
    put(HEADER, &0xe279_2acau32.to_be_bytes());
    put(HEADER + 4, &5u32.to_be_bytes());
    put(HEADER + 8, b"qcow2");
    put(name_at, backing);
    put(CLUSTER as usize, &(2 * CLUSTER).to_be_bytes());
    for i in 0..clusters as usize {
        put(2 * CLUSTER as usize + 2 * i, &1u16.to_be_bytes());
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn qemu_img(dir: &Path, args: &[&str]) -> Option<String> {
        let out = Command::new("qemu-img")
            .args(args)
            .current_dir(dir)
            .output()
            .ok()?;
        assert!(
            out.status.success(),
            "qemu-img {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        Some(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    fn dir(label: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("agentpc-{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("vm")).unwrap();
        dir
    }

    #[test]
    fn a_disk_is_never_written_over_or_based_on_what_is_no_disk() {
        let dir = dir("overlay-refuse");
        let disk = dir.join("vm/disk.qcow2");
        std::fs::write(dir.join("base.qcow2"), [0; 64]).unwrap();
        let e = create_overlay(&disk, Path::new("../base.qcow2")).unwrap_err();
        assert!(format!("{e:#}").contains("not a qcow2 file"), "{e:#}");
        assert!(create_overlay(&disk, Path::new("../gone.qcow2")).is_err());
        assert!(!disk.exists());
        std::fs::write(dir.join("base.qcow2"), overlay(1 << 30, b"x").unwrap()).unwrap();
        std::fs::write(&disk, "in use").unwrap();
        assert!(create_overlay(&disk, Path::new("../base.qcow2")).is_err());
        assert_eq!(std::fs::read(&disk).unwrap(), b"in use");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_disk_that_could_not_be_written_is_not_left() {
        let dir = dir("overlay-half");
        let disk = dir.join("vm/disk.qcow2");
        std::fs::write(&disk, "").unwrap();
        // Open for reading only, so that writing fails.
        assert!(fill(std::fs::File::open(&disk).unwrap(), &disk, b"QFI").is_err());
        assert!(!disk.exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Against QEMU's own tool, where it is installed (as in CI).
    #[test]
    fn qemu_takes_it_for_its_own() {
        let dir = dir("overlay");
        for mb in [1, 512, 513, 20 << 10, 64 << 10, 5 << 20] {
            let size = &format!("{mb}M");
            let end = &(((mb as u64) << 20) - 65536).to_string();
            let _ = std::fs::remove_dir_all(dir.join("vm"));
            std::fs::create_dir_all(dir.join("vm")).unwrap();
            let base = ["create", "-q", "-f", "qcow2", "base.qcow2", size];
            if qemu_img(&dir, &base).is_none() {
                eprintln!("no qemu-img; skipped");
                return;
            }
            qemu_img(
                &dir,
                &[
                    "bench",
                    "-w",
                    "-c",
                    "4",
                    "-s",
                    "4096",
                    "--pattern",
                    "7",
                    "-f",
                    "qcow2",
                    "base.qcow2",
                ],
            );
            create_overlay(&dir.join("vm/ours.qcow2"), Path::new("../base.qcow2")).unwrap();
            qemu_img(
                &dir.join("vm"),
                &[
                    "create",
                    "-q",
                    "-f",
                    "qcow2",
                    "-b",
                    "../base.qcow2",
                    "-F",
                    "qcow2",
                    "theirs.qcow2",
                ],
            );
            let info = |file: &str| {
                let mut v: serde_json::Value = serde_json::from_str(
                    &qemu_img(&dir, &["info", "--output=json", file]).unwrap(),
                )
                .unwrap();
                for unlike in ["filename", "actual-size", "children"] {
                    v.as_object_mut().unwrap().remove(unlike);
                }
                v
            };
            assert_eq!(info("vm/ours.qcow2"), info("vm/theirs.qcow2"), "{size}");
            for round in 0..2 {
                qemu_img(&dir, &["check", "vm/ours.qcow2"]);
                let same = ["compare", "vm/ours.qcow2", "vm/theirs.qcow2"];
                assert!(
                    qemu_img(&dir, &same).unwrap().contains("identical"),
                    "{size}"
                );
                if round == 0 {
                    // Written to, as by a guest: what the first and the last table entry cover.
                    for file in ["vm/ours.qcow2", "vm/theirs.qcow2"] {
                        for at in ["0", end] {
                            qemu_img(
                                &dir,
                                &[
                                    "bench",
                                    "-w",
                                    "-c",
                                    "8",
                                    "-s",
                                    "8192",
                                    "--pattern",
                                    "9",
                                    "-o",
                                    at,
                                    "-f",
                                    "qcow2",
                                    file,
                                ],
                            );
                        }
                    }
                }
            }
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
