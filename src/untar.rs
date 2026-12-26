//! Unpacking the tar a Linux guest makes of a folder (`guest::pack_followed`), as `scp -r` would
//! copy it: only folders and plain files, written over what is there already. The guest is
//! untrusted, so nothing else it could send is made, a link above all, nor anything outside the
//! folder.

use std::io::Read;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail};

const BLOCK: usize = 512;
/// A path longer than this is not one a guest's file has.
const MAX_NAME: u64 = 64 << 10;

/// Write the folder in `tar` to `dest`, which is made if it isn't there.
pub fn unpack(tar: &mut impl Read, dest: &Path) -> Result<()> {
    let mut block = [0u8; BLOCK];
    let mut buf = vec![0u8; 256 << 10];
    let mut long_name: Option<Vec<u8>> = None;
    let mut modes: Vec<(PathBuf, u32)> = Vec::new();
    let mut last_parent = PathBuf::new();
    loop {
        tar.read_exact(&mut block).context("the copy ended early")?;
        if block.iter().all(|b| *b == 0) {
            break;
        }
        check_sum(&block)?;
        let size = number(&block[124..136])?;
        let kind = block[156];
        if kind == b'L' {
            // GNU tar's way to write a name longer than 100 bytes: as the content of an entry
            // before it.
            if size > MAX_NAME {
                bail!("the VM sent a file name of {size} bytes");
            }
            let mut name = vec![0; padded(size) as usize];
            tar.read_exact(&mut name).context("the copy ended early")?;
            name.truncate(size as usize);
            long_name = Some(until_nul(&name).to_vec());
            continue;
        }
        let name = long_name
            .take()
            .unwrap_or_else(|| until_nul(&block[..100]).to_vec());
        let path = dest.join(inside(&name)?);
        let mode = u32::try_from(number(&block[100..108])?)? & 0o777;
        match kind {
            b'5' => {
                // One its owner may not write or enter is made so once all is in it.
                if make_folder(&path, mode | 0o700)? && mode & 0o700 != 0o700 {
                    modes.push((path, mode));
                }
            }
            b'0' | 0 => {
                // Its folder came first, unless the guest is up to something.
                if let Some(parent) = path.parent()
                    && parent != last_parent
                {
                    make_folder(parent, 0o777)?;
                    last_parent = parent.to_path_buf();
                }
                let mut to = create(&path, mode)?;
                copy(tar, &mut to, size, &mut buf)
                    .and_then(|()| end_at(&to, size))
                    .with_context(|| format!("write {}", path.display()))?;
                let pad = (padded(size) - size) as usize;
                tar.read_exact(&mut block[..pad])
                    .context("the copy ended early")?;
            }
            // Devices and pipes, which have no content, are not for this computer.
            b'3' | b'4' | b'6' => {}
            _ => bail!(
                "{:?} in the VM is neither a file nor a folder",
                String::from_utf8_lossy(&name)
            ),
        }
    }
    // The end is padded; a sender whose pipe closes before it is done fails.
    while tar.read(&mut buf)? > 0 {}
    for (path, mode) in modes.iter().rev() {
        std::fs::metadata(path)
            .map(|m| std::fs::Permissions::from_mode(m.permissions().mode() & (mode | 0o7077)))
            .and_then(|p| std::fs::set_permissions(path, p))
            .with_context(|| format!("set the permissions of {}", path.display()))?;
    }
    Ok(())
}

/// Open the file at `path` for new content, to finish with `end_at`: in place if it is there, else
/// with `mode`, and always writable by its owner.
pub fn create(path: &Path, mode: u32) -> Result<std::fs::File> {
    std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        // ext4 writes a file emptied first to disk as soon as it is closed.
        .truncate(false)
        .mode(mode & 0o777 | 0o200)
        .open(path)
        .with_context(|| format!("write {}", path.display()))
}

/// Cut off what an older, longer file had after its new `size` bytes.
pub fn end_at(file: &std::fs::File, size: u64) -> Result<()> {
    let old = file.metadata()?;
    if old.is_file() && old.len() > size {
        file.set_len(size)?;
    }
    Ok(())
}

/// Whether it had to be made.
fn make_folder(path: &Path, mode: u32) -> Result<bool> {
    match std::fs::DirBuilder::new().mode(mode).create(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && path.is_dir() => Ok(false),
        Err(e) => Err(e).with_context(|| format!("create {}", path.display())),
    }
}

/// Read and write in turn, `size` bytes.
fn copy(from: &mut impl Read, to: &mut std::fs::File, size: u64, buf: &mut [u8]) -> Result<()> {
    let mut left = size;
    while left > 0 {
        let want = left.min(buf.len() as u64) as usize;
        let n = from.read(&mut buf[..want])?;
        if n == 0 {
            bail!("the copy ended early");
        }
        std::io::Write::write_all(to, &buf[..n])?;
        left -= n as u64;
    }
    Ok(())
}

/// `name` as a path below a folder; an error if it leads anywhere else.
fn inside(name: &[u8]) -> Result<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    let path = Path::new(std::ffi::OsStr::from_bytes(name));
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::CurDir => {}
            Component::Normal(c) => out.push(c),
            _ => bail!("the VM sent a path that leads out of the folder: {path:?}"),
        }
    }
    Ok(out)
}

fn padded(size: u64) -> u64 {
    size.next_multiple_of(BLOCK as u64)
}

fn until_nul(b: &[u8]) -> &[u8] {
    b.split(|b| *b == 0).next().unwrap_or_default()
}

/// A number of a tar header: octal text or, for a file of 8 GB and more, binary after a first
/// byte of 0x80.
fn number(field: &[u8]) -> Result<u64> {
    if field[0] == 0x80 {
        let (high, low) = field[1..].split_at(field.len() - 9);
        if high.iter().any(|b| *b != 0) {
            bail!("a file in the VM is impossibly big");
        }
        return Ok(u64::from_be_bytes(low.try_into()?));
    }
    let text = std::str::from_utf8(until_nul(field)).unwrap_or("?").trim();
    if text.is_empty() {
        return Ok(0);
    }
    u64::from_str_radix(text, 8).context("the VM's reply is not a tar")
}

fn check_sum(block: &[u8; BLOCK]) -> Result<()> {
    let sum: u64 = block
        .iter()
        .enumerate()
        .map(|(i, b)| u64::from(if (148..156).contains(&i) { b' ' } else { *b }))
        .sum();
    if number(&block[148..156])? != sum {
        bail!("the VM's reply is not a tar");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &[u8], kind: u8, mode: u32, body: &[u8]) -> Vec<u8> {
        let mut h = [0u8; BLOCK];
        h[..name.len()].copy_from_slice(name);
        h[100..107].copy_from_slice(format!("{mode:07o}").as_bytes());
        h[124..135].copy_from_slice(format!("{:011o}", body.len()).as_bytes());
        h[156] = kind;
        h[148..156].fill(b' ');
        let sum: u32 = h.iter().map(|b| u32::from(*b)).sum();
        h[148..155].copy_from_slice(format!("{sum:06o}\0").as_bytes());
        let mut out = h.to_vec();
        out.extend(body);
        out.resize(out.len().next_multiple_of(BLOCK), 0);
        out
    }

    fn folder(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("agentpc-untar-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn end(mut t: Vec<u8>) -> Vec<u8> {
        t.resize(t.len() + 2 * BLOCK, 0);
        t
    }

    #[test]
    fn a_vm_cannot_write_outside_the_folder_or_make_a_link() {
        let dir = folder("out");
        let dest = dir.join("dest");
        for (bad, kind) in [
            (&b"../evil"[..], b'0'),
            (b"a/../../evil", b'0'),
            (b"/tmp/agentpc-evil", b'0'),
            (b"..", b'5'),
            (b"link", b'2'),
            (b"hard", b'1'),
        ] {
            let tar = end([entry(b"./", b'5', 0o755, b""), entry(bad, kind, 0o644, b"")].concat());
            assert!(unpack(&mut &tar[..], &dest).is_err(), "{bad:?}");
            assert_eq!(std::fs::read_dir(&dest).unwrap().count(), 0, "{bad:?}");
            assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1, "{bad:?}");
        }
        let mut long = entry(b"././@LongLink", b'L', 0, b"");
        long[124..135].copy_from_slice(b"77777777777");
        assert!(unpack(&mut &long[..], &dest).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn what_is_no_file_or_folder_is_left_out_like_scp_does() {
        let dir = folder("kinds");
        let tar = end([
            entry(b"./", b'5', 0o755, b""),
            entry(b"./null", b'3', 0o666, b""),
            entry(b"./disk", b'4', 0o660, b""),
            entry(b"./queue", b'6', 0o644, b""),
            entry(b"./after", b'0', 0o644, b"here"),
        ]
        .concat());
        unpack(&mut &tar[..], &dir).unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("after")).unwrap(), "here");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_tar_that_is_cut_short_is_an_error() {
        let dir = folder("cut");
        let tar = end([
            entry(b"./", b'5', 0o755, b""),
            entry(b"./f", b'0', 0o644, &[7; 700]),
        ]
        .concat());
        unpack(&mut &tar[..], &dir).unwrap();
        assert_eq!(std::fs::read(dir.join("f")).unwrap(), [7; 700]);
        for cut in [0, 100, 512, 1000, 1100, 1700, 2048] {
            assert!(unpack(&mut &tar[..cut], &dir).is_err(), "{cut}");
        }
        assert!(unpack(&mut &[b'x'; 2048][..], &dir).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_file_that_is_there_is_written_in_place() {
        let dir = folder("over");
        let set = |p: &str, mode| {
            std::fs::set_permissions(dir.join(p), std::fs::Permissions::from_mode(mode)).unwrap();
        };
        let mode = |p: &str| dir.join(p).metadata().unwrap().permissions().mode() & 0o777;
        std::fs::write(dir.join("f"), "long old text").unwrap();
        std::fs::write(dir.join("mine"), "kept").unwrap();
        set("f", 0o600);
        let inode = |p: &str| std::os::unix::fs::MetadataExt::ino(&dir.join(p).metadata().unwrap());
        let before = inode("f");
        let tar = end([
            entry(b"./", b'5', 0o700, b""),
            entry(b"./f", b'0', 0o755, b"new"),
            entry(b"./x", b'0', 0o444, b""),
            entry(b"./fixed/", b'5', 0o500, b""),
            entry(b"./fixed/in", b'0', 0o600, b"in"),
        ]
        .concat());
        unpack(&mut &tar[..], &dir).unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("f")).unwrap(), "new");
        assert_eq!(std::fs::read_to_string(dir.join("mine")).unwrap(), "kept");
        assert_eq!(std::fs::read_to_string(dir.join("fixed/in")).unwrap(), "in");
        // Like scp: what was there keeps its permissions, and new files can be written.
        assert_eq!((inode("f"), mode("f")), (before, 0o600));
        assert_eq!((mode("x") & 0o700, mode("fixed")), (0o600, 0o500));
        set("fixed", 0o700);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn sizes_are_octal_or_binary() {
        assert_eq!(number(b"00000001750\0").unwrap(), 1000);
        assert_eq!(number(b"   1750 \0\0\0\0").unwrap(), 1000);
        assert_eq!(number(b"\x80\0\0\0\0\0\0\x02\0\0\0\0").unwrap(), 8 << 30);
        assert!(number(b"\x80\0\x01\0\0\0\0\x02\0\0\0\0").is_err());
        assert!(number(b"12z\0").is_err());
    }
}
