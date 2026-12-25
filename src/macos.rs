//! Building a macOS image: find Apple's restore image, install it, make the `agent` user, turn
//! off System Integrity Protection and install the desktop driver. Everything is done by the
//! VM's own helper (`vz`), SSH and, in Recovery, typing over VNC.
//!
//! macOS 27 hosts can create the user of a new macOS 27 guest themselves. For older ones the
//! user is written into the stopped VM's disk, the method of trycua's lume (MIT).

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use plist::{Dictionary, Value};

use crate::instance::{Image, Instance, cache_dir, host_macos_major, ssh_key};
use crate::vz::{self, Boot, rfb::key};
use crate::{log, qemu};

pub const SETUP: &str = include_str!("../guests/macos/setup.sh");

const DISK_GB: u64 = 80;

/// Free space a build needs besides the restore image: the installed system, its snapshot's
/// memory and room to spare. The image, the snapshot's disk and the build's own are APFS clones
/// of one another, so they count once.
pub const BUILD_GB: u64 = 50;
/// What a restore image takes in the cache.
const RESTORE_IMAGE_GB: u64 = 18;

/// The first macOS that can create a guest's user by itself (as host and guest).
const PROVISIONS: u32 = 27;

/// Restore images Apple still serves, for releases older than this Mac's (for its own, Apple's
/// framework names the latest). No checksum is kept: the installer checks every part of a
/// restore image against Apple's signature.
const RESTORE_IMAGES: [(u32, &str); 4] = [
    (
        14,
        "https://updates.cdn-apple.com/2024SummerFCS/fullrestores/062-52859/932E0A8F-6644-4759-82DA-F8FA8DEA806A/UniversalMac_14.6.1_23G93_Restore.ipsw",
    ),
    (
        15,
        "https://updates.cdn-apple.com/2025SummerFCS/fullrestores/093-10809/CFD6DD38-DAF0-40DA-854F-31AAD1294C6F/UniversalMac_15.6.1_24G90_Restore.ipsw",
    ),
    (
        26,
        "https://updates.cdn-apple.com/2026SummerFCS/fullrestores/140-75212/A2A24B94-1FC1-45A3-93F7-C51B02AF1F4D/UniversalMac_26.6.2_25G83_Restore.ipsw",
    ),
    (
        27,
        "https://updates.cdn-apple.com/2026FallFCS/4686dae0-e307-41d0-91de-505318423d84/UniversalMac_27.3_26C62_Restore.ipsw",
    ),
];

/// A restore image on this Mac to install `image` from, downloaded if need be.
pub fn restore_image(image: &Image, given: Option<PathBuf>) -> Result<(PathBuf, vz::RestoreImage)> {
    let want: u32 = image.version.parse().context("not a macOS release")?;
    let path = match given {
        Some(p) if p.is_file() => p,
        Some(p) => bail!("restore image {} not found", p.display()),
        None => download(&url_for(want)?)?,
    };
    let found = vz::restore_image(Some(&path))?;
    if found.major() != Some(want) {
        bail!(
            "{} is macOS {}, not {want}; build it as macos-{}",
            path.display(),
            found.version,
            found.major().unwrap_or_default()
        );
    }
    if !found.supported {
        bail!(
            "this Mac can't run macOS {} in a VM; update macOS, or build an older one",
            found.version
        );
    }
    Ok((path, found))
}

fn url_for(want: u32) -> Result<String> {
    let known = RESTORE_IMAGES.iter().find(|(v, _)| *v == want);
    // Apple only names the latest one this Mac can run.
    if host_macos_major().is_none_or(|h| h == want) || known.is_none() {
        match vz::restore_image(None) {
            Ok(latest) if latest.major() == Some(want) => return Ok(latest.url),
            Ok(_) => {}
            Err(e) => log!("Apple's latest restore image is unknown ({e:#})"),
        }
    }
    known
        .map(|(_, url)| url.to_string())
        .with_context(|| unknown_release(want, host_macos_major()))
}

/// Why `want` can't be downloaded, with the releases that can and that this Mac can run.
fn unknown_release(want: u32, host: Option<u32>) -> String {
    let mut s = format!("no download known for macOS {want}; pass --iso <restore image>.ipsw");
    let others: Vec<String> = RESTORE_IMAGES
        .iter()
        .filter(|(v, _)| host.is_none_or(|h| *v <= h))
        .map(|(v, _)| format!("macos-{v}"))
        .collect();
    if !others.is_empty() {
        s += &format!(", or use one of: {}", others.join(", "));
    }
    s
}

/// Apple's file for `url`, kept in the cache; an interrupted download is resumed.
fn download(url: &str) -> Result<PathBuf> {
    let name = url
        .rsplit('/')
        .next()
        .filter(|n| n.ends_with(".ipsw") && url.starts_with("https://"))
        .with_context(|| format!("not a restore image: {url}"))?;
    let dest = cache_dir().join(name);
    if dest.is_file() {
        return Ok(dest);
    }
    let part = dest.with_extension("ipsw.part");
    std::fs::create_dir_all(cache_dir())?;
    let have = crate::image::allocated(&part)
        + crate::image::allocated(&dest.with_extension("ipsw.pieces"));
    crate::ops::ensure_free_space(
        BUILD_GB + RESTORE_IMAGE_GB.saturating_sub(have >> 30),
        &format!("download {name} and build from it"),
    )?;
    log!("downloading {name} from Apple (~18 GB, resumable)");
    if crate::fetch::in_pieces(url, &part, None).with_context(|| {
        format!("downloading {name} failed; run it again to resume, or pass --iso <file>.ipsw")
    })? {
        std::fs::rename(&part, &dest)?;
        return Ok(dest);
    }
    let st = Command::new("curl")
        .args(["-fL", "--retry", "3", "-C", "-", "--connect-timeout", "30"])
        .args(["--speed-limit", "1024", "--speed-time", "120", "-#", "-o"])
        .arg(&part)
        .arg(url)
        .status()
        .context("run curl")?;
    if !st.success() {
        bail!("downloading {name} failed; run it again to resume, or pass --iso <file>.ipsw");
    }
    std::fs::rename(&part, &dest)?;
    Ok(dest)
}

/// Install `ipsw` into the scratch VM and leave it running, ready for `image::prepare_guest`.
pub fn build(inst: &Instance, ipsw: &Path, release: &vz::RestoreImage) -> Result<()> {
    // The scratch VM's log is deleted with it, so its end goes into the error.
    build_in(inst, ipsw, release).map_err(|e| match crate::ops::read_log(inst, "qemu", 15) {
        Ok(log) if !log.trim().is_empty() => e.context(format!(
            "the build failed; the VM's log ended:\n{}\n",
            log.trim_end()
        )),
        _ => e,
    })
}

fn build_in(inst: &Instance, ipsw: &Path, release: &vz::RestoreImage) -> Result<()> {
    log!("installing macOS {} ({})", release.version, release.build);
    vz::install(inst, ipsw, DISK_GB)?;
    let both = |v: Option<u32>| v.is_some_and(|v| v >= PROVISIONS);
    let offline = !(both(host_macos_major()) && both(release.major()));
    log!("creating the agent user");
    if offline {
        first_boot(inst)?;
        write_user(inst, release)?;
        vz::start(inst, Boot::Normal)?;
    } else {
        vz::start(inst, Boot::Provision)?;
    }
    wait_password_login(inst, Duration::from_secs(900))?;
    bootstrap(inst, offline)?;
    disable_sip(inst)?;
    log!("installing the desktop driver");
    crate::image::run_guest_script(inst, SETUP, "setup")?;
    // From a fresh login the driver starts with its grants, as it will in every VM.
    restart(inst)?;
    let took = crate::ops::wait_ready(inst, Duration::from_secs(600))?;
    log!("{} ready in {}s", inst.name, took.as_secs());
    Ok(())
}

fn restart(inst: &Instance) -> Result<()> {
    qemu::stop(inst)?;
    vz::start(inst, Boot::Normal)
}

/// Boot the new system once: it makes the folders and databases the user goes into. It is done
/// when Setup Assistant is up, which first shows as traffic on the network.
fn first_boot(inst: &Instance) -> Result<()> {
    vz::start(inst, Boot::Normal)?;
    let deadline = Instant::now() + Duration::from_secs(900);
    while !qemu::Qmp::connect(inst)
        .and_then(|mut q| q.hmp("info usernet"))
        .is_ok_and(|t| guest_talks(&t))
    {
        if !inst.running() {
            bail!("the VM stopped during its first boot");
        }
        if Instant::now() > deadline {
            bail!("the new macOS did not come up within 15 min");
        }
        std::thread::sleep(Duration::from_secs(3));
    }
    std::thread::sleep(Duration::from_secs(20));
    // There is nobody to ask for a clean shutdown yet; APFS stands a power cut.
    qemu::quit(inst);
    Ok(())
}

/// Whether `info usernet` lists a connection the guest itself opened. (The SSH forward is
/// always there.)
fn guest_talks(usernet: &str) -> bool {
    usernet
        .lines()
        .any(|l| l.contains("10.0.2.15") && !l.contains("HOST_FORWARD"))
}

/// Create the user on the stopped VM's disk, with its Data volume mounted on this Mac.
fn write_user(inst: &Instance, release: &vz::RestoreImage) -> Result<()> {
    vz::wait_released(inst)?;
    let disk = inst.disk();
    let out = tool(
        "hdiutil",
        &["attach", "-readwrite", "-nomount", &disk.to_string_lossy()],
    )?;
    let whole = whole_disk(&out).context("hdiutil did not say where it attached the disk")?;
    let done = (|| {
        let info = tool("diskutil", &["info", "-plist", &format!("{whole}s2")])?;
        let container = dict(info.as_bytes())?
            .get("APFSContainerReference")
            .and_then(Value::as_string)
            .context("the new disk has no APFS container")?
            .to_string();
        let list = tool("diskutil", &["apfs", "list", "-plist", &container])?;
        let data =
            data_volume(&dict(list.as_bytes())?).context("the new disk has no Data volume")?;
        tool("diskutil", &["mount", &data])?;
        let info = tool("diskutil", &["info", "-plist", &data])?;
        let mount = dict(info.as_bytes())?
            .get("MountPoint")
            .and_then(Value::as_string)
            .filter(|m| !m.is_empty())
            .context("the new disk's Data volume did not mount")?
            .to_string();
        create_user(Path::new(&mount), &Hash::new()?, release)
    })();
    let _ = tool("diskutil", &["unmountDisk", "force", &whole]);
    let gone = tool("hdiutil", &["detach", &whole])
        .or_else(|_| tool("hdiutil", &["detach", "-force", &whole]));
    done?;
    // The VM must not start while this Mac still has its disk.
    gone.map(|_| ())
}

fn tool(name: &str, args: &[&str]) -> Result<String> {
    let out = Command::new(name)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("run {name}"))?;
    if !out.status.success() {
        bail!(
            "{name} {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn dict(xml: &[u8]) -> Result<Dictionary> {
    Value::from_reader(std::io::Cursor::new(xml))?
        .into_dictionary()
        .context("not a dictionary")
}

/// The whole disk (`/dev/disk4`) in `hdiutil attach`'s table.
fn whole_disk(out: &str) -> Option<String> {
    let line = out.lines().find(|l| l.contains("GUID_partition_scheme"))?;
    line.split_whitespace().next().map(str::to_string)
}

/// The Data volume's device in `diskutil apfs list -plist <container>`.
fn data_volume(list: &Dictionary) -> Option<String> {
    let volumes = list
        .get("Containers")?
        .as_array()?
        .iter()
        .filter_map(|c| c.as_dictionary()?.get("Volumes")?.as_array())
        .flatten();
    volumes
        .filter_map(Value::as_dictionary)
        .find(|v| {
            v.get("Roles")
                .and_then(Value::as_array)
                .is_some_and(|r| r.iter().any(|r| r.as_string() == Some("Data")))
        })?
        .get("DeviceIdentifier")?
        .as_string()
        .map(str::to_string)
}

/// The stored form of the password `agent`, and the user's new UUID.
struct Hash {
    salt: [u8; 32],
    uuid: String,
}

impl Hash {
    fn new() -> Result<Self> {
        use std::io::Read;
        let mut r = [0u8; 32];
        std::fs::File::open("/dev/urandom")?.read_exact(&mut r)?;
        Ok(Self {
            salt: r,
            uuid: random_uuid()?,
        })
    }
}

/// A version 4 UUID.
pub(crate) fn random_uuid() -> Result<String> {
    use std::io::Read;
    let mut r = [0u8; 16];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut r)?;
    let hex: String = r.iter().map(|b| format!("{b:02X}")).collect();
    Ok(format!(
        "{}-{}-4{}-A{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[13..16],
        &hex[17..20],
        &hex[20..32]
    ))
}

const ROUNDS: u32 = 50_000;

/// PBKDF2-HMAC-SHA512, 128 bytes: what macOS keeps of a password.
fn pbkdf2(password: &[u8], salt: &[u8], rounds: u32) -> Vec<u8> {
    use hmac::{Hmac, KeyInit, Mac};
    let base = Hmac::<sha2::Sha512>::new_from_slice(password).expect("HMAC takes any key");
    let prf = |data: &[&[u8]]| -> [u8; 64] {
        let mut mac = base.clone();
        for d in data {
            mac.update(d);
        }
        mac.finalize().into_bytes().into()
    };
    let mut out = Vec::with_capacity(128);
    for block in 1..=2u32 {
        let mut u = prf(&[salt, &block.to_be_bytes()]);
        let mut t = u;
        for _ in 1..rounds {
            u = prf(&[&u]);
            for (t, u) in t.iter_mut().zip(u) {
                *t ^= u;
            }
        }
        out.extend(t);
    }
    out
}

/// `/etc/kcpassword`, which logs the user in at boot: the password, ended by NULs up to a
/// multiple of 12, XORed with Apple's fixed key.
fn kcpassword(password: &str) -> Vec<u8> {
    const KEY: [u8; 11] = [
        0x7d, 0x89, 0x52, 0x23, 0xd2, 0xbc, 0xdd, 0xea, 0xa3, 0xb9, 0x1f,
    ];
    let mut p = password.as_bytes().to_vec();
    p.resize(p.len() + 12 - p.len() % 12, 0);
    p.iter()
        .zip(KEY.iter().cycle())
        .map(|(a, b)| a ^ b)
        .collect()
}

/// Setup Assistant's notes of what a user has seen; one that is missing brings its page back.
/// `prepare.sh` writes them too.
const SEEN: [&str; 23] = [
    "DidSeeAccessibility",
    "DidSeeActivationLock",
    "DidSeeAppStore",
    "DidSeeAppearance",
    "DidSeeAppearanceSetup",
    "DidSeeApplePaySetup",
    "DidSeeAutoUpdatePrompt",
    "DidSeeCloudSetup",
    "DidSeeExpressSettings",
    "DidSeeIntelligence",
    "DidSeeLockdownMode",
    "DidSeePrivacy",
    "DidSeeScreenTime",
    "DidSeeSiriSetup",
    "DidSeeSoftwareUpdateSetup",
    "DidSeeSyncSetup",
    "DidSeeSyncSetup2",
    "DidSeeTermsOfAddress",
    "DidSeeTouchIDSetup",
    "DidSeeTrueToneSetup",
    "DidSeeiCloudLoginForStorageServices",
    "SkipExpressSettingsUpdating",
    "SkipFirstLoginOptimization",
];

/// loginwindow's note of the release a user last logged in to. Without one it takes the user for
/// a new account and opens Setup Assistant, whatever `SEEN` says. None for a version or build of
/// a form whose numbers aren't known.
fn login_stamp(release: &vz::RestoreImage) -> Option<Dictionary> {
    let mut version = release.version.split('.').map(str::parse::<u8>);
    let mut part = |needed: bool| match version.next() {
        Some(n) => n.ok(),
        None => (!needed).then_some(0),
    };
    let (major, minor, patch) = (part(true)?, part(false)?, part(false)?);
    let system = u64::from(major) << 24 | u64::from(minor) << 16 | u64::from(patch) << 8;
    let build = &release.build;
    let at = build.find(|c: char| c.is_ascii_uppercase())?;
    let train = u64::from(build.as_bytes()[at] - b'A');
    let (darwin, daily) = (
        build[..at].parse::<u16>().ok()?,
        build[at + 1..].parse::<u16>().ok()?,
    );
    if daily >= 2048 {
        return None;
    }
    let number = u64::from(darwin) << 21 | train << 16 | u64::from(daily) << 5;
    Some(Dictionary::from_iter([
        ("BuildVersionStampAsNumber", Value::from(number)),
        ("BuildVersionStampAsString", Value::from(build.as_str())),
        ("SystemVersionStampAsNumber", Value::from(system)),
        (
            "SystemVersionStampAsString",
            Value::from(release.version.as_str()),
        ),
    ]))
}

/// Whether Setup Assistant is on the guest's screen, in front of everything.
pub fn setup_assistant_runs(inst: &Instance) -> Result<bool> {
    // The brackets keep pgrep from finding the shell that runs it.
    let out = crate::ops::ssh(inst, "pgrep -f '[S]etup Assistant.app/Contents/MacOS/'")?;
    match out.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => bail!(
            "could not check for Setup Assistant: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ),
    }
}

fn strings(v: &[&str]) -> Value {
    Value::Array(v.iter().map(|s| Value::from(*s)).collect())
}

/// Write the user `agent` (an administrator who logs in at boot, with SSH on) into the Data
/// volume mounted at `root`, as Setup Assistant would have.
fn create_user(root: &Path, hash: &Hash, release: &vz::RestoreImage) -> Result<()> {
    let node = root.join("private/var/db/dslocal/nodes/Default");
    // Closed to others, and on a volume without owners to this user too.
    for dir in [node.clone(), node.join("users"), node.join("groups")] {
        set_mode(&dir, 0o700)?;
    }
    let users = node.join("users");
    for e in std::fs::read_dir(&users)?.flatten() {
        let uid = read(&e.path()).ok().and_then(|r| {
            r.get("uid")?
                .as_array()?
                .first()?
                .as_string()
                .map(String::from)
        });
        if uid.as_deref() == Some("501") {
            bail!("the new macOS already has a user ({})", e.path().display());
        }
    }

    let mut inner = Dictionary::new();
    inner.insert(
        "entropy".into(),
        Value::Data(pbkdf2(b"agent", &hash.salt, ROUNDS)),
    );
    inner.insert("iterations".into(), Value::from(u64::from(ROUNDS)));
    inner.insert("salt".into(), Value::Data(hash.salt.to_vec()));
    let mut shadow = Dictionary::new();
    shadow.insert("SALTED-SHA512-PBKDF2".into(), Value::Dictionary(inner));
    let mut shadow_data = Vec::new();
    Value::Dictionary(shadow).to_writer_binary(&mut shadow_data)?;

    let mut user = Dictionary::new();
    for (key, value) in [
        (
            "authentication_authority",
            ";ShadowHash;HASHLIST:<SALTED-SHA512-PBKDF2>",
        ),
        ("generateduid", hash.uuid.as_str()),
        ("gid", "20"),
        ("home", "/Users/agent"),
        ("name", "agent"),
        ("passwd", "********"),
        ("realname", "agent"),
        ("shell", "/bin/bash"),
        ("uid", "501"),
        ("unlockOptions", "0"),
        ("_writers_UserCertificate", "agent"),
        ("_writers_hint", "agent"),
        ("_writers_jpegphoto", "agent"),
        ("_writers_passwd", "agent"),
        ("_writers_picture", "agent"),
        ("_writers_realname", "agent"),
    ] {
        user.insert(key.into(), strings(&[value]));
    }
    user.insert(
        "ShadowHashData".into(),
        Value::Array(vec![Value::Data(shadow_data)]),
    );
    write(&users.join("agent.plist"), user, 0o600)?;

    for group in ["admin", "staff"] {
        let path = node.join("groups").join(format!("{group}.plist"));
        let mut record = read(&path)?;
        for (key, member) in [("users", "agent"), ("groupmembers", hash.uuid.as_str())] {
            let mut list = record
                .get(key)
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            list.push(Value::from(member));
            record.insert(key.into(), Value::Array(list));
        }
        write(&path, record, 0o600)?;
    }

    let home = root.join("Users/agent");
    for dir in [
        "Library/Preferences/ByHost",
        "Desktop",
        "Documents",
        "Downloads",
    ] {
        std::fs::create_dir_all(home.join(dir))?;
    }
    std::fs::write(home.join(".CFUserTextEncoding"), "0x1F5:0x0:0x0\n")?;
    let mut seen: Dictionary = SEEN
        .into_iter()
        .map(|k| (k.to_string(), Value::from(true)))
        .collect();
    for (key, value) in [
        ("LastSeenBuddyBuildVersion", &release.build),
        ("LastSeenCloudProductVersion", &release.version),
    ] {
        seen.insert(key.into(), Value::from(value.as_str()));
    }
    seen.insert(
        "MiniBuddyShouldLaunchToResumeSetup".into(),
        Value::from(false),
    );
    if let Some(stamp) = login_stamp(release) {
        update(&home.join("Library/Preferences/loginwindow.plist"), stamp)?;
    }
    for path in [
        home.join("Library/Preferences/com.apple.SetupAssistant.plist"),
        root.join("Library/Preferences/com.apple.SetupAssistant.plist"),
    ] {
        update(&path, seen.clone())?;
    }
    overwrite(&root.join("private/var/db/.AppleSetupDone"), b"", 0o644)?;

    let login = root.join("Library/Preferences/com.apple.loginwindow.plist");
    let mut record = if login.exists() {
        read(&login)?
    } else {
        Dictionary::new()
    };
    // A first login noted there would bring Setup Assistant back.
    if let Some(info) = record
        .get_mut("AccountInfo")
        .and_then(Value::as_dictionary_mut)
    {
        info.remove("FirstLogins");
    }
    record.insert("autoLoginUser".into(), Value::from("agent"));
    record.insert("GuestEnabled".into(), Value::from(false));
    record.insert("lastUser".into(), Value::from("loggedIn"));
    record.insert("lastUserName".into(), Value::from("agent"));
    write(&login, record, 0o644)?;
    overwrite(
        &root.join("private/etc/kcpassword"),
        &kcpassword("agent"),
        0o600,
    )?;

    let launchd = root.join("private/var/db/com.apple.xpc.launchd");
    std::fs::create_dir_all(&launchd)?;
    let ssh = Dictionary::from_iter([("com.openssh.sshd".to_string(), Value::from(false))]);
    update(&launchd.join("disabled.plist"), ssh)
}

fn read(path: &Path) -> Result<Dictionary> {
    Value::from_file(path)
        .with_context(|| format!("read {}", path.display()))?
        .into_dictionary()
        .with_context(|| format!("{} is not a dictionary", path.display()))
}

/// Set `values` in the property list at `path`, made if missing.
fn update(path: &Path, values: Dictionary) -> Result<()> {
    let mut all = if path.exists() {
        read(path)?
    } else {
        Dictionary::new()
    };
    all.extend(values);
    write(path, all, 0o644)
}

fn write(path: &Path, value: Dictionary, mode: u32) -> Result<()> {
    let mut data = Vec::new();
    Value::Dictionary(value).to_writer_xml(&mut data)?;
    overwrite(path, &data, mode)
}

/// Replace a file's content in place: a file that is there keeps its owner (root), which a new
/// one, written by this user, couldn't have.
fn overwrite(path: &Path, data: &[u8], mode: u32) -> Result<()> {
    if path.exists() {
        set_mode(path, mode | 0o200)?;
    } else if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, data).with_context(|| format!("write {}", path.display()))?;
    set_mode(path, mode)
}

fn set_mode(path: &Path, mode: u32) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
        .with_context(|| format!("change the mode of {}", path.display()))
}

/// SSH with the guest's password: only until agentpc's key is in (`bootstrap`).
fn password_ssh(inst: &Instance, remote: &str) -> Result<std::process::Output> {
    // ssh takes a password only from a terminal or a program that prints it.
    let ask = inst.dir.join("askpass");
    std::fs::write(&ask, "#!/bin/sh\necho agent\n")?;
    set_mode(&ask, 0o700)?;
    let port = inst.ssh_port().to_string();
    Command::new("ssh")
        .args(["-F", "/dev/null", "-p", &port])
        .args(
            [
                "StrictHostKeyChecking=no",
                "UserKnownHostsFile=/dev/null",
                "LogLevel=ERROR",
                "ConnectTimeout=5",
                "ServerAliveInterval=15",
                "PubkeyAuthentication=no",
                "NumberOfPasswordPrompts=1",
            ]
            .iter()
            .flat_map(|o| ["-o", o]),
        )
        .args(["agent@127.0.0.1", remote])
        .env("SSH_ASKPASS", &ask)
        .env("SSH_ASKPASS_REQUIRE", "force")
        .env("DISPLAY", ":0")
        .stdin(Stdio::null())
        .output()
        .context("run ssh")
}

fn wait_password_login(inst: &Instance, limit: Duration) -> Result<()> {
    let deadline = Instant::now() + limit;
    loop {
        let out = password_ssh(inst, "true")?;
        if out.status.success() {
            return Ok(());
        }
        if !inst.running() {
            bail!("the VM stopped while its user was set up");
        }
        if Instant::now() > deadline {
            bail!(
                "no login as agent within {} min: {}",
                limit.as_secs() / 60,
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        std::thread::sleep(Duration::from_secs(5));
    }
}

/// The root script that lets agentpc in: its SSH key, for SSH the only way in from here on (the
/// other VMs reach this port, and know the password), and sudo without a password. `offline`
/// finishes what writing to the disk from outside couldn't: owners, and the user's record in
/// the Preboot volume, which Recovery asks for the password.
fn bootstrap_script(public_key: &str, offline: bool) -> String {
    let mut s = format!(
        "set -e; PATH=/usr/bin:/bin:/usr/sbin:/sbin\n\
         echo \"agent ALL=(ALL) NOPASSWD: ALL\" > /etc/sudoers.d/agent\n\
         chmod 440 /etc/sudoers.d/agent; visudo -cq\n\
         mkdir -p /Users/agent/.ssh\n\
         echo \"{}\" > /Users/agent/.ssh/authorized_keys\n\
         chmod 700 /Users/agent/.ssh; chmod 600 /Users/agent/.ssh/authorized_keys\n\
         chown -R agent:staff /Users/agent/.ssh\n\
         mkdir -p /etc/ssh/sshd_config.d\n\
         printf \"%s\\n\" \"PasswordAuthentication no\" \"KbdInteractiveAuthentication no\" \
         > /etc/ssh/sshd_config.d/00-agentpc.conf\n\
         dscl . -create /Users/agent UserShell /bin/bash\n",
        public_key.trim()
    );
    if offline {
        s += "chown -R agent:staff /Users/agent 2>/dev/null || true\n\
              touch /var/db/.AppleSetupDone\n\
              chown root:wheel /var/db/.AppleSetupDone /etc/kcpassword\n\
              chown root:wheel /Library/Preferences/com.apple.loginwindow.plist \
              /Library/Preferences/com.apple.SetupAssistant.plist\n\
              launchctl enable system/com.openssh.sshd\n\
              diskutil apfs updatePreboot / >/dev/null\n";
    }
    s
}

fn bootstrap(inst: &Instance, offline: bool) -> Result<()> {
    let public = std::fs::read_to_string(ssh_key().with_extension("pub"))
        .context("read agentpc's public SSH key")?;
    // The script has no single quotes, so that these can hold it.
    let remote = format!(
        "echo agent | sudo -S -p \"\" /bin/bash -c '{}'",
        bootstrap_script(&public, offline)
    );
    let out = password_ssh(inst, &remote)?;
    if !out.status.success() {
        bail!(
            "setting up the agent user failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let _ = std::fs::remove_file(inst.dir.join("askpass"));
    if !crate::ops::ssh(inst, "sudo -n true")?.status.success() {
        bail!("the agent user has no passwordless sudo after its setup");
    }
    Ok(())
}

fn sip_is_off(inst: &Instance) -> Result<bool> {
    let out = crate::ops::ssh(inst, "csrutil status")?;
    Ok(String::from_utf8_lossy(&out.stdout).contains("status: disabled"))
}

/// A step in Recovery: keys to press together, or text to type and end with Return, then a
/// pause for the screen to follow.
enum Step {
    Keys(&'static [u32], u64),
    Line(&'static str, u64),
}

/// Turn off SIP in Recovery's Terminal. The Mac starts on a row of icons with Options, two to
/// the right of the disk. `language` is for a Recovery that then lists languages, the one it
/// would use chosen.
fn sip_steps(language: bool) -> Vec<Step> {
    let mut steps = vec![Step::Keys(&[key::RIGHT], 1), Step::Keys(&[key::RIGHT], 1)];
    if language {
        steps.extend([
            Step::Keys(&[key::RETURN], 30),
            Step::Keys(&[key::RETURN], 45),
        ]);
    } else {
        steps.push(Step::Keys(&[key::RETURN], 15));
    }
    steps.extend([
        // Shift-Command-T opens Terminal.
        Step::Keys(&[key::SHIFT, key::COMMAND, 't' as u32], 10),
        Step::Line("csrutil disable", 10),
        Step::Line("y", 10),
        // The user's name, then its password. A csrutil that asks for the password only has it
        // with the first, and the shell answers the second with an error.
        Step::Line("agent", 10),
        Step::Line("agent", 20),
        Step::Line("halt", 0),
    ]);
    steps
}

fn disable_sip(inst: &Instance) -> Result<()> {
    if sip_is_off(inst)? {
        return Ok(());
    }
    log!("turning off System Integrity Protection in Recovery");
    let shot = cache_dir().join("macos-recovery.png");
    // An earlier build's would pass for this one's.
    let _ = std::fs::remove_file(&shot);
    let mut last = Ok(());
    // Whether there is a language list varies (mostly there is one), and a slow Mac can miss a key.
    for (attempt, language) in [true, false, true, false].into_iter().enumerate() {
        if attempt > 0 {
            log!("SIP is still on{}; trying again", sip_failure(&last, &shot));
        }
        // Without this Recovery may ask for a language, or take this Mac's with its keyboard,
        // which types other letters. Set each time: a failed attempt can have chosen another.
        let set = crate::ops::ssh(inst, "sudo -n nvram prev-lang:kbd=en-US:0")?;
        if !set.status.success() {
            log!(
                "could not set Recovery's language: {}",
                String::from_utf8_lossy(&set.stderr).trim()
            );
        }
        qemu::stop(inst)?;
        vz::start(inst, Boot::Recovery)?;
        std::thread::sleep(Duration::from_secs(60 + 30 * (attempt as u64 / 2)));
        last = type_steps(inst, &sip_steps(language), &shot);
        // `halt` ends the VM; if the keys went elsewhere it is still up.
        let deadline = Instant::now() + Duration::from_secs(60);
        while inst.running() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_secs(1));
        }
        qemu::quit(inst);
        vz::start(inst, Boot::Normal)?;
        wait_key_login(inst, Duration::from_secs(600))?;
        if sip_is_off(inst)? {
            let _ = std::fs::remove_file(&shot);
            return Ok(());
        }
    }
    bail!(
        "could not turn off System Integrity Protection, which the desktop driver's permissions \
         need{}",
        sip_failure(&last, &shot)
    )
}

/// What is known of a failed try: why the typing ended early, and the last picture of Recovery's
/// screen, if there is one.
fn sip_failure(typed: &Result<()>, shot: &Path) -> String {
    let mut known = Vec::new();
    if let Err(e) = typed {
        known.push(format!("{e:#}"));
    }
    if shot.is_file() {
        known.push(format!("Recovery's last screen is in {}", shot.display()));
    }
    if known.is_empty() {
        return String::new();
    }
    format!(" ({})", known.join("; "))
}

/// Type `steps` over VNC, keeping a picture of the screen just before the last one.
fn type_steps(inst: &Instance, steps: &[Step], shot: &Path) -> Result<()> {
    let mut vnc = vz::rfb::Client::connect(inst.vnc_port(), &inst.ensure_vnc_password()?)?;
    for (i, step) in steps.iter().enumerate() {
        if i + 1 == steps.len()
            && let Ok(png) = vnc.screenshot()
        {
            let _ = std::fs::write(shot, png);
        }
        let pause = match step {
            Step::Keys(keys, pause) => {
                vnc.press(keys)?;
                pause
            }
            Step::Line(text, pause) => {
                vnc.type_text(text)?;
                vnc.press(&[key::RETURN])?;
                pause
            }
        };
        std::thread::sleep(Duration::from_secs(*pause));
    }
    Ok(())
}

pub(crate) fn wait_key_login(inst: &Instance, limit: Duration) -> Result<()> {
    let deadline = Instant::now() + limit;
    while !crate::ops::ssh(inst, "true")?.status.success() {
        if !inst.running() {
            bail!("the VM stopped while booting");
        }
        if Instant::now() > deadline {
            bail!("no SSH within {} min", limit.as_secs() / 60);
        }
        std::thread::sleep(Duration::from_secs(3));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(b: &[u8]) -> String {
        b.iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn a_failed_sip_try_names_only_what_is_known() {
        let dir = std::env::temp_dir().join(format!("agentpc-sip-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let shot = dir.join("macos-recovery.png");
        let failed = || Err(anyhow::anyhow!("no VNC"));
        assert_eq!(sip_failure(&Ok(()), &shot), "");
        assert_eq!(sip_failure(&failed(), &shot), " (no VNC)");
        std::fs::write(&shot, "").unwrap();
        let screen = format!("Recovery's last screen is in {}", shot.display());
        assert_eq!(sip_failure(&Ok(()), &shot), format!(" ({screen})"));
        assert_eq!(
            sip_failure(&failed(), &shot),
            format!(" (no VNC; {screen})")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_unknown_release_names_only_ones_this_mac_can_run() {
        let e = unknown_release(16, Some(15));
        assert!(e.ends_with("or use one of: macos-14, macos-15"), "{e}");
        assert!(unknown_release(13, None).contains("macos-27"));
        assert!(unknown_release(13, Some(13)).ends_with(".ipsw"));
    }

    #[test]
    fn hashes_passwords_as_macos_does() {
        // python3: hashlib.pbkdf2_hmac('sha512', b'agent', bytes(range(32)), 1000, 128)
        let salt: Vec<u8> = (0..32).collect();
        assert_eq!(hex(&pbkdf2(b"agent", &salt, 1000)), PBKDF2_VECTOR);
    }
    const PBKDF2_VECTOR: &str = "231ddbcaf2d16bee7ac16c50d2a08396d61e84bd01bfca09db8b0b7c350b13dc798a22f60b6a3d727e0463869e10a4e5a33a9c9aa5ddf58c439b98a0c11688efad31b9d61c408e89a1d61c6b5252bdccbd25737db6f2a04081c15c03950be928aa8b765ada0b588d64cce9e2f3c42b856acd5624d3e86fa6f4cd5d75549e3159";

    #[test]
    fn autologin_password_ends_with_an_encoded_nul() {
        // "agent" and seven NULs under the key.
        assert_eq!(hex(&kcpassword("agent")), "1cee374da6bcddeaa3b91f7d");
        // A full block still gets its terminator.
        assert_eq!(kcpassword("twelve chars").len(), 24);
    }

    #[test]
    fn reads_what_disk_tools_print() {
        let out = "/dev/disk4          \tGUID_partition_scheme          \t\n\
                   /dev/disk4s1        \tApple_APFS_ISC                 \t\n\
                   /dev/disk4s2        \tApple_APFS                     \t\n";
        assert_eq!(whole_disk(out).as_deref(), Some("/dev/disk4"));
        assert_eq!(whole_disk(""), None);
        let list = br#"<?xml version="1.0"?><plist version="1.0"><dict><key>Containers</key><array><dict>
            <key>Volumes</key><array>
            <dict><key>DeviceIdentifier</key><string>disk5s1</string><key>Roles</key><array><string>System</string></array></dict>
            <dict><key>DeviceIdentifier</key><string>disk5s5</string><key>Roles</key><array><string>Data</string></array></dict>
            </array></dict></array></dict></plist>"#;
        assert_eq!(
            data_volume(&dict(list).unwrap()).as_deref(),
            Some("disk5s5")
        );
    }

    #[test]
    fn sees_the_guests_own_connections() {
        let idle = "Hub -1 (net0):\n  Protocol[State]    FD  Source Address  Port   Dest. Address  Port RecvQ SendQ\n  TCP[HOST_FORWARD]  12       127.0.0.1 47001       10.0.2.15    22     0     0\n";
        assert!(!guest_talks(idle));
        assert!(guest_talks(&format!(
            "{idle}  TCP[ESTABLISHED]   20       10.0.2.15 49152   17.253.144.10   443     0     0\n"
        )));
    }

    #[test]
    fn writes_the_user_into_a_new_system() {
        let root = std::env::temp_dir().join(format!("agentpc-macuser-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let node = root.join("private/var/db/dslocal/nodes/Default");
        std::fs::create_dir_all(node.join("users")).unwrap();
        std::fs::create_dir_all(node.join("groups")).unwrap();
        std::fs::create_dir_all(root.join("Library/Preferences")).unwrap();
        let record = |k: &str, v: Value| Dictionary::from_iter([(k.to_string(), v)]);
        write(
            &node.join("users/root.plist"),
            record("uid", strings(&["0"])),
            0o600,
        )
        .unwrap();
        for g in ["admin", "staff"] {
            let path = node.join(format!("groups/{g}.plist"));
            write(&path, record("users", strings(&["root"])), 0o600).unwrap();
        }
        let login = root.join("Library/Preferences/com.apple.loginwindow.plist");
        let info = record("FirstLogins", Value::from(1));
        write(
            &login,
            record("AccountInfo", Value::Dictionary(info)),
            0o644,
        )
        .unwrap();

        let hash = Hash::new().unwrap();
        create_user(&root, &hash, &release("26.6.2", "25G83")).unwrap();
        let prefs = root.join("Users/agent/Library/Preferences");
        let stamp = read(&prefs.join("loginwindow.plist")).unwrap();
        let text = |d: &Dictionary, k: &str| d.get(k).unwrap().as_string().unwrap().to_string();
        assert_eq!(text(&stamp, "BuildVersionStampAsString"), "25G83");
        for path in [
            prefs.join("com.apple.SetupAssistant.plist"),
            root.join("Library/Preferences/com.apple.SetupAssistant.plist"),
        ] {
            let seen = read(&path).unwrap();
            assert_eq!(text(&seen, "LastSeenBuddyBuildVersion"), "25G83");
            assert_eq!(text(&seen, "LastSeenCloudProductVersion"), "26.6.2");
            assert_eq!(seen.get("DidSeePrivacy"), Some(&Value::from(true)));
        }
        let user = read(&node.join("users/agent.plist")).unwrap();
        assert_eq!(user.get("uid"), Some(&strings(&["501"])));
        assert_eq!(user.get("generateduid"), Some(&strings(&[&hash.uuid])));
        let data = user.get("ShadowHashData").unwrap().as_array().unwrap()[0]
            .as_data()
            .unwrap();
        let shadow = dict(data).unwrap();
        let inner = shadow.get("SALTED-SHA512-PBKDF2").unwrap();
        let inner = inner.as_dictionary().unwrap();
        assert_eq!(inner.get("entropy").unwrap().as_data().unwrap().len(), 128);
        let admin = read(&node.join("groups/admin.plist")).unwrap();
        assert_eq!(admin.get("users"), Some(&strings(&["root", "agent"])));
        assert_eq!(admin.get("groupmembers"), Some(&strings(&[&hash.uuid])));
        let login = read(&login).unwrap();
        assert_eq!(
            login.get("autoLoginUser").unwrap().as_string(),
            Some("agent")
        );
        let info = login.get("AccountInfo").unwrap().as_dictionary().unwrap();
        assert!(info.get("FirstLogins").is_none());
        let off = read(&root.join("private/var/db/com.apple.xpc.launchd/disabled.plist")).unwrap();
        assert_eq!(
            off.get("com.openssh.sshd").unwrap().as_boolean(),
            Some(false)
        );
        assert!(root.join("private/var/db/.AppleSetupDone").exists());
        // uid 501 is taken now: a second run must not make a second user of it.
        assert!(create_user(&root, &hash, &release("26.6.2", "25G83")).is_err());
        std::fs::remove_dir_all(&root).unwrap();
    }

    fn release(version: &str, build: &str) -> vz::RestoreImage {
        vz::RestoreImage {
            url: String::new(),
            version: version.into(),
            build: build.into(),
            supported: true,
        }
    }

    #[test]
    fn stamps_the_last_login_as_loginwindow_does() {
        // Both numbers as a macOS 27.0 guest has them (from trycua's lume, PR 4027).
        let stamp = login_stamp(&release("27.0", "26A428")).unwrap();
        let number = |k: &str| stamp.get(k).unwrap().as_unsigned_integer();
        assert_eq!(number("BuildVersionStampAsNumber"), Some(54_539_648));
        assert_eq!(number("SystemVersionStampAsNumber"), Some(452_984_832));
        // Builds of a form nobody has checked, and no versions at all.
        for (version, build) in [
            ("27.0", "26A5288h"),
            ("27.0", "26"),
            ("27.0", "A1"),
            ("27.0", ""),
            ("27.x", "26A428"),
            ("", "26A428"),
        ] {
            assert!(
                login_stamp(&release(version, build)).is_none(),
                "{version} {build}"
            );
        }
    }

    #[test]
    fn prepare_writes_the_same_notes_for_setup_assistant() {
        let prepare = include_str!("../guests/macos/prepare.sh");
        let words: Vec<&str> = prepare.split(|c: char| !c.is_alphanumeric()).collect();
        for key in SEEN {
            assert!(words.contains(&key), "prepare.sh lacks {key}");
        }
    }

    #[test]
    fn user_ids_are_version_4_uuids() {
        let u = Hash::new().unwrap().uuid;
        let parts: Vec<usize> = u.split('-').map(str::len).collect();
        assert_eq!(parts, [8, 4, 4, 4, 12]);
        assert_eq!(&u[14..15], "4");
    }

    #[test]
    fn bootstrap_is_valid_shell_without_single_quotes() {
        for offline in [false, true] {
            let s = bootstrap_script("ssh-ed25519 AAAA agentpc\n", offline);
            assert!(!s.contains('\''), "{s}");
            assert_eq!(s.contains("updatePreboot"), offline);
            // No password logins from the key on, in the file prepare.sh writes later.
            let file = "/etc/ssh/sshd_config.d/00-agentpc.conf";
            assert!(s.find("authorized_keys") < s.find(file), "{s}");
            assert!(include_str!("../guests/macos/prepare.sh").contains(file));
            assert!(s.contains("PasswordAuthentication no"));
            let out = Command::new("bash")
                .args(["-n", "-c", &s])
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
        }
    }

    #[test]
    fn recovery_steps_type_the_password_last_but_one() {
        for language in [false, true] {
            let steps = sip_steps(language);
            let returns = steps
                .iter()
                .filter(|s| matches!(s, Step::Keys(k, _) if *k == [key::RETURN]))
                .count();
            assert_eq!(returns, if language { 2 } else { 1 });
            let lines: Vec<&str> = steps
                .iter()
                .filter_map(|s| match s {
                    Step::Line(t, _) => Some(*t),
                    Step::Keys(..) => None,
                })
                .collect();
            assert_eq!(lines, ["csrutil disable", "y", "agent", "agent", "halt"]);
        }
    }

    #[test]
    fn restore_images_come_from_apple() {
        for (v, url) in RESTORE_IMAGES {
            assert!(url.starts_with("https://updates.cdn-apple.com/"), "{url}");
            assert!(url.contains(&format!("/UniversalMac_{v}.")), "{url}");
        }
    }
}
