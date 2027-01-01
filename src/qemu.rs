//! Launching QEMU (HVF on macOS, KVM on Linux) and driving it over QMP.

use std::ffi::OsString;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use crate::host::Arch;
use crate::instance::{Instance, Os, kill, pid_alive};
use crate::log;

pub fn qemu_bin() -> Result<PathBuf> {
    which(Arch::HOST.qemu()).with_context(|| format!("qemu not found; {}", crate::setup::QEMU_HINT))
}

/// The EDK2 (UEFI) firmware VMs start with.
pub fn edk2() -> Result<crate::host::Firmware> {
    let bin = qemu_bin()?;
    crate::host::firmware(Arch::HOST, &bin).with_context(|| {
        format!(
            "no {} UEFI firmware found for {}; {}",
            Arch::HOST.name(),
            bin.display(),
            crate::setup::QEMU_HINT
        )
    })
}

/// Write an empty firmware variable store.
pub fn create_vars(vars: &Path) -> Result<()> {
    if Arch::HOST == Arch::Arm64 {
        // The ARM64 firmware formats a blank one.
        std::fs::File::create(vars)?.set_len(64 << 20)?;
        return Ok(());
    }
    let template = edk2()?.vars;
    crate::ops::run(
        "qemu-img",
        &[
            "convert",
            "-f",
            &template.format,
            "-O",
            "raw",
            &template.path.to_string_lossy(),
            &vars.to_string_lossy(),
        ],
    )
}

/// Replace a variable store this computer's firmware can't use with an empty one. On a PC it sits
/// right below the firmware's code, so its size must be the one that build was made for, and
/// distributions ship different ones: an image or a VM can come from another. Losing the
/// variables is harmless, as the disks boot from the default path.
fn fit_vars(inst: &Instance) -> Result<()> {
    if Arch::HOST == Arch::X86_64 && std::fs::metadata(inst.vars())?.len() != edk2()?.vars.size()? {
        log!(
            "{}: resetting its firmware settings to fit this computer's",
            inst.name
        );
        create_vars(&inst.vars())?;
    }
    Ok(())
}

/// The display device VMs use.
pub const DISPLAY_DEVICE: &str = "virtio-gpu-pci";

/// Whether QEMU has it: some distributions package it apart, and no VM starts without it.
pub fn has_display_device() -> bool {
    qemu_bin()
        .and_then(|bin| Ok(Command::new(bin).args(["-device", "help"]).output()?))
        .is_ok_and(|out| {
            String::from_utf8_lossy(&out.stdout).contains(&format!("\"{DISPLAY_DEVICE}\""))
        })
}

pub fn which(cmd: &str) -> Option<PathBuf> {
    std::env::var_os("PATH")?
        .to_str()?
        .split(':')
        .map(|d| Path::new(d).join(cmd))
        .find(|p| p.is_file())
}

/// The concrete versioned machine type that `virt` (`q35` on x86_64) currently aliases (e.g.
/// `virt-11.1`), from `-machine help`. Saved states record it so they resume on the exact
/// machine they were made on; a fresh boot uses whatever `virt` means today. Falls back to
/// `virt`.
pub fn machine_type() -> String {
    static CACHED: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    CACHED
        .get_or_init(|| {
            let alias = Arch::HOST.machine();
            let Ok(bin) = qemu_bin() else {
                return alias.into();
            };
            let Ok(out) = Command::new(bin).args(["-machine", "help"]).output() else {
                return alias.into();
            };
            String::from_utf8_lossy(&out.stdout)
                .lines()
                .find_map(|l| {
                    let mut it = l.split_whitespace();
                    (it.next() == Some(alias)).then(|| {
                        l.split_once("alias of ")
                            .and_then(|(_, r)| {
                                r.trim().trim_end_matches(')').split_whitespace().next()
                            })
                            .unwrap_or(alias)
                            .to_string()
                    })
                })
                .unwrap_or_else(|| alias.into())
        })
        .clone()
}

/// QEMU's version, as in `8.2.2`.
pub fn version() -> Result<String> {
    let out = Command::new(qemu_bin()?).arg("--version").output()?;
    String::from_utf8_lossy(&out.stdout)
        .split_once("version ")
        .and_then(|(_, rest)| rest.split_whitespace().next())
        .map(str::to_string)
        .context("QEMU doesn't tell its version")
}

/// Sidecar next to a saved-state file recording the machine type it was captured on.
fn machine_sidecar(state: &Path) -> PathBuf {
    let mut s = state.as_os_str().to_owned();
    s.push(".machine");
    PathBuf::from(s)
}

/// The machine type to launch a resumed state with: its recorded sidecar, or `virt` for a
/// legacy state saved before sidecars existed.
fn resume_machine(state: &Path) -> String {
    std::fs::read_to_string(machine_sidecar(state))
        .ok()
        .and_then(|s| Some(s.lines().next()?.trim().to_string()))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| Arch::HOST.machine().into())
}

/// What `machine_sidecar` records on this computer: the machine type and, on Linux, the
/// processor (see `check_same_cpu`).
fn sidecar_text(machine: &str, cpu: Option<&str>) -> String {
    cpu.map_or(machine.into(), |cpu| format!("{machine}\n{cpu}"))
}

/// Fail if `state` was saved on another processor model than `cpu`. QEMU loads such memory, and
/// the guest then crashes on what this processor lacks. One that doesn't say passes.
fn check_same_cpu(state: &Path, cpu: Option<&str>) -> Result<()> {
    let saved = std::fs::read_to_string(machine_sidecar(state)).unwrap_or_default();
    match (saved.lines().nth(1), cpu) {
        (Some(saved), Some(cpu)) if saved != cpu => {
            bail!("its memory was saved on another processor ({saved}; this is {cpu})")
        }
        _ => Ok(()),
    }
}

/// Boot an instance in the background. `extra` adds install media for image builds.
/// src/hvf_tso.c, built by build.rs: injected into QEMU for x86apps VMs, it turns on the
/// CPU's TSO mode for every vCPU so FEX needn't emulate x86 memory ordering.
#[cfg(target_os = "macos")]
const HVF_TSO: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/hvf-tso.dylib"));
/// KVM has no switch for TSO, so FEX emulates it on Linux.
#[cfg(not(target_os = "macos"))]
const HVF_TSO: &[u8] = &[];

/// Where a library this build injects into QEMU lives, named by its hash so an upgrade never
/// rewrites one a running QEMU has loaded (`clean` removes the other builds' copies).
fn library_path(name: &str, extension: &str, library: &[u8]) -> PathBuf {
    use sha2::{Digest, Sha256};
    let hash = Sha256::digest(library);
    let name = format!(
        "{name}-{:x}.{extension}",
        u32::from_be_bytes([hash[0], hash[1], hash[2], hash[3]])
    );
    crate::instance::home().join("lib").join(name)
}

/// See `library_path`.
pub fn hvf_tso_path() -> PathBuf {
    library_path("hvf-tso", "dylib", HVF_TSO)
}

/// The TSO library on disk.
fn hvf_tso() -> Result<PathBuf> {
    write_library(hvf_tso_path(), HVF_TSO)
}

/// Written on first use, and again if the file isn't whole: that would crash each QEMU it is
/// loaded into.
fn write_library(path: PathBuf, library: &[u8]) -> Result<PathBuf> {
    let dir = path.parent().context("library path has no parent")?;
    if !std::fs::read(&path).is_ok_and(|there| there == library) {
        std::fs::create_dir_all(dir)?;
        // Per-process temp: parallel launches must not write into each other's file.
        let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
        std::fs::write(&tmp, library)?;
        std::fs::rename(&tmp, &path)?;
    }
    Ok(path)
}

/// Tells `HUGEMEM` to copy the file, and with how many threads.
const COPY_MEMORY: &str = "AGENTPC_COPY_MEMORY";

/// src/hugemem.c, built by build.rs: injected into a QEMU that maps the VM's memory from a file,
/// it copies that file into huge pages, or has them at least where it is empty.
#[cfg(target_os = "linux")]
const HUGEMEM: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/hugemem.so"));
/// macOS gives QEMU no huge pages, so there are none to lose.
#[cfg(not(target_os = "linux"))]
const HUGEMEM: &[u8] = &[];

/// See `library_path`.
pub fn hugemem_path() -> PathBuf {
    library_path("hugemem", "so", HUGEMEM)
}

/// `LD_PRELOAD` with the huge page library added to what it `was`. The loader can't be given a
/// path with a space, a colon or a `$` in it. Where it ignores the library (it says so in
/// `qemu.log`), all of the VM's memory is the file's, with small pages.
fn preload(library: &Path, was: Option<OsString>) -> Option<OsString> {
    let odd = |b: &u8| b.is_ascii_whitespace() || b":;$".contains(b);
    if library.as_os_str().as_encoded_bytes().iter().any(odd) {
        return None;
    }
    let mut all = library.as_os_str().to_owned();
    if let Some(was) = was.filter(|w| !w.is_empty()) {
        all.push(":");
        all.push(was);
    }
    Some(all)
}

/// Whether QEMU turned on TSO for every vCPU of this run (hvf_tso.c logs each one).
pub fn hardware_tso(inst: &Instance) -> bool {
    let log = std::fs::read_to_string(inst.dir.join("qemu.log")).unwrap_or_default();
    tso_on_every_vcpu(&log, inst.size().1)
}

fn tso_on_every_vcpu(log: &str, cpus: u32) -> bool {
    let lines: Vec<&str> = log
        .lines()
        .filter(|l| l.starts_with("agentpc-tso:"))
        .collect();
    lines.len() == cpus as usize && lines.iter().all(|l| l.ends_with("TSO on"))
}

pub fn start(inst: &Instance, extra: &[String]) -> Result<()> {
    launch(inst, extra, None, false)
}

/// Start a macOS VM's helper (`vz`), which stands where QEMU does.
pub fn launch_macos(inst: &Instance, incoming: Option<&Path>, boot: crate::vz::Boot) -> Result<()> {
    ensure_down(inst)?;
    // Apple's service can hold the disk a moment longer than the VM ran.
    crate::vz::wait_released(inst)?;
    let mut cmd = Command::new(crate::vz::helper()?);
    cmd.args(crate::vz::run_args(inst, incoming, boot));
    // Its control socket opens once the VM runs; restoring memory comes before that.
    spawn(inst, cmd, Duration::from_secs(240))
}

/// Start a guest as a container (see `container::command`).
pub fn start_container(inst: &Instance, second_disk: Option<&Path>) -> Result<()> {
    ensure_down(inst)?;
    let cmd = crate::container::command(inst, second_disk)?;
    spawn(inst, cmd, Duration::from_secs(120))
}

/// The `-drive` option that has QEMU read and write `disk` through io_uring on Linux, without
/// handing each request to another thread. QEMU doesn't start with it where the kernel, its
/// settings or QEMU's build leave it out, so it is tried first, once for as long as those stay.
fn disk_aio(disk: &Path) -> &'static str {
    let tried = aio_record();
    let key = aio_key();
    let works = !crate::host::MACOS
        && (key.is_some() && std::fs::read_to_string(&tried).ok() == key || {
            let works = Command::new("qemu-img")
                .args(["bench", "-c", "1", "-s", "512", "-i", "io_uring"])
                .args(["-t", "writeback", "-f", "qcow2"])
                .arg(disk)
                .output()
                .is_ok_and(|o| o.status.success());
            if let (true, Some(key)) = (works, key) {
                let _ = std::fs::create_dir_all(crate::instance::cache_dir());
                let _ = std::fs::write(&tried, key);
            }
            works
        });
    if works { AIO } else { "" }
}

const AIO: &str = ",aio=io_uring";

/// Says that io_uring worked, with what (`aio_key`). Removed when a QEMU failed to start with it.
fn aio_record() -> PathBuf {
    crate::instance::cache_dir().join("io-uring")
}

/// Try io_uring again, whatever is remembered. Another start may have removed the record already.
fn aio_still_works(disk: &Path) -> bool {
    let _ = std::fs::remove_file(aio_record());
    !disk_aio(disk).is_empty()
}

/// What decides whether io_uring works: this run of the kernel and its switch, and the QEMU build.
fn aio_key() -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let read = |f: &str| std::fs::read_to_string(f).map(|s| s.trim().to_string());
    let build = |bin: PathBuf| {
        let m = std::fs::metadata(&bin).ok()?;
        Some(format!(
            "{} {} {} {}",
            bin.display(),
            m.ino(),
            m.len(),
            m.mtime()
        ))
    };
    Some(format!(
        "{}\n{}\n{}\n{}\n",
        read("/proc/sys/kernel/random/boot_id").ok()?,
        read("/proc/sys/kernel/io_uring_disabled").unwrap_or_default(),
        build(which("qemu-img")?)?,
        build(qemu_bin().ok()?)?,
    ))
}

/// Boot the Windows installer. WinPE has no virtio-gpu driver, so it gets ramfb.
pub fn start_windows_installer(inst: &Instance, extra: &[String]) -> Result<()> {
    launch(inst, extra, None, true)
}

/// Resume a clone from a saved RAM snapshot instead of booting it.
pub fn start_resumed(inst: &Instance, state: &Path) -> Result<()> {
    check_same_cpu(state, crate::host::cpu_model().as_deref())?;
    // Either way the restored VM stays paused until told: one that failed to load has run nothing,
    // and the other way is still open.
    let pair = crate::mapped::enabled(inst.os)
        .then(|| crate::mapped::pair(state, inst.size().0))
        .flatten()
        // Without the library, reading the state is faster than running on the mapped file.
        .filter(|p| {
            crate::host::MACOS
                || preload(&hugemem_path(), None).is_some()
                || crate::mapped::copy_threads(&p.ram).is_none()
        });
    // A start can fail for reasons of its own (a port taken, say), which say nothing of the pair.
    let mut started = false;
    let mapped = pair.map(|pair| load(inst, state, Some(&pair), &mut started));
    let mut q = match mapped {
        Some(Ok(q)) => q,
        None => load(inst, state, None, &mut false)?,
        Some(Err(e)) => {
            // QEMU ends when it can't load something, just after its last word.
            let soon = Instant::now() + Duration::from_secs(1);
            let ended = started && wait_until(&|| inst.running(), soon);
            log!(
                "{}: mapping its saved memory failed ({e:#}); reading it instead",
                inst.name
            );
            quit(inst);
            let q = load(inst, state, None, &mut false)?;
            // It wasn't QEMU, then, nor the VM: the pair is no good.
            if ended {
                crate::mapped::refuse(state, &e);
            }
            q
        }
    };
    q.execute("cont", None)?;
    Ok(())
}

/// Start `inst`, paused, with what `state` holds, or the pair derived from it.
fn load(
    inst: &Instance,
    state: &Path,
    pair: Option<&crate::mapped::Pair>,
    started: &mut bool,
) -> Result<Qmp> {
    launch(inst, &[], Some(Incoming { state, pair }), false)?;
    *started = true;
    let mut q = Qmp::connect(inst)?;
    wait_for_migration(
        inst,
        &mut q,
        "restoring",
        Duration::from_secs(120),
        // A pair takes a few milliseconds, a state about a second.
        Duration::from_millis(if pair.is_some() { 2 } else { 20 }),
    )?;
    Ok(q)
}

/// QEMU's name for a file to save to or load from.
fn file_uri(file: &Path) -> String {
    format!("file:{}", file.display())
}

/// Pause the VM, write its RAM and device state to `out`, then quit QEMU.
/// Migration flushes the disks, so the disk image matches the saved state.
pub fn save_state(inst: &Instance, out: &Path) -> Result<()> {
    let pid = inst.pid();
    let mut q = Qmp::connect(inst)?;
    pause_and_save(inst, &mut q, out)?;
    let _ = q.execute("quit", None);
    if let Some(pid) = pid {
        wait_exit(inst, pid, Instant::now() + Duration::from_secs(30));
    }
    if let Some(pid) = pid {
        wait_released(pid);
    }
    Ok(())
}

/// Like `save_state`, but the VM runs on: `save_disk` runs while it is still paused, so the disk
/// it saves matches the saved RAM. Where this computer can't save a macOS VM's memory at all,
/// only the disk is saved and `out` isn't written. Returns how long the VM was paused.
pub fn checkpoint(
    inst: &Instance,
    q: &mut Qmp,
    out: &Path,
    save_disk: impl FnOnce(&mut Qmp) -> Result<()>,
) -> Result<Duration> {
    let paused = Instant::now();
    if !can_save_memory(inst) {
        // Pausing also writes what QEMU still holds of the disk.
        q.execute("stop", None)?;
        let saved = save_disk(q);
        q.execute("cont", None)?;
        return saved.map(|()| paused.elapsed());
    }
    let saved = match pause_and_save(inst, q, out) {
        // Refused before anything was saved, so the VM is still paused.
        Err(e) if crate::vz::cant_save(&e) => {
            log!("{}: {e:#}; saving its disk only", inst.name);
            save_disk(q)
        }
        saved => saved.and_then(|()| save_disk(q)),
    };
    q.execute("cont", None)?;
    saved.map(|()| paused.elapsed())
}

/// End what an interrupted checkpoint left: a save that still runs, which would refuse another and
/// pause the VM in the end, or a VM that one paused.
pub fn end_interrupted_save(inst: &Instance) -> Result<()> {
    if inst.os.in_vz() {
        return Ok(());
    }
    let mut q = Qmp::connect(inst)?;
    stop_migrating(inst, &mut q)?;
    if q.execute("query-status", None)?["status"] == "postmigrate" {
        q.execute("cont", None)?;
    }
    Ok(())
}

/// Cancel a migration that still runs.
fn stop_migrating(inst: &Instance, q: &mut Qmp) -> Result<()> {
    let status = q.execute("query-migrate", None)?;
    if matches!(
        status["status"].as_str(),
        None | Some("none" | "completed" | "failed" | "cancelled")
    ) {
        return Ok(());
    }
    q.execute("migrate_cancel", None)?;
    // An error is the word for `cancelled`.
    let _ = wait_for_migration(
        inst,
        q,
        "stopping the save of",
        Duration::from_secs(30),
        Duration::from_millis(10),
    );
    Ok(())
}

/// Whether saved memory brings this VM back. For macOS in QEMU that is only known once an image's
/// snapshot was made, which tries it (`image::snapshot_locked`).
fn can_save_memory(inst: &Instance) -> bool {
    if inst.os == Os::Macos {
        inst.os.in_vz() || inst.image.has_snapshot()
    } else {
        !crate::container::runs(inst)
    }
}

fn pause_and_save(inst: &Instance, q: &mut Qmp, out: &Path) -> Result<()> {
    q.execute("stop", None)?;
    write_state(inst, q, out)?;
    // So this state resumes on the same machine and processor: those this VM runs on.
    let started = std::fs::read_to_string(inst.dir.join("machine")).unwrap_or_default();
    std::fs::write(machine_sidecar(out), saved_on(&started))?;
    Ok(())
}

/// The sidecar for a VM whose start left `started` in its `machine` file: what that doesn't say
/// (an older agentpc left out the processor) is this computer's.
fn saved_on(started: &str) -> String {
    let mut lines = started.lines().map(str::trim).filter(|l| !l.is_empty());
    let machine = lines.next().map_or_else(machine_type, String::from);
    let cpu = lines.next().map(String::from);
    sidecar_text(&machine, cpu.or_else(crate::host::cpu_model).as_deref())
}

/// Write the paused VM's memory and devices to `out`.
fn write_state(inst: &Instance, q: &mut Qmp, out: &Path) -> Result<()> {
    // QEMU caps migration at 128 MiB/s, meant for networks; a local file needs no cap.
    q.execute(
        "migrate-set-parameters",
        Some(json!({ "max-bandwidth": 1u64 << 40 })),
    )?;
    q.execute("migrate", Some(json!({ "uri": file_uri(out) })))?;
    wait_for_migration(
        inst,
        q,
        "saving",
        Duration::from_secs(600),
        // The guest is paused until this notices the end.
        Duration::from_millis(10),
    )
}

/// Where a QEMU migration (`query-migrate`) stands. QEMU has many in-flight statuses
/// (`setup`, `active`, `device`, …); agentpc only needs to know whether to keep waiting.
#[derive(Debug, PartialEq, Eq)]
enum Migration {
    Completed,
    /// `failed` or `cancelled`, with QEMU's `error-desc`.
    Failed(String),
    InProgress,
}

impl Migration {
    fn from_reply(reply: &Value) -> Self {
        match reply["status"].as_str().unwrap_or("") {
            "completed" => Migration::Completed,
            "failed" | "cancelled" => Migration::Failed(
                reply["error-desc"]
                    .as_str()
                    .unwrap_or("unknown error")
                    .to_string(),
            ),
            _ => Migration::InProgress,
        }
    }
}

/// Poll `query-migrate` until the migration completes; `what` names it in errors
/// ("saving vm failed: …", "restoring vm timed out").
fn wait_for_migration(
    inst: &Instance,
    q: &mut Qmp,
    what: &str,
    timeout: Duration,
    poll: Duration,
) -> Result<()> {
    let deadline = Instant::now() + timeout;
    loop {
        match Migration::from_reply(&q.execute("query-migrate", None)?) {
            Migration::Completed => return Ok(()),
            Migration::Failed(why) => bail!("{what} {} failed: {why}", inst.name),
            Migration::InProgress if Instant::now() > deadline => {
                bail!("{what} {} timed out", inst.name)
            }
            Migration::InProgress => std::thread::sleep(poll),
        }
    }
}

/// Refuse to relaunch a VM that's already up, rather than unlinking a live control socket.
fn ensure_down(inst: &Instance) -> Result<()> {
    if Qmp::connect(inst).is_ok() {
        bail!("{} is already running", inst.name);
    }
    let _ = std::fs::remove_file(inst.qmp_socket());
    // A start that was killed can have left it.
    let _ = std::fs::remove_file(crate::macos_x86::smc_config(inst));
    Ok(())
}

/// Saved memory a VM starts from.
#[derive(Clone, Copy)]
struct Incoming<'a> {
    state: &'a Path,
    /// What was derived from it, to start from instead.
    pair: Option<&'a crate::mapped::Pair>,
}

fn launch(
    inst: &Instance,
    extra: &[String],
    incoming: Option<Incoming>,
    installer: bool,
) -> Result<()> {
    if inst.os.in_vz() {
        return launch_macos(inst, incoming.map(|i| i.state), crate::vz::Boot::Normal);
    }
    if crate::container::wanted(inst.os) {
        if incoming.is_some() {
            bail!("a guest that runs as a container can't start from saved memory");
        }
        return start_container(inst, None);
    }
    let d = &inst.dir;
    ensure_down(inst)?;
    crate::layers::adopt(inst);
    let disk = crate::layers::disk_path(inst);
    // Held until this VM counts as running.
    let _claim = match inst.os {
        Os::Macos => Some(crate::macos_x86::claim_run(inst)?),
        _ => None,
    };
    let machine = match incoming {
        Some(i) => resume_machine(i.state),
        None => machine_type(),
    };
    // What this run is on: a checkpoint of it must resume on the same machine, which after a
    // QEMU upgrade isn't the default one, and processor, which is another once KVM is there.
    let cpu = crate::host::cpu_model();
    std::fs::write(d.join("machine"), sidecar_text(&machine, cpu.as_deref()))?;
    crate::image::check_arch(&inst.image)?;
    crate::host::check_acceleration()?;
    let emulated = crate::host::emulated();
    if incoming.is_none() {
        fit_vars(inst)?;
    }
    let fwd = format!("hostfwd=tcp:127.0.0.1:{}-:22", inst.ssh_port());
    let (mem, cpus) = inst.size();
    let (cpu, smp) = if inst.os == Os::Macos {
        crate::macos_x86::check_host()?;
        (crate::macos_x86::cpu()?, crate::macos_x86::smp(cpus))
    } else {
        let cpu = crate::host::guest_cpu(
            Arch::HOST,
            crate::host::MACOS,
            emulated,
            inst.os == Os::Windows,
        );
        (cpu.into(), cpus.to_string())
    };
    // Before `qemu_args` below writes a file that must not stay behind.
    let (qemu, firmware) = (qemu_bin()?, edk2()?);
    let mut args: Vec<String> = vec!["-smp".into(), smp, "-m".into(), format!("{mem}G")];
    match inst.os {
        Os::Windows => {
            args.extend(
                [
                    "-device",
                    // ramfb's firmware driver tops out at 1024x768; Windows ships a
                    // virtio-gpu driver (viogpudo) from the setup disk.
                    if installer {
                        "ramfb"
                    } else {
                        "virtio-gpu-pci,xres=1280,yres=800"
                    },
                    "-rtc",
                    "base=localtime",
                    "-device",
                    "virtio-scsi-pci,id=scsi0",
                ]
                .map(String::from),
            );
            args.push("-drive".into());
            args.push(format!(
                "file={},id=data,format=qcow2,if=none,discard=unmap,cache=writeback{}{}",
                disk.display(),
                crate::layers::node_option(&disk),
                disk_aio(&disk)
            ));
            args.extend(
                ["-device", "scsi-hd,drive=data,bus=scsi0.0,bootindex=3"].map(String::from),
            );
        }
        Os::Ubuntu | Os::Arch => {
            // Images are shared (ghcr), so the guest can't have this Mac's key baked in; it
            // reads it from this SMBIOS OEM string at boot (agentpc-ssh-key.service).
            crate::image::ensure_ssh_key()?;
            let key = std::fs::read_to_string(crate::image::public_key())
                .context("read SSH public key")?;
            args.push("-smbios".into());
            args.push(format!(
                "type=11,value=agentpc-ssh-key={}",
                key.trim().replace(',', ",,")
            ));
            args.extend(["-device", DISPLAY_DEVICE].map(String::from));
            args.push("-drive".into());
            args.push(format!(
                "file={},if=virtio,format=qcow2,discard=unmap,cache=writeback{}{}",
                disk.display(),
                crate::layers::node_option(&disk),
                disk_aio(&disk)
            ));
        }
        Os::Macos => args.extend(crate::macos_x86::qemu_args(inst)?),
    }
    if let Some(i) = incoming {
        let from = i.pair.map_or(i.state, |p| &p.device);
        // -S: whatever the state says, the guest waits for `start_resumed`. One that ran on a pair
        // couldn't go back to its state: the disk would have moved on.
        args.extend(["-S".into(), "-incoming".into(), file_uri(from)]);
        if let Some(p) = i.pair {
            args.extend(crate::mapped::memory_args(Arch::HOST, mem, &p.ram));
        }
    }
    let mut cmd = Command::new(qemu);
    if crate::host::MACOS && inst.image.x86_apps() {
        match hvf_tso() {
            Ok(lib) => {
                cmd.env("DYLD_INSERT_LIBRARIES", lib);
            }
            Err(e) => log!("{}: no hardware TSO ({e:#})", inst.name),
        }
    }
    if let Some(pair) = incoming
        .and_then(|i| i.pair)
        .filter(|_| !crate::host::MACOS)
    {
        match write_library(hugemem_path(), HUGEMEM) {
            Ok(lib) => {
                if let Some(all) = preload(&lib, std::env::var_os("LD_PRELOAD")) {
                    cmd.env("LD_PRELOAD", all);
                }
                if let Some(threads) = crate::mapped::copy_threads(&pair.ram) {
                    cmd.env(COPY_MEMORY, threads.to_string());
                }
            }
            Err(e) => log!("{}: small memory pages only ({e:#})", inst.name),
        }
    }
    let host_args =
        crate::host::machine_args(Arch::HOST, crate::host::MACOS, emulated, &machine, &cpu);
    cmd.args(host_args)
        .args(&args)
        .arg("-drive")
        .arg(format!(
            "if=pflash,unit=0,format={},readonly=on,file={}",
            firmware.code.format,
            firmware.code.path.display()
        ))
        .arg("-drive")
        .arg(format!(
            "if=pflash,unit=1,format=raw,file={}",
            inst.vars().display()
        ))
        // Enough root ports: EDK2 makes no boot entry for USB media behind a hub.
        .args([
            "-device",
            "qemu-xhci,id=xhci,p2=7,p3=7",
            "-device",
            "usb-kbd",
            "-device",
            "usb-tablet",
        ])
        .args([
            "-netdev",
            &format!(
                "user,id=net0,{fwd}{}",
                // restrict=on blocks the guest's own connections; host forwards still work.
                if inst.offline() { ",restrict=on" } else { "" }
            ),
            "-device",
            "virtio-net-pci,netdev=net0",
        ])
        .args([
            "-vnc",
            &format!(
                // password=on gates both the raw and websocket VNC on a per-VM password,
                // set over QMP once the monitor is up (below).
                "127.0.0.1:{},websocket={},password=on",
                inst.vnc_display(),
                inst.ws_port()
            ),
        ])
        .arg("-qmp")
        .arg(format!(
            "unix:{},server=on,wait=off",
            inst.qmp_socket().display()
        ))
        .arg("-serial")
        .arg(format!("file:{}", d.join("serial.log").display()))
        .arg("-pidfile")
        .arg(inst.pid_file())
        .args(extra);
    let started = spawn(inst, cmd, Duration::from_secs(30));
    // What is remembered about io_uring may not hold in this process's sandbox.
    if started.is_err() && args.iter().any(|a| a.ends_with(AIO)) && !aio_still_works(&inst.disk()) {
        return launch(inst, extra, incoming, installer);
    }
    if inst.os == Os::Macos {
        // QEMU has read it.
        let _ = std::fs::remove_file(crate::macos_x86::smc_config(inst));
    }
    started
}

/// Run a VM's process in the background, logging to `qemu.log`, and wait up to `limit` for its
/// control socket.
fn spawn(inst: &Instance, mut cmd: Command, limit: Duration) -> Result<()> {
    let log_path = inst.dir.join("qemu.log");
    let log_file = std::fs::File::create(&log_path)?;
    let program = if inst.os.in_vz() {
        "the virtualization helper"
    } else if crate::container::wanted(inst.os) {
        "the container's helper"
    } else {
        "qemu"
    };
    cmd.stdin(Stdio::null())
        .stdout(log_file.try_clone()?)
        .stderr(log_file)
        // Own process group: Ctrl-C in the CLI must not take the VM down.
        .process_group(0);
    // Spawned detached rather than with -daemonize: QEMU's fork-based daemonizing
    // crashes during RAM snapshot save/restore under HVF.
    let mut child = cmd.spawn().with_context(|| format!("spawn {program}"))?;
    let start = Instant::now();
    // The socket file is there a moment before QEMU listens on it.
    let socket = loop {
        if let Ok(socket) = UnixStream::connect(inst.qmp_socket()) {
            break socket;
        }
        if let Some(st) = child.try_wait()? {
            let log = std::fs::read_to_string(&log_path).unwrap_or_default();
            bail!(
                "{program} exited while starting {} ({st}): {}",
                inst.name,
                log.trim()
            );
        }
        if start.elapsed() > limit {
            // Don't leave a wedged QEMU holding the slot's ports and the disk.
            let _ = child.kill();
            let _ = child.wait();
            bail!(
                "{program} did not open its control socket for {}",
                inst.name
            );
        }
        std::thread::sleep(
            (start.elapsed() / 10).clamp(Duration::from_millis(2), Duration::from_millis(20)),
        );
    };
    // Reap it when it exits so a long-lived parent (the MCP server) keeps no zombie,
    // which would still look alive to kill(pid, 0).
    std::thread::spawn(move || child.wait());
    let copies = cmd.get_envs().any(|(name, _)| name == COPY_MEMORY);
    let greeting = if copies { COPY_LIMIT } else { QMP_LIMIT };
    set_vnc_password(inst, socket, greeting);
    Ok(())
}

/// Apply this VM's stored VNC password over QMP (VNC was started with password=on, so it
/// rejects connections until this runs). Best-effort: a failure only affects the viewer,
/// and the password never reaches the log.
fn set_vnc_password(inst: &Instance, socket: UnixStream, greeting: Duration) {
    let Ok(pass) = inst.ensure_vnc_password() else {
        log!(
            "{}: could not set a VNC password; viewer may be unavailable",
            inst.name
        );
        return;
    };
    if Qmp::over(socket, greeting)
        .and_then(|mut q| {
            q.execute(
                "set_password",
                Some(json!({"protocol": "vnc", "password": pass})),
            )
        })
        .is_err()
    {
        log!(
            "{}: setting the VNC password failed; viewer may be unavailable",
            inst.name
        );
    }
}

/// Terminate QEMU immediately, without a guest shutdown.
pub fn quit(inst: &Instance) {
    let Some(pid) = inst.pid() else {
        // It may have shut itself down just now.
        return settle(inst);
    };
    let _ = Qmp::connect(inst).and_then(|mut q| q.execute("quit", None));
    if !wait_exit(inst, pid, Instant::now() + Duration::from_secs(5)) {
        kill(pid, 9);
        wait_gone(inst, pid);
    }
    wait_released(pid);
    settle(inst);
}

/// Wait until our QEMU `pid` (from `inst.pid()`, which proved it ours) exits; false if it
/// hasn't by `deadline`.
fn wait_exit(inst: &Instance, pid: i32, deadline: Instant) -> bool {
    wait_until(&watch(pid, || inst.running()), deadline)
}

/// A check, cheap enough to repeat every few ms, that the process `pid` still runs. A pid that
/// is gone is noticed at once. One that exists is confirmed with `running`
/// (`Instance::running`, which also reads its command line) less and less often, twice a second at the least:
/// an exited QEMU keeps its pid until its parent reaps it.
pub fn watch(pid: i32, running: impl Fn() -> bool) -> impl Fn() -> bool {
    use std::cell::Cell;
    let pause = Cell::new(Duration::from_millis(50));
    let next = Cell::new(Instant::now() + pause.get());
    move || {
        if !pid_alive(pid) {
            // Clears the stale pid file.
            return running();
        }
        if Instant::now() < next.get() {
            return true;
        }
        let up = running();
        pause.set((pause.get() * 2).min(Duration::from_millis(500)));
        next.set(Instant::now() + pause.get());
        up
    }
}

/// Wait until the QEMU that was process `pid` has let go of its disk and ports, which the next
/// one needs.
fn wait_released(pid: i32) {
    // The other name is a container's helper's.
    for program in ["qemu-system", "agentpc"] {
        crate::host::wait_exited(pid, program, Duration::from_secs(15));
    }
}

/// What is left to do for a VM that has stopped, however it did.
fn settle(inst: &Instance) {
    if inst.os.is_linux() {
        crate::container::remove_groups(inst);
    }
    crate::vz::settle(inst);
}

/// After a SIGKILL: wait until QEMU is really gone (its disk and sockets released) before a
/// caller replaces or deletes them.
fn wait_gone(inst: &Instance, pid: i32) {
    if !wait_exit(inst, pid, Instant::now() + Duration::from_secs(10)) {
        log!("{}: QEMU still hasn't exited after SIGKILL", inst.name);
    }
}

/// Ask the guest to shut down, by its power button. macOS answers that with a question on the
/// screen, so in QEMU it is told over SSH.
fn ask_to_shut_down(inst: &Instance, deadline: Instant) {
    if inst.os == Os::Macos && !inst.os.in_vz() {
        let limit = deadline.saturating_duration_since(Instant::now());
        // It may cut the connection before it answers.
        let _ = crate::ops::ssh_within(inst, "sudo -n shutdown -h now", limit);
        return;
    }
    let _ = Qmp::connect_until(inst, deadline)
        .and_then(|mut q| q.execute("system_powerdown", None).map(|_| ()));
}

/// Clean ACPI shutdown, forcing QEMU to quit if the guest ignores it.
pub fn stop(inst: &Instance) -> Result<()> {
    let Some(pid) = inst.pid() else {
        settle(inst);
        return Ok(());
    };
    ask_to_shut_down(inst, Instant::now() + Duration::from_secs(20));
    if wait_exit(inst, pid, Instant::now() + Duration::from_secs(180)) {
        wait_released(pid);
        settle(inst);
        return Ok(());
    }
    log!("{}: no clean shutdown after 180s, forcing", inst.name);
    let _ = Qmp::connect(inst).and_then(|mut q| q.execute("quit", None));
    let quit = wait_exit(inst, pid, Instant::now() + Duration::from_secs(2))
        || (crate::container::finishing(inst)
            && wait_exit(inst, pid, Instant::now() + Duration::from_secs(120)));
    if !quit {
        kill(pid, 9);
        wait_gone(inst, pid);
    }
    if inst.running() {
        bail!("{}: QEMU would not exit", inst.name);
    }
    wait_released(pid);
    settle(inst);
    Ok(())
}

/// MCP session shutdown has a shared deadline; CLI stop keeps its 180-second grace period.
/// Reserve time for QMP quit and SIGKILL observation rather than timing out a blocking stop.
pub fn stop_until(inst: &Instance, deadline: Instant) -> Result<()> {
    let Some(pid) = inst.pid() else { return Ok(()) };
    // Telling macOS over SSH takes a login; a power button only a moment.
    let ask = Duration::from_secs(if inst.os == Os::Macos && !inst.os.in_vz() {
        15
    } else {
        1
    });
    if !stop_before(
        deadline,
        ask,
        watch(pid, || inst.running()),
        |command, deadline| {
            if command == "system_powerdown" {
                ask_to_shut_down(inst, deadline);
                return Ok(());
            }
            Qmp::connect_until(inst, deadline)
                .and_then(|mut q| q.execute(command, None).map(|_| ()))
        },
        || {
            if !crate::container::finishing(inst) {
                kill(pid, 9);
            }
        },
    ) {
        bail!(
            "{}: QEMU would not exit within the session shutdown deadline",
            inst.name
        );
    }
    if inst.os.is_linux() {
        crate::container::remove_groups(inst);
    }
    Ok(())
}

fn stop_before(
    deadline: Instant,
    ask: Duration,
    running: impl Fn() -> bool,
    mut signal: impl FnMut(&str, Instant) -> Result<()>,
    force: impl FnOnce(),
) -> bool {
    let force_at = deadline
        .checked_sub(Duration::from_secs(10))
        .unwrap_or(deadline);
    let quit_at = force_at
        .checked_sub(Duration::from_secs(2))
        .unwrap_or(force_at);
    if Instant::now() < quit_at {
        let _ = signal("system_powerdown", quit_at.min(Instant::now() + ask));
    }
    if wait_until(&running, quit_at) {
        return true;
    }
    if Instant::now() < force_at {
        let _ = signal(
            "quit",
            force_at.min(Instant::now() + Duration::from_secs(1)),
        );
    }
    if wait_until(&running, force_at) {
        return true;
    }
    force();
    wait_until(&running, deadline)
}

fn wait_until(running: &impl Fn() -> bool, deadline: Instant) -> bool {
    while running() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return false;
        }
        std::thread::sleep(remaining.min(Duration::from_millis(5)));
    }
    true
}

/// A live VM's QEMU run state (`query-status`). Only `running` means the guest is executing;
/// every other state (`paused`, `postmigrate` or `io-error` left by an interrupted
/// checkpoint, …) is one `resume_if_paused` continues from. QEMU's own name is kept, so
/// `list` shows exactly what QEMU reports.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RunState {
    Running,
    Halted(String),
}

impl RunState {
    fn parse(status: &str) -> Self {
        match status {
            "running" => RunState::Running,
            other => RunState::Halted(other.to_string()),
        }
    }

    pub fn as_str(&self) -> &str {
        match self {
            RunState::Running => "running",
            RunState::Halted(s) => s,
        }
    }
}

/// How long a QEMU gets to say what its VM does. A busy one (it is loading saved memory, or hangs)
/// must not hold up everyone who lists the VMs.
const STATUS_LIMIT: Duration = Duration::from_secs(2);

/// The VM's QMP run state, or `None` if the VM isn't up (or QMP didn't answer).
pub fn status(inst: &Instance) -> Option<RunState> {
    status_within(inst, STATUS_LIMIT)
}

fn status_within(inst: &Instance, limit: Duration) -> Option<RunState> {
    let mut q = Qmp::connect_until(inst, Instant::now() + limit).ok()?;
    let r = q.execute("query-status", None).ok()?;
    r["status"].as_str().map(RunState::parse)
}

/// Resume a VM that's up but not running — paused, `postmigrate`, or `io-error` left by an
/// interrupted checkpoint. Best-effort.
pub fn resume_if_paused(inst: &Instance) {
    if let Some(RunState::Halted(_)) = status_within(inst, Duration::from_secs(60)) {
        let _ = end_interrupted_save(inst);
        let _ = Qmp::connect(inst).and_then(|mut q| q.execute("cont", None));
    }
}

/// How long QEMU may take to answer.
const QMP_LIMIT: Duration = Duration::from_secs(60);

/// The same for its first answer when it copies the VM's memory first: a big one from a slow disk
/// takes minutes.
const COPY_LIMIT: Duration = Duration::from_secs(300);

pub struct Qmp {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
    deadline: Option<Instant>,
}

impl Qmp {
    pub fn connect(inst: &Instance) -> Result<Self> {
        let stream = UnixStream::connect(inst.qmp_socket())
            .with_context(|| format!("connect QMP for {}", inst.name))?;
        Self::over(stream, QMP_LIMIT)
    }

    /// `greeting`: how long QEMU may take to say its first word.
    fn over(stream: UnixStream, greeting: Duration) -> Result<Self> {
        stream.set_read_timeout(Some(greeting))?;
        let mut q = Self {
            reader: BufReader::new(stream.try_clone()?),
            writer: stream,
            deadline: None,
        };
        q.read_msg()?; // greeting
        q.writer.set_read_timeout(Some(QMP_LIMIT))?;
        q.execute("qmp_capabilities", None)?;
        Ok(q)
    }

    fn connect_until(inst: &Instance, deadline: Instant) -> Result<Self> {
        Self::connect_path_until(&inst.qmp_socket(), deadline)
    }

    pub(crate) fn connect_path_until(path: &Path, deadline: Instant) -> Result<Self> {
        // A local Unix-socket connect returns at once (accepted, or refused with no
        // listener); the deadline then bounds every read and write below.
        if deadline <= Instant::now() {
            bail!("QEMU monitor deadline expired");
        }
        let stream = UnixStream::connect(path).context("connect to the QEMU monitor")?;
        let mut q = Self {
            reader: BufReader::new(stream.try_clone()?),
            writer: stream,
            deadline: Some(deadline),
        };
        q.read_msg()?;
        q.execute("qmp_capabilities", None)?;
        Ok(q)
    }

    fn remaining(&self) -> Result<Option<Duration>> {
        self.deadline
            .map(|deadline| {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    bail!("QEMU monitor deadline expired");
                }
                Ok(remaining)
            })
            .transpose()
    }

    fn read_msg(&mut self) -> Result<Value> {
        let mut line = String::new();
        if self.deadline.is_some() {
            // read_line can keep accepting trickled bytes past a socket inactivity timeout.
            // Recompute the absolute budget on every read, including interleaved QMP events.
            let mut bytes = Vec::new();
            loop {
                self.reader.get_ref().set_read_timeout(self.remaining()?)?;
                let buffer = self.reader.fill_buf()?;
                if buffer.is_empty() {
                    bail!("QMP connection closed");
                }
                let newline = buffer.iter().position(|&b| b == b'\n');
                let count = newline.map_or(buffer.len(), |at| at + 1);
                bytes.extend_from_slice(&buffer[..count]);
                self.reader.consume(count);
                if bytes.len() > 1 << 20 {
                    bail!("QEMU monitor message is too large");
                }
                if newline.is_some() {
                    return Ok(serde_json::from_slice(&bytes)?);
                }
            }
        }
        match self.reader.read_line(&mut line) {
            Ok(0) => bail!("QMP connection closed"),
            Ok(_) => {}
            // The read timeout (SO_RCVTIMEO) surfaces as EAGAIN / "os error 35".
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock || e.raw_os_error() == Some(35) =>
            {
                bail!("QEMU monitor timed out");
            }
            Err(e) => return Err(e.into()),
        }
        Ok(serde_json::from_str(&line)?)
    }

    pub fn execute(&mut self, cmd: &str, args: Option<Value>) -> Result<Value> {
        let mut msg = json!({ "execute": cmd });
        if let Some(a) = args {
            msg["arguments"] = a;
        }
        // In one piece: a formatter's write per token is a system call each.
        let mut bytes = serde_json::to_vec(&msg)?;
        bytes.push(b'\n');
        if self.deadline.is_some() {
            let mut written = 0;
            while written < bytes.len() {
                self.writer.set_write_timeout(self.remaining()?)?;
                let n = self.writer.write(&bytes[written..])?;
                if n == 0 {
                    bail!("QMP connection closed while writing");
                }
                written += n;
            }
        } else {
            self.writer.write_all(&bytes)?;
        }
        loop {
            let v = self.read_msg()?;
            if let Some(r) = v.get("return") {
                return Ok(r.clone());
            }
            if let Some(e) = v.get("error") {
                bail!("QMP {cmd}: {}", e["desc"].as_str().unwrap_or("error"));
            }
            // Asynchronous events are interleaved; skip them.
        }
    }

    /// Run a human monitor (HMP) command, e.g. `hostfwd_add`, and return what it printed.
    /// HMP reports its own failures as printed text, not as a QMP error.
    pub fn hmp(&mut self, command: &str) -> Result<String> {
        let r = self.execute(
            "human-monitor-command",
            Some(json!({ "command-line": command })),
        )?;
        Ok(r.as_str().unwrap_or_default().trim().to_string())
    }

    pub fn send_key(&mut self, qcode: &str) -> Result<()> {
        self.execute(
            "send-key",
            Some(json!({"keys": [{"type": "qcode", "data": qcode}]})),
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Command, Migration, Path, RunState, check_same_cpu, machine_sidecar, preload,
        resume_machine, saved_on, sidecar_text, stop_before, tso_on_every_vcpu, wait_until, watch,
    };
    use serde_json::{Value, json};
    use std::cell::{Cell, RefCell};
    use std::time::{Duration, Instant};

    /// Of several starts that fail together, only one finds a record to remove.
    #[test]
    fn io_uring_is_tried_again_even_if_another_start_removed_the_record() {
        let disk = std::env::temp_dir().join(format!("agentpc-no-disk-{}", std::process::id()));
        for _ in 0..2 {
            assert!(!super::aio_still_works(&disk));
        }
    }

    /// Runs `stop_before` against a fake VM; returns (stopped, commands sent, forced).
    fn stop_with(
        deadline: Instant,
        obeys: &[&str],
        dies_when_forced: bool,
    ) -> (bool, Vec<String>, bool) {
        let up = Cell::new(true);
        let sent = RefCell::new(Vec::new());
        let forced = Cell::new(false);
        let stopped = stop_before(
            deadline,
            Duration::from_secs(1),
            || up.get(),
            |cmd, _| {
                sent.borrow_mut().push(cmd.to_string());
                if obeys.contains(&cmd) {
                    up.set(false);
                }
                Ok(())
            },
            || {
                forced.set(true);
                if dies_when_forced {
                    up.set(false);
                }
            },
        );
        (stopped, sent.into_inner(), forced.get())
    }

    #[test]
    fn preloads_only_what_the_loader_can_take() {
        let lib = Path::new("/h/lib/a.so");
        assert_eq!(preload(lib, None).unwrap(), "/h/lib/a.so");
        assert_eq!(preload(lib, Some("".into())).unwrap(), "/h/lib/a.so");
        assert_eq!(
            preload(lib, Some("b.so c.so".into())).unwrap(),
            "/h/lib/a.so:b.so c.so"
        );
        for odd in ["/my home/a.so", "/a:b/a.so", "/$x/a.so"] {
            assert_eq!(preload(Path::new(odd), None), None);
        }
    }

    #[test]
    fn a_damaged_library_is_written_again() {
        let dir = std::env::temp_dir().join(format!("agentpc-library-{}", std::process::id()));
        let path = dir.join("lib/a.so");
        for there in [None, Some(&b"who"[..]), Some(b"wrong")] {
            if let Some(there) = there {
                std::fs::write(&path, there).unwrap();
            }
            super::write_library(path.clone(), b"whole").unwrap();
            assert_eq!(std::fs::read(&path).unwrap(), b"whole");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// `hugemem.c` in a process of its own: this one again, running only `hugemem_covers_holes`.
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    const PRELOADED: &str = "AGENTPC_TEST_PRELOADED";

    /// A static (musl) test has no loader to preload with.
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    #[test]
    fn hugemem_covers_holes() {
        use std::os::unix::fs::FileExt;
        if let Ok(file) = std::env::var(PRELOADED) {
            return map_with_holes(Path::new(&file));
        }
        let dir = std::env::temp_dir().join(format!("agentpc-hugemem-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        use super::{HUGEMEM, write_library};
        let (lib, ram) = (dir.join("hugemem.so"), dir.join("ram"));
        write_library(lib.clone(), HUGEMEM).unwrap();
        let file = std::fs::File::create(&ram).unwrap();
        file.set_len(1 << 30).unwrap();
        for at in [0, (6 << 20) + 4096, (1 << 30) - 4096] {
            file.write_all_at(&[7; 4096], at).unwrap();
        }
        drop(file);
        let run = |lib: &Path, threads: &str| {
            let out = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "qemu::tests::hugemem_covers_holes",
                    "--nocapture",
                ])
                .env(PRELOADED, &ram)
                .env("LD_PRELOAD", preload(lib, None).unwrap())
                .env(super::COPY_MEMORY, threads)
                .output()
                .unwrap();
            let said = String::from_utf8_lossy(&out.stdout).into_owned();
            assert!(out.status.success(), "{said}");
            said
        };
        // 2 to 6 MiB, and 8 MiB to the last huge page. None in a file opened for writing.
        assert!(run(&lib, "").contains("anonymous: [4, 1014] then []"));
        // Copied: nothing is the file's any more.
        for threads in ["1", "3", "99"] {
            assert!(run(&lib, threads).contains("anonymous: [1024] then []"));
        }
        // A loader that can't load it goes on without: all is the file's.
        assert!(run(&dir.join("none.so"), "2").contains("anonymous: [] then []"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    fn map_with_holes(ram: &Path) {
        use std::os::fd::AsRawFd;
        unsafe extern "C" {
            fn mmap(at: *mut u8, len: usize, prot: i32, flags: i32, fd: i32, from: i64) -> *mut u8;
            fn munmap(at: *mut u8, len: usize) -> i32;
        }
        const LEN: usize = 1 << 30;
        const HUGE: usize = 2 << 20;
        let map = |file: &std::fs::File| {
            // As QEMU does it: room first, then the file into it.
            // SAFETY: only memory reserved here is mapped over, read, written and unmapped.
            unsafe {
                let room = mmap(std::ptr::null_mut(), LEN + HUGE, 0, 0x22, -1, 0);
                let at = room.add(room.align_offset(HUGE));
                assert_eq!(mmap(at, LEN, 3, 0x12, file.as_raw_fd(), 0), at);
                let memory = std::slice::from_raw_parts_mut(at, LEN);
                for n in [0, HUGE, 3 * HUGE, 3 * HUGE + 4096, LEN - 4096] {
                    let data = [0, 3 * HUGE + 4096, LEN - 4096].contains(&n);
                    assert_eq!(memory[n], if data { 7 } else { 0 }, "at {n}");
                    memory[n] = 9;
                }
                let maps = std::fs::read_to_string("/proc/self/maps").unwrap();
                let anonymous: Vec<usize> = maps
                    .lines()
                    .filter_map(|l| {
                        let (from, to) = l.split_once(' ')?.0.split_once('-')?;
                        let from = usize::from_str_radix(from, 16).ok()?;
                        let to = usize::from_str_radix(to, 16).ok()?;
                        let ours = from >= at as usize && to <= at as usize + LEN;
                        (ours && !l.contains('/')).then_some((to - from) >> 20)
                    })
                    .collect();
                munmap(room, LEN + HUGE);
                anonymous
            }
        };
        let read = map(&std::fs::File::open(ram).unwrap());
        let written = std::fs::File::options()
            .read(true)
            .write(true)
            .open(ram)
            .unwrap();
        println!("anonymous: {read:?} then {:?}", map(&written));
    }

    #[test]
    fn migration_status_maps_to_wait_or_stop() {
        let m = |v: Value| Migration::from_reply(&v);
        assert_eq!(m(json!({"status": "completed"})), Migration::Completed);
        assert_eq!(
            m(json!({"status": "failed", "error-desc": "disk full"})),
            Migration::Failed("disk full".into())
        );
        assert_eq!(
            m(json!({"status": "cancelled"})),
            Migration::Failed("unknown error".into())
        );
        for busy in ["setup", "active", "device", "pre-switchover", ""] {
            assert_eq!(m(json!({"status": busy})), Migration::InProgress, "{busy}");
        }
        assert_eq!(m(json!({})), Migration::InProgress);
    }

    #[test]
    fn run_state_keeps_qemus_name() {
        assert_eq!(RunState::parse("running"), RunState::Running);
        for halted in ["paused", "postmigrate", "io-error", "inmigrate"] {
            let st = RunState::parse(halted);
            assert!(matches!(st, RunState::Halted(_)), "{halted}");
            assert_eq!(st.as_str(), halted);
        }
        assert_eq!(RunState::Running.as_str(), "running");
    }
    #[test]
    fn stop_asks_for_a_powerdown_first_and_forces_only_last() {
        // Time to spare: a guest that powers off is never sent anything else.
        let soon = Instant::now() + Duration::from_secs(30);
        assert_eq!(
            stop_with(soon, &["system_powerdown"], false),
            (true, vec!["system_powerdown".to_string()], false)
        );
        // Under 12 s left: no time for a powerdown; quit, then force at 10 s before the end.
        let start = Instant::now();
        assert_eq!(
            stop_with(start + Duration::from_secs(11), &[], true),
            (true, vec!["quit".to_string()], true)
        );
        assert!(start.elapsed() < Duration::from_secs(3), "forced at ~1 s");
        // Past every stage: forced at once, and a QEMU that survives it is reported.
        assert_eq!(
            stop_with(Instant::now() + Duration::from_millis(100), &[], false),
            (false, vec![], true)
        );
    }

    #[test]
    fn saved_memory_only_comes_back_on_the_same_processor() {
        let state = std::env::temp_dir().join(format!("agentpc-state-{}", std::process::id()));
        let sidecar = machine_sidecar(&state);
        std::fs::write(&sidecar, sidecar_text("pc-q35-8.2", Some("AMD 17"))).unwrap();
        assert_eq!(resume_machine(&state), "pc-q35-8.2");
        check_same_cpu(&state, Some("AMD 17")).unwrap();
        check_same_cpu(&state, None).unwrap();
        let e = check_same_cpu(&state, Some("Intel 6")).unwrap_err();
        assert!(e.to_string().contains("(AMD 17; this is Intel 6)"), "{e}");
        // What the VM was started on counts, not what it would be now.
        std::fs::write(&sidecar, saved_on("pc-q35-8.2\nAMD 18\n")).unwrap();
        check_same_cpu(&state, Some("AMD 18")).unwrap();
        assert!(check_same_cpu(&state, Some("AMD 17")).is_err());
        assert_eq!(saved_on("virt-11.1"), {
            sidecar_text("virt-11.1", crate::host::cpu_model().as_deref())
        });
        // A Mac records the machine alone, as before.
        std::fs::write(&sidecar, sidecar_text("virt-11.1", None)).unwrap();
        assert_eq!(std::fs::read_to_string(&sidecar).unwrap(), "virt-11.1");
        check_same_cpu(&state, Some("Intel 6")).unwrap();
        std::fs::remove_file(&sidecar).unwrap();
        check_same_cpu(&state, Some("Intel 6")).unwrap();
    }

    #[test]
    fn watching_a_process_notices_its_end_and_an_unreaped_one() {
        use std::cell::Cell;
        let mut child = Command::new("sleep").arg("30").spawn().unwrap();
        let asked = Cell::new(0);
        let defunct = Cell::new(false);
        let up = watch(child.id() as i32, || {
            asked.set(asked.get() + 1);
            !defunct.get()
        });
        let start = Instant::now();
        while start.elapsed() < Duration::from_millis(400) {
            assert!(up());
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            (1..=4).contains(&asked.get()),
            "{} full checks",
            asked.get()
        );
        // Exited but not reaped: its pid still exists, and only the full check can tell.
        child.kill().unwrap();
        defunct.set(true);
        assert!(wait_until(&up, Instant::now() + Duration::from_secs(5)));
        assert!(start.elapsed() < Duration::from_secs(2));
        // Reaped: the pid is gone, which needs no waiting for the next full check.
        child.wait().unwrap();
        assert!(!up());
    }

    #[test]
    fn hardware_tso_needs_every_vcpu() {
        let on = |n| format!("agentpc-tso: vcpu {n} TSO on\n");
        let four: String = (0..4).map(on).collect();
        assert!(tso_on_every_vcpu(&four, 4));
        assert!(tso_on_every_vcpu(&format!("qemu warning: x\n{four}"), 4));
        // One vCPU short, or a failure, must leave FEX emulating TSO.
        assert!(!tso_on_every_vcpu(&four, 5));
        let failed = format!(
            "{}agentpc-tso: vcpu 3 TSO unavailable\n",
            (0..3).map(on).collect::<String>()
        );
        assert!(!tso_on_every_vcpu(&failed, 4));
        // No library loaded (a hardened QEMU, say): no lines at all.
        assert!(!tso_on_every_vcpu("", 4));
    }
}
