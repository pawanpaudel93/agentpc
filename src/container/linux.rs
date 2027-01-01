//! The helper process of a guest that runs as a container, and its children (see `container`).
//!
//! Everything of it hangs on the helper: the mounts are in a mount namespace of its own and the
//! children are told to end with it, so nothing of those stays behind however it ends. (Except when
//! it is killed in the moment a checkpoint holds the file system: the kernel keeps that until a
//! reboot.) Its control groups do when it is killed: `remove_groups`.

use std::ffi::CString;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::UnixListener;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::anyhow;

use super::*;
use crate::gpt::{Gpt, Partition};
use crate::log;
use crate::vz::{net, qmp, rfb, ws};

/// The guests' users are this computer's from here on, other ones for each: nobody there.
const FIRST_ID: u32 = 1_000_000_000;
const IDS: u32 = 65_536;

/// The guest's network card, as QEMU's is called in it.
const CARD: &str = "enp0s3";

const CAP_SYS_MODULE: libc::c_ulong = 16;
const CAP_SYS_RAWIO: libc::c_ulong = 17;
const CAP_SYS_TIME: libc::c_ulong = 25;

/// What tells systemd to power off: SIGRTMIN+4, as the guest's C library counts. Ours may count
/// otherwise (`libc::SIGRTMIN()` is 35 in musl, which the releases use), and the next one restarts.
const POWER_OFF: i32 = 34 + 4;

/// This program, also once an update has replaced its file.
const OURSELVES: &str = "/proc/self/exe";

const STORAGE: &str = "qemu-storage-daemon";

pub(super) fn check() -> Result<()> {
    // SAFETY: no arguments, can't fail.
    ensure!(
        unsafe { libc::geteuid() } == 0,
        "containers need agentpc to run as root"
    );
    for device in ["/dev/fuse", "/dev/loop-control", "/dev/net/tun"] {
        ensure!(Path::new(device).exists(), "there is no {device}");
    }
    for program in ["losetup", "e2fsck", "resize2fs"] {
        ensure!(
            crate::qemu::which(program).is_some(),
            "there is no {program}"
        );
    }
    let free = Command::new("losetup").arg("--find").output();
    ensure!(
        free.is_ok_and(|o| {
            o.status.success() && Path::new(String::from_utf8_lossy(&o.stdout).trim()).exists()
        }),
        "there is no free loop device"
    );
    // SAFETY: no file and no attributes, so it can only say whether the kernel knows the call.
    let made = check_call(unsafe {
        libc::syscall(libc::SYS_mount_setattr, -1, c"".as_ptr(), 0, 0, 0) as i32
    });
    ensure!(
        made.err().and_then(|e| e.raw_os_error()) != Some(libc::ENOSYS),
        "the kernel can't give a mount other users (needs Linux 5.12)"
    );
    let help = Command::new(STORAGE)
        .arg("--help")
        .output()
        .with_context(|| format!("run {STORAGE}"))?;
    ensure!(
        String::from_utf8_lossy(&help.stdout).contains("fuse"),
        "this {STORAGE} can't show a disk as a file (FUSE)"
    );
    let group = cgroup_root()?.join(format!("agentpc-check-{}", std::process::id()));
    std::fs::create_dir(&group).context("make a control group")?;
    let _ = std::fs::remove_dir(&group);
    // What a container without the right to mount (most are) refuses.
    let mut cmd = Command::new("/bin/true");
    // SAFETY: only system calls between fork and exec.
    unsafe {
        cmd.pre_exec(|| {
            check_call(libc::unshare(libc::CLONE_NEWNS | libc::CLONE_NEWUSER))?;
            Ok(())
        });
    }
    let made = cmd.status().is_ok_and(|s| s.success());
    ensure!(made, "this computer doesn't let agentpc make namespaces");
    let mut cmd = Command::new("/bin/true");
    // SAFETY: as above.
    unsafe {
        cmd.pre_exec(|| {
            check_call(libc::unshare(libc::CLONE_NEWNS))?;
            private_mounts()
        });
    }
    let made = cmd.status().is_ok_and(|s| s.success());
    ensure!(made, "this computer doesn't let agentpc mount anything");
    Ok(())
}

fn check_call(result: libc::c_int) -> std::io::Result<libc::c_int> {
    if result < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(result)
}

fn c(s: impl AsRef<std::ffi::OsStr>) -> CString {
    use std::os::unix::ffi::OsStrExt;
    CString::new(s.as_ref().as_bytes()).unwrap_or_default()
}

fn mount(
    what: impl AsRef<std::ffi::OsStr>,
    at: &Path,
    kind: &str,
    flags: libc::c_ulong,
    options: &str,
) -> Result<()> {
    let (what, to, kind_c, options) = (c(what), c(at), c(kind), c(options));
    // SAFETY: valid C strings that outlive the call.
    check_call(unsafe {
        libc::mount(
            what.as_ptr(),
            to.as_ptr(),
            kind_c.as_ptr(),
            flags,
            options.as_ptr().cast(),
        )
    })
    .with_context(|| format!("mount {kind} at {}", at.display()))?;
    Ok(())
}

/// Keep mounts made from now on out of this computer's other mount namespaces.
fn private_mounts() -> std::io::Result<()> {
    // SAFETY: valid C strings.
    check_call(unsafe {
        libc::mount(
            c"none".as_ptr(),
            c"/".as_ptr(),
            std::ptr::null(),
            libc::MS_REC | libc::MS_PRIVATE,
            std::ptr::null(),
        )
    })
    .map(|_| ())
}

/// Have the kernel end this process when the one that started it ends.
fn end_with_parent() -> std::io::Result<()> {
    // SAFETY: takes a signal number.
    check_call(unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) }).map(|_| ())
}

/// A child that doesn't outlive the thread that starts it, which must be the helper's main one.
pub fn child_of_ours(cmd: &mut Command) -> &mut Command {
    // SAFETY: only a system call between fork and exec.
    unsafe { cmd.pre_exec(end_with_parent) }
}

/// Where the unified cgroup hierarchy is: at the usual place, or beside the old ones.
fn cgroup_root() -> Result<PathBuf> {
    let mounts = std::fs::read_to_string("/proc/self/mounts").context("read the mounts")?;
    mounts
        .lines()
        .find_map(|l| {
            let mut words = l.split(' ');
            let (at, kind) = (words.nth(1)?, words.next()?);
            (kind == "cgroup2").then(|| PathBuf::from(at))
        })
        .context("this computer has no unified cgroups (cgroup2)")
}

/// The control groups of one guest: all its processes are in them.
struct Cgroup {
    unified: PathBuf,
    /// Those in the old hierarchies, where they count memory and processes still.
    old: Vec<PathBuf>,
    memory: u64,
    processes: u64,
}

/// The old hierarchies' folders, and what sets their limits.
const OLD_MEMORY: (&str, &str) = ("memory", "memory.limit_in_bytes");
const OLD_PROCESSES: (&str, &str) = ("pids", "pids.max");

impl Cgroup {
    fn of(inst: &Instance) -> Result<Self> {
        // Its socket's name, which no other agentpc's guest has either.
        let socket = inst.qmp_socket();
        let id = socket.file_stem().context("the socket has no name")?;
        let name = format!("agentpc-{}", id.to_string_lossy());
        // So many that one guest can't use up all this computer's process numbers.
        let numbers = std::fs::read_to_string("/proc/sys/kernel/pid_max")
            .ok()
            .and_then(|n| n.trim().parse::<u64>().ok())
            .unwrap_or(32_768);
        Ok(Self {
            unified: cgroup_root()?.join(&name),
            old: [OLD_MEMORY, OLD_PROCESSES]
                .into_iter()
                .map(|(kind, _)| Path::new("/sys/fs/cgroup").join(kind))
                // Only there where the kernel counts in the old way.
                .filter(|dir| dir.join("cgroup.procs").exists())
                .map(|dir| dir.join(&name))
                .collect(),
            memory: u64::from(inst.size().0) << 30,
            processes: numbers / 4,
        })
    }

    fn all(&self) -> impl Iterator<Item = &PathBuf> {
        std::iter::once(&self.unified).chain(&self.old)
    }

    /// Make them, for a guest that isn't running yet.
    fn make(&self, owner: u32) -> Result<()> {
        self.remove();
        // systemd has them on; without it nobody may have.
        if let Some(root) = self.unified.parent() {
            for controller in ["+memory", "+pids"] {
                let _ = std::fs::write(root.join("cgroup.subtree_control"), controller);
            }
        }
        for group in self.all() {
            std::fs::create_dir_all(group).context("make the guest's control group")?;
        }
        // systemd in the guest manages what is in there.
        for file in [
            "",
            "cgroup.procs",
            "cgroup.subtree_control",
            "cgroup.threads",
        ] {
            let _ = std::os::unix::fs::chown(self.unified.join(file), Some(owner), Some(owner));
        }
        for (what, file, (_, old), limit) in [
            ("memory", "memory.max", OLD_MEMORY, self.memory),
            ("processes", "pids.max", OLD_PROCESSES, self.processes),
        ] {
            // Only one of them counts it.
            let set = std::iter::once(self.unified.join(file))
                .chain(self.old.iter().map(|g| g.join(old)))
                .any(|f| f.exists() && std::fs::write(f, limit.to_string()).is_ok());
            if !set {
                log!("this computer can't limit the guest's {what}");
            }
        }
        Ok(())
    }

    fn freeze(&self, frozen: bool) -> Result<()> {
        let want = if frozen { "1" } else { "0" };
        std::fs::write(self.unified.join("cgroup.freeze"), want).context("pause the guest")?;
        let until = Instant::now() + Duration::from_secs(10);
        while !std::fs::read_to_string(self.unified.join("cgroup.events"))
            .is_ok_and(|e| e.contains(&format!("frozen {want}")))
        {
            ensure!(Instant::now() < until, "the guest doesn't pause");
            std::thread::sleep(Duration::from_millis(2));
        }
        Ok(())
    }

    /// What the guest's `/proc/meminfo` says: the memory it may use, not this computer's.
    fn meminfo(&self) -> String {
        let number = |dir: Option<&PathBuf>, file: &str| -> Option<u64> {
            let text = std::fs::read_to_string(dir?.join(file)).ok()?;
            text.trim().parse().ok()
        };
        let used = number(Some(&self.unified), "memory.current")
            .or_else(|| {
                self.old
                    .iter()
                    .find_map(|g| number(Some(g), "memory.usage_in_bytes"))
            })
            .unwrap_or(0);
        let stat = self
            .all()
            .find_map(|g| std::fs::read_to_string(g.join("memory.stat")).ok())
            .unwrap_or_default();
        meminfo(self.memory, used, &stat)
    }

    /// Remove it with the groups the guest made in it. Best effort.
    fn remove(&self) {
        fn all(dir: &Path) {
            for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                if e.file_type().is_ok_and(|t| t.is_dir()) {
                    all(&e.path());
                }
            }
            let _ = std::fs::remove_dir(dir);
        }
        for group in self.all().filter(|g| g.is_dir()) {
            all(group);
        }
    }
}

/// Remove what a helper that was killed left of its guest's control groups. Best effort: they can
/// be removed once the last process is gone.
pub fn remove_groups(inst: &Instance) {
    let Ok(group) = Cgroup::of(inst) else { return };
    let until = Instant::now() + Duration::from_secs(2);
    loop {
        group.remove();
        if !group.all().any(|g| g.exists()) || Instant::now() > until {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The guest's disk as a file, and its root file system mounted from it.
struct Disk {
    storage: Child,
    /// A build's other disk, as a device.
    second: Option<Second>,
    root: PathBuf,
    /// Where the same is mounted once more, for the guest's users.
    guest: PathBuf,
    file: PathBuf,
}

/// The blank disk a build fills.
struct Second {
    file: PathBuf,
    device: Loop,
}

/// A loop device, which is gone once this is closed and nothing else uses it: also when this
/// process is killed.
pub struct Loop {
    pub path: PathBuf,
    _open: File,
}

/// A loop device of `file`.
pub fn attach(file: &Path, options: &[String]) -> Result<Loop> {
    let out = Command::new("losetup")
        .args(["--find", "--show"])
        .args(options)
        .arg(file)
        .output()
        .context("run losetup")?;
    ensure!(
        out.status.success(),
        "make a device of a disk: {}",
        String::from_utf8_lossy(&out.stderr).trim()
    );
    let path: PathBuf = String::from_utf8_lossy(&out.stdout).trim().into();
    let open = File::open(&path);
    // One that is open is only marked to go.
    let _ = Command::new("losetup").arg("-d").arg(&path).output();
    let open = open.with_context(|| format!("open {}", path.display()))?;
    Ok(Loop { path, _open: open })
}

/// Mounts from now on are only this thread's, and gone with it.
pub fn own_mounts() -> Result<()> {
    // SAFETY: a flag.
    check_call(unsafe { libc::unshare(libc::CLONE_NEWNS) })
        .and_then(|_| private_mounts())
        .context("make a mount namespace")
}

/// Something the storage daemon can read, as a file.
pub struct Shown {
    storage: Child,
    file: PathBuf,
    ended: bool,
}

impl Shown {
    /// Show the last of `nodes`, called `name`, at `file`.
    pub fn new(nodes: &[&str], name: &str, file: &Path, writable: bool) -> Result<Self> {
        File::create(file)?;
        let mut cmd = Command::new(STORAGE);
        for node in nodes {
            cmd.arg("--blockdev").arg(node);
        }
        cmd.arg("--export").arg(format!(
            "type=fuse,id={name},node-name={name},writable={},mountpoint={}",
            if writable { "on" } else { "off" },
            file.display().to_string().replace(',', ",,")
        ));
        let storage = child_of_ours(&mut cmd)
            .stdin(Stdio::null())
            .spawn()
            .with_context(|| format!("start {STORAGE}"))?;
        let mut shown = Self {
            storage,
            file: file.into(),
            ended: false,
        };
        wait_shown(&mut shown.storage, &[file])?;
        Ok(shown)
    }

    pub fn path(&self) -> &Path {
        &self.file
    }

    /// Have it write all it was given.
    pub fn end(&mut self) -> Result<()> {
        self.ended = true;
        let left = unmount_all(&[&self.file]);
        let written = end_storage(&mut self.storage);
        ensure!(left && written, "{} was not written", self.file.display());
        Ok(())
    }
}

impl Drop for Shown {
    fn drop(&mut self) {
        if !self.ended {
            let _ = self.end();
        }
    }
}

/// Wait until the daemon shows all `files`: each is as large as its disk then.
fn wait_shown(storage: &mut Child, files: &[&Path]) -> Result<()> {
    let until = Instant::now() + Duration::from_secs(20);
    while files
        .iter()
        .any(|f| std::fs::metadata(f).map_or(0, |m| m.len()) == 0)
    {
        if let Some(st) = storage.try_wait()? {
            bail!("{STORAGE} ended ({st})");
        }
        ensure!(Instant::now() < until, "{STORAGE} didn't show the disk");
        std::thread::sleep(Duration::from_millis(2));
    }
    Ok(())
}

/// Unmount these in this order, once nothing uses them: a loop device lets go of its file a moment
/// after it is gone.
fn unmount_all(mounts: &[&Path]) -> bool {
    let until = Instant::now() + Duration::from_secs(60);
    let mut all = true;
    for at in mounts {
        while !unmount(at) {
            if Instant::now() > until {
                log!("{} is still in use", at.display());
                all = false;
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    all
}

/// End the daemon and wait until its disks are whole.
fn end_storage(storage: &mut Child) -> bool {
    // SAFETY: our own child, not waited for yet.
    unsafe { libc::kill(storage.id() as i32, libc::SIGTERM) };
    let until = Instant::now() + Duration::from_secs(60);
    while matches!(storage.try_wait(), Ok(None)) {
        if Instant::now() > until {
            log!("{STORAGE} doesn't end; its last writes may be lost");
            let _ = storage.kill();
            let _ = storage.wait();
            return false;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    true
}

impl Disk {
    fn mount(inst: &Instance, dir: &Path, second: Option<&Path>) -> Result<Self> {
        let file = dir.join("disk");
        let second_file = second.map(|_| dir.join("disk2"));
        let quoted = |p: &Path| p.display().to_string().replace(',', ",,");
        let disk = crate::layers::disk_path(inst);
        let mut cmd = Command::new(STORAGE);
        for (name, disk, file) in std::iter::once(("disk", disk.as_path(), &file)).chain(
            second
                .zip(second_file.as_ref())
                .map(|(d, f)| ("disk2", d, f)),
        ) {
            File::create(file)?;
            cmd.arg("--blockdev")
                .arg(format!(
                    "driver=qcow2,node-name={name},discard=unmap,file.driver=file,\
                     file.discard=unmap,file.filename={}",
                    quoted(disk)
                ))
                .arg("--export")
                .arg(format!(
                    "type=fuse,id={name},node-name={name},writable=on,mountpoint={}",
                    quoted(file)
                ));
        }
        child_of_ours(&mut cmd).stdin(Stdio::null());
        let mut storage = cmd.spawn().with_context(|| format!("start {STORAGE}"))?;
        let mut files = vec![file.as_path()];
        files.extend(second_file.as_deref());
        wait_shown(&mut storage, &files)?;
        let root = dir.join("root");
        std::fs::create_dir_all(&root)?;
        let guest = dir.join("guest");
        std::fs::create_dir_all(&guest)?;
        let mut mounted = Self {
            storage,
            second: None,
            root,
            guest,
            file,
        };
        if let Err(e) = mounted.mount_root(inst) {
            mounted.end();
            return Err(e);
        }
        if let Some(file) = second_file {
            match attach(&file, &["--partscan".into()]) {
                Ok(device) => mounted.second = Some(Second { file, device }),
                Err(e) => {
                    mounted.end();
                    return Err(e);
                }
            }
        }
        Ok(mounted)
    }

    fn mount_root(&self, inst: &Instance) -> Result<()> {
        let disk = File::options().read(true).write(true).open(&self.file)?;
        let size = disk.metadata()?.len();
        let mut table = Gpt::read(&disk)?;
        let partitions = table.partitions();
        let mut part = root_partition(&disk, &partitions)?;
        // A cloud image fills its disk at its first boot.
        let grows = inst.name.starts_with('_')
            && size > part.start + part.size + (1 << 30)
            && partitions.iter().all(|p| p.start <= part.start);
        if grows {
            part = table.grow(&disk, part, size)?;
        }
        disk.sync_all()?;
        drop(disk);
        if grows {
            self.fill(part)?;
        }
        let out = Command::new("mount")
            .args(["-t", "ext4", "-o"])
            .arg(format!(
                "loop,offset={},sizelimit={},discard",
                part.start, part.size
            ))
            .args([&self.file, &self.root])
            .output()
            .context("run mount")?;
        ensure!(
            out.status.success(),
            "mount the guest's root file system: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
        Ok(())
    }

    /// Let the file system use all of its partition. Not while it is mounted, for which this
    /// computer may be too strict (it takes CAP_SYS_RESOURCE).
    fn fill(&self, part: Partition) -> Result<()> {
        let place = [
            "--offset".to_string(),
            part.start.to_string(),
            "--sizelimit".into(),
            part.size.to_string(),
        ];
        let device = attach(&self.file, &place)?;
        for (program, options) in [("e2fsck", &["-f", "-p"][..]), ("resize2fs", &[])] {
            let out = Command::new(program)
                .args(options)
                .arg(&device.path)
                .output()
                .with_context(|| format!("run {program}"))?;
            // e2fsck's 1 says that it corrected something.
            let good =
                out.status.success() || (program == "e2fsck" && out.status.code() == Some(1));
            ensure!(
                good,
                "{program} on the guest's file system: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(())
    }

    /// Hold what writes to it, with all that was written on its way to the qcow2.
    fn hold(&self) -> Result<()> {
        const FIFREEZE: libc::c_ulong = 0xc004_5877;
        self.ask(FIFREEZE).context("hold the guest's file system")?;
        let written = File::open(&self.file).and_then(|f| f.sync_all());
        if written.is_err() {
            let _ = self.let_go();
        }
        written.context("write the guest's disk")
    }

    fn let_go(&self) -> Result<()> {
        const FITHAW: libc::c_ulong = 0xc004_5878;
        self.ask(FITHAW)
            .context("let the guest's file system go on")
    }

    fn ask(&self, request: libc::c_ulong) -> std::io::Result<()> {
        let root = File::open(&self.root)?;
        // SAFETY: a valid descriptor; neither request reads its argument.
        check_call(unsafe { libc::ioctl(root.as_raw_fd(), request as _, 0) }).map(|_| ())
    }

    /// Give back what deleted files took.
    fn trim(&self) {
        let _ = Command::new("fstrim").arg(&self.root).output();
    }

    /// Unmount it and wait until the qcow2 is whole.
    fn end(&mut self) {
        // One that is held can't be unmounted.
        let _ = self.let_go();
        // Last first: the guest's view of it is a mount of its own.
        let second = self.second.take().map(|s| s.file);
        let mut mounts = vec![
            self.guest.as_path(),
            self.root.as_path(),
            self.file.as_path(),
        ];
        mounts.extend(second.as_deref());
        unmount_all(&mounts);
        end_storage(&mut self.storage);
    }
}

fn unmount(at: &Path) -> bool {
    // SAFETY: a valid C string.
    match check_call(unsafe { libc::umount2(c(at).as_ptr(), 0) }) {
        Ok(_) => true,
        // Nothing is mounted there.
        Err(e) => e.raw_os_error() == Some(libc::EINVAL),
    }
}

/// The process that holds the guest's users and network, which stay when the guest restarts.
struct Namespaces {
    holder: Child,
    /// This computer's number for the guest's root.
    root: u32,
    _alive: std::process::ChildStdin,
}

impl Namespaces {
    /// One that is `trusted` keeps this computer's users: it can make file systems.
    fn make(slot: u32, trusted: bool) -> Result<Self> {
        let root = if trusted { 0 } else { FIRST_ID + slot * IDS };
        let mut cmd = Command::new(OURSELVES);
        child_of_ours(&mut cmd)
            .arg(HOLD_COMMAND)
            .args(trusted.then_some("--trusted"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        let mut holder = cmd.spawn().context("make the guest's namespaces")?;
        let alive = holder.stdin.take().context("the holder's input")?;
        let mut line = String::new();
        BufReader::new(holder.stdout.take().context("the holder's output")?)
            .read_line(&mut line)?;
        ensure!(line == "ready\n", "making the guest's namespaces failed");
        let made = Self {
            holder,
            root,
            _alive: alive,
        };
        if trusted {
            return Ok(made);
        }
        for map in ["uid_map", "gid_map"] {
            std::fs::write(made.proc(map), format!("0 {root} {IDS}\n"))
                .context("give the guest its users")?;
        }
        Ok(made)
    }

    fn proc(&self, file: &str) -> PathBuf {
        PathBuf::from(format!("/proc/{}", self.holder.id())).join(file)
    }

    /// Mount what is at `from` at `to` once more, where its users are the guest's.
    fn mount_as_guest(&self, from: &Path, to: &Path) -> Result<()> {
        #[repr(C)]
        struct Attributes {
            set: u64,
            clear: u64,
            propagation: u64,
            users: u64,
        }
        if self.root == 0 {
            return mount(from, to, "", libc::MS_BIND, "");
        }
        const IDMAP: u64 = 0x10_0000;
        // A disk that was started elsewhere may have devices on it, which would be this computer's.
        const NODEV: u64 = 0x4;
        const CLONE: libc::c_long = 1;
        const FROM_FD: libc::c_long = 4;
        let users = File::open(self.proc("ns/user"))?;
        let (from, to, empty) = (c(from), c(to), c"");
        let here = libc::c_long::from(libc::AT_FDCWD);
        let call = |r: libc::c_long| check_call(r as libc::c_int);
        // SAFETY: valid C strings and descriptors, and a struct of the size given.
        unsafe {
            let tree = call(libc::syscall(
                libc::SYS_open_tree,
                here,
                from.as_ptr(),
                CLONE | libc::c_long::from(libc::O_CLOEXEC),
            ))
            .context("copy the guest's mount")?;
            let tree = OwnedFd::from_raw_fd(tree);
            let attributes = Attributes {
                set: IDMAP | NODEV,
                clear: 0,
                propagation: 0,
                users: users.as_raw_fd() as u64,
            };
            call(libc::syscall(
                libc::SYS_mount_setattr,
                libc::c_long::from(tree.as_raw_fd()),
                empty.as_ptr(),
                libc::c_long::from(libc::AT_EMPTY_PATH),
                &raw const attributes,
                size_of::<Attributes>(),
            ))
            .context("give the guest's files to its users (needs Linux 5.12)")?;
            call(libc::syscall(
                libc::SYS_move_mount,
                libc::c_long::from(tree.as_raw_fd()),
                empty.as_ptr(),
                here,
                to.as_ptr(),
                FROM_FD,
            ))
            .context("mount the guest's files")?;
        }
        Ok(())
    }

    /// A network card in the guest, whose other end is the descriptor.
    fn network_card(&self) -> Result<OwnedFd> {
        let network = File::open(self.proc("ns/net"))?;
        // Only a thread of its own changes places.
        std::thread::spawn(move || -> Result<OwnedFd> {
            // SAFETY: a valid descriptor.
            check_call(unsafe { libc::setns(network.as_raw_fd(), libc::CLONE_NEWNET) })
                .context("enter the guest's network")?;
            tap()
        })
        .join()
        .map_err(|_| anyhow!("making the guest's network card failed"))?
    }
}

impl Drop for Namespaces {
    fn drop(&mut self) {
        let _ = self.holder.kill();
        let _ = self.holder.wait();
    }
}

/// `struct ifreq`, with the parts of its union used here.
#[repr(C)]
struct Request {
    name: [u8; 16],
    value: [u8; 24],
}

fn tap() -> Result<OwnedFd> {
    const TUNSETIFF: libc::c_ulong = 0x4004_54ca;
    const TAP_WITHOUT_HEADER: u16 = 0x1002;
    let card = File::options()
        .read(true)
        .write(true)
        .open("/dev/net/tun")
        .context("open /dev/net/tun")?;
    let request = |fill: &dyn Fn(&mut [u8; 24])| {
        let mut r = Request {
            name: [0; 16],
            value: [0; 24],
        };
        r.name[..CARD.len()].copy_from_slice(CARD.as_bytes());
        fill(&mut r.value);
        r
    };
    let on = |fd: RawFd, what: libc::c_ulong, r: &Request| {
        // SAFETY: the kernel reads a `struct ifreq`, which `r` is.
        check_call(unsafe { libc::ioctl(fd, what as _, std::ptr::from_ref(r)) })
    };
    let kind = request(&|v| v[..2].copy_from_slice(&TAP_WITHOUT_HEADER.to_ne_bytes()));
    on(card.as_raw_fd(), TUNSETIFF, &kind).context("make the guest's network card")?;
    let socket = std::net::UdpSocket::bind(("0.0.0.0", 0)).context("open a socket")?;
    let address = request(&|v| {
        // A `struct sockaddr`: the type of the card, then its address.
        v[..2].copy_from_slice(&1u16.to_ne_bytes());
        for (to, part) in v[2..8].iter_mut().zip(net::MAC.split(':')) {
            *to = u8::from_str_radix(part, 16).unwrap_or(0);
        }
    });
    on(socket.as_raw_fd(), libc::SIOCSIFHWADDR as _, &address)
        .context("set the network card's address")?;
    Ok(card.into())
}

/// The guest's processes, from its first one on.
struct Guest {
    /// Waits for the guest's first process and ends as it does.
    init: Child,
    /// This computer's number for the guest's first process.
    pid: i32,
}

impl Guest {
    fn start(
        inst: &Instance,
        names: &Namespaces,
        group: &Cgroup,
        disk: &Disk,
        dir: &Path,
        terminal: &str,
    ) -> Result<Self> {
        let mut cmd = Command::new(OURSELVES);
        child_of_ours(&mut cmd)
            .arg(INIT_COMMAND)
            // The guest's root may not enter the folders above it, so it names none.
            .arg(".")
            .current_dir(dir)
            .arg(names.holder.id().to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .env("AGENTPC_CT_GROUPS", std::env::join_paths(group.all())?)
            .env(
                "AGENTPC_CT_CPUS",
                format!("{} {}", inst.size().1, inst.slot),
            )
            .env("AGENTPC_CT_CONSOLE", terminal);
        if inst.offline() {
            cmd.env("AGENTPC_CT_OFFLINE", "1");
        }
        if let Some(second) = &disk.second {
            cmd.env("AGENTPC_CT_DISK", &second.device.path);
        }
        let mut init = cmd.spawn().context("start the guest")?;
        let mut said = String::new();
        BufReader::new(init.stdout.take().context("the guest's output")?).read_line(&mut said)?;
        let Some(pid) = said.trim().parse().ok().filter(|p| *p > 1) else {
            let _ = init.kill();
            let _ = init.wait();
            bail!("the guest did not start");
        };
        // A group with a process in it can't pass limits on, and the guest's systemd can't see
        // this one to move it.
        if let Err(e) = move_out(&init) {
            log!("limits set inside the guest may not work: {e:#}");
        }
        drop(init.stdin.take());
        Ok(Self { init, pid })
    }
}

impl Drop for Guest {
    /// Whatever went wrong, its disk isn't taken from it while it runs.
    fn drop(&mut self) {
        if matches!(self.init.try_wait(), Ok(None)) {
            // SAFETY: a process `init` waits for, so its number isn't another's.
            unsafe { libc::kill(self.pid, libc::SIGKILL) };
            let _ = self.init.wait();
        }
    }
}

/// Take `child` out of the guest's control group into this process's own.
fn move_out(child: &Child) -> Result<()> {
    let ours = std::fs::read_to_string("/proc/self/cgroup")?;
    let ours = ours
        .lines()
        .find_map(|l| l.strip_prefix("0::/"))
        .context("no unified control group")?;
    let to = cgroup_root()?.join(ours).join("cgroup.procs");
    std::fs::write(&to, child.id().to_string()).with_context(|| format!("write {}", to.display()))
}

/// A terminal for the guest's console: this end of it, and the other's path.
fn terminal(owner: u32) -> Result<(File, String)> {
    // SAFETY: flags, then a descriptor that is ours, and a buffer of the size given.
    unsafe {
        let fd = check_call(libc::posix_openpt(
            libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC,
        ))
        .context("open a terminal for the guest's console")?;
        let master = File::from_raw_fd(fd);
        check_call(libc::grantpt(fd))?;
        check_call(libc::unlockpt(fd))?;
        let mut name = [0u8; 64];
        let failed = libc::ptsname_r(fd, name.as_mut_ptr().cast(), name.len());
        ensure!(failed == 0, "the guest's console has no name");
        let end = name.iter().position(|b| *b == 0).unwrap_or(name.len());
        let name = String::from_utf8_lossy(&name[..end]).into_owned();
        std::os::unix::fs::chown(&name, Some(owner), Some(owner))?;
        Ok((master, name))
    }
}

fn log_console(mut console: File, to: &Path) -> Result<()> {
    let mut log = File::create(to)?;
    std::thread::spawn(move || {
        let mut buf = [0; 4096];
        loop {
            match console.read(&mut buf) {
                Ok(n) if n > 0 => {
                    let _ = log.write_all(&buf[..n]);
                }
                // Nobody has the other end open now; the guest may again.
                _ => std::thread::sleep(Duration::from_millis(200)),
            }
        }
    });
    Ok(())
}

struct Machine {
    inst: Instance,
    password: String,
    monitor: PathBuf,
    disk: Mutex<Disk>,
    group: Cgroup,
    paused: AtomicBool,
    /// Held while a guest is being started, which must not be paused halfway.
    starting: Mutex<()>,
    /// The guest's first process, 0 between two of them.
    pid: AtomicI32,
    quit: AtomicBool,
    /// The guest is down, and what it wrote is on its way to the disk.
    ended: AtomicBool,
}

/// Send the guest's first process a signal, unless it is between two of them (0).
fn signal(pid: &AtomicI32, signal: i32) {
    let pid = pid.load(Ordering::SeqCst);
    if pid > 1 {
        // SAFETY: a process this one's child waits for, so its number isn't another's.
        unsafe { libc::kill(pid, signal) };
    }
}

fn power_off(pid: &AtomicI32) {
    signal(pid, POWER_OFF);
}

impl qmp::Machine for Machine {
    fn status(&self) -> String {
        if self.paused.load(Ordering::SeqCst) {
            "paused".into()
        } else if self.ended.load(Ordering::SeqCst) {
            ENDED.into()
        } else {
            "running".into()
        }
    }

    fn pause(&self) -> Result<()> {
        let _whole = self.starting.lock().unwrap();
        ensure!(
            self.pid.load(Ordering::SeqCst) > 1,
            "the guest is restarting; try again in a moment"
        );
        if self.paused.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        let held = self
            .group
            .freeze(true)
            .and_then(|()| self.disk.lock().unwrap().hold());
        if held.is_err() {
            let _ = self.group.freeze(false);
            self.paused.store(false, Ordering::SeqCst);
        }
        held
    }

    fn resume(&self) -> Result<()> {
        if !self.paused.load(Ordering::SeqCst) {
            return Ok(());
        }
        self.disk.lock().unwrap().let_go()?;
        self.group.freeze(false)?;
        self.paused.store(false, Ordering::SeqCst);
        Ok(())
    }

    fn save(&self, _: &Path) -> Result<()> {
        bail!("{CANT_SAVE}")
    }

    fn powerdown(&self) -> Result<()> {
        power_off(&self.pid);
        Ok(())
    }

    fn quit(&self) {
        self.quit.store(true, Ordering::SeqCst);
        let _ = self.resume();
        signal(&self.pid, libc::SIGKILL);
    }

    fn screenshot(&self) -> Result<Vec<u8>> {
        ensure!(
            !self.paused.load(Ordering::SeqCst),
            "the guest is paused, and its screen with it"
        );
        rfb::Client::connect(self.inst.vnc_port(), &self.password)?.screenshot()
    }

    fn monitor(&self, line: &str) -> Result<String> {
        net::monitor_command(&self.monitor, line)
    }
}

/// The helper: start the guest, and end when it does.
pub fn run_main(dir: &Path, second_disk: Option<&Path>) -> Result<()> {
    let inst = crate::vz::instance_of(dir)?;
    // The guest's users read what is made for them here, whatever the caller keeps to itself. (The
    // folder it is all in is closed to others.)
    // SAFETY: takes a number and can't fail.
    unsafe { libc::umask(0o022) };
    std::fs::write(inst.pid_file(), std::process::id().to_string())?;
    let ran = run(inst.clone(), second_disk);
    let _ = std::fs::remove_file(inst.pid_file());
    ran
}

fn run(inst: Instance, second_disk: Option<&Path>) -> Result<()> {
    own_mounts()?;
    let dir = inst.dir.join("container");
    std::fs::create_dir_all(&dir)?;
    // Nothing in it needs to last.
    mount("tmpfs", &dir, "tmpfs", 0, "mode=755")?;
    for (name, device) in OPEN_DEVICES {
        device_for_all(device, &dir.join(name))
            .with_context(|| format!("make the guest's {device}"))?;
    }
    let names = Namespaces::make(inst.slot.into(), second_disk.is_some())?;
    let disk = Disk::mount(&inst, &dir, second_disk)?;
    let machine = Arc::new(Machine {
        password: inst.ensure_vnc_password()?,
        monitor: inst.qmp_socket().with_extension("net"),
        disk: Mutex::new(disk),
        group: Cgroup::of(&inst)?,
        paused: AtomicBool::new(false),
        starting: Mutex::new(()),
        pid: AtomicI32::new(0),
        quit: AtomicBool::new(false),
        ended: AtomicBool::new(false),
        inst,
    });
    let ran = guests(&machine, &names, &dir);
    machine.ended.store(true, Ordering::SeqCst);
    machine.group.remove();
    machine.disk.lock().unwrap().end();
    ran
}

/// Devices that every user of a Linux computer can usually open: FUSE file systems and VPNs need them.
const OPEN_DEVICES: [(&str, &str); 2] = [("fuse", "/dev/fuse"), ("tun", "/dev/net/tun")];

/// Make the guest's own `device` at `made`. Some computers keep theirs to their root, which the
/// guest's root isn't.
fn device_for_all(device: &str, made: &Path) -> Result<()> {
    let number = std::fs::metadata(device)?.rdev();
    let path = c(made);
    // SAFETY: a valid path.
    if unsafe { libc::mknod(path.as_ptr(), libc::S_IFCHR, number) } != 0 {
        // Not allowed in some containers: theirs is better than none.
        File::create(made)?;
        mount(Path::new(device), made, "", libc::MS_BIND, "")?;
        return Ok(());
    }
    // Not with `mknod`, whose mode the umask limits.
    std::fs::set_permissions(made, std::fs::Permissions::from_mode(0o666))?;
    Ok(())
}

/// Run the guest, again each time it restarts itself.
fn guests(machine: &Arc<Machine>, names: &Namespaces, dir: &Path) -> Result<()> {
    let inst = &machine.inst;
    let shared = dir.join("shared");
    prepare(
        inst,
        &machine.disk.lock().unwrap().root,
        &shared,
        &machine.password,
        names.root,
    )?;
    {
        let disk = machine.disk.lock().unwrap();
        names.mount_as_guest(&disk.root, &disk.guest)?;
    }
    let mut network = net::Network::for_card(
        net::Config {
            ssh_port: inst.ssh_port(),
            offline: inst.offline(),
            monitor: &machine.monitor,
            log: File::from(std::io::stdout().as_fd().try_clone_to_owned()?),
        },
        inst.vnc_port(),
        names.network_card()?,
    )?;
    let browser = std::net::TcpListener::bind(("127.0.0.1", inst.ws_port()))
        .with_context(|| format!("open port {} for the browser viewer", inst.ws_port()))?;
    ws::serve(browser, inst.vnc_port())?;
    let meminfo = File::create(dir.join("meminfo"))?;
    // One for all: the log goes on when the guest restarts.
    let (console, terminal) = terminal(names.root)?;
    log_console(console, &inst.dir.join("serial.log"))?;
    let mut serving = false;
    loop {
        let whole = machine.starting.lock().unwrap();
        if machine.quit.load(Ordering::SeqCst) {
            break;
        }
        machine.group.make(names.root)?;
        write_meminfo(&meminfo, machine)?;
        let mut guest = Guest::start(
            inst,
            names,
            &machine.group,
            &machine.disk.lock().unwrap(),
            dir,
            &terminal,
        )?;
        machine.pid.store(guest.pid, Ordering::SeqCst);
        drop(whole);
        if !serving {
            let socket = inst.qmp_socket();
            let _ = std::fs::remove_file(&socket);
            let listener = UnixListener::bind(&socket).context("open the control socket")?;
            qmp::serve(listener, machine.clone(), false);
            serving = true;
        }
        let mut counted = Instant::now();
        let ended = loop {
            if let Some(st) = guest.init.try_wait()? {
                break st;
            }
            if counted.elapsed() > Duration::from_secs(1) {
                counted = Instant::now();
                write_meminfo(&meminfo, machine)?;
            }
            if network.revive(Duration::from_secs(2))? {
                crate::ops::add_udp_forwards_again(inst, |line| {
                    net::monitor_command(&machine.monitor, line)
                });
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        machine.pid.store(0, Ordering::SeqCst);
        // Its control group is empty only once every process is gone.
        machine.group.remove();
        // How the kernel tells of a restart in a process namespace.
        let restarts = ended.code() == Some(128 + libc::SIGHUP);
        if !restarts || machine.quit.load(Ordering::SeqCst) {
            log!("the guest shut down");
            break;
        }
        log!("the guest restarts");
    }
    // Said before anything that takes a while: whoever waits for the end doesn't kill this then.
    machine.ended.store(true, Ordering::SeqCst);
    if inst.name.starts_with('_') {
        // Its disk becomes an image.
        machine.disk.lock().unwrap().trim();
    }
    Ok(())
}

/// In one write, always as long as the last: the guest may be reading it.
fn write_meminfo(file: &File, machine: &Machine) -> Result<()> {
    use std::os::unix::fs::FileExt;
    Ok(file.write_all_at(machine.group.meminfo().as_bytes(), 0)?)
}

/// Put what the guest gets from this computer in `shared`, its `/run/agentpc`, and what a build
/// adds to a new one's disk on it.
fn prepare(inst: &Instance, root: &Path, shared: &Path, password: &str, owner: u32) -> Result<()> {
    std::fs::create_dir_all(shared)?;
    let put = |name: &str, body: &[u8], mode: u32| -> Result<()> {
        let to = shared.join(name);
        std::fs::write(&to, body)?;
        std::fs::set_permissions(&to, PermissionsExt::from_mode(mode))?;
        std::os::unix::fs::chown(&to, Some(owner), Some(owner))?;
        Ok(())
    };
    put("X", guest::X.as_bytes(), 0o755)?;
    put("vnc-password", &rfb::password_file(password), 0o600)?;
    let key = std::fs::read(crate::image::public_key()).context("read agentpc's SSH key")?;
    put("ssh-key", &key, 0o644)?;
    // For what it downloads before it is ready, which is when it is given these settings.
    if let Some(network) = crate::hostnet::first_boot() {
        put("network.sh", network.as_bytes(), 0o600)?;
    }
    // Only a build's guest has it, whose disk is the maker's: nothing in there leads astray.
    let seed = seed_dir(inst);
    if seed.is_dir() {
        let to = root.join("var/lib/cloud/seed/nocloud");
        std::fs::create_dir_all(&to)?;
        for e in std::fs::read_dir(&seed)? {
            let e = e?;
            std::fs::copy(e.path(), to.join(e.file_name()))?;
        }
    }
    Ok(())
}

/// Hold a new user namespace and a network in it until the helper ends.
pub fn hold_main(trusted: bool) -> Result<()> {
    let users = if trusted { 0 } else { libc::CLONE_NEWUSER };
    // SAFETY: flags; this process has one thread.
    check_call(unsafe { libc::unshare(users | libc::CLONE_NEWNET) })
        .context("make the guest's namespaces")?;
    println!("ready");
    std::io::stdout().flush()?;
    let _ = std::io::stdin().read_to_end(&mut vec![]);
    Ok(())
}

/// Become the guest's first process: enter its namespaces, set up what systemd expects, and run
/// that. A parent stays outside to tell how it ended.
pub fn init_main(dir: &Path, holder: i32) -> Result<()> {
    let groups = std::env::var_os("AGENTPC_CT_GROUPS").context("no control group")?;
    let console = PathBuf::from(std::env::var_os("AGENTPC_CT_CONSOLE").context("no console")?);
    for (i, group) in std::env::split_paths(&groups).enumerate() {
        let entered = std::fs::write(group.join("cgroup.procs"), "0");
        if i == 0 {
            entered.context("enter the control group")?;
        }
    }
    if let Ok(cpus) = std::env::var("AGENTPC_CT_CPUS")
        && let Some((count, slot)) = cpus.split_once(' ')
    {
        keep_to_cpus(count.parse()?, slot.parse()?);
    }
    let ns = |kind: &str| File::open(format!("/proc/{holder}/ns/{kind}"));
    let (users, network) = (ns("user")?, ns("net")?);
    let trusted = users.metadata()?.ino() == File::open("/proc/self/ns/user")?.metadata()?.ino();
    // SAFETY: valid descriptors and flags, in a process with one thread.
    unsafe {
        // Namespaces don't keep the guest from the keys of the login session agentpc was started
        // in (Kerberos tickets, for example), so it gets a session of its own.
        const JOIN_SESSION_KEYRING: libc::c_long = 1;
        let joined = libc::syscall(libc::SYS_keyctl, JOIN_SESSION_KEYRING, 0 as libc::c_long);
        if joined < 0 {
            let e = std::io::Error::last_os_error();
            // No such keys in this kernel, or none that this process and its children may ask for.
            if !matches!(e.raw_os_error(), Some(libc::ENOSYS | libc::EPERM)) {
                return Err(e).context("give the guest its own session keyring");
            }
        }
        check_call(libc::setns(network.as_raw_fd(), libc::CLONE_NEWNET))?;
        if !trusted {
            check_call(libc::setns(users.as_raw_fd(), libc::CLONE_NEWUSER))
                .context("enter the guest's namespaces")?;
            check_call(libc::setgroups(0, std::ptr::null()))?;
            check_call(libc::setgid(0))?;
            check_call(libc::setuid(0))?;
        }
        check_call(libc::unshare(
            libc::CLONE_NEWNS
                | libc::CLONE_NEWPID
                | libc::CLONE_NEWUTS
                | libc::CLONE_NEWIPC
                | libc::CLONE_NEWCGROUP,
        ))
        .context("make the guest's namespaces")?;
        end_with_parent()?;
        let child = check_call(libc::fork())?;
        if child == 0 {
            end_with_parent()?;
            let e = first_process(dir, &console, trusted).unwrap_err();
            log!("FAIL: {e:#}");
            libc::_exit(1);
        }
        // The guest waits for its input to close, which the helper does once it has this.
        println!("{child}");
        std::io::stdout().flush()?;
        libc::close(0);
        let mut status = 0;
        while libc::waitpid(child, &raw mut status, 0) < 0 {}
        let status = std::process::ExitStatus::from_raw(status);
        let code = status
            .code()
            .or_else(|| status.signal().map(|s| 128 + s))
            .unwrap_or(1);
        std::process::exit(code);
    }
}

/// Run on `count` of the processors this process may use, other ones for each `slot`.
fn keep_to_cpus(count: usize, slot: usize) {
    // SAFETY: both calls get a set of the size given, which the macros stay within.
    unsafe {
        let mut may: libc::cpu_set_t = std::mem::zeroed();
        let size = size_of::<libc::cpu_set_t>();
        if libc::sched_getaffinity(0, size, &raw mut may) != 0 {
            return;
        }
        let all: Vec<usize> = (0..libc::CPU_SETSIZE as usize)
            .filter(|c| libc::CPU_ISSET(*c, &may))
            .collect();
        if count >= all.len() {
            return;
        }
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        for i in 0..count {
            libc::CPU_SET(all[(slot * count + i) % all.len()], &mut set);
        }
        libc::sched_setaffinity(0, size, &raw const set);
    }
}

fn first_process(dir: &Path, console: &Path, trusted: bool) -> Result<std::convert::Infallible> {
    let _ = std::io::stdin().read_to_end(&mut vec![]);
    private_mounts().context("the guest's mounts")?;
    let root = dir.join("guest");
    // Once more, as a mount of its own: one from outside its namespaces can't become the root.
    mount(&root, &root, "", libc::MS_BIND | libc::MS_REC, "")?;
    let at = |p: &str| root.join(p);
    const QUIET: libc::c_ulong = libc::MS_NOSUID | libc::MS_NOEXEC | libc::MS_NODEV;
    mount("proc", &at("proc"), "proc", QUIET, "")?;
    mount("sysfs", &at("sys"), "sysfs", QUIET | libc::MS_RDONLY, "")?;
    mount("cgroup2", &at("sys/fs/cgroup"), "cgroup2", QUIET, "")?;
    mount("tmpfs", &at("dev"), "tmpfs", libc::MS_NOSUID, "mode=755")?;
    let bind = |from: &Path, to: &Path| -> Result<()> {
        File::create(to)?;
        mount(from, to, "", libc::MS_BIND, "")
    };
    std::fs::create_dir_all(at("dev/net"))?;
    for node in ["null", "zero", "full", "random", "urandom", "tty"] {
        bind(&Path::new("/dev").join(node), &at("dev").join(node))?;
    }
    bind(&dir.join("fuse"), &at("dev/fuse"))?;
    bind(&dir.join("tun"), &at("dev/net/tun"))?;
    bind(console, &at("dev/console"))?;
    if let Some(disk) = std::env::var_os("AGENTPC_CT_DISK") {
        bind(Path::new(&disk), &at("dev/vdb"))?;
    }
    if trusted {
        // The kernel's settings and modules are this computer's.
        let settings = at("proc/sys");
        mount(&settings, &settings, "", libc::MS_BIND, "")?;
        let read_only = libc::MS_BIND | libc::MS_REMOUNT | libc::MS_RDONLY | QUIET;
        mount("", &settings, "", read_only, "")?;
        for capability in [CAP_SYS_MODULE, CAP_SYS_RAWIO, CAP_SYS_TIME] {
            // SAFETY: takes a number.
            check_call(unsafe { libc::prctl(libc::PR_CAPBSET_DROP, capability, 0, 0, 0) })?;
        }
    }
    std::fs::create_dir_all(at("dev/pts"))?;
    std::fs::create_dir_all(at("dev/shm"))?;
    mount(
        "devpts",
        &at("dev/pts"),
        "devpts",
        libc::MS_NOSUID | libc::MS_NOEXEC,
        "newinstance,ptmxmode=0666,mode=620,gid=5",
    )?;
    mount(
        "tmpfs",
        &at("dev/shm"),
        "tmpfs",
        libc::MS_NOSUID | libc::MS_NODEV,
        "mode=1777",
    )?;
    for (to, name) in [
        ("pts/ptmx", "ptmx"),
        ("/proc/self/fd", "fd"),
        ("/proc/self/fd/0", "stdin"),
        ("/proc/self/fd/1", "stdout"),
        ("/proc/self/fd/2", "stderr"),
    ] {
        std::os::unix::fs::symlink(to, at("dev").join(name))?;
    }
    mount(
        "tmpfs",
        &at("run"),
        "tmpfs",
        libc::MS_NOSUID | libc::MS_NODEV,
        "mode=755",
    )?;
    let shared = at("run/agentpc");
    std::fs::create_dir_all(&shared)?;
    for e in std::fs::read_dir(dir.join("shared"))? {
        let e = e?;
        let to = shared.join(e.file_name());
        std::fs::copy(e.path(), &to)?;
    }
    // Programs size themselves by it.
    mount(
        dir.join("meminfo"),
        &at("proc/meminfo"),
        "",
        libc::MS_BIND,
        "",
    )?;
    if !trusted {
        // Whoever makes a container in the guest may only show it a `/proc` where a whole one is
        // mounted, so there is one more.
        std::fs::create_dir(shared.join("proc"))?;
        mount("proc", &shared.join("proc"), "proc", QUIET, "")?;
    }
    // From here on every path is the guest's.
    std::env::set_current_dir(&root)?;
    // SAFETY: valid C strings.
    unsafe {
        let here = c".".as_ptr();
        check_call(libc::syscall(libc::SYS_pivot_root, here, here) as i32)
            .context("make the guest's disk its root")?;
        check_call(libc::umount2(here, libc::MNT_DETACH))?;
    }
    std::env::set_current_dir("/")?;
    settings()?;
    let name = std::fs::read_to_string("/etc/hostname").unwrap_or_default();
    let name = c(name.trim());
    let out = File::options()
        .read(true)
        .write(true)
        .open("/dev/console")?;
    // SAFETY: valid descriptors and a valid C string.
    unsafe {
        libc::sethostname(name.as_ptr(), name.as_bytes().len());
        libc::setsid();
        for fd in 0..3 {
            check_call(libc::dup2(out.as_raw_fd(), fd))?;
        }
    }
    let offline = std::env::var_os("AGENTPC_CT_OFFLINE").is_some();
    refuse_vsock(offline).context("keep the guest from this computer's own host")?;
    let e = Command::new("/sbin/init")
        .env_clear()
        // How systemd tells that it runs in one.
        .env("container", "agentpc")
        .env(
            "PATH",
            "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
        )
        .exec();
    Err(e).context("start the guest's systemd")
}

/// Keep this process, and all it starts, from VM sockets. They lead to the host of a computer that
/// is a VM itself, as most cloud ones are, and network namespaces don't divide them. `strictly`,
/// for a guest that is to be offline, also takes the two ways around that: io_uring, whose users
/// do without it, and the 32-bit x86 call for every kind of socket, without which such programs
/// have none.
fn refuse_vsock(strictly: bool) -> std::io::Result<()> {
    let filter = vsock_filter(strictly);
    let program = libc::sock_fprog {
        len: filter.len() as u16,
        filter: filter.as_ptr().cast_mut(),
    };
    // SAFETY: a program of the length given, which the kernel checks and copies.
    check_call(unsafe {
        libc::prctl(
            libc::PR_SET_SECCOMP,
            libc::SECCOMP_MODE_FILTER,
            &raw const program,
        )
    })
    .map(|_| ())
}

fn vsock_filter(strictly: bool) -> Vec<libc::sock_filter> {
    // The kinds of program this processor runs: as the kernel names them, and their numbers for
    // `socket` and for the one call behind all socket calls.
    #[cfg(target_arch = "x86_64")]
    const KINDS: [(u32, u32, Option<u32>); 2] =
        [(0xc000_003e, 41, None), (0x4000_0003, 359, Some(102))];
    #[cfg(target_arch = "aarch64")]
    const KINDS: [(u32, u32, Option<u32>); 2] =
        [(0xc000_00b7, 198, None), (0x4000_0028, 281, None)];
    const IO_URING_SETUP: u32 = 425;
    // Where `seccomp_data` has the call's number, the kind and the first argument.
    const NUMBER: u32 = 0;
    const KIND: u32 = 4;
    const FIRST: u32 = 16;
    let op = |code: u32, k: u32, jt: u8, jf: u8| libc::sock_filter {
        code: code as u16,
        jt,
        jf,
        k,
    };
    let load = |at| op(libc::BPF_LD | libc::BPF_W | libc::BPF_ABS, at, 0, 0);
    // Goes on with the next one if equal, else skips `n`.
    let unless = |k, n| op(libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K, k, 0, n);
    let end = |k| op(libc::BPF_RET | libc::BPF_K, k, 0, 0);
    let refuse = |error: i32| end(libc::SECCOMP_RET_ERRNO | error as u32);
    let allow = end(libc::SECCOMP_RET_ALLOW);

    let mut all = vec![load(KIND)];
    for (kind, socket, any_socket) in KINDS {
        let mut of_kind = vec![
            load(NUMBER),
            // x32's numbers are the others' with this bit.
            op(
                libc::BPF_ALU | libc::BPF_AND | libc::BPF_K,
                !0x4000_0000,
                0,
                0,
            ),
        ];
        if strictly {
            for call in std::iter::once(IO_URING_SETUP).chain(any_socket) {
                of_kind.extend([unless(call, 1), refuse(libc::ENOSYS)]);
            }
        }
        of_kind.extend([
            unless(socket, 3),
            load(FIRST),
            unless(libc::AF_VSOCK as u32, 1),
            refuse(libc::EAFNOSUPPORT),
            allow,
        ]);
        all.push(unless(kind, of_kind.len() as u8));
        all.extend(of_kind);
    }
    all.push(allow);
    all
}

/// What the guest needs to know of being a container, and agentpc's key.
fn settings() -> Result<()> {
    let units = Path::new("/run/systemd/system");
    std::fs::create_dir_all(units)?;
    for unit in guest::MASKED {
        std::os::unix::fs::symlink("/dev/null", units.join(unit))?;
    }
    for (file, body) in guest::FILES.into_iter().chain(guest::PAM) {
        let file = Path::new(file);
        std::fs::create_dir_all(file.parent().context("a file at the root")?)?;
        std::fs::write(file, body)?;
    }
    // What the SMBIOS tells a guest of QEMU's: agentpc's key.
    if let Ok(home) = std::fs::metadata("/home/agent") {
        let (dir, owner) = (Path::new("/home/agent/.ssh"), Some(home.uid()));
        let group = Some(home.gid());
        std::fs::create_dir_all(dir)?;
        let keys = dir.join("authorized_keys");
        std::fs::copy("/run/agentpc/ssh-key", &keys)?;
        for (path, mode) in [(dir, 0o700), (&keys, 0o600)] {
            std::os::unix::fs::chown(path, owner, group)?;
            std::fs::set_permissions(path, PermissionsExt::from_mode(mode))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What `socket(family)` and `io_uring_setup` say in a process with the filter.
    fn says(strictly: bool, family: i32) -> (i32, i32) {
        let mut cmd = Command::new("/bin/true");
        let (mut out, into) = std::io::pipe().unwrap();
        // SAFETY: only system calls on memory of this process between fork and exec.
        unsafe {
            cmd.pre_exec(move || {
                check_call(libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0))?;
                refuse_vsock(strictly)?;
                let error = |made: i64| {
                    if made < 0 {
                        std::io::Error::last_os_error().raw_os_error().unwrap_or(-1)
                    } else {
                        0
                    }
                };
                let socket = error(i64::from(libc::socket(family, libc::SOCK_STREAM, 0)));
                let ring = error(libc::syscall(425, 0, 0));
                let said = [socket.to_ne_bytes(), ring.to_ne_bytes()].concat();
                libc::write(into.as_raw_fd(), said.as_ptr().cast(), said.len());
                Ok(())
            });
        }
        assert!(cmd.status().unwrap().success());
        drop(cmd);
        let mut said = [0; 8];
        out.read_exact(&mut said).unwrap();
        (
            i32::from_ne_bytes(said[..4].try_into().unwrap()),
            i32::from_ne_bytes(said[4..].try_into().unwrap()),
        )
    }

    #[test]
    fn a_guest_has_no_way_to_this_computers_own_host() {
        for strictly in [false, true] {
            assert_eq!(says(strictly, libc::AF_VSOCK).0, libc::EAFNOSUPPORT);
            assert_eq!(says(strictly, libc::AF_UNIX).0, 0);
        }
        assert_eq!(says(true, libc::AF_UNIX).1, libc::ENOSYS);
    }

    /// Releases are built with another C library than the guests', which numbers signals its way.
    #[test]
    fn the_guest_is_told_to_power_off_in_its_own_numbers() {
        let mut guest = Command::new("sleep").arg("60").spawn().unwrap();
        power_off(&AtomicI32::new(guest.id() as i32));
        assert_eq!(guest.wait().unwrap().signal(), Some(38));
    }
}
