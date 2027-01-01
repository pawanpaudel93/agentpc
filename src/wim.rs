//! Windows' files, copied to a new disk by this computer. Windows Setup unpacks them itself, which
//! takes most of an install where its processor is emulated: over an hour, for a minute and a half
//! here. What is left for Windows PE to do is in `guests/windows/fill.cmd`.
//!
//! It takes what containers do (see `container`), and `wimlib-imagex` and `mkfs.ntfs`. Without
//! them Setup does it all.

use std::path::Path;

use anyhow::{Context, Result, ensure};

use crate::instance::Instance;

/// The programs it needs besides those, and the packages that have them in Debian and Ubuntu.
const PROGRAMS: [(&str, &str); 2] = [("wimlib-imagex", "wimtools"), ("mkfs.ntfs", "ntfs-3g")];

/// The edition whose product key the answer file has.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
const EDITION: &str = "Windows 11 Pro";

/// Why Windows' files can't be copied here, if they can't.
pub fn usable() -> Result<()> {
    crate::container::usable().map_err(anyhow::Error::msg)?;
    for (program, package) in PROGRAMS {
        ensure!(
            crate::qemu::which(program).is_some(),
            "there is no {program}; it is in the package {package} (apt)"
        );
    }
    Ok(())
}

/// Fill the blank disk of `inst` with the Windows in `iso`.
#[cfg(target_os = "linux")]
pub fn fill(inst: &Instance, iso: &Path) -> Result<()> {
    usable()?;
    std::thread::scope(|s| {
        // The mounts are this thread's own, so they are gone when it ends, however it does.
        s.spawn(|| linux::fill(inst, iso)).join()
    })
    .map_err(|_| anyhow::anyhow!("copying Windows' files failed"))?
}

#[cfg(not(target_os = "linux"))]
pub fn fill(_: &Instance, _: &Path) -> Result<()> {
    usable()
}

/// Where the biggest archive of Windows files is in a disc's image, and its size: `install.wim`, or
/// `install.esd`. The disc's file system isn't read, only where such an archive starts: a file is
/// in one piece on a disc that was written at once. Unpacking checks every file's checksum.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn archive_in(disc: &std::fs::File) -> Result<(u64, u64)> {
    use std::os::unix::fs::FileExt;
    /// What each file on a disc starts at a multiple of.
    const SECTOR: usize = 2048;
    /// An archive's header.
    const HEADER: usize = 208;
    let size = disc.metadata()?.len();
    let mut buffer = vec![0; 512 * SECTOR];
    let (mut at, mut found) = (0, None);
    while at + buffer.len() as u64 <= size {
        disc.read_exact_at(&mut buffer, at)?;
        let start = buffer
            .chunks(SECTOR)
            .position(|s| s.starts_with(b"MSWIM\0\0\0"));
        let Some(start) = start.map(|s| s * SECTOR) else {
            at += buffer.len() as u64;
            continue;
        };
        let header = &buffer[start..start + HEADER];
        // Its parts end with one of these: the list of its files, a description, checksums.
        let length = [48, 72, 124]
            .map(|part| {
                let bytes = crate::gpt::le64(header, part) & ((1 << 56) - 1);
                crate::gpt::le64(header, part + 8).saturating_add(bytes)
            })
            .into_iter()
            .max()
            .unwrap_or(0);
        at += start as u64;
        ensure!(
            length > HEADER as u64 && at.checked_add(length).is_some_and(|end| end <= size),
            "an archive on the disc is cut off"
        );
        found = found.max(Some((length, at)));
        at += length.next_multiple_of(SECTOR as u64);
    }
    let (length, at) = found.context("the disc has no Windows files")?;
    Ok((at, length))
}

#[cfg(target_os = "linux")]
mod linux {
    use std::process::{Command, Stdio};

    use super::*;
    use crate::container::linux::{Shown, attach, own_mounts};

    const ESP: [u8; 16] = [
        0x28, 0x73, 0x2a, 0xc1, 0x1f, 0xf8, 0xd2, 0x11, 0xba, 0x4b, 0, 0xa0, 0xc9, 0x3e, 0xc9, 0x3b,
    ];
    const RESERVED: [u8; 16] = [
        0x16, 0xe3, 0xc9, 0xe3, 0x5c, 0x0b, 0xb8, 0x4d, 0x81, 0x7d, 0xf9, 0x2d, 0xf0, 0x02, 0x15,
        0xae,
    ];
    const DATA: [u8; 16] = [
        0xa2, 0xa0, 0xd0, 0xeb, 0xe5, 0xb9, 0x33, 0x44, 0x87, 0xc0, 0x68, 0xb6, 0xb7, 0x26, 0x99,
        0xc7,
    ];

    pub fn fill(inst: &Instance, iso: &Path) -> Result<()> {
        own_mounts()?;
        let dir = inst.dir.join("fill");
        std::fs::create_dir_all(&dir)?;
        let quoted = |p: &Path| p.display().to_string().replace(',', ",,");
        let disk = format!(
            "driver=qcow2,node-name=disk,discard=unmap,file.driver=file,file.discard=unmap,\
             file.filename={}",
            quoted(&inst.disk())
        );
        // As the answer file has Setup do it.
        let windows = {
            let mut shown = Shown::new(&[&disk], "disk", &dir.join("disk"), true)?;
            let file = std::fs::File::options()
                .read(true)
                .write(true)
                .open(shown.path())?;
            let size = file.metadata()?.len();
            let parts = [(ESP, 128 << 20), (RESERVED, 128 << 20), (DATA, 0)];
            let last = crate::gpt::Gpt::create(&file, size, &parts)?;
            file.sync_all()?;
            drop(file);
            shown.end()?;
            last
        };
        let (at, length) = archive_in(&std::fs::File::open(iso)?)?;
        let archive = format!(
            "driver=raw,node-name=archive,read-only=on,offset={at},size={},file.driver=file,\
             file.read-only=on,file.filename={}",
            length.next_multiple_of(crate::gpt::SECTOR),
            quoted(iso)
        );
        let mut archive = Shown::new(&[&archive], "archive", &dir.join("archive"), false)?;
        let volume = format!(
            "driver=raw,node-name=volume,offset={},size={},file=disk",
            windows.start, windows.size
        );
        let mut volume = Shown::new(&[&disk, &volume], "volume", &dir.join("volume"), true)?;
        // Through a device, for its cache: Windows has 190,000 files.
        let device = attach(volume.path(), &[])?;
        let start = (windows.start / crate::gpt::SECTOR).to_string();
        run(Command::new("mkfs.ntfs")
            .args(["-F", "-Q", "-L", "Windows", "-s", "512", "-H", "255"])
            .args(["-S", "63", "-p", &start])
            .arg(&device.path))?;
        run(Command::new("wimlib-imagex")
            .arg("apply")
            .arg(archive.path())
            .arg(EDITION)
            .arg(&device.path))?;
        std::fs::File::open(&device.path)?.sync_all()?;
        drop(device);
        volume.end()?;
        archive.end()?;
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }

    fn run(cmd: &mut Command) -> Result<()> {
        let program = cmd.get_program().to_string_lossy().into_owned();
        let out = crate::container::linux::child_of_ours(cmd)
            .stdin(Stdio::null())
            .output()
            .with_context(|| format!("run {program}"))?;
        let said = String::from_utf8_lossy(&out.stderr);
        ensure!(out.status.success(), "{program}: {}", said.trim());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::FileExt;

    #[test]
    fn finds_the_biggest_archive_on_a_disc() {
        let path = std::env::temp_dir().join(format!("agentpc-disc-{}", std::process::id()));
        let disc = std::fs::File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .unwrap();
        std::fs::remove_file(&path).unwrap();
        disc.set_len(16 << 20).unwrap();
        assert!(archive_in(&disc).is_err());
        let put = |at: u64, end: u64| {
            let mut header = vec![0; 208];
            header[..8].copy_from_slice(b"MSWIM\0\0\0");
            // The checksums come last; the size of a part shares its number with some flags.
            header[124..132].copy_from_slice(&(100_u64 | 2 << 56).to_le_bytes());
            header[132..140].copy_from_slice(&(end - 100).to_le_bytes());
            disc.write_all_at(&header, at).unwrap();
        };
        put(2048 * 700, 3_000_001);
        // One in it isn't looked at.
        put(2048 * 800, 9_000_000);
        put(2048 * 3000, 5_000_000);
        assert_eq!(archive_in(&disc).unwrap(), (2048 * 3000, 5_000_000));
        put(2048 * 7000, 9_000_000);
        assert!(archive_in(&disc).is_err());
    }
}
