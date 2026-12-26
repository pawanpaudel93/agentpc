//! Saved memory as a file that is quicker to start from than QEMU's own.
//!
//! A saved VM (an image's snapshot, a checkpoint) is a `state` file: one stream of its memory
//! and devices, which QEMU reads to the end, on one thread, before the VM runs. `derive` splits it
//! into two files next to it: the memory as it lies in the VM (`state.ram`) and the same stream
//! without that memory (`state.device`). QEMU maps the first copy-on-write, and `hugemem.c`,
//! loaded into it, copies the file into huge pages with several threads (`copy_threads`).
//!
//! Where that much memory isn't free, the VM runs on the mapped file: it reads a page when it uses
//! it, and has only the pages it wrote for itself; all others are the file's, which the VMs share
//! in the computer's file cache. That is slower (every small page costs the VM an exit to the
//! hypervisor) but not as slow as swapping. QEMU opens the file read-only, so no VM can change it.
//!
//! The stream is split here rather than by a QEMU that loads and saves it: one that never ran
//! the VM saves the time since its own start as the guest's clock (`kvmclock_pre_save`).
//!
//! The pair is only a faster copy of `state`, which stays: whatever is wrong with it, the VM
//! resumes from `state` as before. `state.mapped` says which three files belong together, and is
//! written last, so without it (or where it doesn't match) there is no pair.

use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Write};
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};

use crate::host::Arch;
use crate::instance::{Image, Instance, Os};
use crate::log;

/// The hidden command `derive_later` runs: `agentpc __map-ram <image>` or `<vm>/<checkpoint>`.
pub const COMMAND: &str = "__map-ram";

/// `1` turns this on where it is off by default (a Mac), `0` turns it off.
const SETTING: &str = "AGENTPC_MAPPED_RAM";

/// Free space `derive` leaves on the disk.
const SPARE: u64 = 5 << 30;

/// How long a pair that couldn't be made isn't tried again.
const RETRY_AFTER: Duration = Duration::from_secs(24 * 3600);

/// Whether VMs of `os` resume this way on this computer. Not on a Mac unless asked for: Apple's
/// hypervisor hasn't been tried on such memory. Not macOS guests: they need more than QEMU saves.
pub fn enabled(os: Os) -> bool {
    os != Os::Macos && turned_on(std::env::var(SETTING).ok().as_deref(), crate::host::MACOS)
}

fn turned_on(setting: Option<&str>, macos: bool) -> bool {
    match setting {
        Some("0") => false,
        Some("1") => true,
        _ => !macos,
    }
}

fn beside(state: &Path, suffix: &str) -> PathBuf {
    let mut s = state.as_os_str().to_owned();
    s.push(suffix);
    s.into()
}

/// The files derived from `state`, the one that makes them a pair first.
pub fn files(state: &Path) -> [PathBuf; 3] {
    [".mapped", ".ram", ".device"].map(|s| beside(state, s))
}

/// Those files while they are being made, which an interrupted `derive` leaves.
pub fn unfinished(state: &Path) -> [PathBuf; 3] {
    files(state).map(|f| beside(&f, ".tmp"))
}

/// A pair that belongs to its state.
#[derive(Debug)]
pub struct Pair {
    pub ram: PathBuf,
    pub device: PathBuf,
}

/// What tells a file from one written later under its name: its length and when it was written.
/// Reading gigabytes to be surer would take longer than the pair saves.
fn stamp(file: &Path) -> Result<String> {
    let m = std::fs::metadata(file).with_context(|| format!("read {}", file.display()))?;
    Ok(format!("{} {}.{:09}", m.len(), m.mtime(), m.mtime_nsec()))
}

/// What `state.mapped` says of a good pair.
fn note(state: &Path, ram: &Path, device: &Path) -> Result<String> {
    Ok(format!(
        "state {}\nram {}\ndevice {}\n",
        stamp(state)?,
        stamp(ram)?,
        stamp(device)?
    ))
}

/// The pair for `state`, if there is one for a VM with `memory_gb`.
pub fn pair(state: &Path, memory_gb: u32) -> Option<Pair> {
    let [mapped, ram, device] = files(state);
    let said = std::fs::read_to_string(mapped).ok()?;
    let fits = std::fs::metadata(&ram).is_ok_and(|m| m.len() == u64::from(memory_gb) << 30);
    (fits && note(state, &ram, &device).is_ok_and(|now| now == said))
        .then_some(Pair { ram, device })
}

/// Drop a pair. VMs that run on it keep the memory they mapped.
fn remove(state: &Path) {
    for f in files(state) {
        let _ = std::fs::remove_file(f);
    }
}

/// What QEMU calls the memory it makes itself. A VM whose memory is a file gives it the same name,
/// so a state saved from either kind loads into the other.
fn memory_name(arch: Arch) -> &'static str {
    match arch {
        Arch::Arm64 => "mach-virt.ram",
        Arch::X86_64 => "pc.ram",
    }
}

/// QEMU's options for `memory_gb` of memory that is the file `ram`'s, with the VM's writes kept
/// apart. Aligned as a huge page is, on both processors (see `hugemem.c`).
pub fn memory_args(arch: Arch, memory_gb: u32, ram: &Path) -> Vec<String> {
    let id = memory_name(arch);
    vec![
        "-object".into(),
        format!(
            "memory-backend-file,id={id},x-use-canonical-path-for-ramblock-id=off,\
             size={memory_gb}G,align=2M,share=off,readonly=on,rom=off,mem-path={}",
            ram.to_string_lossy().replace(',', ",,")
        ),
        "-machine".into(),
        format!("memory-backend={id}"),
    ]
}

/// Memory that copying a pair's leaves free, for the VM to grow and for everything else.
const SPARE_MEMORY: u64 = 1 << 30;

/// More threads than this copy no faster.
const MOST_THREADS: usize = 8;

/// How many threads should copy the memory file `ram` into a VM's own memory. None if there isn't
/// enough free: the VM then runs on the mapped file. VMs that start at the same moment all see the
/// same memory free, and may together take more than there is, as they would by reading the state.
pub fn copy_threads(ram: &Path) -> Option<usize> {
    let data = std::fs::metadata(ram).ok()?.blocks() * 512;
    fits(data, crate::host::memory_available()).then(|| {
        std::thread::available_parallelism()
            .map_or(1, |n| n.get())
            .min(MOST_THREADS)
    })
}

fn fits(data: u64, available: Option<u64>) -> bool {
    available.is_none_or(|free| free >= data + SPARE_MEMORY)
}

/// A saved VM to derive a pair for.
struct Source {
    state: PathBuf,
    memory_gb: u32,
    /// Held by whoever replaces or deletes the state.
    owner: PathBuf,
    /// Held while a pair is made, so only one is at a time.
    lock: PathBuf,
}

/// The lock for the pairs of `name`, an image or a VM.
pub fn lock_of(name: &str) -> PathBuf {
    crate::instance::home()
        .join("locks")
        .join(format!("_ram-{name}.lock"))
}

impl Source {
    fn image(image: &Image) -> Self {
        Self {
            state: image.snapshot_state(),
            memory_gb: image.default_size().0,
            owner: crate::instance::image_lock_path(image),
            lock: lock_of(&image.to_string()),
        }
    }

    fn named(name: &str) -> Result<Self> {
        if !name.contains('/') {
            return Ok(Self::image(&name.parse()?));
        }
        let from = crate::ops::CheckpointRef::parse(name)?;
        let inst = Instance::load(&from.vm)?;
        let dir = inst.dir.join("checkpoints").join(&from.label);
        Ok(Self {
            state: dir.join("state"),
            memory_gb: inst.size().0,
            owner: inst.lock_path(),
            lock: lock_of(&inst.name),
        })
    }
}

/// Make the pair of an image's snapshot, for a caller holding the image lock. Without one VMs
/// resume as before, so a failure is only reported.
pub fn derive_for_image(image: &Image) {
    if !enabled(image.os) {
        return;
    }
    log!("preparing the snapshot's memory for faster starts");
    if let Err(e) = derive(&Source::image(image), true) {
        log!("{image}: QEMU will read its VMs' memory itself, which is slower ({e:#})");
    }
}

/// `agentpc __map-ram`: make the pair `name` lacks.
pub fn run(name: &str) -> Result<()> {
    derive(&Source::named(name)?, false)
}

/// Have the pair for `state`, which `inst` just resumed from, made in the background if there is
/// none. The VM is up by then: this makes the next one faster, not this one slower.
pub fn derive_later(inst: &Instance, state: &Path) {
    if !wanted(inst, state) {
        return;
    }
    let name = if state == inst.image.snapshot_state() {
        inst.image.to_string()
    } else {
        let Some(label) = state.parent().and_then(|d| d.file_name()) else {
            return;
        };
        format!("{}/{}", inst.name, label.to_string_lossy())
    };
    let Ok(exe) = crate::host::current_exe() else {
        return;
    };
    let started = Command::new("nice")
        .args(["-n", "19"])
        .arg(exe)
        .args([COMMAND, &name])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn();
    if let Ok(mut child) = started {
        // Reaped when it ends, for an MCP server that runs on.
        std::thread::spawn(move || child.wait());
    }
}

fn wanted(inst: &Instance, state: &Path) -> bool {
    enabled(inst.os)
        && pair(state, inst.size().0).is_none()
        && !failed_lately(state)
        // One of an older state goes first, which may make room.
        && (has_room(state) || files(state)[1].exists())
}

/// Whether the disk has room for the pair, which holds what `state` does.
fn has_room(state: &Path) -> bool {
    let free = state.parent().and_then(crate::instance::free_disk_bytes);
    std::fs::metadata(state).is_ok_and(|m| free.is_some_and(|free| free >= m.len() + SPARE))
}

/// What `state.mapped` begins with after a failure, before the state's stamp and the reason.
const FAILED: &str = "failed ";

fn failed_lately(state: &Path) -> bool {
    let mapped = &files(state)[0];
    let (Ok(said), Ok(stamp)) = (std::fs::read_to_string(mapped), stamp(state)) else {
        return false;
    };
    said.strip_prefix(FAILED)
        .is_some_and(|s| s.lines().next() == Some(&stamp))
        && std::fs::metadata(mapped)
            .and_then(|m| m.modified())
            .is_ok_and(|t| t.elapsed().unwrap_or_default() < RETRY_AFTER)
}

/// Note that no pair of `state` works (`why`), for a caller holding the lock of its owner.
pub fn refuse(state: &Path, why: &anyhow::Error) {
    if let Ok(stamp) = stamp(state) {
        remove(state);
        let _ = std::fs::write(&files(state)[0], format!("{FAILED}{stamp}\n{why:#}\n"));
    }
}

/// `locked`: the caller holds the lock of the state's owner.
fn derive(source: &Source, locked: bool) -> Result<()> {
    let [mapped, ram, device] = files(&source.state);
    let [new_mapped, new_ram, new_device] = unfinished(&source.state);
    // Gone with its VM, its image or all of agentpc: locking would make a directory again.
    let there = || -> Result<()> {
        ensure!(source.state.is_file(), "the saved memory is gone");
        Ok(())
    };
    there()?;
    let Some(_one) = crate::instance::try_lock(&source.lock) else {
        bail!("it is being prepared already");
    };
    if pair(&source.state, source.memory_gb).is_some() {
        return Ok(());
    }
    let own = || {
        there()?;
        match locked {
            true => Ok(None),
            false => crate::instance::lock(&source.owner, None).map(Some),
        }
    };
    // Files appear and go only under the owner's lock: one made while the VM is being deleted
    // would keep its directory there.
    let owner = own()?;
    let before = stamp(&source.state)?;
    // Whatever is there is of another state, or unfinished.
    remove(&source.state);
    for f in unfinished(&source.state) {
        let _ = std::fs::remove_file(f);
    }
    ensure!(has_room(&source.state), "not enough disk space");
    let state = File::open(&source.state)?;
    let (to, rest) = (create(&new_ram)?, create(&new_device)?);
    drop(owner);
    let made = split(&state, source.memory_gb, &to, &rest);
    let owner = own();
    let publish = || -> Result<()> {
        owner.as_ref().map_err(|e| anyhow::anyhow!("{e:#}"))?;
        // Replaced or deleted meanwhile: what was made is of the old one.
        ensure!(
            stamp(&source.state).ok().as_ref() == Some(&before),
            "the saved memory changed meanwhile"
        );
        if let Err(e) = &made {
            refuse(&source.state, e);
            return Ok(());
        }
        std::fs::rename(&new_ram, &ram)?;
        std::fs::rename(&new_device, &device)?;
        std::fs::write(&new_mapped, note(&source.state, &ram, &device)?)?;
        std::fs::rename(&new_mapped, &mapped)?;
        Ok(())
    };
    let published = publish();
    for f in [&new_mapped, &new_ram, &new_device] {
        let _ = std::fs::remove_file(f);
    }
    made.and(published)
}

/// A new file that is only read once it is written.
fn create(path: &Path) -> Result<File> {
    let mut new = File::options();
    new.write(true).create_new(true).mode(0o400);
    new.open(path)
        .with_context(|| format!("create {}", path.display()))
}

/// Split the stream `state` of a VM with `memory_gb` into `ram` and `device`, and see them safely
/// on the disk: after a power cut the memory must not come back with holes in it.
fn split(state: &File, memory_gb: u32, ram: &File, device: &File) -> Result<()> {
    let size = u64::from(memory_gb) << 30;
    ram.set_len(size)?;
    split_stream(
        BufReader::with_capacity(BLOCK, state),
        memory_name(Arch::HOST),
        ram,
        size,
        BufWriter::with_capacity(BLOCK, device),
    )
    .context("this QEMU's way of saving memory isn't known")?;
    ram.sync_all()?;
    device.sync_all()?;
    Ok(())
}

/// How much is read and written at once.
const BLOCK: usize = 1 << 20;

/// QEMU's migration stream: the kinds of sections (`migration/savevm.h`), and the flags in the
/// low bits of the offset each record of memory starts with (`migration/ram.c`).
const MAGIC: [u8; 8] = *b"QEVM\0\0\0\x03";
const START: u8 = 1;
const PART: u8 = 2;
const END: u8 = 3;
const FULL: u8 = 4;
const SUBSECTION: u8 = 5;
const CONFIGURATION: u8 = 7;
const COMMAND_TO_LOADER: u8 = 8;
const FOOTER: u8 = 0x7e;
const ZERO: u64 = 0x02;
const MEM_SIZE: u64 = 0x04;
const PAGE: u64 = 0x08;
const EOS: u64 = 0x10;
const CONTINUE: u64 = 0x20;

/// The stream as it is read, with what is to be kept of it.
struct Stream<R, W> {
    from: R,
    to: W,
    /// Read but not kept yet.
    seen: Vec<u8>,
}

impl<R: Read, W: Write> Stream<R, W> {
    fn bytes(&mut self, len: usize) -> Result<&[u8]> {
        let at = self.seen.len();
        self.seen.resize(at + len, 0);
        self.from.read_exact(&mut self.seen[at..])?;
        Ok(&self.seen[at..])
    }

    fn u8(&mut self) -> Result<u8> {
        Ok(self.bytes(1)?[0])
    }

    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_be_bytes(self.bytes(4)?.try_into()?))
    }

    fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_be_bytes(self.bytes(8)?.try_into()?))
    }

    /// A name, after its length in a byte.
    fn name(&mut self) -> Result<Vec<u8>> {
        let len = self.u8()?.into();
        Ok(self.bytes(len)?.to_vec())
    }

    fn keep(&mut self) -> Result<()> {
        self.to.write_all(&self.seen)?;
        self.drop();
        Ok(())
    }

    fn drop(&mut self) {
        self.seen.clear();
    }
}

/// The memory file being written: pages that follow each other go out together, and what is zero
/// stays a hole.
struct Pages<'a> {
    file: &'a File,
    at: u64,
    held: Vec<u8>,
    /// The pages that came, a bit for each.
    came: Vec<u64>,
}

impl Pages<'_> {
    fn flush(&mut self) -> Result<()> {
        self.file.write_all_at(&self.held, self.at)?;
        self.held.clear();
        Ok(())
    }

    fn put(&mut self, at: u64, len: usize, from: &mut impl Read) -> Result<()> {
        if at != self.at + self.held.len() as u64 || self.held.len() + len > BLOCK {
            self.flush()?;
            self.at = at;
        }
        let had = self.held.len();
        self.held.resize(had + len, 0);
        from.read_exact(&mut self.held[had..])?;
        Ok(())
    }

    fn zero(&mut self, at: u64, len: usize) -> Result<()> {
        self.flush()?;
        self.file.write_all_at(&vec![0; len], at)?;
        Ok(())
    }

    /// Note page `n`. False if it came before: QEMU sends a page again when it changed meanwhile.
    fn first(&mut self, n: u64) -> bool {
        let (word, bit) = (&mut self.came[n as usize / 64], 1 << (n % 64));
        let first = *word & bit == 0;
        *word |= bit;
        first
    }

    fn count(&self) -> u64 {
        self.came.iter().map(|w| u64::from(w.count_ones())).sum()
    }
}

/// Copy the stream `from` to `to` without the pages of the memory called `name`, of `size` bytes,
/// which go to where they belong in `ram`. QEMU loads what is left: it takes the pages it is sent
/// and leaves the others as they are. Fails on anything it doesn't know: it has to have accounted
/// for every byte up to the first device, and for every page.
fn split_stream(from: impl Read, name: &str, ram: &File, size: u64, to: impl Write) -> Result<()> {
    let mut s = Stream {
        from,
        to,
        seen: vec![],
    };
    let mut pages = Pages {
        file: ram,
        at: 0,
        held: vec![],
        came: vec![],
    };
    ensure!(s.bytes(MAGIC.len())? == MAGIC, "not a saved VM");
    let mut page = 4096;
    let mut kind = s.u8()?;
    if kind == CONFIGURATION {
        let machine = s.u32()?;
        ensure!(machine < 256, "a machine name of {machine} bytes");
        s.bytes(machine as usize)?;
        kind = s.u8()?;
        while kind == SUBSECTION {
            let what = s.name()?;
            s.u32()?;
            match &what[..] {
                b"configuration/target-page-bits" => {
                    let bits = s.u32()?;
                    ensure!((12..=16).contains(&bits), "pages of 2^{bits} bytes");
                    page = 1 << bits;
                }
                b"configuration/capabilities" => {
                    // Those QEMU says are ones that change the stream.
                    ensure!(s.u32()? == 0, "an unusual migration");
                }
                b"configuration/uuid" => {
                    s.bytes(16)?;
                }
                _ => bail!("configuration {}", String::from_utf8_lossy(&what)),
            }
            kind = s.u8()?;
        }
    }
    let mut section = None;
    pages.came = vec![0; (size / page).div_ceil(64) as usize];
    // Whether the last page record named the memory: the ones after it may only say "the same".
    let mut ours = None;
    let mut size_seen = false;
    // Everything up to the devices is about memory.
    while kind != FULL {
        if kind == COMMAND_TO_LOADER {
            // "The VM is paused, the rest follows", which QEMU says since 10.0. It has no data.
            ensure!(s.bytes(4)? == [0, 11, 0, 0], "an unknown command");
            s.keep()?;
            kind = s.u8()?;
            continue;
        }
        let id = s.u32()?;
        match kind {
            START if section.is_none() => {
                ensure!(s.name()? == b"ram", "a section that isn't memory");
                let (instance, version) = (s.u32()?, s.u32()?);
                ensure!((instance, version) == (0, 4), "memory version {version}");
                section = Some(id);
            }
            PART | END if section == Some(id) => {}
            _ => bail!("section kind {kind}"),
        }
        s.keep()?;
        loop {
            let head = s.u64()?;
            let (at, flags) = (head & !(page - 1), head & (page - 1));
            match flags & !CONTINUE {
                EOS => {
                    s.keep()?;
                    break;
                }
                MEM_SIZE => {
                    let mut left = at;
                    while left > 0 {
                        let block = s.name()?;
                        let len = s.u64()?;
                        if block == name.as_bytes() {
                            ensure!(len == size, "{len} bytes of memory, not {size}");
                            size_seen = true;
                        }
                        left = left.checked_sub(len).context("memory sizes don't add up")?;
                    }
                    s.keep()?;
                }
                what @ (PAGE | ZERO) => {
                    if flags & CONTINUE == 0 {
                        ours = Some(s.name()? == name.as_bytes());
                    }
                    let ours = ours.context("a page of nothing")?;
                    let len = page as usize;
                    if !ours {
                        s.bytes(if what == PAGE { len } else { 1 })?;
                        s.keep()?;
                        continue;
                    }
                    ensure!(size_seen && at < size, "a page at {at} of {size}");
                    s.drop();
                    let first = pages.first(at / page);
                    if what == PAGE {
                        pages.put(at, len, &mut s.from)?;
                    } else {
                        ensure!(s.u8()? == 0, "a zero page that isn't");
                        s.drop();
                        if !first {
                            pages.zero(at, len)?;
                        }
                    }
                }
                _ => bail!("memory flags {flags:#x}"),
            }
        }
        kind = s.u8()?;
        if kind == FOOTER {
            ensure!(s.u32()? == id, "a section that ends as another");
            s.keep()?;
            kind = s.u8()?;
        }
    }
    // QEMU sends every page, the zero ones too. A damaged offset leaves one out.
    ensure!(
        size_seen && pages.count() == size / page,
        "memory is missing"
    );
    pages.flush()?;
    s.keep()?;
    std::io::copy(&mut s.from, &mut s.to)?;
    s.to.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A directory of its own with a `state` and a good pair for 2 GB of memory.
    fn saved(name: &str) -> (PathBuf, PathBuf) {
        let dir =
            std::env::temp_dir().join(format!("agentpc-mapped-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let state = dir.join("state");
        let [mapped, ram, device] = files(&state);
        std::fs::write(&state, "stream").unwrap();
        std::fs::File::create(&ram)
            .unwrap()
            .set_len(2 << 30)
            .unwrap();
        std::fs::write(&device, "devices").unwrap();
        std::fs::write(&mapped, note(&state, &ram, &device).unwrap()).unwrap();
        (dir, state)
    }

    #[test]
    fn a_pair_is_used_only_whole_and_with_its_own_state() {
        type Harm = fn(&Path);
        let harms: [(&str, Harm); 9] = [
            ("another state", |s| {
                std::fs::write(s, "stream of another VM").unwrap()
            }),
            ("a state as long", |s| {
                std::thread::sleep(Duration::from_millis(20));
                std::fs::write(s, "STREAM").unwrap();
            }),
            ("no state", |s| std::fs::remove_file(s).unwrap()),
            ("a cut memory file", |s| {
                let ram = std::fs::File::options()
                    .write(true)
                    .open(&files(s)[1])
                    .unwrap();
                ram.set_len(1 << 30).unwrap();
            }),
            ("a changed memory file", |s| {
                use std::io::Write;
                std::thread::sleep(Duration::from_millis(20));
                let mut ram = std::fs::File::options()
                    .write(true)
                    .open(&files(s)[1])
                    .unwrap();
                ram.write_all(b"x").unwrap();
            }),
            ("no memory file", |s| {
                std::fs::remove_file(&files(s)[1]).unwrap()
            }),
            ("a cut device file", |s| {
                std::fs::write(&files(s)[2], "dev").unwrap()
            }),
            ("an empty note", |s| {
                std::fs::write(&files(s)[0], "").unwrap()
            }),
            ("no note", |s| std::fs::remove_file(&files(s)[0]).unwrap()),
        ];
        for (n, (what, harm)) in harms.iter().enumerate() {
            let (dir, state) = saved(&format!("whole-{n}"));
            assert!(pair(&state, 2).is_some(), "{what}");
            assert!(pair(&state, 4).is_none(), "a VM of another size");
            harm(&state);
            assert!(pair(&state, 2).is_none(), "{what}");
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn a_failure_is_not_tried_again_soon_for_the_same_state() {
        let (dir, state) = saved("failed");
        let mapped = &files(&state)[0];
        assert!(!failed_lately(&state), "it is a good pair");
        let failed = format!("{FAILED}{}\nQEMU said no\n", stamp(&state).unwrap());
        std::fs::write(mapped, &failed).unwrap();
        assert!(pair(&state, 2).is_none());
        assert!(failed_lately(&state));
        let long_ago = std::time::SystemTime::now() - RETRY_AFTER * 2;
        std::fs::File::options()
            .write(true)
            .open(mapped)
            .and_then(|f| f.set_modified(long_ago))
            .unwrap();
        assert!(!failed_lately(&state), "a day later");
        std::fs::write(mapped, &failed).unwrap();
        std::fs::write(&state, "a new snapshot").unwrap();
        assert!(!failed_lately(&state), "another state");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn removing_a_pair_leaves_its_state() {
        let (dir, state) = saved("remove");
        remove(&state);
        assert!(state.is_file());
        assert!(files(&state).iter().all(|f| !f.exists()));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_memory_file_is_only_read() {
        let of = |arch| memory_args(arch, 4, Path::new("/home/a,b/state.ram"));
        assert_eq!(
            of(Arch::X86_64),
            [
                "-object",
                "memory-backend-file,id=pc.ram,x-use-canonical-path-for-ramblock-id=off,size=4G,align=2M,\
                 share=off,readonly=on,rom=off,mem-path=/home/a,,b/state.ram",
                "-machine",
                "memory-backend=pc.ram",
            ]
        );
        assert!(of(Arch::Arm64)[1].contains("id=mach-virt.ram,"));
        assert_eq!(of(Arch::Arm64)[3], "memory-backend=mach-virt.ram");
    }

    const PAGE_SIZE: usize = 4096;

    fn word(at: usize, flags: u64) -> [u8; 8] {
        (at as u64 | flags).to_be_bytes()
    }

    fn name(n: &str) -> Vec<u8> {
        [&[n.len() as u8], n.as_bytes()].concat()
    }

    fn section(kind: u8, body: &[u8]) -> Vec<u8> {
        let head = match kind {
            START => [name("ram"), vec![0, 0, 0, 0, 0, 0, 0, 4]].concat(),
            _ => vec![],
        };
        let id = [0, 0, 0, 3];
        [&[kind], &id[..], &head, body, &[FOOTER], &id].concat()
    }

    /// A stream as QEMU 8.2 writes it, of a VM with `size` bytes of memory called `memory`, a
    /// second block, and these records of the two.
    fn stream(memory: &str, size: usize, parts: &[Vec<u8>], devices: &[u8]) -> Vec<u8> {
        let sizes = [
            word(size + PAGE_SIZE, MEM_SIZE).to_vec(),
            name(memory),
            word(size, 0).to_vec(),
            name("flash"),
            word(PAGE_SIZE, 0).to_vec(),
            word(0, EOS).to_vec(),
        ];
        let mut out = [&MAGIC[..], &[CONFIGURATION, 0, 0, 0, 3], b"q35"].concat();
        out.extend(section(START, &sizes.concat()));
        for p in parts {
            out.extend(section(PART, &[p, &word(0, EOS)[..]].concat()));
        }
        out.extend(section(END, &word(0, EOS)));
        out.push(FULL);
        out.extend(devices);
        out
    }

    /// Every page of the memory, as QEMU sends them: these have contents, the others are zero.
    fn all(memory: &str, size: usize, filled: &[(usize, u8)]) -> Vec<u8> {
        let mut out: Vec<(usize, u8)> = (0..size / PAGE_SIZE).map(|n| (n, 0)).collect();
        filled.iter().for_each(|(at, fill)| out[*at].1 = *fill);
        pages(memory, &out)
    }

    /// Pages of `block`: the first record names it, the others say "the same".
    fn pages(block: &str, pages: &[(usize, u8)]) -> Vec<u8> {
        let mut out = vec![];
        for (n, (at, fill)) in pages.iter().enumerate() {
            let what = if *fill == 0 { ZERO } else { PAGE };
            out.extend(word(
                at * PAGE_SIZE,
                what | if n > 0 { CONTINUE } else { 0 },
            ));
            if n == 0 {
                out.extend(name(block));
            }
            out.extend(vec![*fill; if *fill == 0 { 1 } else { PAGE_SIZE }]);
        }
        out
    }

    /// The memory and what else is left of `stream`.
    fn split_of(test: &str, stream: &[u8], size: usize) -> Result<(Vec<u8>, Vec<u8>)> {
        let path =
            std::env::temp_dir().join(format!("agentpc-split-{test}-{}", std::process::id()));
        let ram = File::create(&path).unwrap();
        ram.set_len(size as u64).unwrap();
        let mut rest = vec![];
        let done = split_stream(stream, "pc.ram", &ram, size as u64, &mut rest);
        let ram = std::fs::read(&path).unwrap();
        std::fs::remove_file(path).unwrap();
        done.map(|()| (ram, rest))
    }

    #[test]
    fn memory_goes_to_its_place_and_the_rest_stays_as_it_is() {
        let size = 600 * PAGE_SIZE;
        // More than BLOCK in one run, a gap of zeros, a page sent again, another block between.
        let run: Vec<(usize, u8)> = (0..300).map(|n| (n, (n % 250) as u8 + 1)).collect();
        let parts = [
            all("pc.ram", size, &run),
            [
                pages("pc.ram", &[(500, 7)]),
                pages("flash", &[(0, 9)]),
                pages("pc.ram", &[(599, 8), (3, 77), (4, 0)]),
            ]
            .concat(),
        ];
        let devices = b"\x00\x01 devices, to the end \x7e\x04";
        let (ram, rest) =
            split_of("whole", &stream("pc.ram", size, &parts, devices), size).unwrap();
        let mut want = vec![0; size];
        let mut set = |at: usize, fill| want[at * PAGE_SIZE..][..PAGE_SIZE].fill(fill);
        run.iter().for_each(|(at, fill)| set(*at, *fill));
        for (at, fill) in [(500, 7), (599, 8), (3, 77), (4, 0)] {
            set(at, fill);
        }
        assert!(ram == want, "the memory differs");
        let left = [vec![], pages("flash", &[(0, 9)])];
        assert!(rest == stream("pc.ram", size, &left, devices), "the rest");
    }

    #[test]
    fn a_stream_it_does_not_know_is_refused() {
        let size = 4 * PAGE_SIZE;
        let every = all("pc.ram", size, &[(1, 5)]);
        let good = stream("pc.ram", size, std::slice::from_ref(&every), b"x");
        assert!(split_of("good", &good, size).is_ok());
        assert!(split_of("size", &good, 8 * PAGE_SIZE).is_err());
        let of = |parts: &[Vec<u8>]| stream("pc.ram", size, parts, b"x");
        // Before the section that ends the memory, where QEMU 10 has one.
        let command = |body: &[u8]| {
            let at = good.len() - section(END, &word(0, EOS)).len() - 2;
            [&good[..at], &[COMMAND_TO_LOADER], body, &good[at..]].concat()
        };
        assert!(split_of("newer", &command(&[0, 11, 0, 0]), size).is_ok());
        let bad = [
            ("empty", vec![]),
            ("another file", b"QFI\xfb and more, and more".to_vec()),
            (
                "arm",
                stream(
                    "mach-virt.ram",
                    size,
                    &[all("mach-virt.ram", size, &[])],
                    b"x",
                ),
            ),
            (
                "a page missing",
                of(&[pages("pc.ram", &[(0, 0), (1, 5), (3, 0)])]),
            ),
            ("outside", of(&[every.clone(), pages("pc.ram", &[(4, 5)])])),
            (
                "a page of nothing",
                of(&[word(0, ZERO | CONTINUE).to_vec(), every.clone()]),
            ),
            ("xbzrle", of(&[every.clone(), word(0, 0x40).to_vec()])),
            ("a hook", of(&[every.clone(), word(0, 0x80).to_vec()])),
            ("compressed", of(&[every.clone(), word(0, 0x100).to_vec()])),
            ("multifd", of(&[every.clone(), word(0, 0x200).to_vec()])),
            (
                "a flag to come",
                of(&[every.clone(), word(0, 0x400).to_vec()]),
            ),
            (
                "two flags",
                of(&[every.clone(), word(0, PAGE | ZERO).to_vec()]),
            ),
            ("another version", {
                let mut s = good.clone();
                let at = s.windows(4).position(|w| w == b"\x03ram").unwrap();
                s[at + 11] = 5;
                s
            }),
            ("a command it does not know", command(&[0, 9, 0, 0])),
            ("a command with data", command(&[0, 11, 0, 1])),
            ("cut in memory", good[..good.len() - PAGE_SIZE].to_vec()),
            ("cut before the devices", good[..good.len() - 2].to_vec()),
            ("cut in a name", good[..12].to_vec()),
        ];
        for (what, stream) in bad {
            assert!(split_of("bad", &stream, size).is_err(), "{what}");
        }
        let settings = |sub: &[u8]| {
            let at = MAGIC.len() + 8;
            [&good[..at], &[SUBSECTION], sub, &good[at..]].concat()
        };
        let sub = |n: &str, body: &[u8]| settings(&[&name(n)[..], &[0, 0, 0, 1], body].concat());
        for (stream, ok) in [
            (sub("configuration/target-page-bits", &[0, 0, 0, 12]), true),
            (sub("configuration/target-page-bits", &[0, 0, 0, 40]), false),
            (sub("configuration/uuid", &[7; 16]), true),
            (sub("configuration/capabilities", &[0, 0, 0, 0]), true),
            (sub("configuration/capabilities", &[0, 0, 0, 1]), false),
            (sub("configuration/new", &[]), false),
        ] {
            assert_eq!(split_of("sub", &stream, size).is_ok(), ok);
        }
    }

    /// The stream says nothing of its own damage. What matters is that the memory doesn't come out
    /// wrong for a damage in between the pages: that is refused, or left for QEMU to refuse.
    #[test]
    fn a_damaged_stream_never_gives_wrong_memory() {
        let size = 20 * PAGE_SIZE;
        let filled: Vec<(usize, u8)> = (0..20).step_by(9).map(|n| (n, n as u8 + 1)).collect();
        let parts = [all("pc.ram", size, &filled), pages("flash", &[(0, 9)])];
        let good = stream("pc.ram", size, &parts, b"devices");
        let (memory, _) = split_of("sound", &good, size).unwrap();
        for cut in (0..good.len() - 8)
            .step_by(61)
            .chain(good.len() - 60..good.len() - 8)
        {
            assert!(split_of("cut", &good[..cut], size).is_err(), "cut at {cut}");
        }
        // Where a page's contents are, damage can't be told, here or in QEMU.
        let content = |at: usize| {
            let run = |b: &u8| *b == good[at];
            let before = good[..at].iter().rev().take_while(|b| run(b)).count();
            before + good[at..].iter().take_while(|b| run(b)).count() >= PAGE_SIZE
        };
        for at in (0..good.len()).filter(|at| !content(*at)) {
            for flip in [1 << (at % 8), 0xff] {
                let mut bad = good.clone();
                bad[at] ^= flip;
                if let Ok((got, rest)) = split_of("flip", &bad, size) {
                    assert!(got == memory, "byte {at} ^ {flip}");
                    // QEMU gets the damage to judge.
                    let left = stream("pc.ram", size, &[vec![], parts[1].clone()], b"devices");
                    assert!(rest != left, "byte {at} ^ {flip} went unnoticed");
                }
            }
        }
    }

    /// A saved VM with 2 GB, of which one page is used.
    fn source(test: &str) -> (PathBuf, Source) {
        let dir =
            std::env::temp_dir().join(format!("agentpc-derive-{test}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let memory = memory_name(Arch::HOST);
        let state = dir.join("state");
        let used = all(memory, 2 << 30, &[(9, 5)]);
        std::fs::write(&state, stream(memory, 2 << 30, &[used], b"devices")).unwrap();
        let source = Source {
            state,
            memory_gb: 2,
            owner: dir.join("owner.lock"),
            lock: dir.join("lock"),
        };
        (dir, source)
    }

    #[test]
    fn makes_a_pair_once() {
        let (dir, source) = source("once");
        // Left by an interruption, read-only.
        let left = beside(&files(&source.state)[1], ".tmp");
        std::fs::write(&left, "old").unwrap();
        let mut perm = std::fs::metadata(&left).unwrap().permissions();
        perm.set_readonly(true);
        std::fs::set_permissions(&left, perm).unwrap();

        let busy = crate::instance::try_lock(&source.lock).unwrap();
        assert!(derive(&source, false).is_err(), "another one is at it");
        assert!(pair(&source.state, 2).is_none());
        drop(busy);
        assert!(crate::instance::freed(&source.lock));

        derive(&source, false).unwrap();
        let made = pair(&source.state, 2).unwrap();
        let ram = File::open(&made.ram).unwrap();
        let mut page = [0; PAGE_SIZE];
        ram.read_exact_at(&mut page, 9 * PAGE_SIZE as u64).unwrap();
        assert_eq!(page, [5; PAGE_SIZE]);
        let meta = ram.metadata().unwrap();
        assert!(meta.permissions().readonly());
        assert!(meta.blocks() * 512 < 1 << 20, "zeros take no space");
        assert!(!left.exists());
        let before = stamp(&made.ram).unwrap();
        derive(&source, false).unwrap();
        assert_eq!(stamp(&made.ram).unwrap(), before, "it was there");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_pair_of_a_state_replaced_meanwhile_is_dropped() {
        // Replaced while the stream is split, which on a busy computer can be over too soon.
        let replaced = (0..20).any(|n| {
            let (dir, source) = source(&format!("replaced-{n}"));
            let state = source.state.clone();
            let made = beside(&files(&state)[1], ".tmp");
            let in_time = std::thread::scope(|s| {
                let deriving = s.spawn(|| derive(&source, false));
                while !made.exists() && !deriving.is_finished() {
                    std::thread::yield_now();
                }
                let owner = crate::instance::lock(&source.owner, None).unwrap();
                std::fs::remove_file(&state).unwrap();
                std::fs::write(&state, "a new snapshot").unwrap();
                drop(owner);
                deriving.join().unwrap().is_err()
            });
            if in_time {
                assert!(files(&state).iter().all(|f| !f.exists()) && !made.exists());
                assert!(!failed_lately(&state), "it was no failure of this state");
            }
            assert!(pair(&state, 2).is_none());
            std::fs::remove_dir_all(dir).unwrap();
            in_time
        });
        assert!(replaced);
    }

    #[test]
    fn nothing_is_made_again_for_a_state_that_is_gone() {
        let (dir, source) = source("gone");
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(derive(&source, false).is_err());
        assert!(!dir.exists(), "not even for a lock");
    }

    #[test]
    fn an_unknown_stream_is_noted_and_left_alone() {
        let (dir, source) = source("unknown");
        for f in unfinished(&source.state)
            .iter()
            .chain(&files(&source.state))
        {
            std::fs::write(f, "of another state").unwrap();
        }
        std::fs::write(&source.state, "QEVM of another kind").unwrap();
        assert!(derive(&source, false).is_err());
        assert!(failed_lately(&source.state));
        assert!(pair(&source.state, 2).is_none());
        assert!(files(&source.state)[1..].iter().all(|f| !f.exists()));
        let names = std::fs::read_dir(&dir).unwrap().flatten();
        let tmp = |n: std::ffi::OsString| n.to_string_lossy().ends_with(".tmp");
        assert!(!names.map(|e| e.file_name()).any(tmp));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn memory_is_copied_only_where_it_leaves_room() {
        const GB: u64 = 1 << 30;
        assert!(fits(2 * GB, Some(3 * GB)));
        assert!(!fits(2 * GB, Some(3 * GB - 1)));
        assert!(fits(2 * GB, None), "as QEMU would read it");
        assert_eq!(copy_threads(Path::new("/nonexistent")), None);
    }

    #[test]
    fn a_mac_has_to_ask_for_it() {
        assert!(turned_on(None, false));
        assert!(!turned_on(None, true));
        assert!(turned_on(Some("1"), true));
        assert!(!turned_on(Some("0"), false));
    }

    #[test]
    fn macos_guests_never_use_it() {
        assert!(!enabled(Os::Macos));
    }

    #[test]
    fn an_image_and_a_checkpoint_are_told_apart_by_name() {
        let image: Image = "ubuntu".parse().unwrap();
        let source = Source::named("ubuntu-24.04").unwrap();
        assert_eq!(source.state, image.snapshot_state());
        assert_eq!(source.owner, crate::instance::image_lock_path(&image));
        assert!(Source::named("no-such-vm/label").is_err());
    }
}
