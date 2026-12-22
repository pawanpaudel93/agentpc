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
mod qmp;
pub mod rfb;
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod ws;

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::instance::Instance;

/// The hidden subcommand a VM's helper runs as. `ps` output with it and the instance's
/// directory identifies the helper (`Instance::pid`).
pub const RUN_COMMAND: &str = "__vz-run";
pub const INSTALL_COMMAND: &str = "__vz-install";
pub const RESTORE_IMAGE_COMMAND: &str = "__vz-restore-image";

/// The least memory (GB) and CPUs Apple's macOS guests take.
pub const MIN_SIZE: (u32, u32) = (4, 2);

/// Apple's licence and its kernel allow two running macOS VMs per Mac.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub const MAX_RUNNING: usize = 2;

/// What a macOS image and its VMs are bound to: made when the image is installed and copied to
/// each VM. Apple calls these opaque; both are kept as base64.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub struct Identity {
    pub hardware_model: String,
    pub machine_id: String,
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
impl Identity {
    pub fn read(path: &Path) -> Result<Self> {
        let bytes = std::fs::read(path).with_context(|| format!("read {}", path.display()))?;
        serde_json::from_slice(&bytes).with_context(|| format!("read {}", path.display()))
    }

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
fn instance_of(dir: &Path) -> Result<Instance> {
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
