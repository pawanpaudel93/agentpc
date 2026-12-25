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
//! - `disk.qcow2` moves to a new overlay before QEMU does. Whatever is interrupted in between,
//!   an empty overlay on the file QEMU still writes to shows the same data.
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

/// More layers than this under the disk are merged into it in the background: each costs QEMU
/// a file, a cache and a lookup on reads, and keeps what later ones have overwritten.
pub const MERGE_AT: usize = 8;

/// The same for a VM that was just started. A restore brings back the layers its checkpoint has,
/// and one that is restored for each task shouldn't have them all copied each time.
pub const MERGE_STARTED_AT: usize = 16;

/// A checkpoint of a disk with this many layers waits for that merge first.
const MOST: usize = 32;

/// Layers no checkpoint needs are merged into the disk from this size on.
const WORTH_MERGING: u64 = 64 << 20;

/// The hidden command `sweep_once_merged` runs.
pub const SWEEP_COMMAND: &str = "__sweep-merged";

/// The QEMU block job that merges layers.
const JOB: &str = "agentpc-merge";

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
fn suited(inst: &Instance) -> bool {
    !crate::host::MACOS && !inst.os.in_vz() && !inst.name.starts_with('_')
}

/// Whether a checkpoint, restore or copy of this VM's disk should use layers: a plain copy would
/// be a whole one, and the file system has hard links.
pub fn wanted(inst: &Instance) -> bool {
    let home = crate::instance::home();
    suited(inst) && !crate::host::copies_are_free(&home) && crate::host::has_hard_links(&home)
}

/// The layer the link `p` leads to, by name.
fn linked(p: &Path) -> Option<String> {
    let to = std::fs::read_link(p).ok()?;
    to.file_name()?
        .to_str()
        .filter(|n| is_layer(n))
        .map(String::from)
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

/// Every layer a checkpoint needs.
fn in_checkpoints(inst: &Instance) -> Result<HashSet<String>> {
    let mut needed = HashSet::new();
    for label in crate::ops::checkpoints(inst) {
        let disk = inst
            .dir
            .join("checkpoints")
            .join(label)
            .join(inst.os.disk_name());
        needed.extend(linked(&disk));
        needed.extend(below(&inst.dir, &disk)?.0);
    }
    Ok(needed)
}

/// The layers nothing leads to, which can go. An error (a file that can't be read) means that isn't
/// known.
/// Call it with the VM's lock held.
pub fn unused(inst: &Instance) -> Result<Vec<PathBuf>> {
    let mut needed = in_checkpoints(inst)?;
    needed.extend(linked(&inst.disk()));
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

/// How many of the layers `below` the disk (topmost first) to merge into it: those down to the
/// first one a checkpoint needs, as what is under that is needed too; or all, once there are `many`.
fn to_merge(below: &[(String, u64)], needed: &HashSet<String>, many: usize) -> usize {
    if below.len() >= many {
        return below.len();
    }
    let own = below
        .iter()
        .take_while(|(name, _)| !needed.contains(name))
        .count();
    let bytes: u64 = below[..own].iter().map(|(_, bytes)| bytes).sum();
    if bytes >= WORTH_MERGING { own } else { 0 }
}

/// Start QEMU's job that copies layers into the disk while the guest runs, if it is due and there
/// is room. A process of its own ends it and deletes the layers. True if a job runs.
fn merge_if_due(inst: &Instance, q: &mut Qmp, many: usize) -> Result<bool> {
    let (layers, image) = below(&inst.dir, &inst.disk())?;
    if layers.is_empty() {
        return Ok(false);
    }
    if merge(q)? != Merge::None {
        return end_copied(inst, q);
    }
    let Some(active) = active(inst, q)? else {
        return Ok(false);
    };
    if Some(&active.layer) != linked(&inst.disk()).as_ref() {
        return Ok(false);
    }
    let sized: Vec<(String, u64)> = layers
        .into_iter()
        .map(|l| {
            let bytes = std::fs::metadata(inst.dir.join(&l)).map_or(0, |m| m.blocks() * 512);
            (l, bytes)
        })
        .collect();
    let n = to_merge(&sized, &in_checkpoints(inst)?, many);
    let bytes: u64 = sized[..n].iter().map(|(_, bytes)| bytes).sum();
    let room = crate::instance::free_disk_bytes(&inst.dir).is_none_or(|f| f > bytes + (2 << 30));
    if n == 0 || !room {
        return Ok(false);
    }
    let Some(backing) = sized.get(n).map(|(l, _)| l.clone()).or(image) else {
        return Ok(false);
    };
    let Some(node) = node_of(q, &inst.dir.join(&backing))? else {
        return Ok(false);
    };
    q.execute(
        "block-stream",
        Some(json!({
            "job-id": JOB,
            "device": active.device,
            "base-node": node,
            "backing-file": backing,
            // See `end_copied`.
            "auto-finalize": false,
        })),
    )?;
    if let Err(e) = sweep_once_merged(inst) {
        log!(
            "{}: the next start or checkpoint will delete merged layers ({e:#})",
            inst.name
        );
    }
    Ok(true)
}

/// Have a process of its own delete what the merge that now runs leaves: the user is not to wait
/// for it, and may be about to quit this one.
fn sweep_once_merged(inst: &Instance) -> Result<()> {
    let mut child = Command::new(crate::host::current_exe()?)
        .args([SWEEP_COMMAND, &inst.name])
        .stdin(Stdio::null())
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
    // Connecting anew each time, as QEMU serves one connection at a time. No answer means that the
    // VM is down.
    let running = || {
        let mut q = Qmp::connect(&inst)?;
        end_copied(&inst, &mut q)
    };
    while running().unwrap_or(false) {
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
    Runs,
    /// Everything is copied, and QEMU waits to be told to let go of the layers.
    Copied,
}

impl Merge {
    fn from_reply(jobs: &Value) -> Self {
        match jobs.as_array().and_then(|j| j.first()) {
            None => Merge::None,
            Some(job) if job["status"] == "pending" => Merge::Copied,
            Some(_) => Merge::Runs,
        }
    }
}

fn merge(q: &mut Qmp) -> Result<Merge> {
    Ok(Merge::from_reply(&q.execute("query-block-jobs", None)?))
}

/// End a merge that has copied everything: QEMU then records the disk's new backing file. The
/// copies are written out first, as QEMU keeps the tables that find them in its memory until
/// something asks for a flush. True if a merge still runs.
fn end_copied(inst: &Instance, q: &mut Qmp) -> Result<bool> {
    if merge(q)? == Merge::Copied {
        let active = active(inst, q)?.context("no disk to flush")?;
        let said = q.hmp(&format!("qemu-io {} flush", active.device))?;
        if !said.trim().is_empty() {
            bail!("flush the disk: {said}");
        }
        q.execute("job-finalize", Some(json!({ "id": JOB })))?;
    }
    Ok(merge(q)? != Merge::None)
}

/// Let a merge end, as QEMU can't freeze a disk or save memory during one. It isn't stopped but in
/// need: what it has copied would take up space in the frozen layer, for nothing.
fn finish_merging(inst: &Instance, q: &mut Qmp) -> Result<()> {
    if wait_merged(inst, q, Duration::from_secs(120)).is_ok() {
        return Ok(());
    }
    // It may end by itself just now.
    let _ = q.execute("block-job-cancel", Some(json!({ "device": JOB })));
    let deadline = Instant::now() + Duration::from_secs(30);
    while merge(q)? != Merge::None {
        if Instant::now() > deadline {
            bail!("QEMU did not stop merging the disk's layers");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    Ok(())
}

fn wait_merged(inst: &Instance, q: &mut Qmp, limit: Duration) -> Result<()> {
    let deadline = Instant::now() + limit;
    while end_copied(inst, q)? {
        if Instant::now() > deadline {
            bail!("QEMU did not finish merging the disk's layers");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    Ok(())
}

/// The drive of a running VM that is its disk, and the layer it writes to.
struct Active {
    device: String,
    layer: String,
}

/// None for a VM whose QEMU has the disk open by another name, as an agentpc without layers starts
/// it.
fn active(inst: &Instance, q: &mut Qmp) -> Result<Option<Active>> {
    let drives = q.execute("query-block", None)?;
    Ok(drives.as_array().into_iter().flatten().find_map(|d| {
        let path = file_of(d["inserted"]["file"].as_str()?)?;
        let layer = path.file_name()?.to_str().filter(|n| is_layer(n))?;
        (path.parent()? == inst.dir).then(|| {
            Some(Active {
                device: d["device"].as_str().filter(|d| !d.is_empty())?.into(),
                layer: layer.into(),
            })
        })?
    }))
}

/// The file of a node's `file`, which QEMU says as JSON where the path alone wouldn't open it
/// the same way.
fn file_of(said: &str) -> Option<PathBuf> {
    match said.strip_prefix("json:") {
        None => Some(said.into()),
        Some(options) => {
            let options: Value = serde_json::from_str(options).ok()?;
            let file = &options["file"];
            Some(file["filename"].as_str()?.into())
        }
    }
}

/// The name of the qcow2 node that is the file `path`.
fn node_of(q: &mut Qmp, path: &Path) -> Result<Option<String>> {
    let path = std::fs::canonicalize(path)?;
    let nodes = q.execute("query-named-block-nodes", Some(json!({ "flat": true })))?;
    Ok(nodes.as_array().into_iter().flatten().find_map(|n| {
        let same = n["drv"] == "qcow2"
            && file_of(n["file"].as_str()?)
                .and_then(|f| std::fs::canonicalize(f).ok())
                .is_some_and(|f| f == path);
        same.then(|| n["node-name"].as_str().map(String::from))?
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

/// Prepare to freeze the disk, for a VM that is down (`q` is None; then this is all there is to do) or
/// running. None if the disk can only be copied.
pub fn freeze(inst: &Instance, q: Option<&mut Qmp>) -> Result<Option<Freeze>> {
    let (layer, device) = match q {
        Some(q) => {
            finish_merging(inst, q)?;
            let Some(found) = active(inst, q)? else {
                return Ok(None);
            };
            if below(&inst.dir, &inst.disk())?.0.len() >= MOST && merge_if_due(inst, q, MERGE_AT)? {
                log!("{}: merging the layers of its disk first", inst.name);
                wait_merged(inst, q, Duration::from_secs(1800))?;
            }
            (found.layer, Some(found.device))
        }
        None => {
            adopt(inst);
            if below(&inst.dir, &inst.disk())?.0.len() >= MOST {
                log!("{}: merging the layers of its disk first", inst.name);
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
    point_disk_at(inst, &next)?;
    Ok(Some(Freeze {
        layer,
        next,
        device,
    }))
}

/// Copy the layers of a VM that is down into one new file. (`qemu-img convert -B` would not: it
/// takes the disk's own file for all there is.)
fn merge_stopped(inst: &Instance) -> Result<()> {
    let (Some(top), Some(image)) = (linked(&inst.disk()), below(&inst.dir, &inst.disk())?.1) else {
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
            &image,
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
        q.execute(
            "blockdev-snapshot-sync",
            Some(json!({
                "device": device,
                "snapshot-file": inst.dir.join(&self.next).to_string_lossy(),
                "format": "qcow2",
                "mode": "existing",
            })),
        )?;
        Ok(())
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
        assert_eq!(layers(&a), 2, "the merged one and the disk");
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
        assert_ne!(vm_generation(&a.dir, 1), second);
        assert_ne!(vm_generation(&a.dir, 1), first);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn layers_are_merged_when_they_hold_much_or_are_many() {
        let sized = |bytes: &[u64]| -> Vec<(String, u64)> {
            let named = bytes.iter().enumerate();
            named.map(|(i, b)| (i.to_string(), *b)).collect()
        };
        let needed =
            |names: &[&str]| -> HashSet<String> { names.iter().map(|n| n.to_string()).collect() };
        let to_merge = |b: &[_], n: &HashSet<_>| to_merge(b, n, MERGE_AT);
        let big = WORTH_MERGING;
        assert_eq!(to_merge(&sized(&[]), &needed(&[])), 0);
        assert_eq!(to_merge(&sized(&[big]), &needed(&["0"])), 0);
        assert_eq!(to_merge(&sized(&[1, 1]), &needed(&[])), 0);
        assert_eq!(to_merge(&sized(&[1, big]), &needed(&[])), 2);
        assert_eq!(to_merge(&sized(&[big, big, big]), &needed(&["1", "2"])), 1);
        let many = sized(&[1; MERGE_AT]);
        assert_eq!(to_merge(&many, &needed(&["0"])), MERGE_AT);
        assert_eq!(to_merge(&many[1..], &needed(&["0", "1"])), 0);
    }

    #[test]
    fn a_merge_is_over_only_when_no_job_is_left() {
        let told = |jobs: Value| Merge::from_reply(&jobs);
        assert_eq!(told(json!([])), Merge::None);
        assert_eq!(told(json!([{ "status": "running" }])), Merge::Runs);
        assert_eq!(told(json!([{ "status": "pending" }])), Merge::Copied);
    }

    #[test]
    fn the_file_of_a_node_is_told_from_both_forms() {
        assert_eq!(file_of("/h/a.qcow2").unwrap(), Path::new("/h/a.qcow2"));
        let nested = r#"json:{"backing": {"driver": "qcow2", "file": {"driver": "file", "filename": "/h/a"}}, "driver": "qcow2", "file": {"driver": "file", "filename": "/h/b"}}"#;
        assert_eq!(file_of(nested).unwrap(), Path::new("/h/b"));
        assert_eq!(file_of("json:{}"), None);
    }
}
