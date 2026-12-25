//! One reused SSH connection for agentpc's own read-only polls of a macOS or Windows VM.
//!
//! `wait_for_service` and `get_job_status` with `wait_seconds` run a small script in the guest
//! every 200 ms to a second. A connection each time costs a key exchange, a login and a new sshd on
//! both sides, far more than the script. So a wait that polls a second time opens one master
//! connection, and runs its polls over it once it's up (usually from the third on).
//!
//! It is only for these polls. User commands in these VMs keep a connection each: a new login is
//! what makes a group or environment change by one command visible to the next. Linux VMs have a
//! check for that and share connections for everything (`shared_ssh`).

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crate::instance::Os;

/// `ssh` arguments to run a remote command, options first, as `ops::ssh_args` builds them.
type Args = dyn Fn(&str) -> Vec<String> + Send + Sync;

/// The connection of one wait. Dropping it closes the master, if one was started.
pub struct PollSsh {
    args: Box<Args>,
    /// What the master runs in the guest: a read of its standard input, a pipe this process
    /// holds. If this process dies, even by SIGKILL, the pipe closes and so does the master
    /// (unless the guest won't end the read: then with the VM).
    hold: &'static str,
    /// A poll has finished, so this wait takes more than one.
    polled: AtomicBool,
    master: Mutex<Option<Master>>,
}

struct Master {
    socket: PathBuf,
    _child: tokio::process::Child,
}

impl Drop for Master {
    fn drop(&mut self) {
        // The child is killed (kill_on_drop) and leaves its socket behind.
        let _ = std::fs::remove_file(&self.socket);
    }
}

/// One poll under way. Dropping it without `answered` set counts as no answer.
pub struct Poll<'a> {
    link: &'a PollSsh,
    pub args: Vec<String>,
    pub answered: bool,
}

impl Drop for Poll<'_> {
    fn drop(&mut self) {
        self.link.polled(self.answered);
    }
}

impl PollSsh {
    pub fn new(os: Os, args: impl Fn(&str) -> Vec<String> + Send + Sync + 'static) -> Self {
        Self {
            args: Box::new(args),
            hold: match os {
                Os::Ubuntu | Os::Arch | Os::Macos => "read -r _",
                Os::Windows => "[void][Console]::In.ReadLine()",
            },
            polled: AtomicBool::new(false),
            master: Mutex::new(None),
        }
    }

    /// Start a poll running `remote`, and hold it until its reply is in. A caller that gives up
    /// on it drops it, and that has to reach `polled`: an `ssh` sharing a dead master hangs, its
    /// output pipes held open by the master, until its caller does.
    pub fn poll(&self, remote: &str) -> Poll<'_> {
        Poll {
            args: self.poll_args(remote),
            link: self,
            answered: false,
        }
    }

    /// The `ssh` arguments for one poll running `remote`. They name the master's socket when
    /// there is a master; until it listens there, `ssh` connects by itself as usual.
    fn poll_args(&self, remote: &str) -> Vec<String> {
        let mut args = (self.args)(remote);
        let mut master = self.master.lock().unwrap();
        if master.is_none() && self.polled.load(Ordering::Relaxed) {
            *master = self.connect();
        }
        if let Some(m) = &*master {
            prepend(&mut args, &[format!("ControlPath={}", m.socket.display())]);
        }
        args
    }

    /// Report how a poll went. After one that got no answer the master is dropped: the guest may
    /// have rebooted under it, and a fresh connection is what notices it's back.
    fn polled(&self, answered: bool) {
        self.polled.store(answered, Ordering::Relaxed);
        if !answered {
            self.master.lock().unwrap().take();
        }
    }

    #[cfg(test)]
    pub fn has_master(&self) -> bool {
        self.master.lock().unwrap().is_some()
    }

    fn master_args(&self, socket: &Path) -> Vec<String> {
        let mut args = (self.args)(self.hold);
        prepend(
            &mut args,
            &[
                "ControlMaster=yes".into(),
                "ControlPersist=no".into(),
                format!("ControlPath={}", socket.display()),
                // A guest that crashed leaves the connection open but dead, and one poll on it
                // can have the whole wait as its limit. Notice in about 6 s; a false alarm (a
                // guest paused for a checkpoint) only means the next poll connects by itself.
                "ServerAliveInterval=2".into(),
                "ServerAliveCountMax=2".into(),
            ],
        );
        args
    }

    fn connect(&self) -> Option<Master> {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let socket = crate::instance::runtime_dir().join(format!(
            "{}-{}.ssh",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        if !ssh_takes(&socket) {
            return None;
        }
        let _ = std::fs::remove_file(&socket);
        let child = tokio::process::Command::new("ssh")
            .args(self.master_args(&socket))
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .ok()?;
        Some(Master {
            socket,
            _child: child,
        })
    }
}

/// Whether `ssh` can use `socket` as its ControlPath; if not, a wait's polls just connect one by
/// one. The usual /tmp directory is always fine, but its fallback is under $AGENTPC_HOME, which
/// can be anything: ssh splits the option at spaces, expands `%` and `${}`, and refuses, instead
/// of connecting by itself, a path that is too long.
pub(crate) fn ssh_takes(socket: &Path) -> bool {
    // It adds 17 characters while binding, and macOS allows 104 with the final NUL.
    socket.to_str().is_some_and(|s| {
        s.len() + 17 < 104
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"/._-+@".contains(&b))
    })
}

/// Put `-o` options before the others: ssh keeps the first value it gets for each.
pub(crate) fn prepend(args: &mut Vec<String>, options: &[String]) {
    args.splice(
        0..0,
        options.iter().flat_map(|o| ["-o".to_string(), o.clone()]),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn only_a_wait_that_polls_again_opens_a_master_and_an_unanswered_poll_drops_it() {
        // Nothing listens on port 1, so the masters started here just exit.
        let link = PollSsh::new(Os::Ubuntu, |remote| {
            ["-p", "1", "-o", "ControlPath=none", "x@127.0.0.1", remote]
                .map(String::from)
                .to_vec()
        });
        let plain = link.poll_args("true");
        assert_eq!(plain[0], "-p", "the first poll connects by itself");
        assert!(link.master.lock().unwrap().is_none());

        link.polled(true);
        let shared = link.poll_args("true");
        assert!(shared[1].starts_with("ControlPath=/"), "{shared:?}");
        assert_eq!(shared[2..], plain[..], "ahead of the options it overrides");
        assert_eq!(
            link.poll_args("true"),
            shared,
            "one master for the whole wait"
        );

        link.polled(false);
        assert!(link.master.lock().unwrap().is_none());
        assert_eq!(
            link.poll_args("true"),
            plain,
            "a fresh connection notices a reboot"
        );
        link.polled(true);
        assert_ne!(link.poll_args("true"), shared, "then a new master");
    }

    #[test]
    fn a_master_notices_a_dead_guest_long_before_a_user_command_would() {
        let link = PollSsh::new(Os::Ubuntu, |remote| {
            let mut args = vec!["-F".to_string(), "none".to_string()];
            args.extend(crate::ops::ssh_opts().into_iter().map(String::from));
            args.extend(["x@127.0.0.1".to_string(), remote.to_string()]);
            args
        });
        // What ssh itself makes of the options, the polls' own ones included.
        let out = std::process::Command::new("ssh")
            .arg("-G")
            .args(link.master_args(Path::new("/tmp/agentpc-501/1-1.ssh")))
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&out.stdout);
        for want in [
            "controlmaster true",
            "serveraliveinterval 2",
            "serveralivecountmax 2",
            "controlpath /tmp/agentpc-501/1-1.ssh",
        ] {
            assert!(said.lines().any(|l| l == want), "{want}: {said}");
        }
    }

    #[test]
    fn a_socket_path_ssh_would_refuse_is_not_offered_to_it() {
        // A refused option fails ssh outright (255), before it connects anywhere.
        let refused = |path: &str| {
            let out = std::process::Command::new("ssh")
                .args(["-F", "none", "-o", &format!("ControlPath={path}")])
                .args(["-G", "x@127.0.0.1"])
                .output()
                .unwrap();
            !out.status.success()
        };
        let good = "/tmp/agentpc-501/12345-678.ssh";
        assert!(ssh_takes(Path::new(good)) && !refused(good));
        assert!(refused("/Volumes/My Disk/agentpc/run/1-1.ssh"));
        let long = format!("/Users/{}/run/1-1.ssh", "x".repeat(80));
        for bad in [
            "/Volumes/My Disk/agentpc/run/1-1.ssh",
            "/Users/a/100%q/run/1-1.ssh",
            "/Users/a/${HOME}/run/1-1.ssh",
            "/Users/a/\"b\"/run/1-1.ssh",
            &long,
        ] {
            assert!(!ssh_takes(Path::new(bad)), "{bad}");
        }
    }
}
