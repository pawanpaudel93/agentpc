//! Building a macOS image on x86_64 Linux. There macOS runs in QEMU like the other guests, started
//! by the OpenCore boot loader, which gives it the firmware a Mac has.
//!
//! macOS comes from Apple alone: its Recovery system from the server Macs get theirs from, and
//! the rest by Apple's installer, run in Recovery (`guests/macos/recovery.sh`). agentpc ships
//! none of it, nor the key macOS looks for in a Mac's SMC chip: the user supplies that.

use std::io::{Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use plist::{Dictionary, Value};

use crate::instance::{Image, Instance, cache_dir, home, ssh_key};
use crate::vz::rfb::{Client, key};
use crate::{log, qemu};

const RECOVERY_SCRIPT: &str = include_str!("../guests/macos/recovery.sh");
const FIRSTBOOT_SCRIPT: &str = include_str!("../guests/macos/firstboot.sh");
const FIRSTBOOT_DAEMON: &str = include_str!("../guests/macos/firstboot.plist");

/// Add what else a build here puts into an image to `image::base_setup_id`.
pub fn add_setup_id(h: &mut sha2::Sha256, version: &str) {
    use sha2::Digest;
    for part in [
        OPENCORE_VERSION,
        mac_model(version),
        RECOVERY_SCRIPT,
        FIRSTBOOT_SCRIPT,
        FIRSTBOOT_DAEMON,
    ] {
        h.update(part);
    }
}

const DISK_GB: u64 = 80;

/// Free space a build needs. It uses most while the snapshot is written: the image and the
/// snapshot's disk (an installed macOS takes about 25 GB; 30 GB each here), what each boot adds,
/// the snapshot's memory (8 GB) and Recovery. An estimate: no real build has been measured. A
/// step that needs more waits for the space (`image::wait_for_space`).
pub const BUILD_GB: u64 = 90;

const OPENCORE_VERSION: &str = "1.0.8";
const OPENCORE_SHA256: &str = "2011e8b7216ecb2645d97ea710df965947edd406846e92050b9bc4190be6d27b";

/// The releases a build can install, with the Mac model (board) and the `os` that make Apple's
/// server answer with their Recovery (OpenCore's recovery_urls.txt).
const RELEASES: [(&str, &str, &str); 2] = [
    ("15", "Mac-7BA5B2D9E42DDD94", "default"),
    ("26", "Mac-CFF7D910A743CAAF", "latest"),
];

/// The Mac that a VM of `version` says it is, one that Apple supports with that release: macOS 26
/// needs an iMac from 2020 (support.apple.com/122867), and 15 takes OpenCore's sample, from 2019.
fn mac_model(version: &str) -> &'static str {
    match version {
        "15" => "iMac19,1",
        _ => "iMac20,1",
    }
}

/// Fail for a release this can't install.
pub fn check_release(image: &Image) -> Result<()> {
    if RELEASES.iter().any(|(v, ..)| *v == image.version) {
        return Ok(());
    }
    let newer = image.version.parse::<u32>().is_ok_and(|v| v > 26);
    bail!(
        "agentpc can't build {image} on x86_64 Linux{}; it can build {}",
        if newer {
            " (macOS 27 and newer only run on Apple's own processors)"
        } else {
            ""
        },
        RELEASES.map(|(v, ..)| format!("macos-{v}")).join(" and ")
    )
}

/// Fail unless the user said they have the right to do this. Apple's license ties macOS to
/// Apple's computers, and only the user knows what theirs is and what they agreed with Apple.
pub fn require_consent(image: &Image, accepted: bool) -> Result<()> {
    if accepted {
        return Ok(());
    }
    let cmd = crate::setup::cmd_name();
    bail!(
        "Apple's license allows macOS only on Apple-branded computers, and in VMs only on ones \
         already running macOS (https://www.apple.com/legal/sla/). It doesn't allow it on other \
         computers.\nagentpc includes no Apple software: this build downloads macOS from Apple \
         and accepts Apple's license for you in the installer. If you have read it and may do \
         this, run:\n  {cmd} image build {image} --accept-apple-license"
    )
}

/// The key macOS reads from a Mac's SMC chip and doesn't start without. It is Apple's, so agentpc
/// neither has it nor says where to find it.
pub fn smc_key() -> Result<String> {
    let file = home().join("apple-smc-key");
    let text = match std::env::var("AGENTPC_APPLE_SMC_KEY") {
        Ok(k) => k,
        Err(_) => std::fs::read_to_string(&file).with_context(|| {
            format!(
                "macOS VMs need the 64-character key from an Apple computer's SMC chip, which \
                 agentpc doesn't include; put yours in {} or in $AGENTPC_APPLE_SMC_KEY",
                file.display()
            )
        })?,
    };
    valid_smc_key(text.trim()).map(str::to_string)
}

/// It goes into QEMU's configuration, where a quote would end it.
fn valid_smc_key(key: &str) -> Result<&str> {
    ensure!(
        key.len() == 64 && key.bytes().all(|b| b.is_ascii_graphic() && b != b'"'),
        "the Apple SMC key must be 64 characters without spaces or quotes; this one has {}",
        key.chars().count()
    );
    Ok(key)
}

/// Fail, saying what to do, where macOS can't run in QEMU.
pub fn check_host() -> Result<()> {
    if crate::host::emulated() {
        // QEMU does all of the processor itself, and ignores the registers it doesn't know.
        let version = qemu::version()?;
        return ensure_avx2(&version);
    }
    #[cfg(target_arch = "x86_64")]
    ensure!(
        std::is_x86_feature_detected!("avx2"),
        "macOS VMs need a processor with AVX2 (Intel from 2013 on, AMD Ryzen)"
    );
    check_msrs(Path::new("/sys/module/kvm/parameters/ignore_msrs"))
}

/// Fail if QEMU `version` can't emulate the AVX2 that macOS's own programs use since macOS 13.
fn ensure_avx2(version: &str) -> Result<()> {
    let mut parts = version.split('.').map(|p| p.parse().unwrap_or(0));
    let version_is = (parts.next().unwrap_or(0), parts.next().unwrap_or(0));
    ensure!(
        version_is >= (7, 2),
        "without KVM, macOS VMs need QEMU 7.2 or newer; this one is {version}"
    );
    Ok(())
}

/// Fail if `inst` would run beside more macOS VMs than Apple allows. On a Mac its framework
/// counts them; QEMU doesn't. The answer holds while the returned lock does.
pub fn claim_run(inst: &Instance) -> Result<std::fs::File> {
    let lock = crate::instance::lock(&home().join(".macos-run.lock"), None)?;
    let others: Vec<String> = std::fs::read_dir(crate::instance::instances_dir())?
        .flatten()
        .filter_map(|e| Instance::load(&e.file_name().to_string_lossy()).ok())
        .filter(|i| i.os == inst.os && i.name != inst.name && (i.running() || being_built(i)))
        .map(|i| i.name)
        .collect();
    check_running(&others)?;
    Ok(lock)
}

/// Whether `inst` is the VM of an image build or snapshot under way, which holds the image's lock.
/// It restarts several times, and must find its place still free.
fn being_built(inst: &Instance) -> bool {
    inst.name.starts_with('_') && crate::instance::try_image_lock(&inst.image).is_none()
}

fn check_running(others: &[String]) -> Result<()> {
    ensure!(
        others.len() < crate::vz::MAX_RUNNING,
        "{} already run, and Apple allows {} macOS VMs at once; stop one first",
        others.join(" and "),
        crate::vz::MAX_RUNNING
    );
    Ok(())
}

/// macOS uses processor registers KVM doesn't have, and stops when it says so.
fn check_msrs(setting: &Path) -> Result<()> {
    let ignored = std::fs::read_to_string(setting).is_ok_and(|s| matches!(s.trim(), "Y" | "1"));
    ensure!(
        ignored,
        "macOS VMs need KVM to ignore unknown processor registers. Until the next restart: \
         echo 1 | sudo tee {}\nFor good: echo 'options kvm ignore_msrs=1' | sudo tee \
         /etc/modprobe.d/agentpc-kvm.conf",
        setting.display()
    );
    Ok(())
}

/// The SMC in QEMU's configuration format, there only while QEMU starts. On the command line every
/// user of the computer could read the key, and QEMU repeats a refused option in its log.
pub fn smc_config(inst: &Instance) -> PathBuf {
    inst.dir.join("smc.cfg")
}

fn smc_config_text(key: &str) -> String {
    format!("[device \"smc\"]\n  driver = \"isa-applesmc\"\n  osk = \"{key}\"\n")
}

/// QEMU's options for a macOS VM: a processor macOS knows on every host, the SMC, a display its
/// firmware driver can draw on, and the disk.
pub fn qemu_args(inst: &Instance) -> Result<Vec<String>> {
    let disk = crate::layers::disk_path(inst);
    let smc = smc_config(inst);
    crate::instance::write_private(&smc, &smc_config_text(&smc_key()?))?;
    Ok(vec![
        "-readconfig".into(),
        smc.display().to_string(),
        "-smbios".into(),
        "type=2".into(),
        "-device".into(),
        "vmware-svga".into(),
        "-drive".into(),
        format!(
            "file={},if=none,id=disk,format=qcow2,discard=unmap,cache=writeback{}",
            disk.display(),
            crate::layers::node_option(&disk)
        ),
        "-device".into(),
        "virtio-blk-pci,drive=disk,bootindex=9".into(),
    ])
}

/// The processor: one of Intel's that macOS supports, on AMD hosts too. Its clock's rate is
/// given, since QEMU won't save the memory of a VM whose clock it only calls steady.
pub fn cpu() -> Result<String> {
    Ok(cpu_for(crate::host::emulated(), tsc_khz()? * 1000))
}

fn cpu_for(emulated: bool, hertz: u64) -> String {
    // Emulated, the most that QEMU can do of it, without what it does slowly or (SMAP) wrongly: see
    // `host::emulated_cpu`.
    let how = if emulated {
        "pcid=off,smap=off,erms=off"
    } else {
        "kvm=on"
    };
    format!(
        "Skylake-Client-v4,vendor=GenuineIntel,{how},+invtsc,vmware-cpuid-freq=on,\
         tsc-frequency={hertz}"
    )
}

/// `secs` of a computer with KVM, and as much more as an emulated VM needs for the same.
fn patient(secs: u64) -> Duration {
    Duration::from_secs(secs) * crate::host::patience()
}

/// `-smp` for `n` processors. macOS wants a power of two of cores in each package.
pub fn smp(n: u32) -> String {
    let cores = 1 << n.trailing_zeros();
    format!("{n},sockets={},cores={cores},threads=1", n / cores)
}

/// The rate of this computer's processor clock. Kept in a file while it holds, because saved
/// memory only loads into a VM given the very same number.
fn tsc_khz() -> Result<u64> {
    let file = home().join("tsc-khz");
    let now = measure_tsc_khz();
    let kept = std::fs::read_to_string(&file)
        .ok()
        .and_then(|s| s.trim().parse().ok());
    let khz = steady_khz(kept, now);
    if kept != Some(khz) {
        std::fs::write(&file, khz.to_string())
            .with_context(|| format!("write {}", file.display()))?;
    }
    Ok(khz)
}

/// `kept` unless it is further from what was measured than measuring explains: another computer's.
fn steady_khz(kept: Option<u64>, measured: u64) -> u64 {
    kept.filter(|k| k.abs_diff(measured) <= measured / 5000)
        .unwrap_or(measured)
}

/// A clock that the correction of the computer's time never speeds up or slows down, unlike
/// `Instant`: a rate measured during one would be off by more than `steady_khz` allows.
#[cfg(target_arch = "x86_64")]
fn raw_nanos() -> u128 {
    #[repr(C)]
    struct Timespec {
        sec: i64,
        nsec: i64,
    }
    unsafe extern "C" {
        fn clock_gettime(clock: i32, time: *mut Timespec) -> i32;
    }
    const CLOCK_MONOTONIC_RAW: i32 = 4;
    let mut t = Timespec { sec: 0, nsec: 0 };
    // SAFETY: fills in the struct, laid out as x86_64 Linux's `timespec`.
    unsafe { clock_gettime(CLOCK_MONOTONIC_RAW, &mut t) };
    t.sec as u128 * 1_000_000_000 + t.nsec as u128
}

#[cfg(target_arch = "x86_64")]
fn measure_tsc_khz() -> u64 {
    // SAFETY: RDTSC only reads a counter, and every x86_64 processor has it.
    let ticks = || unsafe { core::arch::x86_64::_rdtsc() };
    let (from, start) = (raw_nanos(), ticks());
    std::thread::sleep(Duration::from_millis(500));
    let (took, end) = (raw_nanos() - from, ticks());
    (u128::from(end - start) * 1_000_000 / took) as u64
}

#[cfg(not(target_arch = "x86_64"))]
fn measure_tsc_khz() -> u64 {
    0
}

// --- Downloads ----------------------------------------------------------------------------

/// Apple's Recovery for `image` as a raw disk: from `given` (its BaseSystem.dmg) or downloaded.
pub fn recovery_disk(image: &Image, given: Option<PathBuf>) -> Result<PathBuf> {
    let dmg = match given {
        Some(p) if p.is_file() => p,
        Some(p) => bail!("{} not found", p.display()),
        None => download_recovery(image)?,
    };
    let raw = cache_dir().join(format!("{image}-recovery.img"));
    let part = raw.with_extension("img.part");
    log!("unpacking {}", dmg.display());
    let (from, to) = (dmg.to_string_lossy(), part.to_string_lossy());
    let qemu_img = quiet(
        "qemu-img",
        &["convert", "-f", "dmg", "-O", "raw", &from, &to],
    );
    if let Err(e) = qemu_img {
        // Distributions leave out some of QEMU's decompressors.
        if qemu::which("dmg2img").is_none() {
            return Err(e.context("unpacking macOS Recovery failed; install dmg2img and try again"));
        }
        quiet("dmg2img", &["-i", &from, "-o", &to])?;
    }
    std::fs::rename(&part, &raw)?;
    Ok(raw)
}

fn quiet(cmd: &str, args: &[&str]) -> Result<Vec<u8>> {
    let out = Command::new(cmd)
        .args(args)
        .output()
        .with_context(|| format!("run {cmd}"))?;
    if !out.status.success() {
        bail!(
            "{cmd} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(out.stdout)
}

const APPLE_AGENT: &str = "InternetRecovery/1.0";

/// Get `image`'s BaseSystem.dmg the way a Mac without a system does, checked against Apple's
/// signature. The server speaks plain HTTP.
fn download_recovery(image: &Image) -> Result<PathBuf> {
    let (_, board, os) = RELEASES
        .iter()
        .find(|(v, ..)| *v == image.version)
        .context("no Recovery known for this release")?;
    let dest = cache_dir().join(format!("{image}-BaseSystem.dmg"));
    let list = dest.with_extension("chunklist");
    if dest.is_file() && list.is_file() && verify_download(&dest, &list).is_ok() {
        return Ok(dest);
    }
    log!("asking Apple for the macOS {} Recovery", image.version);
    let site = "http://osrecovery.apple.com/";
    let curl = [
        "-fsS",
        "--retry",
        "3",
        "--connect-timeout",
        "30",
        "--speed-limit",
        "1024",
        "--speed-time",
        "120",
        "-A",
        APPLE_AGENT,
    ];
    let headers = quiet(
        "curl",
        &[&curl[..], &["-D", "-", "-o", "/dev/null", site]].concat(),
    )?;
    let session = session_cookie(&String::from_utf8_lossy(&headers))
        .context("Apple's Recovery server gave no session")?;
    let body = recovery_request(board, os)?;
    let reply = quiet(
        "curl",
        &[
            &curl[..],
            &["-b", &session, "-H", "Content-Type: text/plain"],
            &["--data-binary", &body],
            &[&format!("{site}InstallationPayload/RecoveryImage")],
        ]
        .concat(),
    )?;
    let reply = String::from_utf8_lossy(&reply).into_owned();
    let field = |name: &str| {
        reply
            .lines()
            .find_map(|l| l.strip_prefix(name)?.strip_prefix(": "))
            .map(str::trim)
            .with_context(|| format!("Apple's Recovery server left out {name}"))
    };
    for (url, token, to) in [("CU", "CT", &list), ("AU", "AT", &dest)] {
        let (url, token) = (field(url)?, field(token)?);
        ensure!(from_apple(url), "not a download of Apple's: {url}");
        let part = to.with_extension("part");
        if to == &dest {
            log!("downloading macOS Recovery from Apple (~900 MB)");
        }
        let st = Command::new("curl")
            .args(["-f", "-#", "--retry", "3", "--connect-timeout", "30"])
            .args(["--speed-limit", "1024", "--speed-time", "120"])
            .args([
                "-A",
                APPLE_AGENT,
                "-b",
                &format!("AssetToken={token}"),
                "-o",
            ])
            .arg(&part)
            .arg(url)
            .status()
            .context("run curl")?;
        ensure!(st.success(), "downloading macOS Recovery failed; try again");
        std::fs::rename(&part, to)?;
    }
    if let Err(e) = verify_download(&dest, &list) {
        let _ = std::fs::remove_file(&dest);
        return Err(e.context("the downloaded macOS Recovery is not what Apple signed"));
    }
    Ok(dest)
}

fn session_cookie(headers: &str) -> Option<String> {
    headers.lines().find_map(|l| {
        let (name, value) = l.split_once(':')?;
        let cookie = value.trim().split(';').next()?;
        (name.eq_ignore_ascii_case("set-cookie") && cookie.starts_with("session="))
            .then(|| cookie.to_string())
    })
}

/// A request for the Recovery of the Mac model `board`, from no Mac in particular.
fn recovery_request(board: &str, os: &str) -> Result<String> {
    Ok(format!(
        "cid={}\nsn=00000000000000000\nbid={board}\nk={}\nfg={}\nos={os}",
        random_hex(8)?,
        random_hex(32)?,
        random_hex(32)?
    ))
}

fn random_hex(bytes: usize) -> Result<String> {
    let mut b = vec![0; bytes];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut b)?;
    Ok(b.iter().map(|b| format!("{b:02X}")).collect())
}

fn from_apple(url: &str) -> bool {
    url.split_once("://").is_some_and(|(scheme, rest)| {
        let host = rest.split('/').next().unwrap_or("");
        matches!(scheme, "http" | "https") && host.ends_with(".apple.com")
    })
}

/// Apple's key for Recovery images, as Macs' firmware has it (from OpenCore's macrecovery.py).
const APPLE_KEY: &str = "C3E748CAD9CD384329E10E25A91E43E1A762FF529ADE578C935BDDF9B13F2179D4855E6FC89E9E29\
     CA12517D17DFA1EDCE0BEBF0EA7B461FFE61D94E2BDF72C196F89ACD3536B644064014DAE25A15DB\
     6BB0852ECBD120916318D1CCDEA3C84C92ED743FC176D0BACA920D3FCF3158AFF731F88CE0623182\
     A8ED67E650515F75745909F07D415F55FC15A35654D118C55A462D37A3ACDA08612F3F3F6571761E\
     FCCBCC299AEE99B3A4FD6212CCFFF5EF37A2C334E871191F7E1C31960E010A54E86FA3F62E6D6905\
     E1CD57732410A3EB0C6B4DEFDABE9F59BF1618758C751CD56CEF851D1C0EAA1C558E37AC108DA908\
     9863D20E2E7E4BF475EC66FE6B3EFDCF";

/// Check `dmg` against its chunklist, and that against Apple's signature.
fn verify_download(dmg: &Path, chunklist: &Path) -> Result<()> {
    let list = std::fs::read(chunklist)?;
    let chunks = signed_chunks(&list, &Number::from_hex(APPLE_KEY))?;
    verify_chunks(&mut std::fs::File::open(dmg)?, &chunks)
}

/// The size and SHA-256 of each part of the image, from a chunklist signed with `key`.
fn signed_chunks(list: &[u8], key: &Number) -> Result<Vec<(u32, [u8; 32])>> {
    use sha2::{Digest, Sha256};
    const HEADER: usize = 0x24;
    const CHUNK: usize = 0x24;
    ensure!(
        list.len() > HEADER + 256
            && list.starts_with(b"CNKL\x24\0\0\0\x01\x01\x01")
            && (list.len() - HEADER - 256).is_multiple_of(CHUNK),
        "not a signed chunklist"
    );
    let (body, signature) = list.split_at(list.len() - 256);
    // PKCS #1 v1.5: 0x0001ff...ff00, SHA-256's name, the hash.
    let mut want = vec![0xff; 256];
    want[..2].copy_from_slice(&[0, 1]);
    want[204] = 0;
    want[205..224].copy_from_slice(&[
        0x30, 0x31, 0x30, 0x0d, 0x06, 0x09, 0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x01,
        0x05, 0x00, 0x04, 0x20,
    ]);
    want[224..].copy_from_slice(&Sha256::digest(body));
    let signature: Vec<u8> = signature.iter().rev().copied().collect();
    ensure!(
        Number::from_bytes(&signature).pow_65537(key) == Number::from_bytes(&want),
        "the chunklist's signature is wrong"
    );
    Ok(body[HEADER..]
        .as_chunks::<CHUNK>()
        .0
        .iter()
        .map(|c| {
            (
                u32::from_le_bytes(c[..4].try_into().unwrap()),
                c[4..].try_into().unwrap(),
            )
        })
        .collect())
}

fn verify_chunks(image: &mut impl Read, chunks: &[(u32, [u8; 32])]) -> Result<()> {
    use sha2::{Digest, Sha256};
    for (i, (size, hash)) in chunks.iter().enumerate() {
        let mut part = Vec::new();
        image.take(u64::from(*size)).read_to_end(&mut part)?;
        ensure!(
            part.len() == *size as usize && Sha256::digest(&part)[..] == hash[..],
            "part {i} of the image is damaged"
        );
    }
    ensure!(image.read(&mut [0])? == 0, "the image is too long");
    Ok(())
}

/// A 2048-bit number, least significant limb first: enough to check an RSA signature.
#[derive(Clone, PartialEq, Debug)]
struct Number([u64; 32]);

impl Number {
    /// From big-endian bytes (256 at most).
    fn from_bytes(bytes: &[u8]) -> Self {
        let mut n = [0; 32];
        for (i, b) in bytes.iter().rev().enumerate() {
            n[i / 8] |= u64::from(*b) << (i % 8 * 8);
        }
        Self(n)
    }

    fn from_hex(hex: &str) -> Self {
        let bytes: Vec<u8> = (0..hex.len() / 2)
            .map(|i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).unwrap_or(0))
            .collect();
        Self::from_bytes(&bytes)
    }

    fn at_least(&self, other: &Self) -> bool {
        self.0.iter().rev().ge(other.0.iter().rev())
    }

    /// self + other mod n, for both below n.
    fn add(&self, other: &Self, n: &Self) -> Self {
        let mut sum = [0; 32];
        let mut carry = false;
        for (i, s) in sum.iter_mut().enumerate() {
            let (a, c1) = self.0[i].overflowing_add(other.0[i]);
            let (a, c2) = a.overflowing_add(carry.into());
            (*s, carry) = (a, c1 || c2);
        }
        let mut sum = Self(sum);
        if carry || sum.at_least(n) {
            let mut borrow = false;
            for (s, n) in sum.0.iter_mut().zip(n.0) {
                let (a, b1) = s.overflowing_sub(n);
                let (a, b2) = a.overflowing_sub(borrow.into());
                (*s, borrow) = (a, b1 || b2);
            }
        }
        sum
    }

    fn multiply(&self, other: &Self, n: &Self) -> Self {
        let mut out = Self([0; 32]);
        for bit in (0..2048).rev() {
            out = out.add(&out, n);
            if other.0[bit / 64] >> (bit % 64) & 1 == 1 {
                out = out.add(self, n);
            }
        }
        out
    }

    /// self^65537 mod n; zero, which no signature gives, for a number that isn't below n.
    fn pow_65537(&self, n: &Self) -> Self {
        if self.at_least(n) {
            return Self([0; 32]);
        }
        let mut power = self.clone();
        for _ in 0..16 {
            power = power.multiply(&power, n);
        }
        power.multiply(self, n)
    }
}

/// OpenCore's release archive, checked.
fn opencore() -> Result<PathBuf> {
    use sha2::{Digest, Sha256};
    let name = format!("OpenCore-{OPENCORE_VERSION}-RELEASE.zip");
    let dest = cache_dir().join(&name);
    let intact = |p: &Path| {
        std::fs::read(p).is_ok_and(|b| {
            let hash = Sha256::digest(&b);
            let hash: String = hash.iter().map(|b| format!("{b:02x}")).collect();
            hash == OPENCORE_SHA256
        })
    };
    if intact(&dest) {
        return Ok(dest);
    }
    log!("downloading OpenCore {OPENCORE_VERSION}");
    let part = dest.with_extension("zip.part");
    let url = format!(
        "https://github.com/acidanthera/OpenCorePkg/releases/download/{OPENCORE_VERSION}/{name}"
    );
    let part_name = part.to_string_lossy();
    let limits = "--connect-timeout 30 --speed-limit 1024 --speed-time 120";
    let limits: Vec<&str> = limits.split(' ').collect();
    quiet(
        "curl",
        &[
            &["-fsSL", "--retry", "3"],
            &limits[..],
            &["-o", &part_name, &url],
        ]
        .concat(),
    )?;
    ensure!(intact(&part), "OpenCore's download has the wrong checksum");
    std::fs::rename(&part, &dest)?;
    Ok(dest)
}

// --- The setup disk -----------------------------------------------------------------------

/// What OpenCore may start.
#[derive(Clone, Copy, PartialEq)]
enum Start {
    /// Systems on SATA disks: Recovery's, while the disk macOS goes on is a virtio one.
    Recovery,
    Any,
}

/// The computer OpenCore presents to macOS.
struct Mac {
    model: &'static str,
    uuid: String,
}

/// What macOS's kernel is told. It stops when another processor takes too long to answer, 32 s in a
/// VM; `vti` makes that 2^9 times half a second, over 4 min, since emulated ones can be that slow.
fn boot_args(emulated: bool) -> &'static str {
    if emulated {
        "keepsyms=1 vti=9"
    } else {
        "keepsyms=1"
    }
}

/// OpenCore's settings for a VM, from the sample its release comes with. What isn't named here
/// is as in the sample; the choices are those OSX-KVM's VMs have proven.
fn opencore_config(sample: &[u8], mac: &Mac, start: Start) -> Result<Vec<u8>> {
    let mut c = Value::from_reader(std::io::Cursor::new(sample))?
        .into_dictionary()
        .context("OpenCore's sample settings are not a dictionary")?;
    c.retain(|k, _| !k.starts_with('#'));
    // The samples in these lists are for other computers.
    for path in [
        "ACPI/Add",
        "ACPI/Delete",
        "ACPI/Patch",
        "Booter/MmioWhitelist",
        "Booter/Patch",
        "Kernel/Add",
        "Kernel/Block",
        "Kernel/Force",
        "Kernel/Patch",
        "Misc/Entries",
        "Misc/Tools",
        "UEFI/ReservedMemory",
    ] {
        set(&mut c, path, Value::Array(vec![]))?;
    }
    set(&mut c, "DeviceProperties/Add", Dictionary::new().into())?;
    for section in ["Booter/Quirks", "Kernel/Quirks"] {
        for value in entry(&mut c, section)?
            .as_dictionary_mut()
            .context("no quirks")?
            .values_mut()
        {
            if value.as_boolean().is_some() {
                *value = false.into();
            }
        }
    }
    // ProvideCurrentCpuInfo tells the kernel its clock's rate, too. An emulated processor doesn't
    // (it has no CPUID 0x15, by which macOS then divides), so without it macOS can't start.
    for path in [
        "Booter/Quirks/AvoidRuntimeDefrag",
        "Booter/Quirks/EnableWriteUnprotector",
        "Kernel/Emulate/DummyPowerManagement",
        "Kernel/Quirks/DisableLinkeditJettison",
        "Kernel/Quirks/ProvideCurrentCpuInfo",
        "Misc/Security/AllowSetDefault",
    ] {
        set(&mut c, path, true.into())?;
    }
    set(&mut c, "Misc/Boot/ShowPicker", false.into())?;
    set(&mut c, "Misc/Boot/Timeout", 0.into())?;
    set(&mut c, "Misc/Debug/Target", 0.into())?;
    set(&mut c, "Misc/Security/SecureBootModel", "Disabled".into())?;
    set(&mut c, "Misc/Security/Vault", "Optional".into())?;
    // OC_SCAN_DEVICE_LOCK and OC_SCAN_ALLOW_DEVICE_SATA.
    let scan: i64 = match start {
        Start::Recovery => 0x1_0002,
        Start::Any => 0,
    };
    set(&mut c, "Misc/Security/ScanPolicy", scan.into())?;

    // System Integrity Protection off as `csrutil disable` leaves it, for the desktop driver's
    // permissions (setup.sh), and English, so that Recovery doesn't ask for a language.
    let apple = "7C436110-AB2A-4BBB-A880-FE41995C9F82";
    let vars = [
        ("csr-active-config", Value::Data(vec![0x7f, 0, 0, 0])),
        ("prev-lang:kbd", Value::Data(b"en-US:0".to_vec())),
        ("boot-args", boot_args(crate::host::emulated()).into()),
        ("run-efi-updater", "No".into()),
    ];
    // A value is only written where there is none, so older ones are deleted first.
    let names = vars.iter().map(|(k, _)| Value::from(*k)).collect();
    set(
        &mut c,
        &format!("NVRAM/Delete/{apple}"),
        Value::Array(names),
    )?;
    let vars = Dictionary::from_iter(vars.map(|(k, v)| (k.to_string(), v)));
    set(&mut c, &format!("NVRAM/Add/{apple}"), vars.into())?;

    set(
        &mut c,
        "PlatformInfo/Generic/SystemUUID",
        mac.uuid.as_str().into(),
    )?;
    set(
        &mut c,
        "PlatformInfo/Generic/SystemProductName",
        mac.model.into(),
    )?;
    let driver = |name: &str| {
        Value::Dictionary(Dictionary::from_iter([
            ("Arguments".to_string(), Value::from("")),
            ("Comment".to_string(), Value::from("")),
            ("Enabled".to_string(), Value::from(true)),
            ("HideVerbose".to_string(), Value::from(false)),
            ("LoadEarly".to_string(), Value::from(false)),
            ("Path".to_string(), Value::from(name)),
        ]))
    };
    let drivers = DRIVERS.map(driver).to_vec();
    set(&mut c, "UEFI/Drivers", Value::Array(drivers))?;
    set(&mut c, "UEFI/APFS/MinDate", (-1).into())?;
    set(&mut c, "UEFI/APFS/MinVersion", (-1).into())?;
    set(&mut c, "UEFI/Output/Resolution", "1280x800".into())?;
    let mut out = Vec::new();
    Value::Dictionary(c).to_writer_xml(&mut out)?;
    Ok(out)
}

const DRIVERS: [&str; 2] = ["OpenHfsPlus.efi", "OpenRuntime.efi"];

/// The setting at `path`. One that is missing means an OpenCore this wasn't written for.
fn entry<'a>(settings: &'a mut Dictionary, path: &str) -> Result<&'a mut Value> {
    let missing = || format!("OpenCore's settings have no {path}");
    let mut names = path.split('/');
    let first = names.next().unwrap_or_default();
    let mut at = settings.get_mut(first).with_context(missing)?;
    for name in names {
        at = at
            .as_dictionary_mut()
            .and_then(|d| d.get_mut(name))
            .with_context(missing)?;
    }
    Ok(at)
}

fn set(settings: &mut Dictionary, path: &str, value: Value) -> Result<()> {
    *entry(settings, path)? = value;
    Ok(())
}

/// The volume's name, and the command that starts the script on it.
const LABEL: &str = "AGENTPC";
const RUN_SCRIPT: &str = "bash /Volumes/AGENTPC/recovery.sh";

/// Write the disk a build starts from: OpenCore, the scripts and what they need. `stage` is
/// recovery.sh's.
fn setup_disk(disk: &Path, archive: &Path, mac: &Mac, stage: &str, start: Start) -> Result<()> {
    let mut zip = zip::ZipArchive::new(std::fs::File::open(archive)?)?;
    let mut unpack = |name: &str| -> Result<Vec<u8>> {
        let mut body = Vec::new();
        zip.by_name(name)
            .with_context(|| format!("OpenCore's archive has no {name}"))?
            .read_to_end(&mut body)?;
        Ok(body)
    };
    let sample = unpack("Docs/Sample.plist")?;
    let mut files = vec![
        (
            "EFI/BOOT/BOOTx64.efi".to_string(),
            unpack("X64/EFI/BOOT/BOOTx64.efi")?,
        ),
        // Without it OpenCore finds itself first among the systems to start.
        ("EFI/BOOT/.contentVisibility".into(), b"Disabled".into()),
        (
            "EFI/OC/OpenCore.efi".into(),
            unpack("X64/EFI/OC/OpenCore.efi")?,
        ),
        (
            "EFI/OC/config.plist".into(),
            opencore_config(&sample, mac, start)?,
        ),
        (
            "final.plist".into(),
            opencore_config(&sample, mac, Start::Any)?,
        ),
        ("recovery.sh".into(), RECOVERY_SCRIPT.into()),
        ("firstboot.sh".into(), FIRSTBOOT_SCRIPT.into()),
        ("firstboot.plist".into(), FIRSTBOOT_DAEMON.into()),
        (
            "stage".into(),
            format!("{stage} {} {}\n", DISK_GB << 30, crate::host::patience()).into_bytes(),
        ),
        (
            "ssh.pub".into(),
            std::fs::read(ssh_key().with_extension("pub"))
                .context("read agentpc's public SSH key")?,
        ),
    ];
    for d in DRIVERS {
        let body = unpack(&format!("X64/EFI/OC/Drivers/{d}"))?;
        files.push((format!("EFI/OC/Drivers/{d}"), body));
    }

    let mut label = [b' '; 11];
    label[..LABEL.len()].copy_from_slice(LABEL.as_bytes());
    let mut file = std::fs::File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(disk)?;
    file.set_len(64 << 20)?;
    fatfs::format_volume(
        &mut file,
        fatfs::FormatVolumeOptions::new().volume_label(label),
    )?;
    file.rewind()?;
    let fs = fatfs::FileSystem::new(file, fatfs::FsOptions::new())?;
    let root = fs.root_dir();
    for dir in [
        "EFI",
        "EFI/BOOT",
        "EFI/OC",
        "EFI/OC/Drivers",
        // OpenCore looks for these and complains without.
        "EFI/OC/ACPI",
        "EFI/OC/Kexts",
        "EFI/OC/Resources",
        "EFI/OC/Tools",
    ] {
        root.create_dir(dir)?;
    }
    for (name, body) in &files {
        let mut f = root.create_file(name)?;
        f.write_all(body)?;
        f.flush()?;
    }
    drop(root);
    fs.unmount()?;
    let mut bytes = std::fs::read(disk)?;
    crate::image::fix_dot_entries(&mut bytes);
    std::fs::write(disk, bytes)?;
    Ok(())
}

/// A file recovery.sh wrote on the setup disk. Read while the VM may be writing, so an error
/// counts as not there yet.
fn read_back(disk: &Path, name: &str) -> Option<String> {
    let fs = fatfs::FileSystem::new(std::fs::File::open(disk).ok()?, fatfs::FsOptions::new());
    let fs = fs.ok()?;
    let mut text = Vec::new();
    fs.root_dir()
        .open_file(name)
        .ok()?
        .read_to_end(&mut text)
        .ok()?;
    let text = String::from_utf8_lossy(&text).trim().to_string();
    (!text.is_empty()).then_some(text)
}

// --- The build ----------------------------------------------------------------------------

/// Install macOS into the scratch VM from `recovery` and leave it running, ready for
/// `image::prepare_guest`.
pub fn build(inst: &Instance, recovery: &Path) -> Result<()> {
    let archive = opencore()?;
    let mac = Mac {
        model: mac_model(&inst.image.version),
        uuid: crate::macos::random_uuid()?,
    };
    let disk = inst.disk().to_string_lossy().into_owned();
    let size = format!("{DISK_GB}G");
    crate::ops::run("qemu-img", &["create", "-q", "-f", "qcow2", &disk, &size])?;
    qemu::create_vars(&inst.vars())?;
    let setup = inst.dir.join("setup.img");

    log!("starting macOS Recovery");
    setup_disk(&setup, &archive, &mac, "install", Start::Recovery)?;
    run_recovery(inst, &setup, recovery, patient(4 * 3600))?;
    // The installer restarts the VM without a word from the script.
    if let Some(why) = read_back(&setup, "result") {
        bail!("{why}{}", keep_log(&setup));
    }

    log!(
        "installing macOS ({})",
        if crate::host::emulated() {
            "in software emulation, as there is no KVM: many hours, if it works: nobody has tried"
        } else {
            "30 min or more"
        }
    );
    let mut tries = 0;
    loop {
        setup_disk(&setup, &archive, &mac, "configure", Start::Any)?;
        qemu::start(inst, &setup_drive(&setup))?;
        wait_installed(inst)?;
        // Setup Assistant waits; nobody is there to ask for a clean shutdown.
        qemu::quit(inst);
        log!("setting up the installed macOS from Recovery");
        setup_disk(&setup, &archive, &mac, "configure", Start::Recovery)?;
        run_recovery(inst, &setup, recovery, patient(1200))?;
        match read_back(&setup, "result").as_deref() {
            Some("ok") => break,
            Some(why) if why.starts_with("incomplete") && tries < 2 => {
                tries += 1;
                log!("macOS is not installed yet ({why}); going on");
            }
            why => bail!(
                "{}{}",
                why.unwrap_or("failed: Recovery ended before its script did"),
                keep_log(&setup)
            ),
        }
    }
    std::fs::remove_file(&setup)?;

    log!("creating the agent user");
    qemu::start(inst, &[])?;
    crate::macos::wait_key_login(inst, patient(1800)).map_err(|e| {
        e.context(format!(
            "the new macOS did not let agentpc in{}",
            shot(inst)
        ))
    })?;
    check_version(inst)?;
    log!("installing the desktop driver");
    crate::image::run_guest_script(
        inst,
        &crate::image::macos_setup(crate::host::Arch::X86_64),
        "setup",
    )?;
    // From a fresh login the driver starts with its permissions, as it will in every VM.
    qemu::stop(inst)?;
    qemu::start(inst, &[])?;
    let took = crate::ops::wait_ready(inst, patient(900))?;
    log!("{} ready in {}s", inst.name, took.as_secs());
    Ok(())
}

/// Fail if Apple's server sent another release than was asked for.
fn check_version(inst: &Instance) -> Result<()> {
    let out = crate::ops::ssh(inst, "sw_vers -productVersion")?;
    let version = String::from_utf8_lossy(&out.stdout).trim().to_string();
    ensure!(
        version.split('.').next() == Some(inst.image.version.as_str()),
        "Apple's installer installed macOS {version}, not {}",
        inst.image.version
    );
    Ok(())
}

fn sata_drive(id: &str, file: &Path, port: u8, boot: u8) -> Vec<String> {
    vec![
        "-drive".into(),
        format!(
            "file={},if=none,id={id},format=raw,cache=writeback",
            file.display()
        ),
        "-device".into(),
        format!("ide-hd,bus=ide.{port},drive={id},bootindex={boot}"),
    ]
}

fn setup_drive(setup: &Path) -> Vec<String> {
    sata_drive("setup", setup, 2, 1)
}

/// Start Recovery, get recovery.sh going in its Terminal, and wait until the VM ends: the script
/// shuts it down, and a restart (the installer's) ends it too.
fn run_recovery(inst: &Instance, setup: &Path, recovery: &Path, limit: Duration) -> Result<()> {
    let mut extra = setup_drive(setup);
    let mut base = sata_drive("recovery", recovery, 3, 2);
    // Recovery writes to its disk; the cached copy stays as it was.
    base[1].push_str(",snapshot=on");
    extra.extend(base);
    extra.extend(["-action".into(), "reboot=shutdown".into()]);
    qemu::start(inst, &extra)?;
    let start = Instant::now();
    let mut attempt = 0;
    while read_back(setup, "started").is_none() {
        if !inst.running() {
            // A short run can end between two looks.
            return match read_back(setup, "started") {
                Some(_) => Ok(()),
                None => bail!(
                    "the VM ended before Recovery was up (see {}/qemu.log)",
                    inst.dir.display()
                ),
            };
        }
        if start.elapsed() > patient(1500) {
            bail!("could not run agentpc's script in Recovery{}", shot(inst));
        }
        // Keys typed before Recovery is up are lost, so this goes on until the script answers.
        std::thread::sleep(Duration::from_secs(45));
        if let Err(e) = type_command(inst, attempt) {
            log!("typing in Recovery failed ({e:#}); trying again");
        }
        attempt += 1;
        std::thread::sleep(Duration::from_secs(10));
    }
    while inst.running() {
        if start.elapsed() > limit {
            bail!(
                "Recovery's script did not finish within {} min{}{}",
                limit.as_secs() / 60,
                shot(inst),
                keep_log(setup)
            );
        }
        std::thread::sleep(Duration::from_secs(5));
    }
    Ok(())
}

fn type_command(inst: &Instance, attempt: u32) -> Result<()> {
    let pause = |s| std::thread::sleep(patient(s));
    let mut vnc = Client::connect(inst.vnc_port(), &inst.ensure_vnc_password()?)?;
    // In case it shows its list of languages, with one chosen.
    if attempt % 2 == 1 {
        vnc.press(&[key::RETURN])?;
        pause(15);
    }
    // Shift-Command-T opens Terminal.
    vnc.press(&[key::SHIFT, key::SUPER, 't' as u32])?;
    pause(8);
    vnc.type_text(RUN_SCRIPT)?;
    vnc.press(&[key::RETURN])
}

/// Wait until the installer, which restarts the VM a few times, is done and the new system waits
/// for a user: then its disk is quiet.
fn wait_installed(inst: &Instance) -> Result<()> {
    let start = Instant::now();
    let mut quiet = Quiet::default();
    loop {
        std::thread::sleep(Duration::from_secs(30));
        ensure!(
            inst.running(),
            "the VM ended while macOS was being installed (see {}/qemu.log)",
            inst.dir.display()
        );
        let bytes = qemu::Qmp::connect(inst)
            .and_then(|mut q| q.execute("query-blockstats", None))
            .map(|stats| disk_bytes(&stats, "disk"))?
            .context("QEMU doesn't report the disk's use")?;
        if quiet.add(bytes, crate::host::patience()) && start.elapsed() > patient(600) {
            return Ok(());
        }
        if start.elapsed() > patient(4 * 3600) {
            bail!("macOS was not installed in time{}", shot(inst));
        }
    }
}

/// Tells when a disk has had next to no traffic for 6 minutes (times `patience`), from looks 30 s
/// apart.
#[derive(Default)]
struct Quiet {
    last: u64,
    looks: u32,
}

impl Quiet {
    fn add(&mut self, bytes: u64, patience: u32) -> bool {
        let busy = bytes.abs_diff(self.last) > 8 << 20;
        self.last = bytes;
        self.looks = if busy { 0 } else { self.looks + 1 };
        self.looks >= 12 * patience
    }
}

/// Bytes read from and written to the drive `id`, in `query-blockstats`' reply.
fn disk_bytes(stats: &serde_json::Value, id: &str) -> Option<u64> {
    let drive = stats.as_array()?.iter().find(|d| d["device"] == id)?;
    Some(drive["stats"]["rd_bytes"].as_u64()? + drive["stats"]["wr_bytes"].as_u64()?)
}

/// Keep a picture of the VM's screen for the user; where it is, in brackets.
fn shot(inst: &Instance) -> String {
    let file = cache_dir().join("macos-build.png");
    match crate::screen::screenshot(inst).map(|png| std::fs::write(&file, png)) {
        Ok(Ok(())) => format!(" (its last screen is in {})", file.display()),
        _ => String::new(),
    }
}

/// Keep recovery.sh's log, which is on a disk that goes with the build.
fn keep_log(setup: &Path) -> String {
    let file = cache_dir().join("macos-build.log");
    match read_back(setup, "log").map(|log| std::fs::write(&file, log)) {
        Some(Ok(())) => format!(" (its log is in {})", file.display()),
        _ => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // A key made for this test, and openssl's signature with it.
    const KEY: &str = "D7DE6CAD045F22D613115891C800F619A8A649C48C129B9B257FF9BC686915810A158735C2B46873\
         E372581BB034D827C75FB3E591D577B47BD4CF7FD456406051D582387A379AD3C7FCDD6057397B71\
         E94955D78ADE0F751DB640C6D54CB867F4672718D6F7F1FCF8A3E863B305ACB8B2DB564D7E28F81D\
         F61EEBD1A8305E9EDF39761FCD5E25D06654879724769ECEF6B5D2C4BAB169A7214A6D7D3294F107\
         C94AB2151237A7B91E3E0E6D290196AA5056B795CC21953007F2E141CECB3CB08C813C1A6B73387A\
         DC96CB4B26FF1E6ADADF2361F0883737726CBFE96C4AA791504DF5C6DB458FCB147015AB09AB7F7B\
         5A063414255E3BADBD14E9A76B549C8D";
    const SIGNATURE: &str = "9b67d8e212c32191ba7a8ca5ff2e0392c276fae08a18b56052454f743e553f1205d8b2f6155b1be1\
         2e68870850a2646f1a9daed3f2701bd4f8d09ff0bdbefc2820381df25f372d53596ebcc88763ddbf\
         7adb229d9df785f1899a7dc92d09b076462ee427b3f4927e7897dfe350dd3695f470a1354093f7b7\
         388ec08bea2d9f3671e3bd73af8664c4211f4cee9db504a86c391ced69eebfec32164e00f63fd287\
         9e0e9c141443edb5b729922bce7d18ea6898c239e51a69e2d5b292da76aa627bc8182e8d7653e226\
         8661fd29654a0317108dd11fc6758ff14729b684d275ce5863e4bfa01f0813630b8fa1f0e0b0d0ef\
         dad5d64c3ee5c4cd9f59c7d50bbc6dd0";
    fn bytes(hex: &str) -> Vec<u8> {
        (0..hex.len() / 2)
            .map(|i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).unwrap())
            .collect()
    }

    /// A chunklist of the parts "first" and "part2!", as Apple's are made.
    fn chunklist() -> Vec<u8> {
        use sha2::{Digest, Sha256};
        let mut list = b"CNKL\x24\0\0\0\x01\x01\x01\0".to_vec();
        for n in [2u64, 0x24, 0x24 * 3] {
            list.extend(n.to_le_bytes());
        }
        for part in ["first", "part2!"] {
            list.extend((part.len() as u32).to_le_bytes());
            list.extend(Sha256::digest(part));
        }
        list.extend(bytes(SIGNATURE).iter().rev());
        list
    }

    #[test]
    fn only_a_signed_and_whole_download_passes() {
        let key = Number::from_hex(KEY);
        let chunks = signed_chunks(&chunklist(), &key).unwrap();
        assert_eq!(chunks.len(), 2);
        let check = |image: &str| verify_chunks(&mut image.as_bytes(), &chunks);
        check("firstpart2!").unwrap();
        for bad in ["firstpart2", "firstpart2!!", "firstpart3!", ""] {
            assert!(check(bad).is_err(), "{bad}");
        }

        // Any changed byte, another key, and no signature at all.
        for i in [0x24, 0x30, chunklist().len() - 1] {
            let mut list = chunklist();
            list[i] ^= 1;
            assert!(signed_chunks(&list, &key).is_err(), "byte {i}");
        }
        assert!(signed_chunks(&chunklist(), &Number::from_hex(APPLE_KEY)).is_err());
        assert!(signed_chunks(&chunklist()[..0x6c], &key).is_err());
        assert!(signed_chunks(b"", &key).is_err());
    }

    #[test]
    fn a_recovery_session_is_found_in_the_servers_headers() {
        let headers = "HTTP/1.1 200 OK\r\nServer: x\r\nset-cookie: session=ab~cd; path=/\r\n\r\n";
        assert_eq!(session_cookie(headers).as_deref(), Some("session=ab~cd"));
        assert_eq!(session_cookie("Set-Cookie: other=1\r\n"), None);
        let request = recovery_request("Mac-1", "default").unwrap();
        let sizes: Vec<_> = request
            .lines()
            .map(|l| l.split_once('=').unwrap())
            .map(|(k, v)| (k, v.len()))
            .collect();
        assert_eq!(
            sizes,
            [
                ("cid", 16),
                ("sn", 17),
                ("bid", 5),
                ("k", 64),
                ("fg", 64),
                ("os", 7)
            ]
        );
    }

    #[test]
    fn downloads_only_come_from_apple() {
        assert!(from_apple(
            "http://oscdn.apple.com/content/x/BaseSystem.dmg"
        ));
        for url in [
            "http://oscdn.apple.com.example.org/x",
            "http://example.org/.apple.com",
            "file:///x.apple.com/",
            "oscdn.apple.com/x",
        ] {
            assert!(!from_apple(url), "{url}");
        }
    }

    #[test]
    fn builds_need_a_known_release_and_the_users_word() {
        let image = |name: &str| name.parse::<Image>().unwrap();
        check_release(&image("macos-15")).unwrap();
        let e = check_release(&image("macos-27")).unwrap_err().to_string();
        assert!(e.contains("Apple's own processors"), "{e}");
        assert!(check_release(&image("macos-14")).is_err());
        let e = require_consent(&image("macos-15"), false).unwrap_err();
        assert!(e.to_string().contains("--accept-apple-license"), "{e}");
        require_consent(&image("macos-15"), true).unwrap();
    }

    #[test]
    fn an_smc_key_must_fit_qemus_configuration() {
        assert!(valid_smc_key(&"k".repeat(64)).is_ok());
        for bad in [
            "",
            "short",
            &"k".repeat(65),
            &format!("{}\"", "k".repeat(63)),
        ] {
            assert!(valid_smc_key(bad).is_err(), "{bad}");
        }
        assert_eq!(
            smc_config_text("k"),
            "[device \"smc\"]\n  driver = \"isa-applesmc\"\n  osk = \"k\"\n"
        );
    }

    #[test]
    fn the_host_must_ignore_unknown_registers() {
        let file = std::env::temp_dir().join(format!("agentpc-msrs-{}", std::process::id()));
        for (text, ok) in [("Y\n", true), ("1\n", true), ("N\n", false)] {
            std::fs::write(&file, text).unwrap();
            assert_eq!(check_msrs(&file).is_ok(), ok, "{text}");
        }
        std::fs::remove_file(&file).unwrap();
        assert!(check_msrs(&file).is_err());
    }

    #[test]
    fn a_third_running_vm_is_refused() {
        let names = ["a", "b"].map(String::from);
        check_running(&names[..1]).unwrap();
        let e = check_running(&names).unwrap_err().to_string();
        assert!(e.starts_with("a and b already run"), "{e}");
    }

    #[test]
    fn processors_come_in_packages_of_a_power_of_two() {
        assert_eq!(smp(4), "4,sockets=1,cores=4,threads=1");
        assert_eq!(smp(6), "6,sockets=3,cores=2,threads=1");
        assert_eq!(smp(3), "3,sockets=3,cores=1,threads=1");
    }

    #[test]
    fn the_clock_rate_is_kept_while_it_holds() {
        assert_eq!(steady_khz(None, 3_000_000), 3_000_000);
        assert_eq!(steady_khz(Some(3_000_100), 3_000_000), 3_000_100);
        assert_eq!(steady_khz(Some(2_400_000), 3_000_000), 3_000_000);
    }

    #[test]
    fn a_disk_counts_as_quiet_after_six_minutes() {
        let mut q = Quiet::default();
        assert!(!q.add(1 << 30, 1));
        for _ in 0..11 {
            assert!(!q.add(1 << 30, 1));
        }
        assert!(q.add((1 << 30) + 4096, 1));
        assert!(!q.add(2 << 30, 1));
        let stats = serde_json::json!([
            {"device": "setup", "stats": {"rd_bytes": 1, "wr_bytes": 1}},
            {"device": "disk", "stats": {"rd_bytes": 5, "wr_bytes": 7}},
        ]);
        assert_eq!(disk_bytes(&stats, "disk"), Some(12));
        assert_eq!(disk_bytes(&stats, "other"), None);
    }

    #[test]
    fn a_setting_opencore_no_longer_has_is_an_error() {
        let mut settings = Dictionary::new();
        settings.insert("A".to_string(), Dictionary::new().into());
        let e = set(&mut settings, "A/B", true.into()).unwrap_err();
        assert!(e.to_string().contains("no A/B"), "{e}");
    }

    #[test]
    fn an_emulated_processor_has_nothing_of_kvm() {
        assert!(cpu_for(false, 1).contains("kvm=on,+invtsc"));
        let emulated = cpu_for(true, 3_000_000_000);
        assert!(!emulated.contains("kvm") && emulated.contains("smap=off"));
        assert!(emulated.ends_with("tsc-frequency=3000000000"));
    }

    #[test]
    fn an_emulated_macos_gets_avx2_and_more_time() {
        ensure_avx2("8.2.2").unwrap();
        ensure_avx2("10.0").unwrap();
        assert!(ensure_avx2("6.2.0").is_err());
        assert!(boot_args(true).ends_with(" vti=9"));
        assert_eq!(boot_args(false), "keepsyms=1");
    }

    /// Starts a VM as for Recovery, but with OpenCore's own shell where Apple's boot loader would be,
    /// and leaves a picture of it in `opencore.png`: AGENTPC_HOME=$(mktemp -d) AGENTPC_APPLE_SMC_KEY=(any 64
    /// letters) cargo test opencore_starts -- --ignored
    #[test]
    #[ignore = "downloads OpenCore and starts a VM"]
    fn opencore_starts_in_a_vm() {
        crate::image::ensure_ssh_key().unwrap();
        std::fs::create_dir_all(cache_dir()).unwrap();
        let archive = opencore().unwrap();
        let mac = Mac {
            model: mac_model("15"),
            uuid: crate::macos::random_uuid().unwrap(),
        };
        let image: Image = "macos-15".parse().unwrap();
        let inst = Instance::create_scratch("_opencore", &image).unwrap();
        let (setup, recovery) = (inst.dir.join("setup.img"), inst.dir.join("recovery.img"));
        setup_disk(&setup, &archive, &mac, "install", Start::Recovery).unwrap();
        let mut zip = zip::ZipArchive::new(std::fs::File::open(&archive).unwrap()).unwrap();
        let mut shell = Vec::new();
        let name = "X64/EFI/OC/Tools/OpenShell.efi";
        zip.by_name(name).unwrap().read_to_end(&mut shell).unwrap();
        let loader = "System/Library/CoreServices/boot.efi".to_string();
        crate::image::fat_disk(&recovery, "RECOVERY", 64 << 20, &[(loader, shell)]).unwrap();
        let disk = inst.disk().to_string_lossy().into_owned();
        quiet("qemu-img", &["create", "-q", "-f", "qcow2", &disk, "1G"]).unwrap();
        qemu::create_vars(&inst.vars()).unwrap();
        let mut extra = setup_drive(&setup);
        extra.extend(sata_drive("recovery", &recovery, 3, 2));
        qemu::start(&inst, &extra).unwrap();
        std::thread::sleep(patient(15));
        let running = inst.running();
        let png = crate::screen::screenshot(&inst);
        qemu::quit(&inst);
        std::fs::remove_dir_all(&inst.dir).unwrap();
        assert!(running, "the VM ended");
        std::fs::write(home().join("opencore.png"), png.unwrap()).unwrap();
    }

    /// Downloads OpenCore and has its own checker judge the settings; run with AGENTPC_HOME set
    /// to a scratch folder: cargo test opencore_accepts -- --ignored
    #[test]
    #[ignore = "downloads OpenCore"]
    fn opencore_accepts_its_settings() {
        crate::image::ensure_ssh_key().unwrap();
        std::fs::create_dir_all(cache_dir()).unwrap();
        let archive = opencore().unwrap();
        let mut zip = zip::ZipArchive::new(std::fs::File::open(&archive).unwrap()).unwrap();
        let checker = home().join("ocvalidate");
        let mut f = std::fs::File::create(&checker).unwrap();
        let name = "Utilities/ocvalidate/ocvalidate.linux";
        std::io::copy(&mut zip.by_name(name).unwrap(), &mut f).unwrap();
        drop(f);
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&checker, std::fs::Permissions::from_mode(0o700)).unwrap();
        for (name, model, start) in [
            ("recovery-15", "iMac19,1", Start::Recovery),
            ("any-15", "iMac19,1", Start::Any),
            ("recovery-26", "iMac20,1", Start::Recovery),
            ("any-26", "iMac20,1", Start::Any),
        ] {
            let disk = home().join(format!("{name}.img"));
            let mac = Mac {
                model: mac_model(name.rsplit('-').next().unwrap()),
                uuid: crate::macos::random_uuid().unwrap(),
            };
            setup_disk(&disk, &archive, &mac, "install", start).unwrap();
            for file in ["EFI/OC/config.plist", "final.plist"] {
                let plist = home().join("config.plist");
                std::fs::write(&plist, read_back(&disk, file).unwrap()).unwrap();
                let out = Command::new(&checker).arg(&plist).output().unwrap();
                let text = String::from_utf8_lossy(&out.stdout);
                assert!(out.status.success(), "{file}: {text}");
                let settings = Value::from_file(&plist).unwrap();
                let generic = &settings.as_dictionary().unwrap()["PlatformInfo"];
                let generic = &generic.as_dictionary().unwrap()["Generic"];
                let generic = generic.as_dictionary().unwrap();
                assert_eq!(generic["SystemProductName"].as_string(), Some(model));
            }
            let stage = format!("install 85899345920 {}", crate::host::patience());
            assert_eq!(read_back(&disk, "stage").unwrap(), stage);
            assert_eq!(read_back(&disk, "result"), None);
            let hidden = read_back(&disk, "EFI/BOOT/.contentVisibility");
            assert_eq!(hidden.as_deref(), Some("Disabled"));
        }
    }
}
