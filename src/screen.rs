//! Screenshots. QEMU can write a PNG itself, but does so on the thread that also serves the
//! guest's disk, network and screen, which all stand still meanwhile (a quarter of a second for
//! a busy desktop). So it only copies the pixels out, and the PNG is made here.

use std::borrow::Cow;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde_json::json;

use crate::instance::Instance;
use crate::qemu::Qmp;

/// The VM's screen as a PNG.
pub fn screenshot(inst: &Instance) -> Result<Vec<u8>> {
    if !inst.running() {
        bail!("{} is not running", inst.name);
    }
    let mut q = Qmp::connect(inst)?;
    if inst.os.in_vz() || crate::container::runs(inst) {
        return dump(&mut q, &Target::file(&inst.dir), "png");
    }
    // Memory QEMU opens by this process's name for it saves writing the pixels to a disk. Where
    // it may not (a sandboxed QEMU), a file does.
    let pixels = match Target::memory().map(|m| dump(&mut q, &m, "ppm")) {
        Some(Ok(pixels)) => pixels,
        // QEMU didn't answer; it won't the second time.
        Some(Err(e)) if !format!("{e:#}").contains("screen") => return Err(e),
        _ => dump(&mut q, &Target::file(&inst.dir), "ppm")?,
    };
    let (width, height, rgb) = parse_ppm(&pixels).context("QEMU's screenshot is not a PPM")?;
    encode_png(width, height, &rgb)
}

fn dump(q: &mut Qmp, to: &Target, format: &str) -> Result<Vec<u8>> {
    q.execute(
        "screendump",
        Some(json!({"filename": to.path().to_string_lossy(), "format": format})),
    )?;
    let data = std::fs::read(to.path()).context("read screenshot")?;
    if data.is_empty() {
        bail!("QEMU wrote no screenshot");
    }
    Ok(data)
}

/// Where QEMU puts a screenshot for us to read once.
enum Target {
    /// A file with no name of its own, gone when closed.
    #[cfg(target_os = "linux")]
    Memory(std::fs::File),
    /// Removed when dropped.
    File(PathBuf),
}

impl Target {
    #[cfg(target_os = "linux")]
    fn memory() -> Option<Self> {
        use std::os::fd::FromRawFd;
        // SAFETY: memfd_create(2) with a valid name; the descriptor it returns is ours alone.
        let fd = unsafe { libc::memfd_create(c"agentpc-screen".as_ptr(), libc::MFD_CLOEXEC) };
        // SAFETY: as above.
        (fd >= 0).then(|| Target::Memory(unsafe { std::fs::File::from_raw_fd(fd) }))
    }

    #[cfg(not(target_os = "linux"))]
    fn memory() -> Option<Self> {
        None
    }

    /// In `dir`, with a name of its own: parallel screenshots of one VM must not read each
    /// other's half-written ones.
    fn file(dir: &Path) -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(0);
        Target::File(dir.join(format!(
            ".screenshot-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        )))
    }

    fn path(&self) -> PathBuf {
        match self {
            #[cfg(target_os = "linux")]
            Target::Memory(f) => {
                use std::os::fd::AsRawFd;
                format!("/proc/{}/fd/{}", std::process::id(), f.as_raw_fd()).into()
            }
            Target::File(path) => path.clone(),
        }
    }
}

impl Drop for Target {
    fn drop(&mut self) {
        #[cfg_attr(not(target_os = "linux"), allow(irrefutable_let_patterns))]
        if let Target::File(path) = self {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Width, height and pixels (3 bytes each) of a binary PPM as QEMU writes it: some versions fill
/// each row up to a multiple of 4 bytes, which the format does not have.
fn parse_ppm(data: &[u8]) -> Option<(u32, u32, Cow<'_, [u8]>)> {
    let mut rest = data.strip_prefix(b"P6")?;
    let mut number = || {
        let from = rest.iter().position(|b| !b.is_ascii_whitespace())?;
        let len = rest[from..]
            .iter()
            .position(|b| !b.is_ascii_digit())
            .filter(|len| (1..=9).contains(len))?;
        let n: u32 = std::str::from_utf8(&rest[from..from + len])
            .ok()?
            .parse()
            .ok()?;
        rest = &rest[from + len..];
        Some(n)
    };
    let (width, height, max) = (number()?, number()?, number()?);
    let pixels = rest.get(1..)?;
    let row = (width as usize).checked_mul(3)?;
    let filled = row.checked_next_multiple_of(4)?;
    let size = row.checked_mul(height as usize)?;
    if max != 255 || size == 0 {
        return None;
    }
    if pixels.len() == size {
        return Some((width, height, pixels.into()));
    }
    (pixels.len() == filled.checked_mul(height as usize)?).then(|| {
        let rows = pixels.chunks_exact(filled).flat_map(|r| &r[..row]);
        (width, height, rows.copied().collect())
    })
}

fn encode_png(width: u32, height: u32, rgb: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(rgb.len() / 4);
    let mut png = png::Encoder::new(&mut out, width, height);
    png.set_color(png::ColorType::Rgb);
    png.set_depth(png::BitDepth::Eight);
    // About as small as QEMU's own, in an eighth of the time.
    png.set_deflate_compression(png::DeflateCompression::Level(2));
    png.set_filter(png::Filter::Adaptive);
    let mut writer = png.write_header()?;
    writer.write_image_data(rgb)?;
    writer.finish()?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ppm(width: u32, height: u32) -> (Vec<u8>, Vec<u8>) {
        // Flat areas, a gradient and noise.
        let mut seed = 1u32;
        let pixels: Vec<u8> = (0..width * height * 3)
            .map(|i| match i % 7 {
                0 => (i / (width * 3)) as u8,
                1 => {
                    seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                    (seed >> 16) as u8
                }
                _ => 40,
            })
            .collect();
        let mut file = format!("P6\n{width} {height}\n255\n").into_bytes();
        file.extend(&pixels);
        (file, pixels)
    }

    #[test]
    fn a_screenshot_keeps_every_pixel() {
        for (w, h) in [(1280, 800), (1, 1), (3, 5)] {
            let (file, pixels) = ppm(w, h);
            let (width, height, rgb) = parse_ppm(&file).unwrap();
            let png = encode_png(width, height, &rgb).unwrap();
            let mut reader = png::Decoder::new(std::io::Cursor::new(&png))
                .read_info()
                .unwrap();
            let mut back = vec![0; reader.output_buffer_size().unwrap()];
            let info = reader.next_frame(&mut back).unwrap();
            assert_eq!((info.width, info.height), (w, h));
            assert_eq!(info.color_type, png::ColorType::Rgb);
            assert_eq!(back, pixels);
        }
    }

    /// As QEMU 8.2 writes a screen whose width is no multiple of 4.
    #[test]
    fn rows_filled_up_to_four_bytes_lose_the_filling() {
        for (w, h) in [(1366, 768), (17, 17), (1, 2), (3, 5)] {
            let (file, pixels) = ppm(w, h);
            let row = w as usize * 3;
            let mut filled = file[..file.len() - pixels.len()].to_vec();
            for line in pixels.chunks(row) {
                filled.extend(line);
                filled.resize(filled.len() + row.next_multiple_of(4) - row, 0xee);
            }
            assert_ne!(filled.len(), file.len());
            let (width, height, rgb) = parse_ppm(&filled).unwrap();
            assert_eq!((width, height), (w, h));
            assert!(*rgb == pixels[..], "{w}x{h}");
            assert!(parse_ppm(&filled[..filled.len() - 1]).is_none(), "cut");
        }
    }

    #[test]
    fn a_cut_or_strange_dump_is_refused() {
        let (file, _) = ppm(16, 9);
        assert!(parse_ppm(&file[..file.len() - 1]).is_none(), "cut short");
        assert!(parse_ppm(&[&file[..], &[0]].concat()).is_none(), "too long");
        for bad in [
            &b""[..],
            b"P6",
            b"P5\n1 1\n255\nabc",
            b"P6\n1 1\n65535\nabcabc",
            b"P6\n0 0\n255\n",
            b"P6\n4294967295 4294967295\n255\n",
            b"P6\n999999999 999999999\n255\n",
            b"\x89PNG\r\n",
        ] {
            assert!(parse_ppm(bad).is_none(), "{bad:?}");
        }
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn another_process_writes_into_the_memory_and_it_is_gone_after() {
        let target = Target::memory().unwrap();
        let path = target.path();
        // As QEMU opens it: truncating what an earlier dump left.
        std::fs::write(&path, "longer than what follows").unwrap();
        let ok = std::process::Command::new("sh")
            .arg("-c")
            .arg(format!("printf pixels > {}", path.display()))
            .status()
            .unwrap()
            .success();
        assert!(ok);
        assert_eq!(std::fs::read(&path).unwrap(), b"pixels");
        drop(target);
        assert_ne!(std::fs::read(&path).unwrap_or_default(), b"pixels");
    }

    #[test]
    fn a_file_for_a_screenshot_is_removed_and_never_shared() {
        let dir = std::env::temp_dir();
        let (a, b) = (Target::file(&dir), Target::file(&dir));
        assert_ne!(a.path(), b.path());
        let path = a.path();
        std::fs::write(&path, "x").unwrap();
        drop(a);
        assert!(!path.exists());
    }
}
