//! What depends on the computer agentpc runs on: macOS (HVF) or Linux (KVM), on an ARM64 or
//! x86_64 processor.
//!
//! VMs run on the host's own processor type, so an image only works on a computer of its
//! architecture.

use std::path::{Path, PathBuf};

use anyhow::{Result, bail};
use serde_json::Value;

pub const MACOS: bool = cfg!(target_os = "macos");

/// This computer, in messages.
pub const NAME: &str = if MACOS { "Mac" } else { "computer" };

/// This binary's path. Linux adds " (deleted)" to it once an update has put a new file there,
/// which is the one meant.
pub fn current_exe() -> std::io::Result<PathBuf> {
    std::env::current_exe().map(|exe| installed_path(&exe))
}

fn installed_path(exe: &Path) -> PathBuf {
    match exe.to_str().and_then(|p| p.strip_suffix(" (deleted)")) {
        Some(p) if !MACOS && !exe.exists() => p.into(),
        _ => exe.to_path_buf(),
    }
}

/// Where desktop apps keep their settings: `~/Library/Application Support`, or on Linux
/// `$XDG_CONFIG_HOME` (an absolute path), else `~/.config`.
pub fn app_config_dir(home: &Path) -> PathBuf {
    config_dir(MACOS, home, std::env::var_os("XDG_CONFIG_HOME"))
}

fn config_dir(macos: bool, home: &Path, xdg: Option<std::ffi::OsString>) -> PathBuf {
    if macos {
        return home.join("Library/Application Support");
    }
    xdg.map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home.join(".config"))
}

/// The command line of process `pid`, empty if there is no such process. An error when that
/// can't be told. Linux says it itself; `ps` isn't on every installation, nor always the same.
pub fn command_line(pid: i32) -> std::io::Result<String> {
    if !crate::instance::pid_exists(pid) {
        return Ok(String::new());
    }
    #[cfg(target_os = "macos")]
    if let Some(args) = process_args(pid) {
        return Ok(args);
    }
    if MACOS {
        let out = std::process::Command::new("ps")
            .args(["-ww", "-o", "command=", "-p", &pid.to_string()])
            .output()?;
        return Ok(String::from_utf8_lossy(&out.stdout).into_owned());
    }
    match std::fs::read(format!("/proc/{pid}/cmdline")) {
        Ok(args) => Ok(String::from_utf8_lossy(&args).replace('\0', " ")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(e),
    }
}

/// A process's arguments from the kernel, which saves starting a `ps` for them. None when it
/// won't say (a zombie, another user's process): `ps` can tell those.
#[cfg(target_os = "macos")]
fn process_args(pid: i32) -> Option<String> {
    use std::ffi::{c_int, c_void};
    unsafe extern "C" {
        fn sysctl(
            name: *mut c_int,
            name_len: u32,
            old: *mut c_void,
            old_len: *mut usize,
            new: *mut c_void,
            new_len: usize,
        ) -> c_int;
    }
    const CTL_KERN: c_int = 1;
    const KERN_PROCARGS2: c_int = 49;
    // macOS's ARG_MAX, which arguments and environment together can't exceed.
    let mut buf = vec![0u8; 1024 * 1024];
    let mut len = buf.len();
    let mut name = [CTL_KERN, KERN_PROCARGS2, pid];
    // SAFETY: `name` and `buf` are live, and `len` is `buf`'s size, which the kernel lowers to
    // the bytes it wrote.
    let got = unsafe {
        sysctl(
            name.as_mut_ptr(),
            name.len() as u32,
            buf.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if got != 0 {
        return None;
    }
    args_in(buf.get(..len)?)
}

/// The arguments in a KERN_PROCARGS2 reply, joined with spaces as `ps` does: their number, the
/// program's path, NULs up to the first argument, the arguments, then the environment.
#[cfg(any(target_os = "macos", test))]
fn args_in(reply: &[u8]) -> Option<String> {
    let (count, rest) = reply.split_first_chunk::<4>()?;
    let count = usize::try_from(i32::from_ne_bytes(*count)).ok()?;
    let rest = &rest[rest.iter().position(|b| *b == 0)?..];
    let rest = &rest[rest.iter().position(|b| *b != 0)?..];
    let args: Vec<_> = rest
        .split(|b| *b == 0)
        .take(count)
        .map(String::from_utf8_lossy)
        .collect();
    (count > 0 && args.len() == count).then(|| args.join(" "))
}

/// Whether ssh encrypts faster with AES-GCM than with its default, ChaCha20: about 4 times on a
/// processor with AES instructions, but far slower on one without. Only claimed for x86_64 Linux:
/// macOS's own ssh is built on LibreSSL, which only lately uses those instructions on ARM64.
pub fn fast_aes_gcm() -> bool {
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    return is_x86_feature_detected!("aes") && is_x86_feature_detected!("pclmulqdq");
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    false
}

/// Wait up to `limit` for the `program` that was process `pid` to be gone on Linux. It frees a
/// process's memory, which takes a while for a large VM, before it closes its files and ports;
/// by then the process has no command line, and QEMU has removed its pid file.
pub fn wait_exited(pid: i32, program: &str, limit: std::time::Duration) {
    let deadline = std::time::Instant::now() + limit;
    while !MACOS && holds_files(pid, program) && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

fn holds_files(pid: i32, program: &str) -> bool {
    let threads = std::fs::read_dir(format!("/proc/{pid}/task")).map_or(0, |d| d.count());
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .is_ok_and(|stat| has_files(&stat, threads, program))
}

/// `holds_files`, from a `/proc/<pid>/stat` and the number of threads left. A zombie holds
/// nothing any more, unless it is only the first of several threads.
fn has_files(stat: &str, threads: usize, program: &str) -> bool {
    let Some((name, rest)) = stat.rsplit_once(')') else {
        return false;
    };
    let zombie = rest.trim_start().starts_with(['Z', 'X']);
    name.contains(program) && (!zombie || threads > 1)
}

/// When process `pid` started, in words that tell it apart from a later process given the same
/// pid. On Linux not what `ps` prints: that is counted back from the clock, so it changes for a
/// running process when the clock is set.
pub fn process_start(pid: u32) -> Option<String> {
    if !MACOS {
        let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        return Some(format!("{} {}", boot.trim(), start_ticks(&stat)?));
    }
    // A dead owner is the usual answer for a stopped VM; it needs no `ps`.
    if !crate::instance::pid_exists(pid as i32) {
        return None;
    }
    let out = std::process::Command::new("ps")
        .args(["-o", "lstart=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (out.status.success() && !s.is_empty()).then_some(s)
}

/// How long process `pid` has kept processors busy so far, on Linux.
pub fn cpu_time(pid: i32) -> Option<std::time::Duration> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    Some(std::time::Duration::from_millis(busy_ticks(&stat)? * 10))
}

/// `utime` plus `stime` in a `/proc/<pid>/stat`, in hundredths of a second.
fn busy_ticks(stat: &str) -> Option<u64> {
    let mut f = stat.rsplit_once(')')?.1.split_whitespace().skip(11);
    Some(f.next()?.parse::<u64>().ok()? + f.next()?.parse::<u64>().ok()?)
}

/// `starttime` in a `/proc/<pid>/stat`: ticks since the computer started. The process's name,
/// in parentheses, can hold anything.
fn start_ticks(stat: &str) -> Option<&str> {
    stat.rsplit_once(')')?.1.split_whitespace().nth(19)
}

/// This computer's processor model, from `/proc/cpuinfo`. Saved memory holds what the guest found
/// out about it, so it only comes back on the same one. None on a Mac, or when it isn't said.
///
/// An emulated processor is QEMU's own, the same on every computer.
pub fn cpu_model() -> Option<String> {
    if MACOS {
        return None;
    }
    if emulated() {
        return Some("software emulation".into());
    }
    model_in(&std::fs::read_to_string("/proc/cpuinfo").ok()?)
}

fn model_in(cpuinfo: &str) -> Option<String> {
    const FIELDS: [&str; 7] = [
        "vendor_id",
        "cpu family",
        "model",
        "model name",
        "CPU implementer",
        "CPU variant",
        "CPU part",
    ];
    // A computer can have cores of several models; they are listed in a fixed order.
    let mut found: Vec<String> = vec![];
    for core in cpuinfo.split("\n\n") {
        let model = core
            .lines()
            .filter_map(|l| l.split_once(':'))
            .filter(|(k, _)| FIELDS.contains(&k.trim()))
            .map(|(_, v)| v.trim())
            .collect::<Vec<_>>()
            .join(" ");
        if !model.is_empty() && !found.contains(&model) {
            found.push(model);
        }
    }
    (!found.is_empty()).then(|| found.join(", "))
}

/// Fail if this processor can't run the FEX of the x86apps images, which is built for ARMv8.4:
/// every Apple Silicon chip has that, but a Raspberry Pi or an Ampere Altra doesn't.
pub fn check_fex() -> Result<()> {
    if MACOS || Arch::HOST != Arch::Arm64 {
        return Ok(());
    }
    if std::fs::read_to_string("/proc/cpuinfo").is_ok_and(|c| !has_armv8_4(&c)) {
        bail!(
            "x86apps images need an ARMv8.4 processor (Apple Silicon, AWS Graviton3, Ampere \
             AmpereOne or newer), which this computer doesn't have"
        );
    }
    Ok(())
}

/// Whether every processor in `/proc/cpuinfo` lists the features ARMv8.4 added that compilers use.
/// One that lists none at all isn't judged.
fn has_armv8_4(cpuinfo: &str) -> bool {
    cpuinfo
        .lines()
        .filter_map(|l| l.strip_prefix("Features")?.split_once(':'))
        .all(|(_, f)| {
            ["ilrcpc", "flagm"]
                .iter()
                .all(|want| f.split_whitespace().any(|have| have == *want))
        })
}

/// Whether copying a file in `dir` takes no space, as `std::fs::copy` shares its blocks: on APFS,
/// and on Linux's Btrfs and XFS but not ext4 (see `layers`).
pub fn copies_are_free(dir: &Path) -> bool {
    if MACOS {
        return true;
    }
    let probe = probe_name(dir, ".clone-probe");
    let copy = probe.with_extension("copy");
    let cloned = std::fs::write(&probe, [1; 4096]).is_ok()
        && std::process::Command::new("cp")
            .arg("--reflink=always")
            .args([&probe, &copy])
            .output()
            .is_ok_and(|o| o.status.success());
    let _ = std::fs::remove_file(&probe);
    let _ = std::fs::remove_file(&copy);
    cloned
}

/// The biggest file `copy_file` copies without a `cp`, which takes longer to start: firmware
/// variables fit.
#[cfg(target_os = "linux")]
const SMALL_COPY: u64 = 64 << 20;

/// `copy_file`: shares the blocks if it can, else copies only the data between the holes.
#[cfg(target_os = "linux")]
fn copy_small(from: &Path, to: &Path) -> std::io::Result<()> {
    use std::io::{Read, Seek, SeekFrom};
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::fs::PermissionsExt;
    let mut source = std::fs::File::open(from)?;
    let meta = source.metadata()?;
    let mode = meta.permissions();
    let mut copy = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(mode.mode())
        .open(to)?;
    copy.set_permissions(mode)?;
    let (src, size) = (source.as_raw_fd(), meta.len() as libc::off_t);
    // SAFETY: ioctl(2) on two descriptors we own.
    if unsafe { libc::ioctl(copy.as_raw_fd(), libc::FICLONE, src) } == 0 {
        return Ok(());
    }
    let mut at = 0;
    while at < size {
        // SAFETY: lseek(2) on a descriptor we own; -1 past the last data (ENXIO), and where the
        // file system has no holes it says it is all data.
        let data = unsafe { libc::lseek(src, at, libc::SEEK_DATA) };
        if data < 0 {
            match std::io::Error::last_os_error().raw_os_error() {
                Some(libc::ENXIO) => break,
                _ => return std::fs::copy(from, to).map(drop),
            }
        }
        // SAFETY: as above.
        let hole = match unsafe { libc::lseek(src, data, libc::SEEK_HOLE) } {
            end if end > data => end,
            _ => size,
        };
        source.seek(SeekFrom::Start(data as u64))?;
        copy.seek(SeekFrom::Start(data as u64))?;
        std::io::copy(&mut source.by_ref().take((hole - data) as u64), &mut copy)?;
        at = hole;
    }
    copy.set_len(size as u64)
}

/// Whether files in `dir` can have several names, which some file systems (exFAT, network ones)
/// don't know.
pub fn has_hard_links(dir: &Path) -> bool {
    let probe = probe_name(dir, ".link-probe");
    let link = probe.with_extension("link");
    let linked = std::fs::write(&probe, "").is_ok() && std::fs::hard_link(&probe, &link).is_ok();
    let _ = std::fs::remove_file(&probe);
    let _ = std::fs::remove_file(&link);
    linked
}

/// A name in `dir` of its own for each call: calls that overlap would delete each other's.
fn probe_name(dir: &Path, kind: &str) -> PathBuf {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    dir.join(format!("{kind}-{}-{n}", std::process::id()))
}

/// `std::fs::copy`, but a file's holes stay holes on Linux too: written out as zeros, those of a
/// VM's disk (what its guest freed) take time and space again in every copy.
pub fn copy_file(from: &Path, to: &Path) -> std::io::Result<()> {
    #[cfg(target_os = "linux")]
    if std::fs::metadata(from)?.len() <= SMALL_COPY {
        return copy_small(from, to);
    }
    if !MACOS
        && let Ok(cp) = std::process::Command::new("cp")
            .env("LC_ALL", "C")
            .args(["--reflink=auto", "--sparse=auto", "--"])
            .args([from, to])
            .output()
    {
        if cp.status.success() {
            return Ok(());
        }
        if String::from_utf8_lossy(&cp.stderr).contains("No space left") {
            return Err(std::io::ErrorKind::StorageFull.into());
        }
        // A `cp` without these options. What another failure left may be read-only.
        let _ = std::fs::remove_file(to);
    }
    std::fs::copy(from, to).map(drop)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Arch {
    Arm64,
    X86_64,
}

impl Arch {
    #[cfg(target_arch = "aarch64")]
    pub const HOST: Arch = Arch::Arm64;
    #[cfg(target_arch = "x86_64")]
    pub const HOST: Arch = Arch::X86_64;

    /// An architecture as an image records it (`ImageInfo::arch`): `arm64` (dpkg, Windows),
    /// `amd64` (the same two) or a kernel's name for it.
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "arm64" | "aarch64" => Some(Arch::Arm64),
            "amd64" | "x86_64" => Some(Arch::X86_64),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Arch::Arm64 => "ARM64",
            Arch::X86_64 => "x86_64",
        }
    }

    /// Debian's and Ubuntu's name for it.
    pub fn dpkg(self) -> &'static str {
        match self {
            Arch::Arm64 => "arm64",
            Arch::X86_64 => "amd64",
        }
    }

    /// QEMU's name for it, also in firmware descriptors.
    fn qemu_name(self) -> &'static str {
        match self {
            Arch::Arm64 => "aarch64",
            Arch::X86_64 => "x86_64",
        }
    }

    pub fn qemu(self) -> &'static str {
        match self {
            Arch::Arm64 => "qemu-system-aarch64",
            Arch::X86_64 => "qemu-system-x86_64",
        }
    }

    /// The machine type VMs get; QEMU makes it an alias of its newest versioned one.
    pub fn machine(self) -> &'static str {
        match self {
            Arch::Arm64 => "virt",
            Arch::X86_64 => "q35",
        }
    }
}

/// The parts of Hyper-V's interface that KVM offers and Windows uses when it finds them: cheaper
/// clocks and timers, and no false hang reports when the host is busy. They can be saved and
/// restored with the VM.
const HYPERV: &str =
    "host,hv-relaxed,hv-vapic,hv-spinlocks=0xfff,hv-vpindex,hv-synic,hv-time,hv-stimer";

/// Whether VMs run in QEMU's software emulation (TCG) because this computer has no KVM: a cloud
/// machine that is itself a VM without nested virtualization, or a container without `/dev/kvm`.
/// Asked each time, as the KVM module can be loaded while the MCP server runs. A device that is
/// there but can't be opened is not this: `check_acceleration` says how to get access.
pub fn emulated() -> bool {
    !MACOS && !Path::new(KVM).exists()
}

const KVM: &str = "/dev/kvm";

/// What brings KVM to a computer that has none, where anything does.
pub const KVM_HINT: &str = "turn on virtualization in the computer's firmware settings, or nested \
                            virtualization if this is a VM";

/// How much longer to wait for a guest to boot or be set up: emulated ones take several times
/// longer.
pub fn patience() -> u32 {
    if emulated() { 8 } else { 1 }
}

/// QEMU's `-cpu` for an emulated guest: all it can emulate, but not what is slower emulated than
/// done another way: 5-level page tables, and copying memory with one instruction, which QEMU does
/// byte by byte; virtual machines of its own, on which Windows would run itself; on ARM64 the standard
/// pointer authentication. And a promise that its clock runs evenly: without that, guests read the
/// time from a device, which takes them out of emulated code each time. Nor SMAP: before QEMU
/// 9.1 a program that returns with IRETQ, as Windows' own do, then faults forever.
fn emulated_cpu(arch: Arch) -> &'static str {
    match arch {
        Arch::Arm64 => "max,pauth-impdef=on",
        Arch::X86_64 => "max,la57=off,erms=off,fsrm=off,svm=off,smap=off,invtsc=on",
    }
}

/// QEMU's `-cpu` for a guest other than macOS.
pub fn guest_cpu(arch: Arch, macos: bool, emulated: bool, windows: bool) -> &'static str {
    match (emulated, windows) {
        (true, _) => emulated_cpu(arch),
        (false, true) => windows_cpu(arch, macos),
        (false, false) => "host",
    }
}

/// QEMU's `-cpu` for a Windows guest.
fn windows_cpu(arch: Arch, macos: bool) -> &'static str {
    match (arch, macos) {
        (Arch::X86_64, false) => HYPERV,
        _ => "host",
    }
}

/// The QEMU options that depend on the host: `machine` with its accelerator and `cpu`, and what
/// makes the two machine types alike.
pub fn machine_args(
    arch: Arch,
    macos: bool,
    emulated: bool,
    machine: &str,
    cpu: &str,
) -> Vec<String> {
    let (options, accel) = match (arch, macos) {
        (Arch::Arm64, true) => (",highmem=on", "hvf"),
        // `max` is the newest interrupt controller the host's KVM offers. QEMU otherwise prefers
        // version 2, which ends at 8 CPUs.
        (Arch::Arm64, false) => (",highmem=on,gic-version=max", "kvm"),
        (Arch::X86_64, true) => ("", "hvf"),
        (Arch::X86_64, false) => ("", "kvm"),
    };
    // One thread for each of the guest's processors, which is not the default everywhere.
    let accel = if emulated { "tcg,thread=multi" } else { accel };
    let mut args = vec![
        "-machine".to_string(),
        format!("{machine}{options}"),
        "-accel".into(),
        accel.into(),
        "-cpu".into(),
        cpu.into(),
    ];
    match arch {
        Arch::Arm64 => args.extend(
            [
                "-fw_cfg",
                "name=opt/org.tianocore/UninstallMemAttrProtocol,string=y",
            ]
            .map(String::from),
        ),
        // A PC comes with a VGA card, which would be the first screen; `virt` has none.
        Arch::X86_64 => args.extend(["-vga", "none"].map(String::from)),
    }
    args
}

/// Fail, saying what to do, if the host's virtualization is there but QEMU couldn't use it.
/// Without any, VMs are `emulated`.
pub fn check_acceleration() -> Result<()> {
    if MACOS || emulated() {
        return Ok(());
    }
    check_kvm(Path::new(KVM))
}

fn check_kvm(device: &Path) -> Result<()> {
    use std::io::ErrorKind;
    let opened = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(device);
    match opened {
        Ok(_) => Ok(()),
        Err(e) if e.kind() == ErrorKind::PermissionDenied => bail!(
            "no permission to use {}; run: sudo usermod -aG kvm $USER, then log out and back in",
            device.display()
        ),
        Err(e) if e.kind() == ErrorKind::NotFound => bail!(
            "KVM is not available ({} is missing); {KVM_HINT}",
            device.display()
        ),
        Err(e) => bail!("KVM is not available ({}: {e})", device.display()),
    }
}

/// An image of a QEMU flash drive.
#[derive(Debug, PartialEq, Eq)]
pub struct Flash {
    pub path: PathBuf,
    /// `raw` or `qcow2`.
    pub format: String,
}

impl Flash {
    fn raw(path: PathBuf) -> Self {
        Self {
            path,
            format: "raw".into(),
        }
    }

    /// The size of the drive, which for qcow2 isn't the file's.
    pub fn size(&self) -> Result<u64> {
        if self.format == "raw" {
            return Ok(std::fs::metadata(&self.path)?.len());
        }
        crate::qcow2::virtual_size(&self.path)
    }
}

/// UEFI firmware: its code, and the empty variable store a new VM gets a copy of.
#[derive(Debug, PartialEq, Eq)]
pub struct Firmware {
    pub code: Flash,
    pub vars: Flash,
}

/// The firmware for `arch`: the build QEMU ships next to its binary `qemu` (Homebrew, or QEMU
/// built from source), else the one the Linux distribution describes.
pub fn firmware(arch: Arch, qemu: &Path) -> Option<Firmware> {
    let resolved = std::fs::canonicalize(qemu).unwrap_or_else(|_| qemu.to_path_buf());
    for bin in [qemu, &resolved] {
        if let Some(prefix) = bin.parent().and_then(Path::parent) {
            let share = prefix.join("share/qemu");
            let code = share.join(format!("edk2-{}-code.fd", arch.qemu_name()));
            // QEMU has one variable store per processor family, named after its 32-bit member.
            let vars = share.join(match arch {
                Arch::Arm64 => "edk2-arm-vars.fd",
                Arch::X86_64 => "edk2-i386-vars.fd",
            });
            if code.is_file() {
                return Some(Firmware {
                    code: Flash::raw(code),
                    vars: Flash::raw(vars),
                });
            }
        }
    }
    if MACOS {
        return None;
    }
    described_firmware(
        arch,
        &[
            Path::new("/etc/qemu/firmware"),
            Path::new("/usr/share/qemu/firmware"),
        ],
    )
}

/// The firmware for `arch` among the descriptors in `dirs`. Distributions keep their builds in
/// different places, and each installs JSON files naming them in the format of QEMU's
/// docs/interop/firmware.json. A file in an earlier directory hides its namesakes in later
/// ones, and names sort by priority.
fn described_firmware(arch: Arch, dirs: &[&Path]) -> Option<Firmware> {
    let mut files = std::collections::BTreeMap::new();
    for dir in dirs {
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            if e.path().extension().is_some_and(|x| x == "json") {
                files.entry(e.file_name()).or_insert(e.path());
            }
        }
    }
    let described: Vec<Value> = files
        .values()
        .filter_map(|p| serde_json::from_slice(&std::fs::read(p).ok()?).ok())
        .collect();
    // Guests here never need Secure Boot, and plain builds boot them all.
    [false, true].iter().find_map(|&secure_boot| {
        described
            .iter()
            .filter(|d| has(&d["features"], "secure-boot") == secure_boot)
            .find_map(|d| usable_firmware(arch, d))
    })
}

fn has(list: &Value, item: &str) -> bool {
    list.as_array()
        .is_some_and(|l| l.iter().any(|v| v.as_str() == Some(item)))
}

/// The firmware the descriptor `d` names, if VMs of `arch` can boot with it.
fn usable_firmware(arch: Arch, d: &Value) -> Option<Firmware> {
    let targets = d["targets"].as_array()?;
    let ours = targets.iter().any(|t| {
        t["architecture"] == arch.qemu_name()
            && t["machines"].as_array().is_some_and(|m| {
                m.iter()
                    .filter_map(Value::as_str)
                    .any(|m| m.contains(arch.machine()))
            })
    });
    // Keys that only let signed systems boot, and a mode agentpc's machines don't have.
    let unfit = ["enrolled-keys", "requires-smm"]
        .iter()
        .any(|f| has(&d["features"], f));
    let map = &d["mapping"];
    // Without variables of its own (`stateless`, or no template) a build can't use a VM's.
    let split = map["device"] == "flash" && matches!(map["mode"].as_str(), None | Some("split"));
    if !ours || unfit || !split {
        return None;
    }
    let flash = |file: &Value| {
        let format = file["format"].as_str()?;
        let path = PathBuf::from(file["filename"].as_str()?);
        (matches!(format, "raw" | "qcow2") && path.is_file()).then(|| Flash {
            path,
            format: format.into(),
        })
    };
    Some(Firmware {
        code: flash(&map["executable"])?,
        vars: flash(&map["nvram-template"])?,
    })
}

/// `MemTotal` in `/proc/meminfo`, in bytes.
pub fn meminfo_total(meminfo: &str) -> Option<u64> {
    meminfo_bytes(meminfo, "MemTotal:")
}

/// Bytes that programs can still get without swapping. None where Linux doesn't say (a Mac).
pub fn memory_available() -> Option<u64> {
    let meminfo = std::fs::read_to_string("/proc/meminfo").ok()?;
    meminfo_bytes(&meminfo, "MemAvailable:")
}

fn meminfo_bytes(meminfo: &str, name: &str) -> Option<u64> {
    let kb: u64 = meminfo
        .lines()
        .find_map(|l| l.strip_prefix(name))?
        .trim()
        .strip_suffix("kB")?
        .trim()
        .parse()
        .ok()?;
    Some(kb * 1024)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_mac_keeps_its_machine_options() {
        assert_eq!(
            machine_args(Arch::Arm64, true, false, "virt-11.1", "host"),
            [
                "-machine",
                "virt-11.1,highmem=on",
                "-accel",
                "hvf",
                "-cpu",
                "host",
                "-fw_cfg",
                "name=opt/org.tianocore/UninstallMemAttrProtocol,string=y",
            ]
        );
    }

    #[test]
    fn a_process_is_known_by_its_command_and_start() {
        let me = std::process::id();
        let start = process_start(me).unwrap();
        assert_eq!(process_start(me), Some(start));
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let pid = child.id();
        // Until the child has become `sleep`, it is still this test.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while command_line(pid as i32).unwrap().trim() != "sleep 30" {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(command_line(pid as i32).unwrap(), "");
        assert_eq!(process_start(pid), None);
    }

    #[test]
    fn a_copy_keeps_the_content_the_mode_and_the_holes() {
        use std::os::unix::fs::{FileExt, MetadataExt, PermissionsExt};
        let dir = std::env::temp_dir().join(format!("agentpc-copy-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (from, to) = (dir.join("-from"), dir.join("to"));
        let file = std::fs::File::create(&from).unwrap();
        file.write_all_at(b"end", 8 << 20).unwrap();
        file.set_permissions(std::fs::Permissions::from_mode(0o400))
            .unwrap();
        copy_file(&from, &to).unwrap();
        assert!(std::fs::read(&from).unwrap() == std::fs::read(&to).unwrap());
        let meta = std::fs::metadata(&to).unwrap();
        assert_eq!(meta.mode() & 0o777, 0o400);
        if !MACOS {
            assert!(meta.blocks() * 512 < 1 << 20, "{} blocks", meta.blocks());
        }
        assert!(copy_file(&dir.join("missing"), &to).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn arguments_are_read_from_the_kernels_reply() {
        let reply = |count: i32, rest: &[u8]| args_in(&[&count.to_ne_bytes(), rest].concat());
        let rest = b"/bin/qemu\0\0\0\0qemu\0-name\0\0a b\0HOME=/x\0";
        assert_eq!(reply(4, rest).as_deref(), Some("qemu -name  a b"));
        assert_eq!(reply(1, rest).as_deref(), Some("qemu"));
        assert_eq!(reply(0, rest), None);
        assert_eq!(reply(-1, rest), None);
        assert_eq!(reply(9, b"/bin/qemu\0\0qemu\0"), None);
        assert_eq!(reply(1, b"/bin/qemu"), None);
        assert_eq!(args_in(b"\x01"), None);
    }

    #[test]
    fn start_ticks_are_read_past_any_process_name() {
        let stat = "7 (a) b (c) S 1 7 7 0 -1 4194560 1 0 0 0 0 0 0 0 20 0 1 0 12345 99 1";
        assert_eq!(start_ticks(stat), Some("12345"));
        assert_eq!(start_ticks("7 (a) S 1"), None);
        let stat = "7 (a) b) S 1 2 3 4 5 6 7 8 9 10 250 31 0 0";
        assert_eq!(busy_ticks(stat), Some(281));
        assert_eq!(busy_ticks("7 (a) S 1"), None);
    }

    #[test]
    fn an_exiting_program_has_its_files_until_its_last_thread_is_done() {
        let stat = |name: &str, state: &str| format!("7 ({name}) {state} 1 7 7 0");
        let qemu = |state, threads| has_files(&stat("qemu-system-x86", state), threads, "qemu");
        assert!(qemu("R", 1));
        assert!(qemu("D", 1));
        assert!(qemu("Z", 2));
        assert!(!qemu("Z", 1));
        assert!(!has_files(&stat("kworker/0:1", "I"), 1, "qemu"));
        assert!(!has_files("", 0, "qemu"));
    }

    #[test]
    fn waits_for_a_process_to_exit() {
        use std::time::{Duration, Instant};
        let mut child = std::process::Command::new("sleep")
            .arg("1")
            .spawn()
            .unwrap();
        let pid = child.id() as i32;
        while !MACOS && !holds_files(pid, "sleep") {
            std::thread::sleep(Duration::from_millis(5)); // not `sleep` yet
        }
        let start = Instant::now();
        wait_exited(pid, "sleep", Duration::from_millis(50));
        assert!(
            start.elapsed() < Duration::from_millis(900),
            "past its limit"
        );
        wait_exited(pid, "sleep", Duration::from_secs(20));
        assert!(start.elapsed() < Duration::from_secs(15));
        assert!(MACOS || child.try_wait().unwrap().is_some());
        let _ = child.wait();
    }

    #[test]
    fn processors_are_told_apart_by_model() {
        let core = |n: u32, model: u32, mhz: u32| {
            format!(
                "processor\t: {n}\nvendor_id\t: AuthenticAMD\nmodel\t\t: {model}\n\
                 cpu MHz\t\t: {mhz}\n\n"
            )
        };
        let one = model_in(&core(0, 17, 2000));
        assert_eq!(one.as_deref(), Some("AuthenticAMD 17"));
        assert_eq!(one, model_in(&(core(0, 17, 2100) + &core(1, 17, 3000))));
        assert_ne!(one, model_in(&core(0, 1, 2000)));
        assert_eq!(model_in(""), None);
    }

    #[test]
    fn fex_needs_armv8_4_on_every_core() {
        let v8_4 = "Features\t: fp asimd ilrcpc flagm\n";
        let v8_2 = "Features\t: fp asimd lrcpc asimddp\n";
        assert!(has_armv8_4(v8_4));
        assert!(!has_armv8_4(v8_2));
        assert!(!has_armv8_4(&format!("{v8_4}{v8_2}")));
        assert!(has_armv8_4(""));
    }

    #[test]
    fn an_updated_binary_is_found_at_its_path() {
        let gone = Path::new("/nonexistent/agentpc (deleted)");
        let want = if MACOS {
            gone
        } else {
            Path::new("/nonexistent/agentpc")
        };
        assert_eq!(installed_path(gone), want);
        assert_eq!(installed_path(Path::new("/bin/sh")), Path::new("/bin/sh"));
    }

    #[test]
    fn app_settings_are_where_each_system_keeps_them() {
        let home = Path::new("/home/a");
        let dir = |macos, xdg: Option<&str>| config_dir(macos, home, xdg.map(Into::into));
        assert_eq!(
            dir(true, Some("/x")),
            home.join("Library/Application Support")
        );
        assert_eq!(dir(false, None), home.join(".config"));
        assert_eq!(dir(false, Some("/x")), Path::new("/x"));
        assert_eq!(dir(false, Some("relative")), home.join(".config"));
    }

    #[test]
    fn linux_hosts_use_kvm_or_else_emulation() {
        for arch in [Arch::Arm64, Arch::X86_64] {
            let args = |emulated| machine_args(arch, false, emulated, arch.machine(), "x");
            assert_eq!(args(false)[2..4], ["-accel", "kvm"], "{arch:?}");
            assert_eq!(args(true)[2..4], ["-accel", "tcg,thread=multi"]);
            // An emulated guest can't be given the host's processor, nor KVM's Hyper-V interface.
            for windows in [false, true] {
                assert!(guest_cpu(arch, false, true, windows).starts_with("max,"));
                assert!(guest_cpu(arch, false, false, windows).starts_with("host"));
            }
        }
    }

    #[test]
    fn windows_gets_hyper_v_features_from_kvm_on_x86_64() {
        assert!(windows_cpu(Arch::X86_64, false).contains("hv-time"));
        for (arch, macos) in [
            (Arch::X86_64, true),
            (Arch::Arm64, true),
            (Arch::Arm64, false),
        ] {
            assert_eq!(windows_cpu(arch, macos), "host");
        }
    }

    #[test]
    fn image_architectures_are_recognized() {
        assert_eq!(Arch::parse("arm64"), Some(Arch::Arm64));
        assert_eq!(Arch::parse("amd64"), Some(Arch::X86_64));
        assert_eq!(Arch::parse(""), None);
    }

    #[test]
    fn kvm_problems_say_what_to_do() {
        let missing = std::env::temp_dir().join("agentpc-no-such-kvm");
        let e = check_kvm(&missing).unwrap_err().to_string();
        assert!(e.contains("turn on virtualization"), "{e}");
        assert!(check_kvm(Path::new("/dev/null")).is_ok());
    }

    #[test]
    fn total_memory_is_read_from_meminfo() {
        let text = "MemTotal:       16303428 kB\nMemFree:         8000000 kB\n";
        assert_eq!(meminfo_total(text), Some(16_303_428 * 1024));
        assert_eq!(meminfo_bytes(text, "MemFree:"), Some(8_000_000 * 1024));
        assert_eq!(meminfo_total("MemFree: 1 kB\n"), None);
    }

    #[test]
    fn a_flash_drives_size_is_the_guests() {
        let path = std::env::temp_dir().join(format!("agentpc-flash-{}", std::process::id()));
        let flash = |format: &str| Flash {
            path: path.clone(),
            format: format.into(),
        };
        let mut qcow2 = b"QFI\xfb".to_vec();
        qcow2.resize(24, 0);
        qcow2.extend(540_672u64.to_be_bytes());
        qcow2.resize(4096, 0);
        std::fs::write(&path, qcow2).unwrap();
        assert_eq!(flash("qcow2").size().unwrap(), 540_672);
        assert_eq!(flash("raw").size().unwrap(), 4096);
        std::fs::write(&path, [0; 64]).unwrap();
        assert!(flash("qcow2").size().is_err());
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn firmware_is_found_through_the_distribution_descriptors() {
        let root = std::env::temp_dir().join(format!("agentpc-firmware-{}", std::process::id()));
        let (etc, share) = (root.join("etc"), root.join("share"));
        std::fs::create_dir_all(&etc).unwrap();
        std::fs::create_dir_all(&share).unwrap();
        let describe = |dir: &Path, name: &str, arch: &str, format: &str, features: Value| {
            let code = root.join(name).with_extension("fd");
            std::fs::write(&code, "").unwrap();
            let machine = if arch == "aarch64" {
                "virt-*"
            } else {
                "pc-q35-*"
            };
            let d = json!({
                "mapping": {
                    "device": "flash",
                    "executable": {"filename": code, "format": format},
                    "nvram-template": {"filename": code, "format": format},
                },
                "targets": [{"architecture": arch, "machines": [machine]}],
                "features": features,
            });
            std::fs::write(dir.join(name), d.to_string()).unwrap();
            code
        };
        let dirs = [etc.as_path(), share.as_path()];
        let path = |arch| described_firmware(arch, &dirs).map(|f| f.code.path);

        describe(
            &share,
            "10-keys.json",
            "aarch64",
            "raw",
            json!(["secure-boot", "enrolled-keys"]),
        );
        describe(
            &share,
            "20-smm.json",
            "x86_64",
            "raw",
            json!(["requires-smm"]),
        );
        assert_eq!(path(Arch::Arm64), None);
        assert_eq!(path(Arch::X86_64), None);

        // A Secure Boot build without keys will do, but a plain one is better.
        let secure = describe(
            &share,
            "30-sb.json",
            "aarch64",
            "raw",
            json!(["secure-boot"]),
        );
        assert_eq!(path(Arch::Arm64), Some(secure));
        let plain = describe(&share, "60-plain.json", "aarch64", "qcow2", json!([]));
        assert_eq!(
            described_firmware(Arch::Arm64, &dirs),
            Some(Firmware {
                code: Flash {
                    path: plain.clone(),
                    format: "qcow2".into()
                },
                vars: Flash {
                    path: plain,
                    format: "qcow2".into()
                },
            })
        );
        assert_eq!(path(Arch::X86_64), None);

        // The administrator's file replaces the distribution's of the same name.
        std::fs::write(etc.join("60-plain.json"), "{}").unwrap();
        assert_eq!(path(Arch::Arm64), Some(root.join("30-sb.fd")));
        std::fs::remove_dir_all(root).unwrap();
    }
}
