//! VM instances, images and the on-disk layout under `$AGENTPC_HOME` (default `~/.agentpc`).

use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use anyhow::{Context, Result, bail};
use serde::Serialize;

pub fn home() -> PathBuf {
    std::env::var_os("AGENTPC_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".agentpc")
        })
}

/// Keep the state dir private (0700): it holds guest disks, RAM checkpoints, logs and the SSH
/// key, and a default umask leaves a new directory readable by every local user. Inside a
/// private directory each file's own mode no longer matters to other users.
pub fn secure_home() {
    use std::os::unix::fs::PermissionsExt;
    let h = home();
    if let Ok(m) = std::fs::metadata(&h)
        && m.is_dir()
        && m.permissions().mode() & 0o077 != 0
    {
        let _ = std::fs::set_permissions(&h, std::fs::Permissions::from_mode(0o700));
    }
}

pub fn cache_dir() -> PathBuf {
    home().join("cache")
}

pub fn images_dir() -> PathBuf {
    home().join("images")
}

pub fn instances_dir() -> PathBuf {
    home().join("instances")
}

pub fn ssh_key() -> PathBuf {
    home().join("id_ed25519")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Os {
    Windows,
    Ubuntu,
    /// Arch Linux ARM: an XFCE desktop set up like the Ubuntu guest, but with pacman and
    /// Chromium.
    Arch,
    /// macOS: on a Mac in Apple's Virtualization framework (see `vz`), on x86_64 Linux in QEMU
    /// (see `macos_x86`).
    Macos,
}

/// Arch is a rolling release, so it has one version: a bare `arch` means `arch-rolling`.
pub const ARCH_VERSION: &str = "rolling";

/// The oldest macOS release agentpc makes VMs of: also the oldest host that can run them.
pub const MACOS_MIN: u32 = 14;
/// What a bare `macos` means on Linux, or where a Mac's own release can't be read. In QEMU
/// macOS 26 is reported to be much slower than 15.
const MACOS_FALLBACK: u32 = if crate::host::MACOS { 26 } else { 15 };

/// The major release of the macOS this runs on (`26` for 26.5.1), if it is a Mac.
pub fn host_macos_major() -> Option<u32> {
    static MAJOR: std::sync::OnceLock<Option<u32>> = std::sync::OnceLock::new();
    *MAJOR.get_or_init(|| {
        let out = std::process::Command::new("sysctl")
            .args(["-n", "kern.osproductversion"])
            .output()
            .ok()?;
        String::from_utf8_lossy(&out.stdout)
            .trim()
            .split('.')
            .next()?
            .parse()
            .ok()
    })
}

impl Os {
    pub const ALL: [Os; 4] = [Os::Windows, Os::Ubuntu, Os::Arch, Os::Macos];

    /// The version a bare `ubuntu`, `windows` or `arch` means: the newest release agentpc
    /// knows. A bare `macos` means the host's own release: a Mac can't install a newer one, and
    /// Apple's framework always knows the restore image for it.
    pub fn default_version(self) -> &'static str {
        match self {
            Os::Windows => "11-25h2",
            Os::Ubuntu => "24.04",
            Os::Arch => ARCH_VERSION,
            Os::Macos => {
                static VERSION: std::sync::OnceLock<String> = std::sync::OnceLock::new();
                VERSION.get_or_init(|| {
                    host_macos_major()
                        .unwrap_or(MACOS_FALLBACK)
                        .max(MACOS_MIN)
                        .to_string()
                })
            }
        }
    }

    /// Whether VMs of this OS run in Apple's Virtualization framework (`vz`): macOS on a Mac.
    /// All others run in QEMU.
    pub fn in_vz(self) -> bool {
        self == Os::Macos && crate::host::MACOS
    }

    /// The extension of this OS's disks. QEMU guests have qcow2 overlays; Apple's framework
    /// only takes raw images, which are sparse files copied as APFS clones.
    pub fn disk_ext(self) -> &'static str {
        if self.in_vz() { "img" } else { "qcow2" }
    }

    /// The name of the disk in an instance's directory and in its checkpoints'.
    pub fn disk_name(self) -> String {
        format!("disk.{}", self.disk_ext())
    }

    /// A Linux guest: X11 desktop, bash over SSH, the SMBIOS SSH-key service and
    /// cua-driver in `~/.local/bin`.
    pub fn is_linux(self) -> bool {
        matches!(self, Os::Ubuntu | Os::Arch)
    }

    /// Seconds a cold boot may take before the desktop and its control server answer.
    pub fn boot_timeout(self) -> u64 {
        let limit = match self {
            Os::Windows | Os::Macos => 300,
            Os::Ubuntu | Os::Arch => 180,
        };
        limit * u64::from(crate::container::patience(self))
    }
}

/// An OS image VMs are cloned from, named `<os>-<version>` (`ubuntu-24.04`,
/// `windows-11-25h2`). Several versions of an OS can be installed side by side.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Image {
    pub os: Os,
    pub version: String,
}

/// The Ubuntu or Arch image variant that also runs x86_64 and i386 Linux programs (through
/// FEX): `ubuntu-24.04-x86apps` / `arch-rolling-x86apps`, or `ubuntu-x86apps` / `arch-x86apps`
/// for the default version. A published build pins it with a date: `…-x86apps-YYYYMMDD`.
const X86_APPS: &str = "x86apps";
/// The Ubuntu releases `guests/ubuntu/x86apps.sh` pins an x86 root filesystem for.
const UBUNTU_X86_RELEASES: &[&str] = &["22.04", "24.04"];

/// The Ubuntu image variant with t3os on it (`guests/ubuntu/t3os.sh`): `ubuntu-26.04-t3os`, or
/// just `t3os`. t3os is made for that one release.
const T3OS: &str = "t3os";
const T3OS_VERSION: &str = "26.04-t3os";

/// Whether `s` is a registry build date, `YYYYMMDD`.
fn is_date(s: &str) -> bool {
    s.len() == 8 && s.bytes().all(|b| b.is_ascii_digit())
}

/// Whether `version` pins one published build by its registry date, `…-YYYYMMDD`
/// (`24.04-20260930`, `rolling-x86apps-20261001`). Those can only be downloaded.
pub fn is_pinned(version: &str) -> bool {
    version.rsplit_once('-').is_some_and(|(_, d)| is_date(d))
}

/// `version` without the date that pins it, if it has one.
fn unpinned(version: &str) -> &str {
    match version.rsplit_once('-') {
        Some((v, _)) if is_pinned(version) => v,
        _ => version,
    }
}

impl Image {
    pub fn new(os: Os, version: Option<&str>) -> Result<Self> {
        let mut version = version.unwrap_or(os.default_version()).to_ascii_lowercase();
        if os == Os::Windows && version == "11" {
            version = os.default_version().into();
        }
        // `x86apps` and `x86apps-YYYYMMDD` mean the default release's.
        if version == X86_APPS
            || version
                .strip_prefix(X86_APPS)
                .and_then(|d| d.strip_prefix('-'))
                .is_some_and(is_date)
        {
            version = format!("{}-{version}", os.default_version());
        }
        if version == T3OS
            || version
                .strip_prefix(T3OS)
                .and_then(|d| d.strip_prefix('-'))
                .is_some_and(is_date)
        {
            version = format!("26.04-{version}");
        }
        if version.split('-').any(|p| p == T3OS)
            && (os != Os::Ubuntu || unpinned(&version) != T3OS_VERSION)
        {
            bail!("t3os is a set of tools on Ubuntu 26.04: use the image t3os");
        }
        if os == Os::Windows && version.split('-').any(|p| p == X86_APPS) {
            bail!("Windows runs x64 and x86 apps through Prism already; use a plain windows image");
        }
        if os == Os::Ubuntu
            && let Some((release, _)) = version.split_once(&format!("-{X86_APPS}"))
            && !UBUNTU_X86_RELEASES.contains(&release)
        {
            bail!(
                "x86apps images are Ubuntu {}: there is no pinned x86 root filesystem for {release}",
                UBUNTU_X86_RELEASES.join(" or ")
            );
        }
        // Arch is rolling: one version (plain or x86apps), plus the dated tags of published
        // builds (pinned pulls).
        let arch_x86 = format!("{ARCH_VERSION}-{X86_APPS}");
        if os == Os::Arch && ![ARCH_VERSION, &arch_x86].contains(&unpinned(&version)) {
            bail!(
                "arch is a rolling release; images: arch, arch-x86apps, arch-{ARCH_VERSION}-YYYYMMDD, \
                 arch-{arch_x86}-YYYYMMDD (as a version: none, \"{X86_APPS}\", \"{ARCH_VERSION}-YYYYMMDD\" \
                 or \"{arch_x86}-YYYYMMDD\"); a dated one downloads that published build"
            );
        }
        // Only the major release: a build installs its newest update.
        if os == Os::Macos
            && !(version.bytes().all(|b| b.is_ascii_digit())
                && version
                    .parse::<u32>()
                    .is_ok_and(|v| (MACOS_MIN..100).contains(&v)))
        {
            bail!(
                "invalid macos version '{version}': give the major release, {MACOS_MIN} or newer \
                 (macos-15, macos-26, macos-27)"
            );
        }
        // It becomes part of file names and registry tags.
        if version.is_empty()
            || !version
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
        {
            bail!("invalid {os} version '{version}'");
        }
        Ok(Self { os, version })
    }

    /// What a user means by `name`. Like parsing it, except that a bare `windows` or
    /// `windows-11` whose default release isn't installed falls back to the newest installed
    /// Windows 11 image, and a bare `macos` likewise: building one takes 12+ minutes.
    pub fn resolve(name: &str) -> Result<Self> {
        let image: Self = name.parse()?;
        if matches!(name, "windows" | "windows-11") && !image.exists() {
            let newest = Self::all()
                .into_iter()
                .filter(|i| i.os == Os::Windows && i.version.starts_with("11-"))
                .max_by(|a, b| a.version.cmp(&b.version));
            if let Some(i) = newest {
                return Ok(i);
            }
        }
        if name == "macos" && !image.exists() {
            let newest = Self::all()
                .into_iter()
                .filter(|i| i.os == Os::Macos)
                .max_by_key(|i| i.version.parse::<u32>().unwrap_or(0));
            if let Some(i) = newest {
                return Ok(i);
            }
        }
        Ok(image)
    }

    /// Whether VMs of this image run x86 Linux programs (`guests/<os>/x86apps.sh`), pinned
    /// published builds (`ubuntu-24.04-x86apps-YYYYMMDD`) included.
    pub fn x86_apps(&self) -> bool {
        matches!(self.os, Os::Ubuntu | Os::Arch) && self.version.split('-').any(|p| p == X86_APPS)
    }

    /// Whether this is Ubuntu with t3os on it (`guests/ubuntu/t3os.sh`).
    pub fn t3os(&self) -> bool {
        self.os == Os::Ubuntu && unpinned(&self.version) == T3OS_VERSION
    }

    /// Memory (GB) and CPUs a VM gets unless created with others. Image snapshots are
    /// captured at this size, and a VM of another size can't resume them.
    pub fn default_size(&self) -> (u32, u32) {
        match self.os {
            Os::Windows | Os::Macos => (8, 4),
            // What t3os asks for: it runs several agents, each with its own screen.
            Os::Ubuntu if self.t3os() => (8, 4),
            Os::Ubuntu | Os::Arch => (4, 4),
        }
    }

    /// A dated published build (`ubuntu-24.04-20260930`): download-only, never built here.
    pub fn pinned(&self) -> bool {
        is_pinned(&self.version)
    }

    /// The image a dated build is one of (`ubuntu-26.04-t3os` for `ubuntu-26.04-t3os-20261225`).
    pub fn rolling(&self) -> Self {
        Self {
            os: self.os,
            version: unpinned(&self.version).into(),
        }
    }

    /// The OS release the image installs: its version up to the x86apps or t3os variant, if any.
    pub fn release(&self) -> &str {
        [X86_APPS, T3OS]
            .iter()
            .find_map(|variant| self.version.split_once(&format!("-{variant}")))
            .map_or(&self.version, |(r, _)| r)
    }

    /// Installed images, sorted by name.
    pub fn all() -> Vec<Self> {
        let mut out: Vec<Self> = std::fs::read_dir(images_dir())
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                let (stem, ext) = name.rsplit_once('.')?;
                if stem.ends_with(".snapshot") {
                    return None;
                }
                // Only an image's own kind of disk makes it installed.
                stem.parse().ok().filter(|i: &Self| i.os.disk_ext() == ext)
            })
            .collect();
        out.sort_by_key(|i| i.to_string());
        out
    }

    fn file(&self, suffix: &str) -> PathBuf {
        images_dir().join(format!("{self}{suffix}"))
    }

    pub fn disk(&self) -> PathBuf {
        self.file(&format!(".{}", self.os.disk_ext()))
    }

    /// A macOS image's hardware model and machine identifier. Every VM of the image has them:
    /// its disk is bound to them, and saved memory only restores into the same machine.
    pub fn identity(&self) -> PathBuf {
        self.file(".identity")
    }

    pub fn vars(&self) -> PathBuf {
        self.file(".vars.fd")
    }

    /// What the image contains (OS version, source), see `image::ImageInfo`.
    pub fn info_file(&self) -> PathBuf {
        self.file(".json")
    }

    /// The image as captured with the desktop already running, plus its saved RAM,
    /// so clones resume instead of booting. Usually only its difference from `disk`, which then
    /// backs it: that is replaced only by `image::promote_files`, which removes this first.
    pub fn snapshot_disk(&self) -> PathBuf {
        self.file(&format!(".snapshot.{}", self.os.disk_ext()))
    }

    pub fn snapshot_vars(&self) -> PathBuf {
        self.file(".snapshot.vars.fd")
    }

    pub fn snapshot_state(&self) -> PathBuf {
        self.file(".snapshot.state")
    }

    /// The snapshot's files, the machine-type sidecar `qemu::save_state` writes next to its
    /// state and what `mapped` derives from that included.
    pub fn snapshot_files(&self) -> [PathBuf; 10] {
        let state = self.snapshot_state();
        let [mapped, ram, device] = crate::mapped::files(&state);
        let [a, b, c] = crate::mapped::unfinished(&state);
        [
            mapped,
            ram,
            device,
            a,
            b,
            c,
            self.snapshot_disk(),
            self.snapshot_vars(),
            state,
            self.file(".snapshot.state.machine"),
        ]
    }

    /// Drop the snapshot, so new VMs can't resume one taken of an older disk.
    pub fn remove_snapshot(&self) {
        for p in self.snapshot_files() {
            let _ = std::fs::remove_file(p);
        }
    }

    pub fn exists(&self) -> bool {
        self.disk().is_file()
    }

    pub fn has_snapshot(&self) -> bool {
        [
            self.snapshot_disk(),
            self.snapshot_vars(),
            self.snapshot_state(),
        ]
        .iter()
        .all(|p| p.is_file())
    }

    /// VMs cloned from this image.
    pub fn instances(&self) -> Result<Vec<Instance>> {
        Ok(Instance::list()?
            .into_iter()
            .filter(|i| &i.image == self)
            .collect())
    }

    /// Running hidden build/snapshot VMs (`_build-*`, `_snap-*`) whose disk is a clone of this
    /// image, such as the Ubuntu helper an Arch build runs in. Removing or rebuilding the
    /// image under them would pull the disk out from under a running build.
    pub fn busy_builds(&self) -> Vec<String> {
        let own = [format!("_build-{self}"), format!("_snap-{self}")];
        std::fs::read_dir(instances_dir())
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with('_') && !own.contains(n))
            .filter(|n| Instance::load(n).is_ok_and(|i| &i.image == self && i.running()))
            .collect()
    }
}

impl fmt::Display for Image {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.pad(&format!("{}-{}", self.os, self.version))
    }
}

/// `ubuntu` (default version), `ubuntu-22.04` or `t3os`; `windows-11` means the default Windows 11
/// release.
impl FromStr for Image {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        match s.split_once('-') {
            // People ask for t3os, not for the Ubuntu it is.
            Some((T3OS, _)) => Self::new(Os::Ubuntu, Some(s)),
            None if s == T3OS => Self::new(Os::Ubuntu, Some(s)),
            Some((os, version)) => Self::new(os.parse()?, Some(version)),
            None => Self::new(s.parse()?, None),
        }
    }
}

impl fmt::Display for Os {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.pad(match self {
            Os::Windows => "windows",
            Os::Ubuntu => "ubuntu",
            Os::Arch => "arch",
            Os::Macos => "macos",
        })
    }
}

impl FromStr for Os {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        match s {
            "windows" => Ok(Os::Windows),
            "ubuntu" => Ok(Os::Ubuntu),
            "arch" => Ok(Os::Arch),
            "macos" => Ok(Os::Macos),
            _ => bail!("unknown os '{s}' (windows|ubuntu|arch|macos)"),
        }
    }
}

/// Per-slot host ports. Kept in an uncommon range so they don't collide with the dev servers
/// people run on 22/8000/5900, and below the range the system gives outgoing connections
/// (from 49152 on macOS, 32768 on Linux), where any local connection could hold a VM's port
/// when it starts. Slot n (1..=50) gets `<base>+n` in each band.
/// (BASE+100+n was Windows-MCP's, for images built by agentpc 0.1.0; left unused so the other
/// bands keep their numbers.)
const PORT_BASE: u16 = if cfg!(target_os = "macos") {
    47000
} else {
    23000
};
const SSH_BASE: u16 = PORT_BASE;
const WS_BASE: u16 = PORT_BASE + 200;
const VNC_BASE: u16 = PORT_BASE + 300;

/// The host ports a slot occupies, for slot-selection bind tests.
fn slot_host_ports(slot: u16) -> [u16; 3] {
    [SSH_BASE + slot, WS_BASE + slot, VNC_BASE + slot]
}

/// A VM instance. Its ports derive from its slot so several can run at once.
#[derive(Debug, Clone)]
pub struct Instance {
    pub name: String,
    pub os: Os,
    pub image: Image,
    pub slot: u16,
    pub dir: PathBuf,
}

impl Instance {
    pub fn load(name: &str) -> Result<Self> {
        // A name, never a path: `agentpc rm /some/dir` must not reach outside the state dir.
        if name.is_empty() || name.starts_with('.') || name.contains('/') {
            bail!("no instance '{name}' (see: agentpc list)");
        }
        let dir = instances_dir().join(name);
        if !dir.is_dir() {
            bail!("no instance '{name}' (see: agentpc list)");
        }
        // VMs from before versioned images only recorded their OS.
        let image: Image = match read_trimmed(&dir.join("image")) {
            Ok(i) => i.parse()?,
            Err(_) => Image::new(read_trimmed(&dir.join("os"))?.parse()?, None)?,
        };
        let slot = read_trimmed(&dir.join("slot"))?
            .parse()
            .context("bad slot file")?;
        Ok(Self {
            name: name.to_string(),
            os: image.os,
            image,
            slot,
            dir,
        })
    }

    pub fn create(name: &str, image: &Image, slot: u16) -> Result<Self> {
        Self::create_at(name, image, slot, instances_dir().join(name))
    }

    /// User creation holds this guard from before publishing metadata through the first boot.
    pub fn create_locked(name: &str, image: &Image, slot: u16) -> Result<(Self, std::fs::File)> {
        Self::create_at_locked(
            name,
            image,
            slot,
            instances_dir().join(name),
            &instance_lock_path(name),
        )
    }

    fn create_at_locked(
        name: &str,
        image: &Image,
        slot: u16,
        dir: PathBuf,
        lock_path: &Path,
    ) -> Result<(Self, std::fs::File)> {
        let guard = lock(
            lock_path,
            Some("waiting for another operation on this VM to finish"),
        )?;
        if dir.exists() {
            bail!("instance '{name}' exists");
        }
        let inst = Self::create_at(name, image, slot, dir)?;
        Ok((inst, guard))
    }

    fn create_at(name: &str, image: &Image, slot: u16, dir: PathBuf) -> Result<Self> {
        std::fs::create_dir_all(&dir)?;
        std::fs::write(dir.join("image"), image.to_string())?;
        std::fs::write(dir.join("slot"), slot.to_string())?;
        Ok(Self {
            name: name.to_string(),
            os: image.os,
            image: image.clone(),
            slot,
            dir,
        })
    }

    /// A hidden build or snapshot VM (`_build-*`, `_snap-*`) of `image`, in a free slot so
    /// builds of different images can run side by side.
    pub fn create_scratch(name: &str, image: &Image) -> Result<Self> {
        let _lock = creation_lock()?;
        Self::create(name, image, Self::free_slot()?)
    }

    /// User-visible instances; `_build-*` build VMs are excluded.
    pub fn list() -> Result<Vec<Self>> {
        let mut out = Vec::new();
        let Ok(entries) = std::fs::read_dir(instances_dir()) else {
            return Ok(out);
        };
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if e.path().is_dir()
                && !name.starts_with('_')
                && let Ok(i) = Self::load(&name)
            {
                out.push(i);
            }
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(out)
    }

    /// Memory (GB) and CPUs, from `agentpc create --memory/--cpus` or the OS default.
    pub fn size(&self) -> (u32, u32) {
        let (mem, cpus) = self.image.default_size();
        let read = |f: &str, d: u32| {
            read_trimmed(&self.dir.join(f))
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(d)
        };
        (read("memory", mem), read("cpus", cpus))
    }

    /// Whether the VM is cut off from the internet and this Mac (`create --offline`). SSH,
    /// the desktop server and forwarded ports still reach it.
    pub fn offline(&self) -> bool {
        self.dir.join("offline").exists()
    }

    /// Refuse a size a VM can't have.
    pub fn check_size(memory: Option<u32>, cpus: Option<u32>) -> Result<()> {
        if memory.is_some_and(|m| !(2..=64).contains(&m)) {
            bail!("memory must be 2-64 GB");
        }
        if cpus.is_some_and(|c| !(1..=16).contains(&c)) {
            bail!("cpus must be 1-16");
        }
        Ok(())
    }

    /// Record a non-default size (defaults leave no file, so older VMs keep theirs).
    pub fn set_size(&self, memory: Option<u32>, cpus: Option<u32>) -> Result<()> {
        Self::check_size(memory, cpus)?;
        if let Some(m) = memory {
            std::fs::write(self.dir.join("memory"), m.to_string())?;
        }
        if let Some(c) = cpus {
            std::fs::write(self.dir.join("cpus"), c.to_string())?;
        }
        Ok(())
    }

    /// A slot no VM uses, build and snapshot VMs included. Call it under `creation_lock`.
    pub fn free_slot() -> Result<u16> {
        let used: Vec<u16> = std::fs::read_dir(instances_dir())
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| Self::load(&e.file_name().to_string_lossy()).ok())
            .map(|i| i.slot)
            .collect();
        (1..=50)
            .filter(|s| !used.contains(s))
            // Skip a slot whose host ports something else is already bound to.
            .find(|s| slot_host_ports(*s).iter().all(|p| port_free(*p)))
            .context("no free slot (all taken or their ports are busy)")
    }

    pub fn ssh_port(&self) -> u16 {
        SSH_BASE + self.slot
    }
    /// Actual VNC port (QEMU adds 5900 to the display number).
    pub fn vnc_port(&self) -> u16 {
        VNC_BASE + self.slot
    }
    pub fn vnc_display(&self) -> u16 {
        self.vnc_port() - 5900
    }
    pub fn ws_port(&self) -> u16 {
        WS_BASE + self.slot
    }

    pub fn disk(&self) -> PathBuf {
        self.dir.join(self.os.disk_name())
    }
    /// A macOS VM's copy of `Image::identity`.
    pub fn identity(&self) -> PathBuf {
        self.dir.join("identity")
    }
    pub fn vars(&self) -> PathBuf {
        self.dir.join("vars.fd")
    }
    /// Kept under /tmp: a unix socket path must stay under 104 bytes, which a
    /// long `$AGENTPC_HOME` would exceed. The hash is a fixed algorithm (FNV-1a),
    /// not `DefaultHasher`, so the path is stable across builds and processes.
    pub fn qmp_socket(&self) -> PathBuf {
        let hash = fnv1a(self.dir.to_string_lossy().as_bytes());
        runtime_dir().join(format!("{hash:016x}.qmp"))
    }
    /// Present while the clone's next boot should resume the snapshot.
    pub fn resume_marker(&self) -> PathBuf {
        self.dir.join("resume")
    }

    /// Whether the disk is backed by the snapshot disk (vs the plain image).
    pub fn on_snapshot_base(&self) -> bool {
        read_trimmed(&self.dir.join("base")).is_ok_and(|b| b == "snapshot")
    }

    pub fn pid_file(&self) -> PathBuf {
        self.dir.join("qemu.pid")
    }

    /// Our QEMU's pid, or `None` if the pid file is missing or stale. A stale file (the
    /// process is gone, or the pid was recycled by something that isn't our QEMU) is
    /// removed, so an old pid can't make `running()` report a VM that isn't there. When that
    /// can't be told, the answer is None but the file stays: the VM may well be ours.
    pub fn pid(&self) -> Option<i32> {
        let pid: i32 = read_trimmed(&self.pid_file()).ok()?.parse().ok()?;
        match pid_alive(pid).then(|| self.pid_is_our_qemu(pid)) {
            Some(Some(true)) => return Some(pid),
            Some(None) => return None,
            None | Some(Some(false)) => {}
        }
        let _ = std::fs::remove_file(self.pid_file());
        None
    }

    /// Whether `pid` is a QEMU process (or the helper `vz` runs or installs a macOS VM
    /// in, or `container` a Linux guest) launched for this instance, guarding signals against a recycled pid. None when
    /// that can't be told.
    fn pid_is_our_qemu(&self, pid: i32) -> Option<bool> {
        let cmd = crate::host::command_line(pid).ok()?;
        Some(self.is_our_command(&cmd))
    }

    /// Whether the command line `cmd` is such a process's: its argv names this instance's dir.
    fn is_our_command(&self, cmd: &str) -> bool {
        let helper = [
            crate::vz::RUN_COMMAND,
            crate::vz::INSTALL_COMMAND,
            crate::container::RUN_COMMAND,
        ]
        .iter()
        .any(|c| cmd.contains(&format!(" {c} ")));
        // The directory with its trailing slash: VM `a`'s path is a prefix of VM `ab`'s.
        (helper || cmd.contains("qemu-system"))
            && (cmd.contains(&format!("{}/", self.dir.display()))
                || cmd.contains(&*self.qmp_socket().to_string_lossy()))
    }

    pub fn running(&self) -> bool {
        self.pid().is_some()
    }

    /// Held for the length of a lifecycle op (start/stop/reset/…) so two of them can't
    /// race on this instance's disk. Same helper as `creation_lock`; released on drop.
    pub fn lock(&self) -> Result<std::fs::File> {
        self.lock_at(&self.lock_path())
    }

    fn lock_at(&self, path: &Path) -> Result<std::fs::File> {
        let f = lock(
            path,
            Some("waiting for another operation on this VM to finish"),
        )?;
        // The operation it waited for may have deleted the VM.
        if !self.dir.is_dir() {
            bail!("VM {} was deleted", self.name);
        }
        Ok(f)
    }

    /// Outside the VM's directory, so deleting the VM doesn't delete the lock a waiting
    /// operation holds open (a VM made again under the name would get a second lock).
    pub fn lock_path(&self) -> PathBuf {
        instance_lock_path(&self.name)
    }

    /// This VM's VNC password file (0600), created with a fresh password if absent.
    /// Kept out of logs; only the viewer URL carries it.
    pub fn ensure_vnc_password(&self) -> Result<String> {
        if let Ok(p) = read_trimmed(&self.vnc_password_file())
            && !p.is_empty()
        {
            return Ok(p);
        }
        // VNC auth only uses 8 chars, so make each one count: 8 alphanumerics is ~47 bits.
        const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
        let mut buf = [0u8; 64];
        std::fs::File::open("/dev/urandom")
            .and_then(|mut f| std::io::Read::read_exact(&mut f, &mut buf))
            .context("read /dev/urandom")?;
        // Rejection sampling (bytes >= 248 skipped) keeps the pick unbiased.
        let pass: String = buf
            .iter()
            .filter(|&&b| b < 248)
            .take(8)
            .map(|&b| ALPHABET[b as usize % ALPHABET.len()] as char)
            .collect();
        anyhow::ensure!(pass.len() == 8, "not enough randomness for a VNC password");
        write_private(&self.vnc_password_file(), &pass)?;
        Ok(pass)
    }

    /// The stored VNC password if one exists (no side effects), for building the viewer URL.
    pub fn vnc_password(&self) -> Option<String> {
        read_trimmed(&self.vnc_password_file())
            .ok()
            .filter(|p| !p.is_empty())
    }

    fn vnc_password_file(&self) -> PathBuf {
        self.dir.join("vnc-pass")
    }
}

const IMAGE_FILES: [&str; 7] = [
    ".qcow2",
    ".vars.fd",
    ".json",
    ".snapshot.qcow2",
    ".snapshot.vars.fd",
    ".snapshot.state",
    ".snapshot.state.machine",
];

/// Held while a VM claims its slot and name, so parallel creates get different ones.
/// Released when the returned file is dropped.
pub fn creation_lock() -> Result<std::fs::File> {
    lock(&instances_dir().join(".lock"), None)
}

/// Held while one image is built, downloaded or snapshotted, since those write its files.
/// A second one of the same image waits; other images proceed in parallel. Not reentrant:
/// take it once per command.
pub fn image_lock(image: &Image) -> Result<std::fs::File> {
    lock(
        &image_lock_path(image),
        Some(&format!(
            "waiting for another build or download of {image} to finish"
        )),
    )
}

pub(crate) fn image_lock_path(image: &Image) -> PathBuf {
    images_dir().join(format!(".{image}.lock"))
}

/// `image`'s lock if it's free right now, else None (a build, pull or snapshot holds it).
/// Never blocks. Used by `clean` to tell a crashed build's leftovers from a live build.
pub fn try_image_lock(image: &Image) -> Option<std::fs::File> {
    try_lock(&image_lock_path(image))
}

fn instance_lock_path(name: &str) -> PathBuf {
    home().join("locks").join(format!("{name}.lock"))
}

/// Acquire a lock within a shared operation deadline. A busy lock times out without taking it.
pub(crate) fn lock_until(
    path: &Path,
    deadline: std::time::Instant,
) -> Result<Option<std::fs::File>> {
    use std::os::fd::AsRawFd;
    use std::time::{Duration, Instant};
    const LOCK_EX: i32 = 2;
    const LOCK_NB: i32 = 4;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let f = std::fs::File::create(path)?;
    loop {
        // SAFETY: flock(2) on a descriptor we own; never wait in the kernel.
        if unsafe { flock(f.as_raw_fd(), LOCK_EX | LOCK_NB) } == 0 {
            return Ok(Some(f));
        }
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::WouldBlock {
            return Err(error.into());
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(None);
        }
        std::thread::sleep(remaining.min(Duration::from_millis(25)));
    }
}

/// Wait up to `limit` until no other process has a lock on the file at `path`. Whether it came
/// to that; true too where the file system has no locks.
pub(crate) fn wait_unlocked(path: &Path, limit: std::time::Duration) -> Result<bool> {
    use std::os::fd::AsRawFd;
    const LOCK_EX: i32 = 2;
    const LOCK_NB: i32 = 4;
    let f = std::fs::File::open(path).with_context(|| format!("open {}", path.display()))?;
    let deadline = std::time::Instant::now() + limit;
    // SAFETY: flock(2) on a descriptor we own; closing it gives the lock back.
    while unsafe { flock(f.as_raw_fd(), LOCK_EX | LOCK_NB) } != 0 {
        if std::io::Error::last_os_error().kind() != std::io::ErrorKind::WouldBlock {
            return Ok(true);
        }
        if std::time::Instant::now() > deadline {
            return Ok(false);
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    Ok(true)
}

/// The lock at `path` if it's free right now, else None. Never blocks.
pub fn try_lock(path: &Path) -> Option<std::fs::File> {
    use std::os::fd::AsRawFd;
    const LOCK_EX: i32 = 2;
    const LOCK_NB: i32 = 4;
    std::fs::create_dir_all(path.parent()?).ok()?;
    let f = std::fs::File::create(path).ok()?;
    // SAFETY: flock(2) on a descriptor we own.
    (unsafe { flock(f.as_raw_fd(), LOCK_EX | LOCK_NB) } == 0).then_some(f)
}

/// Whether the lock at `path` is free, for tests: a process another test is just starting holds
/// a copy of every open lock from its fork to its exec, so a freed one can look taken briefly.
#[cfg(test)]
pub(crate) fn freed(path: &Path) -> bool {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    lock_until(path, deadline).unwrap().is_some()
}

pub(crate) fn lock(path: &Path, waiting: Option<&str>) -> Result<std::fs::File> {
    use std::os::fd::AsRawFd;
    const LOCK_EX: i32 = 2;
    const LOCK_NB: i32 = 4;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let f = std::fs::File::create(path)?;
    // SAFETY: flock(2) on a descriptor we own.
    if unsafe { flock(f.as_raw_fd(), LOCK_EX | LOCK_NB) } != 0 {
        if let Some(msg) = waiting {
            crate::log!("{msg}");
        }
        // SAFETY: as above.
        if unsafe { flock(f.as_raw_fd(), LOCK_EX) } != 0 {
            bail!(
                "lock {}: {}",
                path.display(),
                std::io::Error::last_os_error()
            );
        }
    }
    Ok(f)
}

/// Rename images from before their names carried the full version, and repoint their clones:
/// `ubuntu.qcow2` → `ubuntu-24.04.qcow2`, and `windows.qcow2` or `windows-11.qcow2` →
/// `windows-11-<release>.qcow2`. The release comes from the image's recorded info. Skipped
/// while such a clone is running (its disk is locked); a later start retries. Clones are
/// repointed before the image is renamed, so a failed repoint leaves the old image in place
/// and the next start finishes the job.
pub fn migrate_legacy_images() -> Result<()> {
    for stem in ["ubuntu", "windows", "windows-11"] {
        let os: Os = stem.split('-').next().unwrap_or(stem).parse()?;
        let old = |suffix: &str| images_dir().join(format!("{stem}{suffix}"));
        if !old(".qcow2").is_file() {
            continue;
        }
        let version = std::fs::read(old(".json"))
            .ok()
            .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
            .and_then(|v| v["version_id"].as_str().map(str::to_ascii_lowercase));
        let Some(version) = version else { continue };
        let image = Image::new(os, Some(&version))?;
        if image.exists() {
            continue;
        }
        // Clones name their image in an `image` file; the oldest ones only have `os`.
        let clones: Vec<Instance> = std::fs::read_dir(instances_dir())
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| match read_trimmed(&e.path().join("image")) {
                Ok(name) => name == stem,
                Err(_) => read_trimmed(&e.path().join("os")).is_ok_and(|o| o == stem),
            })
            .filter_map(|e| Instance::load(&e.file_name().to_string_lossy()).ok())
            .collect();
        if clones.iter().any(|i| i.running()) {
            continue;
        }
        // `rebase -u` only rewrites the header, so it accepts a base renamed into place below.
        for inst in clones {
            let base = if inst.on_snapshot_base() {
                image.snapshot_disk()
            } else {
                image.disk()
            };
            let base = format!(
                "../../images/{}",
                base.file_name().unwrap().to_string_lossy()
            );
            let st = std::process::Command::new("qemu-img")
                .args(["rebase", "-u", "-F", "qcow2", "-b", &base])
                .arg(crate::layers::lowest(&inst)?)
                .status()
                .context("run qemu-img")?;
            if !st.success() {
                bail!("repointing {} at {image} failed", inst.name);
            }
            std::fs::write(inst.dir.join("image"), image.to_string())?;
        }
        for suffix in IMAGE_FILES {
            if old(suffix).exists() {
                std::fs::rename(old(suffix), image.file(suffix))?;
            }
        }
        crate::log!("renamed the {stem} image to {image}");
    }
    Ok(())
}

unsafe extern "C" {
    #[link_name = "kill"]
    fn libc_kill(pid: i32, sig: i32) -> i32;
    fn getuid() -> u32;
    fn flock(fd: i32, op: i32) -> i32;
    fn localtime_r(t: *const i64, out: *mut Tm) -> *mut Tm;
}

/// Leading fields of libc `struct tm`; the buffer is oversized for the rest.
#[repr(C)]
struct Tm {
    sec: i32,
    min: i32,
    hour: i32,
    mday: i32,
    mon: i32,
    year: i32,
    _rest: [u8; 64],
}

fn local_tm() -> Tm {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    let mut tm = Tm {
        sec: 0,
        min: 0,
        hour: 0,
        mday: 0,
        mon: 0,
        year: 0,
        _rest: [0; 64],
    };
    // SAFETY: both pointers are valid for the call; tm is large enough for struct tm.
    unsafe { localtime_r(&now, &mut tm) };
    tm
}

/// Local date as YYYYMMDD, for image tags.
pub fn local_date() -> String {
    let tm = local_tm();
    format!("{}{:02}{:02}", tm.year + 1900, tm.mon + 1, tm.mday)
}

/// Local wall-clock time as HH:MM:SS, for log lines.
pub fn local_hms() -> String {
    let tm = local_tm();
    format!("{:02}:{:02}:{:02}", tm.hour, tm.min, tm.sec)
}

/// Whether process `pid` exists, without asking whose it is. One system call, where
/// `Instance::running` also reads its command line: for waiting on a pid `Instance::pid` just vouched for.
pub fn pid_alive(pid: i32) -> bool {
    // SAFETY: signal 0 only checks that the process exists.
    unsafe { libc_kill(pid, 0) == 0 }
}

/// `pid_alive`, but also true for a process this user may not signal.
pub fn pid_exists(pid: i32) -> bool {
    const ESRCH: i32 = 3;
    pid_alive(pid) || std::io::Error::last_os_error().raw_os_error() != Some(ESRCH)
}

pub fn kill(pid: i32, sig: i32) {
    // SAFETY: plain kill(2) on a pid we own.
    unsafe { libc_kill(pid, sig) };
}

pub fn read_trimmed(p: &Path) -> Result<String> {
    Ok(std::fs::read_to_string(p)
        .with_context(|| format!("read {}", p.display()))?
        .trim()
        .to_string())
}

/// FNV-1a (64-bit) over `bytes`: a fixed, process-independent hash for the QMP socket name.
fn fnv1a(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// `/tmp/agentpc-<uid>`, kept 0700. It's short enough for macOS's 104-byte socket paths. A
/// pre-existing path that is a symlink, owned by someone else, or group/world-writable could
/// let another user hijack the QMP socket, so we fall back to `$AGENTPC_HOME/run` rather than
/// trust it.
pub(crate) fn runtime_dir() -> PathBuf {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
    // SAFETY: getuid(2) has no preconditions.
    let uid = unsafe { getuid() };
    let dir = PathBuf::from(format!("/tmp/agentpc-{uid}"));
    let _ = std::fs::DirBuilder::new().mode(0o700).create(&dir);
    let trusted = std::fs::symlink_metadata(&dir)
        .is_ok_and(|m| m.is_dir() && m.uid() == uid && m.mode() & 0o022 == 0);
    if trusted {
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
        return dir;
    }
    let fallback = home().join("run");
    let _ = std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&fallback);
    fallback
}

/// Write `contents` to `path` with 0600 permissions (owner-only), for the VNC password.
pub(crate) fn write_private(path: &Path, contents: &str) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
        .with_context(|| format!("write {}", path.display()))?;
    f.write_all(contents.as_bytes())?;
    Ok(())
}

/// True if no program has `port` on this Mac (used to skip busy slots).
fn port_free(port: u16) -> bool {
    require_port_free(port).is_ok()
}

/// Fail if another program has `port` on this Mac's 127.0.0.1, where it would answer in a VM's
/// place. A listener on every address doesn't stop one on 127.0.0.1 alone, so a connection is
/// tried too. (Nothing is opened on other addresses: the macOS firewall would ask the user.)
pub fn require_port_free(port: u16) -> Result<()> {
    use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
    let local = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let taken = TcpStream::connect_timeout(&local, std::time::Duration::from_millis(500)).is_ok()
        || TcpListener::bind(local).is_err();
    if taken {
        bail!(
            "port {port} is in use by another program (sudo lsof -nP -iTCP:{port} names it); end \
             it, or make a new VM, which gets other ports"
        );
    }
    Ok(())
}

/// Free space in bytes on the volume holding `path`. `None` if it can't be read.
pub fn free_disk_bytes(path: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut fs = std::mem::MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: `path` ends in NUL and `fs` is as big as statfs(2) writes, which it does on success.
    let fs = unsafe {
        if libc::statfs(path.as_ptr(), fs.as_mut_ptr()) != 0 {
            return None;
        }
        fs.assume_init()
    };
    Some(free_bytes(&fs))
}

/// What this user may still take, as `df` says it.
fn free_bytes(fs: &libc::statfs) -> u64 {
    // Linux counts in f_frsize; its f_bsize is the best size for a transfer, on ZFS 256 times that.
    #[cfg(target_os = "linux")]
    let unit = fs.f_frsize;
    #[cfg(not(target_os = "linux"))]
    let unit = fs.f_bsize;
    #[allow(clippy::unnecessary_cast)]
    (fs.f_bavail as u64).saturating_mul(unit as u64)
}

/// Total physical RAM in bytes (`sysctl hw.memsize`, or `/proc/meminfo` on Linux). `None` if it
/// can't be read.
pub fn host_mem_bytes() -> Option<u64> {
    if !crate::host::MACOS {
        return crate::host::meminfo_total(&std::fs::read_to_string("/proc/meminfo").ok()?);
    }
    let out = std::process::Command::new("sysctl")
        .args(["-n", "hw.memsize"])
        .output()
        .ok()?;
    String::from_utf8_lossy(&out.stdout).trim().parse().ok()
}

/// The Mac's IANA time zone (e.g. `Asia/Kathmandu`), from `/etc/localtime`'s target.
pub fn mac_timezone() -> Option<String> {
    let target = std::fs::read_link("/etc/localtime").ok()?;
    let s = target.to_string_lossy();
    s.split_once("zoneinfo/").map(|(_, tz)| tz.to_string())
}

#[cfg(test)]
mod tests {
    fn fixture(label: &str) -> std::path::PathBuf {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path =
            std::env::temp_dir().join(format!("agentpc-{label}-{}-{unique}", std::process::id()));
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn free_space_is_what_df_says() {
        let dir = std::env::temp_dir();
        let out = std::process::Command::new("df")
            .args(["-Pk", dir.to_str().unwrap()])
            .output()
            .unwrap();
        let out = String::from_utf8_lossy(&out.stdout);
        let df = out.lines().nth(1).unwrap().split_whitespace().nth(3);
        let df = df.unwrap().parse::<u64>().unwrap() * 1024;
        let ours = super::free_disk_bytes(&dir).unwrap();
        // Others write meanwhile.
        assert!(ours.abs_diff(df) < (df / 10).max(1 << 30), "{ours} {df}");
        assert_eq!(super::free_disk_bytes(&dir.join("agentpc-no-dir")), None);
    }

    /// ZFS: blocks of 512 bytes, best written 128 KiB at a time.
    #[test]
    #[cfg(target_os = "linux")]
    fn free_space_is_counted_in_blocks_not_transfers() {
        // SAFETY: plain numbers, for which zero is a value.
        let mut fs: libc::statfs = unsafe { std::mem::zeroed() };
        (fs.f_bavail, fs.f_bsize, fs.f_frsize) = (2048, 128 << 10, 512);
        assert_eq!(super::free_bytes(&fs), 1 << 20);
    }

    #[test]
    fn a_port_another_program_has_is_refused() {
        use std::net::TcpListener;
        for addr in ["127.0.0.1:0", "0.0.0.0:0"] {
            let l = TcpListener::bind(addr).unwrap();
            let port = l.local_addr().unwrap().port();
            let e = super::require_port_free(port).unwrap_err().to_string();
            assert!(e.contains(&format!("port {port} is in use")), "{e}");
            assert!(!super::port_free(port));
            drop(l);
            // A process another test is just starting can still hold a copy of the socket.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while !super::port_free(port) {
                assert!(
                    std::time::Instant::now() < deadline,
                    "port {port} stays taken"
                );
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
    }

    #[test]
    fn waits_for_a_file_that_another_holder_has_locked() {
        use std::time::Duration;
        let path = std::env::temp_dir().join(format!("agentpc-held-{}", std::process::id()));
        let held = super::try_lock(&path).unwrap();
        assert!(!super::wait_unlocked(&path, Duration::from_millis(150)).unwrap());
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            drop(held);
        });
        assert!(super::wait_unlocked(&path, Duration::from_secs(10)).unwrap());
        release.join().unwrap();
        // It keeps no lock of its own.
        assert!(super::freed(&path));
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn creation_holds_instance_lock_before_publishing_metadata() {
        use std::sync::mpsc;
        use std::time::Duration;
        let root = fixture("publication-lock");
        let path = root.join("vm.lock");
        let dir = root.join("vm");
        let guard = super::lock(&path, None).unwrap();
        let (ready, received) = mpsc::channel();
        let (release, wait) = mpsc::channel();
        let thread_path = path.clone();
        let thread_dir = dir.clone();
        let worker = std::thread::spawn(move || {
            let image: super::Image = "ubuntu".parse().unwrap();
            let (inst, _guard) =
                super::Instance::create_at_locked("vm", &image, 1, thread_dir, &thread_path)
                    .unwrap();
            ready.send(inst.dir.clone()).unwrap();
            let _ = wait.recv_timeout(Duration::from_secs(2));
        });
        assert!(received.recv_timeout(Duration::from_millis(30)).is_err());
        assert!(
            !dir.exists(),
            "metadata must not be published before acquiring the VM lock"
        );
        drop(guard);
        let published = received.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(published.join("image").is_file() && published.join("slot").is_file());
        assert!(
            super::try_lock(&path).is_none(),
            "the creator must retain the guard through initialization"
        );
        release.send(()).unwrap();
        worker.join().unwrap();
        assert!(super::freed(&path));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn lifecycle_wait_rejects_an_instance_deleted_while_waiting() {
        use std::time::Duration;
        let root = fixture("deleted-waiter");
        let path = root.join("vm.lock");
        let image: super::Image = "ubuntu".parse().unwrap();
        let inst = super::Instance::create_at("vm", &image, 1, root.join("vm")).unwrap();
        let dir = inst.dir.clone();
        let guard = super::lock(&path, None).unwrap();
        let worker = std::thread::spawn(move || inst.lock_at(&path));
        std::thread::sleep(Duration::from_millis(10));
        std::fs::remove_dir_all(&dir).unwrap();
        drop(guard);
        assert!(
            worker
                .join()
                .unwrap()
                .unwrap_err()
                .to_string()
                .contains("was deleted")
        );
        assert!(!dir.exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn lock_wait_has_an_absolute_deadline() {
        use std::time::{Duration, Instant};
        let root = fixture("lock-deadline");
        let path = root.join("vm.lock");
        let guard = super::lock(&path, None).unwrap();
        let started = Instant::now();
        assert!(
            super::lock_until(&path, started + Duration::from_millis(30))
                .unwrap()
                .is_none()
        );
        assert!(started.elapsed() < Duration::from_secs(1));
        drop(guard);
        assert!(
            super::lock_until(&path, Instant::now() + Duration::from_secs(1))
                .unwrap()
                .is_some()
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn instance_names_are_never_paths() {
        for bad in [
            "",
            "/etc",
            "/Users/x/Downloads/thing",
            "../images",
            "a/b",
            ".hidden",
            "..",
        ] {
            let err = super::Instance::load(bad).unwrap_err().to_string();
            assert!(err.starts_with("no instance"), "{bad}: {err}");
        }
    }

    use super::{Image, Os, fnv1a, slot_host_ports};

    #[test]
    fn fnv1a_matches_known_vectors() {
        // Canonical FNV-1a 64-bit test vectors.
        assert_eq!(fnv1a(b""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(fnv1a(b"a"), 0xaf63_dc4c_8601_ec8c);
    }

    #[test]
    fn slot_ports_dont_overlap_across_slots() {
        // No port a slot uses may collide with any port another slot uses (1..=50).
        let mut seen = std::collections::HashSet::new();
        for s in 1..=50 {
            for p in slot_host_ports(s) {
                assert!(seen.insert(p), "port {p} reused");
                // Where the system starts picking ports for outgoing connections.
                let outgoing = if cfg!(target_os = "macos") {
                    49152
                } else {
                    32768
                };
                assert!(
                    p < outgoing,
                    "port {p} can be taken by any local connection"
                );
            }
        }
    }

    #[test]
    fn checks_vm_sizes() {
        use super::Instance;
        assert!(Instance::check_size(None, None).is_ok());
        assert!(Instance::check_size(Some(2), Some(16)).is_ok());
        assert!(Instance::check_size(Some(1), None).is_err());
        assert!(Instance::check_size(Some(65), None).is_err());
        assert!(Instance::check_size(None, Some(0)).is_err());
        assert!(Instance::check_size(None, Some(17)).is_err());
    }

    #[test]
    fn snapshot_files_include_the_machine_sidecar() {
        let i: Image = "ubuntu".parse().unwrap();
        let names: Vec<String> = i
            .snapshot_files()
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            names,
            [
                "ubuntu-24.04.snapshot.state.mapped",
                "ubuntu-24.04.snapshot.state.ram",
                "ubuntu-24.04.snapshot.state.device",
                "ubuntu-24.04.snapshot.state.mapped.tmp",
                "ubuntu-24.04.snapshot.state.ram.tmp",
                "ubuntu-24.04.snapshot.state.device.tmp",
                "ubuntu-24.04.snapshot.qcow2",
                "ubuntu-24.04.snapshot.vars.fd",
                "ubuntu-24.04.snapshot.state",
                "ubuntu-24.04.snapshot.state.machine",
            ]
        );
    }

    #[test]
    fn knows_its_own_processes() {
        use super::Instance;
        let image: Image = "macos-26".parse().unwrap();
        let inst = Instance {
            name: "a".into(),
            os: image.os,
            image,
            slot: 1,
            dir: "/h/instances/a".into(),
        };
        let ours = |cmd: &str| inst.is_our_command(cmd);
        assert!(ours("/h/lib/agentpc-vz-1 __vz-run /h/instances/a/"));
        assert!(ours(
            "/h/lib/agentpc-vz-1 __vz-install /h/instances/a/ /h/cache/x.ipsw 80"
        ));
        assert!(ours(
            "qemu-system-aarch64 -drive file=/h/instances/a/disk.qcow2"
        ));
        assert!(!ours(
            "/h/lib/agentpc-vz-1 __vz-install /h/instances/ab/ x 80"
        ));
        assert!(ours("/usr/bin/agentpc __ct-run /h/instances/a/"));
        assert!(!ours("/usr/bin/agentpc __ct-run /h/instances/ab/"));
        assert!(!ours("vim /h/instances/a/qemu.log"));
        assert!(!ours(""));
    }

    #[test]
    fn macos_disks_are_raw_images_on_a_mac_only() {
        let name = |p: std::path::PathBuf| p.file_name().unwrap().to_string_lossy().into_owned();
        let ext = if crate::host::MACOS { "img" } else { "qcow2" };
        let i: Image = "macos-26".parse().unwrap();
        assert_eq!(name(i.disk()), format!("macos-26.{ext}"));
        assert_eq!(name(i.snapshot_disk()), format!("macos-26.snapshot.{ext}"));
        assert_eq!(name(i.identity()), "macos-26.identity");
        assert_eq!(Os::Macos.disk_name(), format!("disk.{ext}"));
        assert_eq!(Os::Ubuntu.disk_name(), "disk.qcow2");
    }

    #[test]
    fn parses_image_names() {
        let i: Image = "ubuntu".parse().unwrap();
        assert_eq!((i.os, i.to_string()), (Os::Ubuntu, "ubuntu-24.04".into()));
        let i: Image = "windows-11-23h2".parse().unwrap();
        assert_eq!((i.os, i.version.as_str()), (Os::Windows, "11-23h2"));
        for bare in ["windows", "windows-11"] {
            assert_eq!(
                bare.parse::<Image>().unwrap().to_string(),
                "windows-11-25h2"
            );
        }
        assert_eq!(
            "Ubuntu-22.04".parse::<Image>().err().map(|e| e.to_string()),
            Some("unknown os 'Ubuntu' (windows|ubuntu|arch|macos)".into())
        );
        assert!("ubuntu-../x".parse::<Image>().is_err());
        let i: Image = "macos".parse().unwrap();
        assert_eq!((i.os, i.pinned(), i.x86_apps()), (Os::Macos, false, false));
        assert_eq!("macos-26".parse::<Image>().unwrap().to_string(), "macos-26");
        for bad in [
            "macos-13",
            "macos-26.1",
            "macos-tahoe",
            "macos-",
            "macos-x86apps",
        ] {
            assert!(bad.parse::<Image>().is_err(), "{bad}");
        }

        let i: Image = "ubuntu-x86apps".parse().unwrap();
        assert_eq!(i.to_string(), "ubuntu-24.04-x86apps");
        assert!(i.x86_apps());
        assert_eq!(i.release(), "24.04");
        let i: Image = "ubuntu-22.04-x86apps".parse().unwrap();
        assert_eq!((i.x86_apps(), i.release()), (true, "22.04"));
        let i: Image = "ubuntu-22.04".parse().unwrap();
        assert_eq!((i.x86_apps(), i.release()), (false, "22.04"));
        assert!("windows-x86apps".parse::<Image>().is_err());
        assert!("ubuntu-26.04-x86apps".parse::<Image>().is_err());
        assert!("ubuntu-22.04-x86apps".parse::<Image>().is_ok());

        let i: Image = "ubuntu-t3os".parse().unwrap();
        assert_eq!(i.to_string(), "ubuntu-26.04-t3os");
        assert_eq!((i.t3os(), i.x86_apps()), (true, false));
        assert_eq!((i.release(), i.default_size()), ("26.04", (8, 4)));
        assert_eq!("ubuntu-26.04-t3os".parse::<Image>().unwrap(), i);
        assert_eq!("t3os".parse::<Image>().unwrap(), i);
        let i: Image = "t3os-20261225".parse().unwrap();
        assert_eq!(i.to_string(), "ubuntu-26.04-t3os-20261225");
        assert!(i.t3os() && i.pinned());
        assert_eq!(i.rolling().to_string(), "ubuntu-26.04-t3os");
        let i: Image = "ubuntu-26.04".parse().unwrap();
        assert_eq!((i.t3os(), i.default_size()), (false, (4, 4)));
        for bad in [
            "ubuntu-24.04-t3os",
            "t3os-26.04",
            "ubuntu-26.04-t3os-x86apps",
            "ubuntu-24.04-x86apps-t3os",
            "windows-t3os",
            "arch-t3os",
            "macos-t3os",
        ] {
            assert!(bad.parse::<Image>().is_err(), "{bad}");
        }
        assert!("windows-11-25h2-x86apps".parse::<Image>().is_err());
        let i: Image = "ubuntu-24.04-x86apps-20260930".parse().unwrap();
        assert_eq!((i.x86_apps(), i.release()), (true, "24.04"));

        let i: Image = "arch".parse().unwrap();
        assert_eq!((i.os, i.to_string()), (Os::Arch, "arch-rolling".into()));
        assert_eq!("arch-rolling".parse::<Image>().unwrap(), i);
        assert!(!i.x86_apps());
        let i: Image = "arch-x86apps".parse().unwrap();
        assert_eq!(i.to_string(), "arch-rolling-x86apps");
        assert_eq!((i.x86_apps(), i.release()), (true, "rolling"));
        assert_eq!("arch-rolling-x86apps".parse::<Image>().unwrap(), i);
        let i: Image = "arch-rolling-x86apps-20261001".parse().unwrap();
        assert_eq!((i.x86_apps(), i.release()), (true, "rolling"));
        assert!(i.pinned());
        assert!(!super::is_pinned("rolling-x86apps"));
        assert!(!super::is_pinned("rolling"));
        assert!(!super::is_pinned("24.04"));
        assert!(!super::is_pinned("11-25h2"));
        assert!(super::is_pinned("24.04-20260930"));
        assert!(!"arch-x86apps".parse::<Image>().unwrap().pinned());
        // `<os>-x86apps-YYYYMMDD` means the default release's, on both Linux OSes.
        assert_eq!(
            "arch-x86apps-20261001"
                .parse::<Image>()
                .unwrap()
                .to_string(),
            "arch-rolling-x86apps-20261001"
        );
        let i: Image = "ubuntu-x86apps-20260930".parse().unwrap();
        assert_eq!(i.to_string(), "ubuntu-24.04-x86apps-20260930");
        assert!(i.pinned() && i.x86_apps());
        assert!("ubuntu-24.04-20260930".parse::<Image>().unwrap().pinned());
        assert!(!"ubuntu-24.04-x86apps".parse::<Image>().unwrap().pinned());
        assert!("windows-x86apps-20260930".parse::<Image>().is_err());
        assert!("arch-rolling-x86apps-2026".parse::<Image>().is_err());
        assert!("arch-x86apps-rolling".parse::<Image>().is_err());
        assert!("arch-2024".parse::<Image>().is_err());
        assert!("arch-latest".parse::<Image>().is_err());
        assert_eq!(
            "arch-rolling-20260930".parse::<Image>().unwrap().version,
            "rolling-20260930"
        );
        assert!("arch-rolling-2026".parse::<Image>().is_err());
    }
}
