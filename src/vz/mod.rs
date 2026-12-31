//! macOS VMs. QEMU can't run current macOS guests, so they run in Apple's Virtualization
//! framework, in a helper process per VM (`agentpc __vz-run <instance dir>/`) that stands where
//! QEMU does for the others: it writes `qemu.pid` and `qemu.log`, answers the same control
//! protocol on the same socket (`qmp`), puts the guest on the same NAT (`net`), and serves the
//! display on the same VNC and WebSocket ports (`ws`). `qemu` and `ops` then treat every VM
//! alike.
//!
//! The framework only works in a program with the `com.apple.security.virtualization`
//! entitlement, which any program may give itself with an ad-hoc signature. So agentpc runs the
//! helper from a copy of its own binary that it signs with it (`helper`).

#[cfg(target_os = "macos")]
mod host;
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub mod net;
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub mod qmp;
pub mod rfb;
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub mod ws;

use std::net::{IpAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::instance::{Instance, Os};
use crate::log;

/// The hidden subcommand a VM's helper runs as. A command line with it and the instance's
/// directory identifies the helper (`Instance::pid`).
pub const RUN_COMMAND: &str = "__vz-run";
pub const INSTALL_COMMAND: &str = "__vz-install";
pub const RESTORE_IMAGE_COMMAND: &str = "__vz-restore-image";

/// The least memory (GB) and CPUs Apple's macOS guests take.
pub const MIN_SIZE: (u32, u32) = (4, 2);

/// Apple's licence and its kernel allow two running macOS VMs per Mac.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub const MAX_RUNNING: usize = 2;

/// How the helper's refusal to save a VM's memory starts, when this Mac can't save (or restore)
/// any macOS VM's. It reaches agentpc as text, through the control socket.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
const CANT_SAVE: &str = "this Mac can't save a macOS VM's memory";

/// Whether saving failed because this computer can't do it, and not for a reason that may pass.
pub fn cant_save(e: &anyhow::Error) -> bool {
    let why = format!("{e:#}");
    why.contains(CANT_SAVE) || why.contains(crate::container::CANT_SAVE)
}

/// An address of this Mac's, other than loopback, on which `port` answers: then other machines
/// may reach it too.
pub fn open_to_network(port: u16) -> Option<IpAddr> {
    let out = Command::new("/sbin/ifconfig").output().ok()?;
    network_addresses(&String::from_utf8_lossy(&out.stdout))
        .into_iter()
        .find(|ip| {
            TcpStream::connect_timeout(&(*ip, port).into(), Duration::from_millis(500)).is_ok()
        })
}

/// The addresses in `ifconfig`'s output other machines could use. (Link-local IPv6 ones, which
/// it prints with their interface, don't parse and are left out.)
fn network_addresses(ifconfig: &str) -> Vec<IpAddr> {
    ifconfig
        .lines()
        .filter_map(|l| {
            let mut words = l.split_whitespace();
            matches!(words.next()?, "inet" | "inet6").then_some(())?;
            words.next()?.parse::<IpAddr>().ok()
        })
        .filter(|ip| !ip.is_loopback())
        .collect()
}

/// What a macOS image and its VMs are bound to: made when the image is installed and copied to
/// each VM. Apple calls these opaque; both are kept as base64.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub struct Identity {
    pub hardware_model: String,
    pub machine_id: String,
}

impl Identity {
    pub fn read(path: &Path) -> Result<Self> {
        let bytes = std::fs::read(path).with_context(|| format!("read {}", path.display()))?;
        serde_json::from_slice(&bytes).with_context(|| format!("read {}", path.display()))
    }

    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub fn write(&self, path: &Path) -> Result<()> {
        std::fs::write(path, serde_json::to_vec(self)?)
            .with_context(|| format!("write {}", path.display()))
    }
}

/// How a VM's helper starts it, other than resuming saved state.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Boot {
    #[default]
    Normal,
    /// Into macOS Recovery (to turn off System Integrity Protection during a build).
    Recovery,
    /// The first boot of a new install, creating the `agent` user (macOS 27 hosts and guests).
    Provision,
}

/// The arguments the helper for `inst` runs with.
pub fn run_args(inst: &Instance, state: Option<&Path>, boot: Boot) -> Vec<String> {
    // The trailing slash is what `Instance::pid` looks for: VM `a`'s path is a prefix of `ab`'s.
    let mut args = vec![RUN_COMMAND.to_string(), format!("{}/", inst.dir.display())];
    if let Some(s) = state {
        args.extend(["--state".into(), s.display().to_string()]);
    }
    match boot {
        Boot::Normal => {}
        Boot::Recovery => args.push("--recovery".into()),
        Boot::Provision => args.push("--provision".into()),
    }
    args
}

/// Start a macOS VM's helper in the background, the counterpart of `qemu::start`.
pub fn start(inst: &Instance, boot: Boot) -> Result<()> {
    crate::qemu::launch_macos(inst, None, boot)
}

/// A restore image (IPSW) as Apple's framework describes it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoreImage {
    /// Where Apple serves it, or its file URL.
    pub url: String,
    /// "26.5.2"
    pub version: String,
    /// "25F84"
    pub build: String,
    /// Whether this Mac can install it in a VM.
    pub supported: bool,
}

impl RestoreImage {
    pub fn major(&self) -> Option<u32> {
        self.version.split('.').next()?.parse().ok()
    }
}

/// Wait until nothing holds a stopped VM's disk and auxiliary storage, before they are mounted
/// or copied. Before macOS 27 a VM can count as stopped while Apple's service, a process of its
/// own, still writes them; its lock on them says when it is done.
pub fn wait_released(inst: &Instance) -> Result<()> {
    wait_released_within(inst, Duration::from_secs(60))
}

/// The same after a stop, while the files are still the ones that VM had: a caller may replace
/// or delete them next, or start another VM, and until then the stopped one can count towards
/// Apple's limit of two.
pub fn settle(inst: &Instance) {
    if inst.os == Os::Macos
        && let Err(e) = wait_released_within(inst, Duration::from_secs(15))
    {
        log!("{}: {e:#}", inst.name);
    }
}

fn wait_released_within(inst: &Instance, limit: Duration) -> Result<()> {
    for path in [inst.disk(), inst.vars()] {
        if path.exists() && !crate::instance::wait_unlocked(&path, limit)? {
            bail!(
                "{} is still in use {} s after its VM stopped",
                path.display(),
                limit.as_secs()
            );
        }
    }
    Ok(())
}

/// What to try after an error of Apple's framework that doesn't name its usual cause. Codes are
/// `VZErrorCode`'s.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn start_hint(code: isize) -> Option<&'static str> {
    const INTERNAL: isize = 1;
    const SECURITY: isize = -9;
    matches!(code, INTERNAL | SECURITY).then_some(
        "If this Mac is only used over SSH: macOS VMs need someone to have logged in at its screen \
         once (Screen Sharing works), and its login keychain unlocked (security unlock-keychain \
         login.keychain).",
    )
}

/// Fail where copying a disk of a macOS VM would write all of it: it is a clone, made in no time
/// and taking no space, only within one APFS volume.
pub fn require_clones() -> Result<()> {
    use crate::instance::{home, images_dir, instances_dir};
    if !cfg!(target_os = "macos") {
        return Ok(());
    }
    let (images, instances) = (images_dir(), instances_dir());
    for d in [&images, &instances] {
        std::fs::create_dir_all(d).with_context(|| format!("create {}", d.display()))?;
    }
    if !clones(&images, &instances)? {
        bail!(
            "macOS VMs need {} on one APFS volume: anywhere else each copy of a VM's disk takes \
             its full 80 GB. Set AGENTPC_HOME to a folder on an APFS volume",
            home().display()
        );
    }
    Ok(())
}

/// Whether a file in `from` can be cloned into `to`.
#[cfg(target_os = "macos")]
fn clones(from: &Path, to: &Path) -> Result<bool> {
    use std::ffi::{CString, c_char, c_int};
    use std::os::unix::ffi::OsStrExt;
    unsafe extern "C" {
        fn clonefile(from: *const c_char, to: *const c_char, flags: u32) -> c_int;
    }
    static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let name = format!(".clone-test.{}.{n}", std::process::id());
    // Two names, since both folders can be one.
    let (src, dst) = (from.join(&name), to.join(format!("{name}.copy")));
    std::fs::write(&src, "x").with_context(|| format!("write {}", src.display()))?;
    let made = (|| {
        let c = |p: &Path| CString::new(p.as_os_str().as_bytes());
        let (a, b) = (c(&src)?, c(&dst)?);
        // SAFETY: two valid C strings; the call keeps neither.
        if unsafe { clonefile(a.as_ptr(), b.as_ptr(), 0) } == 0 {
            return Ok(true);
        }
        let e = std::io::Error::last_os_error();
        match e.raw_os_error() {
            // ENOTSUP, EXDEV.
            Some(45 | 18) => Ok(false),
            _ => Err(e).with_context(|| format!("clone {}", src.display())),
        }
    })();
    let _ = std::fs::remove_file(&src);
    let _ = std::fs::remove_file(&dst);
    made
}

#[cfg(not(target_os = "macos"))]
fn clones(_: &Path, _: &Path) -> Result<bool> {
    Ok(true)
}

/// The restore image at `ipsw`, or without one the newest this Mac supports (asks Apple).
pub fn restore_image(ipsw: Option<&Path>) -> Result<RestoreImage> {
    let mut cmd = Command::new(helper()?);
    cmd.arg(RESTORE_IMAGE_COMMAND).args(ipsw);
    let out = cmd.output().context("run the virtualization helper")?;
    if !out.status.success() {
        bail!("{}", failure(&String::from_utf8_lossy(&out.stderr)));
    }
    serde_json::from_slice(&out.stdout).context("read the virtualization helper's answer")
}

/// Install macOS from `ipsw` onto `inst`'s new disk of `disk_gb`, making its auxiliary storage
/// and identity. Blocks until it is done (~5 min), with progress on stderr.
pub fn install(inst: &Instance, ipsw: &Path, disk_gb: u64) -> Result<()> {
    let st = Command::new(helper()?)
        .arg(INSTALL_COMMAND)
        .arg(format!("{}/", inst.dir.display()))
        .arg(ipsw)
        .arg(disk_gb.to_string())
        .stdin(std::process::Stdio::null())
        .status()
        .context("run the virtualization helper")?;
    if !st.success() {
        bail!("installing macOS failed ({st})");
    }
    Ok(())
}

/// The helper's own error line, without the log's time stamp and prefix.
fn failure(stderr: &str) -> String {
    let line = stderr.trim().lines().last().unwrap_or("it said nothing");
    line.split_once("FAIL: ")
        .map_or(line, |(_, why)| why)
        .to_string()
}

const ENTITLEMENTS: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>com.apple.security.virtualization</key>
	<true/>
</dict>
</plist>
"#;

const HELPER_PREFIX: &str = "agentpc-vz-";

/// Where this build's signed helper lives, named by the binary's hash so an update never
/// rewrites one a running VM is using.
pub fn helper_path() -> Result<PathBuf> {
    static PATH: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    if let Some(p) = PATH.get() {
        return Ok(p.clone());
    }
    let exe = std::env::current_exe().context("locate the agentpc binary")?;
    // The helper itself needs no other one.
    let is_helper = exe
        .file_name()
        .is_some_and(|n| n.to_string_lossy().starts_with(HELPER_PREFIX));
    let path = if is_helper {
        exe
    } else {
        use sha2::{Digest, Sha256};
        let hash = Sha256::digest(std::fs::read(&exe).context("read the agentpc binary")?);
        let hash: String = hash[..8].iter().map(|b| format!("{b:02x}")).collect();
        crate::instance::home()
            .join("lib")
            .join(format!("{HELPER_PREFIX}{hash}"))
    };
    Ok(PATH.get_or_init(|| path).clone())
}

/// A file in `~/.agentpc/lib` that `clean` may remove: another build's helper, or a temp from
/// signing one.
pub fn stale_helper(name: &str, current: &str) -> bool {
    name.starts_with(HELPER_PREFIX) && name != current
}

/// The signed helper, made on first use.
pub fn helper() -> Result<PathBuf> {
    if !cfg!(target_os = "macos") {
        bail!("macOS VMs need a Mac: they run in Apple's Virtualization framework");
    }
    let path = helper_path()?;
    if path.is_file() {
        return Ok(path);
    }
    let dir = path.parent().context("the helper's path has no parent")?;
    std::fs::create_dir_all(dir)?;
    // Per-process temps: parallel first uses must not write into each other's.
    let temp = |ext: &str| {
        let mut p = path.clone().into_os_string();
        p.push(format!(".{}.{ext}", std::process::id()));
        PathBuf::from(p)
    };
    let (exe, plist) = (temp("tmp"), temp("plist.tmp"));
    let made = (|| {
        std::fs::copy(std::env::current_exe()?, &exe)?;
        crate::ops::set_writable(&exe)?;
        std::fs::write(&plist, ENTITLEMENTS)?;
        let out = Command::new("/usr/bin/codesign")
            .args(["--force", "--sign", "-", "--entitlements"])
            .args([&plist, &exe])
            .output()
            .context("run codesign")?;
        if !out.status.success() {
            bail!(
                "signing the virtualization helper failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        std::fs::rename(&exe, &path)?;
        Ok(())
    })();
    let _ = std::fs::remove_file(&exe);
    let _ = std::fs::remove_file(&plist);
    made.map(|()| path)
}

/// The hidden subcommands, in the signed helper.
#[cfg(target_os = "macos")]
pub use host::{install_main, restore_image_main, run_main};

#[cfg(not(target_os = "macos"))]
mod elsewhere {
    use super::*;

    pub fn run_main(_: &Path, _: Option<&Path>, _: Boot) -> Result<()> {
        helper().map(|_| ())
    }
    pub fn install_main(_: &Path, _: &Path, _: u64) -> Result<()> {
        helper().map(|_| ())
    }
    pub fn restore_image_main(_: Option<&Path>) -> Result<()> {
        helper().map(|_| ())
    }
}
#[cfg(not(target_os = "macos"))]
pub use elsewhere::{install_main, restore_image_main, run_main};

/// The instance a helper's directory argument names.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn instance_of(dir: &Path) -> Result<Instance> {
    let name = dir.file_name().context("not an instance directory")?;
    let inst = Instance::load(&name.to_string_lossy())?;
    if inst.dir != dir.components().as_path() {
        bail!("{} is not an instance of this agentpc", dir.display());
    }
    Ok(inst)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::instance::Image;

    #[test]
    fn an_error_that_hides_its_cause_gets_a_hint() {
        for code in [1, -9] {
            assert!(start_hint(code).unwrap().contains("login.keychain"));
        }
        assert!(start_hint(6).is_none());
    }

    #[test]
    fn helper_arguments_name_the_instance() {
        let image: Image = "macos-26".parse().unwrap();
        let inst = Instance {
            name: "m".into(),
            os: image.os,
            image,
            slot: 1,
            dir: "/h/instances/m".into(),
        };
        assert_eq!(
            run_args(&inst, None, Boot::Normal),
            ["__vz-run", "/h/instances/m/"]
        );
        assert_eq!(
            run_args(&inst, Some(Path::new("/s")), Boot::Normal),
            ["__vz-run", "/h/instances/m/", "--state", "/s"]
        );
        assert_eq!(run_args(&inst, None, Boot::Recovery)[2], "--recovery");
        assert_eq!(run_args(&inst, None, Boot::Provision)[2], "--provision");
    }

    #[test]
    fn finds_the_addresses_others_could_use() {
        let mac = "lo0: flags=8049<UP,LOOPBACK> mtu 16384\n\tinet 127.0.0.1 netmask 0xff000000\n\
                   \tinet6 ::1 prefixlen 128\n\tinet6 fe80::1%lo0 prefixlen 64 scopeid 0x1\n\
                   en0: flags=8863<UP> mtu 1500\n\tether 00:11:22:33:44:55\n\
                   \tinet6 fe80::c1%en0 prefixlen 64 secured scopeid 0xb\n\
                   \tinet 192.168.1.5 netmask 0xffffff00 broadcast 192.168.1.255\n\
                   \tinet6 2001:db8::5 prefixlen 64 autoconf secured\n";
        let want: Vec<IpAddr> = vec![
            "192.168.1.5".parse().unwrap(),
            "2001:db8::5".parse().unwrap(),
        ];
        assert_eq!(network_addresses(mac), want);
        assert_eq!(network_addresses(""), Vec::<IpAddr>::new());
    }

    #[test]
    fn only_other_builds_helpers_are_stale() {
        assert!(!stale_helper("agentpc-vz-aa", "agentpc-vz-aa"));
        assert!(stale_helper("agentpc-vz-bb", "agentpc-vz-aa"));
        assert!(stale_helper("agentpc-vz-aa.12.tmp", "agentpc-vz-aa"));
        assert!(!stale_helper("hvf-tso-1.dylib", "agentpc-vz-aa"));
    }

    #[test]
    fn reads_the_helpers_failure() {
        assert_eq!(failure("[1:02:03] x\n[1:02:04] FAIL: no net\n"), "no net");
        assert_eq!(failure(""), "it said nothing");
    }

    #[test]
    fn restore_images_have_a_major_release() {
        let image = |v: &str| RestoreImage {
            url: String::new(),
            version: v.into(),
            build: String::new(),
            supported: true,
        };
        assert_eq!(image("26.5.2").major(), Some(26));
        assert_eq!(image("").major(), None);
    }
}
