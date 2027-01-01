//! Checkpoints of a disk without copying it, for file systems that can't share blocks between
//! files (ext4; `host::copies_are_free` tells). A checkpoint freezes the VM's disk file, which
//! becomes a layer, and the VM goes on in a new, empty overlay on top of it. A restore is another
//! overlay on the checkpoint's layer.
//!
//! Layers are the instance directory's `layer-<id>.qcow2`. `disk.qcow2` and the disk in a
//! checkpoint's directory are links to one, so agentpc versions without layers still find and
//! copy them. Every layer names its backing file relative to the instance directory
//! (`layer-<id>.qcow2` or `../../images/<image>`). The rules that keep them right:
//! - A file keeps its name for life, and QEMU opens it by that name, as it can open it again.
//! - Only the layer `disk.qcow2` leads to is ever written to.
//! - `disk.qcow2` moves to a new overlay just before QEMU does. If only that is interrupted, an
//!   empty overlay on the file QEMU still writes to shows the same data, and `settled` puts it right.
//! - Nothing counts references: a layer is deleted once neither the disk nor a checkpoint leads
//!   to it (`tidy`). Layers another VM uses are hard links there, with a name of their own.

use std::collections::HashSet;
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use crate::instance::Instance;
use crate::jobs::DISK_ID;
use crate::log;
use crate::qemu::Qmp;

const PREFIX: &str = "layer-";

/// So many layers under the disk are merged into it in the background: each costs QEMU a file, a
/// cache and a lookup on reads, and keeps what later ones have overwritten.
pub const MERGE_AT: usize = 8;

/// The same for a VM that was just started. A restore brings back the layers its checkpoint has,
/// and one that is restored for each task shouldn't have them copied each time.
pub const MERGE_STARTED_AT: usize = 16;

/// That merge leaves at most this many: the lowest, if they are big (see `to_merge`).
const LEAVE: usize = 4;

/// A checkpoint of a disk with this many layers has to wait for that merge. It only gets there if
/// there was no room for one.
const MOST: usize = 32;

/// How long a checkpoint waits for a merge.
const WAIT: Duration = Duration::from_secs(120);

/// Layers nothing else needs are merged into the disk from this size on.
const WORTH_MERGING: u64 = 64 << 20;

/// The hidden command `sweep_once_merged` runs.
pub const SWEEP_COMMAND: &str = "__sweep-merged";

/// The QEMU block job that merges layers is called this and the number of layers.
const JOB: &str = "agentpc-merge-";

fn is_layer(name: &str) -> bool {
    name.starts_with(PREFIX) && name.ends_with(".qcow2") && !name.contains('/')
}

fn new_name() -> Result<String> {
    Ok(format!("{PREFIX}{}.qcow2", random_id()?))
}

fn random_id() -> Result<String> {
    let mut id = [0; 8];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut id))
        .context("read /dev/urandom")?;
    Ok(format!("{:016x}", u64::from_ne_bytes(id)))
}

/// Whether this VM's disk can be layered at all: it is a qcow2, and not one agentpc builds an
/// image from. A Mac's file system shares blocks between copies, which needs none of this.
/// A container's disk is the storage daemon's, which isn't asked to change it.
fn suited(inst: &Instance) -> bool {
    !crate::host::MACOS
        && !inst.os.in_vz()
        && !inst.name.starts_with('_')
        && !if inst.running() {
            crate::container::runs(inst)
        } else {
            crate::container::wanted(inst.os)
        }
}

/// Whether a checkpoint, restore or copy of this VM's disk should use layers: a plain copy would
/// be a whole one, and the file system has hard links.
pub fn wanted(inst: &Instance) -> bool {
    let home = crate::instance::home();
    suited(inst) && !crate::host::copies_are_free(&home) && crate::host::has_hard_links(&home)
}

/// The layer the link `p` leads to, by name; None if it is no link to one. An error if that can't
/// be told, which must not be taken for "none" where layers are deleted.
fn link_of(p: &Path) -> Result<Option<String>> {
    match std::fs::read_link(p) {
        Ok(to) => Ok(to
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|n| is_layer(n))
            .map(String::from)),
        // No link.
        Err(e) if e.kind() == std::io::ErrorKind::InvalidInput => Ok(None),
        Err(e) => Err(e).with_context(|| format!("read {}", p.display())),
    }
}

fn linked(p: &Path) -> Option<String> {
    link_of(p).ok().flatten()
}

/// What QEMU calls a layer. It can't be told by the file: QEMU describes one with its whole
/// chain, and cuts that short at 4095 characters.
fn node(layer: &str) -> &str {
    layer.trim_end_matches(".qcow2")
}

/// The option of QEMU's `-drive` that names the disk `path`, if it is a layer.
pub fn node_option(path: &Path) -> String {
    match path.file_name().and_then(|n| n.to_str()) {
        Some(n) if is_layer(n) => format!(",node-name={}", node(n)),
        _ => String::new(),
    }
}

/// The path QEMU opens the disk by.
pub fn disk_path(inst: &Instance) -> PathBuf {
    linked(&inst.disk()).map_or_else(|| inst.disk(), |layer| inst.dir.join(layer))
}

/// Make the disk of a VM that is down a layer, so that it can be frozen while the VM runs. The
/// file stays as it is. Best effort: checkpoints copy a disk that is none.
pub fn adopt(inst: &Instance) {
    let disk = inst.disk();
    if !suited(inst) || linked(&disk).is_some() || !disk.is_file() {
        return;
    }
    let adopted = new_name().and_then(|name| {
        // An agentpc without layers replaced the disk that this one was.
        let _ = std::fs::remove_file(inst.dir.join(DISK_ID));
        std::fs::hard_link(&disk, inst.dir.join(&name))?;
        point_disk_at(inst, &name)
    });
    if let Err(e) = adopted {
        log!("{}: checkpoints will copy its disk ({e:#})", inst.name);
    }
}

/// Make `disk.qcow2` a link to `layer`, durably: the guest's next writes, which it may flush, go
/// there.
fn point_disk_at(inst: &Instance, layer: &str) -> Result<()> {
    let tmp = inst.dir.join(".disk.link");
    let _ = std::fs::remove_file(&tmp);
    std::os::unix::fs::symlink(layer, &tmp)?;
    std::fs::rename(&tmp, inst.disk())?;
    std::fs::File::open(&inst.dir)?.sync_all()?;
    Ok(())
}

/// The backing file a qcow2's header names.
fn backing(disk: &Path) -> Result<Option<String>> {
    let read = || -> std::io::Result<([u8; 20], Vec<u8>)> {
        let mut f = std::fs::File::open(disk)?;
        // Magic, version, backing file (offset, size).
        let mut head = [0; 20];
        f.read_exact(&mut head)?;
        let len = u32::from_be_bytes(head[16..].try_into().unwrap());
        let mut name = vec![0; len.min(1024) as usize];
        f.seek(SeekFrom::Start(u64::from_be_bytes(
            head[8..16].try_into().unwrap(),
        )))?;
        f.read_exact(&mut name)?;
        Ok((head, name))
    };
    let (head, name) = read().with_context(|| format!("read {}", disk.display()))?;
    if &head[..4] != b"QFI\xfb" {
        bail!("{} is not a qcow2 file", disk.display());
    }
    if head[8..16] == [0; 8] || name.is_empty() {
        return Ok(None);
    }
    Ok(Some(String::from_utf8(name).context("backing file name")?))
}

/// The layers under the qcow2 `disk` of the instance directory `dir`, topmost first, and what the
/// last one is on (an image).
fn below(dir: &Path, disk: &Path) -> Result<(Vec<String>, Option<String>)> {
    let mut found = vec![];
    let mut next = backing(disk)?;
    while let Some(name) = next.take_if(|n| is_layer(n)) {
        if found.len() > 10_000 {
            bail!("the layers of {} have no end", disk.display());
        }
        next = backing(&dir.join(&name))?;
        found.push(name);
    }
    Ok((found, next))
}

/// The lowest file of the disk that is the VM's own: the one that names the image.
pub fn lowest(inst: &Instance) -> Result<PathBuf> {
    let (layers, _) = below(&inst.dir, &inst.disk())?;
    Ok(layers
        .last()
        .map_or_else(|| disk_path(inst), |l| inst.dir.join(l)))
}

/// Every layer a checkpoint needs. Unlike a list of checkpoints for the user, an error if one can't
/// be read.
fn in_checkpoints(inst: &Instance) -> Result<HashSet<String>> {
    use std::io::ErrorKind::{NotADirectory, NotFound};
    let mut needed = HashSet::new();
    let dir = inst.dir.join("checkpoints");
    let entries = match std::fs::read_dir(&dir) {
        Err(e) if e.kind() == NotFound => return Ok(needed),
        entries => entries.with_context(|| format!("read {}", dir.display()))?,
    };
    for e in entries {
        let e = e.with_context(|| format!("read {}", dir.display()))?;
        // An unfinished one.
        if e.file_name().as_encoded_bytes().starts_with(b".") {
            continue;
        }
        let disk = e.path().join(inst.os.disk_name());
        match std::fs::symlink_metadata(&disk) {
            // No checkpoint: there is no disk to restore.
            Err(e) if matches!(e.kind(), NotFound | NotADirectory) => continue,
            found => found.with_context(|| format!("read {}", disk.display()))?,
        };
        let layers = link_of(&disk).and_then(|top| Ok((top, below(&inst.dir, &disk)?.0)));
        let (top, under) = layers.with_context(|| {
            let label = e.file_name();
            format!(
                "checkpoint {} can't be read; if that lasts, delete it",
                label.to_string_lossy()
            )
        })?;
        needed.extend(top);
        needed.extend(under);
    }
    Ok(needed)
}

/// The layers nothing leads to, which can go. An error (a file that can't be read) means that
/// isn't known. Call it with the VM's lock held.
pub fn unused(inst: &Instance) -> Result<Vec<PathBuf>> {
    let mut needed = in_checkpoints(inst)?;
    needed.extend(link_of(&inst.disk())?);
    needed.extend(below(&inst.dir, &inst.disk())?.0);
    let mut unused = vec![];
    for e in std::fs::read_dir(&inst.dir)? {
        let e = e?;
        let name = e.file_name().to_string_lossy().into_owned();
        if is_layer(&name) && !needed.contains(&name) {
            unused.push(e.path());
        }
    }
    if !unused.is_empty() {
        // A merge may just have made them so: what it wrote must outlive a power cut first.
        std::fs::File::open(inst.disk())?.sync_all()?;
    }
    Ok(unused)
}

/// Delete the layers nothing leads to. A running QEMU that still has one open keeps it until it
/// exits. Call it with the VM's lock held.
pub fn sweep(inst: &Instance) {
    if !suited(inst) {
        return;
    }
    match unused(inst) {
        Ok(layers) => {
            for l in layers {
                let _ = std::fs::remove_file(l);
            }
        }
        Err(e) => log!("{}: kept every layer of its disk ({e:#})", inst.name),
    }
}

/// `sweep`, and have a running VM's QEMU merge layers if that is due: `many` of them are too many.
pub fn tidy(inst: &Instance, many: usize) {
    sweep(inst);
    if suited(inst)
        && inst.running()
        && let Err(e) = Qmp::connect(inst).and_then(|mut q| merge_if_due(inst, &mut q, many))
    {
        log!(
            "{}: did not merge the layers of its disk ({e:#})",
            inst.name
        );
    }
}

/// A layer under the disk, as `to_merge` sees it.
struct Below {
    name: String,
    bytes: u64,
    /// It stays when it is merged into the disk: a checkpoint or another VM needs it too.
    kept: bool,
}

/// How many of the layers `below` the disk (topmost first) to merge into it, which holds `disk`
/// bytes: down to the lowest that is worth it, among those nothing else needs; or, once there are
/// `many`, among all, and then all but the lowest few in any case.
fn to_merge(disk: u64, below: &[Below], many: usize) -> usize {
    if below.len() >= many {
        return worth_merging(disk, below).max(below.len().saturating_sub(LEAVE));
    }
    let own = below.iter().take_while(|l| !l.kept).count();
    let n = worth_merging(disk, &below[..own]);
    let bytes: u64 = below[..n].iter().map(|l| l.bytes).sum();
    if bytes >= WORTH_MERGING { n } else { 0 }
}

/// Down to which layer it is worth merging: the lowest with at least half as much above it. So a
/// big one is copied seldom, however many checkpoints are made, and one left holds at least twice
/// what can have replaced its data.
fn worth_merging(disk: u64, below: &[Below]) -> usize {
    let mut above = disk;
    let mut n = 0;
    for (i, layer) in below.iter().enumerate() {
        if layer.bytes / 2 <= above {
            n = i + 1;
        }
        above += layer.bytes;
    }
    n
}

/// How many layers `to_merge` says, how big they are, and what they are on.
fn due(inst: &Instance, disk: &Path, many: usize) -> Result<Option<(usize, u64, String)>> {
    let (layers, image) = below(&inst.dir, disk)?;
    let needed = in_checkpoints(inst)?;
    let mut sized = vec![];
    for name in layers {
        let meta = std::fs::metadata(inst.dir.join(&name))?;
        sized.push(Below {
            bytes: meta.blocks() * 512,
            kept: needed.contains(&name) || meta.nlink() > 1,
            name,
        });
    }
    let n = to_merge(std::fs::metadata(disk)?.blocks() * 512, &sized, many);
    let bytes = sized[..n].iter().map(|l| l.bytes).sum();
    let on = sized.get(n).map(|l| l.name.clone()).or(image);
    Ok(on.filter(|_| n > 0).map(|on| (n, bytes, on)))
}

/// Start QEMU's job that copies layers into the disk while the guest runs, if it is due, there is
/// room, and no other VM of this home has one: each needs the room. A process of its own ends it
/// and deletes the layers. True if a job runs.
fn merge_if_due(inst: &Instance, q: &mut Qmp, many: usize) -> Result<bool> {
    if merge(q)? != Merge::None {
        return end_copied(inst, q);
    }
    let Some(active) = settled(inst, q)? else {
        return Ok(false);
    };
    let Some((n, bytes, backing)) = due(inst, &inst.dir.join(&active.layer), many)? else {
        return Ok(false);
    };
    let lock = inst.dir.join("../../locks/_merge.lock");
    let Some(turn) = crate::instance::try_lock(&lock) else {
        return Ok(false);
    };
    if crate::instance::free_disk_bytes(&inst.dir).is_some_and(|f| f < bytes + (2 << 30)) {
        return Ok(false);
    }
    let Some(base) = node_of(q, &inst.dir.join(&backing))? else {
        return Ok(false);
    };
    q.execute(
        "block-stream",
        Some(json!({
            "job-id": format!("{JOB}{n}"),
            "device": active.device,
            "base-node": base,
            "backing-file": backing,
            // See `end_copied`.
            "auto-finalize": false,
        })),
    )?;
    if let Err(e) = sweep_once_merged(inst, turn) {
        log!(
            "{}: the next start or checkpoint will delete merged layers ({e:#})",
            inst.name
        );
    }
    Ok(true)
}

/// Have a process of its own delete what the merge that now runs leaves: the user is not to wait
/// for it, and may be about to quit this one. It has the lock `turn` as its input, and so holds it.
fn sweep_once_merged(inst: &Instance, turn: std::fs::File) -> Result<()> {
    if cfg!(test) {
        // This program would run all tests.
        return Ok(());
    }
    let mut child = Command::new(crate::host::current_exe()?)
        .args([SWEEP_COMMAND, &inst.name])
        .stdin(turn)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()?;
    // Reap it when it exits.
    std::thread::spawn(move || child.wait());
    Ok(())
}

/// What that process does.
pub fn sweep_merged(name: &str) -> Result<()> {
    let inst = Instance::load(name)?;
    let deadline = Instant::now() + Duration::from_secs(3600);
    // Connecting anew each time, as QEMU serves one connection at a time.
    let runs = || {
        let mut q = Qmp::connect(&inst)?;
        end_copied(&inst, &mut q)
    };
    // One that can't be asked may be busy with a checkpoint, which waits for the merge too.
    while runs().unwrap_or_else(|_| inst.running()) {
        if Instant::now() > deadline {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(300));
    }
    let _lock = inst.lock()?;
    sweep(&inst);
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
enum Merge {
    None,
    /// By so many percent.
    Runs(u64),
    /// Everything in so many layers is copied, and QEMU waits to be told to let go of them.
    Copied(usize),
}

impl Merge {
    fn from_reply(jobs: &Value) -> Self {
        let Some(job) = jobs.as_array().and_then(|j| j.first()) else {
            return Merge::None;
        };
        let layers = job["device"]
            .as_str()
            .and_then(|d| d.strip_prefix(JOB)?.parse().ok());
        match layers {
            Some(n) if job["status"] == "pending" => Merge::Copied(n),
            _ => {
                let of = |k: &str| job[k].as_u64().unwrap_or(0);
                Merge::Runs(of("offset") * 100 / of("len").max(1))
            }
        }
    }
}

fn merge(q: &mut Qmp) -> Result<Merge> {
    Ok(Merge::from_reply(&q.execute("query-block-jobs", None)?))
}

/// End a merge that has copied everything: QEMU then records the disk's new backing file. True if
/// a merge still runs.
fn end_copied(inst: &Instance, q: &mut Qmp) -> Result<bool> {
    if let Merge::Copied(layers) = merge(q)? {
        if let Err(e) = write_out(inst, q, layers) {
            // The layers stay, and so does what the disk needs of them.
            let job = json!({ "device": format!("{JOB}{layers}") });
            let _ = q.execute("block-job-cancel", Some(job));
            return Err(e.context("merging the layers of the disk"));
        }
        let job = json!({ "id": format!("{JOB}{layers}") });
        q.execute("job-finalize", Some(job))?;
    }
    Ok(merge(q)? != Merge::None)
}

/// Have everything that was copied from the topmost `layers` in the disk's file, durably. QEMU keeps
/// the tables that find it in its memory until something asks for a flush, and doesn't tell if that
/// fails: so look.
fn write_out(inst: &Instance, q: &mut Qmp, layers: usize) -> Result<()> {
    let active = active(q)?.context("no disk to flush")?;
    let path = inst.dir.join(&active.layer);
    // Open all along: whatever can't be written from now on is an error of the last sync.
    let file = std::fs::File::open(&path)?;
    // Most of it goes here, where QEMU doesn't have to wait.
    file.sync_all()?;
    q.hmp(&format!("qemu-io {} flush", active.device))?;
    file.sync_all()?;
    if !holds_all_of(&path, layers)? {
        bail!("{} could not be written", path.display());
    }
    Ok(())
}

/// Whether nothing of the `disk` is read from the topmost `layers` under it.
fn holds_all_of(disk: &Path, layers: usize) -> Result<bool> {
    let out = Command::new("qemu-img")
        .args(["map", "-U", "--output=json", "-f", "qcow2"])
        .arg(disk)
        .output()
        .context("run qemu-img")?;
    if !out.status.success() {
        bail!("qemu-img map: {}", String::from_utf8_lossy(&out.stderr));
    }
    let map: Vec<Value> = serde_json::from_slice(&out.stdout).context("qemu-img map")?;
    let from = |e: &Value| e["depth"].as_u64().unwrap_or(1);
    Ok(!map.iter().any(|e| (1..=layers as u64).contains(&from(e))))
}

/// The VM's lock, once a checkpoint can be made: QEMU can't freeze a disk or save memory during a
/// merge. Waits for one without the lock, so that the VM can be stopped meanwhile.
pub fn lock_unmerged(inst: &Instance) -> Result<std::fs::File> {
    let deadline = Instant::now() + WAIT;
    loop {
        while suited(inst)
            && inst.running()
            // Anew each time, as QEMU serves one connection at a time. If it can't be asked, the
            // caller will find out why.
            && let Ok(mut q) = Qmp::connect(inst)
            && merging(inst, &mut q, deadline)?
        {
            drop(q);
            std::thread::sleep(Duration::from_millis(50));
        }
        let lock = inst.lock()?;
        if !inst.running() {
            return Ok(lock);
        }
        // It would refuse a merge, too.
        crate::qemu::end_interrupted_save(inst)?;
        if !suited(inst) {
            return Ok(lock);
        }
        if !must_merge(inst, &mut Qmp::connect(inst)?, deadline)? {
            return Ok(lock);
        }
    }
}

/// Whether a merge still runs; an error after `deadline`. It is never stopped: the next one would
/// copy it all again, and again too slowly.
fn merging(inst: &Instance, q: &mut Qmp, deadline: Instant) -> Result<bool> {
    let runs = end_copied(inst, q)?;
    if runs && Instant::now() > deadline {
        let done = match merge(q)? {
            Merge::Runs(percent) => percent,
            _ => 100,
        };
        bail!(
            "the files of {}'s disk are being merged ({done}% done), and it can't have a \
             checkpoint before that ends. The VM runs on; try again in a few minutes",
            inst.name
        );
    }
    Ok(runs)
}

/// Whether a checkpoint has to wait for a merge: one that runs, or one started here because there
/// are too many layers. With the VM's lock held, none starts after this.
fn must_merge(inst: &Instance, q: &mut Qmp, deadline: Instant) -> Result<bool> {
    if merging(inst, q, deadline)? {
        return Ok(true);
    }
    if settled(inst, q)?.is_none() || below(&inst.dir, &inst.disk())?.0.len() < MOST {
        return Ok(false);
    }
    if Instant::now() > deadline {
        bail!("the files of {}'s disk could not be merged", inst.name);
    }
    log!("{}: merging the files of its disk first", inst.name);
    if !merge_if_due(inst, q, MERGE_AT)? {
        bail!(
            "{}'s disk is made of {MOST} files, which have to be merged before another \
             checkpoint, but there is no room for that now, or another VM's are being \
             merged. Free disk space (deleting checkpoints helps) or try again later",
            inst.name
        );
    }
    Ok(true)
}

/// The drive of a running VM that is its disk, and the layer it writes to.
struct Active {
    device: String,
    layer: String,
}

/// None for a VM whose QEMU has the disk open under another name, as an agentpc without layers
/// starts it.
fn active(q: &mut Qmp) -> Result<Option<Active>> {
    let drives = q.execute("query-block", None)?;
    Ok(drives.as_array().into_iter().flatten().find_map(|d| {
        let layer = format!("{}.qcow2", d["inserted"]["node-name"].as_str()?);
        is_layer(&layer).then_some(Active {
            device: d["device"].as_str().filter(|d| !d.is_empty())?.into(),
            layer,
        })
    }))
}

/// `active`, and `disk.qcow2` leads there again if a checkpoint was cut off at its switch. Only with
/// the VM's lock held: a restore moves that link too.
fn settled(inst: &Instance, q: &mut Qmp) -> Result<Option<Active>> {
    let found = active(q)?;
    if let Some(active) = &found
        && link_of(&inst.disk())?.is_some_and(|l| l != active.layer)
    {
        point_disk_at(inst, &active.layer)?;
    }
    Ok(found)
}

/// `settled` for a VM that an operation finds running. Call it with the VM's lock held.
pub fn settle(inst: &Instance) {
    if suited(inst)
        && let Err(e) = Qmp::connect(inst).and_then(|mut q| settled(inst, &mut q))
    {
        log!("{}: could not look at its disk ({e:#})", inst.name);
    }
}

/// The name of the qcow2 node that is the file `path`: one QEMU found under the disk when it started,
/// which it names itself, or a layer since.
fn node_of(q: &mut Qmp, path: &Path) -> Result<Option<String>> {
    let layer = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let path = std::fs::canonicalize(path)?;
    let nodes = q.execute("query-named-block-nodes", Some(json!({ "flat": true })))?;
    Ok(nodes.as_array().into_iter().flatten().find_map(|n| {
        let name = n["node-name"].as_str()?;
        let same = n["drv"] == "qcow2"
            && (is_layer(layer) && name == node(layer)
                || std::fs::canonicalize(n["file"].as_str()?).is_ok_and(|f| f == path));
        same.then(|| name.into())
    }))
}

/// Create an empty overlay on `backing` (a layer of this VM), durably, and return its name.
fn overlay_on(inst: &Instance, backing: &str) -> Result<String> {
    let name = new_name()?;
    let path = inst.dir.join(&name);
    crate::qcow2::create_overlay(&path, Path::new(backing))?;
    std::fs::File::open(&path)?.sync_all()?;
    Ok(name)
}

/// A checkpoint being made of a disk that is frozen for it.
pub struct Freeze {
    /// The layer the checkpoint gets.
    layer: String,
    /// The overlay the VM goes on in, and the QEMU drive that has yet to move there.
    next: String,
    device: Option<String>,
}

/// Prepare to freeze the disk. For a VM that is down (`q` is None) this is all there is to do; one
/// that runs has to `switch`, and its lock to be from `lock_unmerged`. None if the disk can only be
/// copied.
pub fn freeze(inst: &Instance, q: Option<&mut Qmp>) -> Result<Option<Freeze>> {
    let (layer, device) = match q {
        Some(q) => {
            let Some(found) = settled(inst, q)? else {
                return Ok(None);
            };
            (found.layer, Some(found.device))
        }
        None => {
            adopt(inst);
            if below(&inst.dir, &inst.disk())?.0.len() >= MOST {
                log!("{}: merging the files of its disk first", inst.name);
                merge_stopped(inst)?;
            }
            match linked(&inst.disk()) {
                Some(layer) => (layer, None),
                None => return Ok(None),
            }
        }
    };
    keep_disk_id(inst)?;
    let next = overlay_on(inst, &layer)?;
    if device.is_none() {
        point_disk_at(inst, &next)?;
    }
    Ok(Some(Freeze {
        layer,
        next,
        device,
    }))
}

/// Merge layers of a VM that is down into one new file. (`qemu-img convert -B` would not: it
/// takes the disk's own file for all there is.)
fn merge_stopped(inst: &Instance) -> Result<()> {
    let Some(top) = linked(&inst.disk()) else {
        return Ok(());
    };
    let Some((_, _, on)) = due(inst, &inst.disk(), MERGE_AT)? else {
        return Ok(());
    };
    // Into an empty overlay, so that the disk is as it was if this is interrupted.
    let merged = overlay_on(inst, &top)?;
    let path = inst.dir.join(&merged);
    crate::ops::run(
        "qemu-img",
        &[
            "rebase",
            "-f",
            "qcow2",
            "-b",
            &on,
            "-F",
            "qcow2",
            &path.to_string_lossy(),
        ],
    )?;
    std::fs::File::open(&path)?.sync_all()?;
    keep_disk_id(inst)?;
    point_disk_at(inst, &merged)
}

impl Freeze {
    /// Have the VM's QEMU go on in the new overlay. The VM must be paused, and its disk flushed.
    pub fn switch(&self, inst: &Instance, q: &mut Qmp) -> Result<()> {
        let Some(device) = &self.device else {
            return Ok(());
        };
        // First, and at the last moment: an agentpc without layers takes a running VM's disk for
        // what `disk.qcow2` leads to.
        point_disk_at(inst, &self.next)?;
        let switched = q.execute(
            "blockdev-snapshot-sync",
            Some(json!({
                "device": device,
                "snapshot-file": inst.dir.join(&self.next).to_string_lossy(),
                "snapshot-node-name": node(&self.next),
                "format": "qcow2",
                "mode": "existing",
            })),
        );
        match switched {
            Ok(_) => Ok(()),
            // `settled` puts `disk.qcow2` back if QEMU didn't switch after all. If even that isn't
            // known, it is right as it is for a start.
            Err(e) => match settled(inst, q) {
                Ok(Some(a)) if a.layer == self.next => Ok(()),
                _ => Err(e),
            },
        }
    }

    /// The frozen file.
    pub fn file(&self, inst: &Instance) -> PathBuf {
        inst.dir.join(&self.layer)
    }

    /// Give the checkpoint being made in `dir` (in `checkpoints/`) the frozen layer as its disk.
    pub fn save_in(&self, inst: &Instance, dir: &Path) -> Result<()> {
        link_checkpoint(&dir.join(inst.os.disk_name()), &self.layer)
    }
}

fn link_checkpoint(disk: &Path, layer: &str) -> Result<()> {
    std::os::unix::fs::symlink(Path::new("../..").join(layer), disk)
        .with_context(|| format!("link {}", disk.display()))
}

/// The disk of a checkpoint of this VM as a layer. One a copy was made for gets a second name, as
/// one.
fn layer_of(inst: &Instance, checkpoint_disk: &Path) -> Result<String> {
    if let Some(layer) = linked(checkpoint_disk) {
        return Ok(layer);
    }
    let name = new_name()?;
    std::fs::hard_link(checkpoint_disk, inst.dir.join(&name))?;
    Ok(name)
}

/// A new overlay on a checkpoint's disk, for `use_restored`. The VM can run on meanwhile.
pub fn restored(inst: &Instance, checkpoint_disk: &Path) -> Result<String> {
    overlay_on(inst, &layer_of(inst, checkpoint_disk)?)
}

/// Make `overlay` (from `restored`) the disk of the VM, which is down. It is another disk then.
pub fn use_restored(inst: &Instance, overlay: &str) -> Result<()> {
    std::fs::write(inst.dir.join(DISK_ID), random_id()?)?;
    point_disk_at(inst, overlay)
}

/// Give the new VM `inst` an overlay on the checkpoint disk `disk` of the VM whose directory is
/// `source`: it gets names of its own for the files, so it doesn't matter what happens to the
/// source's.
pub fn share(source: &Path, disk: &Path, inst: &Instance) -> Result<()> {
    share_below(source, disk, inst)?;
    let top = match linked(disk) {
        Some(layer) => layer,
        None => new_name()?,
    };
    // Not of the link itself.
    std::fs::hard_link(std::fs::canonicalize(disk)?, inst.dir.join(&top))?;
    let overlay = overlay_on(inst, &top)?;
    point_disk_at(inst, &overlay)
}

/// `share` for the layers under `disk` only, for a copy of the disk itself.
pub fn share_below(source: &Path, disk: &Path, inst: &Instance) -> Result<()> {
    for layer in below(source, disk)?.0 {
        let (from, to) = (source.join(&layer), inst.dir.join(&layer));
        if std::fs::hard_link(&from, &to).is_err() {
            crate::host::copy_file(&from, &to)?;
        }
    }
    Ok(())
}

/// Record which disk this is, before its file changes though it stays the same disk.
fn keep_disk_id(inst: &Instance) -> Result<()> {
    let path = inst.dir.join(DISK_ID);
    if path.exists() {
        return Ok(());
    }
    let id = crate::jobs::disk_id(&inst.dir);
    let tmp = inst.dir.join(".disk-id.tmp");
    std::fs::write(&tmp, id)?;
    std::fs::rename(tmp, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jobs::vm_generation;

    fn tool(cmd: &str, args: &[&str]) -> Option<String> {
        let out = Command::new(cmd).args(args).output().ok()?;
        assert!(out.status.success(), "{cmd} {args:?}: {out:?}");
        Some(String::from_utf8(out.stdout).unwrap())
    }

    /// `<root>/images/ubuntu-24.04.qcow2` (1 MB of 1s) and the instances `a`, whose disk is an
    /// overlay on it as `ops::clone_disk` makes one, and the empty `b`. None without QEMU's tools.
    fn fixture(name: &str) -> Option<(PathBuf, Instance, Instance)> {
        if crate::host::MACOS {
            // `suited` never layers a Mac's disks, so these paths can't run here.
            eprintln!("a Mac's disks are never layered; skipped");
            return None;
        }
        if crate::qemu::which("qemu-img").is_none() || crate::qemu::which("qemu-io").is_none() {
            eprintln!("no qemu-img and qemu-io here; skipped");
            return None;
        }
        let root = std::env::temp_dir().join(format!("agentpc-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("images")).unwrap();
        let base = root.join("images/ubuntu-24.04.qcow2");
        let base = base.to_str().unwrap();
        tool("qemu-img", &["create", "-q", "-f", "qcow2", base, "64M"]);
        tool("qemu-io", &["-c", "write -P 1 0 1M", base]);
        let image: crate::instance::Image = "ubuntu".parse().unwrap();
        let at = |name: &str| {
            let dir = root.join("instances").join(name);
            std::fs::create_dir_all(dir.join("checkpoints")).unwrap();
            Instance {
                name: name.into(),
                os: image.os,
                image: image.clone(),
                slot: 1,
                dir,
            }
        };
        let (a, b) = (at("a"), at("b"));
        let disk = a.disk();
        let backing = ["-b", "../../images/ubuntu-24.04.qcow2", "-F", "qcow2"];
        let mut args = vec!["create", "-q", "-f", "qcow2"];
        args.extend(backing);
        args.push(disk.to_str().unwrap());
        tool("qemu-img", &args);
        Some((root, a, b))
    }

    /// Write `byte` to the 64 KB block `block` of the VM's disk.
    fn write(inst: &Instance, block: u32, byte: u8) {
        let command = format!("write -P {byte} {}k 64k", block * 64);
        tool("qemu-io", &["-c", &command, inst.disk().to_str().unwrap()]);
    }

    /// Assert that the first blocks of the VM's disk hold `bytes`.
    fn holds(inst: &Instance, bytes: &[u8]) {
        for (block, byte) in bytes.iter().enumerate() {
            let command = format!("read -P {byte} {}k 64k", block * 64);
            let disk = inst.disk();
            let said = tool("qemu-io", &["-r", "-c", &command, disk.to_str().unwrap()]).unwrap();
            assert!(!said.contains("failed"), "block {block} != {byte}: {said}");
        }
    }

    fn checkpoint(inst: &Instance, label: &str) {
        let frozen = freeze(inst, None).unwrap().unwrap();
        let dir = inst.dir.join("checkpoints").join(label);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        frozen.save_in(inst, &dir).unwrap();
        sweep(inst);
    }

    fn restore(inst: &Instance, label: &str) {
        let disk = inst.dir.join("checkpoints").join(label).join("disk.qcow2");
        let overlay = restored(inst, &disk).unwrap();
        use_restored(inst, &overlay).unwrap();
        sweep(inst);
    }

    fn delete(inst: &Instance, label: &str) {
        std::fs::remove_dir_all(inst.dir.join("checkpoints").join(label)).unwrap();
        sweep(inst);
    }

    fn layers(inst: &Instance) -> usize {
        let names = std::fs::read_dir(&inst.dir).unwrap().flatten();
        names
            .filter(|e| is_layer(&e.file_name().to_string_lossy()))
            .count()
    }

    #[test]
    fn checkpoints_freeze_the_disk_and_restores_bring_it_back() {
        let Some((root, a, b)) = fixture("layers") else {
            return;
        };
        write(&a, 0, 2);
        checkpoint(&a, "one");
        write(&a, 0, 3);
        write(&a, 1, 3);
        checkpoint(&a, "two");
        write(&a, 0, 4);
        holds(&a, &[4, 3, 1]);
        assert_eq!(layers(&a), 3);
        assert_eq!(crate::ops::checkpoints(&a).len(), 2);
        restore(&a, "one");
        holds(&a, &[2, 1, 1]);
        assert_eq!(layers(&a), 3, "the abandoned disk is deleted");
        restore(&a, "two");
        holds(&a, &[3, 3, 1]);

        // A VM of its own from a checkpoint, which survives its source's end.
        let disk = a.dir.join("checkpoints/two/disk.qcow2");
        share(&a.dir, &disk, &b).unwrap();
        write(&b, 2, 9);
        holds(&a, &[3, 3, 1]);
        // `one` is under both `two` and the disk, so its data stays with it gone.
        delete(&a, "one");
        assert_eq!(layers(&a), 3);
        holds(&a, &[3, 3, 1]);
        std::fs::remove_dir_all(&a.dir).unwrap();
        holds(&b, &[3, 3, 9]);

        // The home can move, as every name in it is relative.
        let moved = root.with_extension("moved");
        let _ = std::fs::remove_dir_all(&moved);
        std::fs::rename(&root, &moved).unwrap();
        let b = Instance {
            dir: moved.join("instances/b"),
            ..b
        };
        holds(&b, &[3, 3, 9]);
        assert_all_used(&b);
        std::fs::remove_dir_all(moved).unwrap();
    }

    fn assert_all_used(inst: &Instance) {
        assert_eq!(unused(inst).unwrap(), Vec::<PathBuf>::new());
    }

    #[test]
    fn an_interrupted_checkpoint_loses_nothing() {
        let Some((root, a, _)) = fixture("layers-cut") else {
            return;
        };
        adopt(&a);
        let written_by_qemu = disk_path(&a);
        // Cut off before QEMU was told to go on in the new overlay: it writes to the old file.
        let frozen = freeze(&a, None).unwrap().unwrap();
        tool(
            "qemu-io",
            &["-c", "write -P 7 0 64k", written_by_qemu.to_str().unwrap()],
        );
        assert_eq!(frozen.file(&a), written_by_qemu);
        holds(&a, &[7, 1]);
        sweep(&a);
        holds(&a, &[7, 1]);
        // An overlay that was never used goes; so does all of a restore cut off before its switch.
        overlay_on(&a, &frozen.next).unwrap();
        assert_eq!(layers(&a), 3);
        sweep(&a);
        assert_eq!(layers(&a), 2);
        // A layer that can't be read may name others: then nothing is deleted.
        std::fs::write(a.dir.join("layer-0.qcow2"), "").unwrap();
        std::fs::write(&written_by_qemu, "gone").unwrap();
        sweep(&a);
        assert_eq!(layers(&a), 3);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_checkpoint_made_by_copying_is_restored_without_a_copy() {
        let Some((root, a, b)) = fixture("layers-old") else {
            return;
        };
        write(&a, 0, 2);
        let old = a.dir.join("checkpoints/old");
        std::fs::create_dir_all(&old).unwrap();
        std::fs::copy(a.disk(), old.join("disk.qcow2")).unwrap();
        write(&a, 0, 3);
        restore(&a, "old");
        write(&a, 1, 5);
        holds(&a, &[2, 5]);
        restore(&a, "old");
        holds(&a, &[2, 1]);
        share(&a.dir, &old.join("disk.qcow2"), &b).unwrap();
        delete(&a, "old");
        holds(&a, &[2, 1]);
        holds(&b, &[2, 1]);
        std::fs::remove_dir_all(root).unwrap();
    }

    /// As agentpc versions without layers restore one: they copy the checkpoint's disk over the
    /// VM's.
    #[test]
    fn older_versions_can_restore_a_layered_checkpoint() {
        let Some((root, a, _)) = fixture("layers-back") else {
            return;
        };
        write(&a, 0, 2);
        checkpoint(&a, "one");
        write(&a, 0, 3);
        checkpoint(&a, "two");
        let copy = a.dir.join(".disk.restore");
        std::fs::copy(a.dir.join("checkpoints/two/disk.qcow2"), &copy).unwrap();
        std::fs::rename(copy, a.disk()).unwrap();
        holds(&a, &[3, 1]);
        write(&a, 0, 4);
        // And this one goes on from there.
        checkpoint(&a, "three");
        restore(&a, "two");
        holds(&a, &[3, 1]);
        restore(&a, "three");
        holds(&a, &[4, 1]);
        assert_all_used(&a);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn many_layers_of_a_stopped_vm_become_one() {
        let Some((root, a, _)) = fixture("layers-many") else {
            return;
        };
        for i in 0..MOST {
            write(&a, i as u32 % 4, 10 + i as u8);
            checkpoint(&a, "again");
        }
        assert_eq!(below(&a.dir, &a.disk()).unwrap().0.len(), MOST);
        write(&a, 9, 99);
        checkpoint(&a, "again");
        assert!(layers(&a) <= LEAVE + 2, "{} layers", layers(&a));
        holds(&a, &[38, 39, 40, 41, 1, 1, 1, 1, 1, 99]);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_checkpoint_keeps_the_disks_identity_and_a_restore_changes_it() {
        let Some((root, a, _)) = fixture("layers-id") else {
            return;
        };
        let first = vm_generation(&a.dir, 1);
        adopt(&a);
        assert_eq!(vm_generation(&a.dir, 1), first);
        checkpoint(&a, "one");
        checkpoint(&a, "two");
        assert_eq!(vm_generation(&a.dir, 1), first);
        restore(&a, "one");
        let second = vm_generation(&a.dir, 1);
        assert_ne!(second, first);
        checkpoint(&a, "two");
        assert_eq!(vm_generation(&a.dir, 1), second);
        restore(&a, "one");
        let third = vm_generation(&a.dir, 1);
        assert!(third != second && third != first);
        // An agentpc without layers restores or resets by replacing the disk, before and after the
        // VM starts under this one.
        let copy = a.dir.join(".disk.restore");
        std::fs::copy(a.disk(), &copy).unwrap();
        std::fs::rename(copy, a.disk()).unwrap();
        let fourth = vm_generation(&a.dir, 1);
        assert_ne!(fourth, third);
        adopt(&a);
        assert_eq!(vm_generation(&a.dir, 1), fourth);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn layers_are_merged_when_that_is_worth_it_or_they_are_many() {
        let big = WORTH_MERGING;
        let merged = |disk: u64, bytes: &[u64], kept: &[usize], many: usize| {
            let layer = |(i, b): (usize, &u64)| Below {
                name: i.to_string(),
                bytes: *b,
                kept: kept.contains(&i),
            };
            let below: Vec<Below> = bytes.iter().enumerate().map(layer).collect();
            to_merge(disk, &below, many)
        };
        assert_eq!(merged(0, &[], &[], 8), 0);
        assert_eq!(merged(big, &[big], &[], 8), 1);
        // Needed by a checkpoint or another VM, too little, or much with little above it.
        assert_eq!(merged(big, &[big], &[0], 8), 0);
        assert_eq!(merged(big, &[1, 1], &[], 8), 0);
        assert_eq!(merged(1, &[big], &[], 8), 0);
        assert_eq!(merged(big, &[big, big, big], &[1], 8), 1);
        // Many: whoever needs them, but no big one again and again.
        assert_eq!(merged(1, &[1; 8], &[0, 5], 8), 8);
        assert_eq!(merged(1, &[1, 1, 1, 1, 1, 1, 1, big], &[7], 8), 7);
        assert_eq!(
            merged(1, &[4, 16, 64, 256, 1024, 4096, 16384, 65536], &[7], 8),
            4
        );
        assert_eq!(merged(1, &[1; 7], &[0], 8), 0);
    }

    /// However much is written between checkpoints, and whether they stay or go: the layers stay
    /// few, and what is copied for that, and what is kept that nothing needs, in proportion.
    #[test]
    fn merging_ends_with_few_layers_whatever_is_written() {
        let sizes = [1, 5, 300, 4096, 20_000].map(|mb: u64| mb << 20);
        let mut random = 7u64;
        for case in 0..200 {
            let (mut below, mut disk) = (Vec::<Below>::new(), 0);
            let (mut written, mut copied) = (0, 0);
            for i in 0..400 {
                random = random
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                let small = sizes[(random >> 40) as usize % (1 + case % sizes.len())];
                let bytes = if i == 0 { 20_000 << 20 } else { small };
                disk += bytes;
                written += bytes;
                below.insert(
                    0,
                    Below {
                        name: i.to_string(),
                        bytes: disk,
                        kept: random >> 60 < 12,
                    },
                );
                disk = 0;
                assert!(below.len() <= MERGE_AT);
                let n = to_merge(disk, &below, MERGE_AT);
                disk = below.drain(..n).map(|l| l.bytes).sum();
                copied += disk;
                assert!(below.len() < MERGE_AT);
            }
            assert!(copied <= 6 * written, "{case}: {copied} for {written}");
        }
    }

    /// A real QEMU with the disk of `inst` and nothing else, started as `qemu::launch` does.
    struct Running {
        qemu: std::process::Child,
        q: Qmp,
    }

    impl Running {
        fn start(inst: &Instance) -> Option<Self> {
            let qemu = crate::qemu::which("qemu-system-x86_64")?;
            adopt(inst);
            let disk = disk_path(inst);
            let socket = inst.dir.join("qmp");
            let _ = std::fs::remove_file(&socket);
            let option = node_option(&disk);
            assert!(!option.is_empty());
            let qemu = Command::new(qemu)
                .args([
                    "-machine",
                    "none",
                    "-nodefaults",
                    "-display",
                    "none",
                    "-qmp",
                ])
                .arg(format!("unix:{},server=on,wait=off", socket.display()))
                .arg("-drive")
                .arg(format!(
                    "file={},if=none,id=d,format=qcow2{option}",
                    disk.display()
                ))
                .stdout(Stdio::null())
                .spawn()
                .unwrap();
            // Also of every later call.
            let deadline = Instant::now() + Duration::from_secs(240);
            let q = loop {
                match Qmp::connect_path_until(&socket, deadline) {
                    Ok(q) => break q,
                    Err(e) if Instant::now() > deadline => panic!("{e:#}"),
                    Err(_) => std::thread::sleep(Duration::from_millis(20)),
                }
            };
            Some(Self { qemu, q })
        }

        fn write(&mut self, block: u32, byte: u8) {
            let command = format!("qemu-io d \"write -q -P {byte} {}k 64k\"", block * 64);
            assert_eq!(self.q.hmp(&command).unwrap(), "");
        }

        /// As `ops::checkpoint` makes one.
        fn checkpoint(&mut self, inst: &Instance, label: &str) -> Result<()> {
            let deadline = Instant::now() + WAIT;
            while must_merge(inst, &mut self.q, deadline)? {
                std::thread::sleep(Duration::from_millis(5));
            }
            let frozen = freeze(inst, Some(&mut self.q))?.context("no layers")?;
            frozen.switch(inst, &mut self.q)?;
            let dir = inst.dir.join("checkpoints").join(label);
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir)?;
            frozen.save_in(inst, &dir)
        }

        fn merged(&mut self, inst: &Instance) {
            let deadline = Instant::now() + Duration::from_secs(60);
            while merging(inst, &mut self.q, deadline).unwrap() {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }

    impl Drop for Running {
        fn drop(&mut self) {
            let _ = self.qemu.kill();
            let _ = self.qemu.wait();
        }
    }

    #[test]
    fn a_running_vm_keeps_few_layers_and_all_its_data() {
        let Some((root, a, _)) = fixture("layers-run") else {
            return;
        };
        let Some(mut vm) = Running::start(&a) else {
            return;
        };
        let mut most = 0;
        for i in 0..30u8 {
            vm.write(u32::from(i % 20), 50 + i);
            vm.checkpoint(&a, &format!("c{i}")).unwrap();
            // The turn of the last merge ends with its helper.
            let lock = root.join("locks/_merge.lock");
            assert!(!lock.exists() || crate::instance::freed(&lock));
            merge_if_due(&a, &mut vm.q, MERGE_AT).unwrap();
            vm.merged(&a);
            sweep(&a);
            most = most.max(below(&a.dir, &a.disk()).unwrap().0.len());
        }
        assert!(most < MERGE_AT, "{most}");
        // Killed: what is on disk counts.
        drop(vm);
        let now: Vec<u8> = (0..20)
            .map(|b| if b < 10 { 70 + b } else { 50 + b })
            .collect();
        holds(&a, &now);
        restore(&a, "c12");
        let then: Vec<u8> = (0..13).map(|b| 50 + b).chain([1, 1, 1]).collect();
        holds(&a, &then);
        std::fs::remove_dir_all(root).unwrap();
    }

    /// QEMU cuts what it says of a file short once 20 or so are under it.
    #[test]
    fn a_long_chain_is_still_known_and_merged() {
        let Some((root, a, _)) = fixture("layers-long") else {
            return;
        };
        let Some(mut vm) = Running::start(&a) else {
            return;
        };
        for i in 0..MOST as u8 {
            vm.write(u32::from(i % 4), 10 + i);
            vm.checkpoint(&a, "again").unwrap();
        }
        assert_eq!(below(&a.dir, &a.disk()).unwrap().0.len(), MOST);
        assert!(active(&mut vm.q).unwrap().is_some());
        // Another VM's merge: no checkpoint, and nothing lost.
        let lock = root.join("locks/_merge.lock");
        let turn = crate::instance::try_lock(&lock).unwrap();
        let e = vm.checkpoint(&a, "again").unwrap_err().to_string();
        assert!(e.contains("another VM's are being merged"), "{e}");
        drop(turn);
        assert!(crate::instance::freed(&lock));
        vm.checkpoint(&a, "again").unwrap();
        sweep(&a);
        assert!(layers(&a) <= LEAVE + 2);
        drop(vm);
        holds(&a, &[38, 39, 40, 41]);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_checkpoint_ends_the_merge_it_finds() {
        let Some((root, a, _)) = fixture("layers-slow") else {
            return;
        };
        let Some(mut vm) = Running::start(&a) else {
            return;
        };
        for i in 0..MERGE_AT as u8 {
            vm.write(u32::from(i), 10 + i);
            vm.checkpoint(&a, "again").unwrap();
        }
        assert!(merge_if_due(&a, &mut vm.q, MERGE_AT).unwrap());
        let soon = Instant::now() + Duration::from_secs(60);
        while merge(&mut vm.q).unwrap() != Merge::Copied(MERGE_AT) {
            assert!(Instant::now() < soon);
        }
        vm.write(9, 9);
        vm.checkpoint(&a, "last").unwrap();
        assert_eq!(merge(&mut vm.q).unwrap(), Merge::None);
        assert_eq!(below(&a.dir, &a.disk()).unwrap().0.len(), 1);
        drop(vm);
        holds(&a, &[10, 11, 12, 13, 14, 15, 16, 17, 1, 9]);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_merge_that_is_not_written_out_is_seen() {
        let Some((root, a, _)) = fixture("layers-flush") else {
            return;
        };
        let Some(mut vm) = Running::start(&a) else {
            return;
        };
        for i in 0..MERGE_AT as u8 {
            vm.write(u32::from(i), 10 + i);
            vm.checkpoint(&a, "again").unwrap();
        }
        assert!(merge_if_due(&a, &mut vm.q, MERGE_AT).unwrap());
        let soon = Instant::now() + Duration::from_secs(60);
        while merge(&mut vm.q).unwrap() != Merge::Copied(MERGE_AT) {
            assert!(Instant::now() < soon);
        }
        // As after a flush that failed: QEMU has the tables in its memory only.
        let disk = disk_path(&a);
        assert!(!holds_all_of(&disk, MERGE_AT).unwrap());
        write_out(&a, &mut vm.q, MERGE_AT).unwrap();
        assert!(holds_all_of(&disk, MERGE_AT).unwrap());
        drop(vm);
        std::fs::remove_dir_all(root).unwrap();
    }

    /// An agentpc without layers copies `disk.qcow2` of a running VM for a checkpoint.
    #[test]
    fn the_link_leads_to_what_a_running_vm_writes() {
        let Some((root, a, _)) = fixture("layers-link") else {
            return;
        };
        let Some(mut vm) = Running::start(&a) else {
            return;
        };
        let written = linked(&a.disk());
        // Until the switch, which follows the save of the memory.
        let frozen = freeze(&a, Some(&mut vm.q)).unwrap().unwrap();
        assert_eq!(linked(&a.disk()), written);
        // QEMU refuses it: the overlay is gone.
        std::fs::remove_file(a.dir.join(&frozen.next)).unwrap();
        assert!(frozen.switch(&a, &mut vm.q).is_err());
        assert_eq!(linked(&a.disk()), written);
        // Cut off right before it: the next one finds out.
        let next = overlay_on(&a, written.as_ref().unwrap()).unwrap();
        point_disk_at(&a, &next).unwrap();
        vm.write(0, 5);
        // Not the end of a merge, which another process sees to while a restore may move the link.
        write_out(&a, &mut vm.q, 0).unwrap();
        assert_eq!(linked(&a.disk()), Some(next));
        vm.checkpoint(&a, "one").unwrap();
        assert_ne!(linked(&a.disk()), written);
        assert_eq!(linked(&a.dir.join("checkpoints/one/disk.qcow2")), written);
        vm.write(0, 6);
        drop(vm);
        restore(&a, "one");
        holds(&a, &[5]);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn nothing_is_deleted_unless_every_checkpoint_can_be_read() {
        let Some((root, a, _)) = fixture("layers-unread") else {
            return;
        };
        checkpoint(&a, "one");
        write(&a, 0, 3);
        checkpoint(&a, "two");
        restore(&a, "one");
        let dir = a.dir.join("checkpoints");
        let away = a.dir.join("away");
        assert_eq!(layers(&a), 3);
        // Neither a directory that is no directory, nor a disk that can't be looked at.
        std::fs::rename(&dir, &away).unwrap();
        std::fs::write(&dir, "").unwrap();
        assert!(unused(&a).is_err());
        std::fs::remove_file(&dir).unwrap();
        std::fs::rename(&away, &dir).unwrap();
        std::fs::rename(dir.join("two"), &away).unwrap();
        std::os::unix::fs::symlink("two", dir.join("two")).unwrap();
        assert!(unused(&a).is_err());
        std::fs::remove_file(dir.join("two")).unwrap();
        // Half of a checkpoint that was being deleted needs nothing, and an unfinished one neither.
        std::fs::create_dir(dir.join("two")).unwrap();
        std::fs::create_dir(dir.join(".partial-three")).unwrap();
        assert_eq!(unused(&a).unwrap().len(), 1);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn layers_another_vm_shares_are_not_copied_unless_they_are_many() {
        let Some((root, a, b)) = fixture("layers-shared") else {
            return;
        };
        let much = |i: u32| {
            let args = format!("write -P {} 0 40M", 5 + i);
            tool("qemu-io", &["-c", &args, a.disk().to_str().unwrap()]);
        };
        much(0);
        checkpoint(&a, "one");
        much(1);
        checkpoint(&a, "two");
        much(2);
        let two = a.dir.join("checkpoints/two/disk.qcow2");
        share(&a.dir, &two, &b).unwrap();
        delete(&a, "one");
        delete(&a, "two");
        assert_eq!(due(&a, &disk_path(&a), MERGE_AT).unwrap(), None);
        std::fs::remove_dir_all(&b.dir).unwrap();
        let (n, _, on) = due(&a, &disk_path(&a), MERGE_AT).unwrap().unwrap();
        assert_eq!((n, on.as_str()), (2, "../../images/ubuntu-24.04.qcow2"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_merge_is_over_only_when_no_job_is_left() {
        let told = |jobs: Value| Merge::from_reply(&jobs);
        let job = |status: &str| json!([{ "device": "agentpc-merge-3", "status": status, "offset": 5, "len": 20 }]);
        assert_eq!(told(json!([])), Merge::None);
        assert_eq!(told(job("running")), Merge::Runs(25));
        assert_eq!(told(job("pending")), Merge::Copied(3));
    }
}
