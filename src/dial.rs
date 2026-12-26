//! Connects agentpc's `ssh` and `scp` to a VM on Linux, about 40 ms sooner than they do it.
//!
//! ssh turns off Nagle's algorithm only once it has logged in. Until then its request to log in,
//! right behind the last packet of the key exchange, waits in this computer's kernel for QEMU's
//! end to acknowledge that packet, and Linux delays that by 40 ms. So ssh gets its connection from
//! `agentpc __dial <port>` (`ProxyUseFdpass`), which turns it off first and hands over the socket.

use std::io::IoSlice;
use std::net::TcpStream;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
use std::process::{Command, Stdio, exit};
use std::sync::OnceLock;
use std::time::Duration;

use nix::sys::socket::{ControlMessage, MsgFlags, sendmsg};

const COMMAND: &str = "__dial";
/// The exit code of `__dial` without a port, which nothing else run by mistake returns.
const READY: i32 = 86;

/// Be ssh's proxy command, if that is what this process was started as.
pub fn run_if_asked() {
    let mut args = std::env::args_os().skip(1);
    if args.next().is_none_or(|a| a != COMMAND) {
        return;
    }
    let Some(port) = args.next() else {
        exit(READY);
    };
    let port = port.to_str().and_then(|p| p.parse().ok()).unwrap_or(0);
    let handed = connect(port).and_then(|s| hand_over(&s, std::io::stdout().as_fd()));
    if let Err(e) = handed {
        // As ssh words it, without Rust's "(os error 111)".
        let e = e.to_string();
        let e = e.split(" (os error").next().unwrap_or_default();
        eprintln!("ssh: connect to host 127.0.0.1 port {port}: {e}");
        exit(1);
    }
    exit(0);
}

fn connect(port: u16) -> std::io::Result<TcpStream> {
    // ssh's own ConnectTimeout doesn't cover a proxy command.
    let s = TcpStream::connect_timeout(&([127, 0, 0, 1], port).into(), Duration::from_secs(5))?;
    s.set_nodelay(true)?;
    Ok(s)
}

fn hand_over(s: &TcpStream, to: BorrowedFd) -> std::io::Result<()> {
    let fds = [s.as_raw_fd()];
    let rights = [ControlMessage::ScmRights(&fds)];
    let byte = [IoSlice::new(&[0])];
    sendmsg::<()>(to.as_raw_fd(), &byte, &rights, MsgFlags::empty(), None)?;
    Ok(())
}

/// The options that make ssh connect this way; none if this process can't be run for it. The
/// path stays this very program when an update replaces its file, and needs no quoting.
pub fn ssh_opts() -> Option<[&'static str; 4]> {
    static PROXY: OnceLock<Option<String>> = OnceLock::new();
    let proxy = PROXY.get_or_init(|| {
        let exe = format!("/proc/{}/exe", std::process::id());
        // The way ssh runs it: a program with file capabilities can run itself through /proc
        // where a shell can't.
        let ran = Command::new("/bin/sh")
            .args(["-c", &format!("exec {exe} {COMMAND}")])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        ran.is_ok_and(|s| s.code() == Some(READY))
            .then(|| format!("ProxyCommand={exe} {COMMAND} %p"))
    });
    Some(["-o", "ProxyUseFdpass=yes", "-o", proxy.as_deref()?])
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::{FromRawFd, OwnedFd};

    #[test]
    fn hands_over_a_connection_that_sends_at_once() {
        use nix::sys::socket::{ControlMessageOwned, recvmsg};
        let guest = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = guest.local_addr().unwrap().port();
        let (ssh, stdout) = std::os::unix::net::UnixStream::pair().unwrap();
        hand_over(&connect(port).unwrap(), stdout.as_fd()).unwrap();

        let mut byte = [0];
        let mut data = [std::io::IoSliceMut::new(&mut byte)];
        let mut space = nix::cmsg_space!([i32; 1]);
        let got = recvmsg::<()>(
            ssh.as_raw_fd(),
            &mut data,
            Some(&mut space),
            MsgFlags::empty(),
        )
        .unwrap();
        assert_eq!(got.bytes, 1, "ssh reads one byte with the socket");
        let Some(ControlMessageOwned::ScmRights(fds)) = got.cmsgs().unwrap().next() else {
            panic!("no socket came");
        };
        // SAFETY: just received, and nothing else's.
        let s = TcpStream::from(unsafe { OwnedFd::from_raw_fd(fds[0]) });
        assert_eq!(s.peer_addr().unwrap().port(), port);
        assert!(s.nodelay().unwrap());
    }
}
