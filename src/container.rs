//! Linux VMs on a Linux computer without KVM. QEMU would have to emulate their processor there,
//! many times slower than the computer's own. A Linux guest's programs can run on that directly:
//! only its kernel can't. So the guest's disk is started as a container under this computer's
//! kernel, with its own processes, users, files, network and desktop.
//!
//! As for macOS (`vz`), a helper process (`agentpc __ct-run <instance dir>/`) stands where QEMU
//! does: it writes `qemu.pid` and `qemu.log`, answers QEMU's control protocol on the same socket
//! (`vz::qmp`), puts the guest on the same NAT (`vz::net`) and serves the display on the same ports.
//! The disk stays the same qcow2, so images, checkpoints and copies work alike:
//! `qemu-storage-daemon` shows it as a plain file, whose root file system is mounted.
//!
//! What it isn't: a VM. The guest shares this computer's kernel. It runs in a user namespace, so
//! root in the guest is nobody here, but a hole in the kernel is a way out of it. Its memory can't
//! be saved, so a checkpoint has the disk only.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};

use crate::instance::{Instance, Os};

/// The hidden subcommand a guest's helper runs as (see `vz::RUN_COMMAND`).
pub const RUN_COMMAND: &str = "__ct-run";
/// Those of the helper's own children: one holds the guest's namespaces, one becomes its init.
pub const HOLD_COMMAND: &str = "__ct-hold";
pub const INIT_COMMAND: &str = "__ct-init";

/// `0` emulates a processor for Linux guests too.
const SWITCH: &str = "AGENTPC_CONTAINERS";

/// How the refusal to save a guest's memory starts (see `vz::cant_save`).
pub const CANT_SAVE: &str = "a container's memory can't be saved";

/// What its helper says a guest is once it is down but its disk isn't whole yet, as QEMU would.
const ENDED: &str = "shutdown";

/// Whether the helper of `inst` only writes its disk to the end still. Don't kill it then.
pub fn finishing(inst: &Instance) -> bool {
    runs(inst) && crate::qemu::status(inst).is_some_and(|s| s.as_str() == ENDED)
}

/// Whether a guest of this type starts as a container here.
pub fn wanted(os: Os) -> bool {
    // Unit tests are about the same VMs on every computer.
    !cfg!(test)
        && os.is_linux()
        && crate::host::emulated()
        && std::env::var(SWITCH).as_deref() != Ok("0")
        && usable().is_ok()
}

/// Whether QEMU emulates the processor of a guest of this type.
pub fn emulated(os: Os) -> bool {
    crate::host::emulated() && !wanted(os)
}

/// `host::patience` for a guest of this type.
pub fn patience(os: Os) -> u32 {
    if wanted(os) {
        1
    } else {
        crate::host::patience()
    }
}

/// Why this computer can't run containers, if it can't. Asked once.
pub fn usable() -> std::result::Result<(), String> {
    static USABLE: std::sync::OnceLock<std::result::Result<(), String>> =
        std::sync::OnceLock::new();
    USABLE
        .get_or_init(|| check().map_err(|e| format!("{e:#}")))
        .clone()
}

#[cfg(not(target_os = "linux"))]
fn check() -> Result<()> {
    bail!("containers need Linux")
}

#[cfg(target_os = "linux")]
use linux::check;
#[cfg(target_os = "linux")]
pub use linux::{hold_main, init_main, run_main};

#[cfg(not(target_os = "linux"))]
mod elsewhere {
    use super::*;
    pub fn run_main(_: &Path, _: Option<&Path>) -> Result<()> {
        check()
    }
    pub fn hold_main(_: bool) -> Result<()> {
        check()
    }
    pub fn init_main(_: &Path, _: i32) -> Result<()> {
        check()
    }
}
#[cfg(not(target_os = "linux"))]
pub use elsewhere::{hold_main, init_main, run_main};

/// Whether the running `inst` is a container.
pub fn runs(inst: &Instance) -> bool {
    inst.os.is_linux()
        && inst
            .pid()
            .and_then(|pid| crate::host::command_line(pid).ok())
            .is_some_and(|c| c.contains(&format!(" {RUN_COMMAND} ")))
}

/// The command that runs `inst`. With a `second_disk` it is a build's: that one becomes the
/// guest's `/dev/vdb`, and as only this computer's root may make and mount file systems on it, the
/// guest gets no users of its own.
pub fn command(inst: &Instance, second_disk: Option<&Path>) -> Result<std::process::Command> {
    let mut cmd = std::process::Command::new(crate::host::current_exe()?);
    // The trailing slash is what `Instance::pid` looks for.
    cmd.arg(RUN_COMMAND).arg(format!("{}/", inst.dir.display()));
    if let Some(disk) = second_disk {
        cmd.arg("--second-disk").arg(disk);
    }
    Ok(cmd)
}

/// `guests/arch/build.sh` for a container. No udev makes devices for a disk's partitions there,
/// mkinitcpio would leave the drivers of a VM's disk out of the image, and this computer's kernel
/// may not know the FAT file system of the boot partition.
pub fn arch_build(script: &str) -> Result<String> {
    let edits = [
        (
            "partprobe \"$disk\"; udevadm settle\n",
            r#"partprobe "$disk"; udevadm settle
for p in /sys/dev/block/"$(stat -c %Hr:%Lr "$disk")"/loop*p[12]; do
    mknod "$disk${p##*p}" b "$(cut -d: -f1 "$p/dev")" "$(cut -d: -f2 "$p/dev")"
done
"#,
        ),
        (
            " virtio_gpu)/'",
            " virtio_gpu virtio_pci virtio_blk ext4)/'",
        ),
        // The boot partition is filled at the end, without mounting it.
        ("gdisk gnupg", "gdisk gnupg mtools"),
        (
            r#"mkdir -p /tmp/esp
mount "${disk}1" /tmp/esp
cp -r "$root/boot/." /tmp/esp/
rm -rf "${root:?}/boot/"*
umount /tmp/esp
mount "${disk}1" "$root/boot"
"#,
            "",
        ),
        (
            "\nbootctl install",
            "\nSYSTEMD_RELAX_ESP_CHECKS=1 bootctl install",
        ),
        (
            "\numount -R \"$root\"\n",
            r#"
mcopy -s -i "${disk}1" "$root"/boot/* ::/
rm -rf "${root:?}/boot/"*
umount -R "$root"
"#,
        ),
    ];
    let mut text = script.to_string();
    for (from, to) in edits {
        ensure!(text.contains(from), "the Arch build has no {from:?}");
        text = text.replacen(from, to, 1);
    }
    Ok(text)
}

/// Where a build leaves what its guest needs at the first start: cloud-init's files.
pub fn seed_dir(inst: &Instance) -> PathBuf {
    inst.dir.join("seed")
}

/// A GUID partition table's entry, as far as it matters here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Partition {
    /// Its place in the table.
    index: usize,
    start: u64,
    size: u64,
}

const SECTOR: u64 = 512;

fn le32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

fn le64(b: &[u8], at: usize) -> u64 {
    u64::from(le32(b, at)) | u64::from(le32(b, at + 4)) << 32
}

/// A disk's GUID partition table: its header and entries.
struct Gpt {
    header: Vec<u8>,
    entries: Vec<u8>,
}

impl Gpt {
    fn read(disk: &std::fs::File) -> Result<Self> {
        use std::os::unix::fs::FileExt;
        let mut header = vec![0; SECTOR as usize];
        disk.read_exact_at(&mut header, SECTOR)
            .context("read the disk's partition table")?;
        ensure!(
            &header[..8] == b"EFI PART",
            "the disk has no GUID partition table"
        );
        let size = le32(&header, 80) as usize * le32(&header, 84) as usize;
        ensure!(
            le32(&header, 84) >= 128 && (128..=1 << 20).contains(&size),
            "the disk's partition table is damaged"
        );
        let mut entries = vec![0; size];
        disk.read_exact_at(&mut entries, le64(&header, 72) * SECTOR)
            .context("read the disk's partition table")?;
        Ok(Self { header, entries })
    }

    fn partitions(&self) -> Vec<Partition> {
        self.entries
            .chunks(le32(&self.header, 84) as usize)
            .enumerate()
            .filter(|(_, e)| e.len() >= 48 && e[..16] != [0; 16])
            .filter_map(|(index, e)| {
                let (first, last) = (le64(e, 32), le64(e, 40));
                Some(Partition {
                    index,
                    start: first.checked_mul(SECTOR)?,
                    size: (last.checked_sub(first)? + 1).checked_mul(SECTOR)?,
                })
            })
            .collect()
    }

    /// Let the partition `p` end where a disk of `size` bytes does, as cloud images do at their
    /// first boot. Returns it with its new size.
    fn grow(&mut self, disk: &std::fs::File, p: Partition, size: u64) -> Result<Partition> {
        use std::os::unix::fs::FileExt;
        let sectors = size / SECTOR;
        let table = (self.entries.len() as u64).div_ceil(SECTOR);
        let last = sectors - table - 2;
        // A whole number of the file system's blocks.
        let end = (last + 1) / 8 * 8 - 1;
        let at = p.index * le32(&self.header, 84) as usize;
        self.entries[at + 40..at + 48].copy_from_slice(&end.to_le_bytes());
        self.header[32..40].copy_from_slice(&(sectors - 1).to_le_bytes());
        self.header[48..56].copy_from_slice(&last.to_le_bytes());
        let sum = crc32(&self.entries);
        self.header[88..92].copy_from_slice(&sum.to_le_bytes());
        let seal = |header: &mut [u8]| {
            header[16..20].fill(0);
            let sum = crc32(&header[..le32(header, 12).min(512) as usize]);
            header[16..20].copy_from_slice(&sum.to_le_bytes());
        };
        // The copy at the end of the disk names itself and the first one the other way round.
        let mut copy = self.header.clone();
        copy[24..32].copy_from_slice(&(sectors - 1).to_le_bytes());
        copy[32..40].copy_from_slice(&1u64.to_le_bytes());
        copy[72..80].copy_from_slice(&(sectors - 1 - table).to_le_bytes());
        seal(&mut copy);
        seal(&mut self.header);
        disk.write_all_at(&self.entries, (sectors - 1 - table) * SECTOR)?;
        disk.write_all_at(&copy, (sectors - 1) * SECTOR)?;
        disk.write_all_at(&self.entries, le64(&self.header, 72) * SECTOR)?;
        disk.write_all_at(&self.header, SECTOR)?;
        Ok(Partition {
            size: (end + 1) * SECTOR - p.start,
            ..p
        })
    }
}

/// A `/proc/meminfo` for `limit` bytes of memory, `used` of which are taken, as a control group's
/// `memory.stat` splits them.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn meminfo(limit: u64, used: u64, stat: &str) -> String {
    let of = |names: [&str; 2]| {
        stat.lines()
            .filter_map(|l| l.split_once(' '))
            .find(|(name, _)| names.contains(name))
            .and_then(|(_, n)| n.trim().parse::<u64>().ok())
            .unwrap_or(0)
    };
    // The unified hierarchy's name for each, then the old one's.
    let cached = of(["file", "total_cache"]);
    let shared = of(["shmem", "total_shmem"]);
    let active = of(["active_file", "total_active_file"]);
    let inactive = of(["inactive_file", "total_inactive_file"]);
    let slab = of(["slab_reclaimable", "total_slab_reclaimable"]);
    let free = limit.saturating_sub(used);
    [
        ("MemTotal", limit),
        ("MemFree", free),
        ("MemAvailable", (free + active + inactive + slab).min(limit)),
        ("Buffers", 0),
        ("Cached", cached),
        ("SwapCached", 0),
        ("Active", active),
        ("Inactive", inactive),
        ("SwapTotal", 0),
        ("SwapFree", 0),
        ("Dirty", 0),
        ("Writeback", 0),
        ("AnonPages", of(["anon", "total_rss"])),
        ("Mapped", of(["file_mapped", "total_mapped_file"])),
        ("Shmem", shared),
        ("Slab", slab),
        ("SReclaimable", slab),
        ("SUnreclaim", 0),
    ]
    .iter()
    .map(|(name, bytes)| format!("{:<16}{:>12} kB\n", format!("{name}:"), bytes / 1024))
    .collect()
}

fn crc32(data: &[u8]) -> u32 {
    !data.iter().fold(!0, |sum, b| {
        (0..8).fold(sum ^ u32::from(*b), |s, _| {
            s >> 1 ^ if s & 1 == 1 { 0xedb8_8320 } else { 0 }
        })
    })
}

/// The partition with the guest's root file system: its largest ext4 one.
fn root_partition(disk: &std::fs::File, partitions: &[Partition]) -> Result<Partition> {
    use std::os::unix::fs::FileExt;
    partitions
        .iter()
        .copied()
        .filter(|p| {
            let mut magic = [0; 2];
            disk.read_exact_at(&mut magic, p.start + 1024 + 56).is_ok() && magic == [0x53, 0xef]
        })
        .max_by_key(|p| p.size)
        .context("the disk has no ext4 partition")
}

/// What the guest's first process sets up in it before it becomes systemd.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod guest {
    /// The X server's stand-in for LightDM, in the guest's `/run`: there is no display device to
    /// drive, so the screen is a VNC server's.
    pub const X: &str = r#"#!/bin/sh
# LightDM's options for a real screen are left out.
for a in "$@"; do
    shift
    case $a in
    vt[0-9]* | -novtswitch | -core) ;;
    -seat) skip=1 ;;
    *) if [ -n "${skip:-}" ]; then skip=; else set -- "$@" "$a"; fi ;;
    esac
done
# Images made before agentpc ran containers, and for computers with KVM, lack the server.
if ! command -v Xvnc >/dev/null && [ -f /run/agentpc/network.sh ]; then
    sh /run/agentpc/network.sh >&2
fi
tries=0
until command -v Xvnc >/dev/null; do
    [ "$((tries += 1))" -le 60 ] || exit 1
    [ "$tries" -eq 1 ] || sleep 5
    if command -v pacman >/dev/null; then
        pacman -Sy --noconfirm --needed tigervnc
    else
        export DEBIAN_FRONTEND=noninteractive
        apt-get -q update &&
            apt-get -q -o DPkg::Lock::Timeout=600 install -y --no-install-recommends \
                tigervnc-standalone-server
    fi
done >&2
exec Xvnc "$@" -geometry 1280x800 -depth 24 -dpi 96 -AlwaysShared -AcceptSetDesktopSize=0 \
    -SecurityTypes VncAuth -PasswordFile /run/agentpc/vnc-password -rfbport 5900
"#;

    /// The network, whatever the image's own settings call its card.
    const NETWORK: &str = "[Match]\nName=enp0s3\n[Network]\nDHCP=yes\n[DHCPv4]\nUseMTU=yes\n";

    /// Files that tell the guest's services so. They are in `/run`, since its disk may start in
    /// QEMU again.
    pub const FILES: [(&str, &str); 3] = [
        ("/run/systemd/network/90-agentpc.network", NETWORK),
        (
            "/run/agentpc/xdg/lightdm/lightdm.conf.d/90-agentpc.conf",
            "[LightDM]\nlogind-check-graphical=false\n[Seat:*]\nxserver-command=/run/agentpc/x\n\
             pam-autologin-service=agentpc-autologin\n",
        ),
        (
            "/run/systemd/system/lightdm.service.d/90-agentpc.conf",
            "[Service]\nEnvironment=XDG_CONFIG_DIRS=/etc/xdg:/run/agentpc/xdg\n",
        ),
    ];

    /// What only makes sense on a computer of its own.
    pub const MASKED: [&str; 3] = [
        "systemd-remount-fs.service",
        "sys-kernel-debug.mount",
        "sys-kernel-tracing.mount",
    ];

    /// LightDM tells PAM which of the screen's terminals a session is on, as if there were any.
    /// systemd then refuses to register it, and the desktop would run without its services. This
    /// PAM service, which only this LightDM is told to use, forgets that first.
    pub const PAM: [(&str, &str); 2] = [
        ("/run/agentpc/pam-env", "XDG_VTNR DEFAULT= OVERRIDE=\n"),
        (
            "/etc/pam.d/agentpc-autologin",
            "# agentpc: used only while this system runs as a container\n\
             auth include lightdm-autologin\n\
             account include lightdm-autologin\n\
             password include lightdm-autologin\n\
             session optional pam_env.so conffile=/run/agentpc/pam-env\n\
             session include lightdm-autologin\n",
        ),
    ];
}

#[cfg(target_os = "linux")]
#[path = "container/linux.rs"]
mod linux;

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::FileExt;

    #[test]
    fn checksums_like_everyone_else() {
        assert_eq!(crc32(b"123456789"), 0xcbf4_3926);
    }

    /// A 64 MiB disk with a partition table for 32: a small first partition and a second one with
    /// an ext4 file system's mark.
    fn disk(name: &str) -> std::fs::File {
        let path = std::env::temp_dir().join(format!("agentpc-{name}-{}", std::process::id()));
        let disk = std::fs::File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .unwrap();
        std::fs::remove_file(&path).unwrap();
        disk.set_len(64 << 20).unwrap();
        let mut table = Gpt {
            header: vec![0; 512],
            entries: vec![0; 128 * 128],
        };
        table.header[..8].copy_from_slice(b"EFI PART");
        for (at, n) in [(12, 92u32), (80, 128), (84, 128)] {
            table.header[at..at + 4].copy_from_slice(&n.to_le_bytes());
        }
        table.header[72..80].copy_from_slice(&2u64.to_le_bytes());
        for (i, first, last) in [(0, 40_960u64, 60_000u64), (13, 2048, 4095)] {
            let e = &mut table.entries[i * 128..(i + 1) * 128];
            e[0] = 1;
            e[32..40].copy_from_slice(&first.to_le_bytes());
            e[40..48].copy_from_slice(&last.to_le_bytes());
        }
        disk.write_all_at(&table.header, 512).unwrap();
        disk.write_all_at(&table.entries, 1024).unwrap();
        disk.write_all_at(&[0x53, 0xef], 40_960 * 512 + 1080)
            .unwrap();
        disk
    }

    #[test]
    fn finds_the_root_file_system() {
        let disk = disk("root");
        let found = Gpt::read(&disk).unwrap().partitions();
        assert_eq!(found.len(), 2);
        let root = root_partition(&disk, &found).unwrap();
        assert_eq!((root.index, root.start), (0, 40_960 * 512));
        assert_eq!(root.size, 19_041 * 512);
        assert!(root_partition(&disk, &found[1..]).is_err());
        let blank = tempfile_of(1 << 20);
        assert!(Gpt::read(&blank).is_err());
    }

    fn tempfile_of(size: u64) -> std::fs::File {
        let f = disk("blank");
        f.set_len(0).unwrap();
        f.set_len(size).unwrap();
        f
    }

    #[test]
    fn grows_the_last_partition_to_the_end_of_the_disk() {
        let disk = disk("grow");
        let mut table = Gpt::read(&disk).unwrap();
        let root = root_partition(&disk, &table.partitions()).unwrap();
        let grown = table.grow(&disk, root, 64 << 20).unwrap();
        assert_eq!(grown.start, root.start);
        let again = Gpt::read(&disk).unwrap();
        assert_eq!(again.partitions()[0], grown);
        assert_eq!(again.partitions()[1], table.partitions()[1]);
        // The table's copy follows it.
        let end = grown.start + grown.size;
        assert!(
            end <= (64 << 20) - 33 * 512 && end > (64 << 20) - 48 * 512,
            "{end}"
        );
        let sealed = |at: u64| {
            let mut h = vec![0; 512];
            disk.read_exact_at(&mut h, at).unwrap();
            let sum = le32(&h, 16);
            h[16..20].fill(0);
            assert_eq!(sum, crc32(&h[..92]));
            let mut entries = vec![0; 128 * 128];
            disk.read_exact_at(&mut entries, le64(&h, 72) * 512)
                .unwrap();
            assert_eq!(le32(&h, 88), crc32(&entries));
            (le64(&h, 24), le64(&h, 32))
        };
        let last = (64 << 20) / 512 - 1;
        assert_eq!(sealed(512).1, last);
        assert_eq!(sealed(last * 512), (last, 1));
    }

    #[test]
    fn a_guest_sees_the_memory_it_may_use() {
        let gb = 1u64 << 30;
        let kb = |text: &str, name: &str| -> u64 {
            let line = text.lines().find(|l| l.starts_with(&format!("{name}:")));
            let line = line.unwrap_or_else(|| panic!("no {name} in {text}"));
            line.split_whitespace().nth(1).unwrap().parse().unwrap()
        };
        let old = format!("cache 5\ntotal_cache {gb}\ntotal_inactive_file {gb}\n");
        let new = format!("anon 4096\nfile {gb}\ninactive_file {gb}\n");
        for stat in [&old, &new] {
            let text = meminfo(4 * gb, 2 * gb, stat);
            assert_eq!(kb(&text, "MemTotal"), 4 << 20);
            assert_eq!(kb(&text, "MemFree"), 2 << 20);
            assert_eq!(kb(&text, "MemAvailable"), 3 << 20);
            assert_eq!(kb(&text, "Cached"), 1 << 20);
        }
        // It is rewritten in place, so it is always as long.
        assert_eq!(
            meminfo(2 * gb, 0, "").len(),
            meminfo(64 * gb, 63 * gb, &new).len()
        );
        assert_eq!(kb(&meminfo(gb, 2 * gb, ""), "MemFree"), 0);
    }

    #[test]
    fn the_arch_build_can_be_done_in_one() {
        let script = arch_build(include_str!("../guests/arch/build.sh")).unwrap();
        assert!(script.contains("mknod \"$disk${p##*p}\" b"));
        assert!(script.contains("(\\1 virtio_gpu virtio_pci virtio_blk ext4)/'"));
        assert!(arch_build("true").is_err());
    }

    /// The options LightDM starts an X server with, and what is left of them for the VNC server.
    #[test]
    fn the_display_leaves_out_what_is_for_a_real_screen() {
        let bin = std::env::temp_dir().join(format!("agentpc-xvnc-{}", std::process::id()));
        std::fs::create_dir_all(&bin).unwrap();
        let server = bin.join("Xvnc");
        std::fs::write(&server, "#!/bin/sh\necho \"$@\"\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&server, PermissionsExt::from_mode(0o755)).unwrap();
        let script = format!("PATH={}:$PATH\n{}", bin.display(), guest::X);
        let out = std::process::Command::new("sh")
            .args(["-c", &script, "x"])
            .args([
                ":0",
                "-seat",
                "seat0",
                "-auth",
                "/run/a b",
                "-nolisten",
                "tcp",
            ])
            .args(["vt7", "-novtswitch"])
            .output()
            .unwrap();
        let _ = std::fs::remove_dir_all(&bin);
        let said = String::from_utf8_lossy(&out.stdout);
        assert!(
            said.starts_with(":0 -auth /run/a b -nolisten tcp -geometry 1280x800 "),
            "{said} {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}
