//! A macOS VM's network: QEMU's user-mode NAT without a machine. Apple's framework hands each
//! Ethernet frame to a datagram socket, whose other end is a `dgram` netdev in a QEMU that runs
//! nothing else, bridged to the same `user` netdev every other VM has. So a macOS guest is also
//! 10.0.2.15, reaches the Mac at 10.0.2.2, and `offline`, the SSH port and UDP forwards work
//! as they do elsewhere.

use std::fs::File;
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::net::UnixDatagram;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use crate::log;
use crate::qemu::{Qmp, qemu_bin};

/// The MAC address of every macOS VM: each has a network of its own, and saved memory only
/// restores into a VM with the address it was saved with. (QEMU's default for the others.)
pub const MAC: &str = "52:54:00:12:34:56";

/// The descriptor QEMU finds its end of the socket pair on.
const FD: i32 = 3;

pub struct Config<'a> {
    pub ssh_port: u16,
    pub offline: bool,
    /// Where its monitor listens (for runtime forwards).
    pub monitor: &'a Path,
    pub log: File,
}

/// The other end of the network: what the VM's own card sends and gets frames through.
enum Link {
    /// QEMU's end of a socket pair.
    Socket(UnixDatagram),
    /// The network card of a guest that runs as a container (see `container`), whose own VNC
    /// server answers on this port of the computer.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    Card(OwnedFd, u16),
}

/// The port of the VNC server in a container.
pub const GUEST_VNC_PORT: u16 = 5900;

/// The running network. It ends with this process: its shell kills it once `_alive` closes,
/// however the process ended.
pub struct Network {
    child: Child,
    _alive: ChildStdin,
    started: Instant,
    /// Kept so another QEMU can take over (`revive`).
    link: Link,
    ssh_port: u16,
    offline: bool,
    monitor: PathBuf,
    log: File,
}

impl Network {
    /// Start it; returns it with the VM's end of the socket pair.
    pub fn start(config: Config) -> Result<(Self, OwnedFd)> {
        let (vm, net) = UnixDatagram::pair().context("make the network's socket pair")?;
        for s in [&vm, &net] {
            buffers(s);
        }
        Ok((Self::over(config, Link::Socket(net))?, vm.into()))
    }

    /// Start it for a container's network card, with `vnc_port` leading to its VNC server.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn for_card(config: Config, vnc_port: u16, card: OwnedFd) -> Result<Self> {
        Self::over(config, Link::Card(card, vnc_port))
    }

    fn over(config: Config, link: Link) -> Result<Self> {
        let (child, alive) = launch(&config, &link)?;
        Ok(Self {
            child,
            _alive: alive,
            started: Instant::now(),
            link,
            ssh_port: config.ssh_port,
            offline: config.offline,
            monitor: config.monitor.to_path_buf(),
            log: config.log,
        })
    }

    /// Start it again if it has ended, on the same socket, so the VM only sees frames lost.
    /// Returns whether it did; fails if it had not even lasted `least`.
    pub fn revive(&mut self, least: Duration) -> Result<bool> {
        let Some(st) = self.child.try_wait()? else {
            return Ok(false);
        };
        if self.started.elapsed() < least {
            bail!("the VM's network (QEMU) keeps ending ({st})");
        }
        log!("the VM's network (QEMU) ended ({st}); starting it again");
        let config = Config {
            ssh_port: self.ssh_port,
            offline: self.offline,
            monitor: &self.monitor,
            log: self.log.try_clone()?,
        };
        (self.child, self._alive) = launch(&config, &self.link)?;
        self.started = Instant::now();
        Ok(true)
    }

    pub fn monitor(&self) -> &Path {
        &self.monitor
    }
}

/// Run QEMU on `link`, in a shell that ends when it does; returns once its monitor answers.
fn launch(config: &Config, link: &Link) -> Result<(Child, ChildStdin)> {
    let _ = std::fs::remove_file(config.monitor);
    // A subshell waits on stdin, which only this process holds open, then ends QEMU.
    let script = r#""$@" </dev/null & p=$!
exec 4<&0
(cat <&4 >/dev/null; kill "$p") 3<&- 2>/dev/null & c=$!
wait "$p"; s=$?
kill "$c" 2>/dev/null
exit "$s""#;
    let mut cmd = Command::new("/bin/sh");
    cmd.args(["-c", script, "agentpc-net"])
        .arg(qemu_bin()?)
        .args(arguments(
            config.ssh_port,
            config.offline,
            config.monitor,
            link,
        ))
        .stdin(Stdio::piped())
        .stdout(config.log.try_clone()?)
        .stderr(config.log.try_clone()?);
    let fd = match link {
        Link::Socket(s) => s.as_fd(),
        Link::Card(card, _) => card.as_fd(),
    }
    .as_raw_fd();
    // SAFETY: only dup2 and fcntl, both async-signal-safe, between fork and exec.
    unsafe {
        cmd.pre_exec(move || {
            // dup2 clears close-on-exec, except onto itself.
            let ok = if fd == FD {
                fcntl(fd, F_SETFD, 0) == 0
            } else {
                dup2(fd, FD) == FD
            };
            if ok {
                Ok(())
            } else {
                Err(std::io::Error::last_os_error())
            }
        });
    }
    let mut child = cmd.spawn().context("start the VM's network")?;
    let alive = child.stdin.take().context("the network's stdin")?;
    let deadline = Instant::now() + Duration::from_secs(10);
    while let Err(e) = Qmp::connect_path_until(config.monitor, deadline) {
        if let Some(st) = child.try_wait()? {
            bail!("the VM's network (QEMU) did not start ({st})");
        }
        if Instant::now() > deadline {
            bail!("the VM's network (QEMU) did not start: {e:#}");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    Ok((child, alive))
}

/// Run a human-monitor command (`hostfwd_add net0 …`) in the network listening at `path`.
pub fn monitor_command(path: &Path, line: &str) -> Result<String> {
    Qmp::connect_path_until(path, Instant::now() + Duration::from_secs(10))?.hmp(line)
}

impl Drop for Network {
    fn drop(&mut self) {
        let _ = Qmp::connect_path_until(&self.monitor, Instant::now() + Duration::from_secs(1))
            .and_then(|mut q| q.execute("quit", None));
        let _ = std::fs::remove_file(&self.monitor);
        // Its shell ends when `_alive` closes, after this; it is this process's child, and the
        // process is about to end or the VM about to be replaced.
        let _ = self.child.try_wait();
    }
}

fn arguments(ssh_port: u16, offline: bool, monitor: &Path, link: &Link) -> Vec<String> {
    let (frames, vnc) = match link {
        Link::Socket(_) => (
            format!("dgram,id=vm0,local.type=fd,local.str={FD}"),
            String::new(),
        ),
        Link::Card(_, port) => (
            format!("tap,id=vm0,fd={FD}"),
            format!(",hostfwd=tcp:127.0.0.1:{port}-:{GUEST_VNC_PORT}"),
        ),
    };
    let restrict = if offline { ",restrict=on" } else { "" };
    [
        "-machine",
        "none",
        "-nodefaults",
        "-no-user-config",
        "-display",
        "none",
        "-netdev",
        &format!("user,id=net0,hostfwd=tcp:127.0.0.1:{ssh_port}-:22{vnc}{restrict}"),
        "-netdev",
        "hubport,id=hub-net,hubid=0,netdev=net0",
        "-netdev",
        &frames,
        "-netdev",
        "hubport,id=hub-vm,hubid=0,netdev=vm0",
        "-qmp",
        &format!("unix:{},server=on,wait=off", monitor.display()),
    ]
    .map(String::from)
    .to_vec()
}

/// Room for bursts of frames. Apple recommends a receive buffer of four times the send buffer.
/// Best effort: a smaller one only drops frames, which the guest sends again.
fn buffers(s: &UnixDatagram) {
    const SEND: i32 = 1 << 20;
    #[cfg(target_os = "macos")]
    const OPTS: (i32, i32, i32) = (0xffff, 0x1001, 0x1002);
    #[cfg(not(target_os = "macos"))]
    const OPTS: (i32, i32, i32) = (1, 7, 8);
    let (level, sndbuf, rcvbuf) = OPTS;
    for (opt, size) in [(sndbuf, SEND), (rcvbuf, 4 * SEND)] {
        // SAFETY: the value is an int that outlives the call.
        unsafe { setsockopt(s.as_raw_fd(), level, opt, &raw const size, 4) };
    }
}

const F_SETFD: i32 = 2;

unsafe extern "C" {
    fn dup2(from: i32, to: i32) -> i32;
    fn fcntl(fd: i32, cmd: i32, ...) -> i32;
    fn setsockopt(fd: i32, level: i32, name: i32, value: *const i32, len: u32) -> i32;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A frame from 52:54:00:12:34:56 to everyone.
    fn frame(ethertype: u16, body: &[u8]) -> Vec<u8> {
        let mut f = vec![0xff; 6];
        f.extend([0x52, 0x54, 0, 0x12, 0x34, 0x56]);
        f.extend(ethertype.to_be_bytes());
        f.extend(body);
        f.resize(f.len().max(60), 0);
        f
    }

    /// A network whose QEMU dies is noticed and comes back on the same socket.
    #[test]
    fn a_dead_network_is_started_again() {
        if qemu_bin().is_err() {
            eprintln!("no QEMU here; skipped");
            return;
        }
        let dir = std::env::temp_dir().join(format!("agentpc-vznet2-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let port = std::net::TcpListener::bind(("127.0.0.1", 0))
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let monitor = dir.join("net.qmp");
        let (mut net, fd) = Network::start(Config {
            ssh_port: port,
            offline: false,
            monitor: &monitor,
            log: File::create(dir.join("log")).unwrap(),
        })
        .unwrap();
        assert!(!net.revive(Duration::ZERO).unwrap(), "it is still up");
        let end = |net: &mut Network| {
            let _ = Qmp::connect_path_until(&monitor, Instant::now() + Duration::from_secs(5))
                .unwrap()
                .execute("quit", None);
            let until = Instant::now() + Duration::from_secs(10);
            while net.child.try_wait().unwrap().is_none() {
                assert!(Instant::now() < until, "its shell outlived QEMU");
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        end(&mut net);
        let e = net.revive(Duration::from_secs(600)).unwrap_err();
        assert!(format!("{e:#}").contains("keeps ending"), "{e:#}");
        assert!(net.revive(Duration::ZERO).unwrap());

        let sock = UnixDatagram::from(fd);
        sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut arp = vec![0, 1, 8, 0, 6, 4, 0, 1];
        arp.extend([0x52, 0x54, 0, 0x12, 0x34, 0x56, 10, 0, 2, 15]);
        arp.extend([0, 0, 0, 0, 0, 0, 10, 0, 2, 2]);
        sock.send(&frame(0x0806, &arp)).unwrap();
        let mut buf = [0u8; 2048];
        loop {
            sock.recv(&mut buf).expect("an ARP reply");
            if buf[12..14] == [8, 6] {
                break;
            }
        }
        end(&mut net);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Frames really cross QEMU's NAT: the gateway answers ARP, and a host port can be
    /// forwarded and dropped at runtime. Ends with its owner.
    #[test]
    fn frames_reach_the_nat_and_it_ends_with_its_owner() {
        if qemu_bin().is_err() {
            eprintln!("no QEMU here; skipped");
            return;
        }
        let dir = std::env::temp_dir().join(format!("agentpc-vznet-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let free = || {
            let l = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
            l.local_addr().unwrap().port()
        };
        let monitor = dir.join("net.qmp");
        let start = |offline| {
            Network::start(Config {
                ssh_port: free(),
                offline,
                monitor: &monitor,
                log: File::create(dir.join("log")).unwrap(),
            })
            .unwrap_or_else(|e| {
                panic!(
                    "{e:#}: {}",
                    std::fs::read_to_string(dir.join("log")).unwrap()
                )
            })
        };
        let (net, fd) = start(false);
        let sock = UnixDatagram::from(fd);
        sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        // ARP: who has 10.0.2.2? tell 10.0.2.15
        let mut arp = vec![0, 1, 8, 0, 6, 4, 0, 1];
        arp.extend([0x52, 0x54, 0, 0x12, 0x34, 0x56, 10, 0, 2, 15]);
        arp.extend([0, 0, 0, 0, 0, 0, 10, 0, 2, 2]);
        sock.send(&frame(0x0806, &arp)).unwrap();
        let mut buf = [0u8; 2048];
        let n = loop {
            let n = sock.recv(&mut buf).expect("an ARP reply");
            // The NAT also sends router advertisements of its own accord.
            if buf[12..14] == [8, 6] {
                break n;
            }
        };
        assert!(n >= 42);
        assert_eq!(buf[20..22], [0, 2], "a reply");
        assert_eq!(buf[28..32], [10, 0, 2, 2]);

        let udp = {
            let s = std::net::UdpSocket::bind(("127.0.0.1", 0)).unwrap();
            s.local_addr().unwrap().port()
        };
        let add = format!("hostfwd_add net0 udp:127.0.0.1:{udp}-:5353");
        assert_eq!(monitor_command(net.monitor(), &add).unwrap(), "");
        let info = monitor_command(net.monitor(), "info usernet").unwrap();
        assert!(info.contains(&udp.to_string()), "{info}");
        drop(net);
        for _ in 0..200 {
            if Qmp::connect_path_until(&monitor, Instant::now() + Duration::from_millis(50))
                .is_err()
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!monitor.exists());
        // An offline network starts too.
        drop(start(true));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_offline_network_is_restricted() {
        let args =
            |offline, link: &Link| arguments(47001, offline, Path::new("/tmp/x"), link).join(" ");
        let socket = Link::Socket(UnixDatagram::unbound().unwrap());
        assert!(args(true, &socket).contains("hostfwd=tcp:127.0.0.1:47001-:22,restrict=on"));
        assert!(!args(false, &socket).contains("restrict"));
        // A container's screen is reached the same way as its SSH server.
        let card = Link::Card(UnixDatagram::unbound().unwrap().into(), 47301);
        let args = args(true, &card);
        assert!(
            args.contains(":22,hostfwd=tcp:127.0.0.1:47301-:5900,restrict=on"),
            "{args}"
        );
        assert!(args.contains("tap,id=vm0,fd=3"), "{args}");
    }
}
