//! Images: install an OS once into a build VM (`_build-<image>`, in a free slot), freeze its disk
//! as a read-only image that `create` clones, and capture its RAM snapshot.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};

use crate::host::Arch;
use crate::instance::{Image, Instance, Os, cache_dir, home, images_dir, instances_dir, ssh_key};
use crate::ops::{run, ssh, wait_ready};
use crate::{log, qemu};

// Guest assets ship inside the binary: an installed agentpc has no repo next to it.
const UBUNTU_USER_DATA: &str = include_str!("../guests/ubuntu/user-data");

/// What an x86_64 Ubuntu guest has instead of what the ARM64 one does, in the first-boot setup
/// (the cua-driver build and the checksums of its two programs) and in `prepare.sh`. The files
/// themselves stay ARM64's, so a change for x86_64 doesn't make every ARM64 image out of date.
const UBUNTU_X86_64: &[(&str, &str)] = &[
    ("aarch64-unknown-linux-gnu", "x86_64-unknown-linux-gnu"),
    (
        "b9d31159bc1358c7069173cea0e025e8b3b3febad50cfce8059548a943e87187",
        "af20e087a4aa538de4165b40924882a1134f28f10aaa1e7106e45ce3ca73145d",
    ),
    (
        "f9f9e0db8cb12ce631bb6b74deec0ece7823bb4e3ff31d48b493e9c4b590c2b9",
        "ed8933760b3bb9e5554e2509bda0ffb9296eba19c5403cbe244a3dc2d5ea45d2",
    ),
];
const UBUNTU_X86_64_PREPARE: &[(&str, &str)] = &[("[arch=arm64 ", "[arch=amd64 ")];

/// The same for the Arch build, which installs Arch Linux itself instead of Arch Linux ARM. Its
/// root filesystem is a bare one, in a folder of the tarball: no kernel, no mirror chosen and no
/// network set up.
const ARCH_X86_64_BUILD: &[(&str, &str)] = &[
    ("Arch Linux ARM", "Arch Linux"),
    // Pierre Schmitz, who signs Arch's releases (archlinux.org/download).
    (
        "68B3537F39A313B3E574D06777193F152BDBE6A6",
        "3E80CA1A8B89F69CBA57D98A76A5EF9054449A5C",
    ),
    (ARM64_ARCH_TARBALL, X86_64_ARCH_TARBALL),
    (
        "http://os.archlinuxarm.org/os/",
        "https://geo.mirror.pkgbuild.com/iso/latest/",
    ),
    (
        r#"bsdtar -xpf "$tarball" -C "$root""#,
        r#"bsdtar -xpf "$tarball" -C "$root" --strip-components 1"#,
    ),
    (
        "pacman-key --populate archlinuxarm\n",
        r#"pacman-key --populate archlinux
printf 'Server = https://%s.mirror.pkgbuild.com/$repo/os/$arch\n' geo fastly > /etc/pacman.d/mirrorlist
printf '[Match]\nName=en*\n\n[Network]\nDHCP=yes\n' > /etc/systemd/network/20-wired.network
# Without an id, the first boot stops to ask for settings.
systemd-machine-id-setup
"#,
    ),
    (
        "--needed xorg-server ",
        "--needed base linux mkinitcpio xorg-server ",
    ),
    ("/Image", "/vmlinuz-linux"),
    ("ttyAMA0", "ttyS0"),
    // arch-chroot holds the file while it runs.
    (
        r#"rm "$root/root/setup.sh""#,
        r#"rm "$root/root/setup.sh"
ln -sf /run/systemd/resolve/stub-resolv.conf "$root/etc/resolv.conf""#,
    ),
];

/// `text` with each pair's first string replaced by its second, on x86_64.
fn for_arch(arch: Arch, text: &str, x86_64: &[(&str, &str)]) -> String {
    match arch {
        Arch::Arm64 => text.into(),
        Arch::X86_64 => x86_64
            .iter()
            .fold(text.into(), |t: String, (from, to)| t.replace(from, to)),
    }
}

fn ubuntu_user_data(arch: Arch) -> String {
    for_arch(arch, UBUNTU_USER_DATA, UBUNTU_X86_64)
}

fn arch_build(arch: Arch) -> String {
    // Both install the same cua-driver.
    let text = for_arch(arch, ARCH_BUILD, UBUNTU_X86_64);
    for_arch(arch, &text, ARCH_X86_64_BUILD)
}

fn ubuntu_prepare(arch: Arch) -> String {
    for_arch(arch, UBUNTU_PREPARE, UBUNTU_X86_64_PREPARE)
}

/// What an x86_64 Windows guest has instead: the answer file names the processor type of each
/// component it configures.
const WINDOWS_X86_64: &[(&str, &str)] = &[(
    "processorArchitecture=\"arm64\"",
    "processorArchitecture=\"amd64\"",
)];
/// The same for `setup.ps1`, the first-logon script: cua-driver's x86_64 build.
const WINDOWS_X86_64_SETUP: &[(&str, &str)] = &[
    ("windows-arm64.zip", "windows-x86_64.zip"),
    (
        "11b5e28784400d9dc67089ad9ba9ed7a3469aa11718d1f987444d2be4e8dce51",
        "daf0feed1fa4e9ecca501b7094c9df04f8c1c061febf4834823a07403b19ec91",
    ),
    (
        "d3a0f61c0f72df5e6747b9e6d7c7552bb4f69694556fa6a8f9c6ed3e14c26745",
        "8ad5ab11f46ae98314b0f456fb15039c74c5b4ca4a48637bd777a190a8ab7f11",
    ),
    (
        "6052af93212ce0bff88bf3fa882a1dcdc232b9c45e5afec3e92199dc43c74fe0",
        "0632f838f3b51e828f15b310599326ba62b730c19c0f89c2f27b1c4fc4022fb8",
    ),
];

/// What a macOS guest on an x86_64 computer has instead in `setup.sh`: QEMU's name for it, SIP
/// turned off by the boot loader, which csrutil can call a custom configuration, and cua-driver's
/// x86_64 build.
const MACOS_X86_64: &[(&str, &str)] = &[
    ("sysctl -n hw.model", "sysctl -n kern.hv_vmm_present"),
    ("VirtualMac*)", "1)"),
    (
        r#"*"status: disabled"*)"#,
        r#"*"status: disabled"* | *"Filesystem Protections: disabled"*)"#,
    ),
    ("darwin-arm64", "darwin-x86_64"),
    (
        "48bb0dc46477455691a75ecea442ea2b9fb6b65151c93b8aad7ce194b64a8818",
        "ba2cd2959b79e38bc929cbfffb5858abc5dac0e621abc43f7bdfbe329fba2c93",
    ),
];

pub(crate) fn macos_setup(arch: Arch) -> String {
    for_arch(arch, crate::macos::SETUP, MACOS_X86_64)
}

fn windows_answers(arch: Arch) -> String {
    for_arch(arch, WIN_AUTOUNATTEND, WINDOWS_X86_64)
}

/// The files that go to C:\OEM and run at the first logon.
fn windows_oem(arch: Arch) -> [(&'static str, String); 2] {
    [
        ("install.bat", WIN_INSTALL.into()),
        ("setup.ps1", for_arch(arch, WIN_SETUP, WINDOWS_X86_64_SETUP)),
    ]
}

/// A Windows ISO with the checksum and size dockur/windows(-arm) records for it. The checksum is what makes a third-party mirror safe to use: a tampered file is rejected.
pub(crate) struct WinIso {
    pub version: &'static str,
    pub what: &'static str,
    /// Tried in order; the same file on each.
    urls: &'static [&'static str],
    sha256: &'static str,
    pub size: u64,
}

/// The Windows versions `image build` can download for ARM64 (en-us; others need --iso). Microsoft
/// only serves its current ARM64 ISOs, so older releases come from archive mirrors. Left out:
/// Microsoft's evaluation ISOs (they install already expired and shut down every hour),
/// Windows 10 (its ARM64 build hangs at boot on Apple Silicon) and LTSC (the answer file's
/// generic Pro key doesn't install it).
const ARM64_WINDOWS_ISOS: &[WinIso] = &[
    WinIso {
        version: "11-25h2",
        what: "Windows 11 25H2 (Home/Pro)",
        urls: &[
            "https://software-static.download.prss.microsoft.com/dbazure/888969d5-f34g-4e03-ac9d-1f9786c66749/26200.6584.250915-1905.25h2_ge_release_svc_refresh_CLIENT_CONSUMER_a64fre_en-us.iso",
        ],
        sha256: "32cde0071ed8086b29bb6c8c3bf17ba9e3cdf43200537434a811a9b6cc2711a1",
        size: 7_299_147_776,
    },
    WinIso {
        version: "11-24h2",
        what: "Windows 11 24H2 (Home/Pro)",
        urls: &[
            "https://archive.org/download/Windows11_24H2_Arm64_ISO/Win11_24H2_English_Arm64.iso",
        ],
        sha256: "57d1dfb2c6690a99fe99226540333c6c97d3fd2b557a50dfe3d68c3f675ef2b0",
        size: 5_460_387_840,
    },
    WinIso {
        version: "11-23h2",
        what: "Windows 11 23H2 (Home/Pro)",
        urls: &["https://dl.bobpony.com/windows/11/en-us_windows_11_23h2_arm64.iso"],
        sha256: "bde2bcefe470bd19eb6cb810f38478dbd6809f04bac20c26ff27d4c9b864f662",
        size: 6_755_211_264,
    },
];

/// The same for x86_64: only what Microsoft serves itself.
const X86_64_WINDOWS_ISOS: &[WinIso] = &[WinIso {
    version: "11-25h2",
    what: "Windows 11 25H2 (Home/Pro)",
    urls: &[
        "https://software-static.download.prss.microsoft.com/dbazure/888969d5-f34g-4e03-ac9d-1f9786c66749/26200.6584.250915-1905.25h2_ge_release_svc_refresh_CLIENT_CONSUMER_x64fre_en-us.iso",
    ],
    sha256: "d141f6030fed50f75e2b03e1eb2e53646c4b21e5386047cb860af5223f102a32",
    size: 7_736_125_440,
}];

/// The Windows versions `image build` can download for processors of type `arch`.
pub(crate) fn windows_isos(arch: Arch) -> &'static [WinIso] {
    match arch {
        Arch::Arm64 => ARM64_WINDOWS_ISOS,
        Arch::X86_64 => X86_64_WINDOWS_ISOS,
    }
}

/// What Microsoft calls the processor type `arch`.
pub(crate) fn windows_arch(arch: Arch) -> &'static str {
    match arch {
        Arch::Arm64 => "ARM64",
        Arch::X86_64 => "x64",
    }
}

const UBUNTU_PREPARE: &str = include_str!("../guests/ubuntu/prepare.sh");
const ARCH_PREPARE: &str = include_str!("../guests/arch/prepare.sh");
const ARCH_BUILD: &str = include_str!("../guests/arch/build.sh");
const UBUNTU_X86_APPS: &str = include_str!("../guests/ubuntu/x86apps.sh");
const ARCH_X86_APPS: &str = include_str!("../guests/arch/x86apps.sh");
const UBUNTU_T3OS: &str = include_str!("../guests/ubuntu/t3os.sh");
const FEX_PATCH: &str = include_str!("../guests/ubuntu/fex.patch");
const WIN_FILL: &str = include_str!("../guests/windows/fill.cmd");
const WIN_PREPARE: &str = include_str!("../guests/windows/prepare.ps1");
const WIN_NATIVE: &str = include_str!("../guests/windows/native.ps1");
/// Helpers the Linux guest scripts install (`guests/helpers/`), uploaded to
/// /tmp/agentpc-helpers before they run. Kept as files so CI can test them without a VM.
const LINUX_HELPERS: &[(&str, &str)] = &[
    ("agentpc-fex", include_str!("../guests/helpers/agentpc-fex")),
    (
        "fexbash-sudo",
        include_str!("../guests/helpers/fexbash-sudo"),
    ),
    ("fex-unit", include_str!("../guests/helpers/fex-unit")),
    (
        "maintscript-uname",
        include_str!("../guests/helpers/maintscript-uname"),
    ),
    (
        "maintscript-dpkg",
        include_str!("../guests/helpers/maintscript-dpkg"),
    ),
    (
        "agentpc-install-deb",
        include_str!("../guests/helpers/agentpc-install-deb"),
    ),
];
const MACOS_PREPARE: &str = include_str!("../guests/macos/prepare.sh");
const WIN_AUTOUNATTEND: &str = include_str!("../guests/windows/Autounattend.xml");
const WIN_SETUP_COMPLETE: &str = include_str!("../guests/windows/SetupComplete.cmd");
const WIN_INSTALL: &str = include_str!("../guests/windows/oem/install.bat");
const WIN_SETUP: &str = include_str!("../guests/windows/oem/setup.ps1");

pub fn build(image: &Image, iso: Option<PathBuf>) -> Result<()> {
    let _lock = crate::instance::image_lock(image)?;
    build_locked(image, iso)
}

/// Delete this image's half-written temp files (`*.qcow2.tmp`, `*.img.tmp`, `*.state.tmp[.machine]`) left by an
/// aborted build or snapshot. Best-effort: it runs on the failure path.
fn remove_image_tmp(image: &Image) {
    let prefix = format!("{image}.");
    for e in std::fs::read_dir(images_dir())
        .into_iter()
        .flatten()
        .flatten()
    {
        let name = e.file_name().to_string_lossy().into_owned();
        if name.starts_with(&prefix) && (name.ends_with(".tmp") || name.ends_with(".tmp.machine")) {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

/// Owns a hidden build/snapshot VM for the duration of the work. If it's dropped before the
/// artifacts are safely in place — an early `?` or a panic — it kills the VM, deletes its
/// directory, and clears the image's temp partials, so a failed build never leaves a VM
/// running or half-written files behind. Disarm with `keep()` on success. (A hard Ctrl-C
/// still can't run Drop; `agentpc clean` sweeps whatever an interrupt leaves.)
struct BuildGuard {
    inst: Instance,
    /// The image being made, whose temp files a failure clears (an Arch build runs in a
    /// VM of the Ubuntu image).
    image: Image,
    armed: bool,
}

impl BuildGuard {
    fn new(inst: Instance) -> Self {
        let image = inst.image.clone();
        Self::making(inst, image)
    }
    fn making(inst: Instance, image: Image) -> Self {
        Self {
            inst,
            image,
            armed: true,
        }
    }
    fn keep(mut self) {
        self.armed = false;
    }
}

impl Drop for BuildGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        // The VM's logs go with it, and nothing else says why a guest didn't come up.
        for which in ["qemu", "serial"] {
            if let Ok(tail) = crate::ops::read_log(&self.inst, which, 15)
                && !tail.trim().is_empty()
            {
                log!("{}: end of its {which} log:\n{tail}", self.inst.name);
            }
        }
        qemu::quit(&self.inst);
        let _ = std::fs::remove_dir_all(&self.inst.dir);
        remove_image_tmp(&self.image);
    }
}

/// `build`, for a caller already holding the image lock.
pub(crate) fn build_locked(image: &Image, iso: Option<PathBuf>) -> Result<()> {
    check_buildable(image)?;
    crate::setup::check_qemu_version()?;
    let os = image.os;
    if !image.instances()?.is_empty() {
        bail!("VMs of {image} depend on it; rm them first");
    }
    let busy = image.busy_builds();
    if !busy.is_empty() {
        bail!(
            "{image} is in use by a running build ({}); try again when it finishes",
            busy.join(", ")
        );
    }
    // A build is always of today, so it can't stand in for a dated published one.
    if image.pinned() {
        bail!("{}", pinned_build_error(image));
    }
    for d in [home(), cache_dir(), images_dir(), instances_dir()] {
        std::fs::create_dir_all(&d).with_context(|| format!("create {}", d.display()))?;
    }
    crate::instance::secure_home();
    if os.in_vz() {
        crate::vz::require_clones()?;
    } else if os == Os::Macos {
        // Known before the downloads.
        crate::macos_x86::smc_key()?;
        crate::macos_x86::check_host()?;
    }
    ensure_ssh_key()?;
    // An interrupted build's VM goes first: its disk may be the space that is missing.
    let name = format!("_build-{image}");
    if instances_dir().join(&name).is_dir() {
        if let Ok(old) = Instance::load(&name) {
            qemu::stop(&old)?;
        }
        std::fs::remove_dir_all(instances_dir().join(&name))?;
    }
    // Peak use: the build disk plus its flattened copy, then the image plus its snapshot.
    let need_gb = match os {
        Os::Windows => 35,
        // Its download, if there is one, is checked with it (see `macos::restore_image`).
        Os::Macos if os.in_vz() => crate::macos::BUILD_GB,
        Os::Macos => crate::macos_x86::BUILD_GB,
        Os::Ubuntu | Os::Arch if image.x86_apps() => 16,
        Os::Ubuntu if image.t3os() => 40,
        Os::Ubuntu | Os::Arch => 12,
    };
    crate::ops::ensure_free_space(need_gb, &format!("build {image}"))?;

    if os == Os::Arch {
        return build_arch(image, &name);
    }
    let restore = match os {
        Os::Macos if os.in_vz() => {
            // Made first, so a Mac that can't run macOS VMs says so before the download.
            crate::vz::helper()?;
            Some(crate::macos::restore_image(image, iso.clone())?)
        }
        Os::Windows | Os::Ubuntu | Os::Arch | Os::Macos => None,
    };
    let recovery = match os {
        Os::Macos if !os.in_vz() => Some(crate::macos_x86::recovery_disk(image, iso.clone())?),
        _ => None,
    };
    let iso_path = match os {
        Os::Windows => {
            let iso = windows_iso(&image.version, iso)?;
            log!("installing from {}", iso.display());
            Some(iso)
        }
        Os::Ubuntu | Os::Arch | Os::Macos => None,
    };
    let guard = BuildGuard::new(Instance::create_scratch(&name, image)?);
    match (&iso_path, &restore, &recovery) {
        (Some(iso), ..) => build_windows(&guard.inst, iso)?,
        (_, Some((ipsw, release)), _) => crate::macos::build(&guard.inst, ipsw, release)?,
        (.., Some(recovery)) => crate::macos_x86::build(&guard.inst, recovery)?,
        (None, None, None) => build_ubuntu(&guard.inst)?,
    }
    // Bake the defaults into the image too, so the prepare step at snapshot time (after a
    // pull, say) finds them in place instead of redoing slow work like installing Chrome.
    prepare_guest(&guard.inst)?;
    let mut info = guest_info(&guard.inst)?;
    check_desktop_server(image, &info.desktop_server)?;
    if let (Os::Windows, Some(p)) = (os, &iso_path) {
        record_iso(&mut info, p, &image.version)?;
    }
    if let Some((_, release)) = &restore {
        info.base = format!(
            "macOS {} ({}) restore image",
            release.version, release.build
        );
    }
    if recovery.is_some() {
        info.base = "Apple's macOS installer, from Recovery".into();
    }
    info.built = crate::instance::local_date();
    info.base_setup = base_setup_id(image);
    // `prepare_guest` ran on this very disk, so it needs no `bake_base`. Windows still gets one:
    // its installer VM had another display device than its VMs, so the first boot of each would
    // install that. In emulation the extra boot costs more than it could ever save.
    if os == Os::Ubuntu || (os == Os::Windows && crate::host::emulated()) {
        info.container = crate::container::wanted(os);
        info.base_guest_scripts = guest_scripts_id(image);
    }
    crate::hostnet::take_back(&guard.inst)?;
    promote_image(&guard.inst)?;
    // The image disk is written and the build VM removed; snapshot_locked guards its own VM.
    guard.keep();
    write_info(image, &info)?;
    snapshot_locked(image)
}

/// Why `image` (a dated published build) can't be built here.
pub(crate) fn pinned_build_error(image: &Image) -> String {
    format!(
        "pinned builds are download-only: {} image pull {image}",
        crate::setup::cmd_name()
    )
}

/// Capture the image's snapshot: boot the image once, let the desktop
/// settle, then save RAM and the disk as it was at that instant (see `write_snapshot_disk`:
/// normally only its difference from the image's, which has to stay). Clones of it resume in
/// seconds instead of booting.
pub fn snapshot(image: &Image) -> Result<()> {
    crate::setup::check_qemu_version()?;
    let _lock = crate::instance::image_lock(image)?;
    snapshot_locked(image)
}

/// The snapshot of an image just downloaded, in one boot. Its disk needs no `bake_base`: what
/// this agentpc's guest setup changes goes into the snapshot, which VMs of other sizes then boot
/// from too (see `boots_from_snapshot`). An image that doesn't say what it was baked with gets
/// one.
pub(crate) fn snapshot_downloaded(image: &Image) -> Result<()> {
    let baked = read_info(image).is_some_and(|i| !i.base_guest_scripts.is_empty());
    // A container starts from the image's disk.
    if baked && !crate::container::wanted(image.os) {
        prepare_snapshot(image)?;
        capture(image)
    } else {
        snapshot_locked(image)
    }
}

/// Whether VMs that can't resume `image`'s snapshot, being of another size, boot from its disk
/// rather than the image's, whose guest setup is older than this one.
pub(crate) fn boots_from_snapshot(image: &Image) -> bool {
    image.os.is_linux()
        && image.has_snapshot()
        && read_info(image).is_some_and(|i| newer_in_snapshot(&i))
}

fn newer_in_snapshot(info: &ImageInfo) -> bool {
    // One baked before that was recorded (empty) has what its snapshot has.
    !info.base_guest_scripts.is_empty() && info.base_guest_scripts != info.guest_scripts
}

/// The hidden VM a build uses, as a fresh clone of the image (replacing an interrupted run's).
fn scratch_clone(image: &Image) -> Result<BuildGuard> {
    let name = format!("_build-{image}");
    if instances_dir().join(&name).is_dir() {
        if let Ok(old) = Instance::load(&name) {
            qemu::quit(&old);
        }
        std::fs::remove_dir_all(instances_dir().join(&name))?;
    }
    let guard = BuildGuard::new(Instance::create_scratch(&name, image)?);
    clone_image(&guard.inst, image)?;
    Ok(guard)
}

/// Write a t3os image's disk, compressed, to `to` without the programs whose licenses don't allow
/// sharing copies: Claude Code, Chrome (also the one Playwright downloads as its Chromium) and
/// T3 Code, which contains Cursor's SDK and Anthropic's. Like t3os, each computer gets them from
/// their makers: the guest setup installs them again where the image is pulled.
pub(crate) fn write_t3os_for_push(image: &Image, to: &Path) -> Result<()> {
    let guard = scratch_clone(image)?;
    let inst = &guard.inst;
    log!("booting {image} to take Claude Code, T3 Code and Chrome out of the published copy");
    qemu::start(inst, &[])?;
    wait_ready(inst, Duration::from_secs(image.os.boot_timeout()))?;
    // A deleted file's data stays on the disk until fstrim drops it.
    run_guest_script(
        inst,
        "set -eu\ncd /home/agent\n\
         # Its hourly update would download Claude Code again.\n\
         runuser -u agent -- env XDG_RUNTIME_DIR=/run/user/$(id -u agent) \
         systemctl --user stop t3os-update-agents.timer t3os-update-agents.service\n\
         apt-get -o DPkg::Lock::Timeout=300 remove -y -q --allow-change-held-packages google-chrome-stable >/dev/null\n\
         rm -rf .local/bin/claude .local/share/claude .local/state/claude .cache/claude \
         .local/bin/t3 .t3/runtime .cache/t3code .cache/ms-playwright\n\
         # A container's is run for it once it has ended (`container`).\n\
         sync\n[ -d /run/agentpc ] || fstrim /\n",
        "push",
    )?;
    // Nothing in there should have needed this computer's settings, but nobody else may get them.
    crate::hostnet::take_back(inst)?;
    qemu::stop(inst)?;
    compress(&inst.disk(), to)?;
    std::fs::remove_dir_all(&inst.dir)?;
    guard.keep();
    Ok(())
}

/// Write a copy of a disk for `image push`.
pub(crate) fn compress(from: &Path, to: &Path) -> Result<()> {
    run(
        "qemu-img",
        &[
            "convert",
            "-c",
            "-O",
            "qcow2",
            // Smaller to download and faster to unpack than the default, zlib in 64 KB clusters.
            "-o",
            "compression_type=zstd,cluster_size=256K",
            &from.to_string_lossy(),
            &to.to_string_lossy(),
        ],
    )
}

/// Apply this agentpc's guest setup (`prepare_guest`) to the image's base disk: boot a clone,
/// run it, shut down cleanly and make that disk the base. VMs of a non-default size boot from
/// the base rather than the snapshot, so it must have what the snapshot has (and an Arch
/// build's base never ran the guest setup at all). Runs before every snapshot.
fn bake_base(image: &Image) -> Result<()> {
    let guard = scratch_clone(image)?;
    let inst = &guard.inst;
    log!("booting {image} to apply this agentpc's guest setup to its disk");
    qemu::start(inst, &[])?;
    wait_ready(inst, Duration::from_secs(image.os.boot_timeout()))?;
    crate::hostnet::lend(inst)?;
    prepare_guest(inst)?;
    let fresh = guest_info(inst)?;
    check_desktop_server(image, &fresh.desktop_server)?;
    crate::hostnet::take_back(inst)?;
    qemu::stop(inst)?;
    let (disk, vars) = (image.disk(), image.vars());
    wait_for_space(
        copy_size(image.os, &disk) + copy_size(image.os, &inst.disk()) + (1 << 30),
        &format!("write the {image} image"),
    )?;
    let (disk_tmp, vars_tmp) = (
        disk.with_extension(format!("{}.tmp", image.os.disk_ext())),
        vars.with_extension("fd.tmp"),
    );
    flatten(inst, &disk_tmp)?;
    std::fs::copy(inst.vars(), &vars_tmp)?;
    // Takes the old snapshot too; it is recaptured next.
    promote_files(&disk_tmp, &vars_tmp, &disk, &vars, &image.snapshot_files())?;
    // Recorded only once the baked disk is in place: an interrupted bake bakes again.
    let mut info = read_info(image).unwrap_or_default();
    info.refresh(fresh);
    info.container = crate::container::wanted(image.os);
    info.base_guest_scripts = guest_scripts_id(image);
    write_info(image, &info)?;
    std::fs::remove_dir_all(&inst.dir)?;
    guard.keep();
    Ok(())
}

/// Whether the base disk already has this agentpc's guest setup (see `bake_base`).
fn base_is_baked(image: &Image) -> bool {
    read_info(image).is_some_and(|i| baked_with(&i, &guest_scripts_id(image)))
        && !lacks_container_setup(image)
}

/// Whether VMs of `image` start as containers here, but it was made where they didn't. They would
/// each install what is missing.
pub(crate) fn lacks_container_setup(image: &Image) -> bool {
    crate::container::wanted(image.os) && !read_info(image).is_some_and(|i| i.container)
}

/// An image info's base was baked with guest setup `id` (never when it doesn't say).
fn baked_with(info: &ImageInfo, id: &str) -> bool {
    !info.base_guest_scripts.is_empty() && info.base_guest_scripts == id
}

/// The info published with a pushed image. A t3os one says that its disk lacks the guest setup,
/// so a pull applies it: that installs what `write_t3os_for_push` left out.
pub(crate) fn published_info(image: &Image, info: &ImageInfo) -> ImageInfo {
    let mut info = info.clone();
    if image.t3os() {
        info.base_guest_scripts.clear();
    }
    info
}

/// Whether a pulled t3os image was never set up here (the setup failed or was interrupted), so
/// its disk still lacks what the published copy leaves out.
pub(crate) fn unfinished(image: &Image) -> bool {
    lacks_setup(image, read_info(image).as_ref())
}

fn lacks_setup(image: &Image, info: Option<&ImageInfo>) -> bool {
    image.t3os() && info.is_none_or(|i| i.base_guest_scripts.is_empty())
}

/// `snapshot`, for a caller already holding the image lock.
pub(crate) fn snapshot_locked(image: &Image) -> Result<()> {
    prepare_snapshot(image)?;
    if base_is_baked(image) {
        log!("{image}'s base disk already has this agentpc's guest setup");
    } else {
        bake_base(image)?;
    }
    if crate::container::wanted(image.os) {
        // There is no memory to save: its VMs start from the disk, which has it all now.
        image.remove_snapshot();
        let mut info = read_info(image).unwrap_or_default();
        info.guest_scripts = info.base_guest_scripts.clone();
        return write_info(image, &info);
    }
    capture(image)
}

/// Whether `image`'s snapshot can be taken now.
fn prepare_snapshot(image: &Image) -> Result<()> {
    if !image.exists() {
        bail!(
            "no {image} image; run: {} image build {image}",
            crate::setup::cmd_name()
        );
    }
    // Both disks are rewritten: the base (custom-size VMs boot from it) and the snapshot.
    let vms = image.instances()?;
    if !vms.is_empty() {
        let names: Vec<_> = vms.iter().map(|i| i.name.as_str()).collect();
        bail!(
            "VMs of {image} use its disks; rm them first: {}",
            names.join(", ")
        );
    }
    Ok(())
}

/// Boot the image and save its snapshot.
fn capture(image: &Image) -> Result<()> {
    let os = image.os;
    let name = format!("_snap-{image}");
    if instances_dir().join(&name).is_dir() {
        if let Ok(old) = Instance::load(&name) {
            qemu::quit(&old);
        }
        std::fs::remove_dir_all(instances_dir().join(&name))?;
    }
    let guard = BuildGuard::new(Instance::create_scratch(&name, image)?);
    let inst = &guard.inst;
    clone_image(inst, image)?;

    log!("booting {image} to capture its snapshot");
    // The same disk uncompressed: VMs would decompress it on every read. Written while the VM
    // boots from the compressed one and settles, most of which is waiting.
    let mem = u64::from(inst.size().0) << 30;
    let save = format!("save the {} snapshot", inst.image);
    if !os.in_vz() && has_compressed_clusters(&image.disk()) {
        // All that this will write, before it begins.
        wait_for_space(unpacked_size(&image.disk()) + mem + (1 << 30), &save)?;
    }
    let mut unpacked = (!os.in_vz())
        .then(|| Unpacking::of(&image.disk()))
        .flatten();
    qemu::start(inst, &[])?;
    let took = wait_ready(inst, Duration::from_secs(os.boot_timeout()))?;
    // Stays in the snapshot, which never leaves this computer, so that VMs start with it.
    crate::hostnet::lend(inst)?;
    prepare_guest(inst)?;
    // Let post-logon startup finish so clones don't all redo it after resuming.
    let settle = match os {
        Os::Windows => 45,
        Os::Macos => 60,
        Os::Ubuntu | Os::Arch => 10,
    };
    log!("{os} ready in {}s; settling {settle}s", took.as_secs());
    // Guest-reported fields refresh; build-time ones (base, built, ISO checksum) are kept.
    let fresh = guest_info(inst)?;
    check_desktop_server(image, &fresh.desktop_server)?;
    let mut info = read_info(image).unwrap_or_default();
    info.refresh(fresh);
    info.guest_scripts = guest_scripts_id(image);
    std::thread::sleep(Duration::from_secs(settle));
    if crate::container::emulated(os) {
        wait_quiet(inst, Duration::from_secs(settle) * crate::host::patience());
    }
    if os == Os::Macos && crate::macos::setup_assistant_runs(inst)? {
        bail!(
            "the {image} image opens Setup Assistant over its desktop at login, and so will every \
             VM of it until someone clicks through it in the viewer, so no snapshot was made. \
             Please report this with the macOS version ({})",
            info.version
        );
    }

    let (disk, vars, state) = (
        image.snapshot_disk(),
        image.snapshot_vars(),
        image.snapshot_state(),
    );
    if newer_in_snapshot(&info) {
        // VMs boot from this disk too, not only resume with it. The guest writes faster once the
        // other disk is done, which is waited for anyway.
        if let Some(u) = &mut unpacked {
            let _ = u.qemu_img.wait();
        }
        crate::ops::flush_guest(inst, Duration::from_secs(120))?;
    }
    // On macOS the old one goes only once the new memory is saved: its disk is an APFS clone, so
    // keeping both takes little space.
    if !os.in_vz() {
        image.remove_snapshot();
    }
    let state_tmp = state.with_extension("state.tmp");
    wait_for_space(
        unpacked
            .as_ref()
            .map_or(0, |u| u.still_needs(&image.disk()))
            + copy_size(os, &inst.disk())
            + mem
            + (1 << 30),
        &save,
    )?;
    match qemu::save_state(inst, &state_tmp) {
        // Apple's framework refuses to save some Macs' VMs (nor could it restore an older
        // snapshot). The image works without: its VMs boot, which takes half a minute longer.
        Err(e) if crate::vz::cant_save(&e) || (os == Os::Macos && !os.in_vz()) => {
            let _ = std::fs::remove_file(&state_tmp);
            image.remove_snapshot();
            qemu::quit(inst);
            write_info(image, &info)?;
            std::fs::remove_dir_all(&inst.dir)?;
            guard.keep();
            log!("no snapshot for {image} ({e:#}); its VMs will boot instead of resuming");
            return Ok(());
        }
        Err(e) if os == Os::Macos => {
            let _ = std::fs::remove_file(&state_tmp);
            return Err(e.context(format!(
                "the {image} image is usable, but capturing its snapshot failed (`{} image \
                 snapshot {image}` tries again)",
                crate::setup::cmd_name()
            )));
        }
        saved => saved?,
    }
    image.remove_snapshot();
    // Nothing has the compressed disk open any more.
    if unpacked.is_some_and(|u| !u.finish(&image.disk())) {
        log!("the {image} image's disk stays compressed; its VMs read it more slowly");
    }
    let disk_tmp = disk.with_extension(format!("{}.tmp", image.os.disk_ext()));
    if os.in_vz() {
        flatten(inst, &disk_tmp)?;
    } else {
        write_snapshot_disk(&inst.disk(), &image.disk(), &disk_tmp)?;
    }
    std::fs::rename(&disk_tmp, &disk)?;
    std::fs::copy(inst.vars(), &vars)?;
    // Before the state has its name: without one, no VM uses a snapshot whose trial was cut off.
    if os == Os::Macos && !os.in_vz() && !resumes(inst, &state_tmp) {
        let _ = std::fs::remove_file(machine_file(&state_tmp));
        let _ = std::fs::remove_file(&state_tmp);
        image.remove_snapshot();
        write_info(image, &info)?;
        std::fs::remove_dir_all(&inst.dir)?;
        guard.keep();
        log!("no snapshot for {image}; its VMs will boot instead of resuming");
        return Ok(());
    }
    finish_snapshot(
        &state_tmp,
        [&disk, &vars, &state],
        &image.info_file(),
        &info,
    )?;
    std::fs::remove_dir_all(&inst.dir)?;
    // Snapshot artifacts are in place and the VM is gone; nothing left to clean up.
    guard.keep();
    let gb = |p: &PathBuf| {
        std::fs::metadata(p)
            .map(|m| m.len() as f64 / 1e9)
            .unwrap_or(0.0)
    };
    log!(
        "snapshot for {image} ready (disk {:.1} GB, memory {:.1} GB)",
        gb(&disk),
        gb(&state)
    );
    crate::mapped::derive_for_image(image);
    Ok(())
}

/// Wait up to `limit` until an emulated guest has little left to do: what its startup still does,
/// for minutes, every VM resumed from its snapshot would do again.
fn wait_quiet(inst: &Instance, limit: Duration) {
    const LOOK: Duration = Duration::from_secs(10);
    let busy = || crate::host::cpu_time(inst.pid()?);
    let deadline = std::time::Instant::now() + limit;
    let mut before = busy();
    while std::time::Instant::now() < deadline {
        std::thread::sleep(LOOK);
        let now = busy();
        match (before, now) {
            (Some(a), Some(b)) if b.saturating_sub(a) > QUIET * LOOK.as_secs() as u32 => {}
            _ => return,
        }
        before = now;
    }
}

/// How long an idle emulated guest keeps processors busy, at most, in each second.
const QUIET: Duration = Duration::from_millis(500);

/// The machine-type sidecar `qemu::save_state` writes next to its state.
fn machine_file(state: &Path) -> PathBuf {
    let mut s = state.as_os_str().to_owned();
    s.push(".machine");
    s.into()
}

/// Put the saved memory in its place beside the disk and vars, which completes the snapshot, and
/// only then record what is in it: one that failed must not make the image look up to date.
fn finish_snapshot(
    state_tmp: &Path,
    [disk, vars, state]: [&Path; 3],
    info_file: &Path,
    info: &ImageInfo,
) -> Result<()> {
    let _ = std::fs::rename(machine_file(state_tmp), machine_file(state));
    std::fs::rename(state_tmp, state)?;
    for p in [disk, vars, state] {
        let mut perm = std::fs::metadata(p)?.permissions();
        perm.set_readonly(true);
        std::fs::set_permissions(p, perm)?;
    }
    std::fs::write(info_file, serde_json::to_vec_pretty(info)?)?;
    Ok(())
}

/// About what the compressed disk at `p` takes uncompressed: images shrink to a third or so.
fn unpacked_size(p: &Path) -> u64 {
    3 * allocated(p)
}

/// A downloaded image's disk being written uncompressed, in the background.
struct Unpacking {
    qemu_img: std::process::Child,
    out: PathBuf,
}

impl Unpacking {
    /// None if the disk isn't compressed, or this can't be started.
    fn of(disk: &Path) -> Option<Self> {
        if !has_compressed_clusters(disk) {
            return None;
        }
        let out = disk.with_extension("qcow2.tmp");
        let qemu_img = Command::new("qemu-img")
            .args(["convert", "-f", "qcow2", "-O", "qcow2"])
            .args([disk, &out])
            .spawn()
            .ok()?;
        Some(Self { qemu_img, out })
    }

    /// About how much more it will write.
    fn still_needs(&self, disk: &Path) -> u64 {
        unpacked_size(disk).saturating_sub(allocated(&self.out))
    }

    /// Wait for it and put it in the compressed disk's place. To the guests it's the same disk,
    /// so an interruption leaves a whole one either way. False if the compressed one stays.
    fn finish(mut self, disk: &Path) -> bool {
        self.qemu_img.wait().is_ok_and(|st| st.success())
            && std::fs::metadata(&self.out)
                .map(|m| m.permissions())
                .and_then(|mut perm| {
                    perm.set_readonly(true);
                    std::fs::set_permissions(&self.out, perm)
                })
                .and_then(|()| std::fs::rename(&self.out, disk))
                .is_ok()
    }
}

impl Drop for Unpacking {
    fn drop(&mut self) {
        let _ = self.qemu_img.kill();
        let _ = self.qemu_img.wait();
        let _ = std::fs::remove_file(&self.out);
    }
}

/// Whether the saved VM comes back from `state`. QEMU keeps nothing of the SMC it gives macOS, so
/// a snapshot of macOS is tried before VMs depend on it.
fn resumes(inst: &Instance, state: &Path) -> bool {
    log!("trying the snapshot");
    let tried =
        qemu::start_resumed(inst, state).and_then(|()| wait_ready(inst, Duration::from_secs(120)));
    qemu::quit(inst);
    match tried {
        Ok(_) => true,
        Err(e) => {
            log!("macOS doesn't come back from saved memory here ({e:#})");
            false
        }
    }
}

/// Write the stopped (or saved) VM's disk to `to` as a whole of its own.
fn flatten(inst: &Instance, to: &Path) -> Result<()> {
    if inst.os.in_vz() {
        crate::vz::wait_released(inst)?;
        // Already whole; an APFS clone, which needs a new file.
        let _ = std::fs::remove_file(to);
        std::fs::copy(inst.disk(), to).context("copy the disk")?;
        return Ok(());
    }
    run(
        "qemu-img",
        &[
            "convert",
            "-O",
            "qcow2",
            &inst.disk().to_string_lossy(),
            &to.to_string_lossy(),
        ],
    )
}

/// Write a scratch VM's disk, an overlay on the image disk `base`, to `out` beside `base`: only
/// what differs from `base`, which stays its backing file. A whole copy would take the image's
/// space twice, on disk and in the Mac's file cache.
fn write_snapshot_disk(overlay: &Path, base: &Path, out: &Path) -> Result<()> {
    // By name, resolved beside `out`, so $AGENTPC_HOME can move.
    let name = base.file_name().context("image disk has no name")?;
    let name = name.to_string_lossy();
    let (overlay, out) = (overlay.to_string_lossy(), out.to_string_lossy());
    run(
        "qemu-img",
        &[
            "convert", "-O", "qcow2", "-B", &name, "-F", "qcow2", &overlay, &out,
        ],
    )
}

/// Whether a qcow2 stores any data compressed. True when that can't be told, for the caller's
/// slower but always good choice.
fn has_compressed_clusters(disk: &Path) -> bool {
    let out = Command::new("qemu-img")
        .args(["check", "--output=json", "-f", "qcow2"])
        .arg(disk)
        .output();
    out.ok()
        .and_then(|o| serde_json::from_slice::<serde_json::Value>(&o.stdout).ok())
        // qemu-img leaves the count out when it is 0.
        .filter(|v| v["allocated-clusters"].is_u64())
        .is_none_or(|v| v["compressed-clusters"].as_u64().unwrap_or(0) > 0)
}

/// `qemu-img create` options for a disk that a Linux guest's build works on. QEMU only drops what
/// fstrim gives back in whole clusters, so with the usual 64 KB ones a small file that was deleted
/// can stay readable in the image. These are as small as the guest's own blocks.
const BUILD_DISK: &str = "cluster_size=4k";

/// Give a scratch VM a disk on top of `image`'s (a qcow2 overlay) and a copy of its vars.
fn clone_image(inst: &Instance, image: &Image) -> Result<()> {
    if image.os.in_vz() {
        std::fs::copy(image.disk(), inst.disk())?;
        crate::ops::set_writable(&inst.disk())?;
        crate::ops::copy_identity(&image.identity(), inst)?;
        std::fs::copy(image.vars(), inst.vars())?;
        return crate::ops::set_writable(&inst.vars());
    }
    run(
        "qemu-img",
        &[
            "create",
            "-q",
            "-f",
            "qcow2",
            "-b",
            &format!("../../images/{image}.qcow2"),
            "-F",
            "qcow2",
            "-o",
            if image.os.is_linux() {
                BUILD_DISK
            } else {
                "cluster_size=64k"
            },
            &inst.disk().to_string_lossy(),
        ],
    )?;
    std::fs::copy(image.vars(), inst.vars())?;
    crate::ops::set_writable(&inst.vars())
}

/// The Arch Linux that runs on processors of type `arch`.
fn arch_linux(arch: Arch) -> &'static str {
    match arch {
        Arch::Arm64 => "Arch Linux ARM",
        Arch::X86_64 => "Arch Linux",
    }
}

/// Build the Arch image: a helper VM of the default Ubuntu image gets a blank
/// second disk (/dev/vdb), `guests/arch/build.sh` installs Arch onto it, and that disk
/// becomes the image. Then its snapshot is captured like any other image's.
fn build_arch(image: &Image, name: &str) -> Result<()> {
    let helper = Image::new(Os::Ubuntu, None)?;
    // Hold the Ubuntu image only while cloning it: the clone's overlay is all the build uses.
    let guard = {
        let _lock = crate::instance::image_lock(&helper)?;
        crate::ops::fetch_image_locked(&helper)?;
        let guard = BuildGuard::making(Instance::create_scratch(name, &helper)?, image.clone());
        clone_image(&guard.inst, &helper)?;
        guard
    };
    let inst = &guard.inst;
    let target = inst.dir.join("arch.qcow2");
    run(
        "qemu-img",
        &[
            "create",
            "-q",
            "-f",
            "qcow2",
            "-o",
            BUILD_DISK,
            &target.to_string_lossy(),
            "40G",
        ],
    )?;
    // Added after the helper's own virtio disk (vda), so the guest sees it as /dev/vdb.
    let contained = crate::container::wanted(inst.os);
    if contained {
        qemu::start_container(inst, Some(&target))?;
    } else {
        qemu::start(
            inst,
            &[
                "-drive".into(),
                format!(
                    "file={},if=virtio,format=qcow2,discard=unmap",
                    target.display()
                ),
            ],
        )?;
    }
    // The x86 part comes at the snapshot, from prepare_guest.
    let minutes = if image.x86_apps() { 10 } else { 6 };
    log!(
        "building {} (~{minutes} min in all)",
        arch_linux(Arch::HOST)
    );
    let took = wait_ready(inst, Duration::from_secs(Os::Ubuntu.boot_timeout()))?;
    log!("{} ready in {}s", inst.name, took.as_secs());
    crate::hostnet::lend(inst)?;
    let script = inst.dir.join("build.sh");
    let mut text = crate::hostnet::in_arch_build(&arch_build(Arch::HOST))?;
    if contained {
        text = crate::container::arch_build(&text)?;
    }
    std::fs::write(&script, text)?;
    crate::ops::upload(inst, &script, "/tmp/agentpc-arch-build.sh")?;
    let cached = seed_alarm_cache(inst)?;
    let tarball = run_arch_build(inst)?;
    if !cached {
        keep_alarm_tarball(inst);
    }

    qemu::stop(inst)?;
    log!("writing the {image} image");
    let (disk, vars) = (image.disk(), image.vars());
    let tmp = disk.with_extension(format!("{}.tmp", image.os.disk_ext()));
    wait_for_space(
        allocated(&target) + (1 << 30),
        &format!("write the {image} image"),
    )?;
    run(
        "qemu-img",
        &[
            "convert",
            "-O",
            "qcow2",
            &target.to_string_lossy(),
            &tmp.to_string_lossy(),
        ],
    )?;
    // Blank vars: edk2 initializes them at first boot and finds systemd-boot on the disk.
    let vars_tmp = vars.with_extension("fd.tmp");
    qemu::create_vars(&vars_tmp)?;
    // Only now, with the new disk written whole, does the old image go.
    promote_files(&tmp, &vars_tmp, &disk, &vars, &image.snapshot_files())?;
    std::fs::remove_dir_all(&inst.dir)?;
    // The image is in place and the helper VM gone; snapshot_locked guards its own VM.
    guard.keep();
    let size = std::fs::metadata(&disk)?.len() as f64 / 1e9;
    log!("{image} image ready ({size:.1} GB)");
    let built = crate::instance::local_date();
    let info = ImageInfo {
        os: Os::Arch.to_string(),
        version: arch_linux(Arch::HOST).into(),
        version_id: crate::instance::ARCH_VERSION.into(),
        arch: Arch::HOST.dpkg().into(),
        base: format!(
            "{} tarball, {}",
            match Arch::HOST {
                Arch::Arm64 => "Arch Linux ARM aarch64",
                Arch::X86_64 => "Arch Linux x86_64 bootstrap",
            },
            tarball.unwrap_or_else(|| built.clone())
        ),
        built,
        agentpc: env!("CARGO_PKG_VERSION").into(),
        base_setup: base_setup_id(image),
        ..Default::default()
    };
    write_info(image, &info)?;
    snapshot_locked(image)
}

/// The root filesystems the Arch build starts from.
const ARM64_ARCH_TARBALL: &str = "ArchLinuxARM-aarch64-latest.tar.gz";
const X86_64_ARCH_TARBALL: &str = "archlinux-bootstrap-x86_64.tar.zst";

/// The Arch tarball and its signature. build.sh verifies and uses them when they are in
/// `ALARM_GUEST_DIR` at its start, and leaves the ones it downloads there.
fn alarm_files() -> [String; 2] {
    let tarball = alarm_tarball();
    [tarball.into(), format!("{tarball}.sig")]
}

fn alarm_tarball() -> &'static str {
    match Arch::HOST {
        Arch::Arm64 => ARM64_ARCH_TARBALL,
        Arch::X86_64 => X86_64_ARCH_TARBALL,
    }
}

/// The tarball's Last-Modified date, which build.sh reports; optional, carried along if present.
fn alarm_date() -> String {
    format!("{}.date", alarm_tarball())
}
/// Where build.sh looks for (and leaves) the tarball in the helper VM.
const ALARM_GUEST_DIR: &str = "/home/agent/agentpc-alarm";

/// The host's copy of the tarball, reused across Arch builds (`clean` removes it).
fn alarm_cache_dir() -> PathBuf {
    cache_dir().join("alarm")
}

/// Hand the cached tarball to the helper VM, if the host has one. Returns whether it did.
fn seed_alarm_cache(inst: &Instance) -> Result<bool> {
    let dir = alarm_cache_dir();
    if !alarm_files().iter().all(|f| dir.join(f).is_file()) {
        return Ok(false);
    }
    let out = ssh(inst, &format!("mkdir -p {ALARM_GUEST_DIR}"))?;
    if !out.status.success() {
        bail!(
            "creating {ALARM_GUEST_DIR} in {} failed: {}",
            inst.name,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    log!("using the cached Arch tarball");
    for f in alarm_files() {
        crate::ops::upload(inst, &dir.join(&f), &format!("{ALARM_GUEST_DIR}/{f}"))?;
    }
    let date = alarm_date();
    if dir.join(&date).is_file() {
        let _ = crate::ops::upload(inst, &dir.join(&date), &format!("{ALARM_GUEST_DIR}/{date}"));
    }
    Ok(true)
}

/// Copy the tarball build.sh downloaded back to the host cache, for the next build.
/// Best-effort: a failure only means the next build downloads it again.
fn keep_alarm_tarball(inst: &Instance) {
    let dir = alarm_cache_dir();
    // Named per build VM: two Arch builds can finish at once.
    let part = |f: &str| dir.join(format!("{f}.{}.part", inst.name));
    let got = std::fs::create_dir_all(&dir)
        .map_err(anyhow::Error::from)
        .and_then(|()| {
            for f in alarm_files() {
                let part = part(&f);
                crate::ops::download(inst, &format!("{ALARM_GUEST_DIR}/{f}"), &part)?;
                std::fs::rename(&part, dir.join(&f))?;
            }
            // Only the date build.sh reports; without it a reused tarball says "cached".
            let date = alarm_date();
            let part = part(&date);
            if crate::ops::download(inst, &format!("{ALARM_GUEST_DIR}/{date}"), &part).is_ok() {
                let _ = std::fs::rename(&part, dir.join(&date));
            } else {
                let _ = std::fs::remove_file(&part);
            }
            Ok(())
        });
    if let Err(e) = got {
        for f in alarm_files() {
            let _ = std::fs::remove_file(part(&f));
        }
        log!("not caching the Arch tarball: {e:#}");
    }
}

/// Lines of build.sh output kept for the error when it fails.
const BUILD_TAIL: usize = 20;

/// Run the uploaded build.sh against /dev/vdb in the helper VM (as root; ~5 min, ~1 GB of
/// downloads). ssh itself has no timeout, only keepalives that notice a dead VM. Its
/// `==> ` lines are logged as progress; returns what its `alarm-tarball: ` line reports.
fn run_arch_build(inst: &Instance) -> Result<Option<String>> {
    use std::io::BufRead;
    let mut child = Command::new("ssh")
        .args(crate::ops::ssh_args(
            inst,
            "sudo bash /tmp/agentpc-arch-build.sh /dev/vdb 2>&1",
        ))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .context("run ssh")?;
    let mut tail = std::collections::VecDeque::with_capacity(BUILD_TAIL);
    let mut tarball = None;
    let out = child.stdout.take().context("ssh stdout")?;
    for line in std::io::BufReader::new(out).lines() {
        let line = line?;
        if let Some(p) = line.strip_prefix("==> ") {
            log!("{p}");
        } else if let Some(t) = line.strip_prefix("alarm-tarball:") {
            tarball = Some(t.trim().to_string()).filter(|t| !t.is_empty());
            if let Some(t) = &tarball {
                log!("Arch tarball: {t}");
            }
        }
        if tail.len() == BUILD_TAIL {
            tail.pop_front();
        }
        tail.push_back(line);
    }
    let st = child.wait()?;
    if !st.success() {
        bail!(
            "building Arch failed ({st}); last output:\n{}",
            Vec::from(tail).join("\n")
        );
    }
    Ok(tarball)
}

/// Apply the agent-friendly defaults in `guests/<os>/prepare.*` to a running guest, after
/// `guests/<os>/x86apps.sh` on an x86apps image (prepare.sh's cleanup then shrinks both), and
/// before `guests/ubuntu/t3os.sh` on a t3os one.
/// It runs at every snapshot, so existing and pulled images get it too.
fn prepare_guest(inst: &Instance) -> Result<()> {
    if inst.os.is_linux() {
        let dir = inst.dir.join("helpers");
        std::fs::create_dir_all(&dir)?;
        for (name, body) in LINUX_HELPERS {
            std::fs::write(dir.join(name), body)?;
        }
        ssh(inst, "rm -rf /tmp/agentpc-helpers")?;
        crate::ops::upload(inst, &dir, "/tmp/agentpc-helpers")?;
    }
    let res = prepare_scripts(inst);
    if inst.os.is_linux() {
        let _ = ssh(inst, "rm -rf /tmp/agentpc-helpers");
    }
    res
}

fn prepare_scripts(inst: &Instance) -> Result<()> {
    if inst.image.x86_apps() {
        log!("installing FEX for x86 programs");
        // Both OSes build the same FEX, with the same patch.
        let patch = inst.dir.join("fex.patch");
        std::fs::write(&patch, FEX_PATCH)?;
        crate::ops::upload(inst, &patch, "/tmp/agentpc-fex.patch")?;
        let script = match inst.os {
            Os::Arch => ARCH_X86_APPS,
            _ => UBUNTU_X86_APPS,
        };
        run_guest_script(inst, script, "x86apps")?;
    }
    log!("applying agent defaults to {}", inst.os);
    let mut script = prepare_script(inst.os);
    if inst.os == Os::Windows {
        script = windows_prepare_here(&script);
    }
    run_guest_script(inst, &script, "prepare")?;
    if inst.os == Os::Windows {
        log!("compiling PowerShell for this Windows");
        run_guest_script(inst, WIN_NATIVE, "native")?;
    }
    if inst.image.t3os() {
        log!("setting up t3os (the first time it downloads its tools: 10+ min)");
        run_guest_script(inst, UBUNTU_T3OS, "t3os")?;
    }
    Ok(())
}

/// `guests/<os>/prepare.*`, for this computer's processor type.
fn prepare_script(os: Os) -> String {
    match os {
        Os::Ubuntu => ubuntu_prepare(Arch::HOST),
        Os::Arch => ARCH_PREPARE.into(),
        Os::Windows => WIN_PREPARE.into(),
        Os::Macos => MACOS_PREPARE.into(),
    }
}

/// Upload `script` and run it as root (Linux, macOS) or as the agent user (Windows).
pub(crate) fn run_guest_script(inst: &Instance, script: &str, what: &str) -> Result<()> {
    let (name, run) = match inst.os {
        Os::Ubuntu | Os::Arch | Os::Macos => (
            format!("/tmp/agentpc-{what}.sh"),
            format!("sudo sh /tmp/agentpc-{what}.sh && rm -f /tmp/agentpc-{what}.sh"),
        ),
        Os::Windows => (
            format!("agentpc-{what}.ps1"),
            format!(
                "powershell -NoProfile -ExecutionPolicy Bypass -File \"$env:USERPROFILE\\agentpc-{what}.ps1\"; \
                 $c = $LASTEXITCODE; Remove-Item \"$env:USERPROFILE\\agentpc-{what}.ps1\"; exit $c"
            ),
        ),
    };
    let local = inst.dir.join(format!("{what}-script"));
    std::fs::write(&local, script)?;
    crate::ops::upload(inst, &local, &name)?;
    let out = ssh(inst, &run)?;
    if !out.status.success() {
        // PowerShell reports a script's failures on stdout as often as on stderr.
        let err = String::from_utf8_lossy(&out.stderr);
        let err = if err.trim().is_empty() {
            String::from_utf8_lossy(&out.stdout)
        } else {
            err
        };
        bail!("{what} on {} failed: {}", inst.os, err.trim());
    }
    Ok(())
}

/// What an image contains. Kept next to it as `<image>.json` and published as its OCI config.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ImageInfo {
    pub os: String,
    /// As the guest reports it, e.g. "Ubuntu 24.04.5 LTS".
    pub version: String,
    /// Short form used as a registry tag, e.g. "24.04" or "11-24H2".
    pub version_id: String,
    #[serde(default)]
    pub arch: String,
    /// What it was built from: the Ubuntu cloud-image serial or the Windows ISO.
    #[serde(default)]
    pub base: String,
    /// Build date, YYYYMMDD.
    #[serde(default)]
    pub built: String,
    #[serde(default)]
    pub agentpc: String,
    /// The desktop-control server agents drive, e.g. "cua-driver 0.30.3".
    #[serde(default)]
    pub desktop_server: String,
    /// Checksum of the Windows ISO it was built from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub iso_sha256: Option<String>,
    /// Registry reference, when the image was pulled rather than built here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pulled_from: Option<String>,
    /// `guest_scripts_id` of the agentpc that last captured the snapshot.
    #[serde(default)]
    pub guest_scripts: String,
    /// `base_setup_id` of the agentpc that built the image (empty: built before it was kept).
    #[serde(default)]
    pub base_setup: String,
    /// `guest_scripts_id` baked into the base disk by `bake_base` (empty: never baked, or
    /// baked before it was kept). It travels with a pushed image, so a pull of a base
    /// already baked with this agentpc's guest setup isn't baked again.
    #[serde(default)]
    pub base_guest_scripts: String,
    /// The base disk was baked in a container, so it has what one needs (see `container`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub container: bool,
}

impl ImageInfo {
    /// Take what a guest of the image reports now; what only its build knows stays.
    fn refresh(&mut self, fresh: ImageInfo) {
        if self.base.is_empty() {
            self.base = fresh.base;
        }
        self.os = fresh.os;
        self.version = fresh.version;
        self.version_id = fresh.version_id;
        self.arch = fresh.arch;
        self.agentpc = fresh.agentpc;
        self.desktop_server = fresh.desktop_server;
    }
}

/// A fingerprint of the scripts a snapshot runs in an image's guest (`prepare.*`, `x86apps.sh`
/// with its FEX patch on x86apps images), as embedded in this binary. Each
/// snapshot records it, so an image whose guest fixes predate this agentpc can say so.
pub fn guest_scripts_id(image: &Image) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    if image.x86_apps() {
        h.update(match image.os {
            Os::Arch => ARCH_X86_APPS,
            _ => UBUNTU_X86_APPS,
        });
        h.update(FEX_PATCH);
    }
    if image.os.is_linux() {
        for (name, body) in LINUX_HELPERS {
            h.update(name);
            h.update(body);
        }
    }
    h.update(prepare_script(image.os));
    if image.os == Os::Windows {
        h.update(WIN_NATIVE);
    }
    h.finalize()[..8]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// A fingerprint of what only a build installs: the first-boot setup (cloud-init, the Arch
/// build script, Windows' unattended setup, `t3os.sh`) and the desktop-control server's version. A
/// snapshot can't apply changes to these; a rebuild (or a newer pull) can.
pub fn base_setup_id(image: &Image) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(CUA_DRIVER_VERSION);
    match image.os {
        Os::Ubuntu => {
            h.update(ubuntu_user_data(Arch::HOST));
            if image.t3os() {
                h.update(UBUNTU_T3OS);
            }
        }
        Os::Arch => h.update(arch_build(Arch::HOST)),
        Os::Macos => {
            h.update(macos_setup(Arch::HOST));
            if !image.os.in_vz() {
                crate::macos_x86::add_setup_id(&mut h, &image.version);
            }
        }
        Os::Windows => {
            h.update(windows_answers(Arch::HOST));
            h.update(WIN_SETUP_COMPLETE);
            for (name, body) in windows_oem(Arch::HOST) {
                h.update(name);
                h.update(body);
            }
        }
    }
    h.finalize()[..8]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// When an image predates this agentpc (an older one built or captured it, usually:
/// `agentpc update` doesn't touch images), what brings it up to date.
pub fn outdated(image: &Image) -> Option<String> {
    let info = read_info(image)?;
    // An image built before base_setup was kept is not known to be out of date.
    if !info.base_setup.is_empty() && info.base_setup != base_setup_id(image) {
        let how = if image.pinned() {
            format!(
                "a newer one: {} image pull {}",
                crate::setup::cmd_name(),
                image.rolling()
            )
        } else {
            format!(
                "`{cmd} image build {image}` (or `{cmd} image pull {image}` when published)",
                cmd = crate::setup::cmd_name()
            )
        };
        return Some(format!(
            "its first-boot setup (desktop driver, installed packages) predates this agentpc; \
             {how} brings it up to date (delete its VMs first)"
        ));
    }
    if info.guest_scripts == guest_scripts_id(image) {
        return None;
    }
    Some(format!(
        "its guest setup predates this agentpc; `{} image snapshot {image}` applies the \
         current one (a few minutes; delete its VMs first)",
        crate::setup::cmd_name()
    ))
}

/// Fail if `image` is for another processor type than this computer's: it could only be
/// emulated, which is far too slow to use. One that doesn't record its type is taken to fit.
pub fn check_arch(image: &Image) -> Result<()> {
    match read_info(image) {
        Some(info) => require_host_arch(image, &info.arch),
        None => Ok(()),
    }
}

/// `check_arch`, for an image recording the architecture `arch`.
pub fn require_host_arch(image: &Image, arch: &str) -> Result<()> {
    match Arch::parse(arch) {
        Some(a) if a != Arch::HOST => bail!(
            "the {image} image is for {} processors and this {} has an {} one",
            a.name(),
            crate::host::NAME,
            Arch::HOST.name()
        ),
        _ => Ok(()),
    }
}

/// Fail for an image that makes no sense on processors of type `arch`: x86apps ones translate x86
/// programs for ARM64.
pub(crate) fn check_variant(image: &Image, arch: Arch) -> Result<()> {
    if arch == Arch::X86_64 && image.x86_apps() {
        bail!(
            "x86apps images are for ARM64 computers; this one runs x86 programs in a plain {} VM",
            image.os
        );
    }
    if image.x86_apps() {
        crate::host::check_fex()?;
    }
    Ok(())
}

/// Fail where `image` can't be built: macOS for ARM64 only runs on a Mac.
pub(crate) fn check_buildable(image: &Image) -> Result<()> {
    check_variant(image, Arch::HOST)?;
    if image.os == Os::Macos && !crate::host::MACOS && can_build(image.os) {
        return crate::macos_x86::check_release(image);
    }
    if !can_build(image.os) {
        bail!(
            "agentpc can't build {} images on {} {} yet",
            image.os,
            Arch::HOST.name(),
            if crate::host::MACOS { "macOS" } else { "Linux" }
        );
    }
    Ok(())
}

/// Whether this computer can make images of `os`.
pub(crate) fn can_build(os: Os) -> bool {
    match os {
        Os::Ubuntu | Os::Arch | Os::Windows => true,
        // Apple's framework on a Mac, QEMU on a PC.
        Os::Macos => crate::host::MACOS || Arch::HOST == Arch::X86_64,
    }
}

pub fn read_info(image: &Image) -> Option<ImageInfo> {
    serde_json::from_slice(&std::fs::read(image.info_file()).ok()?).ok()
}

pub fn write_info(image: &Image, info: &ImageInfo) -> Result<()> {
    std::fs::write(image.info_file(), serde_json::to_vec_pretty(info)?)?;
    Ok(())
}

/// The cua-driver release the guest setups install (`guests/ubuntu/user-data`,
/// `guests/arch/build.sh`, `guests/windows/oem/setup.ps1`, `guests/macos/setup.sh`); bump it
/// with them.
pub const CUA_DRIVER_VERSION: &str = "0.30.3";

/// The version in a guest's desktop-server string ("cua-driver 0.30.3", "v0.30.3").
fn desktop_server_version(server: &str) -> Option<&str> {
    let v = server.split_whitespace().last()?;
    Some(v.strip_prefix('v').unwrap_or(v))
}

/// Fail an image build or snapshot whose guest doesn't run the pinned cua-driver: agents
/// and the MCP gateway are written against that release's tools.
fn check_desktop_server(image: &Image, server: &str) -> Result<()> {
    match desktop_server_version(server) {
        Some(v) if v == CUA_DRIVER_VERSION => Ok(()),
        found => bail!(
            "{image}: the guest runs {} but this agentpc needs cua-driver {CUA_DRIVER_VERSION}; \
             rebuild the image with: {} image build {image}",
            found.map_or("no cua-driver".to_string(), |v| format!("cua-driver {v}")),
            crate::setup::cmd_name()
        ),
    }
}

/// Ask a running guest what it is, as `key=value` lines.
fn guest_info(inst: &Instance) -> Result<ImageInfo> {
    let script = match inst.os {
        Os::Ubuntu => {
            r#". /etc/os-release
t3os=$(/usr/local/lib/t3os/release 2>/dev/null)
echo "version=$PRETTY_NAME${t3os:+, t3os $t3os}"
echo "version_id=$VERSION_ID"
echo "arch=$(dpkg --print-architecture)"
echo "serial=$(sed -n 's/^serial: *//p' /etc/cloud/build.info 2>/dev/null)"
echo "server=$(~/.local/bin/cua-driver --version 2>/dev/null | awk '{print $NF}')""#
        }
        // Arch Linux ARM's os-release has no VERSION_ID (it's rolling); BUILD_ID says so.
        Os::Arch => {
            r#". /etc/os-release
echo "version=$PRETTY_NAME"
echo "version_id=${VERSION_ID:-${BUILD_ID:-}}"
echo "arch=$(uname -m | sed 's/^aarch64$/arm64/')"
echo "server=$(~/.local/bin/cua-driver --version 2>/dev/null | awk '{print $NF}')""#
        }
        // ProductName still says "Windows 10" on Windows 11; the WMI caption doesn't.
        Os::Windows => {
            r#"$v = Get-ItemProperty 'HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion'
$cua = "$env:LOCALAPPDATA\Programs\Cua\cua-driver\bin\cua-driver.exe"
"caption=$((Get-CimInstance Win32_OperatingSystem).Caption -replace '^Microsoft ', '')"
"release=$($v.DisplayVersion)"
"build=$($v.CurrentBuild).$($v.UBR)"
"arch=$($env:PROCESSOR_ARCHITECTURE.ToLower())"
"server=$(if (Test-Path $cua) { & $cua --version })""#
        }
        Os::Macos => {
            r#"echo "version=macOS $(sw_vers -productVersion) (build $(sw_vers -buildVersion))"
echo "version_id=$(sw_vers -productVersion)"
echo "arch=$(uname -m)"
echo "server=$(/Applications/CuaDriver.app/Contents/MacOS/cua-driver --version 2>/dev/null | awk '{print $NF}')""#
        }
    };
    let out = ssh(inst, script)?;
    if !out.status.success() {
        bail!(
            "reading the {} version failed: {}",
            inst.os,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let kv: std::collections::HashMap<&str, &str> = text
        .lines()
        .filter_map(|l| l.trim().split_once('='))
        .map(|(k, v)| (k, v.trim()))
        .collect();
    let get = |k: &str| kv.get(k).copied().unwrap_or_default().to_string();
    let server = get("server");
    let (version, version_id, base, desktop_server) = match inst.os {
        Os::Ubuntu => (
            get("version"),
            get("version_id"),
            format!(
                "Ubuntu {} cloud image, serial {}",
                get("version_id"),
                get("serial")
            ),
            format!("cua-driver {server}"),
        ),
        Os::Arch => {
            let id = get("version_id");
            let id = if id.is_empty() {
                crate::instance::ARCH_VERSION.to_string()
            } else {
                id
            };
            (
                get("version"),
                id,
                String::new(), // described by whoever made the disk; kept from the pulled info
                format!("cua-driver {server}"),
            )
        }
        Os::Macos => (
            get("version"),
            get("version_id"),
            String::new(), // described from the restore image by build
            format!("cua-driver {}", server),
        ),
        Os::Windows => {
            let caption = get("caption");
            let major = if caption.contains("Windows 11") {
                "11"
            } else {
                "10"
            };
            (
                format!("{caption} {} (build {})", get("release"), get("build")),
                format!("{major}-{}", get("release")),
                String::new(), // described from the ISO by build
                server,
            )
        }
    };
    Ok(ImageInfo {
        os: inst.os.to_string(),
        version,
        version_id,
        arch: get("arch"),
        base,
        built: String::new(),
        agentpc: env!("CARGO_PKG_VERSION").into(),
        desktop_server,
        container: false,
        iso_sha256: None,
        pulled_from: None,
        guest_scripts: guest_scripts_id(&inst.image),
        base_setup: String::new(),
        base_guest_scripts: String::new(),
    })
}

/// Note which ISO a Windows image was built from: a readable description plus its checksum.
pub fn record_iso(info: &mut ImageInfo, iso: &Path, version: &str) -> Result<()> {
    let name = iso
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let sha = match windows_iso_entry(version).filter(|w| iso == downloaded_iso_path(w)) {
        // `windows_iso` checked it against this just before the install.
        Some(w) => w.sha256.to_string(),
        None => {
            log!("checksumming {name}");
            sha256_file(iso)?
        }
    };
    info.base = match windows_isos(Arch::HOST).iter().find(|w| w.sha256 == sha) {
        Some(w) => format!("{} ISO, {}, en-us", w.what, windows_arch(Arch::HOST)),
        None => describe_iso(&name),
    };
    info.iso_sha256 = Some(sha);
    Ok(())
}

/// Turn Microsoft's ISO file name into words, e.g.
/// `26100.4349.250607-1500.ge_release_svc_refresh_CLIENTCONSUMER_RET_A64FRE_en-us.iso` →
/// "Windows 11 24H2 ISO, ARM64, consumer editions, build 26100.4349, en-us".
fn describe_iso(name: &str) -> String {
    let stem = name.trim_end_matches(".iso");
    let parts: Vec<&str> = stem.split('_').collect();
    let mut nums = parts.first().unwrap_or(&"").split('.');
    let (Some(build), Some(ubr)) = (nums.next(), nums.next()) else {
        return format!("Windows ISO {name}");
    };
    let Ok(build_no) = build.parse::<u32>() else {
        return format!("Windows ISO {name}");
    };
    let release = release_of_build(build_no)
        .map(|r| format!(" {}", r.to_ascii_uppercase()))
        .unwrap_or_default();
    let major = if build_no >= 22000 { "11" } else { "10" };
    let upper = stem.to_ascii_uppercase();
    let arch = if upper.contains("A64FRE") {
        "ARM64"
    } else if upper.contains("X64FRE") {
        "x64"
    } else {
        "unknown arch"
    };
    // "CLIENTCONSUMER" in older names, "CLIENT_CONSUMER" in newer ones.
    let editions = parts
        .iter()
        .position(|p| p.to_ascii_uppercase().starts_with("CLIENT"))
        .and_then(|i| match &parts[i][6..] {
            "" => parts.get(i + 1).copied(),
            rest => Some(rest),
        })
        .map(|e| format!(", {} editions", e.to_lowercase()))
        .unwrap_or_default();
    let lang = parts
        .last()
        .filter(|l| l.contains('-'))
        .map(|l| format!(", {l}"))
        .unwrap_or_default();
    format!("Windows {major}{release} ISO, {arch}{editions}, build {build}.{ubr}{lang}")
}

fn release_of_build(build: u32) -> Option<&'static str> {
    match build {
        26200..=26299 => Some("25h2"),
        26100..=26199 => Some("24h2"),
        22631..=22999 => Some("23h2"),
        22621..=22630 => Some("22h2"),
        22000..=22620 => Some("21h2"),
        _ => None,
    }
}

/// The Windows 11 release an ISO holds, as an image version ("11-24h2"), read from its
/// file name: Microsoft's names lead with the build number, mirrors' spell out "24H2".
fn iso_release(name: &str) -> Option<String> {
    let lower = name.to_ascii_lowercase();
    let build = lower.split('.').next().and_then(|b| b.parse::<u32>().ok());
    let release = match build {
        Some(b) => release_of_build(b)?.to_string(),
        None => lower
            .split(|c: char| !c.is_ascii_alphanumeric())
            .find(|t| t.len() == 4 && t.as_bytes()[2] == b'h' && t[..2].parse::<u8>().is_ok())?
            .to_string(),
    };
    Some(format!("11-{release}"))
}

fn sha256_file(p: &Path) -> Result<String> {
    crate::registry::file_sha256(p).with_context(|| format!("checksum {}", p.display()))
}

/// One line per local image: version, size and whether VMs can resume from its snapshot.
pub fn list() -> Result<String> {
    let mut s = String::new();
    for image in Image::all() {
        // A macOS disk is a sparse file: its length is the disk's size, not the image's.
        let size = match image.os {
            Os::Macos => allocated(&image.disk()),
            _ => std::fs::metadata(image.disk())?.len(),
        } as f64
            / 1e9;
        let snap = if image.has_snapshot() {
            "snapshot: yes"
        } else {
            "snapshot: no"
        };
        let version = read_info(&image).map_or("version unknown".into(), |i| i.version);
        s += &format!("{image:<22} {version:<42} {size:>5.1} GB  {snap}\n");
        if let Some(hint) = outdated(&image) {
            s += &format!("  {image}: {hint}\n");
        }
    }
    if s.is_empty() {
        let cmd = crate::setup::cmd_name();
        s = format!("no images ({cmd} image pull ubuntu, or {cmd} image build <os>)");
    }
    Ok(s)
}

pub fn describe(image: &Image) -> Result<String> {
    if !image.exists() {
        bail!("no {image} image");
    }
    let info = read_info(image).with_context(|| {
        format!(
            "no version info for {image}; run: {} image snapshot {image}",
            crate::setup::cmd_name()
        )
    })?;
    Ok(serde_json::to_string_pretty(&info)?)
}

pub fn remove(image: &Image) -> Result<String> {
    // Held for the removal, so no build, pull or snapshot starts writing it meanwhile.
    let Some(_lock) = crate::instance::try_image_lock(image) else {
        bail!("a build, pull or snapshot of {image} is running; try again when it finishes");
    };
    if !image.instances()?.is_empty() {
        bail!("VMs of {image} depend on it; rm them first");
    }
    let busy = image.busy_builds();
    if !busy.is_empty() {
        bail!(
            "{image} is in use by a running build ({}); try again when it finishes",
            busy.join(", ")
        );
    }
    let files = [
        image.info_file(),
        image.disk(),
        image.vars(),
        image.identity(),
    ];
    if !files
        .iter()
        .chain(&image.snapshot_files())
        .any(|p| p.exists())
    {
        bail!("no {image} image");
    }
    for p in files {
        let _ = std::fs::remove_file(p);
    }
    image.remove_snapshot();
    Ok(format!("removed {image}"))
}

/// Swap a new disk and vars in for an image's current ones. The image exists while its disk
/// does, so the old disk goes first: an interruption leaves no image (fetched or built again
/// on next use), never a new firmware file beside the old disk or the reverse. The image's
/// `snapshot` files go before that: they are of the old disk, and useless without it.
pub(crate) fn promote_files(
    disk_tmp: &Path,
    vars_tmp: &Path,
    disk: &Path,
    vars: &Path,
    snapshot: &[PathBuf],
) -> Result<()> {
    for p in snapshot {
        match std::fs::remove_file(p) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                return Err(e).with_context(|| format!("remove {}", p.display()));
            }
            _ => {}
        }
    }
    match std::fs::remove_file(disk) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
        _ => {}
    }
    std::fs::rename(vars_tmp, vars)?;
    std::fs::rename(disk_tmp, disk)?;
    for p in [disk, vars] {
        let mut perm = std::fs::metadata(p)?.permissions();
        perm.set_readonly(true);
        std::fs::set_permissions(p, perm)?;
    }
    Ok(())
}

pub(crate) fn ensure_ssh_key() -> Result<()> {
    let key = ssh_key();
    if key.exists() {
        return Ok(());
    }
    run(
        "ssh-keygen",
        &[
            "-q",
            "-t",
            "ed25519",
            "-N",
            "",
            "-C",
            "agentpc",
            "-f",
            &key.to_string_lossy(),
        ],
    )
}

pub(crate) fn public_key() -> PathBuf {
    ssh_key().with_extension("pub")
}

/// A Windows ISO already on this computer for `version`: `--iso`, `$WIN_ISO`, an earlier download,
/// or a Home/Pro ISO of that release in `~/Downloads`. An explicitly named path is returned
/// even if it doesn't exist.
pub(crate) fn find_windows_iso(version: &str, iso: Option<PathBuf>) -> Option<PathBuf> {
    if let Some(p) = iso.or_else(|| std::env::var_os("WIN_ISO").map(PathBuf::from)) {
        return Some(p);
    }
    if let Some(p) = windows_iso_entry(version)
        .map(downloaded_iso_path)
        .filter(|p| p.is_file())
    {
        return Some(p);
    }
    let downloads = PathBuf::from(std::env::var_os("HOME")?).join("Downloads");
    let mut isos: Vec<PathBuf> = std::fs::read_dir(downloads)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
                let l = n.to_ascii_lowercase();
                // The answer file installs Home/Pro; other editions don't finish.
                l.ends_with(".iso")
                    && iso_is_for(&l, Arch::HOST)
                    && !["eval", "ltsc", "enterprise", "iot", "server"]
                        .iter()
                        .any(|e| l.contains(e))
                    && iso_release(n).as_deref() == Some(version)
            })
        })
        .collect();
    isos.sort();
    isos.into_iter().next()
}

/// Whether an ISO's file name, in lower case, says it is for processors of type `arch`.
fn iso_is_for(name: &str, arch: Arch) -> bool {
    match arch {
        Arch::Arm64 => name.contains("a64fre") || name.contains("arm64"),
        Arch::X86_64 => ["x64", "amd64", "x86_64"].iter().any(|n| name.contains(n)),
    }
}

/// Fail if an ISO's file name says it is for the other type of processor only: a VM can't start
/// from it, which would show only once the build's time is up.
fn check_iso_processor(name: &str, host: Arch) -> Result<()> {
    let lower = name.to_ascii_lowercase();
    let other = match host {
        Arch::Arm64 => Arch::X86_64,
        Arch::X86_64 => Arch::Arm64,
    };
    if iso_is_for(&lower, other) && !iso_is_for(&lower, host) {
        bail!(
            "{name} is for {} computers; this one needs an {} ISO",
            other.name(),
            windows_arch(host)
        );
    }
    Ok(())
}

/// Whether `version` names a Windows release, downloadable on this computer or not, rather than
/// being the user's own name for an ISO.
fn is_windows_release(version: &str) -> bool {
    ARM64_WINDOWS_ISOS
        .iter()
        .chain(X86_64_WINDOWS_ISOS)
        .any(|w| w.version == version)
}

pub(crate) fn windows_iso_entry(version: &str) -> Option<&'static WinIso> {
    windows_isos(Arch::HOST)
        .iter()
        .find(|w| w.version == version)
}

fn downloaded_iso_path(w: &WinIso) -> PathBuf {
    cache_dir().join(w.urls[0].rsplit('/').next().unwrap_or(w.version))
}

/// The ISO to install from, downloading Microsoft's official one if none is on this computer.
fn windows_iso(version: &str, iso: Option<PathBuf>) -> Result<PathBuf> {
    match find_windows_iso(version, iso) {
        Some(p) if p.is_file() => {
            let name = p.file_name().unwrap_or_default().to_string_lossy();
            check_iso_processor(&name, Arch::HOST)?;
            // Keep release names honest: windows-11-25h2 must not hold 24H2.
            let found = iso_release(&name);
            if is_windows_release(version)
                && let Some(found) = found.filter(|f| f != version)
            {
                bail!(
                    "{} is a Windows {} ISO, not windows-{version}; build it as windows-{found}",
                    p.display(),
                    found.replace('-', " ").to_ascii_uppercase()
                );
            }
            // An ISO agentpc downloaded earlier is checked again before use (a cut-off or
            // altered copy is fetched again); one the user passed is theirs to vouch for.
            if let Some(w) = windows_iso_entry(version)
                && p == downloaded_iso_path(w)
            {
                log!("verifying the cached Windows ISO");
                let size = std::fs::metadata(&p)?.len();
                if size != w.size || sha256_file(&p)? != w.sha256 {
                    log!("the cached Windows ISO doesn't match its checksum; downloading it again");
                    std::fs::remove_file(&p)?;
                    return download_windows_iso(w);
                }
            }
            Ok(p)
        }
        Some(p) => bail!("Windows ISO {} not found", p.display()),
        None => match windows_iso_entry(version) {
            Some(w) => download_windows_iso(w),
            None => bail!(
                "no download for windows-{version}; pass --iso <{} ISO>, or use one of: {}",
                windows_arch(Arch::HOST),
                windows_isos(Arch::HOST)
                    .iter()
                    .map(|w| format!("windows-{}", w.version))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        },
    }
}

fn download_windows_iso(w: &WinIso) -> Result<PathBuf> {
    let dest = downloaded_iso_path(w);
    let part = dest.with_extension("iso.part");
    std::fs::create_dir_all(cache_dir())?;
    // A partial file larger than the ISO can't be resumed; start over.
    if std::fs::metadata(&part).is_ok_and(|m| m.len() > w.size) {
        std::fs::remove_file(&part)?;
    }
    let curl = |url: &str| {
        Command::new("curl")
            // Fail fast on a dead connection or a download that stalls under 1 KB/s for 2 min,
            // rather than hanging an image build forever.
            .args([
                "-fL",
                "--retry",
                "3",
                "-C",
                "-",
                "--connect-timeout",
                "30",
                "--speed-limit",
                "1024",
                "--speed-time",
                "120",
                "-#",
                "-o",
            ])
            .arg(&part)
            .arg(url)
            .status()
            .map(|s| s.code())
            .context("run curl")
    };
    let mut done = false;
    for url in w.urls {
        let host = url.split('/').nth(2).unwrap_or(url);
        log!(
            "downloading {} from {host} ({:.1} GB, resumable)",
            w.what,
            w.size as f64 / 1e9
        );
        match crate::fetch::in_pieces(url, &part, Some(w.sha256)) {
            Ok(true) => {
                done = true;
                break;
            }
            Ok(false) => {}
            Err(e) => {
                log!("download from {host} failed: {e:#}");
                continue;
            }
        }
        let mut code = curl(url)?;
        // 33: the mirror ignores range requests, so the partial file can't be resumed.
        if code == Some(33) {
            let _ = std::fs::remove_file(&part);
            code = curl(url)?;
        }
        if code == Some(0) {
            done = true;
            break;
        }
        log!("download from {host} failed");
    }
    if !done {
        bail!(
            "downloading the Windows ISO failed; rerun to resume, or pass --iso <Windows {} ISO> instead",
            windows_arch(Arch::HOST)
        );
    }
    let size = std::fs::metadata(&part)?.len();
    if size != w.size {
        bail!(
            "Windows ISO download is {size} bytes, expected {}; rerun to resume",
            w.size
        );
    }
    log!("verifying the Windows ISO checksum");
    if sha256_file(&part)? != w.sha256 {
        let _ = std::fs::remove_file(&part);
        bail!("Windows ISO checksum mismatch; the partial file was removed, rerun to retry");
    }
    std::fs::rename(&part, &dest)?;
    Ok(dest)
}

fn build_windows(inst: &Instance, iso: &Path) -> Result<()> {
    let iso = std::fs::canonicalize(iso)?;
    let setup = inst.dir.join("setup.img");
    if crate::host::emulated() {
        // First, as it downloads things: that failing says nothing about the disk.
        windows_setup_img(&setup, true)?;
        blank_disk(inst)?;
        log!("copying Windows' files to its disk");
        let why = match crate::wim::fill(inst, &iso) {
            Ok(()) => match install_windows(inst, &iso, &setup, true) {
                // fill.cmd shuts the VM down if it can't go on.
                Err(e) if !inst.running() => format!("Windows can't be started from them ({e:#})"),
                done => return done,
            },
            Err(e) => format!("{e:#}"),
        };
        log!("Windows Setup will copy them, which takes over an hour longer: {why}");
    }
    windows_setup_img(&setup, false)?;
    blank_disk(inst)?;
    install_windows(inst, &iso, &setup, false)
}

fn blank_disk(inst: &Instance) -> Result<()> {
    let disk = inst.disk();
    let args = [
        "create",
        "-q",
        "-f",
        "qcow2",
        &disk.to_string_lossy(),
        "64G",
    ];
    run("qemu-img", &args)
}

/// Install Windows from `iso`; what its Setup reads besides is in `setup`. If the disk is
/// `filled` (see `wim`), only what is left to do.
fn install_windows(inst: &Instance, iso: &Path, setup: &Path, filled: bool) -> Result<()> {
    qemu::create_vars(&inst.vars())?;
    let extra = vec![
        "-drive".to_string(),
        format!("file={},id=setup,format=raw,if=none", setup.display()),
        "-device".into(),
        "usb-storage,drive=setup,removable=on".into(),
        "-drive".into(),
        format!(
            "file={},id=boot,format=raw,readonly=on,media=cdrom,if=none",
            iso.display()
        ),
        "-device".into(),
        "usb-storage,drive=boot,bootindex=9,removable=on".into(),
    ];
    qemu::start_windows_installer(inst, &extra)?;
    answer_cd_prompt(inst);
    if crate::host::emulated() {
        log!(
            "installing Windows in software emulation, as there is no KVM: this takes {}",
            if filled { "about an hour" } else { "hours" }
        );
    } else {
        log!("installing Windows (~14 min)");
    }
    // Under nested virtualization an install can take over 90 minutes.
    let took = wait_ready(
        inst,
        Duration::from_secs(3 * 3600) * crate::host::patience(),
    )?;
    log!("{} ready in {}s", inst.name, took.as_secs());
    Ok(())
}

/// Answer the ISO's "Press any key to boot from CD" prompt. Keys go only in the few seconds
/// after the firmware starts the ISO: once Setup's window is up, Enter lands on its Cancel
/// button, and a cached ISO gets there in about 10 s.
fn answer_cd_prompt(inst: &Instance) {
    let serial = inst.dir.join("serial.log");
    let started = || {
        std::fs::read(&serial).is_ok_and(|b| {
            String::from_utf8_lossy(&b)
                .lines()
                .any(|l| l.contains("BdsDxe: starting") && l.contains("USB"))
        })
    };
    for _ in 0..120 * crate::host::patience() {
        if started() {
            break;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    for _ in 0..6 {
        let _ = qemu::Qmp::connect(inst).and_then(|mut q| q.send_key("ret"));
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// Red Hat's virtio-win drivers, as packaged (and tested) by dockur for its Windows containers.
struct Virtio {
    version: &'static str,
    url: &'static str,
    sha256: &'static str,
    /// The folder each driver keeps its Windows 11 files in.
    folder: &'static str,
}

const fn virtio(arch: Arch) -> Virtio {
    match arch {
        Arch::Arm64 => Virtio {
            version: "0.1.285",
            url: "https://github.com/qemus/virtiso-arm/releases/download/v0.1.285-1/virtio-win-0.1.285.tar.xz",
            sha256: "c6712f8d5730c09c1212be9fc3baa18b78534f3c8c136cf02b2cca46515ca310",
            folder: "w11/ARM64",
        },
        Arch::X86_64 => Virtio {
            version: "1.9.61",
            url: "https://github.com/qemus/virtiso-whql/releases/download/v1.9.61-0/virtio-win-1.9.61.tar.xz",
            sha256: "2d022c24909eff556e9025d5be688a211ac2a2b774d2cc0fdd6e41df23967b4f",
            folder: "w11/amd64",
        },
    }
}

const VIRTIO_DRIVERS: [&str; 9] = [
    "Balloon",
    "NetKVM",
    "viogpudo",
    "vioinput",
    "viomem",
    "viorng",
    "vioscsi",
    "vioserial",
    "viostor",
];

/// The virtio drivers, downloaded and unpacked once into the cache.
fn virtio_drivers() -> Result<PathBuf> {
    let virtio = virtio(Arch::HOST);
    // Not `with_extension` below: the version's last number would count as one.
    let name = format!("virtio-win-{}", virtio.version);
    let dir = cache_dir().join(&name);
    if dir.is_dir() {
        return Ok(dir);
    }
    // Every Windows image shares them, and builds of different images run in parallel.
    let _lock = crate::instance::lock(
        &cache_dir().join(".virtio.lock"),
        Some("waiting for another build's virtio driver download"),
    )?;
    if dir.is_dir() {
        return Ok(dir);
    }
    let archive = cache_dir().join(format!("{name}.tar.xz"));
    log!("downloading the virtio drivers for Windows");
    run(
        "curl",
        &[
            "-fsSL",
            "--connect-timeout",
            "30",
            "--speed-limit",
            "1024",
            "--speed-time",
            "120",
            "-o",
            &archive.to_string_lossy(),
            virtio.url,
        ],
    )?;
    if sha256_file(&archive)? != virtio.sha256 {
        let _ = std::fs::remove_file(&archive);
        bail!("virtio driver checksum mismatch");
    }
    let tmp = cache_dir().join(format!("{name}.tmp"));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp)?;
    run(
        "tar",
        &[
            "-xJf",
            &archive.to_string_lossy(),
            "-C",
            &tmp.to_string_lossy(),
        ],
    )?;
    // The archive's folders are read-only, which would stop `rm -rf ~/.agentpc`.
    run("chmod", &["-R", "u+w", &tmp.to_string_lossy()])?;
    std::fs::rename(&tmp, &dir)?;
    std::fs::remove_file(&archive)?;
    Ok(dir)
}

/// What Windows Setup reads next to the ISO, by path: the answer file, the drivers it needs to
/// see the virtio disk and network, and the first-logon payload. If its disk is `filled` (see
/// `wim`), also what has it start that.
fn windows_setup_files(filled: bool) -> Result<Vec<(String, Vec<u8>)>> {
    let drivers = virtio_drivers()?;
    let mut answers = windows_answers(Arch::HOST);
    let mut files = vec![];
    if filled {
        answers = start_filled(&answers)?;
        files.push((
            "fill.cmd".to_string(),
            WIN_FILL.replace('\n', "\r\n").into(),
        ));
    }
    files.push(("Autounattend.xml".to_string(), answers.into_bytes()));
    for name in VIRTIO_DRIVERS {
        let src = drivers.join(name).join(virtio(Arch::HOST).folder);
        for e in std::fs::read_dir(&src).with_context(|| format!("read {}", src.display()))? {
            let e = e?;
            if !e.file_type()?.is_file() {
                continue;
            }
            let file = e.file_name().to_string_lossy().into_owned();
            let body = std::fs::read(e.path())?;
            // The display driver waits for SetupComplete.cmd: installed during setup, it
            // can disrupt the steps that follow.
            if name != "viogpudo" {
                files.push((format!("$WinPEDriver$/{name}/{file}"), body.clone()));
            }
            files.push((format!("$OEM$/$$/Drivers/{name}/{file}"), body));
        }
    }
    files.push((
        "$OEM$/$$/Setup/Scripts/SetupComplete.cmd".into(),
        WIN_SETUP_COMPLETE.into(),
    ));
    let network = crate::hostnet::windows_first_logon();
    // Not on a Mac or an ARM64 Linux computer with KVM, where no image was built this way yet.
    let ssh_server = if crate::host::emulated() {
        Some(windows_ssh_server()?)
    } else if Arch::HOST == Arch::X86_64 {
        windows_ssh_server()
            .inspect_err(|e| log!("{e:#}; Windows Update installs its SSH server instead (slow)"))
            .ok()
    } else {
        None
    };
    for (name, body) in windows_oem(Arch::HOST) {
        let body = match name {
            "setup.ps1" => windows_setup_here(&body, network.is_some(), ssh_server.is_some())?,
            _ => body,
        };
        files.push((format!("$OEM$/$1/OEM/{name}"), body.into_bytes()));
    }
    if let Some(script) = network {
        files.push(("$OEM$/$1/OEM/host-network.ps1".into(), script.into_bytes()));
    }
    if let Some(archive) = ssh_server {
        files.push(("$OEM$/$1/OEM/OpenSSH.zip".into(), std::fs::read(archive)?));
    }
    files.push((
        "$OEM$/$1/OEM/authorized_keys".into(),
        std::fs::read(public_key()).context("read SSH public key")?,
    ));
    Ok(files)
}

/// Microsoft's OpenSSH for Windows, downloaded once into the cache. Windows Update, where it comes from
/// otherwise, needs 10 minutes for it, and refuses a proxy that signs with a certificate of its own.
fn windows_ssh_server() -> Result<PathBuf> {
    const VERSION: &str = "v9.5.0.0p1-Beta";
    let (file, sha256) = match Arch::HOST {
        Arch::Arm64 => (
            "OpenSSH-ARM64.zip",
            "e6a7e39266485eb98ce5396c61a9931e7826502c71bf5234dfdda5bee3882f23",
        ),
        Arch::X86_64 => (
            "OpenSSH-Win64.zip",
            "bd48fe985d400402c278c485db20e6a82bc4c7f7d8e0ef5a81128f523096530c",
        ),
    };
    let archive = cache_dir().join(format!("{VERSION}-{file}"));
    let _lock = crate::instance::lock(
        &cache_dir().join(".openssh.lock"),
        Some("waiting for another build's OpenSSH download"),
    )?;
    if archive.exists() && sha256_file(&archive)? == sha256 {
        return Ok(archive);
    }
    log!("downloading OpenSSH for Windows");
    let part = archive.with_extension("part");
    run(
        "curl",
        &[
            "-fsSL",
            "--retry",
            "3",
            "--connect-timeout",
            "30",
            "--speed-limit",
            "1024",
            "--speed-time",
            "120",
            "-o",
            &part.to_string_lossy(),
            &format!(
                "https://github.com/PowerShell/Win32-OpenSSH/releases/download/{VERSION}/{file}"
            ),
        ],
    )?;
    ensure!(
        sha256_file(&part)? == sha256,
        "OpenSSH for Windows: checksum mismatch"
    );
    std::fs::rename(&part, &archive)?;
    Ok(archive)
}

/// `setup.ps1` for a build on this computer: one that first takes its `network` settings, or finds
/// its `ssh_server` in C:\OEM. Not in the file itself, which would mark every existing image outdated.
fn windows_setup_here(script: &str, network: bool, ssh_server: bool) -> Result<String> {
    const FIRST: &str = "# Cosmetic: a machine-wide policy";
    const SSH: &str =
        "    Add-WindowsCapability -Online -Name OpenSSH.Server~~~~0.0.1.0 | Out-Null\n";
    ensure!(
        script.contains(FIRST) && script.contains(SSH),
        "the Windows setup has another form"
    );
    let mut script = script.to_string();
    if network {
        let take = "Invoke-Critical 'the network settings of the computer agentpc runs on' {\n    \
                    & C:\\OEM\\host-network.ps1\n    \
                    Remove-Item C:\\OEM\\host-network.ps1\n}\n\n";
        script = script.replacen(FIRST, &format!("{take}{FIRST}"), 1);
    }
    if ssh_server {
        let install = r#"    tar.exe -xf C:\OEM\OpenSSH.zip -C $env:ProgramFiles
    Assert-Exit 'unpacking OpenSSH'
    Remove-Item C:\OEM\OpenSSH.zip
    Get-Item "$env:ProgramFiles\OpenSSH-*" | Rename-Item -NewName OpenSSH
    & "$env:ProgramFiles\OpenSSH\install-sshd.ps1"
    New-Item -Path 'HKLM:\SOFTWARE\OpenSSH' -Force | Out-Null
"#;
        script = script.replacen(SSH, install, 1);
    }
    Ok(script)
}

/// `prepare.ps1`, which checks the SSH server's settings with the one that runs: `windows_ssh_server`
/// isn't where Windows' own is.
fn windows_prepare_here(script: &str) -> String {
    script.replace(
        r#""$env:windir\System32\OpenSSH\sshd.exe""#,
        r#"(Get-CimInstance Win32_Service -Filter "Name='sshd'").PathName.Trim('"')"#,
    )
}

/// The answer file whose first command in Windows PE starts the Windows that is on the disk. No
/// other follows if it works.
fn start_filled(answers: &str) -> Result<String> {
    const FIRST: &str = "reg.exe add \"HKLM\\SYSTEM\\Setup\\LabConfig\" /v BypassTPMCheck";
    let at = answers
        .find(FIRST)
        .context("the answer file has no first command")?;
    let command = "<Order>1</Order>\n          <Path>cmd.exe /c for %d in (C D E F G H I J) do \
                   if exist %d:\\fill.cmd call %d:\\fill.cmd</Path>\n        \
                   </RunSynchronousCommand>\n        \
                   <RunSynchronousCommand wcm:action=\"add\">\n          ";
    let (before, after) = answers.split_at(at);
    let start = before
        .rfind("<Order>1</Order>")
        .context("the answer file's first command has no number")?;
    // Commands run by number: the others move one on.
    let end = after.find("</RunSynchronous>").context("no last command")?;
    let mut others = format!("{}{}", &before[start..], &after[..end]);
    for n in (1..=others.matches("<Order>").count()).rev() {
        others = others.replace(
            &format!("<Order>{n}</Order>"),
            &format!("<Order>{}</Order>", n + 1),
        );
    }
    Ok(format!(
        "{}{command}{others}{}",
        &before[..start],
        &after[end..]
    ))
}

/// Write setup.img, the FAT disk Windows Setup reads next to the ISO.
fn windows_setup_img(img: &Path, filled: bool) -> Result<()> {
    let files = windows_setup_files(filled)?;
    if !crate::host::MACOS {
        return fat_disk(img, "SETUP", 64 << 20, &files).context("write the Windows setup disk");
    }
    std::fs::File::create(img)?.set_len(64 << 20)?;
    let out = Command::new("hdiutil")
        .args([
            "attach",
            "-nomount",
            "-imagekey",
            "diskimage-class=CRawDiskImage",
        ])
        .arg(img)
        .output()
        .context("run hdiutil")?;
    if !out.status.success() {
        bail!(
            "hdiutil attach {} failed: {}",
            img.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let dev = String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .next()
        .context("hdiutil attach: no device")?
        .to_string();
    let mnt = img.with_extension("mnt");
    let filled = (|| -> Result<()> {
        let quiet = |cmd: &str, args: &[&str]| -> Result<()> {
            let o = Command::new(cmd)
                .args(args)
                .output()
                .with_context(|| format!("run {cmd}"))?;
            if !o.status.success() {
                bail!(
                    "{cmd} failed: {}",
                    String::from_utf8_lossy(&o.stderr).trim()
                );
            }
            Ok(())
        };
        // One sector per cluster keeps a 64 MB volume above FAT32's minimum cluster count.
        quiet("newfs_msdos", &["-F", "32", "-c", "1", "-v", "SETUP", &dev])?;
        std::fs::create_dir_all(&mnt)?;
        quiet(
            "diskutil",
            &["mount", "-mountPoint", &mnt.to_string_lossy(), &dev],
        )?;
        for (path, body) in &files {
            let dest = mnt.join(path);
            std::fs::create_dir_all(dest.parent().unwrap_or(&mnt))?;
            std::fs::write(&dest, body).with_context(|| format!("write {path}"))?;
        }
        // FAT can't hold macOS xattrs, so they'd land as ._* files and ship to the guest.
        let _ = Command::new("dot_clean").arg("-m").arg(&mnt).status();
        Ok(())
    })();
    let detached = Command::new("hdiutil")
        .args(["detach", &dev])
        .stdout(Stdio::null())
        .status();
    let _ = std::fs::remove_dir(&mnt);
    filled?;
    if !detached.is_ok_and(|s| s.success()) {
        bail!("hdiutil detach {dev} failed");
    }
    Ok(())
}

/// Write `img`, a FAT disk of `size` bytes named `label` holding `files` by path: a setup disk
/// made without the operating system's own tools.
pub(crate) fn fat_disk(
    img: &Path,
    label: &str,
    size: usize,
    files: &[(String, Vec<u8>)],
) -> Result<()> {
    use std::io::Write;
    let mut name = [b' '; 11];
    name[..label.len()].copy_from_slice(label.as_bytes());
    let mut disk = vec![0u8; size];
    let mut format = fatfs::FormatVolumeOptions::new().volume_label(name);
    // One sector per cluster keeps a 64 MB volume above FAT32's minimum cluster count.
    if size >= 64 << 20 {
        format = format
            .fat_type(fatfs::FatType::Fat32)
            .bytes_per_cluster(512);
    }
    fatfs::format_volume(std::io::Cursor::new(&mut disk[..]), format)?;
    let fs = fatfs::FileSystem::new(std::io::Cursor::new(&mut disk[..]), fatfs::FsOptions::new())?;
    for (path, body) in files {
        let mut dir = fs.root_dir();
        let mut parts: Vec<&str> = path.split('/').collect();
        let name = parts.pop().unwrap_or_default();
        for part in parts {
            // Opens the directory if it is there already.
            dir = dir.create_dir(part)?;
        }
        let mut f = dir.create_file(name)?;
        f.write_all(body).with_context(|| format!("write {path}"))?;
        f.flush()?;
    }
    fs.unmount()?;
    fix_dot_entries(&mut disk);
    std::fs::write(img, disk)?;
    Ok(())
}

/// Put each folder's `.` and `..` entries where FAT wants them: first, without the long names
/// `fatfs` gives them, and with 0 for a parent that is the FAT32 root (cluster 2).
pub(crate) fn fix_dot_entries(disk: &mut [u8]) {
    // Older kinds of FAT have a size for their tables here, and no cluster for the root.
    let fat32 = disk[22..24] == [0, 0];
    for sector in disk.as_chunks_mut::<512>().0 {
        // A long name's entry (attributes 0x0f), the short one, then the same for `..`.
        if !(sector.starts_with(b"\x41.\0\0")
            && sector[11] == 0x0f
            && &sector[32..43] == b".          "
            && &sector[96..107] == b"..         ")
        {
            continue;
        }
        sector.copy_within(32..64, 0);
        sector.copy_within(96..128, 32);
        // The cluster's low and high halves are at 26 and 20 of an entry.
        if fat32 && sector[32 + 26..32 + 28] == [2, 0] && sector[32 + 20..32 + 22] == [0, 0] {
            sector[32 + 26] = 0;
        }
        // Deleted entries.
        sector[64] = 0xe5;
        sector[96] = 0xe5;
    }
}

/// Write the disk cloud-init reads Ubuntu's first-boot setup from. It looks for the name `cidata`
/// on an ISO or a FAT disk.
/// `network`, for a Linux computer only, is a script beside them: cloud-init keeps a copy of the
/// user data in the image, where this must not be.
fn ubuntu_seed(inst: &Instance, user_data: &str, network: Option<&str>) -> Result<PathBuf> {
    let meta_data = "instance-id: ubuntu-agent\nlocal-hostname: ubuntu-agent\n";
    if crate::container::wanted(inst.os) {
        let dir = crate::container::seed_dir(inst);
        std::fs::create_dir_all(&dir)?;
        for (name, text) in [("user-data", user_data), ("meta-data", meta_data)] {
            std::fs::write(dir.join(name), text)?;
        }
        return Ok(dir);
    }
    if !crate::host::MACOS {
        let img = inst.dir.join("seed.img");
        let files: Vec<_> = [("user-data", user_data), ("meta-data", meta_data)]
            .into_iter()
            .chain(network.map(|text| ("network.sh", text)))
            .map(|(name, text)| (name.to_string(), text.as_bytes().to_vec()))
            .collect();
        fat_disk(&img, "CIDATA", 1 << 20, &files).context("write the first-boot setup disk")?;
        return Ok(img);
    }
    let seed = inst.dir.join("seed");
    std::fs::create_dir_all(&seed)?;
    std::fs::write(seed.join("user-data"), user_data)?;
    std::fs::write(seed.join("meta-data"), meta_data)?;
    let iso = inst.dir.join("seed.iso");
    run(
        "hdiutil",
        &[
            "makehybrid",
            "-quiet",
            "-iso",
            "-joliet",
            "-default-volume-name",
            "cidata",
            "-o",
            &iso.to_string_lossy(),
            &seed.to_string_lossy(),
        ],
    )?;
    Ok(iso)
}

/// What a build's first boot does before all else where VMs are emulated, in cloud-init's `bootcmd`:
/// - leave out what takes minutes there and an agent's VM doesn't need: what Ubuntu runs after each
///   `apt update` and `apt install` (the index behind "command not found" hints alone takes 2 min;
///   notices, the software center's catalog, which services to restart), the manual pages' index,
///   and services that look for snaps, multipath disks and news at each boot;
/// - let the kernel read the time from the processor. It distrusts an emulated one's clock and
///   asks a device instead, which leaves the guest's code each time.
const EMULATED_FIRST_BOOT: &str = "cd /etc/apt/apt.conf.d && rm -f 20apt-esm-hook.conf 20packagekit \
     50appstream 50command-not-found 99needrestart 99update-notifier; \
     rm -f /var/lib/man-db/auto-update; \
     echo force-unsafe-io > /etc/dpkg/dpkg.cfg.d/agentpc-emulated; \
     systemctl mask --now --no-block snapd.service snapd.socket snapd.seeded.service \
     multipathd.service multipathd.socket pollinate.service motd-news.timer; \
     echo GRUB_CMDLINE_LINUX_DEFAULT=\\\"\\$GRUB_CMDLINE_LINUX_DEFAULT tsc=reliable\\\" \
     > /etc/default/grub.d/99-agentpc-emulated.cfg; update-grub";

/// Runs `ubuntu_seed`'s network script in a build's first boot.
const NETWORK_FIRST_BOOT: &str = "if [ -f /run/agentpc/network.sh ]; then sh /run/agentpc/network.sh; else \
     d=$(mktemp -d) && mount -o ro /dev/disk/by-label/CIDATA $d && sh $d/network.sh; umount $d; fi";

/// Written by a build's first boot when it can't make an image.
const FAILED: &str = "/var/lib/cloud/agent-failed";

/// The cloud-init user data for one build. What differs from the file is only here, as images
/// made with another version of it count as outdated (`base_setup_id`): the key, what `first` runs
/// before anything is downloaded, and a file that ends the wait when the desktop driver could
/// not be installed.
fn first_boot(user_data: &str, key: &str, first: &[&str]) -> Result<String> {
    let edit = |text: String, from: &str, to: String| {
        if !text.contains(from) {
            bail!("the first-boot setup has no {from:?}");
        }
        Ok(text.replacen(from, &to, 1))
    };
    let text = user_data.replace("__SSH_KEY__", &format!("\"{key}\""));
    // A JSON string is a YAML one, on one line.
    let mut bootcmd = String::new();
    for command in first {
        bootcmd += &format!("  - {}\n", serde_json::to_string(command)?);
    }
    let text = if first.is_empty() {
        text
    } else {
        edit(
            text,
            "\npackage_update: ",
            format!("\nbootcmd:\n{bootcmd}\npackage_update: "),
        )?
    };
    edit(
        text,
        "rm -rf \"$d\"' || exit 1\n",
        format!("rm -rf \"$d\"' || {{ touch {FAILED}; exit 1; }}\n"),
    )
}

/// Fail if a build's first boot gave up.
fn check_first_boot(inst: &Instance) -> Result<()> {
    let out = crate::ops::ssh_within(
        inst,
        &format!(
            "test -e {FAILED} && grep -v '^ci-info' /var/log/cloud-init-output.log | tail -n 15"
        ),
        Duration::from_secs(60),
    );
    match out {
        Some(out) if out.status.success() => bail!(
            "installing cua-driver, the desktop control server, failed in the build's VM; the end \
             of its log:\n{}",
            String::from_utf8_lossy(&out.stdout).trim()
        ),
        _ => Ok(()),
    }
}

fn build_ubuntu(inst: &Instance) -> Result<()> {
    let version = inst.image.release();
    let arch = Arch::HOST.dpkg();
    let file = format!("ubuntu-{version}-server-cloudimg-{arch}.img");
    let base = cache_dir().join(&file);
    // A release's plain and x86apps images start from the same file.
    let lock = crate::instance::lock(
        &cache_dir().join(format!(".{file}.lock")),
        Some("waiting for another build's Ubuntu download"),
    )?;
    if !base.is_file() {
        log!("downloading the Ubuntu {version} cloud image");
        let url = format!("https://cloud-images.ubuntu.com/releases/{version}/release/{file}");
        let part = base.with_extension("img.part");
        let _ = std::fs::remove_file(&part);
        if !crate::fetch::in_pieces(&url, &part, None)?
            && run(
                "curl",
                &[
                    "-fsSL",
                    "--connect-timeout",
                    "30",
                    "--speed-limit",
                    "1024",
                    "--speed-time",
                    "120",
                    "-o",
                    &part.to_string_lossy(),
                    &url,
                ],
            )
            .is_err()
        {
            bail!(
                "no Ubuntu {version} cloud image for {arch}; releases are listed at \
                 https://cloud-images.ubuntu.com/releases/"
            );
        }
        std::fs::rename(&part, &base)?;
    }
    drop(lock);
    // Relative backing path so $AGENTPC_HOME can move; promote flattens it anyway.
    run(
        "qemu-img",
        &[
            "create",
            "-q",
            "-f",
            "qcow2",
            "-b",
            &format!("../../cache/{file}"),
            "-F",
            "qcow2",
            "-o",
            BUILD_DISK,
            &inst.disk().to_string_lossy(),
            // The disk size t3os asks for.
            if inst.image.t3os() { "64G" } else { "40G" },
        ],
    )?;
    qemu::create_vars(&inst.vars())?;

    let pubkey = std::fs::read_to_string(public_key()).context("read SSH public key")?;
    let network = crate::hostnet::first_boot();
    let mut first = vec![];
    if network.is_some() {
        first.push(NETWORK_FIRST_BOOT);
    }
    if crate::container::emulated(inst.os) {
        first.push(EMULATED_FIRST_BOOT);
    }
    let user_data = first_boot(&ubuntu_user_data(Arch::HOST), pubkey.trim(), &first)?;
    let seed = ubuntu_seed(inst, &user_data, network.as_deref())?;
    qemu::start(
        inst,
        // Not used by a container, which finds a folder.
        &[
            "-drive".into(),
            format!("file={},if=virtio,format=raw,readonly=on", seed.display()),
        ],
    )?;
    let patience = crate::container::patience(inst.os);
    log!("provisioning Ubuntu (~{} min)", 3 * patience);
    let took = crate::ops::wait_ready_unless(
        inst,
        Duration::from_secs(2700) * patience,
        check_first_boot,
    )?;
    log!("{} ready in {}s", inst.name, took.as_secs());
    Ok(())
}

/// Bytes a file occupies on disk (a qcow2 is sparse; its length overstates it).
pub(crate) fn allocated(p: &Path) -> u64 {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(p).map(|m| m.blocks() * 512).unwrap_or(0)
}

/// Bytes that `flatten`ing the disk at `p` writes: none for macOS's, which are APFS clones.
fn copy_size(os: Os, p: &Path) -> u64 {
    if os.in_vz() { 0 } else { allocated(p) }
}

/// Wait up to 30 min for `need` free bytes, so a long build isn't thrown away when the
/// disk fills up (macOS can reclaim tens of GB for updates mid-build). Errs if it never frees.
fn wait_for_space(need: u64, what: &str) -> Result<()> {
    let deadline = std::time::Instant::now() + Duration::from_secs(1800);
    let mut told = false;
    loop {
        let free = crate::instance::free_disk_bytes(&home()).unwrap_or(u64::MAX);
        if free >= need {
            return Ok(());
        }
        let (need_gb, free_gb) = (need.div_ceil(1 << 30), free >> 30);
        if std::time::Instant::now() > deadline {
            bail!("not enough disk space to {what}: need ~{need_gb} GB, {free_gb} GB free");
        }
        if !told {
            log!(
                "need ~{need_gb} GB free to {what}, only {free_gb} GB; free some space and it continues (waiting up to 30 min)"
            );
            told = true;
        }
        std::thread::sleep(Duration::from_secs(15));
    }
}

/// Freeze the cleanly shut-down build disk as the image (flattened, read-only).
fn promote_image(inst: &Instance) -> Result<()> {
    let image = &inst.image;
    qemu::stop(inst)?;
    log!("writing the {image} image");
    let (disk, vars) = (image.disk(), image.vars());
    let tmp = disk.with_extension(format!("{}.tmp", image.os.disk_ext()));
    wait_for_space(
        copy_size(image.os, &inst.disk()) + (1 << 30),
        &format!("write the {image} image"),
    )?;
    // The old image stays usable until the new one is written whole.
    flatten(inst, &tmp)?;
    let vars_tmp = vars.with_extension("fd.tmp");
    std::fs::copy(inst.vars(), &vars_tmp)?;
    if image.os.in_vz() {
        // Belongs to the new disk only, so the old one goes first (see promote_files),
        // and before it its snapshot, which would resume the previous build.
        image.remove_snapshot();
        let _ = std::fs::remove_file(&disk);
        let _ = std::fs::remove_file(image.identity());
        std::fs::copy(inst.identity(), image.identity())?;
    }
    promote_files(&tmp, &vars_tmp, &disk, &vars, &image.snapshot_files())?;
    std::fs::remove_dir_all(&inst.dir)?;
    let size = std::fs::metadata(&disk)?.len() as f64 / 1e9;
    log!("{image} image ready ({size:.1} GB)");
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn an_image_is_up_to_date_only_once_its_snapshot_is_whole() {
        let dir = std::env::temp_dir().join(format!("agentpc-finish-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let [tmp, disk, vars, state, info_file] =
            ["tmp", "disk", "vars", "state", "info"].map(|f| dir.join(f));
        let info = super::ImageInfo {
            guest_scripts: "new".into(),
            ..Default::default()
        };
        let finish = || super::finish_snapshot(&tmp, [&disk, &vars, &state], &info_file, &info);
        std::fs::write(&disk, "").unwrap();
        std::fs::write(&info_file, "old").unwrap();
        // The memory was never saved, then the disk's vars are missing.
        assert!(finish().is_err());
        std::fs::write(&tmp, "memory").unwrap();
        assert!(finish().is_err());
        assert_eq!(std::fs::read_to_string(&info_file).unwrap(), "old");
        std::fs::write(&tmp, "memory").unwrap();
        std::fs::write(super::machine_file(&tmp), "pc").unwrap();
        std::fs::write(&vars, "").unwrap();
        finish().unwrap();
        let info = std::fs::read_to_string(&info_file).unwrap();
        assert!(info.contains(r#""guest_scripts": "new""#), "{info}");
        assert_eq!(std::fs::read_to_string(&state).unwrap(), "memory");
        assert!(super::machine_file(&state).exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_build_edits_the_first_boot_setup_not_its_file() {
        let file = super::ubuntu_user_data(super::Arch::X86_64);
        let made = |first: &[&str]| super::first_boot(&file, "ssh-ed25519 K", first);
        let text = made(&[]).unwrap();
        assert!(text.contains("ssh_authorized_keys: [\"ssh-ed25519 K\"]"));
        assert!(text.contains("|| { touch /var/lib/cloud/agent-failed; exit 1; }\n"));
        assert!(!text.contains("bootcmd:"));
        let text = made(&[super::NETWORK_FIRST_BOOT, super::EMULATED_FIRST_BOOT]).unwrap();
        let (_, list) = text.split_once("\nbootcmd:\n").unwrap();
        let (list, _) = list.split_once("\n\npackage_update: true\n").unwrap();
        let ran: Vec<String> = list
            .lines()
            .map(|l| serde_json::from_str(l.strip_prefix("  - ").unwrap()).unwrap())
            .collect();
        assert_eq!(ran[0], super::NETWORK_FIRST_BOOT);
        let grub =
            r#"echo GRUB_CMDLINE_LINUX_DEFAULT=\"\$GRUB_CMDLINE_LINUX_DEFAULT tsc=reliable\" >"#;
        assert!(ran[1].contains(grub), "{}", ran[1]);
        assert!(super::first_boot("packages:", "K", &["x"]).is_err());
    }

    #[test]
    fn only_copies_that_take_space_are_counted() {
        use super::{Os, allocated, copy_size};
        let file = std::env::temp_dir().join(format!("agentpc-space-{}", std::process::id()));
        std::fs::write(&file, vec![1u8; 1 << 20]).unwrap();
        let macos = if crate::host::MACOS {
            0
        } else {
            allocated(&file)
        };
        assert_eq!(copy_size(Os::Macos, &file), macos);
        assert_eq!(copy_size(Os::Windows, &file), allocated(&file));
        std::fs::remove_file(&file).unwrap();
    }

    #[test]
    fn a_snapshot_disk_holds_only_what_differs_from_the_image() {
        use super::{Unpacking, allocated, has_compressed_clusters, write_snapshot_disk};
        let tool = |cmd: &str, args: &[&str]| {
            let out = std::process::Command::new(cmd).args(args).output().ok()?;
            assert!(out.status.success(), "{cmd} {args:?}: {out:?}");
            Some(String::from_utf8_lossy(&out.stdout).into_owned())
        };
        if tool("qemu-img", &["--version"]).is_none() || tool("qemu-io", &["--version"]).is_none() {
            eprintln!("no qemu-img and qemu-io here; skipped");
            return;
        }
        let home = std::env::temp_dir().join(format!("agentpc-delta-{}", std::process::id()));
        let (images, vm) = (home.join("images"), home.join("instances/_snap-x"));
        std::fs::create_dir_all(&images).unwrap();
        std::fs::create_dir_all(&vm).unwrap();
        let at = |p: &std::path::Path| p.to_string_lossy().into_owned();
        let (plain, packed) = (images.join("plain.qcow2"), images.join("packed.qcow2"));
        tool(
            "qemu-img",
            &["create", "-q", "-f", "qcow2", &at(&plain), "64M"],
        );
        tool("qemu-io", &["-c", "write -P 5 0 32M", &at(&plain)]);
        tool(
            "qemu-img",
            &["convert", "-c", "-O", "qcow2", &at(&plain), &at(&packed)],
        );
        assert!(!has_compressed_clusters(&plain) && has_compressed_clusters(&packed));
        assert!(has_compressed_clusters(&images.join("missing.qcow2")));

        for base in [&plain, &packed] {
            let name = base.file_name().unwrap().to_string_lossy().into_owned();
            let (overlay, out) = (
                vm.join(format!("over-{name}")),
                images.join(format!("snap-{name}")),
            );
            let rel = format!("../../images/{name}");
            tool(
                "qemu-img",
                &[
                    "create",
                    "-q",
                    "-f",
                    "qcow2",
                    "-b",
                    &rel,
                    "-F",
                    "qcow2",
                    &at(&overlay),
                ],
            );
            // New data, and zeros where the image has data: both must carry over.
            let io = ["-c", "write -P 9 1M 2M", "-c", "write -z 8M 1M"];
            tool("qemu-io", &[&io[..], &[&at(&overlay)]].concat());
            // A compressed one is replaced first, by the same disk uncompressed.
            tool("qemu-img", &["compare", &at(&plain), &at(base)]);
            let unpacking = Unpacking::of(base);
            assert_eq!(unpacking.is_some(), base == &packed);
            assert!(unpacking.is_none_or(|u| u.finish(base)));
            assert!(!has_compressed_clusters(base), "VMs read it uncompressed");
            assert!(base.metadata().unwrap().permissions().readonly() == (base == &packed));
            write_snapshot_disk(&overlay, base, &out).unwrap();
            tool("qemu-img", &["compare", &at(&overlay), &at(&out)]);
            let info = tool("qemu-img", &["info", "--output=json", &at(&out)]).unwrap();
            let info: serde_json::Value = serde_json::from_str(&info).unwrap();
            assert_eq!(
                info["backing-filename"],
                name.as_str(),
                "relative, so it can move"
            );
            assert!(allocated(&out) < 8 << 20, "{}", allocated(&out));
        }
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn other_sizes_boot_from_the_snapshot_only_when_its_guest_setup_is_newer() {
        use super::{ImageInfo, newer_in_snapshot};
        for (base, snapshot, newer) in [
            ("aa", "bb", true),
            ("bb", "bb", false),
            // Baked before that was recorded, or never captured with it.
            ("", "bb", false),
            ("", "", false),
        ] {
            let info = ImageInfo {
                base_guest_scripts: base.into(),
                guest_scripts: snapshot.into(),
                ..Default::default()
            };
            assert_eq!(newer_in_snapshot(&info), newer, "{base:?} {snapshot:?}");
        }
    }

    #[test]
    fn a_base_is_baked_only_with_the_same_recorded_guest_setup() {
        use super::{ImageInfo, baked_with};
        // Info written before the field existed (or by a pusher that predates it): bake.
        let mut v = serde_json::to_value(ImageInfo {
            guest_scripts: "aa".into(),
            ..Default::default()
        })
        .unwrap();
        v.as_object_mut().unwrap().remove("base_guest_scripts");
        let old: ImageInfo = serde_json::from_value(v).unwrap();
        assert!(!baked_with(&old, "aa"));
        assert!(!baked_with(&ImageInfo::default(), ""));
        let info = ImageInfo {
            base_guest_scripts: "aa".into(),
            ..Default::default()
        };
        assert!(baked_with(&info, "aa"));
        assert!(!baked_with(&info, "bb"));
        // It travels with the image's config (push and pull serialize ImageInfo).
        let back: ImageInfo = serde_json::from_slice(&serde_json::to_vec(&info).unwrap()).unwrap();
        assert!(baked_with(&back, "aa"));
    }

    #[test]
    fn a_published_t3os_image_is_set_up_where_it_is_pulled() {
        use super::{ImageInfo, baked_with, guest_scripts_id, lacks_setup, published_info};
        for (name, baked) in [
            ("t3os", false),
            ("t3os-20261225", false),
            ("ubuntu-26.04", true),
        ] {
            let image: super::Image = name.parse().unwrap();
            let id = guest_scripts_id(&image);
            let info = ImageInfo {
                base_guest_scripts: id.clone(),
                ..Default::default()
            };
            let published = published_info(&image, &info);
            assert_eq!(baked_with(&published, &id), baked, "{name}");
            // No VM is made from the pulled copy until its setup ran (`clone_image_disk`).
            assert_eq!(lacks_setup(&image, Some(&published)), !baked, "{name}");
            assert_eq!(lacks_setup(&image, None), !baked, "{name}");
            assert!(!lacks_setup(&image, Some(&info)), "{name}");
        }
    }

    #[test]
    fn a_changed_t3os_setup_asks_for_a_new_image() {
        let id = |name: &str| super::base_setup_id(&name.parse().unwrap());
        assert_ne!(id("t3os"), id("ubuntu-26.04"));
        assert_eq!(id("t3os"), id("t3os-20261225"));
    }

    #[test]
    fn promotion_never_leaves_new_vars_beside_an_old_disk() {
        let dir = std::env::temp_dir().join(format!("agentpc-promote-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (disk, vars) = (dir.join("img.qcow2"), dir.join("img.vars.fd"));
        let (disk_tmp, vars_tmp) = (dir.join("img.qcow2.tmp"), dir.join("img.vars.fd.tmp"));
        std::fs::write(&disk, "old disk").unwrap();
        std::fs::write(&vars, "old vars").unwrap();
        let snapshot = [
            dir.join("img.snapshot.qcow2"),
            dir.join("img.snapshot.state"),
        ];
        // A snapshot that can't be removed stops it: the old disk must stay under it.
        std::fs::create_dir(&snapshot[0]).unwrap();
        assert!(super::promote_files(&disk_tmp, &vars_tmp, &disk, &vars, &snapshot).is_err());
        assert_eq!(std::fs::read_to_string(&disk).unwrap(), "old disk");
        std::fs::remove_dir(&snapshot[0]).unwrap();
        for p in &snapshot {
            std::fs::write(p, "of the old disk").unwrap();
        }
        // Interrupted before the vars could go in: no image at all, not the old disk.
        std::fs::write(&disk_tmp, "new disk").unwrap();
        assert!(super::promote_files(&disk_tmp, &vars_tmp, &disk, &vars, &snapshot).is_err());
        assert!(snapshot.iter().all(|p| !p.exists()));
        assert!(
            !disk.exists(),
            "an image must not exist with mismatched files"
        );
        // A whole promotion swaps both and leaves them read-only.
        std::fs::write(&vars_tmp, "new vars").unwrap();
        super::promote_files(&disk_tmp, &vars_tmp, &disk, &vars, &snapshot).unwrap();
        assert_eq!(std::fs::read_to_string(&disk).unwrap(), "new disk");
        assert_eq!(std::fs::read_to_string(&vars).unwrap(), "new vars");
        assert!(std::fs::metadata(&disk).unwrap().permissions().readonly());
        assert!(!disk_tmp.exists() && !vars_tmp.exists());
        for p in [&disk, &vars] {
            let mut perm = std::fs::metadata(p).unwrap().permissions();
            #[allow(clippy::permissions_set_readonly_false)]
            perm.set_readonly(false);
            std::fs::set_permissions(p, perm).unwrap();
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_setups_are_fitted_to_the_processor() {
        use super::*;
        // An ARM64 image keeps the fingerprint of the files as they are.
        assert_eq!(ubuntu_user_data(Arch::Arm64), UBUNTU_USER_DATA);
        assert_eq!(ubuntu_prepare(Arch::Arm64), UBUNTU_PREPARE);
        assert_eq!(arch_build(Arch::Arm64), ARCH_BUILD);
        assert_eq!(windows_answers(Arch::Arm64), WIN_AUTOUNATTEND);
        let filled = start_filled(WIN_AUTOUNATTEND).unwrap();
        let commands = &filled[..filled.find("</RunSynchronous>").unwrap()];
        let orders: Vec<_> = commands
            .split("<RunSynchronousCommand")
            .skip(1)
            .map(|c| c.split("<Order>").nth(1).unwrap().chars().next().unwrap())
            .collect();
        assert_eq!(orders, ['1', '2', '3', '4', '5']);
        assert!(commands.contains("fill.cmd") && commands.contains("BypassTPMCheck"));

        let here = windows_setup_here(WIN_SETUP, true, true).unwrap();
        assert!(here.find("host-network.ps1") < here.find("cua-driver install"));
        assert!(here.contains("install-sshd.ps1") && !here.contains("Add-WindowsCapability"));
        assert_eq!(
            windows_setup_here(WIN_SETUP, false, false).unwrap(),
            WIN_SETUP
        );
        assert!(!windows_prepare_here(WIN_PREPARE).contains("OpenSSH\\sshd.exe"));

        let rest = |t: &str| t[t.find("</RunSynchronous>").unwrap()..].to_string();
        assert_eq!(rest(&filled), rest(WIN_AUTOUNATTEND));
        assert_eq!(windows_oem(Arch::Arm64)[1].1, WIN_SETUP);
        assert_eq!(macos_setup(Arch::Arm64), crate::macos::SETUP);
        for (text, pairs) in [
            (UBUNTU_USER_DATA, UBUNTU_X86_64),
            (UBUNTU_PREPARE, UBUNTU_X86_64_PREPARE),
            (ARCH_BUILD, UBUNTU_X86_64),
            (ARCH_BUILD, ARCH_X86_64_BUILD),
            (WIN_AUTOUNATTEND, WINDOWS_X86_64),
            (WIN_SETUP, WINDOWS_X86_64_SETUP),
            (crate::macos::SETUP, MACOS_X86_64),
        ] {
            let fitted = for_arch(Arch::X86_64, text, pairs);
            for (from, to) in pairs {
                assert!(text.contains(from), "nothing to replace: {from}");
                assert!(fitted.contains(to), "not put in: {to}");
                assert!(to.contains(from) || !fitted.contains(from), "left: {from}");
            }
        }
    }

    #[test]
    fn x86apps_images_are_for_arm64_only() {
        use super::*;
        let image: Image = "ubuntu-x86apps".parse().unwrap();
        assert!(check_variant(&image, Arch::Arm64).is_ok());
        assert!(check_variant(&image, Arch::X86_64).is_err());
        assert!(check_variant(&"ubuntu".parse().unwrap(), Arch::X86_64).is_ok());
    }

    #[test]
    fn a_setup_disk_holds_its_files_under_its_name() {
        let img = std::env::temp_dir().join(format!("agentpc-fat-{}", std::process::id()));
        let long = "x".repeat(20_000);
        let files = [("user-data", long.as_str()), ("meta-data", "a")]
            .map(|(name, text)| (name.to_string(), text.as_bytes().to_vec()));
        super::fat_disk(&img, "CIDATA", 1 << 20, &files).unwrap();
        let file = std::fs::File::options()
            .read(true)
            .write(true)
            .open(&img)
            .unwrap();
        let fs = fatfs::FileSystem::new(file, fatfs::FsOptions::new()).unwrap();
        assert_eq!(fs.volume_label(), "CIDATA");
        let mut names: Vec<String> = fs
            .root_dir()
            .iter()
            .map(|e| e.unwrap())
            .filter(|e| e.is_file())
            .map(|e| e.file_name())
            .collect();
        names.sort();
        assert_eq!(names, ["meta-data", "user-data"]);
        let mut read = String::new();
        std::io::Read::read_to_string(
            &mut fs.root_dir().open_file("user-data").unwrap(),
            &mut read,
        )
        .unwrap();
        assert_eq!(read, long);
        drop(fs);
        std::fs::remove_file(img).unwrap();
    }

    #[test]
    fn a_setup_disk_can_hold_folders() {
        use std::io::Read;
        let img = std::env::temp_dir().join(format!("agentpc-fat32-{}", std::process::id()));
        let driver = vec![7u8; 300_000];
        let files = [
            ("Autounattend.xml", b"answers".to_vec()),
            ("$OEM$/$$/Drivers/NetKVM/netkvm.sys", driver.clone()),
            ("$OEM$/$1/OEM/setup.ps1", b"setup".to_vec()),
        ]
        .map(|(path, body)| (path.to_string(), body));
        super::fat_disk(&img, "SETUP", 64 << 20, &files).unwrap();
        let file = std::fs::File::options()
            .read(true)
            .write(true)
            .open(&img)
            .unwrap();
        let fs = fatfs::FileSystem::new(file, fatfs::FsOptions::new()).unwrap();
        assert_eq!(fs.fat_type(), fatfs::FatType::Fat32);
        for (path, body) in &files {
            let mut read = Vec::new();
            fs.root_dir()
                .open_file(path)
                .unwrap()
                .read_to_end(&mut read)
                .unwrap();
            assert!(read == *body, "{path}");
        }
        drop(fs);
        // A folder starts with itself and its parent, which is 0 for the root.
        let disk = std::fs::read(&img).unwrap();
        let parents: Vec<u8> = disk
            .as_chunks::<512>()
            .0
            .iter()
            .filter(|s| s.starts_with(b".          ") && s[32..].starts_with(b"..         "))
            .map(|s| s[32 + 26])
            .collect();
        assert_eq!(parents.len(), 6);
        assert_eq!(parents.iter().filter(|p| **p == 0).count(), 1);
        std::fs::remove_file(img).unwrap();
    }

    #[test]
    fn iso_names_say_the_processor() {
        use super::{Arch, check_iso_processor, iso_is_for};
        for (name, arch) in [
            ("26200.6584_client_consumer_a64fre_en-us.iso", Arch::Arm64),
            ("26200.6584_client_consumer_x64fre_en-us.iso", Arch::X86_64),
            ("win11_24h2_english_arm64.iso", Arch::Arm64),
            ("win11_25h2_english_x64.iso", Arch::X86_64),
            ("win11_24h2_amd64.iso", Arch::X86_64),
            ("win11_24h2_x86_64.iso", Arch::X86_64),
        ] {
            for a in [Arch::Arm64, Arch::X86_64] {
                assert_eq!(iso_is_for(name, a), a == arch, "{name}");
                assert_eq!(check_iso_processor(name, a).is_ok(), a == arch, "{name}");
            }
        }
        for name in ["Win11.iso", "Win11_x64_and_Arm64.iso"] {
            assert!(check_iso_processor(name, Arch::Arm64).is_ok(), "{name}");
            assert!(check_iso_processor(name, Arch::X86_64).is_ok(), "{name}");
        }
    }

    /// On every computer, also for a release it has no download for.
    #[test]
    fn refuses_an_iso_of_another_release() {
        let dir = std::env::temp_dir().join(format!("agentpc-iso-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let iso = dir.join("Win11_24H2_English.iso");
        std::fs::write(&iso, "").unwrap();
        for other in ["11-23h2", "11-25h2"] {
            let e = super::windows_iso(other, Some(iso.clone())).unwrap_err();
            assert!(e.to_string().contains("is a Windows 11 24H2 ISO"), "{e}");
        }
        for fits in ["11-24h2", "custom"] {
            assert_eq!(super::windows_iso(fits, Some(iso.clone())).unwrap(), iso);
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn guest_setups_install_the_pinned_cua_driver() {
        let tag = format!("cua-driver-rs-v{}", super::CUA_DRIVER_VERSION);
        for (file, text) in [
            ("guests/ubuntu/user-data", super::UBUNTU_USER_DATA),
            ("guests/arch/build.sh", super::ARCH_BUILD),
        ] {
            assert!(text.contains(&tag), "{file} doesn't install {tag}");
        }
        // setup.ps1 builds its URLs from one variable.
        let setup_ps1 = super::WIN_SETUP;
        let pin = format!("$cuaVersion = '{}'", super::CUA_DRIVER_VERSION);
        assert!(
            setup_ps1.contains(&pin),
            "guests/windows/oem/setup.ps1 doesn't pin {pin}"
        );
        let pin = format!("\nversion={}\n", super::CUA_DRIVER_VERSION);
        assert!(
            crate::macos::SETUP.contains(&pin),
            "guests/macos/setup.sh doesn't pin {pin}"
        );
    }

    #[test]
    fn checks_the_desktop_server_version() {
        use super::{CUA_DRIVER_VERSION, check_desktop_server, desktop_server_version};
        assert_eq!(desktop_server_version("cua-driver 0.30.3"), Some("0.30.3"));
        assert_eq!(desktop_server_version("cua-driver v0.30.3"), Some("0.30.3"));
        assert_eq!(desktop_server_version("0.30.3"), Some("0.30.3"));
        assert_eq!(desktop_server_version(""), None);
        let image: crate::instance::Image = "ubuntu-24.04".parse().unwrap();
        let pinned = format!("cua-driver {CUA_DRIVER_VERSION}");
        assert!(check_desktop_server(&image, &pinned).is_ok());
        let err = check_desktop_server(&image, "cua-driver 0.29.0").unwrap_err();
        assert!(err.to_string().contains("cua-driver 0.29.0"));
        // A guest whose `--version` printed nothing has no driver at all.
        assert!(check_desktop_server(&image, "cua-driver ").is_err());
        assert!(check_desktop_server(&image, "").is_err());
    }

    /// Downloads the 7.3 GB Windows ISO from Microsoft; run with AGENTPC_HOME set to a scratch dir.
    #[test]
    #[ignore]
    fn downloads_windows_iso() {
        assert!(
            std::env::var_os("AGENTPC_HOME").is_some(),
            "set AGENTPC_HOME to a scratch dir"
        );
        let w = &super::windows_isos(super::Arch::HOST)[0];
        let iso = super::download_windows_iso(w).unwrap();
        assert_eq!(std::fs::metadata(iso).unwrap().len(), w.size);
    }

    #[test]
    fn describes_microsoft_iso_names() {
        assert_eq!(
            super::describe_iso(
                "26100.4349.250607-1500.ge_release_svc_refresh_CLIENTCONSUMER_RET_A64FRE_en-us.iso"
            ),
            "Windows 11 24H2 ISO, ARM64, consumer editions, build 26100.4349, en-us"
        );
        assert_eq!(
            super::describe_iso(
                "26200.6584.250915-1905.25h2_ge_release_svc_refresh_CLIENT_CONSUMER_a64fre_en-us.iso"
            ),
            "Windows 11 25H2 ISO, ARM64, consumer editions, build 26200.6584, en-us"
        );
        assert_eq!(
            super::describe_iso("my-windows.iso"),
            "Windows ISO my-windows.iso"
        );
    }

    #[test]
    fn reads_the_release_from_iso_names() {
        use super::iso_release;
        for (name, release) in [
            (
                "26200.6584.250915-1905.25h2_ge_release_svc_refresh_CLIENT_CONSUMER_a64fre_en-us.iso",
                Some("11-25h2"),
            ),
            (
                "26100.4349.250607-1500.ge_release_svc_refresh_CLIENTCONSUMER_RET_A64FRE_en-us.iso",
                Some("11-24h2"),
            ),
            ("Win11_24H2_English_Arm64.iso", Some("11-24h2")),
            ("en-us_windows_11_23h2_arm64.iso", Some("11-23h2")),
            ("my-windows.iso", None),
        ] {
            assert_eq!(iso_release(name).as_deref(), release, "{name}");
        }
    }

    /// Downloads the virtio drivers and writes setup.img; run with AGENTPC_HOME
    /// set to a scratch dir holding id_ed25519.pub.
    #[test]
    #[ignore]
    fn writes_setup_img() {
        let home = std::path::PathBuf::from(std::env::var("AGENTPC_HOME").unwrap());
        super::windows_setup_img(&home.join("setup.img"), true).unwrap();
    }
}
