//! Instance lifecycle shared by the CLI and the MCP gateway.

use crate::guest::{
    CLOCK_FAILED, FEX_FAILED, NETWORK_FAILED, TIME_WANTED, ZONE_FAILED, ZONE_NAME, linux_settle,
    macos_settle, said_lines, windows_settle,
};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use crate::host::{Arch, copy_file};
use crate::instance::{Image, Instance, Os, pid_alive, ssh_key};
use crate::{jobs, layers, log, qemu, viewer};

/// Session env for cua-driver: the Linux guests' autologin X session (the `agent` user,
/// uid 1000) and its AT-SPI bus.
pub const LINUX_SESSION_ENV: &str = "DISPLAY=:0 XAUTHORITY=/home/agent/.Xauthority \
     XDG_RUNTIME_DIR=/run/user/1000 DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/1000/bus";

pub const SSH_OPTS: [&str; 26] = [
    "-o",
    "StrictHostKeyChecking=no",
    "-o",
    "UserKnownHostsFile=/dev/null",
    "-o",
    "LogLevel=ERROR",
    "-o",
    "ConnectTimeout=5",
    // Notice a wedged VM or a dropped tunnel instead of blocking forever (4 * 15 s).
    "-o",
    "ServerAliveInterval=15",
    "-o",
    "ServerAliveCountMax=4",
    "-o",
    "BatchMode=yes",
    // Otherwise keys in the user's ssh-agent are offered first and can exhaust the server's
    // MaxAuthTries before ours is tried.
    "-o",
    "IdentitiesOnly=yes",
    // The guest is untrusted: never hand it the user's ssh-agent or X display (a ~/.ssh/config
    // `Host *` might), and never share a connection with the user's own sessions.
    "-o",
    "ForwardAgent=no",
    "-o",
    "ForwardX11=no",
    "-o",
    "ControlMaster=no",
    "-o",
    "ControlPath=none",
    // The link never leaves this Mac (127.0.0.1 to a VM on it), so the slower post-quantum
    // exchanges newer clients prefer protect nothing here; they stay on offer as a fallback.
    "-o",
    "KexAlgorithms=^curve25519-sha256",
];

/// `SSH_OPTS`, plus AES-GCM ahead of ssh's default ChaCha20 where this computer's processor and
/// ssh make it the faster one, for copies and tunnels above all (see `host::fast_aes_gcm`), and
/// on Linux a quicker way to connect (see `dial`).
pub fn ssh_opts() -> Vec<&'static str> {
    let mut opts = SSH_OPTS.to_vec();
    if crate::host::fast_aes_gcm() {
        opts.extend(["-o", "Ciphers=^aes128-gcm@openssh.com"]);
    }
    #[cfg(target_os = "linux")]
    opts.extend(crate::dial::ssh_opts().into_iter().flatten());
    opts
}

/// `ssh` argv (without the program) that runs `remote` in the instance.
pub fn ssh_args(inst: &Instance, remote: &str) -> Vec<String> {
    let mut a = vec![
        "-i".to_string(),
        ssh_key().display().to_string(),
        "-p".into(),
        inst.ssh_port().to_string(),
    ];
    a.extend(ssh_opts().iter().map(|s| s.to_string()));
    a.push("agent@127.0.0.1".into());
    a.push(remote.into());
    a
}

/// Copy a file or directory into the VM. A relative `guest` path is under the agent's home.
pub fn upload(inst: &Instance, host: &Path, guest: &str) -> Result<String> {
    if !host.exists() {
        bail!("{} does not exist", host.display());
    }
    if inst.os == Os::Macos && host.is_dir() {
        let mut pack = local_tar();
        pack.arg("-cf").arg("-").arg("-C").arg(host).arg(".");
        let name = last_component(&host.to_string_lossy()).to_string();
        let unpack = guest_command(inst, &crate::guest::unpack_folder(guest, &name));
        pipe(pack, unpack)?;
    } else if !upload_folder(inst, host, guest)? {
        scp(
            inst,
            &host.to_string_lossy(),
            &format!("agent@127.0.0.1:{guest}"),
        )?;
    }
    Ok(format!(
        "copied {} to {}:{guest}",
        host.display(),
        inst.name
    ))
}

/// Upload a folder to a Linux guest as one stream, where `scp -r` waits for the guest several
/// times per file. Like scp, it copies what links lead to, and into a folder that is there
/// already. False if this copy is one for scp.
fn upload_folder(inst: &Instance, host: &Path, guest: &str) -> Result<bool> {
    if inst.os == Os::Windows
        || other_home(guest)
        || !host.is_dir()
        || !have_tar()
        || links_loop(host, &[])
    {
        return Ok(false);
    }
    let name = last_component(&host.to_string_lossy()).to_string();
    let unpack = guest_command(inst, &crate::guest::merge_folder(guest, &name));
    match pipe(pack_followed(host), unpack) {
        Err(e) if e.to_string().contains(crate::guest::FOR_SCP) => Ok(false),
        copied => copied.map(|()| true),
    }
}

/// Whether following the links in `dir` leads back into a folder being read (packages that link to
/// each other, say). scp gives up on those 64 folders deep; GNU tar goes on until it crashes.
fn links_loop(dir: &Path, above: &[(u64, u64)]) -> bool {
    use std::os::unix::fs::MetadataExt;
    let Ok(id) = dir.metadata().map(|m| (m.dev(), m.ino())) else {
        return false;
    };
    let within = [above, &[id]].concat();
    let mut entries = std::fs::read_dir(dir).into_iter().flatten().flatten();
    above.contains(&id)
        || entries.any(|e| {
            let path = e.path();
            path.is_dir() && links_loop(&path, &within)
        })
}

/// Whether `guest` is under `~name`, another user's home folder, which is scp's to find.
fn other_home(guest: &str) -> bool {
    guest.starts_with('~') && guest != "~" && !guest.starts_with("~/")
}

fn have_tar() -> bool {
    Path::new("/usr/bin/tar").exists()
}

/// A tar of what is in the folder `host`, with what its links lead to in their place.
fn pack_followed(host: &Path) -> Command {
    let mut c = if crate::host::MACOS {
        local_tar()
    } else {
        // GNU tar's exit code 1 is for a file that changed while it was read, which scp doesn't
        // mind, but also for one it left out, a link that leads nowhere, or filled up with zeros.
        const PACK: &str = r#"exec 3>&1; said=$(LC_ALL=C /usr/bin/tar "$@" 2>&1 >&3); c=$?
            printf '%s\n' "$said" >&2; [ $c = 1 ] || exit $c
            case $said in *"File removed before"*|*"File shrank"*) exit 1 ;; esac"#;
        let mut c = Command::new("sh");
        c.args(["-c", PACK, "tar", "--hard-dereference"]);
        c
    };
    c.arg("-chf").arg("-").arg("-C").arg(host).arg(".");
    c
}

/// Copy a file or directory out of the VM.
pub fn download(inst: &Instance, guest: &str, host: &Path) -> Result<String> {
    let mut left_out = String::new();
    if inst.os == Os::Macos && is_guest_folder(ssh(inst, &crate::guest::is_folder(guest))?)? {
        let dest = folder_target(host, last_component(guest));
        let pack = guest_command(inst, &crate::guest::pack_folder(guest));
        left_out = left_out_text(&unpack_untrusted(
            pack,
            &dest,
            &crate::instance::cache_dir(),
        )?);
    } else if !receive(inst, guest, host)? {
        scp(
            inst,
            &format!("agent@127.0.0.1:{guest}"),
            &host.to_string_lossy(),
        )?;
    }
    Ok(format!(
        "copied {}:{guest} to {}{left_out}",
        inst.name,
        host.display()
    ))
}

/// Copy a file or folder out of a Linux guest as one stream, where `scp -r` waits for the guest
/// several times per file, with the result scp has. False if this copy is one for scp.
fn receive(inst: &Instance, guest: &str, host: &Path) -> Result<bool> {
    if !inst.os.is_linux() || other_home(guest) {
        return Ok(false);
    }
    receive_from(
        guest_command(inst, &crate::guest::send(guest)),
        last_component(guest),
        host,
    )
}

/// `receive`, from the command that runs `guest::send`; `name` is what is copied.
fn receive_from(mut send: Command, name: &str, host: &Path) -> Result<bool> {
    let mut child = send
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("start the copy")?;
    let mut out = child.stdout.take().context("the copy has no output")?;
    let said = read_aside(child.stderr.take().context("the copy has no errors")?);
    let written = write_received(&mut out, &folder_target(host, name));
    // Ends the sender when it isn't done.
    drop(out);
    let status = child.wait().context("wait for the copy")?;
    let said = said.join().unwrap_or_default();
    let said = String::from_utf8_lossy(&said).trim().to_string();
    match written {
        Ok(false) if status.code() == Some(3) => Ok(false),
        // What stopped it here comes first: the sender only sees its pipe close.
        Err(e) if !said.is_empty() && !status.success() => bail!("copy failed: {e:#}; {said}"),
        Err(e) => bail!("copy failed: {e:#}"),
        Ok(true) if status.success() => Ok(true),
        Ok(_) => bail!("copy failed: {said}"),
    }
}

/// Write what `guest::send` sends to `dest`. False if it sent nothing.
fn write_received(from: impl std::io::Read, dest: &Path) -> Result<bool> {
    use std::io::{BufRead, Read};
    let mut from = std::io::BufReader::with_capacity(1 << 18, from);
    let mut line = Vec::new();
    from.by_ref().take(32).read_until(b'\n', &mut line)?;
    let line = String::from_utf8_lossy(&line);
    let line = line.trim_end_matches('\n');
    if line == "folder" {
        crate::untar::unpack(&mut from, dest)?;
        return Ok(true);
    }
    let Some(mode) = line.strip_prefix("file ") else {
        return Ok(false);
    };
    let mode = u32::from_str_radix(mode, 8).context("the VM's reply is not a file")?;
    let mut to = crate::untar::create(dest, mode)?;
    std::io::copy(&mut from, &mut to)
        .map_err(anyhow::Error::from)
        .and_then(|size| crate::untar::end_at(&to, size))
        .with_context(|| format!("write {}", dest.display()))?;
    Ok(true)
}

/// Read all of `from` while something else is waited for.
fn read_aside(mut from: impl std::io::Read + Send + 'static) -> std::thread::JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut s = Vec::new();
        let _ = from.read_to_end(&mut s);
        s
    })
}

/// What `guest::is_folder` found. ssh's own failure is no answer: taken for "a file", it would
/// send a folder through scp, which follows its links.
fn is_guest_folder(out: Output) -> Result<bool> {
    match out.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => bail!(
            "copy failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ),
    }
}

// Folders to and from a macOS guest go through tar. `scp -r` follows symbolic links, and an app
// whose frameworks have copies in place of their links no longer matches its signature.

/// The Mac's own tar, whatever else is on PATH, without extended attributes: scp never copied
/// them, and a quarantine mark would come along.
fn local_tar() -> Command {
    let mut c = Command::new("/usr/bin/tar");
    c.env("COPYFILE_DISABLE", "1").env("LC_ALL", "en_US.UTF-8");
    c
}

fn guest_command(inst: &Instance, script: &str) -> Command {
    let mut c = Command::new("ssh");
    c.args(ssh_args(inst, script));
    c
}

/// The name a folder is copied under into an existing one, as scp takes it: "" for `.`, `..`
/// and `/`, whose contents go straight in.
fn last_component(path: &str) -> &str {
    let name = path.trim_end_matches('/').rsplit('/').next().unwrap_or("");
    if matches!(name, "." | ".." | "~") {
        return "";
    }
    name
}

/// Where a folder called `name` goes when it is copied to `to`: into it if it is a folder, else
/// `to` is its new name.
fn folder_target(to: &Path, name: &str) -> PathBuf {
    if to.is_dir() && !name.is_empty() {
        to.join(name)
    } else {
        to.to_path_buf()
    }
}

/// Unpack the tar of a folder that `pack` writes as the folder `dest`, or into it if it exists.
/// The guest is untrusted: a link of its that led out of the folder would send a later download
/// to any file of this Mac's, or a later upload any file to a VM. So everything is unpacked
/// apart first, in `apart` and never near `dest` (where an interrupted copy would leave such
/// links), and they are left out. Returns them, with where they led.
fn unpack_untrusted(pack: Command, dest: &Path, apart: &Path) -> Result<Vec<(PathBuf, PathBuf)>> {
    if dest.exists() && !dest.is_dir() {
        bail!("{} is a file, and a folder is copied", dest.display());
    }
    if !dest.parent().is_none_or(Path::is_dir) {
        bail!("no folder to copy to: {}", dest.display());
    }
    let apart = Unpacked::new(apart)?;
    let mut unpack = local_tar();
    unpack.arg("-xf").arg("-").arg("-C").arg(&apart.0);
    pipe(pack, unpack)?;
    let mut out = Vec::new();
    drop_links_out(&apart.0, 0, &mut out)?;
    for (link, _) in &mut out {
        *link = link.strip_prefix(&apart.0).unwrap_or(link).to_path_buf();
    }
    // Moved if it can be, else copied: into a folder that is there, or to another volume.
    if dest.is_dir() || std::fs::rename(&apart.0, dest).is_err() {
        if !dest.is_dir() {
            std::fs::create_dir(dest).with_context(|| format!("create {}", dest.display()))?;
        }
        let (mut pack, mut unpack) = (local_tar(), local_tar());
        pack.arg("-cf").arg("-").arg("-C").arg(&apart.0).arg(".");
        unpack.arg("-xf").arg("-").arg("-C").arg(dest);
        pipe(pack, unpack)?;
    }
    Ok(out)
}

/// A new folder `copy-<pid>.<n>`, removed again unless it was moved away.
struct Unpacked(PathBuf);

impl Unpacked {
    fn new(within: &Path) -> Result<Self> {
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        std::fs::create_dir_all(within)?;
        for e in std::fs::read_dir(within)?.flatten() {
            if unpacked_in_use(&e.file_name().to_string_lossy()) == Some(false) {
                remove_unpacked(&e.path());
            }
        }
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = within.join(format!("copy-{}.{n}", std::process::id()));
        std::fs::create_dir(&dir).with_context(|| format!("create {}", dir.display()))?;
        Ok(Self(dir))
    }
}

impl Drop for Unpacked {
    fn drop(&mut self) {
        if self.0.is_dir() {
            remove_unpacked(&self.0);
        }
    }
}

/// Whether the process that made the folder `name` still runs, if it is one of `Unpacked`'s.
pub fn unpacked_in_use(name: &str) -> Option<bool> {
    let (pid, _) = name.strip_prefix("copy-")?.split_once('.')?;
    Some(pid_alive(pid.parse().ok()?))
}

/// Delete such a folder, even what the guest made unwritable (which can't be emptied).
pub fn remove_unpacked(dir: &Path) {
    let _ = Command::new("/bin/chmod")
        .arg("-R")
        .arg("u+rwx")
        .arg(dir)
        .stderr(Stdio::null())
        .status();
    let _ = std::fs::remove_dir_all(dir);
}

/// Delete every link in `dir`, a folder `depth` levels into a copied one, that leads (or once
/// other links change could lead) out of the copied folder, and note it in `out`.
fn drop_links_out(dir: &Path, depth: usize, out: &mut Vec<(PathBuf, PathBuf)>) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(dir)?.permissions();
    let open = mode.mode() & 0o700 == 0o700;
    if !open {
        let all = std::fs::Permissions::from_mode(mode.mode() | 0o700);
        std::fs::set_permissions(dir, all)?;
    }
    // Listed whole first: a folder that changes while it is read may skip some.
    let entries: Vec<_> = std::fs::read_dir(dir)?.collect::<std::io::Result<_>>()?;
    for e in entries {
        let kind = e.file_type()?;
        if kind.is_dir() {
            drop_links_out(&e.path(), depth + 1, out)?;
        } else if kind.is_symlink() {
            let to = std::fs::read_link(e.path())?;
            if !stays_inside(&to, depth) {
                std::fs::remove_file(e.path())?;
                out.push((e.path(), to));
            }
        }
    }
    if !open {
        std::fs::set_permissions(dir, mode)?;
    }
    Ok(())
}

/// Whether a link `depth` folders into a copied folder that leads `to` there stays in it: it
/// climbs only at its start, where it passes real folders and no link, and not above the top.
fn stays_inside(to: &Path, depth: usize) -> bool {
    use std::path::Component;
    let (mut climbed, mut named) = (0, false);
    for c in to.components() {
        match c {
            Component::CurDir => {}
            Component::Normal(_) => named = true,
            Component::ParentDir if !named => climbed += 1,
            _ => return false,
        }
    }
    climbed <= depth
}

fn left_out_text(links: &[(PathBuf, PathBuf)]) -> String {
    if links.is_empty() {
        return String::new();
    }
    const SHOWN: usize = 10;
    let mut s = format!(
        "\n  note: left out {} symbolic link(s) that lead out of the folder: ",
        links.len()
    );
    // Debug: names are the guest's, and could hold control characters.
    let named: Vec<String> = links
        .iter()
        .take(SHOWN)
        .map(|(link, to)| format!("{link:?} -> {to:?}"))
        .collect();
    s += &named.join(", ");
    if links.len() > SHOWN {
        s += ", ...";
    }
    s
}

/// Run `from | to` and wait for both.
fn pipe(mut from: Command, mut to: Command) -> Result<()> {
    use std::process::Stdio;
    let mut from = from
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("start the copy")?;
    let out = from.stdout.take().context("the copy has no output")?;
    let sender = read_aside(from.stderr.take().context("the copy has no errors")?);
    let received = to
        .stdin(out)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output();
    // `to` holds the pipe's other end no more, so `from` ends too.
    drop(to);
    let sent = from.wait().context("wait for the copy")?;
    let sender = sender.join().unwrap_or_default();
    let received = received.context("start the copy")?;
    if !sent.success() || !received.status.success() {
        // The receiver's reason first: the sender only sees its pipe close.
        let why: Vec<String> = [&received.stderr, &sender]
            .iter()
            .map(|e| String::from_utf8_lossy(e).trim().to_string())
            .filter(|e| !e.is_empty())
            .collect();
        bail!("copy failed: {}", why.join("; "));
    }
    Ok(())
}

fn scp(inst: &Instance, from: &str, to: &str) -> Result<()> {
    let key = ssh_key().display().to_string();
    let port = inst.ssh_port().to_string();
    let out = Command::new("scp")
        .args(["-r", "-i", &key, "-P", &port])
        .args(ssh_opts())
        .args([from, to])
        .output()
        .context("run scp")?;
    if !out.status.success() {
        bail!(
            "copy failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

/// Make a server inside the VM reachable from this Mac. A detached SSH local tunnel
/// (`ssh -N -L`) reaches servers bound to the guest's own 127.0.0.1 (or, on macOS, ::1: see
/// `tunnel_host`), which QEMU's hostfwd cannot. The tunnel lives until the VM stops or it is removed
/// (`remove_forward`/`stop_forwards`); its pid is recorded under
/// `<instance>/forwards/<host_port>.pid`. With no `host_port`, a free one is picked.
/// UDP can't go through an SSH tunnel, so a UDP forward is a QEMU hostfwd instead
/// (`forward_udp`).
pub fn forward(
    inst: &Instance,
    guest_port: u16,
    host_port: Option<u16>,
    protocol: Protocol,
) -> Result<String> {
    if guest_port == 0 || host_port == Some(0) {
        bail!("ports are 1-65535 (leave host_port out for a free one)");
    }
    // Under the VM's lock: two forwards can't both claim one host port, and a reset can't
    // swap QEMU out from under a UDP hostfwd being added.
    let _lock = inst.lock()?;
    if !inst.running() {
        bail!("{} is not running; start it first", inst.name);
    }
    if protocol == Protocol::Udp {
        return forward_udp(inst, guest_port, host_port);
    }
    let host_port = match host_port {
        Some(p) => p,
        None => std::net::TcpListener::bind(("127.0.0.1", 0))?
            .local_addr()?
            .port(),
    };
    let dir = inst.dir.join("forwards");
    std::fs::create_dir_all(&dir)?;
    let pid_file = dir.join(format!("{host_port}.pid"));
    // A live tunnel already on this host port: reuse it rather than start a second one, if
    // it goes where this one should.
    if let Some((pid, to)) = read_forward(&pid_file)
        && tunnel_alive(pid, host_port)
    {
        if to != guest_port {
            bail!(
                "127.0.0.1:{host_port} already forwards to {}:{to}; delete that forward first, \
                 or pick another host port",
                inst.name
            );
        }
        return Ok(forward_url(inst, host_port, guest_port));
    }
    // Something else on that port would answer the readiness check below in the tunnel's place.
    if std::net::TcpListener::bind(("127.0.0.1", host_port)).is_err() {
        bail!(
            "127.0.0.1:{host_port} is in use on this {}; pick another host port (or leave it out)",
            crate::host::NAME
        );
    }
    let log_path = dir.join(format!("{host_port}.log"));
    let log = std::fs::File::create(&log_path)?;
    let mut cmd = Command::new("ssh");
    cmd.args([
        "-i".to_string(),
        ssh_key().display().to_string(),
        "-p".into(),
        inst.ssh_port().to_string(),
    ])
    .args(ssh_opts())
    .args([
        "-N",
        "-o",
        "ExitOnForwardFailure=yes",
        "-L",
        &format!(
            "127.0.0.1:{host_port}:{}:{guest_port}",
            tunnel_host(inst.os)
        ),
        "agent@127.0.0.1",
    ])
    .stdin(std::process::Stdio::null())
    .stdout(std::process::Stdio::null())
    .stderr(log)
    // Own process group: a Ctrl-C in the CLI must not take the tunnel down.
    .process_group(0);
    let mut child = cmd.spawn().context("spawn ssh tunnel")?;
    let pid = child.id() as i32;
    // ExitOnForwardFailure makes ssh exit fast if it can't bind the local port; otherwise the
    // listener is up within a moment of the connection succeeding.
    let deadline = Instant::now() + Duration::from_secs(6);
    loop {
        if let Some(status) = child.try_wait()? {
            let err = std::fs::read_to_string(&log_path).unwrap_or_default();
            bail!(
                "forwarding port {host_port} failed ({status}): {}",
                err.trim()
            );
        }
        if std::net::TcpStream::connect_timeout(
            &([127, 0, 0, 1], host_port).into(),
            Duration::from_millis(200),
        )
        .is_ok()
        {
            break;
        }
        if Instant::now() > deadline {
            crate::instance::kill(pid, 9);
            bail!("forwarding port {host_port}: the tunnel did not come up");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    std::fs::write(&pid_file, format!("{pid}\n{guest_port}\n"))?;
    // Reap it when the VM stops and the tunnel dies, so a long-lived MCP server keeps no zombie.
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(forward_url(inst, host_port, guest_port))
}

/// What a tunnel connects to in the guest. On macOS a server on `localhost` (Vite's and Node's
/// default) listens on ::1 alone, which comes first there; sshd tries each address of the name.
fn tunnel_host(os: Os) -> &'static str {
    match os {
        Os::Macos => "localhost",
        Os::Windows | Os::Ubuntu | Os::Arch => "127.0.0.1",
    }
}

fn forward_url(inst: &Instance, host_port: u16, guest_port: u16) -> String {
    format!(
        "127.0.0.1:{host_port} -> {}:{guest_port} (until the VM stops or the forward is removed)",
        inst.name
    )
}

/// A forward's transport. TCP goes through an SSH tunnel, UDP through a QEMU hostfwd.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum Protocol {
    #[default]
    Tcp,
    Udp,
}

impl Protocol {
    fn as_str(self) -> &'static str {
        match self {
            Protocol::Tcp => "tcp",
            Protocol::Udp => "udp",
        }
    }

    /// Extension of the forward's record under `<instance>/forwards/`.
    fn record_ext(self) -> &'static str {
        match self {
            Protocol::Tcp => "pid",
            Protocol::Udp => "udp",
        }
    }
}

/// The netdev every VM gets (`qemu::launch`), which runtime hostfwds attach to.
const NETDEV: &str = "net0";

fn hostfwd_add_cmd(host_port: u16, guest_port: u16) -> String {
    format!("hostfwd_add {NETDEV} udp:127.0.0.1:{host_port}-:{guest_port}")
}

fn hostfwd_remove_cmd(host_port: u16) -> String {
    format!("hostfwd_remove {NETDEV} udp:127.0.0.1:{host_port}")
}

/// Forward UDP on 127.0.0.1:<host_port> to the guest with a QEMU user-net hostfwd added over
/// the monitor. Unlike the TCP tunnel it reaches the guest's network address (10.0.2.15), so
/// the server must listen on 0.0.0.0, not 127.0.0.1. The hostfwd dies with this QEMU; the
/// record, `<instance>/forwards/<host_port>.udp`, holds that QEMU's pid and the guest port,
/// so a record left from an earlier run reads as down.
fn forward_udp(inst: &Instance, guest_port: u16, host_port: Option<u16>) -> Result<String> {
    if inst.offline() {
        // libslirp's restrict=on drops every UDP datagram the guest sends, replies included.
        bail!(
            "{} is offline: its network drops all UDP from the guest, so a UDP forward can't \
             carry replies",
            inst.name
        );
    }
    let qemu_pid = inst
        .pid()
        .with_context(|| format!("{} is not running; start it first", inst.name))?;
    let host_port = match host_port {
        Some(p) => p,
        None => std::net::UdpSocket::bind(("127.0.0.1", 0))?
            .local_addr()?
            .port(),
    };
    let dir = inst.dir.join("forwards");
    std::fs::create_dir_all(&dir)?;
    let record = dir.join(format!("{host_port}.udp"));
    if let Some((pid, guest)) = read_forward(&record)
        && pid == qemu_pid
    {
        if guest != guest_port {
            bail!(
                "udp 127.0.0.1:{host_port} already forwards to {}:{guest}; delete it first",
                inst.name
            );
        }
        return Ok(forward_udp_text(inst, host_port, guest_port));
    }
    let out = qemu::Qmp::connect(inst)?.hmp(&hostfwd_add_cmd(host_port, guest_port))?;
    if !out.is_empty() {
        bail!("forwarding udp port {host_port} failed: {out}");
    }
    std::fs::write(&record, format!("{qemu_pid}\n{guest_port}\n"))?;
    Ok(forward_udp_text(inst, host_port, guest_port))
}

/// Make a VM's UDP forwards again in a network that has just been restarted, by `run`ning
/// monitor commands in it. One that can't be made loses its record, so it isn't listed.
pub fn add_udp_forwards_again(inst: &Instance, run: impl Fn(&str) -> Result<String>) {
    for (host, protocol, guest, alive) in list_forwards(inst) {
        if protocol != Protocol::Udp || !alive {
            continue;
        }
        let why = match run(&hostfwd_add_cmd(host, guest)) {
            Ok(out) if out.is_empty() => continue,
            Ok(out) => out,
            Err(e) => format!("{e:#}"),
        };
        log!("{}: UDP forward {host} is gone: {why}", inst.name);
        let _ = std::fs::remove_file(inst.dir.join("forwards").join(format!("{host}.udp")));
    }
}

fn forward_udp_text(inst: &Instance, host_port: u16, guest_port: u16) -> String {
    format!(
        "udp 127.0.0.1:{host_port} -> {}:{guest_port} (until the VM stops or the forward is \
         removed; the guest server must listen on 0.0.0.0, not 127.0.0.1)",
        inst.name
    )
}

pub fn ssh(inst: &Instance, remote: &str) -> Result<Output> {
    Command::new("ssh")
        .args(ssh_args(inst, remote))
        .output()
        .context("run ssh")
}

/// Where the cua-driver installer puts the binary on Windows (as the `agent` user).
pub const WINDOWS_CUA_DRIVER: &str =
    r"$env:LOCALAPPDATA\Programs\Cua\cua-driver\bin\cua-driver.exe";

/// Where a macOS image's setup puts the driver: in its app, which holds the privacy grants.
pub const MACOS_CUA_DRIVER: &str = "/Applications/CuaDriver.app/Contents/MacOS/cua-driver";

/// What a macOS guest's SSH commands run with: launchd's session has no locale or Homebrew.
pub const MACOS_SESSION_ENV: &str =
    "LANG=en_US.UTF-8 PATH=/opt/homebrew/bin:/opt/homebrew/sbin:/usr/local/bin:$PATH";

/// What succeeds in a Linux guest whose desktop session is up, with its control server.
fn linux_ready() -> String {
    format!(
        "test -f /var/lib/cloud/agent-ready && pgrep -x xfce4-session >/dev/null && \
         {LINUX_SESSION_ENV} ~/.local/bin/cua-driver --version >/dev/null"
    )
}

/// Desktop session up and its control server answering. Errs when it never will be.
pub fn ready(inst: &Instance) -> Result<bool> {
    match inst.os {
        Os::Windows => {
            let probe = format!(
                r#"if (Test-Path C:\OEM\failed.txt) {{ 'failed' }}
elseif (-not (Test-Path C:\OEM\done.txt)) {{ 'wait' }}
elseif (Test-Path "{WINDOWS_CUA_DRIVER}") {{ if ((& "{WINDOWS_CUA_DRIVER}" status 2>&1 | Out-String) -match 'daemon is running') {{ 'ready' }} }}
elseif (Test-Path C:\uv\bin\windows-mcp.exe) {{ 'old' }}
else {{ 'missing' }}"#
            );
            let out = ssh_within(inst, &probe, patient(inst, READY_LIMIT));
            Ok(
                match out
                    .as_ref()
                    .map(|o| String::from_utf8_lossy(&o.stdout))
                    .as_deref()
                    .map(str::trim)
                {
                    Some("ready") => true,
                    Some("old") => bail!("{}", old_windows_image(inst)),
                    Some("failed") => bail!(
                        "{}: Windows setup failed (see C:\\OEM\\failed.txt and C:\\OEM\\setup.log \
                         in the guest)",
                        inst.name
                    ),
                    Some("missing") => bail!(
                        "{}: setup finished but installed no desktop-control server \
                     (see C:\\OEM\\setup.log in the guest)",
                        inst.name
                    ),
                    _ => false,
                },
            )
        }
        // Bounded like the Windows probe: a guest whose probe hangs while SSH stays up must
        // not hold boot (and the VM's lock) past its timeout.
        Os::Ubuntu | Os::Arch => {
            Ok(ssh_within(inst, &linux_ready(), READY_LIMIT).is_some_and(|o| o.status.success()))
        }
        // The driver runs in the logged-in desktop, so its daemon answering says both are up.
        Os::Macos => Ok(ssh_within(
            inst,
            &format!("test -f /var/db/agentpc-ready && {MACOS_CUA_DRIVER} status"),
            Duration::from_secs(20),
        )
        .is_some_and(|o| {
            o.status.success() && String::from_utf8_lossy(&o.stdout).contains("daemon is running")
        })),
    }
}

/// `ssh` that gives up after `limit`: a wedged guest command would otherwise block forever.
pub(crate) fn ssh_within(inst: &Instance, remote: &str, limit: Duration) -> Option<Output> {
    ssh_feeding(inst, remote, None, limit)
}

/// `ssh_within` that also writes `input` to the remote command's stdin (then closes it).
fn ssh_feeding(
    inst: &Instance,
    remote: &str,
    input: Option<&[u8]>,
    limit: Duration,
) -> Option<Output> {
    let mut ssh = Command::new("ssh");
    ssh.args(ssh_args(inst, remote)).stderr(Stdio::null());
    feed_within(&mut ssh, input, limit)
}

/// Run `cmd`, killing it at `limit`; None if it didn't finish. For short replies: output is read
/// only once it has exited, so a guest that never stops talking fills a pipe, not our memory.
fn run_within(cmd: &mut Command, limit: Duration) -> Option<Output> {
    feed_within(cmd, None, limit)
}

fn feed_within(cmd: &mut Command, input: Option<&[u8]>, limit: Duration) -> Option<Output> {
    let mut child = cmd
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .spawn()
        .ok()?;
    if let (Some(input), Some(mut stdin)) = (input, child.stdin.take()) {
        // A thread, so a guest that stops reading can't block past `limit`; dropping the
        // pipe when it's done is the remote command's end of input.
        let input = input.to_vec();
        std::thread::spawn(move || {
            use std::io::Write;
            let _ = stdin.write_all(&input);
        });
    }
    wait_within(child, limit)
}

/// Wait for `child` to exit, killing it after `limit`; None if it didn't finish.
fn wait_within(mut child: std::process::Child, limit: Duration) -> Option<Output> {
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return child.wait_with_output().ok(),
            Ok(None) if start.elapsed() < limit => std::thread::sleep(
                (start.elapsed() / 10).clamp(Duration::from_millis(1), Duration::from_millis(10)),
            ),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

/// Most text one paste puts on a VM's clipboard.
pub const PASTE_LIMIT: usize = 1 << 20;

/// Put `text` on the VM's desktop clipboard, ready for the viewer's paste key: both X
/// selections (xclip) on Linux, `Set-Clipboard` in the logged-in session on Windows, pbcopy on macOS
/// (`guest::*_PASTE`).
/// The text travels on SSH's stdin and never appears in an error, a log or a command line.
pub fn paste(inst: &Instance, text: &str) -> Result<()> {
    if text.is_empty() {
        bail!("nothing to paste");
    }
    if text.len() > PASTE_LIMIT {
        bail!(
            "that is {} KiB; a paste is at most {} KiB (upload_file a bigger text)",
            text.len() / 1024,
            PASTE_LIMIT / 1024
        );
    }
    if !inst.running() {
        bail!("{} is not running", inst.name);
    }
    let remote = match inst.os {
        Os::Windows => windows_command(crate::guest::WINDOWS_PASTE),
        Os::Ubuntu | Os::Arch => {
            format!("export {LINUX_SESSION_ENV}; {}", crate::guest::LINUX_PASTE)
        }
        Os::Macos => crate::guest::MACOS_PASTE.to_string(),
    };
    let out = ssh_feeding(
        inst,
        &remote,
        Some(text.as_bytes()),
        Duration::from_secs(30),
    )
    .with_context(|| format!("could not reach {} in 30 s", inst.name))?;
    if out.status.success() {
        return Ok(());
    }
    if out.status.code() == Some(255) {
        bail!("could not reach {} over SSH", inst.name);
    }
    let said = String::from_utf8_lossy(&out.stdout);
    if said.contains(crate::guest::NO_XCLIP) {
        let fix = match inst.os {
            Os::Arch => format!("rebuild the image (agentpc image build {})", inst.image),
            _ => format!(
                "update the image (agentpc image snapshot {}; delete its VMs first)",
                inst.image
            ),
        };
        bail!(
            "{}'s image has no xclip, which pasting needs: {fix}, then create the VM again",
            inst.name
        );
    }
    bail!(
        "pasting into {} failed: {}",
        inst.name,
        said.lines()
            .map(str::trim)
            .rfind(|l| !l.is_empty())
            .unwrap_or("no reason given")
    )
}

/// Why a Windows VM from an image built by agentpc 0.1.0 (Windows-MCP, no cua-driver) can't be
/// driven, and what to do about it.
pub fn old_windows_image(inst: &Instance) -> String {
    format!(
        "{} comes from an image built by agentpc 0.1.0, whose desktop server (Windows-MCP) is no \
         longer supported. Rebuild the image (agentpc image build {}) and create a new VM",
        inst.name, inst.image
    )
}

/// Wait for a VM that was just booted (cold) to become usable.
pub fn wait_ready(inst: &Instance, timeout: Duration) -> Result<Duration> {
    wait_usable(inst, timeout, false, || ready(inst))
}

/// `wait_ready`, with a `check` of a guest that isn't ready yet, whose error ends the wait.
pub fn wait_ready_unless(
    inst: &Instance,
    timeout: Duration,
    check: impl Fn(&Instance) -> Result<()>,
) -> Result<Duration> {
    wait_usable(inst, timeout, false, || {
        Ok(ready(inst)? || check(inst).map(|()| false)?)
    })
}

/// `wait_ready`; `warm` says the guest should answer already (it was resumed, or was up), and
/// `ready` asks it.
fn wait_usable(
    inst: &Instance,
    timeout: Duration,
    warm: bool,
    ready: impl FnMut() -> Result<bool>,
) -> Result<Duration> {
    let start = Instant::now();
    let watched = inst.pid().map(|pid| qemu::watch(pid, || inst.running()));
    let took = poll_ready(
        timeout,
        warm,
        crate::container::patience(inst.os),
        |limit| ssh_greets(inst.ssh_port(), limit),
        ready,
        || watched.as_ref().map_or_else(|| inst.running(), |up| up()),
    )?;
    match took {
        Waited::Ready => Ok(start.elapsed()),
        Waited::Exited => bail!(
            "{}: the VM's process exited (see {})",
            inst.name,
            inst.dir.join("qemu.log").display()
        ),
        Waited::TimedOut => bail!(
            "{}: not ready after {}s{}",
            inst.name,
            timeout.as_secs(),
            why_not_ready(inst)
        ),
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Waited {
    Ready,
    Exited,
    TimedOut,
}

/// `wait_usable`'s loop. Until the guest's SSH server has greeted once, only that is checked
/// (`greets`): an `ssh` started too early sits out its whole ConnectTimeout, since QEMU accepts
/// the connection long before the guest does. From then on `ready` is asked, over SSH.
/// A `warm` guest is asked straight away, once.
fn poll_ready(
    timeout: Duration,
    warm: bool,
    patience: u32,
    mut greets: impl FnMut(Duration) -> bool,
    mut ready: impl FnMut() -> Result<bool>,
    mut running: impl FnMut() -> bool,
) -> Result<Waited> {
    let start = Instant::now();
    if warm && ready()? {
        return Ok(Waited::Ready);
    }
    // A guest that should have answered but didn't may be booting after all.
    let mut up = false;
    loop {
        up = up || greets(greet_limit(start.elapsed()));
        if up && ready()? {
            return Ok(Waited::Ready);
        }
        if !running() {
            return Ok(Waited::Exited);
        }
        if start.elapsed() > timeout {
            return Ok(Waited::TimedOut);
        }
        std::thread::sleep(ready_pause(start.elapsed(), patience));
    }
}

/// The pause between readiness checks: a fortieth of the time waited so far, so a VM is noticed
/// soon after it's ready without a long image build being asked several times a second. In an
/// emulated guest each login takes a second or two of the build's own time, so it is asked less.
fn ready_pause(waited: Duration, patience: u32) -> Duration {
    (waited / 40).clamp(
        Duration::from_millis(100),
        Duration::from_secs(2) * patience,
    )
}

/// How long to wait for the guest's SSH greeting. Short at first, since a connection made before
/// the guest is up can sit there unanswered; up to `ssh`'s own ConnectTimeout later, so a guest
/// that is only slow to greet is still found.
fn greet_limit(waited: Duration) -> Duration {
    (waited / 10).clamp(Duration::from_secs(1), Duration::from_secs(5))
}

/// Whether an SSH server answers on this Mac's `port` with its banner within `limit`.
fn ssh_greets(port: u16, limit: Duration) -> bool {
    use std::io::Read;
    let Ok(mut s) = std::net::TcpStream::connect_timeout(&([127, 0, 0, 1], port).into(), limit)
    else {
        return false;
    };
    let mut banner = [0u8; 4];
    s.set_read_timeout(Some(limit)).is_ok()
        && s.read_exact(&mut banner).is_ok()
        && banner == *b"SSH-"
}

/// Which of a macOS VM's signs of being up (see `ready`) is missing, for an error.
fn why_not_ready(inst: &Instance) -> String {
    if inst.os != Os::Macos {
        return String::new();
    }
    let ask = |what: &str| {
        ssh_within(inst, what, Duration::from_secs(20))
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
    };
    match ask("test -f /var/db/agentpc-ready && echo done || echo not").as_deref() {
        None => return "; it doesn't answer SSH".into(),
        Some("done") => {}
        Some(_) => return "; its image's setup did not finish".into(),
    }
    let status = format!("{MACOS_CUA_DRIVER} status 2>&1 || echo \"(exit code $?)\"");
    match ask(&status) {
        Some(said) => format!("; its desktop driver says: {said}"),
        None => "; its desktop driver doesn't answer".into(),
    }
}

/// Copy-on-write clone of the image, preferring its snapshot disk so the first
/// boot resumes in seconds. The backing path is relative so `$AGENTPC_HOME`
/// can move.
pub fn clone_disk(inst: &Instance) -> Result<()> {
    let image = &inst.image;
    // A RAM snapshot only restores into a VM of the size it was captured at.
    let live = image.has_snapshot() && inst.size() == image.default_size();
    let (base, vars) = if live || crate::image::boots_from_snapshot(image) {
        (image.snapshot_disk(), image.snapshot_vars())
    } else {
        (image.disk(), image.vars())
    };
    let base_name = base.file_name().unwrap();
    let _ = std::fs::remove_file(inst.disk());
    let _ = std::fs::remove_file(inst.dir.join(jobs::DISK_ID));
    let _ = std::fs::remove_file(inst.dir.join(ZONE_MARKER));
    forget_checkpoint_origin(inst);
    if inst.os.in_vz() {
        // Apple's framework takes only whole disks; `fs::copy` onto a new file is an APFS
        // clone, which is as quick and takes no space either.
        std::fs::copy(&base, inst.disk())?;
        set_writable(&inst.disk())?;
        copy_identity(&image.identity(), inst)?;
    } else {
        crate::qcow2::create_overlay(&inst.disk(), &Path::new("../../images").join(base_name))?;
    }
    let _ = std::fs::remove_file(inst.vars());
    copy_file(&vars, &inst.vars())?;
    set_writable(&inst.vars())?; // image files are read-only
    std::fs::write(
        inst.dir.join("base"),
        if live { "snapshot" } else { "image" },
    )?;
    if live {
        std::fs::write(inst.resume_marker(), "")?;
    } else {
        let _ = std::fs::remove_file(inst.resume_marker());
    }
    Ok(())
}

/// Give a macOS VM the hardware identity its disk and saved memory belong to. VMs of an image
/// share it: Apple's framework restores a snapshot into no other.
pub(crate) fn copy_identity(from: &Path, inst: &Instance) -> Result<()> {
    let to = inst.identity();
    let _ = std::fs::remove_file(&to);
    std::fs::copy(from, &to).with_context(|| format!("copy {}", from.display()))?;
    set_writable(&to)
}

/// Writable by its owner (set_readonly(false) would make it writable by everyone).
pub fn set_writable(p: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(p)?.permissions().mode();
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode | 0o200))?;
    Ok(())
}

/// Refuse an operation that needs more free space than the home volume has.
pub(crate) fn ensure_free_space(need_gb: u64, action: &str) -> Result<()> {
    if let Some(free) = crate::instance::free_disk_bytes(&crate::instance::home())
        && free < need_gb << 30
    {
        bail!(
            "not enough disk space to {action}: need ~{need_gb} GB, only {} GB free",
            free >> 30
        );
    }
    Ok(())
}

/// `ensure_free_space` for `need_gb` and a copy of the file `source`, which takes its whole size
/// where the volume can't share blocks between files.
fn ensure_space_to_copy(source: &Path, need_gb: u64, action: &str) -> Result<()> {
    let size = std::fs::metadata(source).map_or(0, |m| m.len());
    let copy_gb = if crate::host::copies_are_free(&crate::instance::home()) {
        0
    } else {
        size.div_ceil(1 << 30)
    };
    ensure_free_space(need_gb + copy_gb, action)
}

/// Bytes in GB, rounded up: Linux leaves out the memory its kernel keeps, so an 8 GB computer
/// reports 7.7.
fn whole_gb(bytes: u64) -> u64 {
    bytes.div_ceil(1 << 30)
}

/// Refuse a VM whose RAM exceeds the Mac's, and warn if running VMs would oversubscribe it.
fn check_memory(want_gb: u32) -> Result<()> {
    let Some(total_gb) = crate::instance::host_mem_bytes().map(whole_gb) else {
        return Ok(());
    };
    if u64::from(want_gb) > total_gb {
        bail!(
            "requested {want_gb} GB RAM but the {} has only {total_gb} GB",
            crate::host::NAME
        );
    }
    let running: u64 = Instance::list()
        .unwrap_or_default()
        .iter()
        .filter(|i| i.running())
        .map(|i| u64::from(i.size().0))
        .sum();
    if running + u64::from(want_gb) > total_gb {
        log!(
            "warning: running VMs would use {} GB RAM, over the {}'s {total_gb} GB",
            running + u64::from(want_gb),
            crate::host::NAME
        );
    }
    Ok(())
}

pub fn run(cmd: &str, args: &[&str]) -> Result<()> {
    let st = Command::new(cmd)
        .args(args)
        .status()
        .with_context(|| format!("run {cmd}"))?;
    if !st.success() {
        bail!("{cmd} {} failed ({st})", args.join(" "));
    }
    Ok(())
}

/// How FEX gets x86's memory ordering (TSO) in an x86apps VM: "hardware" when every vCPU
/// runs in TSO mode, else "emulated".
fn x86_tso(inst: &Instance) -> &'static str {
    if qemu::hardware_tso(inst) {
        "hardware"
    } else {
        "emulated"
    }
}

pub fn info(inst: &Instance) -> String {
    let cps = checkpoints(inst);
    let cps = if cps.is_empty() {
        String::new()
    } else {
        format!("\n  checkpoints: {}", cps.join(", "))
    };
    let x86 = if inst.image.x86_apps() {
        let tso = match x86_tso(inst) {
            "hardware" => "hardware TSO",
            _ => "emulated TSO (slower; hardware TSO needs macOS 15+)",
        };
        format!(
            "\n  x86 programs: FEX, {tso}\
             \n  x86-only installer (uname -m): sudo FEXBash ./install.sh, or paste it into FEXBash; \
             x86 service started by a script: sudo fex-unit <unit>"
        )
    } else {
        String::new()
    };
    format!(
        "{} ({}): viewer {}\n  ssh: {} ssh {}    vnc: vnc://127.0.0.1:{}    login: agent/agent{x86}{cps}",
        inst.name,
        inst.image,
        viewer::url(inst),
        crate::setup::cmd_name(),
        inst.name,
        inst.vnc_port()
    )
}

/// Refuse a VM name that can't be a directory under `instances/` or would pass for a
/// hidden build VM (`_build-*`) or a dotfile.
fn check_name(name: &str) -> Result<()> {
    if name.is_empty()
        || name.len() > 64
        || name.starts_with(['_', '.'])
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
    {
        bail!(
            "invalid instance name '{name}' (up to 64 letters, digits, . - _; not starting with . or _)"
        );
    }
    Ok(())
}

pub fn create(
    image: &Image,
    name: Option<&str>,
    memory: Option<u32>,
    cpus: Option<u32>,
    offline: bool,
    owner: Option<&str>,
) -> Result<String> {
    // Checked before a download or build that can take minutes; rechecked below for races.
    Instance::check_size(memory, cpus)?;
    precheck(image, name, memory, cpus)?;
    if !image.exists() || crate::image::unfinished(image) {
        provision_image(image)?;
    } else if lacks_quick_start(image) {
        let size = image.default_size();
        if crate::container::wanted(image.os)
            || (memory.unwrap_or(size.0), cpus.unwrap_or(size.1)) == size
        {
            capture_missing_snapshot(image);
        }
    }
    let (inst, _instance_lock) = reserve(image, name, memory, cpus, offline)?;
    fill_or_discard(&inst, || {
        clone_image_disk(&inst)?;
        // Before the first boot, so a VM that never becomes ready is still its owner's: a
        // retried create_vm boots it again, and the owner's exit stops it.
        owner.map_or(Ok(()), |o| set_owner(&inst, o))
    })?;
    let note = crate::image::outdated(image).map(|h| format!("\n  note: the {image} image: {h}"));
    boot_locked(&inst)
        .map(|s| s + &note.unwrap_or_default())
        .map_err(|e| not_ready(e, &inst))
}

/// What every create checks before any work: the name, and the Mac's memory and disk.
fn precheck(
    image: &Image,
    name: Option<&str>,
    memory: Option<u32>,
    cpus: Option<u32>,
) -> Result<()> {
    let os = image.os;
    if let Some(n) = name {
        check_name(n)?;
        if crate::instance::instances_dir().join(n).exists() {
            bail!("instance '{n}' exists");
        }
    }
    let default = image.default_size();
    if os == Os::Macos {
        let (min_mem, min_cpus) = crate::vz::MIN_SIZE;
        if memory.unwrap_or(default.0) < min_mem || cpus.unwrap_or(default.1) < min_cpus {
            bail!("a macOS VM needs at least {min_mem} GB of memory and {min_cpus} CPUs");
        }
        if os.in_vz() {
            crate::vz::require_clones()?;
        }
    }
    check_memory(memory.unwrap_or(default.0))?;
    ensure_free_space(4, "create a VM")
}

/// Reserve a new instance of `image`: a free slot and its name under `creation_lock`, which
/// is released before this returns (image builds hold their image lock before reserving a
/// scratch slot, so a caller must not hold creation_lock while taking an image lock), then
/// its size and offline flag. Returns it with its own lock, to hold through the first boot.
fn reserve(
    image: &Image,
    name: Option<&str>,
    memory: Option<u32>,
    cpus: Option<u32>,
    offline: bool,
) -> Result<(Instance, std::fs::File)> {
    let lock = crate::instance::creation_lock()?;
    let slot = Instance::free_slot()?;
    let os = image.os;
    let name = match name {
        Some(n) => n.to_string(),
        None => (1..)
            .map(|i| format!("{os}-{i}"))
            .find(|n| !crate::instance::instances_dir().join(n).exists())
            .unwrap(),
    };
    if crate::instance::instances_dir().join(&name).exists() {
        bail!("instance '{name}' exists");
    }
    let (inst, instance_lock) = Instance::create_locked(&name, image, slot)?;
    drop(lock);
    fill_or_discard(&inst, || {
        inst.set_size(memory, cpus)?;
        if offline {
            std::fs::write(inst.dir.join("offline"), "")?;
        }
        Ok(())
    })?;
    Ok((inst, instance_lock))
}

/// A create whose VM was made but didn't become ready: the VM stays.
fn not_ready(e: anyhow::Error, inst: &Instance) -> anyhow::Error {
    let from = created_from(inst).map_or_else(String::new, |f| format!(" and from_checkpoint {f}"));
    anyhow::anyhow!(
        "{e:#}\nThe VM '{}' was created but didn't become ready (read_vm_log, or {}, shows why). \
         Starting it again retries, as does create_vm with the same name{from} from the same \
         session; deleting it starts over.",
        inst.name,
        inst.dir.join("qemu.log").display()
    )
}

/// Instance file recording the checkpoint a VM was made from (`<vm>/<label>`).
const FROM_CHECKPOINT: &str = "from_checkpoint";
/// Instance file present while the job records a VM's disk came with may still be in its
/// guest. Every boot (`boot`) retries their deletion until it succeeds, and stops the VM when
/// it fails (so no new job's records are there for the next try to delete); a fresh disk
/// (`clone_disk`) removes it. `restore` does not run the cleanup (a later boot does), and a
/// checkpoint of the VM taken while it is pending keeps those records.
const RECORDS_PENDING: &str = "records-pending";
/// How long the guest gets to delete its job records, all attempts together.
const RECORDS_LIMIT: Duration = Duration::from_secs(60);
/// Attempts at the cleanup when the guest answers without confirming it: a Windows guest just
/// booted cold may not have its Task Scheduler answering yet, and its script then fails closed.
const RECORDS_ATTEMPTS: u32 = 4;
/// The pause between those attempts.
const RECORDS_RETRY_PAUSE: Duration = Duration::from_secs(3);

/// A new VM whose disk and firmware vars are clones of checkpoint `from`'s. The checkpoint's
/// memory is never used: the VM boots cold, so its size is free, and offline, size and owner
/// come from this call. It depends on the image only: deleting the source VM or the
/// checkpoint later doesn't affect it. Its guest's agentpc job records (which came with the
/// disk) are deleted before this returns. Errors before any work start with
/// `invalid_checkpoint_ref` (from `CheckpointRef::parse`), `no_such_vm`, `no_such_checkpoint`
/// or `image_mismatch`.
pub fn create_from_checkpoint(
    from: &CheckpointRef,
    want_image: Option<&str>,
    name: Option<&str>,
    memory: Option<u32>,
    cpus: Option<u32>,
    offline: bool,
    owner: Option<&str>,
) -> Result<String> {
    Instance::check_size(memory, cpus)?;
    let source = Instance::load(&from.vm).map_err(|_| {
        anyhow::anyhow!(
            "no_such_vm: no VM '{}' to take checkpoint {from} from (see list_vms)",
            from.vm
        )
    })?;
    let cp = validate_source(&source, &from.label, want_image)?;
    precheck(&source.image, name, memory, cpus)?;
    let layered = layers::wanted(&source);
    if layered {
        ensure_free_space(4, "create a VM")?;
    } else {
        ensure_space_to_copy(&cp.join(source.os.disk_name()), 4, "create a VM")?;
    }
    let (inst, _instance_lock) = reserve(&source.image, name, memory, cpus, offline)?;
    fill_or_discard(&inst, || {
        copy_checkpoint_locked(
            &source.lock_path(),
            &crate::instance::image_lock_path(&inst.image),
            || source.dir.is_dir(),
            || clone_checkpoint_files(&cp, &inst, layered),
        )?;
        record_checkpoint_origin(&inst, from)?;
        // Before the first boot, as in `create`.
        owner.map_or(Ok(()), |o| set_owner(&inst, o))
    })?;
    log!(
        "{}: made from checkpoint {from}; booting it fresh",
        inst.name
    );
    let ready = boot_locked(&inst).map_err(|e| not_ready(e, &inst))?;
    clear_pending_records(&inst)?;
    let note = crate::image::outdated(&inst.image)
        .map(|h| format!("\n  note: the {} image: {h}", inst.image))
        .unwrap_or_default();
    Ok(ready + &from_note(&inst) + &note)
}

/// Record that `inst` was made from checkpoint `from`, and that the job records its disk came
/// with are still to be deleted.
fn record_checkpoint_origin(inst: &Instance, from: &CheckpointRef) -> Result<()> {
    std::fs::write(inst.dir.join(FROM_CHECKPOINT), from.to_string())?;
    std::fs::write(inst.dir.join(RECORDS_PENDING), "")?;
    Ok(())
}

/// For a fresh image disk (`clone_disk`, so reset_vm): a clean install did not come from a
/// checkpoint, and has no records from one to delete.
fn forget_checkpoint_origin(inst: &Instance) {
    let _ = std::fs::remove_file(inst.dir.join(FROM_CHECKPOINT));
    let _ = std::fs::remove_file(inst.dir.join(RECORDS_PENDING));
}

/// The checkpoint `inst` was made from, if any.
pub fn created_from(inst: &Instance) -> Option<CheckpointRef> {
    crate::instance::read_trimmed(&inst.dir.join(FROM_CHECKPOINT))
        .ok()
        .and_then(|s| CheckpointRef::parse(&s).ok())
}

/// The reply line saying where a checkpoint-made VM came from; empty for others.
fn from_note(inst: &Instance) -> String {
    created_from(inst).map_or_else(String::new, |f| {
        format!(
            "\n  from checkpoint {f}: booted fresh; its memory, port forwards and job records \
             were not carried over"
        )
    })
}

/// `boot` for create_vm's same-session retry: the VM, plus where it came from.
pub fn boot_created(inst: &Instance) -> Result<String> {
    boot(inst).map(|s| s + &from_note(inst))
}

/// Delete the job records a checkpoint-made VM's disk came with, if not done yet. A VM
/// without the marker (any VM made from an image) is never sent anything.
fn clear_pending_records(inst: &Instance) -> Result<()> {
    let marker = inst.dir.join(RECORDS_PENDING);
    if !marker.exists() {
        return Ok(());
    }
    let from = created_from(inst)
        .map_or_else(|| "a checkpoint".to_string(), |f| format!("checkpoint {f}"));
    log!("{}: deleting the job records copied from {from}", inst.name);
    if let Err(e) = clear_job_records(inst) {
        // Stop it: jobs started now would land in ~/agentpc-bg, which the retry deletes.
        stop_forwards(inst);
        let stopped = qemu::stop(inst);
        viewer::stop_if_idle();
        bail!(
            "{e:#}\nThe VM '{}' was made from {from}, but agentpc could not delete the job \
             records it copied from there, so it {}. Starting it again (start_vm, or create_vm \
             with the same name and from_checkpoint from the same session) retries; delete_vm \
             removes it.",
            inst.name,
            match stopped {
                Ok(()) => "was stopped before anything new could run in it".to_string(),
                Err(s) => format!("is being stopped, but stopping it failed ({s:#})"),
            }
        );
    }
    std::fs::remove_file(&marker).with_context(|| {
        format!(
            "the job records copied from {from} were deleted, but agentpc could not remove its \
             marker {} (the next start of '{}' deletes them again, harmlessly)",
            marker.display(),
            inst.name
        )
    })
}

/// Run the guest's job-record cleanup (crate::guest) over SSH, within RECORDS_LIMIT. An
/// answer without the confirmation is retried a few times (RECORDS_ATTEMPTS), since the
/// script fails closed while a cold-booted guest's services are still starting; no answer at
/// all is not.
fn clear_job_records(inst: &Instance) -> Result<()> {
    let cmd = match inst.os {
        Os::Windows => windows_command(crate::guest::WINDOWS_CLEAR_RECORDS),
        Os::Ubuntu | Os::Arch | Os::Macos => crate::guest::LINUX_CLEAR_RECORDS.to_string(),
    };
    retry_cleanup(
        &inst.name,
        |left| ssh_within(inst, &cmd, left),
        RECORDS_LIMIT,
        RECORDS_RETRY_PAUSE,
    )
}

/// `clear_job_records`' attempts: `run` gets the time left and returns the guest's answer, or
/// None for no answer.
fn retry_cleanup(
    name: &str,
    mut run: impl FnMut(Duration) -> Option<Output>,
    limit: Duration,
    pause: Duration,
) -> Result<()> {
    let deadline = Instant::now() + limit;
    let mut attempt = 1;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let Some(out) = run(left) else {
            // An earlier attempt was answered: the guest is up but never confirmed.
            if attempt > 1 {
                bail!(
                    "the guest did not confirm that its job records were deleted (after {attempt} \
                     attempts within {} s; the last got no answer)",
                    limit.as_secs()
                );
            }
            bail!("the guest did not answer within {} s", limit.as_secs());
        };
        match records_cleared(&out) {
            Ok(()) => return Ok(()),
            Err(e)
                if attempt >= RECORDS_ATTEMPTS
                    || deadline.saturating_duration_since(Instant::now()) <= pause =>
            {
                return Err(e.context(format!("after {attempt} attempts")));
            }
            Err(e) => {
                log!("{name}: job-record cleanup not confirmed ({e:#}); retrying");
                std::thread::sleep(pause);
                attempt += 1;
            }
        }
    }
}

/// Cleared only on exit 0 with the script's own CLEARED line (a login banner may precede it,
/// and Windows PowerShell may start its output with a UTF-8 byte-order mark).
fn records_cleared(out: &Output) -> Result<()> {
    let said = String::from_utf8_lossy(&out.stdout)
        .lines()
        .any(|l| l.trim_start_matches('\u{feff}').trim() == crate::guest::CLEARED);
    if out.status.success() && said {
        return Ok(());
    }
    bail!(
        "the guest did not confirm that its job records were deleted ({})",
        out.status
    )
}

/// `clone_disk` under the image lock, so a build, pull or snapshot can't replace the files
/// it picks and clones mid-way. Take it after `creation_lock` is dropped: builds hold the
/// image lock and then take `creation_lock` for their scratch VM. A pull that ran since `create`
/// looked may have left an image that still has to be set up; the next `create` does that.
fn clone_image_disk(inst: &Instance) -> Result<()> {
    let image = &inst.image;
    let _lock = crate::instance::image_lock(image)?;
    if crate::image::unfinished(image) {
        bail!("the {image} image was just replaced and isn't set up yet; run create again");
    }
    clone_disk(inst)
}

/// First `create` from an image: fetch it (Ubuntu, Arch), or say how to build it (Windows,
/// macOS).
fn provision_image(image: &Image) -> Result<()> {
    if matches!(image.os, Os::Windows | Os::Macos) {
        crate::image::check_buildable(image)?;
    }
    match image.os {
        Os::Ubuntu | Os::Arch => {
            let _lock = crate::instance::image_lock(image)?;
            fetch_image_locked(image)
        }
        Os::Windows if crate::image::windows_iso_entry(&image.version).is_none() => bail!(
            "no {image} image, and no known download for windows-{}; build one from your own \
             {} ISO ({} image build {image} --iso <path>) or use one of: {}",
            image.version,
            crate::image::windows_arch(Arch::HOST),
            crate::setup::cmd_name(),
            crate::image::windows_isos(Arch::HOST)
                .iter()
                .map(|w| format!("windows-{}", w.version))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Os::Windows => bail!(
            "no {image} image yet; build it once (~14 min, downloads the ISO from Microsoft): \
             {} image build {image}",
            crate::setup::cmd_name()
        ),
        Os::Macos if !crate::host::MACOS => bail!(
            "no {image} image yet; build it once (an hour or more, downloads macOS from Apple; \
             the command first says what it needs): {} image build {image}",
            crate::setup::cmd_name()
        ),
        Os::Macos => bail!(
            "no {image} image yet; build it once (~11 min, downloads macOS from Apple): \
             {} image build {image}",
            crate::setup::cmd_name()
        ),
    }
}

/// Whether a Linux image is without what makes its VMs start fast: a snapshot, or what containers
/// need (see `container`).
fn lacks_quick_start(image: &Image) -> bool {
    if crate::container::wanted(image.os) {
        crate::image::lacks_container_setup(image)
    } else {
        image.os.is_linux() && !image.has_snapshot()
    }
}

/// Take the snapshot an image lacks because its download was cut short after the disk: without
/// one, every VM of it would boot. One that can't be taken now is left for the next create.
fn capture_missing_snapshot(image: &Image) {
    let note = crate::instance::cache_dir().join(format!("{image}.no-snapshot"));
    if failed_lately(&note) {
        return;
    }
    let take = || {
        let _lock = crate::instance::image_lock(image)?;
        // Another create may have taken it by now, or failed to, or made a VM the disk can't change under.
        if !lacks_quick_start(image) || failed_lately(&note) || !image.instances()?.is_empty() {
            return Ok(());
        }
        // The disk uncompressed and the memory. Taking it would wait for this much.
        ensure_free_space(u64::from(image.default_size().0) + 6, "take a snapshot")?;
        if crate::container::wanted(image.os) {
            log!("{image} was made for VMs; preparing it for containers");
        } else {
            log!("{image} has no snapshot yet; taking it");
        }
        let taken = crate::image::snapshot_downloaded(image);
        if taken.is_err() {
            std::fs::create_dir_all(crate::instance::cache_dir())?;
            std::fs::write(&note, env!("CARGO_PKG_VERSION"))?;
        }
        taken
    };
    if let Err(e) = take() {
        log!("no snapshot of {image} ({e:#}); its VMs boot instead of resuming");
    }
}

/// Whether this agentpc wrote `note` in the last hours: a try takes minutes where a VM can't be
/// ready in time.
fn failed_lately(note: &Path) -> bool {
    const FOR: Duration = Duration::from_secs(6 * 3600);
    std::fs::read_to_string(note).is_ok_and(|v| v == env!("CARGO_PKG_VERSION"))
        && note
            .metadata()
            .and_then(|m| m.modified())
            .is_ok_and(|t| t.elapsed().is_ok_and(|age| age < FOR))
}

/// Get a missing Linux image, for a caller holding its image lock: pull it, else build it
/// here. Also how an Arch build gets the Ubuntu image its helper VM runs.
pub(crate) fn fetch_image_locked(image: &Image) -> Result<()> {
    // Another create may have fetched it while this one waited for the lock.
    if image.exists() {
        if crate::image::unfinished(image) {
            log!("finishing the setup of the downloaded {image} image");
            return crate::image::snapshot_locked(image);
        }
        return Ok(());
    }
    crate::image::check_variant(image, Arch::HOST)?;
    crate::setup::check_qemu_version()?;
    log!("no {image} image yet; downloading it");
    if let Err(e) = crate::registry::pull_locked(image) {
        // A dated build exists only in the registry; building here would make today's.
        if image.pinned() {
            return Err(e.context(format!("downloading the pinned build {image} failed")));
        }
        if crate::image::check_buildable(image).is_err() {
            return Err(e.context(format!("getting the {image} image failed")));
        }
        // A failed snapshot leaves a downloaded but unusable image; rebuild it too.
        let what = if image.exists() {
            "setting up the downloaded image"
        } else {
            "download"
        };
        let minutes = match image.os {
            Os::Arch if image.x86_apps() => 10,
            Os::Arch => 6,
            _ if image.x86_apps() => 8,
            _ if image.t3os() => 10,
            _ => 3,
        } * crate::container::patience(image.os);
        log!("{what} failed ({e:#}); building it locally instead (~{minutes} min)");
        crate::image::build_locked(image, None)?;
    }
    Ok(())
}

/// Start a stopped instance and wait until it's usable. A VM made from a checkpoint whose
/// job-record cleanup hasn't succeeded yet gets it now.
pub fn boot(inst: &Instance) -> Result<String> {
    let _lock = inst.lock()?;
    let ready = boot_locked(inst)?;
    clear_pending_records(inst)?;
    Ok(ready)
}

/// `boot`, for a caller already holding this instance's lock (reset).
fn boot_locked(inst: &Instance) -> Result<String> {
    // Only a clone's first boot can resume: afterwards its disk has moved on from the
    // saved RAM, so later starts are cold boots.
    let mut state = None;
    if !inst.running() && inst.resume_marker().exists() {
        check_may_run(inst)?;
        let _ = std::fs::remove_file(inst.resume_marker());
        state = Some(inst.image.snapshot_state()).filter(|p| p.is_file());
    }
    boot_from(inst, state.as_deref())
}

/// Fail if this VM can't start now because of others that run, before anything is changed for it.
fn check_may_run(inst: &Instance) -> Result<()> {
    if inst.os == Os::Macos && !inst.os.in_vz() {
        crate::macos_x86::claim_run(inst)?;
    }
    Ok(())
}

/// Start an instance (resuming `state` if given) and wait until it's usable. Assumes the
/// caller holds this instance's lock.
fn boot_from(inst: &Instance, state: Option<&Path>) -> Result<String> {
    let mut note = String::new();
    let mut warm = true;
    let running = inst.running();
    // It would have to run in QEMU for that.
    let state = state.filter(|_| running || !crate::container::wanted(inst.os));
    let untouched = !running && claim_first_boot(&inst.dir);
    if running {
        // Already up: a checkpoint interrupted mid-save can leave it paused. Nudge it on.
        qemu::resume_if_paused(inst);
        layers::settle(inst);
    } else {
        // Booting instead of resuming would not help against this one.
        check_may_run(inst)?;
        match state {
            Some(state) => match qemu::start_resumed(inst, state) {
                Ok(()) => {}
                Err(e) => {
                    log!("{}: resume failed ({e:#}); booting instead", inst.name);
                    note = resume_failed_text(&e, state == inst.image.snapshot_state(), inst);
                    qemu::quit(inst);
                    qemu::start(inst, &[])?;
                    warm = false;
                }
            },
            None => {
                qemu::start(inst, &[])?;
                warm = false;
            }
        }
    }
    // The viewer is a convenience; a download or start failure must not fail the boot.
    let (viewer, took) = std::thread::scope(|s| {
        let viewer = s.spawn(viewer::ensure_running);
        let took = wait_settled(inst, untouched, warm, running);
        (viewer.join(), took)
    });
    if let Ok(Err(e)) = viewer {
        log!("{}: viewer unavailable ({e:#})", inst.name);
    }
    let took = took?;
    log!("{} ready in {:.1}s", inst.name, took.as_secs_f32());
    if !running {
        // What the last disk left, after a reset or restore.
        layers::tidy(inst, layers::MERGE_STARTED_AT);
    }
    if let Some(state) = state.filter(|_| warm && !running) {
        crate::mapped::derive_later(inst, state);
    }
    if crate::container::runs(inst) {
        note += &format!("\n  note: {CONTAINER}");
    } else if crate::host::emulated() {
        note += &format!("\n  note: {EMULATED}");
    }
    Ok(info(inst) + &note + &macos_notes(inst))
}

/// What an agent should know where VMs have no KVM.
const EMULATED: &str = "this computer has no KVM, so VMs run in software emulation: programs in \
                        them take many times longer. Give commands longer timeouts, or run them \
                        in the background";

/// The same of a Linux one there (see `container`).
const CONTAINER: &str = "this computer has no KVM, so this VM runs as a container: at full speed, \
                         but it shares this computer's kernel, and checkpoints save its disk only";

/// Wait until a VM that was started (or was `running`) is usable and has what it needs from this
/// computer (see `settle_guest`). A failure of the latter is only logged.
fn wait_settled(inst: &Instance, untouched: bool, warm: bool, running: bool) -> Result<Duration> {
    let limit = Duration::from_secs(inst.os.boot_timeout());
    if matches!(inst.os, Os::Ubuntu | Os::Arch) {
        let mut settled = None;
        let start = Instant::now();
        let network = crate::hostnet::command();
        // One that was resumed or is running has its user's programs on the desktop.
        let booted = !warm && !running;
        let took = wait_usable(inst, limit, warm, || {
            let limit = login_limit(start.elapsed());
            settled = once_more(|| ready_and_settled(inst, untouched, limit, &network, booted));
            Ok(settled.is_some())
        })?;
        if let Some(Err(e)) = settled {
            log!("{}: {e}", inst.name);
        }
        return Ok(took);
    }
    let (took, settled) = if warm && !running {
        // A resumed guest usually answers at once: ask both at the same time. One that took
        // longer has a clock that is behind by as much, so it is set again.
        std::thread::scope(|s| {
            let settled = s.spawn(|| {
                let start = Instant::now();
                settle_guest(inst, untouched, patient(inst, READY_LIMIT)).is_ok()
                    && start.elapsed() < patient(inst, Duration::from_secs(2))
            });
            let took = wait_usable(inst, limit, warm, || ready(inst));
            (took, settled.join().unwrap_or(false))
        })
    } else {
        (wait_usable(inst, limit, warm, || ready(inst)), false)
    };
    let took = took?;
    if !settled && let Err(e) = settle_guest(inst, untouched, patient(inst, SETTLE_LIMIT)) {
        log!("{}: {e}", inst.name);
    }
    Ok(took)
}

/// What the reply says when a saved memory couldn't be used: of an image's snapshot only the
/// time is lost, of a checkpoint what ran in it.
fn resume_failed_text(why: &anyhow::Error, snapshot: bool, inst: &Instance) -> String {
    if snapshot {
        format!(
            "\n  note: the image's saved memory could not be resumed, so this VM booted instead \
             ({why:#}). If that keeps happening, delete this image's VMs and capture it anew: {} \
             image snapshot {}",
            crate::setup::cmd_name(),
            inst.image
        )
    } else {
        format!(
            "\n  note: the checkpoint's memory could not be restored, so the VM booted from its \
             disk; what was running in it is gone ({why:#})"
        )
    }
}

/// What the user of a macOS VM that is up should know about this run: that another running VM
/// has the same machine identity, and that its VNC port is open to the network.
fn macos_notes(inst: &Instance) -> String {
    if inst.os != Os::Macos {
        return String::new();
    }
    let same: Vec<String> = Instance::list()
        .unwrap_or_default()
        .into_iter()
        .filter(|o| o.name != inst.name && o.os == Os::Macos && o.running())
        .filter(|o| same_machine(inst, o))
        .map(|o| o.name)
        .collect();
    // QEMU keeps its ports on 127.0.0.1.
    let open = inst
        .os
        .in_vz()
        .then(|| crate::vz::open_to_network(inst.vnc_port()))
        .flatten();
    macos_notes_text(&same, open, inst)
}

/// Whether two macOS VMs have the same machine identifier.
fn same_machine(a: &Instance, b: &Instance) -> bool {
    if !a.os.in_vz() {
        // In QEMU it is in the boot loader's settings, on the image's disk.
        return a.image == b.image;
    }
    let id = |i: &Instance| crate::vz::Identity::read(&i.identity()).map(|i| i.machine_id);
    matches!((id(a), id(b)), (Ok(a), Ok(b)) if a == b)
}

fn macos_notes_text(same: &[String], open: Option<std::net::IpAddr>, inst: &Instance) -> String {
    let mut s = String::new();
    if !same.is_empty() {
        s += &format!(
            "\n  note: {} runs with the same machine identity (serial number, UUID), as every VM \
             of an image has. Apple advises against running such VMs together: stop one if \
             software in them tells Macs apart by it",
            same.join(", ")
        );
    }
    if let Some(ip) = open {
        s += &format!(
            "\n  warning: this VM's screen is open to your network at {ip}:{}, protected only by \
             its 8-character VNC password (Apple's framework opens the port). On a network you \
             don't trust, turn on \"Block all incoming connections\" in the macOS \
             firewall or stop the VM",
            inst.vnc_port()
        );
    }
    s
}

/// A checkpoint label: letters, digits, `.` `-` `_`, not starting with a dot (in-progress
/// `.partial-*` siblings do).
fn check_label(label: &str) -> Result<()> {
    if label.is_empty()
        || label.starts_with('.')
        || !label
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
    {
        bail!("invalid checkpoint label '{label}' (letters, digits, . - _)");
    }
    Ok(())
}

fn checkpoint_dir(inst: &Instance, label: &str) -> Result<PathBuf> {
    check_label(label)?;
    Ok(inst.dir.join("checkpoints").join(label))
}

/// A checkpoint of a VM, `<vm>/<label>`: what create_vm's from_checkpoint names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckpointRef {
    pub vm: String,
    pub label: String,
}

impl CheckpointRef {
    /// `<vm>/<label>`, each part valid by the rules for VM names and checkpoint labels. Errors
    /// start with `invalid_checkpoint_ref`.
    pub fn parse(s: &str) -> Result<Self> {
        let bad = || {
            anyhow::anyhow!(
                "invalid_checkpoint_ref: '{s}' is not <vm>/<label> (a VM name, then one of its \
                 checkpoint labels)"
            )
        };
        let (vm, label) = s.split_once('/').ok_or_else(bad)?;
        if label.contains('/') {
            return Err(bad());
        }
        check_name(vm).map_err(|e| anyhow::anyhow!("invalid_checkpoint_ref: {e:#}"))?;
        check_label(label).map_err(|e| anyhow::anyhow!("invalid_checkpoint_ref: {e:#}"))?;
        Ok(Self {
            vm: vm.to_string(),
            label: label.to_string(),
        })
    }
}

impl std::fmt::Display for CheckpointRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.vm, self.label)
    }
}

/// The directory of `source`'s checkpoint `label`, checked before any work: it holds both
/// its disk and vars.fd, and `want_image` (create_vm's os/version, when given) is the
/// source's image.
fn validate_source(source: &Instance, label: &str, want_image: Option<&str>) -> Result<PathBuf> {
    let dir = checkpoint_dir(source, label)?;
    if !(dir.join(source.os.disk_name()).is_file() && dir.join("vars.fd").is_file()) {
        // Only complete ones: the label just refused may have a disk without its vars.
        let have: Vec<String> = checkpoints(source)
            .into_iter()
            .filter(|l| {
                source
                    .dir
                    .join("checkpoints")
                    .join(l)
                    .join("vars.fd")
                    .is_file()
            })
            .collect();
        bail!(
            "no_such_checkpoint: {} has no checkpoint '{label}' ({})",
            source.name,
            if have.is_empty() {
                "it has none".to_string()
            } else {
                format!("it has: {}", have.join(", "))
            }
        );
    }
    if let Some(want) = want_image
        && !Image::resolve(want).is_ok_and(|i| i == source.image)
    {
        bail!(
            "image_mismatch: checkpoint {}/{label} is of {}, not {want}; omit os and version, or \
             give the source's",
            source.name,
            source.image
        );
    }
    Ok(dir)
}

/// Clone checkpoint `cp`'s disk and firmware vars into a new instance, owner-writable. The disk is
/// an overlay on the checkpoint's own if `layered`, else a copy. The disk keeps its relative backing path
/// (`../../images/<base>`), which resolves from the instance directory; that base stays, since
/// the source VM still uses it and images aren't replaced while VMs use them. No resume
/// marker: a VM made from a checkpoint always boots cold.
fn clone_checkpoint_files(cp: &Path, inst: &Instance, layered: bool) -> Result<()> {
    let (disk, vars) = (cp.join(inst.os.disk_name()), cp.join("vars.fd"));
    if !(disk.is_file() && vars.is_file()) {
        bail!("no_such_checkpoint: the checkpoint was deleted before it could be copied");
    }
    let _ = std::fs::remove_file(inst.resume_marker());
    let _ = std::fs::remove_file(inst.dir.join(ZONE_MARKER));
    let source = cp
        .parent()
        .and_then(Path::parent)
        .context("a checkpoint's directory")?;
    if layered {
        layers::share(source, &disk, inst).context("share the checkpoint's disk")?;
    } else {
        copy_file(&disk, &inst.disk()).context("copy the checkpoint's disk")?;
        set_writable(&inst.disk())?;
        if !inst.os.in_vz() {
            layers::share_below(source, &disk, inst).context("copy the checkpoint's disk")?;
        }
    }
    copy_file(&vars, &inst.vars()).context("copy the checkpoint's firmware vars")?;
    set_writable(&inst.vars())?;
    if inst.os.in_vz() {
        copy_identity(&inst.image.identity(), inst)?;
    }
    std::fs::write(inst.dir.join("base"), "checkpoint")?;
    Ok(())
}

/// Run `copy` holding the source VM's lock (so checkpoint_vm replacing that label, or
/// delete_checkpoint, can't hand over a half-written pair), then the image lock (as
/// `clone_image_disk` takes it, so a build, pull or snapshot can't replace the backing files
/// mid-copy). The order matches reset's (instance lock, then image lock); builds take the
/// image lock and then creation_lock, which this never takes.
fn copy_checkpoint_locked(
    source_lock: &Path,
    image_lock: &Path,
    source_exists: impl FnOnce() -> bool,
    copy: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let _source = crate::instance::lock(
        source_lock,
        Some("waiting for another operation on the source VM to finish"),
    )?;
    if !source_exists() {
        bail!("no_such_vm: the source VM was deleted before its checkpoint could be copied");
    }
    let _image = crate::instance::lock(
        image_lock,
        Some("waiting for another build or download of this image to finish"),
    )?;
    copy()
}

/// Run `fill` on a just-reserved instance; if it fails, remove the instance's directory so
/// nothing half-made remains.
fn fill_or_discard(inst: &Instance, fill: impl FnOnce() -> Result<()>) -> Result<()> {
    fill().inspect_err(|_| {
        let _ = std::fs::remove_dir_all(&inst.dir);
    })
}

/// Checkpoint labels of an instance, oldest first.
pub fn checkpoints(inst: &Instance) -> Vec<String> {
    let mut found: Vec<(std::time::SystemTime, String)> =
        std::fs::read_dir(inst.dir.join("checkpoints"))
            .into_iter()
            .flatten()
            .flatten()
            // Skip in-progress `.partial-*` siblings (labels never start with a dot).
            .filter(|e| !e.file_name().to_string_lossy().starts_with('.'))
            .filter(|e| e.path().join(inst.os.disk_name()).is_file())
            .map(|e| {
                let t = e
                    .metadata()
                    .and_then(|m| m.modified())
                    .unwrap_or(std::time::UNIX_EPOCH);
                (t, e.file_name().to_string_lossy().into_owned())
            })
            .collect();
    found.sort();
    found.into_iter().map(|(_, n)| n).collect()
}

/// How long checkpoint_vm waits for a running guest to write its pending data before pausing it.
const FLUSH_LIMIT: Duration = Duration::from_secs(10);

/// Whether checkpoint_vm got the guest's pending writes onto its disk first.
#[derive(Debug, PartialEq)]
enum Flush {
    /// The VM was stopped: nothing to flush, and the guest is not touched.
    Stopped,
    Flushed,
    /// It failed or timed out (why); the checkpoint is still taken.
    NotFlushed(String),
}

/// Flush only a running VM, and never fail on it.
fn flush_step(running: bool, flush: impl FnOnce() -> Result<()>) -> Flush {
    if !running {
        return Flush::Stopped;
    }
    match flush() {
        Ok(()) => Flush::Flushed,
        Err(e) => Flush::NotFlushed(format!("{e:#}")),
    }
}

fn flush_command(os: Os) -> String {
    match os {
        Os::Ubuntu | Os::Arch => crate::guest::LINUX_FLUSH.to_string(),
        Os::Macos => crate::guest::MACOS_FLUSH.to_string(),
        Os::Windows => windows_command(crate::guest::WINDOWS_FLUSH),
    }
}

/// Ask the guest over SSH to write its pending data to disk, within `limit`.
pub(crate) fn flush_guest(inst: &Instance, limit: Duration) -> Result<()> {
    let out = ssh_within(inst, &flush_command(inst.os), limit)
        .with_context(|| format!("the guest did not finish within {} s", limit.as_secs()))?;
    if !out.status.success() {
        bail!("the guest's flush failed ({})", out.status);
    }
    Ok(())
}

/// `memory`: whether it has the VM's memory too.
fn checkpoint_saved_text(label: &str, name: &str, memory: bool, flush: &Flush) -> String {
    let saved = match (memory, flush) {
        (true, _) => format!("checkpoint {label} of {name} saved (disk and memory)"),
        (false, Flush::Stopped) => format!("checkpoint {label} of {name} saved (disk)"),
        // Only a macOS VM or a container (qemu::checkpoint).
        (false, _) => format!(
            "checkpoint {label} of {name} saved (disk only: this {} can't save this VM's \
             memory, so restore_vm boots it and what was running is not restored)",
            crate::host::NAME
        ),
    };
    match flush {
        Flush::NotFlushed(why) if !memory => format!(
            "{saved}; not flushed: {why}. The guest's latest writes may be missing from the disk."
        ),
        Flush::NotFlushed(why) => format!(
            "{saved}; not flushed: {why}. The guest's latest writes may be missing from its disk, \
             so a VM made from this checkpoint with create_vm(from_checkpoint) could lack them; \
             restore_vm is unaffected (it resumes the saved memory)."
        ),
        Flush::Stopped | Flush::Flushed => saved,
    }
}

/// Save the instance's disk and, if it's running, its RAM under `label` (replacing an
/// older checkpoint of that name). A running VM first writes its pending data to disk (bounded
/// by FLUSH_LIMIT; a failure is reported, not fatal), then pauses while its memory and
/// disk are saved (seconds), and carries on. Disk copies are clones on APFS, Btrfs and XFS, so they
/// take no space until the VM writes more; elsewhere the disk is frozen instead (`layers`), or
/// copied whole in the pause if the file system has no hard links. Where this Mac can't save a macOS VM's memory, the checkpoint has only its disk, and the reply says so.
pub fn checkpoint(inst: &Instance, label: &str) -> Result<String> {
    let dir = checkpoint_dir(inst, label)?;
    let _lock = layers::lock_unmerged(inst)?;
    // Sibling that can't be a valid label (labels never start with a dot), so `v1` and
    // `v1.2` get distinct temps — `with_extension("partial")` would collide them.
    let tmp = inst
        .dir
        .join("checkpoints")
        .join(format!(".partial-{label}"));
    // What the one it replaces is called until it is deleted, which takes a while.
    let old = tmp.with_file_name(format!(".partial-.{label}"));
    // Before the space check: they can be large.
    let _ = std::fs::remove_dir_all(&tmp);
    let _ = std::fs::remove_dir_all(&old);
    // A checkpoint copies or freezes the disk and, for a running VM, writes a RAM-sized state file.
    let mem_gb = u64::from(inst.size().0);
    let layered = layers::wanted(inst);
    if layered {
        ensure_free_space(mem_gb + 2, "checkpoint")?;
    } else {
        ensure_space_to_copy(&inst.disk(), mem_gb + 2, "checkpoint")?;
    }
    // Before the pause: a VM made from this checkpoint (create_vm from_checkpoint) boots cold
    // from its disk, which then has to hold what the guest still kept in its page cache.
    let flush = flush_step(inst.running(), || {
        flush_guest(inst, patient(inst, FLUSH_LIMIT))
    });
    if let Flush::NotFlushed(why) = &flush {
        log!(
            "{}: the guest did not flush its writes ({why}); checkpointing anyway",
            inst.name
        );
    }
    std::fs::create_dir_all(&tmp)?;
    let copy = |disk: &Path| -> Result<()> {
        if inst.os.in_vz() && !inst.running() {
            crate::vz::wait_released(inst)?;
        }
        copy_file(disk, &tmp.join(inst.os.disk_name()))?;
        Ok(())
    };
    let copy_vars = || copy_file(&inst.vars(), &tmp.join("vars.fd")).map_err(anyhow::Error::from);
    let saved = if inst.running() {
        qemu::Qmp::connect(inst).and_then(|mut q| {
            let frozen = if layered {
                layers::freeze(inst, Some(&mut q))?
            } else {
                None
            };
            if layered && frozen.is_none() {
                // Started by an agentpc without layers.
                ensure_space_to_copy(&inst.disk(), mem_gb + 2, "checkpoint")?;
            }
            qemu::checkpoint(inst, &mut q, &tmp.join("state"), |q| {
                match &frozen {
                    Some(f) => match f.switch(inst, q) {
                        Ok(()) => f.save_in(inst, &tmp)?,
                        Err(e) => {
                            log!("{}: copying its disk ({e:#})", inst.name);
                            copy(&f.file(inst))?;
                        }
                    },
                    None => copy(&layers::disk_path(inst))?,
                }
                copy_vars()
            })
        })
    } else {
        let frozen = if layered {
            layers::freeze(inst, None)
        } else {
            Ok(None)
        };
        frozen
            .and_then(|frozen| match frozen {
                Some(f) => f.save_in(inst, &tmp),
                None => copy(&inst.disk()),
            })
            .and_then(|()| copy_vars())
            .map(|()| Duration::ZERO)
    };
    let paused = match saved {
        Ok(paused) => paused,
        Err(e) => {
            let _ = std::fs::remove_dir_all(&tmp);
            layers::sweep(inst);
            return Err(if inst.os == Os::Macos {
                e.context("no checkpoint was made (one of the stopped VM needs no saved memory)")
            } else {
                e
            });
        }
    };
    replace_dir(&dir, &tmp, &old).with_context(|| format!("save {}", dir.display()))?;
    let _ = std::fs::remove_dir_all(&tmp);
    let _ = std::fs::remove_dir_all(&old);
    // The guest's clock stood still during the pause, which lasts as long as saving the memory
    // takes, and a copy of the disk if that is needed. It is moved on by that much rather than
    // set, as the guest may have been given another date on purpose. Best-effort, and only for a
    // guest that answered the flush.
    if flush == Flush::Flushed
        && paused >= Duration::from_secs(1)
        // A container's clock is this computer's.
        && !crate::container::runs(inst)
        && let Some(command) = clock_advance_command(inst.os, paused)
        && !ssh_within(inst, &command, patient(inst, FLUSH_LIMIT)).is_some_and(|o| o.status.success())
    {
        log!(
            "{}: could not move the guest's clock on after the pause",
            inst.name
        );
    }
    layers::tidy(inst, layers::MERGE_AT);
    let memory = dir.join("state").is_file();
    Ok(checkpoint_saved_text(label, &inst.name, memory, &flush))
}

/// Put the instance back exactly as it was at checkpoint `label` and start it: it resumes
/// in seconds if the checkpoint has its memory, else it boots. Port forwards (TCP and UDP)
/// are dropped, as on stop and reset.
pub fn restore(inst: &Instance, label: &str) -> Result<String> {
    let _lock = inst.lock()?;
    let dir = checkpoint_dir(inst, label)?;
    if !dir.join(inst.os.disk_name()).is_file() {
        let have = checkpoints(inst);
        bail!(
            "{} has no checkpoint '{label}'{}",
            inst.name,
            if have.is_empty() {
                String::new()
            } else {
                format!(" (it has: {})", have.join(", "))
            }
        );
    }
    if !inst.running() {
        check_may_run(inst)?;
    }
    // What an interrupted restore left goes first: it can hold the space this one needs.
    let disk_tmp = inst.dir.join(".disk.restore");
    let vars_tmp = inst.dir.join(".vars.restore.fd");
    let _ = std::fs::remove_file(&disk_tmp);
    // An interrupted restore of agentpc 0.1.12 and older left this one.
    let _ = std::fs::remove_file(inst.dir.join(".disk.restore.qcow2"));
    let _ = std::fs::remove_file(&vars_tmp);
    let cp_disk = dir.join(inst.os.disk_name());
    let layered = layers::wanted(inst);
    if !layered {
        // No more than the copy: going back to a checkpoint is also a way to free space.
        ensure_space_to_copy(&cp_disk, 0, "restore")?;
    }
    // Copy into a temp in the same dir (a clone on APFS), then rename over the live files, so an
    // interrupted restore can't leave a half-written disk. The VM runs on until the copies are
    // whole: one that fails must not cost the user what was running.
    let copied = (|| -> Result<Option<String>> {
        copy_file(&dir.join("vars.fd"), &vars_tmp)?;
        set_writable(&vars_tmp)?;
        if layered {
            return layers::restored(inst, &cp_disk).map(Some);
        }
        copy_file(&cp_disk, &disk_tmp)?;
        set_writable(&disk_tmp)?;
        Ok(None)
    })();
    let overlay = match copied {
        Ok(overlay) => overlay,
        Err(e) => {
            let _ = std::fs::remove_file(&disk_tmp);
            let _ = std::fs::remove_file(&vars_tmp);
            layers::sweep(inst);
            return Err(e.context(format!("restore {label}; {} is as it was", inst.name)));
        }
    };
    stop_forwards(inst);
    qemu::quit(inst);
    match overlay {
        Some(overlay) => layers::use_restored(inst, &overlay)?,
        None => {
            std::fs::rename(&disk_tmp, inst.disk())?;
            let _ = std::fs::remove_file(inst.dir.join(jobs::DISK_ID));
        }
    }
    std::fs::rename(&vars_tmp, inst.vars())?;
    let _ = std::fs::remove_file(inst.resume_marker());
    let state = Some(dir.join("state")).filter(|p| p.is_file());
    boot_from(inst, state.as_deref())
}

/// Make the directory `new` the one at `path`, in one step where the system can: then what was
/// there gets the name `new`, else `old`.
fn replace_dir(path: &Path, new: &Path, old: &Path) -> std::io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::ffi::OsStrExt;
        let name = |p: &Path| std::ffi::CString::new(p.as_os_str().as_bytes());
        let (from, to) = (name(new)?, name(path)?);
        let (from, to) = (from.as_ptr(), to.as_ptr());
        let at = libc::AT_FDCWD;
        // SAFETY: renameat2(2) on two strings that end in a zero and outlive the call.
        let swapped =
            unsafe { libc::syscall(libc::SYS_renameat2, at, from, at, to, libc::RENAME_EXCHANGE) };
        if swapped == 0 {
            return Ok(());
        }
    }
    // The first of its name, or a file system that can't swap.
    let _ = std::fs::rename(path, old);
    std::fs::rename(new, path).inspect_err(|_| {
        let _ = std::fs::rename(old, path);
    })
}

/// Delete a checkpoint. A VM running on its memory (see `mapped`) keeps that, and the disk space it
/// takes, until it stops.
pub fn delete_checkpoint(inst: &Instance, label: &str) -> Result<String> {
    let _lock = inst.lock()?;
    let dir = checkpoint_dir(inst, label)?;
    if !dir.is_dir() {
        bail!("{} has no checkpoint '{label}'", inst.name);
    }
    // Under the name of an unfinished one first, so that one cut off leaves no half of it.
    let gone = dir.with_file_name(format!(".partial-{label}"));
    let _ = std::fs::remove_dir_all(&gone);
    std::fs::rename(&dir, &gone)?;
    std::fs::remove_dir_all(&gone)?;
    layers::tidy(inst, layers::MERGE_AT);
    Ok(format!("deleted checkpoint {label} of {}", inst.name))
}

/// More than the slowest settle takes (Windows looking its zone up), and an end for a guest that
/// never answers: the VM's lock is held meanwhile, and stopping or deleting it needs that.
const SETTLE_LIMIT: Duration = Duration::from_secs(60);

/// What a booted or resumed guest needs from this Mac, in one SSH call (each one costs a
/// handshake and a login):
/// - the clock: a resumed guest keeps the one it had when the snapshot was taken, so HTTPS
///   fails ("certificate is not yet valid") until its own time sync catches up, ~20 s later on
///   Ubuntu;
/// - the time zone (`/etc/localtime`'s), unless the instance dir records it as applied: a
///   resume skips it, and a fresh disk clears the record;
/// - in an x86apps guest, whether this run's CPU is in TSO mode (qemu::hardware_tso), so FEX
///   stops emulating x86 memory ordering only when that's safe. Every boot, since a snapshot
///   or checkpoint may come from a run in the other mode;
/// - in a Linux guest, this computer's proxy and certificates (see `hostnet`).
///
/// Best-effort: a step that fails stops no other. The error says which did (an unknown zone is
/// ignored), or that the guest didn't answer within `limit`; asking again is harmless.
/// `untouched` (see `claim_first_boot`) says the guest's answers can be kept for other VMs.
fn settle_guest(
    inst: &Instance,
    untouched: bool,
    limit: Duration,
) -> std::result::Result<(), String> {
    let settling = Settling::new(inst, untouched);
    let ms = now_ms();
    let zone = settling.zone.as_deref();
    let cmd = match inst.os {
        Os::Macos => macos_settle(ms, zone),
        _ => windows_command(&windows_settle(
            ms,
            zone,
            settling.windows_zone.as_deref(),
            &crate::hostnet::windows_command(),
        )),
    };
    let mut ssh = Command::new("ssh");
    ssh.args(ssh_args(inst, &cmd)).stderr(Stdio::piped());
    settling.finish(inst, run_within(&mut ssh, limit), limit)
}

/// Milliseconds since 1970.
fn now_ms() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

/// The time `ms` as `date -s @...` takes it.
fn unix_time(ms: u128) -> String {
    format!("{}.{:03}", ms / 1000, ms % 1000)
}

/// What one guest is to be set to (see `settle_guest`), and what its answer is worth.
struct Settling {
    marker: PathBuf,
    zone: Option<String>,
    windows_zone: Option<String>,
    fex: Option<&'static str>,
    untouched: bool,
}

impl Settling {
    fn new(inst: &Instance, untouched: bool) -> Self {
        let marker = inst.dir.join(ZONE_MARKER);
        let zone = crate::instance::mac_timezone()
            .filter(|tz| plain_zone(tz))
            .filter(|tz| !std::fs::read_to_string(&marker).is_ok_and(|t| t == *tz));
        Self {
            marker,
            windows_zone: zone.as_deref().and_then(known_windows_zone),
            zone,
            fex: inst.image.x86_apps().then(|| x86_tso(inst)),
            untouched,
        }
    }

    /// Record what the guest answered within `limit`, and say what failed.
    fn finish(
        self,
        inst: &Instance,
        reply: Option<Output>,
        limit: Duration,
    ) -> std::result::Result<(), String> {
        let why = reply.as_ref().map_or_else(
            || format!("no answer (limit {} s)", limit.as_secs()),
            |out| plain_text(&out.stderr),
        );
        let Some(out) = reply.filter(|out| out.status.success()) else {
            let what = match self.fex {
                Some(_) => "the clock, time zone and FEX's memory model",
                None => "the clock and time zone",
            };
            return Err(format!("setting {what} failed: {why}"));
        };
        let said = String::from_utf8_lossy(&out.stdout);
        let failed: Vec<&str> = [
            (CLOCK_FAILED, "the clock"),
            (FEX_FAILED, "FEX's memory model"),
            (NETWORK_FAILED, "this computer's proxy and certificates"),
        ]
        .into_iter()
        .filter(|(failed, _)| said_lines(&said).any(|l| l == *failed))
        .map(|(_, what)| what)
        .collect();
        if let Some(zone) = self.zone {
            let name = match (inst.os, self.windows_zone) {
                (Os::Windows, Some(_)) => ZoneName::Remembered,
                (Os::Windows, None) if self.untouched => ZoneName::Trusted,
                _ => ZoneName::Ignored,
            };
            record_zone(&said, &zone, &self.marker, &windows_zone_file(), name);
        }
        if !failed.is_empty() {
            return Err(format!("setting {} failed: {why}", failed.join(" and ")));
        }
        Ok(())
    }
}

/// `ready` and `settle_guest` of a Linux guest in one SSH login (`network` is
/// `hostnet::command`), which on a busy computer takes
/// longer than all it is for. None until the guest is ready; then, whether settling it worked.
fn ready_and_settled(
    inst: &Instance,
    untouched: bool,
    limit: Duration,
    network: &str,
    booted: bool,
) -> Option<std::result::Result<(), String>> {
    let settling = Settling::new(inst, untouched);
    let script = linux_settle(
        &linux_ready(),
        settling.zone.as_deref(),
        settling.fex,
        network,
        booted.then_some(crate::hostnet::GIVEN),
    );
    let mut ssh = Command::new("ssh");
    ssh.args(ssh_args(inst, &script)).stderr(Stdio::piped());
    // The guest asks for the time only once it is ready to set it: a login can take seconds, and
    // the clock would be behind by as much.
    let (up, reply) = answer_within(&mut ssh, limit, limit, || {
        format!("{}\n", unix_time(now_ms()))
    });
    up.then(|| settling.finish(inst, reply, limit))
}

/// `settle`, and again if the guest was ready but couldn't be settled: the connection may have been
/// lost, and without the time a resumed guest's clock stays at when its snapshot was taken.
fn once_more(
    mut settle: impl FnMut() -> Option<std::result::Result<(), String>>,
) -> Option<std::result::Result<(), String>> {
    match settle() {
        Some(Err(e)) => settle().or(Some(Err(e))),
        done => done,
    }
}

/// How long a guest may take to answer whether it is ready; and a Linux one, to be settled.
const READY_LIMIT: Duration = Duration::from_secs(20);

/// `limit`, and more for an emulated guest, where PowerShell alone can take 20 s to start.
fn patient(inst: &Instance, limit: Duration) -> Duration {
    limit * crate::container::patience(inst.os)
}

/// `READY_LIMIT`, and more the longer it takes: on a computer so busy that each login needs over
/// 20 s, a guest that is ready would never be found to be.
fn login_limit(waited: Duration) -> Duration {
    (waited / 2).clamp(READY_LIMIT, 3 * READY_LIMIT)
}

/// Run `cmd`, which asks for what `answer` returns by printing `TIME_WANTED`. Whether it did within
/// `limit`, and how it ended, None if that took over `more` from then on. `cmd` closing its output
/// without asking says no at once.
fn answer_within(
    cmd: &mut Command,
    limit: Duration,
    more: Duration,
    answer: impl FnOnce() -> String,
) -> (bool, Option<Output>) {
    use std::io::{Read, Write};
    let Ok(mut child) = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).spawn() else {
        return (false, None);
    };
    let (Some(mut stdin), Some(mut stdout)) = (child.stdin.take(), child.stdout.take()) else {
        return (false, None);
    };
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        // A byte at a time, and no more than its short replies need: a guest that never ends its
        // line must not fill our memory.
        let (mut line, mut byte) = (vec![], [0]);
        while line.len() < 4096 && stdout.read(&mut byte).is_ok_and(|n| n == 1) {
            if byte[0] == b'\n' {
                let _ = tx.send(line);
                line = vec![];
            } else {
                line.push(byte[0]);
            }
        }
        // Dropping both ends the wait below.
    });
    let end = |mut child: std::process::Child| {
        let _ = child.kill();
        let _ = child.wait();
    };
    let deadline = Instant::now() + limit;
    loop {
        match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(line) if String::from_utf8_lossy(&line).trim() == TIME_WANTED => break,
            // Something the login printed.
            Ok(_) if Instant::now() < deadline => {}
            _ => {
                end(child);
                return (false, None);
            }
        }
    }
    let _ = stdin.write_all(answer().as_bytes());
    drop(stdin);
    let deadline = Instant::now() + more;
    let mut said = vec![];
    loop {
        match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(line) if said.len() < 1 << 16 => said.extend(line.into_iter().chain(*b"\n")),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            _ => {
                end(child);
                return (true, None);
            }
        }
    }
    let left = deadline.saturating_duration_since(Instant::now());
    let mut out = wait_within(child, left);
    if let Some(out) = &mut out {
        out.stdout = said;
    }
    (true, out)
}

/// The command that moves a guest's clock on by `by`, for one whose clock stands still while the
/// VM is paused. An x86_64 macOS counts the processor's own clock, which doesn't, and whether an
/// ARM64 one's stops is not known.
fn clock_advance_command(os: Os, by: Duration) -> Option<String> {
    let ms = by.as_millis();
    Some(match os {
        Os::Windows => {
            format!("Set-Date -Adjust ([TimeSpan]::FromMilliseconds({ms})) | Out-Null")
        }
        Os::Ubuntu | Os::Arch => format!(
            "sudo date -s '+{}.{:03} seconds' >/dev/null",
            ms / 1000,
            ms % 1000
        ),
        Os::Macos => return None,
    })
}

/// A guest's error text for the log: on one line, short, and with no control characters, which
/// could forge log lines or drive the user's terminal.
fn plain_text(said: &[u8]) -> String {
    let said = String::from_utf8_lossy(said);
    let words = said.split(|c: char| c.is_whitespace() || c.is_control());
    let line = words
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    line.chars().take(300).collect()
}

/// What to make of the Windows name for the zone in a settle reply.
enum ZoneName {
    /// The guest was given the remembered one. If it didn't work, forget it, so that the next
    /// guest looks it up.
    Remembered,
    /// The guest looked it up and can be believed (see `claim_first_boot`): remember it.
    Trusted,
    /// Anything else, a Linux guest's word included.
    Ignored,
}

/// Record what the settle reply `said` about applying `zone`: in the VM's `marker` if it was
/// applied, and its Windows name in `cache`, for other VMs.
fn record_zone(said: &str, zone: &str, marker: &Path, cache: &Path, name: ZoneName) {
    if said_lines(said).any(|l| l == ZONE_FAILED) {
        if matches!(name, ZoneName::Remembered) {
            let _ = std::fs::remove_file(cache);
        }
        return;
    }
    let _ = std::fs::write(marker, zone);
    if matches!(name, ZoneName::Trusted)
        && let Some(found) = said_lines(said).find_map(|l| l.strip_prefix(ZONE_NAME))
        && plain_windows_zone(found)
    {
        let _ = cache.parent().map(std::fs::create_dir_all);
        let _ = std::fs::write(cache, format!("{zone}\n{found}\n"));
    }
}

/// The time zone last applied to an instance's disk; empty when none has been yet. That it
/// exists also says the VM has been started (see `claim_first_boot`), so remove it only where
/// `base` is written anew. Never on a restore: a checkpoint's disk has been used too.
const ZONE_MARKER: &str = "tz";

/// Whether the VM in `dir`, about to start, is a fresh clone of its image that has never run: no
/// one has changed anything in it yet, so what it reports holds for every VM of the image. One
/// that has run, or was made from a checkpoint, could report anything. Records the start, so
/// it's true once per disk, even if this boot is cut short.
fn claim_first_boot(dir: &Path) -> bool {
    let marker = dir.join(ZONE_MARKER);
    let clone = std::fs::read_to_string(dir.join("base"))
        .is_ok_and(|b| matches!(b.trim(), "snapshot" | "image"));
    clone && !marker.exists() && std::fs::write(&marker, "").is_ok()
}

/// An IANA zone name that can go into a guest's shell as it is.
fn plain_zone(tz: &str) -> bool {
    !tz.is_empty()
        && tz
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'_' | b'-' | b'+'))
}

/// A Windows zone name (`Nepal Standard Time`, `UTC+12`) as a guest reported it. Guests are
/// untrusted and other guests' shells get this, so nothing else is kept.
fn plain_windows_zone(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b' ' | b'.' | b'-' | b'+' | b'(' | b')')
        })
}

/// The Mac's zone and its Windows name, as a guest last looked it up. The lookup compiles a
/// helper in the guest (~1.5 s), and every new VM needs the same answer. Only a guest on its
/// first boot is believed (see `claim_first_boot`).
fn windows_zone_file() -> PathBuf {
    crate::instance::cache_dir().join("windows-zone")
}

fn known_windows_zone(tz: &str) -> Option<String> {
    parse_windows_zone(&std::fs::read_to_string(windows_zone_file()).ok()?, tz)
}

fn parse_windows_zone(record: &str, tz: &str) -> Option<String> {
    let (iana, name) = record.trim_end().split_once('\n')?;
    (iana == tz && plain_windows_zone(name)).then(|| name.to_string())
}

/// Wrap a PowerShell command for the guest's SSH shell (Windows PowerShell 5.1), which decodes
/// the command line and its own output with the OEM code page and mangles non-ASCII text. The
/// script travels as base64 UTF-8 and runs dot-sourced, and the exit code keeps `-Command`
/// semantics: an explicit `exit N`, else 1 if the last statement failed.
pub fn windows_command(script: &str) -> String {
    use base64::Engine;
    let b64 =
        base64::engine::general_purpose::STANDARD.encode(format!("{script}\n$__agentpc_ok = $?"));
    format!(
        "[Console]::OutputEncoding = [Text.Encoding]::UTF8; \
         . ([scriptblock]::Create([Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{b64}')))); \
         if (-not $__agentpc_ok) {{ exit 1 }}"
    )
}

thread_local! {
    static PROGRESS: std::cell::RefCell<Option<tokio::sync::mpsc::UnboundedSender<String>>> =
        const { std::cell::RefCell::new(None) };
}

/// Pass this thread's `log!` lines to `tx` while `f` runs; the MCP server turns them into
/// progress notifications. Lines from threads `f` starts itself aren't forwarded.
pub fn with_progress<T>(
    tx: tokio::sync::mpsc::UnboundedSender<String>,
    f: impl FnOnce() -> T,
) -> T {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            PROGRESS.with(|p| p.borrow_mut().take());
        }
    }
    PROGRESS.with(|p| *p.borrow_mut() = Some(tx));
    let _reset = Reset;
    f()
}

pub fn progress(line: &str) {
    PROGRESS.with(|p| {
        if let Some(tx) = p.borrow().as_ref() {
            let _ = tx.send(line.to_string());
        }
    });
}

pub fn stop(inst: &Instance) -> Result<String> {
    let _lock = inst.lock()?;
    stop_forwards(inst);
    qemu::stop(inst)?;
    viewer::stop_if_idle();
    Ok(format!("{} stopped", inst.name))
}

// reset and delete discard the disk, so a clean guest shutdown would be wasted time.
pub fn reset(inst: &Instance) -> Result<String> {
    let _lock = inst.lock()?;
    if !inst.running() {
        check_may_run(inst)?;
    }
    stop_forwards(inst);
    qemu::quit(inst);
    clone_image_disk(inst)?;
    boot_locked(inst)
}

pub fn delete(inst: &Instance) -> Result<String> {
    let _lock = inst.lock()?;
    stop_forwards(inst);
    qemu::quit(inst);
    std::fs::remove_dir_all(&inst.dir)?;
    viewer::stop_if_idle();
    Ok(format!("removed {}", inst.name))
}

/// A VM's state as `list` and `list_vms` report it: `stopped` when no QEMU process is up,
/// otherwise QEMU's run state (`running`, or e.g. `paused` after an interrupted checkpoint,
/// which the next start resumes). `running` when QMP doesn't answer, as the process is up.
/// One function for the table and the JSON, so the CLI and agents never disagree.
fn vm_state(i: &Instance, running: bool) -> String {
    if !running {
        return "stopped".to_string();
    }
    qemu::status(i).map_or_else(|| "running".to_string(), |s| s.as_str().to_string())
}

/// `op` on every item, at most `at_once` at a time; `done` gets the results in the items' order,
/// each as soon as it and those before it are there.
pub fn side_by_side<T: Sync, R: Send>(
    items: &[T],
    at_once: usize,
    op: impl Fn(&T) -> R + Sync,
    mut done: impl FnMut(R),
) {
    let next = std::sync::atomic::AtomicUsize::new(0);
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::scope(|s| {
        for _ in 0..at_once.min(items.len()) {
            let (tx, next, op) = (tx.clone(), &next, &op);
            s.spawn(move || {
                loop {
                    let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let Some(item) = items.get(i) else { break };
                    let _ = tx.send((i, op(item)));
                }
            });
        }
        drop(tx);
        let mut early = std::collections::BTreeMap::new();
        let mut told = 0;
        for (i, r) in rx {
            early.insert(i, r);
            while let Some(r) = early.remove(&told) {
                done(r);
                told += 1;
            }
        }
    });
}

/// `f` for every VM, in order and side by side: a check may wait on a `ps` or QEMU's monitor, a
/// stop on the guest. At most 16 at once, since each takes a few open files, of which a Mac program
/// gets 256 by default, and a `ps` that can't start makes a VM's live owner look gone.
fn for_each_vm<V: Sync, T: Send>(vms: &[V], f: impl Fn(&V) -> T + Sync) -> Vec<T> {
    let mut all = Vec::with_capacity(vms.len());
    side_by_side(vms, 16, f, |r| all.push(r));
    all
}

/// VMs and images as JSON: `agentpc list --json` and the MCP `list_vms` tool.
pub fn list_json() -> Result<String> {
    use serde_json::json;
    let viewer = viewer::Links::new();
    let instances = for_each_vm(&Instance::list()?, |i| {
        let (memory_gb, cpus) = i.size();
        let running = i.running();
        let mut obj = json!({
            "name": i.name,
            "os": i.os,
            "image": i.image.to_string(),
            "state": vm_state(i, running),
            "slot": i.slot,
            "memory_gb": memory_gb,
            "cpus": cpus,
            "offline": i.offline(),
            "ssh_port": i.ssh_port(),
            "checkpoints": checkpoints(i),
            "owner": owner(i),
        });
        // false: the MCP server that owns it has exited, so the VM is no one's now.
        if let Some(alive) = owner_alive(i) {
            obj["owner_running"] = json!(alive);
        }
        // A stopped VM has no viewer to point at.
        if running {
            obj["viewer"] = json!(viewer.url(i));
            if i.image.x86_apps() {
                obj["x86_tso"] = json!(x86_tso(i));
            }
        }
        obj
    });
    let images: Vec<_> = Image::all()
        .into_iter()
        .map(|image| {
            let info = crate::image::read_info(&image);
            json!({
                "image": image.to_string(),
                "os": image.os,
                "version": info.as_ref().map(|i| i.version.clone()),
                // `base` matches the ImageInfo field and `agentpc image info` output.
                "base": info.as_ref().map(|i| i.base.clone()),
                "desktop_server": info.as_ref().map(|i| i.desktop_server.clone()),
                "fast_start": image.has_snapshot(),
                // Set when the image's guest setup predates this agentpc: how to refresh it.
                "outdated": crate::image::outdated(&image),
            })
        })
        .collect();
    let mut all = json!({"instances": instances, "images": images});
    if crate::container::wanted(Os::Ubuntu) {
        all["containers"] = json!(
            "this computer has no KVM. Ubuntu and Arch VMs run as containers: at full speed, but \
             they share this computer's kernel, and checkpoints save the disk only. Windows and \
             macOS VMs would run in software emulation, many times slower"
        );
    } else if crate::host::emulated() {
        all["emulated"] = json!(EMULATED);
    }
    Ok(serde_json::to_string_pretty(&all)?)
}

pub fn list_table() -> Result<String> {
    let mut s = format!(
        "{:<14} {:<22} {:<5} {:<11} {}\n",
        "NAME", "IMAGE", "SLOT", "STATE", "VIEWER"
    );
    let viewer = viewer::Links::new();
    for line in for_each_vm(&Instance::list()?, |i| {
        format!(
            "{:<14} {:<22} {:<5} {:<11} {}\n",
            i.name,
            i.image,
            i.slot,
            vm_state(i, i.running()),
            viewer.url(i)
        )
    }) {
        s += &line;
    }
    s += "\nIMAGES\n";
    s += &crate::image::list()?;
    Ok(s)
}

// --- Ownership (who created a VM through MCP) -------------------------------------------

/// Record an owner string (MCP client name + session id) on a VM, with this process's id and
/// start time (`owner.pid`), so a later server can tell whether the owner is still running.
/// "keep" marks an owner run with AGENTPC_KEEP_RUNNING=1, whose VMs outlive it on purpose.
pub fn set_owner(inst: &Instance, owner: &str) -> Result<()> {
    std::fs::write(inst.dir.join("owner"), owner)?;
    let pid = std::process::id();
    let start = crate::host::process_start(pid).unwrap_or_default();
    let keep = if keep_running() { "\nkeep" } else { "" };
    std::fs::write(
        inst.dir.join("owner.pid"),
        format!("{pid}\n{start}{keep}\n"),
    )?;
    Ok(())
}

/// Make `owner` the VM's owner, under its lock: an orphan stop or another session's exit,
/// which check the owner under the same lock, then see this one.
pub fn claim(inst: &Instance, owner: &str) -> Result<()> {
    let _lock = inst.lock()?;
    set_owner(inst, owner)
}

/// Stop a session's VM within its shutdown deadline, including lock acquisition.
/// Ownership and existence are checked only after the guard is held and remain protected
/// throughout graceful shutdown and any force-quit.
pub fn stop_if_owned(inst: &Instance, tag: &str, deadline: Instant) -> Result<bool> {
    shutdown_locked(
        &inst.lock_path(),
        deadline,
        || inst.dir.is_dir() && inst.running() && owner(inst).is_some_and(|o| o.ends_with(tag)),
        |deadline| {
            stop_forwards(inst);
            qemu::stop_until(inst, deadline)?;
            viewer::stop_if_idle();
            Ok(())
        },
    )
}

fn shutdown_locked(
    path: &Path,
    deadline: Instant,
    still_owned: impl FnOnce() -> bool,
    stop: impl FnOnce(Instant) -> Result<()>,
) -> Result<bool> {
    let Some(_guard) = crate::instance::lock_until(path, deadline)? else {
        return Ok(false);
    };
    if !still_owned() {
        return Ok(false);
    }
    stop(deadline)?;
    Ok(true)
}

/// AGENTPC_KEEP_RUNNING=1: VMs an MCP server starts outlive it.
pub fn keep_running() -> bool {
    std::env::var_os("AGENTPC_KEEP_RUNNING").is_some_and(|v| v == "1")
}

/// Whether the MCP server that owns a VM is still running. None when that isn't recorded: a
/// CLI-made VM, or one owned before agentpc recorded it.
pub fn owner_alive(inst: &Instance) -> Option<bool> {
    let s = std::fs::read_to_string(inst.dir.join("owner.pid")).ok()?;
    let mut lines = s.lines();
    let pid: u32 = lines.next()?.trim().parse().ok()?;
    let start = lines.next()?.trim();
    Some(!start.is_empty() && crate::host::process_start(pid).as_deref() == Some(start))
}

/// Whether a VM's owner asked for its VMs to outlive it (AGENTPC_KEEP_RUNNING=1).
fn owner_keeps(inst: &Instance) -> bool {
    std::fs::read_to_string(inst.dir.join("owner.pid"))
        .is_ok_and(|s| s.lines().any(|l| l.trim() == "keep"))
}

/// Stop the running VMs whose MCP server ended without stopping them (it was killed, or
/// crashed), as that server would have on a normal exit. Their owner tag stays, so
/// `list_vms` shows whose they were. Returns the names stopped.
pub fn stop_orphans() -> Vec<String> {
    let Ok(all) = Instance::list() else {
        return vec![];
    };
    let orphan = |i: &Instance| i.running() && owner_alive(i) == Some(false) && !owner_keeps(i);
    // At the same time: a guest may take a while to shut down.
    let stopped: Vec<String> = for_each_vm(&all, |inst| {
        if !orphan(inst) {
            return None;
        }
        // Again under the VM's lock: a session may have adopted it in between.
        let _lock = inst.lock().ok()?;
        if !orphan(inst) {
            return None;
        }
        stop_forwards(inst);
        qemu::stop(inst).ok().map(|_| inst.name.clone())
    })
    .into_iter()
    .flatten()
    .collect();
    if !stopped.is_empty() {
        viewer::stop_if_idle();
    }
    stopped
}

/// The owner recorded on a VM, if any (CLI-created VMs have none).
pub fn owner(inst: &Instance) -> Option<String> {
    std::fs::read_to_string(inst.dir.join("owner"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

// --- Port forwards ----------------------------------------------------------------------

fn read_forward(pid_file: &Path) -> Option<(i32, u16)> {
    let s = std::fs::read_to_string(pid_file).ok()?;
    let mut lines = s.lines();
    let pid = lines.next()?.trim().parse().ok()?;
    let guest = lines.next().unwrap_or("").trim().parse().unwrap_or(0);
    Some((pid, guest))
}

/// Whether `pid` is still the SSH tunnel for `host_port`. The pid file outlives a tunnel that
/// died with its server, and macOS hands its pid to another process sooner or later; that one
/// must not be reported as the tunnel, or sent its SIGTERM.
fn tunnel_alive(pid: i32, host_port: u16) -> bool {
    if !pid_alive(pid) {
        return false;
    }
    let Ok(cmd) = crate::host::command_line(pid) else {
        return false;
    };
    cmd.split_whitespace()
        .next()
        .is_some_and(|c| c.ends_with("ssh"))
        && cmd.contains(&format!("127.0.0.1:{host_port}:"))
}

/// Active forwards on a VM as `(host_port, protocol, guest_port, alive)`, sorted by host port.
/// A TCP forward is alive while its tunnel runs, a UDP one while the QEMU that holds it does.
pub fn list_forwards(inst: &Instance) -> Vec<(u16, Protocol, u16, bool)> {
    let mut out = Vec::new();
    let mut qemu_pid = None;
    if let Ok(entries) = std::fs::read_dir(inst.dir.join("forwards")) {
        for e in entries.flatten() {
            let p = e.path();
            let Some((protocol, host)) = forward_record_name(&p) else {
                continue;
            };
            let Some((pid, guest)) = read_forward(&p) else {
                continue;
            };
            let alive = match protocol {
                Protocol::Tcp => tunnel_alive(pid, host),
                Protocol::Udp => *qemu_pid.get_or_insert_with(|| inst.pid()) == Some(pid),
            };
            out.push((host, protocol, guest, alive));
        }
    }
    out.sort();
    out
}

/// The protocol and host port of a forward record (`<host_port>.pid` or `<host_port>.udp`).
fn forward_record_name(p: &Path) -> Option<(Protocol, u16)> {
    let protocol = match p.extension()?.to_str()? {
        "pid" => Protocol::Tcp,
        "udp" => Protocol::Udp,
        _ => return None,
    };
    Some((protocol, p.file_stem()?.to_str()?.parse().ok()?))
}

/// One line per forward, for the CLI and the MCP `list_forwards` tool.
pub fn forwards_text(inst: &Instance) -> String {
    let list = list_forwards(inst);
    if list.is_empty() {
        return format!("{}: no forwarded ports", inst.name);
    }
    list.into_iter()
        .map(|(h, protocol, g, alive)| {
            format!(
                "{} 127.0.0.1:{h} -> {}:{g}{}",
                protocol.as_str(),
                inst.name,
                if alive { "" } else { " (down)" }
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Tear down the forward on a host port: the given protocol's, or with `None` every
/// protocol's (TCP and UDP ports are separate, so both can exist).
pub fn remove_forward(
    inst: &Instance,
    host_port: u16,
    protocol: Option<Protocol>,
) -> Result<String> {
    let _lock = inst.lock()?;
    let dir = inst.dir.join("forwards");
    let mut removed = Vec::new();
    for p in [Protocol::Tcp, Protocol::Udp] {
        if protocol.is_some_and(|want| want != p) {
            continue;
        }
        let record = dir.join(format!("{host_port}.{}", p.record_ext()));
        let Some((pid, _)) = read_forward(&record) else {
            continue;
        };
        match p {
            Protocol::Tcp => {
                if tunnel_alive(pid, host_port) {
                    crate::instance::kill(pid, 15);
                }
                let _ = std::fs::remove_file(dir.join(format!("{host_port}.log")));
            }
            // Only the QEMU that added the hostfwd holds it; an older record is already dead.
            // "not found" means it's gone too, so any reply still lets the record go.
            Protocol::Udp if inst.pid() == Some(pid) => {
                qemu::Qmp::connect(inst)?.hmp(&hostfwd_remove_cmd(host_port))?;
            }
            Protocol::Udp => {}
        }
        let _ = std::fs::remove_file(&record);
        removed.push(p.as_str());
    }
    if removed.is_empty() {
        bail!(
            "{}: no {}forward on port {host_port}",
            inst.name,
            protocol
                .map(|p| format!("{} ", p.as_str()))
                .unwrap_or_default()
        );
    }
    Ok(format!(
        "removed the {} forward on 127.0.0.1:{host_port}",
        removed.join(" and ")
    ))
}

/// Tear down every forward of a VM. Call on stop/delete/reset/restore: the tunnels and
/// UDP hostfwds die with the VM anyway, but their records should not linger. UDP hostfwds
/// are left to die with QEMU, which every caller is about to stop.
pub fn stop_forwards(inst: &Instance) {
    if let Ok(entries) = std::fs::read_dir(inst.dir.join("forwards")) {
        for e in entries.flatten() {
            let p = e.path();
            if p.extension().is_some_and(|x| x == "pid")
                && let Some((pid, _)) = read_forward(&p)
                && let Some((_, host)) = forward_record_name(&p)
                && tunnel_alive(pid, host)
            {
                crate::instance::kill(pid, 15);
            }
            let _ = std::fs::remove_file(&p);
        }
    }
}

// --- VM logs ----------------------------------------------------------------------------

/// The tail of a VM's `qemu.log` or `serial.log`.
pub fn read_log(inst: &Instance, which: &str, tail: usize) -> Result<String> {
    let file = match which {
        "qemu" => "qemu.log",
        "serial" => "serial.log",
        _ => bail!("log must be 'qemu' or 'serial'"),
    };
    let path = inst.dir.join(file);
    last_lines(&path, tail, 64 * 1024).with_context(|| format!("read {}", path.display()))
}

/// The last `tail` lines of a file, read from its end in growing windows, the first of `window`
/// bytes: a serial log grows for as long as its VM runs.
fn last_lines(path: &Path, tail: usize, mut window: u64) -> std::io::Result<String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path)?;
    let size = file.metadata()?.len();
    loop {
        let from = size.saturating_sub(window);
        file.seek(SeekFrom::Start(from))?;
        let mut bytes = Vec::new();
        file.by_ref().take(size - from).read_to_end(&mut bytes)?;
        // One newline more than the lines asked for: the window may begin inside a line.
        if from == 0 || bytes.iter().filter(|b| **b == b'\n').count() > tail {
            let text = String::from_utf8_lossy(&bytes);
            let lines: Vec<&str> = text.lines().collect();
            return Ok(lines[lines.len().saturating_sub(tail)..].join("\n"));
        }
        window = window.saturating_mul(4);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folders_are_copied_under_the_name_scp_would_use() {
        for (path, name) in [
            ("/Applications/Foo.app", "Foo.app"),
            ("Foo.app/", "Foo.app"),
            ("~/My Apps/Foo.app", "Foo.app"),
            (".", ""),
            ("a/..", ""),
            ("~", ""),
            ("/", ""),
        ] {
            assert_eq!(last_component(path), name, "{path}");
        }
        let here = std::env::temp_dir();
        assert_eq!(folder_target(&here, "x"), here.join("x"));
        assert_eq!(folder_target(&here, ""), here);
        let new = here.join("agentpc-no-such-folder");
        assert_eq!(folder_target(&new, "x"), new);
    }

    #[test]
    fn a_folder_is_packed_with_what_its_links_lead_to() {
        let dir = std::env::temp_dir().join(format!("agentpc-pack-{}", std::process::id()));
        let (from, to) = (dir.join("from"), dir.join("to"));
        std::fs::create_dir_all(&from).unwrap();
        std::fs::create_dir_all(&to).unwrap();
        std::fs::write(from.join("f"), "text").unwrap();
        std::os::unix::fs::symlink("f", from.join("link")).unwrap();
        let unpack = || {
            let mut c = local_tar();
            c.arg("-xf").arg("-").arg("-C").arg(&to);
            c
        };
        pipe(pack_followed(&from), unpack()).unwrap();
        assert!(!to.join("link").is_symlink());
        assert_eq!(std::fs::read_to_string(to.join("link")).unwrap(), "text");
        // Two folders linking to each other: not one for tar, which would never end.
        std::fs::create_dir_all(from.join("a/b")).unwrap();
        std::os::unix::fs::symlink("a", from.join("again")).unwrap();
        assert!(!links_loop(&from, &[]));
        std::os::unix::fs::symlink("../..", from.join("a/b/up")).unwrap();
        assert!(links_loop(&from, &[]));
        std::fs::remove_file(from.join("a/b/up")).unwrap();
        if !crate::host::MACOS {
            // As scp does, it says so rather than leave one out.
            std::os::unix::fs::symlink("nowhere", from.join("dangling")).unwrap();
            let e = pipe(pack_followed(&from), unpack()).unwrap_err();
            assert!(e.to_string().contains("dangling"), "{e}");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// tar fills up what a file that shrinks lacks, with zeros: no copy of it.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_file_that_shrinks_while_it_is_copied_is_an_error() {
        let dir = std::env::temp_dir().join(format!("agentpc-shrink-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("d")).unwrap();
        let log = dir.join("d/log");
        // Once tar has begun with the file, and waits for its reader.
        let shrink = format!("head -c 20000; truncate -s 1000 '{}'; cat", log.display());
        let reader = || {
            let mut c = Command::new("sh");
            c.args(["-c", &shrink]);
            c
        };
        let mut send = Command::new("bash");
        send.args(["-c", &crate::guest::send(&dir.join("d").to_string_lossy())]);
        for from in [send, pack_followed(&dir.join("d"))] {
            std::fs::write(&log, vec![b'x'; 5_000_000]).unwrap();
            let e = pipe(from, reader()).unwrap_err().to_string();
            assert!(e.contains("shrank"), "{e}");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_snapshot_that_failed_is_left_alone_for_hours() {
        let note = std::env::temp_dir().join(format!("agentpc-note-{}", std::process::id()));
        let _ = std::fs::remove_file(&note);
        assert!(!failed_lately(&note));
        std::fs::write(&note, env!("CARGO_PKG_VERSION")).unwrap();
        assert!(failed_lately(&note));
        let old = std::time::SystemTime::now() - Duration::from_secs(7 * 3600);
        let file = std::fs::File::options().write(true).open(&note).unwrap();
        file.set_modified(old).unwrap();
        assert!(!failed_lately(&note));
        // Another version may manage.
        std::fs::write(&note, "0.0.1").unwrap();
        assert!(!failed_lately(&note));
        std::fs::remove_file(note).unwrap();
    }

    /// `guest::send`, run by a local bash in place of the VM's.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_copy_from_a_linux_vm_is_what_scp_makes_of_it() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let dir = std::env::temp_dir().join(format!("agentpc-receive-{}", std::process::id()));
        let (vm, here) = (dir.join("vm"), dir.join("here"));
        std::fs::create_dir_all(vm.join("d/deep/empty")).unwrap();
        std::fs::create_dir_all(&here).unwrap();
        let long = "n".repeat(200);
        let big: Vec<u8> = (0..700_000u32).map(|i| i as u8).collect();
        std::fs::write(vm.join("d/deep").join(&long), &big).unwrap();
        std::fs::write(vm.join("d/run me"), "#!").unwrap();
        std::fs::write(vm.join("d/fixed"), "f").unwrap();
        for (f, mode) in [("d/run me", 0o755), ("d/fixed", 0o444)] {
            let mode = std::fs::Permissions::from_mode(mode);
            std::fs::set_permissions(vm.join(f), mode).unwrap();
        }
        symlink("../d/fixed", vm.join("d/link")).unwrap();
        let get = |what: &str, to: &Path| {
            let mut c = Command::new("bash");
            c.args(["-c", &crate::guest::send(what)]).current_dir(&vm);
            c.env("HOME", &vm);
            receive_from(c, last_component(what), to)
        };
        // Into a folder that is there, over that copy, and under a new name.
        for (what, to, made) in [
            ("d", here.clone(), "d"),
            ("~/d/", here.clone(), "d"),
            ("~/d", here.join("new"), "new"),
        ] {
            assert!(get(what, &to).unwrap(), "{what}");
            let made = here.join(made);
            assert!(std::fs::read(made.join("deep").join(&long)).unwrap() == big);
            assert!(made.join("deep/empty").is_dir());
            assert!(!made.join("link").is_symlink());
            assert_eq!(std::fs::read_to_string(made.join("link")).unwrap(), "f");
            let mode = |f| made.join(f).metadata().unwrap().permissions().mode();
            assert_eq!(
                (mode("run me") & 0o700, mode("fixed") & 0o700),
                (0o700, 0o600)
            );
        }
        // One file, into the folder and over another file.
        for to in [here.clone(), here.join("run me")] {
            assert!(get("d/run me", &to).unwrap());
            let mode = here.join("run me").metadata().unwrap().permissions().mode();
            assert_eq!(mode & 0o700, 0o700);
        }
        assert!(get(&format!("d/deep/{long}"), &here.join("run me")).unwrap());
        assert!(std::fs::read(here.join("run me")).unwrap() == big);
        // A shorter one leaves nothing of the longer.
        assert!(get("d/fixed", &here.join("run me")).unwrap());
        assert_eq!(std::fs::read(here.join("run me")).unwrap(), b"f");
        std::fs::write(here.join("d/fixed"), "longer").unwrap();
        assert!(get("d", &here).unwrap());
        assert_eq!(std::fs::read(here.join("d/fixed")).unwrap(), b"f");
        // What only scp can explain, or find.
        for what in ["nothing", "d/*", "/dev/null"] {
            assert!(!get(what, &here).unwrap(), "{what}");
        }
        // Nor a folder that following its links never gets out of.
        std::fs::create_dir_all(vm.join("loop/a")).unwrap();
        symlink("..", vm.join("loop/a/up")).unwrap();
        assert!(!get("loop", &here).unwrap());
        // A device or a pipe is left out, and the rest copied.
        std::fs::create_dir(vm.join("units")).unwrap();
        symlink("/dev/null", vm.join("units/masked.service")).unwrap();
        let fifo = Command::new("mkfifo").arg(vm.join("units/a")).status();
        assert!(fifo.unwrap().success());
        std::fs::write(vm.join("units/real"), "unit").unwrap();
        assert!(get("units", &here).unwrap());
        assert_eq!(std::fs::read(here.join("units/real")).unwrap(), b"unit");
        assert_eq!(std::fs::read_dir(here.join("units")).unwrap().count(), 1);
        // A link that leads nowhere is an error, and no folder to copy to another.
        symlink("nowhere", vm.join("d/dangling")).unwrap();
        let e = get("d", &here).unwrap_err().to_string();
        assert!(e.contains("dangling"), "{e}");
        let e = get("d/fixed", &here.join("no/such"))
            .unwrap_err()
            .to_string();
        assert!(e.contains("no/such"), "{e}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_failed_copy_says_why_and_never_hangs() {
        let sh = |s: &str| {
            let mut c = Command::new("sh");
            c.args(["-c", s]);
            c
        };
        pipe(sh("echo hi"), sh("grep -q hi")).unwrap();
        // The receiver gives up at once, with far more to come than a pipe holds.
        let e = pipe(
            sh("head -c 10000000 /dev/zero"),
            sh("echo no room >&2; exit 1"),
        )
        .unwrap_err()
        .to_string();
        assert!(e.starts_with("copy failed: no room"), "{e}");
        let e = pipe(sh("echo unreadable >&2; exit 1"), sh("cat"))
            .unwrap_err()
            .to_string();
        assert_eq!(e, "copy failed: unreadable");
    }

    #[test]
    fn only_a_link_that_can_never_leave_its_folder_is_kept() {
        for (to, depth, inside) in [
            ("A", 1, true),
            ("Versions/Current/F", 0, true),
            ("../x", 1, true),
            ("./../../x", 2, true),
            (".", 0, true),
            ("..", 0, false),
            ("../x", 0, false),
            ("../../x", 1, false),
            ("/Users/me/.ssh", 3, false),
            // Harmless only while `a` is a folder: it can become a link.
            ("a/../x", 3, false),
        ] {
            assert_eq!(
                stays_inside(Path::new(to), depth),
                inside,
                "{to} at {depth}"
            );
        }
    }

    /// Two downloads, as a hostile VM would answer them: the links of the first must neither
    /// take the second out of the folder nor show an upload what is there.
    #[test]
    fn a_downloaded_folder_has_no_way_out() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let root = shutdown_fixture();
        let (home, vm, mac) = (root.join("home"), root.join("vm"), root.join("mac"));
        for d in [&home, &vm.join("sub"), &vm.join("F/Versions/A"), &mac] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(home.join("private"), "original").unwrap();
        std::fs::write(vm.join("F/Versions/A/F"), "code").unwrap();
        symlink("A", vm.join("F/Versions/Current")).unwrap();
        symlink(&home, vm.join("abs")).unwrap();
        symlink("../../home/private", vm.join("sub/up")).unwrap();
        symlink("../home", vm.join("dir")).unwrap();
        // One in a folder that can't be written.
        std::fs::create_dir(vm.join("fixed")).unwrap();
        symlink("/etc", vm.join("fixed/etc")).unwrap();
        let fixed =
            |mode| std::fs::set_permissions(vm.join("fixed"), PermissionsExt::from_mode(mode));
        fixed(0o555).unwrap();
        let pack = |dir: &Path| {
            let mut c = local_tar();
            c.arg("-cf").arg("-").arg("-C").arg(dir).arg(".");
            c
        };
        let is_link = |p: PathBuf| p.symlink_metadata().is_ok();
        let dest = mac.join("out");
        let apart = root.join("cache");
        // What an interrupted copy of a process that is gone left there.
        let mut gone = Command::new("true").spawn().unwrap();
        gone.wait().unwrap();
        let stale = apart.join(format!("copy-{}.0", gone.id()));
        std::fs::create_dir_all(&stale).unwrap();
        symlink(&home, stale.join("abs")).unwrap();
        // As a new folder, then into the one that is there.
        for _ in 0..2 {
            let mut out = unpack_untrusted(pack(&vm), &dest, &apart).unwrap();
            out.sort();
            let names: Vec<_> = out.iter().map(|(l, _)| l.to_str().unwrap()).collect();
            assert_eq!(names, ["abs", "dir", "fixed/etc", "sub/up"]);
            assert_eq!(out[0].1, home);
            for l in names {
                assert!(!is_link(dest.join(l)), "{l} is still there");
            }
            let current = std::fs::read_link(dest.join("F/Versions/Current")).unwrap();
            assert_eq!(current, Path::new("A"));
            let mode = dest.join("fixed").metadata().unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o555);
        }
        fixed(0o755).unwrap();
        // The VM puts a folder where its link was.
        let second = root.join("second");
        std::fs::create_dir_all(&second).unwrap();
        std::fs::write(second.join("private"), "EVIL").unwrap();
        let to = folder_target(&dest, "dir");
        assert!(
            unpack_untrusted(pack(&second), &to, &apart)
                .unwrap()
                .is_empty()
        );
        let kept = std::fs::read_to_string(home.join("private")).unwrap();
        assert_eq!(kept, "original");
        assert!(dest.join("dir/private").is_file());
        // A parent that isn't there, or a failed copy, leaves nothing behind.
        assert!(unpack_untrusted(pack(&vm), &mac.join("no/such"), &apart).is_err());
        assert!(unpack_untrusted(pack(&mac.join("nothing")), &mac.join("new"), &apart).is_err());
        // Nor does it touch a file of the folder's name.
        let file = dest.join("dir/private");
        assert!(unpack_untrusted(pack(&second), &file, &apart).is_err());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "EVIL");
        assert_eq!(std::fs::read_dir(&apart).unwrap().count(), 0);
        let left: Vec<_> = std::fs::read_dir(&mac).unwrap().flatten().collect();
        assert_eq!(left.len(), 1, "{left:?}");
        let _ = std::fs::set_permissions(dest.join("fixed"), PermissionsExt::from_mode(0o755));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn links_left_out_of_a_download_are_named() {
        assert_eq!(left_out_text(&[]), "");
        let link = |n: usize| (PathBuf::from(format!("l{n}")), PathBuf::from("/x\u{1b}"));
        let t = left_out_text(&[link(0)]);
        assert!(
            t.contains("left out 1 ") && t.ends_with(r#""l0" -> "/x\u{1b}""#),
            "{t}"
        );
        let t = left_out_text(&(0..12).map(link).collect::<Vec<_>>());
        assert!(t.contains("left out 12 ") && t.ends_with(r#", ..."#), "{t}");
        assert!(!t.contains("l10"), "{t}");
    }

    #[test]
    fn a_failed_look_at_a_folder_is_not_a_file() {
        let exit = |code: i32| {
            let script = format!("echo dropped >&2; exit {code}");
            Command::new("sh").args(["-c", &script]).output().unwrap()
        };
        assert!(is_guest_folder(exit(0)).unwrap());
        assert!(!is_guest_folder(exit(1)).unwrap());
        let e = is_guest_folder(exit(255)).unwrap_err().to_string();
        assert_eq!(e, "copy failed: dropped");
    }

    #[test]
    fn a_macos_guest_gets_its_own_flush_and_tunnel_host() {
        assert_eq!(flush_command(Os::Macos), crate::guest::MACOS_FLUSH);
        assert_eq!(tunnel_host(Os::Macos), "localhost");
        for os in [Os::Ubuntu, Os::Arch, Os::Windows] {
            assert_eq!(tunnel_host(os), "127.0.0.1");
        }
    }

    #[test]
    fn several_vms_are_worked_on_at_once_and_told_in_order() {
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        let (now, most) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let items: Vec<u64> = (0..9).collect();
        let mut got = vec![];
        super::side_by_side(
            &items,
            3,
            |i| {
                most.fetch_max(now.fetch_add(1, SeqCst) + 1, SeqCst);
                // The first of each three takes longest.
                std::thread::sleep(std::time::Duration::from_millis(60 - 20 * (i % 3)));
                now.fetch_sub(1, SeqCst);
                *i
            },
            |r| got.push(r),
        );
        assert_eq!(got, items);
        assert_eq!(most.load(SeqCst), 3);
        super::side_by_side(&[] as &[u8], 3, |_| (), |()| panic!("nothing to do"));
    }

    #[test]
    fn vms_are_checked_side_by_side_in_order_and_never_too_many_at_once() {
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        let (now, most) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let vms: Vec<usize> = (0..50).collect();
        let got = for_each_vm(&vms, |v| {
            most.fetch_max(now.fetch_add(1, SeqCst) + 1, SeqCst);
            std::thread::sleep(Duration::from_millis(20));
            now.fetch_sub(1, SeqCst);
            *v
        });
        assert_eq!(got, vms);
        assert!((2..=16).contains(&most.into_inner()));
    }

    #[test]
    fn a_cold_guest_is_asked_only_once_its_ssh_server_greets() {
        let (mut greets, mut asked) = (0, 0);
        let long = Duration::from_secs(20);
        let got = poll_ready(
            long,
            false,
            1,
            |limit| {
                assert!(limit >= Duration::from_secs(1), "{limit:?}");
                greets += 1;
                greets == 3
            },
            || {
                asked += 1;
                Ok(asked == 2)
            },
            || true,
        );
        assert_eq!(got.unwrap(), Waited::Ready);
        assert_eq!((greets, asked), (3, 2), "one greeting is enough");
    }

    #[test]
    fn a_warm_guest_is_asked_at_once_and_treated_as_cold_if_it_does_not_answer() {
        let long = Duration::from_secs(20);
        let got = poll_ready(
            long,
            true,
            1,
            |_| panic!("a resumed guest needs no greeting"),
            || Ok(true),
            || true,
        );
        assert_eq!(got.unwrap(), Waited::Ready);
        let (mut greets, mut asked) = (0, 0);
        let got = poll_ready(
            long,
            true,
            1,
            |_| {
                greets += 1;
                greets == 2
            },
            || {
                asked += 1;
                Ok(asked == 2)
            },
            || true,
        );
        assert_eq!(got.unwrap(), Waited::Ready);
        assert_eq!((greets, asked), (2, 2));
    }

    #[test]
    fn a_login_gets_longer_on_a_computer_that_is_slow_to_make_one() {
        let limit = |s| login_limit(Duration::from_secs(s)).as_secs();
        assert_eq!([0, 20, 60, 100, 170].map(limit), [20, 20, 30, 50, 60]);
    }

    #[test]
    fn waiting_for_a_guest_ends_with_its_qemu_its_timeout_or_its_error() {
        let long = Duration::from_secs(20);
        let exited = poll_ready(long, false, 1, |_| false, || Ok(true), || false);
        assert_eq!(exited.unwrap(), Waited::Exited);
        let late = poll_ready(Duration::ZERO, false, 1, |_| false, || Ok(true), || true);
        assert_eq!(late.unwrap(), Waited::TimedOut);
        assert!(poll_ready(long, true, 1, |_| true, || bail!("setup failed"), || true).is_err());
    }

    #[test]
    fn a_log_tail_is_the_same_however_little_is_read_at_first() {
        let path = std::env::temp_dir().join(format!("agentpc-tail-{}", std::process::id()));
        for text in [
            "",
            "\n",
            "one",
            "one\n",
            "a\n\nb\r\n\u{e9}t\u{e9}\nlast",
            "a\n\nb\nlong line\n\n",
        ] {
            std::fs::write(&path, text).unwrap();
            let lines: Vec<&str> = text.lines().collect();
            for tail in 0..8 {
                let want = lines[lines.len().saturating_sub(tail)..].join("\n");
                for window in 1..20 {
                    let got = last_lines(&path, tail, window).unwrap();
                    assert_eq!(got, want, "{text:?}, {tail} lines, {window} bytes");
                }
            }
        }
        // A guest's serial port can say anything.
        std::fs::write(&path, b"ok\n\xff\n").unwrap();
        assert_eq!(last_lines(&path, 1, 64).unwrap(), "\u{fffd}");
        std::fs::remove_file(&path).unwrap();
        assert!(last_lines(&path, 1, 64).is_err());
    }

    #[test]
    fn readiness_checks_slow_down_as_the_wait_grows() {
        let pause = |s| ready_pause(Duration::from_secs(s), 1);
        assert_eq!(pause(0), Duration::from_millis(100));
        assert_eq!(pause(10), Duration::from_millis(250));
        assert_eq!(pause(2700), Duration::from_secs(2));
        assert_eq!(
            ready_pause(Duration::from_secs(400), 8),
            Duration::from_secs(10)
        );
    }

    #[test]
    fn a_guest_slow_to_greet_gets_as_long_as_ssh_would_give_it() {
        let limit = |s| greet_limit(Duration::from_secs(s));
        assert_eq!(limit(0), Duration::from_secs(1));
        assert_eq!(limit(30), Duration::from_secs(3));
        let connect = SSH_OPTS
            .iter()
            .find_map(|o| o.strip_prefix("ConnectTimeout="))
            .unwrap();
        assert_eq!(limit(120), Duration::from_secs(connect.parse().unwrap()));
        // Well within the shortest boot timeout.
        assert_eq!(limit(Os::Ubuntu.boot_timeout() / 3), limit(120));
    }

    /// `answer_within`, with bash as the guest.
    fn asked(script: &str, limit: u64, more: u64) -> (bool, Option<String>, Duration) {
        let start = std::time::Instant::now();
        let mut bash = std::process::Command::new("bash");
        bash.args(["-c", script])
            .stderr(std::process::Stdio::piped());
        let ms = Duration::from_millis;
        let (up, out) = super::answer_within(&mut bash, ms(limit), ms(more), || "now\n".into());
        let said = out.map(|o| String::from_utf8_lossy(&o.stdout).into_owned());
        (up, said, start.elapsed())
    }

    #[test]
    fn a_ready_guest_gets_the_time_when_it_asks_and_no_earlier() {
        let script = |ready: &str| {
            crate::guest::linux_settle(ready, None, None, "true", None)
                .replace("sudo date -s", "echo date")
                .replace(">/dev/null", "")
        };
        // What the login prints first is not the question.
        let (up, said, _) = asked(&format!("echo hello; {}", script("true")), 9_000, 9_000);
        assert_eq!((up, said.as_deref()), (true, Some("date @now\n")));
        let (up, said, _) = asked(&script("false"), 9_000, 9_000);
        assert_eq!((up, said), (false, None));
        // No answer: the login ended, or hangs.
        assert!(!asked("exit 255", 9_000, 9_000).0);
        let (up, _, took) = asked("sleep 30", 200, 9_000);
        assert!(!up && took < Duration::from_secs(8), "{took:?}");
        // Asked, then hung, or never stopped talking.
        for then in ["exec sleep 30", "while :; do echo x; done", "exec yes >&2"] {
            let script = format!("echo '{}'; {then}", crate::guest::TIME_WANTED);
            let (up, said, took) = asked(&script, 9_000, 400);
            assert_eq!((up, said), (true, None), "{then}");
            assert!(took < Duration::from_secs(8), "{then}: {took:?}");
        }
        // One endless line.
        let (up, ..) = asked("exec tr '\\0' x </dev/zero", 9_000, 9_000);
        assert!(!up);
    }

    #[test]
    fn a_guest_lost_while_it_is_settled_is_asked_once_more() {
        let lost = || Some(Err("lost".to_string()));
        for (answers, asked, end) in [
            (vec![Some(Ok(()))], 1, Some(Ok(()))),
            (vec![None], 1, None),
            (vec![lost(), Some(Ok(()))], 2, Some(Ok(()))),
            (
                vec![lost(), Some(Err("again".into()))],
                2,
                Some(Err("again".into())),
            ),
            // Not ready any more: it was, so the wait is over.
            (vec![lost(), None], 2, lost()),
        ] {
            let (mut n, mut answers) = (0, answers.into_iter());
            let got = super::once_more(|| {
                n += 1;
                answers.next().unwrap()
            });
            assert_eq!((got, n), (end, asked));
        }
    }

    #[test]
    fn a_command_that_hangs_or_never_stops_talking_is_ended_at_its_limit() {
        let sh = |script: &str, limit| {
            run_within(
                Command::new("sh")
                    .args(["-c", script])
                    .stderr(Stdio::piped()),
                limit,
            )
        };
        let out = sh("echo hi; echo why >&2; exit 3", Duration::from_secs(20)).unwrap();
        assert_eq!(
            (&out.stdout[..], &out.stderr[..]),
            (&b"hi\n"[..], &b"why\n"[..])
        );
        assert_eq!(out.status.code(), Some(3));
        let start = Instant::now();
        for script in ["exec sleep 60", "while :; do echo flood; done"] {
            assert!(sh(script, Duration::from_millis(300)).is_none(), "{script}");
        }
        assert!(start.elapsed() < Duration::from_secs(20));
    }

    #[test]
    fn a_zone_name_reaches_other_vms_only_from_an_untouched_guest() {
        let dir = std::env::temp_dir().join(format!("agentpc-zone-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (marker, cache) = (dir.join("tz"), dir.join("cache/windows-zone"));
        let read = |p: &Path| std::fs::read_to_string(p).ok();
        let said = format!("{ZONE_NAME}Nepal Standard Time\r\n");
        let zone = "Asia/Kathmandu";

        record_zone(&said, zone, &marker, &cache, ZoneName::Ignored);
        assert_eq!(read(&marker).as_deref(), Some(zone), "applied all the same");
        assert_eq!(read(&cache), None, "a used guest is not believed");
        record_zone(&said, zone, &marker, &cache, ZoneName::Trusted);
        let kept = parse_windows_zone(&read(&cache).unwrap(), zone);
        assert_eq!(kept.as_deref(), Some("Nepal Standard Time"));

        // Failed: not recorded as applied, and a kept name that didn't work is forgotten.
        std::fs::write(&marker, "").unwrap();
        record_zone(ZONE_FAILED, zone, &marker, &cache, ZoneName::Trusted);
        assert!(cache.exists());
        record_zone(ZONE_FAILED, zone, &marker, &cache, ZoneName::Remembered);
        assert_eq!(read(&marker).as_deref(), Some(""));
        assert!(!cache.exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn only_a_clone_that_never_ran_is_on_its_first_boot() {
        let dir = std::env::temp_dir().join(format!("agentpc-first-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert!(!claim_first_boot(&dir), "nothing says what its disk is");
        std::fs::write(dir.join("base"), "checkpoint").unwrap();
        assert!(!claim_first_boot(&dir), "a checkpoint's disk has been used");
        for base in ["snapshot", "image"] {
            std::fs::write(dir.join("base"), base).unwrap();
            let _ = std::fs::remove_file(dir.join(ZONE_MARKER));
            assert!(claim_first_boot(&dir), "{base}");
            // Even though no zone was applied, as when that boot failed.
            assert!(!claim_first_boot(&dir), "{base}: started before");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn only_an_ssh_banner_counts_as_a_greeting() {
        use std::io::Write;
        let serve = |says: &'static [u8]| {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = l.local_addr().unwrap().port();
            let t = std::thread::spawn(move || {
                let (mut s, _) = l.accept().unwrap();
                s.write_all(says).unwrap();
                // Hold it open, as QEMU does for a guest that hasn't answered.
                let _ = std::io::Read::read(&mut s, &mut [0]);
            });
            (port, t)
        };
        // Only the silent one has to sit its limit out.
        let (long, short) = (Duration::from_secs(4), Duration::from_millis(200));
        for (says, limit, want) in [
            (&b"SSH-2.0-OpenSSH_9.6\r\n"[..], long, true),
            (b"HTTP/1.1 400\r\n", long, false),
            (b"", short, false),
        ] {
            let (port, t) = serve(says);
            let start = Instant::now();
            assert_eq!(ssh_greets(port, limit), want, "{says:?}");
            assert!(start.elapsed() < Duration::from_secs(5));
            t.join().unwrap();
            assert!(!ssh_greets(port, limit), "nothing listens any more");
        }
    }

    #[test]
    fn a_macos_vm_smaller_than_apple_allows_is_refused_up_front() {
        for (memory, cpus) in [(Some(2), None), (Some(3), Some(4)), (None, Some(1))] {
            let e = precheck(&"macos".parse().unwrap(), None, memory, cpus).unwrap_err();
            assert!(e.to_string().contains("at least 4 GB"), "{e}");
        }
    }

    #[test]
    fn memory_short_of_a_whole_gb_counts_as_it() {
        assert_eq!(whole_gb(8 << 30), 8);
        assert_eq!(whole_gb(8_160_000 * 1024), 8);
    }

    #[test]
    fn a_guests_error_text_cannot_forge_log_lines_or_drive_the_terminal() {
        assert_eq!(
            plain_text(b" date: no\r\n  permission\n"),
            "date: no permission"
        );
        let hostile = plain_text(b"\x1b]0;x\x07\x1b[2J\nvm: ready\xc2\x9b1m");
        assert!(!hostile.contains(char::is_control), "{hostile:?}");
        assert_eq!(plain_text(&[b'x'; 5000]).len(), 300);
    }

    #[test]
    fn a_remembered_windows_zone_is_for_this_zone_and_plain_text() {
        let rec = "Asia/Kathmandu\nNepal Standard Time\n";
        assert_eq!(
            parse_windows_zone(rec, "Asia/Kathmandu").as_deref(),
            Some("Nepal Standard Time")
        );
        assert_eq!(parse_windows_zone(rec, "Europe/Paris"), None);
        // A guest reports the name, and other guests' PowerShell gets it.
        for bad in ["", "a'b", "x'; Remove-Item C:\\ #", "a\nb", "$(whoami)"] {
            assert!(!plain_windows_zone(bad), "{bad:?}");
            assert_eq!(parse_windows_zone(&format!("UTC\n{bad}\n"), "UTC"), None);
        }
        assert!(plain_zone("America/Argentina/Buenos_Aires") && plain_zone("Etc/GMT+5"));
        assert!(!plain_zone("UTC; reboot") && !plain_zone(""));
    }

    #[test]
    fn checkpoint_flushes_only_a_running_guest_and_never_fails_on_it() {
        let mut called = false;
        assert_eq!(
            flush_step(false, || {
                called = true;
                Ok(())
            }),
            Flush::Stopped
        );
        assert!(!called, "a stopped VM is not touched");
        assert_eq!(flush_step(true, || Ok(())), Flush::Flushed);
        assert_eq!(
            flush_step(true, || Err(anyhow::anyhow!(
                "the guest did not finish within 10 s"
            ))),
            Flush::NotFlushed("the guest did not finish within 10 s".into())
        );
    }

    #[test]
    fn a_checkpoint_that_was_not_flushed_says_so() {
        assert_eq!(
            checkpoint_saved_text("v1", "vm", true, &Flush::Flushed),
            "checkpoint v1 of vm saved (disk and memory)"
        );
        assert_eq!(
            checkpoint_saved_text("v1", "vm", false, &Flush::Stopped),
            "checkpoint v1 of vm saved (disk)"
        );
        let t = checkpoint_saved_text("v1", "vm", true, &Flush::NotFlushed("timed out".into()));
        assert!(
            t.starts_with("checkpoint v1 of vm saved (disk and memory); not flushed: timed out"),
            "{t}"
        );
    }

    /// A running VM whose memory couldn't be saved: restoring boots it, which the reply says.
    #[test]
    fn a_checkpoint_without_memory_says_so() {
        let t = checkpoint_saved_text("v1", "vm", false, &Flush::Flushed);
        assert!(t.contains("disk only") && t.contains("boots"), "{t}");
        let t = checkpoint_saved_text("v1", "vm", false, &Flush::NotFlushed("no".into()));
        assert!(t.contains("not flushed: no"), "{t}");
        assert!(!t.contains("resumes the saved memory"), "{t}");
    }

    #[test]
    fn macos_vms_warn_of_a_shared_identity_and_an_open_screen() {
        let image: Image = "macos-26".parse().unwrap();
        let inst = Instance {
            name: "b".into(),
            os: image.os,
            image,
            slot: 1,
            dir: "/h/b".into(),
        };
        assert_eq!(macos_notes_text(&[], None, &inst), "");
        let t = macos_notes_text(&["a".into()], None, &inst);
        assert!(t.contains("note: a runs with the same machine"), "{t}");
        let t = macos_notes_text(&[], Some("192.168.1.5".parse().unwrap()), &inst);
        let open = format!("192.168.1.5:{}", inst.vnc_port());
        assert!(t.contains(&open), "{t}");
    }

    #[test]
    fn a_restarted_network_gets_this_runs_udp_forwards_again() {
        let dir = shutdown_fixture();
        let image: Image = "macos-26".parse().unwrap();
        let inst = Instance {
            name: "m".into(),
            os: image.os,
            image,
            slot: 1,
            dir: dir.clone(),
        };
        // Stands for the VM's helper: a process that names its folder as the helper does.
        let mut vm = Command::new("sh")
            .args(["-c", "read _", "agentpc-vz-1", "__vz-run"])
            .arg(format!("{}/", dir.display()))
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let pid = vm.id();
        // Linux shows a process that has just started without its command line for a moment.
        let deadline = Instant::now() + Duration::from_secs(10);
        while !crate::host::command_line(pid as i32).is_ok_and(|c| c.contains("__vz-run")) {
            assert!(Instant::now() < deadline, "the stand-in did not start");
            std::thread::sleep(Duration::from_millis(5));
        }
        std::fs::write(inst.pid_file(), pid.to_string()).unwrap();
        let forwards = dir.join("forwards");
        std::fs::create_dir_all(&forwards).unwrap();
        for (port, run) in [(5000, pid), (5001, pid), (5002, pid), (5003, 1)] {
            let record = forwards.join(format!("{port}.udp"));
            std::fs::write(record, format!("{run}\n53\n")).unwrap();
        }
        let asked = std::cell::RefCell::new(Vec::new());
        add_udp_forwards_again(&inst, |c| {
            asked.borrow_mut().push(c.to_string());
            if c.contains("5001") {
                Ok("could not set up host forwarding rule".into())
            } else if c.contains("5002") {
                bail!("no monitor")
            } else {
                Ok(String::new())
            }
        });
        let _ = vm.kill();
        let _ = vm.wait();
        // 5003 is of an earlier run of the VM. The refused ones are no longer listed.
        let want: Vec<String> = (5000..5003).map(|p| hostfwd_add_cmd(p, 53)).collect();
        assert_eq!(asked.into_inner(), want);
        let kept = |p: u16| forwards.join(format!("{p}.udp")).exists();
        assert!(kept(5000) && !kept(5001) && !kept(5002));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_memory_that_could_not_be_used_is_told() {
        let image: Image = "macos-26".parse().unwrap();
        let inst = Instance {
            name: "m".into(),
            os: image.os,
            image,
            slot: 1,
            dir: "/h/m".into(),
        };
        let why = anyhow::anyhow!("of another macOS").context("restore the VM's memory");
        let t = resume_failed_text(&why, true, &inst);
        assert!(t.contains("image snapshot macos-26"), "{t}");
        assert!(t.contains("memory: of another macOS"), "{t}");
        let t = resume_failed_text(&why, false, &inst);
        assert!(
            t.contains("checkpoint's memory") && t.contains("is gone"),
            "{t}"
        );
        assert!(!t.contains("image snapshot"), "{t}");
    }

    #[test]
    fn a_pause_moves_the_guests_own_clock_on() {
        let by = |os| clock_advance_command(os, Duration::from_millis(62_050)).unwrap_or_default();
        assert_eq!(by(Os::Ubuntu), "sudo date -s '+62.050 seconds' >/dev/null");
        assert!(by(Os::Windows).contains("-Adjust ([TimeSpan]::FromMilliseconds(62050))"));
        assert_eq!(by(Os::Macos), "");
    }

    #[test]
    fn the_flush_command_matches_the_guest() {
        assert_eq!(flush_command(Os::Ubuntu), "sync");
        assert_eq!(flush_command(Os::Arch), "sync");
        assert_eq!(
            flush_command(Os::Windows),
            windows_command(crate::guest::WINDOWS_FLUSH)
        );
        assert_eq!(FLUSH_LIMIT, Duration::from_secs(10));
    }

    /// A fresh directory under the system temp dir. The counter keeps roots apart within a
    /// process (the clock alone ticks once per microsecond on macOS, so parallel tests collided);
    /// the time keeps them apart across runs that reuse a pid.
    fn shutdown_fixture() -> PathBuf {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "agentpc-shutdown-test-{}-{unique}-{n}",
            std::process::id()
        ));
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    /// Parallel tests each get their own root, even ones that start in the same clock tick.
    #[test]
    fn fixture_roots_are_unique_within_a_process() {
        let start = std::sync::Arc::new(std::sync::Barrier::new(16));
        let roots: Vec<PathBuf> = (0..16)
            .map(|_| {
                let start = start.clone();
                std::thread::spawn(move || {
                    start.wait();
                    shutdown_fixture()
                })
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|t| t.join().unwrap())
            .collect();
        let distinct: std::collections::HashSet<&PathBuf> = roots.iter().collect();
        for r in &roots {
            let _ = std::fs::remove_dir_all(r);
        }
        assert_eq!(distinct.len(), roots.len(), "fixture roots collide");
    }

    #[test]
    fn shutdown_retains_guard_through_owner_check_and_force_work() {
        let root = shutdown_fixture();
        let path = root.join("vm.lock");
        assert!(
            shutdown_locked(
                &path,
                Instant::now() + Duration::from_secs(1),
                || {
                    assert!(crate::instance::try_lock(&path).is_none());
                    true
                },
                |_| {
                    assert!(crate::instance::try_lock(&path).is_none());
                    Ok(())
                },
            )
            .unwrap()
        );
        assert!(crate::instance::freed(&path));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn shutdown_rechecks_owner_after_waiting_and_skips_a_deleted_instance() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };
        let root = shutdown_fixture();
        let path = root.join("vm.lock");
        let guard = crate::instance::lock(&path, None).unwrap();
        let owned = Arc::new(AtomicBool::new(true));
        let stop_called = Arc::new(AtomicBool::new(false));
        let worker_path = path.clone();
        let worker_owned = owned.clone();
        let worker_stop = stop_called.clone();
        let worker = std::thread::spawn(move || {
            shutdown_locked(
                &worker_path,
                Instant::now() + Duration::from_secs(1),
                || worker_owned.load(Ordering::SeqCst),
                |_| {
                    worker_stop.store(true, Ordering::SeqCst);
                    Ok(())
                },
            )
        });
        owned.store(false, Ordering::SeqCst);
        drop(guard);
        assert!(!worker.join().unwrap().unwrap());
        assert!(!stop_called.load(Ordering::SeqCst));
        assert!(
            !shutdown_locked(
                &path,
                Instant::now() + Duration::from_secs(1),
                || false,
                |_| panic!("deleted VM must not be stopped")
            )
            .unwrap()
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn shutdown_deadline_includes_time_waiting_for_another_operation() {
        let root = shutdown_fixture();
        let path = root.join("vm.lock");
        let guard = crate::instance::lock(&path, None).unwrap();
        let start = Instant::now();
        assert!(
            !shutdown_locked(
                &path,
                start + Duration::from_millis(30),
                || panic!("must not check without guard"),
                |_| panic!("must not stop without guard")
            )
            .unwrap()
        );
        assert!(start.elapsed() < Duration::from_secs(1));
        drop(guard);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn udp_hostfwd_commands() {
        assert_eq!(
            hostfwd_add_cmd(5000, 53),
            "hostfwd_add net0 udp:127.0.0.1:5000-:53"
        );
        assert_eq!(
            hostfwd_remove_cmd(5000),
            "hostfwd_remove net0 udp:127.0.0.1:5000"
        );
    }

    #[test]
    fn forward_record_names() {
        let p = |s: &str| forward_record_name(Path::new(s));
        assert_eq!(p("/x/forwards/8080.pid"), Some((Protocol::Tcp, 8080)));
        assert_eq!(p("/x/forwards/5000.udp"), Some((Protocol::Udp, 5000)));
        assert_eq!(p("/x/forwards/8080.log"), None);
        assert_eq!(p("/x/forwards/nope.udp"), None);
        assert_eq!(p("/x/forwards/70000.udp"), None);
    }

    #[test]
    fn reads_forward_records() {
        let dir = std::env::temp_dir().join(format!("agentpc-fwd-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let rec = dir.join("5000.udp");
        std::fs::write(&rec, "4242\n53\n").unwrap();
        assert_eq!(read_forward(&rec), Some((4242, 53)));
        std::fs::write(&rec, "garbage\n").unwrap();
        assert_eq!(read_forward(&rec), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn checks_instance_names() {
        for ok in ["ubuntu-1", "my.vm_2", "A", &"x".repeat(64)] {
            assert!(check_name(ok).is_ok(), "{ok}");
        }
        for bad in [
            "",
            "_build-ubuntu",
            ".hidden",
            "a/b",
            "..",
            "has space",
            "semi;colon",
            "ünïcode",
            &"x".repeat(65),
        ] {
            assert!(check_name(bad).is_err(), "{bad}");
        }
    }

    /// A qcow2 header (version 3) recording `backing` as its backing file, as qemu-img writes it.
    fn fake_qcow2(path: &Path, backing: Option<&str>) {
        let mut h = vec![0u8; 512];
        h[0..4].copy_from_slice(b"QFI\xfb");
        h[4..8].copy_from_slice(&3u32.to_be_bytes());
        if let Some(b) = backing {
            h[8..16].copy_from_slice(&512u64.to_be_bytes());
            h[16..20].copy_from_slice(&(b.len() as u32).to_be_bytes());
            h.extend_from_slice(b.as_bytes());
        }
        std::fs::write(path, h).unwrap();
    }

    /// `<root>/images/ubuntu-24.04.qcow2`, source VM `src` with checkpoint `clean` (a disk backed
    /// by `../../images/ubuntu-24.04.qcow2` and read-only vars, as image files are) and a new,
    /// empty instance `new`, laid out as under $AGENTPC_HOME. Returns (root, source, new, cp).
    fn checkpoint_fixture() -> (PathBuf, Instance, Instance, PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        let root = shutdown_fixture();
        std::fs::create_dir_all(root.join("images")).unwrap();
        std::fs::write(root.join("images/ubuntu-24.04.qcow2"), b"base").unwrap();
        let cp = root.join("instances/src/checkpoints/clean");
        std::fs::create_dir_all(&cp).unwrap();
        fake_qcow2(
            &cp.join("disk.qcow2"),
            Some("../../images/ubuntu-24.04.qcow2"),
        );
        std::fs::write(cp.join("vars.fd"), b"vars").unwrap();
        std::fs::set_permissions(cp.join("vars.fd"), std::fs::Permissions::from_mode(0o444))
            .unwrap();
        let image: Image = "ubuntu".parse().unwrap();
        let at = |name: &str, slot| Instance {
            name: name.into(),
            os: Os::Ubuntu,
            image: image.clone(),
            slot,
            dir: root.join("instances").join(name),
        };
        let (source, new) = (at("src", 8), at("new", 9));
        std::fs::create_dir_all(&new.dir).unwrap();
        (root, source, new, cp)
    }

    #[test]
    fn checkpoint_refs_are_a_vm_and_a_label() {
        let r = CheckpointRef::parse("my.vm_2/v1.2").unwrap();
        assert_eq!((r.vm.as_str(), r.label.as_str()), ("my.vm_2", "v1.2"));
        assert_eq!(r.to_string(), "my.vm_2/v1.2");
        for bad in [
            "",
            "src",
            "src/",
            "/clean",
            "a/b/c",
            "_build/clean",
            ".hidden/clean",
            "src/.partial-x",
            "src/has space",
            "../x/clean",
            &format!("{}/clean", "x".repeat(65)),
        ] {
            let e = CheckpointRef::parse(bad).unwrap_err();
            assert!(
                format!("{e:#}").starts_with("invalid_checkpoint_ref"),
                "{bad}: {e:#}"
            );
        }
    }

    #[test]
    fn labels_follow_the_checkpoint_rules() {
        for ok in ["clean", "deps-installed", "v1.2", "a_b"] {
            assert!(check_label(ok).is_ok(), "{ok}");
        }
        for bad in ["", ".x", "a/b", "a b", "ü"] {
            assert!(check_label(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_source_checkpoint_and_image_are_checked_before_any_work() {
        let (root, source, _new, cp) = checkpoint_fixture();
        assert_eq!(validate_source(&source, "clean", None).unwrap(), cp);
        assert_eq!(
            validate_source(&source, "clean", Some("ubuntu")).unwrap(),
            cp
        );
        assert_eq!(
            validate_source(&source, "clean", Some("ubuntu-24.04")).unwrap(),
            cp
        );
        let e = format!(
            "{:#}",
            validate_source(&source, "absent", None).unwrap_err()
        );
        assert!(
            e.starts_with("no_such_checkpoint") && e.contains("clean"),
            "{e}"
        );
        // A disk without its vars is no checkpoint to copy.
        let half = source.dir.join("checkpoints/half");
        std::fs::create_dir_all(&half).unwrap();
        fake_qcow2(&half.join("disk.qcow2"), None);
        let e = format!("{:#}", validate_source(&source, "half", None).unwrap_err());
        assert!(e.starts_with("no_such_checkpoint"), "{e}");
        assert!(
            e.contains("it has: clean)"),
            "only complete checkpoints are offered: {e}"
        );
        for other in ["ubuntu-22.04", "windows-11-24h2", "arch", "nonsense!!"] {
            let e = format!(
                "{:#}",
                validate_source(&source, "clean", Some(other)).unwrap_err()
            );
            assert!(e.starts_with("image_mismatch"), "{other}: {e}");
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn clones_a_checkpoint_into_a_new_instance_that_boots_cold() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let (root, _source, new, cp) = checkpoint_fixture();
        // Left by nothing in practice; a cold boot must not find them.
        std::fs::write(new.resume_marker(), "").unwrap();
        std::fs::write(new.dir.join("tz"), "Europe/Berlin").unwrap();
        clone_checkpoint_files(&cp, &new, false).unwrap();
        assert_eq!(
            std::fs::read(new.disk()).unwrap(),
            std::fs::read(cp.join("disk.qcow2")).unwrap()
        );
        assert_eq!(std::fs::read(new.vars()).unwrap(), b"vars");
        for f in [new.disk(), new.vars()] {
            let mode = std::fs::metadata(&f).unwrap().permissions().mode();
            assert!(mode & 0o200 != 0, "{} writable", f.display());
        }
        assert_ne!(
            std::fs::metadata(new.disk()).unwrap().ino(),
            std::fs::metadata(cp.join("disk.qcow2")).unwrap().ino(),
            "a copy, not the checkpoint's own file"
        );
        assert!(!new.resume_marker().exists());
        assert!(!new.dir.join("tz").exists());
        assert_eq!(
            std::fs::read_to_string(new.dir.join("base")).unwrap(),
            "checkpoint"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    /// Cut off at any moment, there is a whole checkpoint of that name.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_checkpoint_is_replaced_in_one_step() {
        let dir = std::env::temp_dir().join(format!("agentpc-swap-{}", std::process::id()));
        let [at, new, old] = ["a", ".partial-a", ".partial-.a"].map(|n| dir.join(n));
        std::fs::create_dir_all(&at).unwrap();
        std::thread::scope(|s| {
            let replacing = s.spawn(|| {
                for i in 0..2000 {
                    std::fs::create_dir(&new).unwrap();
                    std::fs::write(new.join("n"), i.to_string()).unwrap();
                    replace_dir(&at, &new, &old).unwrap();
                    let now = std::fs::read_to_string(at.join("n")).unwrap();
                    assert_eq!(now, i.to_string());
                    let _ = std::fs::remove_dir_all(&new);
                    let _ = std::fs::remove_dir_all(&old);
                }
            });
            while !replacing.is_finished() {
                assert!(at.exists());
            }
        });
        // The first of its name.
        std::fs::remove_dir_all(&at).unwrap();
        std::fs::create_dir(&new).unwrap();
        replace_dir(&at, &new, &old).unwrap();
        assert!(at.is_dir() && !new.exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_vanished_checkpoint_leaves_no_half_made_instance() {
        let (root, _source, new, cp) = checkpoint_fixture();
        std::fs::remove_dir_all(&cp).unwrap();
        let e = fill_or_discard(&new, || clone_checkpoint_files(&cp, &new, false)).unwrap_err();
        assert!(format!("{e:#}").starts_with("no_such_checkpoint"), "{e:#}");
        assert!(!new.dir.exists(), "the new instance directory is removed");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_successful_fill_keeps_the_instance() {
        let (root, _source, new, _cp) = checkpoint_fixture();
        fill_or_discard(&new, || Ok(())).unwrap();
        assert!(new.dir.is_dir());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn the_checkpoint_copy_holds_the_source_lock_then_the_image_lock() {
        use crate::instance::try_lock;
        let root = shutdown_fixture();
        let (src, img) = (root.join("src.lock"), root.join("img.lock"));
        copy_checkpoint_locked(
            &src,
            &img,
            || {
                assert!(try_lock(&src).is_none(), "the source lock is taken first");
                assert!(
                    try_lock(&img).is_some(),
                    "the image lock only after the source check"
                );
                true
            },
            || {
                assert!(try_lock(&src).is_none() && try_lock(&img).is_none());
                Ok(())
            },
        )
        .unwrap();
        assert!(
            crate::instance::freed(&src) && crate::instance::freed(&img),
            "both released"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_source_deleted_while_waiting_is_not_copied() {
        let root = shutdown_fixture();
        let e = copy_checkpoint_locked(
            &root.join("src.lock"),
            &root.join("img.lock"),
            || false,
            || panic!("must not copy from a deleted VM"),
        )
        .unwrap_err();
        assert!(format!("{e:#}").starts_with("no_such_vm"), "{e:#}");
        std::fs::remove_dir_all(root).unwrap();
    }

    /// reset_vm takes the instance lock, then the image lock; the copy takes the same order, so
    /// a reset of the source and a create from its checkpoint can't deadlock.
    #[test]
    fn the_checkpoint_copy_and_a_reset_of_the_source_never_deadlock() {
        use std::sync::mpsc;
        let root = shutdown_fixture();
        let (src, img) = (root.join("src.lock"), root.join("img.lock"));
        let (done, finished) = mpsc::channel();
        let (s, i, d) = (src.clone(), img.clone(), done.clone());
        let reset = std::thread::spawn(move || {
            for _ in 0..50 {
                let _a = crate::instance::lock(&s, None).unwrap();
                let _b = crate::instance::lock(&i, None).unwrap();
            }
            d.send(()).unwrap();
        });
        let (s, i) = (src.clone(), img.clone());
        let copy = std::thread::spawn(move || {
            for _ in 0..50 {
                copy_checkpoint_locked(&s, &i, || true, || Ok(())).unwrap();
            }
            done.send(()).unwrap();
        });
        for _ in 0..2 {
            finished
                .recv_timeout(Duration::from_secs(10))
                .expect("deadlock: lock order differs from reset's");
        }
        reset.join().unwrap();
        copy.join().unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }

    fn output(code: i32, stdout: &str) -> std::process::Output {
        use std::os::unix::process::ExitStatusExt;
        std::process::Output {
            status: std::process::ExitStatus::from_raw(code << 8),
            stdout: stdout.as_bytes().to_vec(),
            stderr: Vec::new(),
        }
    }

    #[test]
    fn job_records_count_as_cleared_only_when_the_guest_says_so() {
        assert!(records_cleared(&output(0, "AGENTPC_CLEARED\n")).is_ok());
        assert!(records_cleared(&output(0, "login banner\r\nAGENTPC_CLEARED\r\n")).is_ok());
        assert!(records_cleared(&output(0, "")).is_err(), "no proof");
        assert!(records_cleared(&output(1, "AGENTPC_CLEARED\n")).is_err());
        assert!(records_cleared(&output(0, "not AGENTPC_CLEARED\n")).is_err());
    }

    /// Runs `retry_cleanup` against scripted guest answers (None = no answer); returns its
    /// result and how many attempts it made.
    fn cleanup_against(answers: Vec<Option<std::process::Output>>) -> (Result<()>, usize) {
        let mut answers = answers.into_iter();
        let mut calls = 0;
        let r = retry_cleanup(
            "vm",
            |_| {
                calls += 1;
                answers.next().expect("no more attempts expected")
            },
            Duration::from_secs(60),
            Duration::from_millis(1),
        );
        (r, calls)
    }

    #[test]
    fn the_cleanup_retries_a_guest_that_answers_without_confirming() {
        let (r, calls) = cleanup_against(vec![
            Some(output(1, "")),
            Some(output(0, "")),
            Some(output(0, "AGENTPC_CLEARED\n")),
        ]);
        assert!(r.is_ok(), "{r:?}");
        assert_eq!(calls, 3);
    }

    #[test]
    fn the_cleanup_gives_up_after_its_attempts_or_when_the_guest_goes_silent() {
        let (r, calls) = cleanup_against(vec![Some(output(1, "")); RECORDS_ATTEMPTS as usize]);
        let e = format!("{:#}", r.unwrap_err());
        assert_eq!(calls, RECORDS_ATTEMPTS as usize);
        assert!(
            e.starts_with(&format!("after {RECORDS_ATTEMPTS} attempts")),
            "{e}"
        );
        // No answer at all is not retried.
        let (r, calls) = cleanup_against(vec![None]);
        assert_eq!(calls, 1);
        assert!(format!("{:#}", r.unwrap_err()).contains("did not answer"));
        // Silence after an answer says the guest was up but never confirmed.
        let (r, calls) = cleanup_against(vec![Some(output(1, "")), None]);
        assert_eq!(calls, 2);
        let e = format!("{:#}", r.unwrap_err());
        assert!(
            e.contains("after 2 attempts") && e.contains("no answer"),
            "{e}"
        );
    }

    #[test]
    fn a_vm_without_pending_records_is_never_sent_the_cleanup() {
        let (root, _source, new, _cp) = checkpoint_fixture();
        // No marker: Ok at once, with no SSH to the (absent) guest.
        clear_pending_records(&new).unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_vm_records_the_checkpoint_it_was_made_from() {
        let (root, _source, new, _cp) = checkpoint_fixture();
        assert_eq!(created_from(&new), None);
        assert_eq!(from_note(&new), "");
        std::fs::write(new.dir.join(FROM_CHECKPOINT), "src/clean").unwrap();
        assert_eq!(
            created_from(&new),
            Some(CheckpointRef::parse("src/clean").unwrap())
        );
        let note = from_note(&new);
        assert!(
            note.contains("from checkpoint src/clean") && note.contains("booted fresh"),
            "{note}"
        );
        std::fs::write(new.dir.join(FROM_CHECKPOINT), "garbage").unwrap();
        assert_eq!(created_from(&new), None);
        std::fs::remove_dir_all(root).unwrap();
    }

    /// Reads the instances directory (no VM by that name exists) and creates nothing.
    #[test]
    fn create_from_checkpoint_refuses_an_absent_source_before_any_work() {
        let from = CheckpointRef::parse("agentpc-test-absent-source-7f3c/clean").unwrap();
        let e = create_from_checkpoint(
            &from,
            None,
            Some("agentpc-test-never-made-7f3c"),
            None,
            None,
            false,
            None,
        )
        .unwrap_err();
        assert!(format!("{e:#}").starts_with("no_such_vm"), "{e:#}");
        assert!(
            !crate::instance::instances_dir()
                .join("agentpc-test-never-made-7f3c")
                .exists()
        );
    }

    #[test]
    fn create_from_checkpoint_checks_the_size_first() {
        let from = CheckpointRef::parse("agentpc-test-absent-source-7f3c/clean").unwrap();
        let e = create_from_checkpoint(&from, None, None, Some(1), None, false, None).unwrap_err();
        assert_eq!(format!("{e:#}"), "memory must be 2-64 GB");
    }

    #[test]
    fn a_byte_order_mark_before_the_confirmation_is_ignored() {
        // Windows PowerShell 5.1 may start its UTF-8 output with U+FEFF.
        assert!(records_cleared(&output(0, "\u{feff}AGENTPC_CLEARED\r\n")).is_ok());
        assert!(records_cleared(&output(0, "\u{feff}\r\n")).is_err());
    }

    /// The step that runs before the first boot records both the origin and the pending cleanup.
    #[test]
    fn a_vm_made_from_a_checkpoint_records_its_origin_and_pending_cleanup() {
        let (root, _source, new, _cp) = checkpoint_fixture();
        let from = CheckpointRef::parse("src/clean").unwrap();
        record_checkpoint_origin(&new, &from).unwrap();
        assert!(new.dir.join(RECORDS_PENDING).is_file());
        assert_eq!(created_from(&new), Some(from));
        std::fs::remove_dir_all(root).unwrap();
    }

    /// reset_vm (clone_disk) makes a clean image install: it no longer came from a checkpoint.
    /// This tests the step clone_disk runs (calling clone_disk itself would spawn qemu-img,
    /// whose fork briefly holds other tests' lock descriptors).
    #[test]
    fn a_fresh_image_disk_forgets_the_checkpoint_it_replaces() {
        let (root, _source, new, _cp) = checkpoint_fixture();
        record_checkpoint_origin(&new, &CheckpointRef::parse("src/clean").unwrap()).unwrap();
        forget_checkpoint_origin(&new);
        assert!(!new.dir.join(RECORDS_PENDING).exists());
        assert!(!new.dir.join(FROM_CHECKPOINT).exists());
        assert_eq!(created_from(&new), None);
        assert_eq!(from_note(&new), "");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn only_a_checkpoint_made_vm_is_told_to_retry_with_from_checkpoint() {
        let (root, _source, new, _cp) = checkpoint_fixture();
        let e = format!("{:#}", not_ready(anyhow::anyhow!("boom"), &new));
        assert!(
            e.starts_with("boom") && !e.contains("from_checkpoint"),
            "{e}"
        );
        std::fs::write(new.dir.join(FROM_CHECKPOINT), "src/clean").unwrap();
        let e = format!("{:#}", not_ready(anyhow::anyhow!("boom"), &new));
        assert!(e.contains("from_checkpoint src/clean"), "{e}");
        std::fs::remove_dir_all(root).unwrap();
    }
}
