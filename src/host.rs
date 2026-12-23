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

/// QEMU's `-cpu` for a Windows guest.
pub fn windows_cpu(arch: Arch, macos: bool) -> &'static str {
    match (arch, macos) {
        (Arch::X86_64, false) => HYPERV,
        _ => "host",
    }
}

/// The QEMU options that depend on the host: `machine` with its accelerator and `cpu`, and what
/// makes the two machine types alike.
pub fn machine_args(arch: Arch, macos: bool, machine: &str, cpu: &str) -> Vec<String> {
    let (options, accel) = match (arch, macos) {
        (Arch::Arm64, true) => (",highmem=on", "hvf"),
        // `max` is the newest interrupt controller the host's KVM offers. QEMU otherwise prefers
        // version 2, which ends at 8 CPUs.
        (Arch::Arm64, false) => (",highmem=on,gic-version=max", "kvm"),
        (Arch::X86_64, true) => ("", "hvf"),
        (Arch::X86_64, false) => ("", "kvm"),
    };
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

/// Fail, saying what to do, if QEMU couldn't use the host's virtualization.
pub fn check_acceleration() -> Result<()> {
    if MACOS {
        return Ok(());
    }
    check_kvm(Path::new("/dev/kvm"))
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
            "KVM is not available ({} is missing); turn on virtualization in the computer's \
             firmware settings, or nested virtualization if this is a VM",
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
        use std::io::Read;
        if self.format == "raw" {
            return Ok(std::fs::metadata(&self.path)?.len());
        }
        // The qcow2 header: magic, version, backing file (offset, size), cluster bits, size.
        let mut header = [0; 32];
        std::fs::File::open(&self.path)?.read_exact(&mut header)?;
        if &header[..4] != b"QFI\xfb" {
            bail!("{} is not a qcow2 file", self.path.display());
        }
        Ok(u64::from_be_bytes(header[24..].try_into()?))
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
    let kb: u64 = meminfo
        .lines()
        .find_map(|l| l.strip_prefix("MemTotal:"))?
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
            machine_args(Arch::Arm64, true, "virt-11.1", "host"),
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
    fn linux_hosts_use_kvm() {
        for arch in [Arch::Arm64, Arch::X86_64] {
            let args = machine_args(arch, false, arch.machine(), "host");
            assert_eq!(args[2..4], ["-accel", "kvm"], "{arch:?}");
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
