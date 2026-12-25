//! SSH connections to a Linux VM that this server's commands share.
//!
//! A connection of its own costs every command a TCP connect, a key exchange, a login and two
//! `ssh` starts, some twenty times what running it over one that is already up does. So the first
//! command opens a master connection (an `ssh` child of this server) and later ones are sessions
//! on it, asked for over its control socket by this process itself.
//!
//! What a login takes from the guest once and keeps (groups, environment, limits) must not get
//! old: `usermod -aG docker agent` counts for the very next command. So the master's own session
//! records what the login was made from, and each command compares that with the guest's files
//! before it does anything (`execution::Login`). One that finds a difference ends there, having
//! done nothing, and goes over a new connection.
//!
//! Nothing here runs a payload twice. A command moves to another connection only once the VM
//! has shown that it never started and never will (`Facts::needs_another_connection`).
//!
//! macOS and Windows guests aren't served: there is no such check for their logins.

use std::collections::HashMap;
use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use nix::sys::socket::{ControlMessage, MsgFlags, sendmsg};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, Interest};
use tokio::net::UnixStream;
use tokio::net::unix::pipe;
use tokio::sync::{Notify, watch};

use crate::execution::{
    Cancel, CancelSignal, Facts, Limits, Login, Probe, Process, Running, SESSION_REFUSED, Start,
    StopCause, start_marker, supervise_run,
};
use crate::poll_ssh::{prepend, ssh_takes};

/// Commands at once on one connection. sshd takes 10 sessions on each by default (MaxSessions),
/// and one is the master's own. More commands open more connections.
const SESSIONS: usize = 8;

/// How long a connection stays open with nothing to do; all but the last one of a VM go sooner.
const IDLE: Duration = Duration::from_secs(600);
const IDLE_EXTRA: Duration = Duration::from_secs(30);

/// How long a new connection may take until its login has said it is ready. ssh gives up on one
/// that doesn't answer after ConnectTimeout by itself.
const LOGIN_LIMIT: Duration = Duration::from_secs(30);

/// The most a login may print before that.
const LOGIN_TEXT: u64 = 64 * 1024;

/// How long commands do without another connection after one that failed or couldn't be shared.
const PAUSE: Duration = Duration::from_secs(30);

/// How long a command on a connection gives no sign before the VM is asked over another one: at
/// least this, and several times what the login took, which a slow VM shows in.
const QUIET: Duration = Duration::from_secs(3);

/// The connections of this server.
pub static LINKS: LazyLock<Links> = LazyLock::new(Links::default);

#[derive(Clone, Default)]
pub struct Links(Arc<Mutex<HashMap<PathBuf, Vm>>>);

/// How often a refused session was asked for again, and since when.
type Asked = Option<(u32, Instant)>;

/// One VM's connections.
struct Vm {
    run: String,
    masters: Vec<Arc<Master>>,
    /// Told whenever a command gives its place up.
    freed: Arc<Notify>,
    /// Its logins can't be shared, and that won't change: not asked again.
    never: bool,
    /// No new connection until then.
    pause: Option<Instant>,
}

/// `ssh`'s arguments for a remote command line.
type Args<'a> = Box<dyn Fn(&str) -> Vec<String> + Send + Sync + 'a>;

/// How a command reaches a VM: the `ssh` arguments that run something in it by themselves, and
/// the script a shared login runs there.
pub struct Route<'a> {
    pub dir: &'a Path,
    /// What tells this run of this VM's disk from another: a reset, restored or restarted VM
    /// has none of the old connections.
    pub run: String,
    pub args: Args<'a>,
    pub login_script: String,
}

#[derive(Clone)]
enum State {
    Opening,
    Ready(Arc<Login>),
    Closed,
}

struct Master {
    socket: PathBuf,
    /// Just before its `ssh` started: its login is newer than anything done before that.
    began: Instant,
    state: watch::Sender<State>,
    in_use: Mutex<Use>,
    /// Wakes the task that owns the connection when `in_use` calls for its end.
    look: Notify,
    /// Its VM's.
    freed: Arc<Notify>,
}

struct Use {
    sessions: usize,
    /// The most sessions at once.
    room: usize,
    idle_since: Instant,
    /// Takes no more commands, and closes when those it has are over.
    retired: bool,
    took: Duration,
}

impl Master {
    fn retire(&self) {
        self.in_use.lock().unwrap().retired = true;
        self.look.notify_one();
    }

    fn closed(&self) -> bool {
        matches!(*self.state.borrow(), State::Closed)
    }

    fn opening(&self) -> bool {
        matches!(*self.state.borrow(), State::Opening)
    }

    /// A place on it, if it has one left.
    fn place(self: &Arc<Self>, since: Option<Instant>) -> Option<Lease> {
        let mut u = self.in_use.lock().unwrap();
        if u.retired || u.sessions >= u.room {
            return None;
        }
        u.sessions += 1;
        let master = self.clone();
        Some(Lease { master, since })
    }
}

/// A place on a connection. Given up when dropped.
pub struct Lease {
    master: Arc<Master>,
    since: Option<Instant>,
}

impl Drop for Lease {
    fn drop(&mut self) {
        let mut u = self.master.in_use.lock().unwrap();
        u.sessions -= 1;
        u.idle_since = Instant::now();
        drop(u);
        self.master.look.notify_one();
        self.master.freed.notify_waiters();
    }
}

impl Lease {
    /// The login, once the connection is up. None if it isn't going to be.
    async fn login(&self) -> Option<Arc<Login>> {
        let mut rx = self.master.state.subscribe();
        let state = rx.wait_for(|s| !matches!(s, State::Opening)).await.ok()?;
        match &*state {
            State::Ready(login) => Some(login.clone()),
            _ => None,
        }
    }

    /// Whether a script over this login must first check that it isn't out of date: the login is
    /// not newer than all that the command counts on.
    pub fn must_check(&self) -> bool {
        self.since.is_some_and(|t| t > self.master.began)
    }

    /// How long a command's first sign may take here.
    pub fn quiet(&self) -> Duration {
        QUIET.max(self.master.in_use.lock().unwrap().took * 4)
    }

    /// Runs `remote` as a session on the connection, which must be up.
    pub async fn run(
        self,
        remote: &str,
    ) -> io::Result<Running<Session, pipe::Receiver, pipe::Receiver>> {
        let shared = Some(self.quiet());
        let (stdout, out) = io::pipe()?;
        let (stderr, err) = io::pipe()?;
        // Before anything is sent: an error means that nothing was.
        let stdout = pipe::Receiver::from_owned_fd(stdout.into())?;
        let stderr = pipe::Receiver::from_owned_fd(stderr.into())?;
        let null = std::fs::File::open("/dev/null")?;
        let sock = UnixStream::connect(&self.master.socket).await?;
        let mut session = Session {
            sock: Some(sock),
            lease: Some(self),
            inbox: Vec::new(),
            answered: false,
            code: None,
            refused: false,
        };
        session
            .ask(remote, [null.into(), out.into(), err.into()])
            .await?;
        Ok(Running {
            process: session,
            stdout,
            stderr,
            shared,
        })
    }
}

impl Links {
    /// A place for a command on one of the VM's connections, or on a new one. The command counts on
    /// what was done in the VM before `since`; None for a script of agentpc's own, to which the
    /// login's age is nothing. No place when this VM's logins can't be shared.
    pub fn lease(&self, route: &Route, since: Option<Instant>) -> Option<Lease> {
        let mut vms = self.0.lock().unwrap();
        // Of VMs that are gone.
        if !vms.contains_key(route.dir) {
            vms.retain(|dir, vm| dir.exists() || !vm.masters.is_empty());
        }
        let vm = vms.entry(route.dir.to_path_buf()).or_insert_with(|| Vm {
            run: route.run.clone(),
            masters: Vec::new(),
            freed: Arc::default(),
            never: false,
            pause: None,
        });
        if vm.run != route.run {
            vm.masters.drain(..).for_each(|m| m.retire());
            vm.run = route.run.clone();
            vm.never = false;
            vm.pause = None;
        }
        if vm.never {
            return None;
        }
        vm.masters.retain(|m| !m.closed());
        // One that is up before one that is still connecting.
        let (opening, up): (Vec<_>, Vec<_>) = vm.masters.iter().partition(|m| m.opening());
        let found = up.into_iter().chain(opening).find_map(|m| m.place(since));
        if found.is_some() {
            return found;
        }
        if vm.pause.is_some_and(|until| Instant::now() < until) {
            return None;
        }
        let master = self.open(route, &vm.freed)?;
        vm.masters.push(master.clone());
        master.place(since)
    }

    /// `lease`, once its connection is up: the new one, or one that had no place left until now,
    /// whichever comes first. A login takes many times what most commands do.
    async fn connected(
        &self,
        route: &Route<'_>,
        since: Option<Instant>,
    ) -> Option<(Lease, Arc<Login>)> {
        let mut lease = self.lease(route, since)?;
        let freed = lease.master.freed.clone();
        while lease.master.opening() {
            let mut freed = std::pin::pin!(freed.notified());
            freed.as_mut().enable();
            let up = self.0.lock().unwrap().get(route.dir).and_then(|vm| {
                let mut up = vm.masters.iter().filter(|m| !m.opening());
                up.find_map(|m| m.place(since))
            });
            if let Some(up) = up {
                lease = up;
                break;
            }
            tokio::select! {
                _ = lease.login() => break,
                () = freed => {}
            }
        }
        let login = lease.login().await?;
        Some((lease, login))
    }

    /// A new connection to the VM at `dir` is of no use for now or, because its accounts come
    /// from elsewhere, for as long as it runs. True if this is news.
    fn give_up(&self, dir: &Path, run: &str, never: bool) -> bool {
        let mut vms = self.0.lock().unwrap();
        let Some(vm) = vms.get_mut(dir).filter(|vm| vm.run == run) else {
            return false;
        };
        vm.never |= never;
        vm.pause.replace(Instant::now() + PAUSE).is_none()
    }

    /// The guest refused `master` a session for a command, which it has asked for `asked` times
    /// since. The guest counts a session that has ended for a moment longer, so it is asked again
    /// for as long as a new login would take. If that doesn't help, `master` takes fewer
    /// than agentpc thought. False if the command should give up on shared connections.
    async fn refused(&self, route: &Route<'_>, master: &Master, asked: &mut Asked) -> bool {
        let (times, since) = asked.get_or_insert((0, Instant::now()));
        let took = master.in_use.lock().unwrap().took;
        if since.elapsed() < took.max(Duration::from_millis(100)) {
            tokio::time::sleep(Duration::from_millis(4 << (*times).min(4))).await;
            *times += 1;
            return true;
        }
        let room = {
            let mut u = master.in_use.lock().unwrap();
            u.room = u.sessions;
            u.room
        };
        if room == 0 {
            master.retire();
            self.give_up(route.dir, &route.run, false);
        }
        since.elapsed() < took * 4
    }

    /// Close those of the VM's connections that began before `then`, each once its commands are
    /// over: one was found dead or out of date, or the VM is about to stop. Returns at once.
    pub fn retire(&self, dir: &Path, then: Instant) {
        if let Some(vm) = self.0.lock().unwrap().get(dir) {
            let old = vm.masters.iter().filter(|m| m.began < then);
            old.for_each(|m| m.retire());
        }
    }
}

impl Links {
    /// Start a master connection. None if `ssh` can't be started, or can't take its socket's path.
    fn open(&self, route: &Route, freed: &Arc<Notify>) -> Option<Arc<Master>> {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let socket = crate::instance::runtime_dir().join(format!(
            "{}-{}.shared",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        if !ssh_takes(&socket) {
            return None;
        }
        let _ = std::fs::remove_file(&socket);
        let mut args = (route.args)(&route.login_script);
        prepend(
            &mut args,
            &[
                "ControlMaster=yes".into(),
                "ControlPersist=no".into(),
                format!("ControlPath={}", socket.display()),
            ],
        );
        let began = Instant::now();
        // Its login lasts as long as its standard input, a pipe only this process holds: if this
        // process dies, even by SIGKILL, that ends, and so does the connection.
        let child = tokio::process::Command::new("ssh")
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .ok()?;
        let master = Arc::new(Master {
            socket,
            began,
            state: watch::Sender::new(State::Opening),
            in_use: Mutex::new(Use {
                sessions: 0,
                room: SESSIONS,
                idle_since: began,
                retired: false,
                took: Duration::ZERO,
            }),
            look: Notify::new(),
            freed: freed.clone(),
        });
        let at = (route.dir.to_path_buf(), route.run.clone());
        tokio::spawn(self.clone().attend(master.clone(), child, at));
        Some(master)
    }

    /// Owns a master connection from its start to its end.
    async fn attend(
        self,
        master: Arc<Master>,
        mut child: tokio::process::Child,
        at: (PathBuf, String),
    ) {
        let _socket = Socket(master.socket.clone());
        // Out of `child`, whose `wait` would close it.
        let input = child.stdin.take();
        let said = child.stdout.take().expect("piped").take(LOGIN_TEXT);
        let mut said = tokio::io::BufReader::new(said);
        let login = tokio::time::timeout(LOGIN_LIMIT, async {
            let mut line = String::new();
            // A login script of the guest's may print something first.
            while matches!(said.read_line(&mut line).await, Ok(n) if n > 0) {
                if let Some(login) = Login::parse(&line) {
                    return Some(login);
                }
                line.clear();
            }
            None
        })
        .await
        .ok()
        .flatten();
        let up = match login {
            Some(Ok(login)) => {
                let mut u = master.in_use.lock().unwrap();
                u.took = master.began.elapsed();
                // Of use only to the commands that were waiting for it.
                u.retired |= !login.settled;
                drop(u);
                master.state.send_replace(State::Ready(Arc::new(login)));
                true
            }
            Some(Err(why)) => {
                if self.give_up(&at.0, &at.1, why == "accounts") {
                    crate::log!(
                        "commands in {} each get a connection of their own ({why})",
                        at.0.file_name().unwrap_or_default().display()
                    );
                }
                false
            }
            None => {
                self.give_up(&at.0, &at.1, false);
                false
            }
        };
        loop {
            if !up {
                break;
            }
            let limit = if self.has_newer(&at.0, &master) {
                IDLE_EXTRA
            } else {
                IDLE
            };
            let nap = {
                let mut u = master.in_use.lock().unwrap();
                let left = limit.saturating_sub(u.idle_since.elapsed());
                if u.sessions == 0 && (u.retired || left.is_zero()) {
                    u.retired = true;
                    break;
                }
                if u.sessions == 0 { left } else { IDLE }
            };
            tokio::select! {
                _ = child.wait() => break,
                () = master.look.notified() => {}
                () = tokio::time::sleep(nap) => {}
            }
        }
        master.in_use.lock().unwrap().retired = true;
        master.state.send_replace(State::Closed);
        // Its login ends with its input, and takes the connection with it.
        drop(input);
        if tokio::time::timeout(Duration::from_secs(5), child.wait())
            .await
            .is_err()
        {
            let _ = child.kill().await;
        }
    }

    /// Whether the VM has a connection in use that is newer than `master`.
    fn has_newer(&self, dir: &Path, master: &Master) -> bool {
        self.0.lock().unwrap().get(dir).is_some_and(|vm| {
            vm.masters
                .iter()
                .any(|m| m.began > master.began && !m.in_use.lock().unwrap().retired)
        })
    }
}

/// Removes a master's socket, which `ssh` leaves behind when it is killed.
struct Socket(PathBuf);

impl Drop for Socket {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// How to run one command over a shared connection, and what to do about it in the VM.
pub struct Job<'a, S, T, C> {
    /// When it was asked for: it counts on what was done in the VM before that.
    pub since: Instant,
    pub timeout: Duration,
    pub limits: Limits,
    /// Stops it early, once its request is cancelled.
    pub signal: &'a CancelSignal,
    /// What its login's shell runs, given its id, the login, and whether to check that that is
    /// not out of date. Must write the start marker just before the payload starts, and never
    /// start it if the id's `<id>.cancel` was there first.
    pub script: S,
    /// Stops it in the VM, over a connection of its own (see `execution::run_supervised`).
    pub stop: T,
    /// Asks the VM what became of it, likewise, and makes sure that it never starts if it hasn't.
    pub check: C,
}

impl Links {
    /// Runs a command under `id` or, if it had to move to another connection, one of `new_id`'s.
    /// Err, with the id to use, if it must go over a connection of its own: nothing of it has
    /// started, and nothing will.
    pub async fn run<'r, S, T, C, TF, CF>(
        &self,
        route: impl Fn() -> Option<Route<'r>>,
        mut id: u64,
        new_id: impl Fn() -> u64,
        job: Job<'_, S, T, C>,
    ) -> Result<(u64, Facts), u64>
    where
        S: Fn(u64, &Login, bool) -> String,
        T: Fn(u64, StopCause) -> TF,
        C: Fn(u64) -> CF,
        TF: Future<Output = Cancel>,
        CF: Future<Output = Probe>,
    {
        use tokio::time::Instant as Clock;
        let mut since = job.since;
        // A timeout too long for the clock is none.
        let deadline = Clock::from_std(since)
            .checked_add(job.timeout)
            .unwrap_or_else(|| Clock::now() + Duration::from_secs(1 << 30));
        let mut tries = 0;
        let mut asked = None;
        while tries < 2 {
            let Some(route) = route() else { return Err(id) };
            // Until the command is sent, its end needs nothing done in the VM.
            let place = tokio::select! {
                biased;
                source = job.signal.wait() => return Ok((id, Facts::nothing_sent(Some(source)))),
                place = self.connected(&route, Some(since)) => place,
                () = tokio::time::sleep_until(deadline) => {
                    return Ok((id, Facts::nothing_sent(None)));
                }
            };
            let Some((lease, login)) = place else {
                return Err(id);
            };
            if lease.must_check() && !login.settled {
                // It took this command in while it was connecting, and may have begun too early
                // for it. It takes no more, so the next one is newer.
                continue;
            }
            let remote = (job.script)(id, &login, lease.must_check());
            let master = lease.master.clone();
            // An error here means that the request for the session never got through.
            if let Ok(run) = lease.run(&remote).await {
                let facts = supervise_run(
                    run,
                    id,
                    deadline.saturating_duration_since(Clock::now()),
                    job.limits,
                    job.signal,
                    |cause| (job.stop)(id, cause),
                    || (job.check)(id),
                )
                .await;
                if facts.code == Some(SESSION_REFUSED) {
                    // The check may have left its tombstone under the old one.
                    id = new_id();
                    if self.refused(&route, &master, &mut asked).await {
                        continue;
                    }
                    return Err(id);
                }
                if matches!(facts.probe, Some(Probe::Unreachable(_))) {
                    self.retire(route.dir, Instant::now());
                }
                if !facts.needs_another_connection() {
                    return Ok((id, facts));
                }
                id = new_id();
            }
            tries += 1;
            // Whatever ailed this connection, the ones before it have it too.
            since = Instant::now();
            self.retire(route.dir, since);
        }
        Err(id)
    }

    /// Runs a script of agentpc's own, safe to run twice, within `limit`. None if that gave no
    /// answer.
    pub async fn run_script(
        &self,
        route: &Route<'_>,
        script: &str,
        limit: Duration,
    ) -> Option<Facts> {
        let began = Instant::now();
        let mut asked = None;
        loop {
            let left = limit.saturating_sub(began.elapsed());
            let connected = tokio::time::timeout(left, self.connected(route, None));
            let (lease, _) = connected.await.ok()??;
            let master = lease.master.clone();
            let facts = self.run_script_over(route, lease, script, left).await?;
            if facts.code != Some(SESSION_REFUSED) {
                return Some(facts);
            }
            if !self.refused(route, &master, &mut asked).await {
                return None;
            }
        }
    }

    async fn run_script_over(
        &self,
        route: &Route<'_>,
        lease: Lease,
        script: &str,
        limit: Duration,
    ) -> Option<Facts> {
        // The marker, as before a user's command, shows whether the connection is alive.
        let marker = String::from_utf8(start_marker(0)).expect("ASCII");
        let facts = supervise_run(
            lease
                .run(&format!("printf %s '{marker}' >&2\n{script}"))
                .await
                .ok()?,
            0,
            limit,
            Limits {
                session_grace: Duration::ZERO,
                ..Limits::DEFAULT
            },
            &CancelSignal::new(),
            |_| std::future::ready(Cancel::Unconfirmed(String::new())),
            // Asked when it is silent or has failed. Started or not, it can run again.
            || std::future::ready(Probe::NotStarted),
        )
        .await;
        if facts.probe.is_some() || (facts.timed_out && facts.start != Start::Seen) {
            self.retire(route.dir, Instant::now());
        }
        facts.probe.is_none().then_some(facts)
    }
}

/// One session on a master connection, asked for the way `ssh` itself asks a master for one
/// (OpenSSH's PROTOCOL.mux, version 4). The master writes the command's output straight into
/// the pipes it is given, and says here when the session has opened and what it exited with.
/// Dropping it closes the session.
pub struct Session {
    sock: Option<UnixStream>,
    lease: Option<Lease>,
    inbox: Vec<u8>,
    /// The master has said what became of the request.
    answered: bool,
    refused: bool,
    code: Option<u32>,
}

const HELLO: u32 = 1;
const VERSION: u32 = 4;
const NEW_SESSION: u32 = 0x1000_0002;
const PERMISSION_DENIED: u32 = 0x8000_0002;
const FAILURE: u32 = 0x8000_0003;
const EXIT_MESSAGE: u32 = 0x8000_0004;
const SESSION_OPENED: u32 = 0x8000_0006;

/// The most a master takes in one message is 256 KiB, the command included.
const ENV_ROOM: usize = 64 * 1024;

fn packet(body: &[u8]) -> Vec<u8> {
    let mut p = (body.len() as u32).to_be_bytes().to_vec();
    p.extend_from_slice(body);
    p
}

fn put(m: &mut Vec<u8>, s: &[u8]) {
    m.extend_from_slice(&(s.len() as u32).to_be_bytes());
    m.extend_from_slice(s);
}

/// The request for a session running `remote`. The master sends on, of `env`, what its SendEnv
/// option names, as a plain `ssh` does of its own; the locale first, should there be too much.
fn request(remote: &str, mut env: Vec<Vec<u8>>) -> Vec<u8> {
    let mut hello = Vec::new();
    for n in [HELLO, VERSION] {
        hello.extend_from_slice(&n.to_be_bytes());
    }
    let mut m = Vec::new();
    for n in [NEW_SESSION, 0] {
        m.extend_from_slice(&n.to_be_bytes());
    }
    put(&mut m, b"");
    // No terminal, X display, agent or subsystem, and no escape character.
    for n in [0, 0, 0, 0, u32::MAX] {
        m.extend_from_slice(&n.to_be_bytes());
    }
    put(&mut m, b"");
    put(&mut m, remote.as_bytes());
    env.sort_by_key(|v| !(v.starts_with(b"LANG") || v.starts_with(b"LC_")));
    let mut room = ENV_ROOM;
    for v in env {
        if v.len() + 4 <= room {
            room -= v.len() + 4;
            put(&mut m, &v);
        }
    }
    [packet(&hello), packet(&m)].concat()
}

impl Session {
    async fn ask(&mut self, remote: &str, files: [OwnedFd; 3]) -> io::Result<()> {
        use std::os::unix::ffi::OsStrExt;
        let env = std::env::vars_os()
            .map(|(k, v)| [k.as_bytes(), b"=", v.as_bytes()].concat())
            .collect();
        let sock = self.sock.as_mut().expect("just connected");
        sock.write_all(&request(remote, env)).await?;
        for f in &files {
            sock.async_io(Interest::WRITABLE, || send_file(sock, f.as_raw_fd()))
                .await?;
        }
        Ok(())
    }

    /// Read what the master says until the session is over, or the request for it answered.
    async fn listen(&mut self, until_answered: bool) {
        loop {
            while let Some(m) = self.next_message() {
                let word = |i: usize| {
                    let b = m.get(4 * i..4 * i + 4)?;
                    Some(u32::from_be_bytes(b.try_into().unwrap()))
                };
                match word(0) {
                    Some(SESSION_OPENED) => self.answered = true,
                    Some(FAILURE | PERMISSION_DENIED) => {
                        self.answered = true;
                        self.refused = true;
                        self.sock = None;
                    }
                    Some(EXIT_MESSAGE) => self.code = word(2),
                    _ => {}
                }
            }
            if until_answered && self.answered {
                return;
            }
            let Some(sock) = &mut self.sock else { return };
            if !matches!(sock.read_buf(&mut self.inbox).await, Ok(n) if n > 0) {
                self.sock = None;
            }
        }
    }

    fn next_message(&mut self) -> Option<Vec<u8>> {
        let len = u32::from_be_bytes(self.inbox.get(..4)?.try_into().unwrap()) as usize;
        let m = self.inbox.get(4..4 + len)?.to_vec();
        self.inbox.drain(..4 + len);
        Some(m)
    }
}

impl Process for Session {
    async fn wait(&mut self) -> Option<i32> {
        self.listen(false).await;
        if self.refused {
            self.lease = None;
            return Some(SESSION_REFUSED);
        }
        let code = self.code.map(|c| c as i32);
        if let Some(lease) = self.lease.take()
            && code.is_none()
        {
            // The connection broke: not for others either.
            lease.master.retire();
        }
        // What ssh exits with when a session ends without a code.
        Some(code.unwrap_or(255))
    }

    async fn kill(&mut self) {
        self.let_go();
    }
}

impl Session {
    /// Close the session. If the master hasn't yet answered the request for it, it has to stay
    /// open until then: `ssh` ends, with every other session on it, when an answer comes in for
    /// one that nobody waits for any more.
    fn let_go(&mut self) {
        if self.sock.is_none() || self.answered {
            self.sock = None;
            self.lease = None;
            return;
        }
        let mut rest = Session {
            sock: self.sock.take(),
            lease: self.lease.take(),
            inbox: std::mem::take(&mut self.inbox),
            answered: false,
            refused: false,
            code: None,
        };
        if let Some(lease) = &rest.lease {
            lease.master.retire();
        }
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn(async move { rest.listen(true).await });
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.let_go();
    }
}

/// Pass a file to the process at the other end, with the one byte ssh wants along with it.
fn send_file(sock: &UnixStream, file: i32) -> io::Result<()> {
    let files = [file];
    let rights = [ControlMessage::ScmRights(&files)];
    let byte = [io::IoSlice::new(&[0])];
    sendmsg::<()>(sock.as_raw_fd(), &byte, &rights, MsgFlags::empty(), None)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution::{linux_login_script_with, linux_move, linux_stop_for};

    /// This computer as the guest: a real sshd for each connection, over a pipe instead of a
    /// port, with throwaway keys, and files of its own in place of the guest's.
    struct Guest {
        dir: PathBuf,
        links: Links,
        user: String,
        /// Options for its sshd.
        sshd: &'static str,
        scope: String,
        /// What the next command's shell does before anything else.
        late: Mutex<String>,
        /// What the check of a command does before it says what it found, or BLIND to find nothing
        /// and DEAD to get nowhere.
        check: Mutex<&'static str>,
        /// The ids of the commands sent.
        ids: Mutex<Vec<u64>>,
    }

    impl Drop for Guest {
        fn drop(&mut self) {
            self.links.retire(&self.dir, Instant::now());
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    static IDS: AtomicU64 = AtomicU64::new(1);

    fn new_id() -> u64 {
        IDS.fetch_add(1, Ordering::Relaxed)
    }

    fn old(path: &Path) {
        let then = std::time::SystemTime::now() - Duration::from_secs(1_000_000_000);
        let f = std::fs::File::options().append(true).open(path).unwrap();
        f.set_modified(then).unwrap();
    }

    impl Guest {
        /// None where no sshd can be logged in to.
        async fn new(sshd: &'static str) -> Option<Self> {
            let dir = std::env::temp_dir().join(format!(
                "agentpc-shared-{}",
                new_id() ^ (u64::from(std::process::id()) << 20)
            ));
            for sub in ["cgroup", "run"] {
                std::fs::create_dir_all(dir.join(sub)).unwrap();
            }
            std::fs::write(dir.join("group"), "agent:x:1000:\n").unwrap();
            old(&dir.join("group"));
            for key in ["host", "user"] {
                let made = std::process::Command::new("ssh-keygen")
                    .args(["-q", "-t", "ed25519", "-N", "", "-f"])
                    .arg(dir.join(key))
                    .status();
                assert!(made.is_ok_and(|s| s.success()));
            }
            let me = std::process::Command::new("id")
                .arg("-un")
                .output()
                .unwrap();
            let g = Guest {
                scope: format!("c={}/cgroup", dir.display()),
                links: Links::default(),
                user: format!("{}@guest", String::from_utf8_lossy(&me.stdout).trim()),
                sshd,
                dir,
                late: Mutex::default(),
                check: Mutex::new(""),
                ids: Mutex::default(),
            };
            let hello = tokio::process::Command::new("ssh")
                .args(g.args("true"))
                .output()
                .await
                .unwrap();
            if !hello.status.success() {
                eprintln!("no sshd to log in to here; skipped");
                return None;
            }
            Some(g)
        }

        fn env(&self) -> String {
            let d = self.dir.display();
            format!("HOME={d} XDG_RUNTIME_DIR={d}/run")
        }

        fn args(&self, remote: &str) -> Vec<String> {
            let at = |f: &str| self.dir.join(f).display().to_string();
            let sshd = format!(
                "ProxyCommand=/usr/sbin/sshd -i -f /dev/null -h {} -o AuthorizedKeysFile={} \
                 -o StrictModes=no -o PermitUserRC=no {}",
                at("host"),
                at("user.pub"),
                self.sshd
            );
            let user = at("user");
            let mut args = vec!["-F", "none", "-i", &user, "-o", &sshd];
            args.extend(["-o", "ProxyUseFdpass=no"]);
            args.extend(crate::ops::ssh_opts());
            args.extend([self.user.as_str(), remote]);
            args.into_iter().map(String::from).collect()
        }

        /// The script with the guest's files in place of this computer's.
        fn here(&self, script: String) -> String {
            script.replace("/etc/group", &self.dir.join("group").display().to_string())
        }

        fn route(&self) -> Option<Route<'_>> {
            Some(Route {
                dir: &self.dir,
                run: "1".into(),
                args: Box::new(|remote| self.args(remote)),
                login_script: self.here(linux_login_script_with(&self.env(), &self.scope)),
            })
        }

        /// agentpc's own scripts, as if over a connection of their own.
        async fn bash(&self, script: &str) -> std::process::Output {
            tokio::process::Command::new("bash")
                .args(["-c", script])
                .env("HOME", &self.dir)
                .stdin(Stdio::null())
                .output()
                .await
                .unwrap()
        }

        async fn run_with(
            &self,
            command: &str,
            secs: u64,
            signal: &CancelSignal,
        ) -> Result<(u64, Facts), u64> {
            self.run_routed(|| self.route(), command, secs, signal)
                .await
        }

        async fn run_routed<'r>(
            &'r self,
            route: impl Fn() -> Option<Route<'r>>,
            command: &str,
            secs: u64,
            signal: &CancelSignal,
        ) -> Result<(u64, Facts), u64> {
            let job = Job {
                since: Instant::now(),
                timeout: Duration::from_secs(secs),
                limits: Limits::DEFAULT,
                signal,
                script: |id, login: &Login, check| {
                    self.ids.lock().unwrap().push(id);
                    let late = std::mem::take(&mut *self.late.lock().unwrap());
                    let script = login.foreground(id, command, check, &self.env());
                    self.here(format!("{late}\n{script}"))
                },
                stop: |id, cause| async move {
                    let out = self.bash(&linux_stop_for(id, Some(cause))).await;
                    Cancel::from_stop(
                        out.status.code(),
                        false,
                        &String::from_utf8_lossy(&out.stdout),
                        45,
                    )
                },
                check: |id| async move {
                    let first = *self.check.lock().unwrap();
                    match first {
                        "BLIND" => return Probe::Failed(first.into()),
                        "DEAD" => return Probe::Unreachable(first.into()),
                        _ => {}
                    }
                    let said = self.bash(&format!("({})\n{first}", linux_move(id))).await;
                    Probe::parse(&String::from_utf8_lossy(&said.stdout))
                },
            };
            self.links.run(route, new_id(), new_id, job).await
        }

        async fn run_over<'r>(
            &'r self,
            route: impl Fn() -> Option<Route<'r>>,
            command: &str,
        ) -> Facts {
            let done = self
                .run_routed(route, command, 60, &CancelSignal::new())
                .await;
            done.expect("over a shared connection").1
        }

        async fn run(&self, command: &str) -> Facts {
            let done = self.run_with(command, 60, &CancelSignal::new()).await;
            done.expect("over a shared connection").1
        }

        /// The output of a command that must succeed.
        async fn say(&self, command: &str) -> String {
            let f = self.run(command).await;
            assert_eq!(
                (f.start, f.code),
                (Start::Seen, Some(0)),
                "{command}: {}",
                f.stderr.text()
            );
            f.stdout.text()
        }

        /// The sshd that serves the connection the next command is over: the parent of its
        /// login shell.
        async fn sshd_pid(&self) -> String {
            self.say("ps -o ppid= -p $(ps -o ppid= -p $PPID) | tr -d ' '")
                .await
        }
    }

    #[tokio::test]
    async fn commands_share_one_login_and_keep_their_own_results() {
        let Some(g) = Guest::new("").await else {
            return;
        };
        let first = g.sshd_pid().await;
        for i in 0..5 {
            let f = g
                .run(&format!(
                    "echo out{i}; echo 'err'\"$AGENTPC_JOB\" >&2; exit {i}"
                ))
                .await;
            assert_eq!(f.code, Some(i));
            assert_eq!(f.stdout.text(), format!("out{i}"));
            assert!(f.stderr.text().starts_with("err") && f.stderr.text().len() > 3);
        }
        // Its text reaches bash as it is, and shows in no other process than its own.
        let odd =
            "printf %s 'a\\x41 $HOME `b` \u{e9}\u{1f980}'; printf '|%s' \"tail \"; exit 0\n\n";
        assert_eq!(g.say(odd).await, "a\\x41 $HOME `b` \u{e9}\u{1f980}|tail");
        assert_eq!(g.say("pgrep -fc no-such-process-xyzzy; true").await, "1");
        // A payload that ends its parent, or itself, still leaves its session able to say so.
        assert_eq!(g.run("kill -9 $$").await.code, Some(137));
        assert_eq!(g.run("kill $PPID; sleep 5").await.code, Some(143));
        assert_eq!(g.sshd_pid().await, first, "all on one connection");
    }

    #[tokio::test]
    async fn a_changed_group_file_or_login_setup_means_a_new_login_for_the_very_next_command() {
        let Some(g) = Guest::new("").await else {
            return;
        };
        let first = g.sshd_pid().await;
        assert_eq!(g.sshd_pid().await, first);
        // As usermod does it: a new file in its place; as an editor may: in place.
        let ran = g.dir.join("ran");
        let count = format!(
            "echo x >> {}; ps -o ppid= -p $(ps -o ppid= -p $PPID) | tr -d ' '",
            ran.display()
        );
        g.say(&format!(
            "d={}; echo 'docker:x:9:agent' > $d/new && mv $d/new $d/group",
            g.dir.display()
        ))
        .await;
        let second = g.say(&count).await;
        assert_ne!(second, first, "the login from before the change");
        // That login began right after the change, so it may have missed it: not used again.
        let third = g.say(&count).await;
        assert_ne!(third, second);
        assert_eq!(
            std::fs::read_to_string(&ran).unwrap(),
            "x\nx\n",
            "each ran once"
        );
        // Once the change is old, logins are shared again.
        old(&g.dir.join("group"));
        g.say("true").await;
        let settled = g.sshd_pid().await;
        assert_eq!(g.sshd_pid().await, settled);
    }

    #[tokio::test]
    async fn more_commands_than_a_connection_takes_run_side_by_side() {
        let Some(g) = Guest::new("").await else {
            return;
        };
        let begun = Instant::now();
        let all = futures::future::join_all((0..30).map(|i| {
            let g = &g;
            async move { g.say(&format!("sleep 3; echo {i}")).await }
        }));
        for (i, said) in all.await.iter().enumerate() {
            assert_eq!(*said, i.to_string());
        }
        assert!(
            begun.elapsed() < Duration::from_secs(30),
            "{:?}",
            begun.elapsed()
        );
        let masters = g.links.0.lock().unwrap()[&g.dir].masters.len();
        assert_eq!(masters, 4, "30 commands, 8 to a connection");
    }

    #[tokio::test]
    async fn a_command_with_no_place_left_takes_the_first_one_that_comes_free() {
        let Some(g) = Guest::new("").await else {
            return;
        };
        let sshd = g.sshd_pid().await;
        let short = tokio::time::Instant::now();
        let held = futures::future::join_all((1..SESSIONS).map(|_| g.run("sleep 6")));
        let late = async {
            tokio::time::sleep(Duration::from_millis(300)).await;
            // The last place, given up while the next command's connection is held up at login.
            let last = g.run("sleep 0.7");
            let next = async {
                tokio::time::sleep(Duration::from_millis(200)).await;
                let route = || {
                    Some(Route {
                        login_script: "sleep 20".into(),
                        ..g.route()?
                    })
                };
                g.run_over(route, "ps -o ppid= -p $(ps -o ppid= -p $PPID) | tr -d ' '")
                    .await
            };
            let (_, next) = tokio::join!(last, next);
            assert_eq!(next.stdout.text(), sshd);
            assert!(
                short.elapsed() < Duration::from_secs(5),
                "{:?}",
                short.elapsed()
            );
        };
        tokio::join!(held, late);
    }

    #[tokio::test]
    async fn a_silent_connection_costs_a_wait_but_no_second_run() {
        let Some(g) = Guest::new("").await else {
            return;
        };
        let sshd = g.sshd_pid().await;
        // A command under way there is left alone.
        let ran = g.dir.join("ran");
        let other = format!("sleep 1; echo other; echo o >> {}", ran.display());
        let (other, ()) = tokio::join!(g.run(&other), async {
            tokio::time::sleep(Duration::from_millis(400)).await;
            g.bash(&format!("kill -STOP {sshd}")).await;
            let begun = Instant::now();
            assert_eq!(
                g.say(&format!("echo x >> {}; echo ok", ran.display()))
                    .await,
                "ok"
            );
            assert!(begun.elapsed() >= QUIET && begun.elapsed() < Duration::from_secs(20));
            assert_ne!(g.sshd_pid().await, sshd, "nor used by the next one");
            // The guest comes back, and with it the request it had been sent.
            g.bash(&format!("kill -CONT {sshd}")).await;
        });
        assert_eq!(
            (other.code, other.stdout.text().as_str()),
            (Some(0), "other")
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
        let ran = std::fs::read_to_string(&ran).unwrap();
        assert_eq!(ran.matches('x').count(), 1, "{ran}");
        assert_eq!(ran.matches('o').count(), 1, "{ran}");
    }

    #[tokio::test]
    async fn a_broken_connection_is_reported_for_what_ran_and_replaced_for_what_comes_next() {
        let Some(g) = Guest::new("").await else {
            return;
        };
        let sshd = g.sshd_pid().await;
        let (lost, ()) = tokio::join!(g.run("echo begun; sleep 2"), async {
            tokio::time::sleep(Duration::from_millis(500)).await;
            g.bash(&format!("kill -9 {sshd}")).await;
        });
        assert_eq!((lost.start, lost.code), (Start::Seen, Some(255)));
        assert_eq!(
            lost.probe,
            Some(Probe::Running),
            "it started, so it is never run again"
        );
        assert!(!lost.needs_another_connection());
        assert_eq!(g.say("echo next").await, "next");
    }

    #[tokio::test]
    async fn stopping_one_command_leaves_the_others_on_its_connection_alone() {
        let Some(g) = Guest::new("").await else {
            return;
        };
        let sshd = g.sshd_pid().await;
        let signal = CancelSignal::new();
        let (kept, timed, cancelled, ()) = tokio::join!(
            g.say("sleep 6; echo kept"),
            g.run_with("echo part; sleep 100", 1, &signal),
            g.run_with("sleep 100", 60, &signal),
            async {
                tokio::time::sleep(Duration::from_millis(500)).await;
                signal.fire(crate::execution::CancelSource::Request);
            }
        );
        assert_eq!(kept, "kept");
        for (f, text) in [(timed.unwrap().1, "part"), (cancelled.unwrap().1, "")] {
            assert_eq!(f.cancel, Some(Cancel::Stopped { exited: None }));
            assert_eq!(f.stdout.text(), text);
        }
        assert_eq!(g.sshd_pid().await, sshd);
    }

    #[tokio::test]
    async fn output_is_whole_however_much_there_is_and_a_child_holds_only_its_own() {
        let Some(g) = Guest::new("").await else {
            return;
        };
        let never = CancelSignal::new();
        let sums = futures::future::join_all((0..4).map(|_| g.run("seq 1 1000000")));
        let (sums, held) = tokio::join!(sums, g.run_with("sleep 100 & echo $!", 5, &never));
        for f in sums {
            assert_eq!((f.code, f.stdout.total), (Some(0), 6_888_896));
        }
        let held = held.unwrap().1;
        assert!(held.timed_out);
        assert_eq!(held.cancel, Some(Cancel::Stopped { exited: Some(0) }));
        assert!(!held.stdout.text().is_empty());
    }

    #[tokio::test]
    async fn a_retired_connection_ends_with_its_last_command_and_leaves_nothing() {
        let Some(g) = Guest::new("").await else {
            return;
        };
        let sshd = g.sshd_pid().await;
        let (said, ()) = tokio::join!(g.say("sleep 1; echo done"), async {
            tokio::time::sleep(Duration::from_millis(300)).await;
            g.links.retire(&g.dir, Instant::now());
        });
        assert_eq!(said, "done");
        for _ in 0..100 {
            let left = g.bash(&format!("kill -0 {sshd}")).await.status.success();
            let sockets = g.links.0.lock().unwrap()[&g.dir]
                .masters
                .iter()
                .any(|m| m.socket.exists());
            if !left && !sockets {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("its sshd or socket is still there");
    }

    #[tokio::test]
    async fn a_guest_whose_logins_cannot_be_shared_is_asked_again_only_if_that_may_change() {
        let Some(mut g) = Guest::new("").await else {
            return;
        };
        let ran = g.dir.join("ran");
        let count = format!("echo x >> {}", ran.display());
        for (why, for_good) in [("scope", false), ("accounts", true)] {
            let works = std::mem::replace(&mut g.scope, format!("no {why}"));
            assert!(g.run_with(&count, 60, &CancelSignal::new()).await.is_err());
            assert!(!ran.exists(), "nothing of it ran");
            // Not even tried again for now, whatever is right by then.
            g.scope = works;
            let begun = Instant::now();
            assert!(g.run_with(&count, 60, &CancelSignal::new()).await.is_err());
            assert!(begun.elapsed() < Duration::from_millis(100));
            let past = Instant::now();
            g.links.0.lock().unwrap().get_mut(&g.dir).unwrap().pause = Some(past);
            let again = g.run_with("true", 60, &CancelSignal::new()).await;
            assert_eq!(again.is_err(), for_good, "{why}");
            g.links.retire(&g.dir, Instant::now());
        }
    }

    #[tokio::test]
    async fn a_login_that_never_stops_printing_is_dropped() {
        let Some(g) = Guest::new("").await else {
            return;
        };
        let route = || {
            Some(Route {
                login_script: "exec tr '\\0' a < /dev/zero".into(),
                ..g.route()?
            })
        };
        let begun = Instant::now();
        let none = g.run_routed(route, "true", 60, &CancelSignal::new()).await;
        assert!(none.is_err());
        assert!(begun.elapsed() < LOGIN_LIMIT / 2, "{:?}", begun.elapsed());
    }

    #[tokio::test]
    async fn sessions_the_guest_refuses_cost_no_connection_and_no_second_try_once_known() {
        // The login and one command fewer than are sent at once.
        let Some(g) = Guest::new("-o MaxSessions=8").await else {
            return;
        };
        g.say("true").await;
        // As if a login took long, which is how long a refusal may last.
        g.links.0.lock().unwrap()[&g.dir].masters[0]
            .in_use
            .lock()
            .unwrap()
            .took = Duration::from_secs(5);
        let all = futures::future::join_all((0..SESSIONS).map(|_| async {
            for _ in 0..25 {
                g.say("true").await;
            }
        }));
        all.await;
        let masters = g.links.0.lock().unwrap()[&g.dir].masters.len();
        assert_eq!(masters, 1, "the one connection was enough");

        // The login takes the only session there is.
        let Some(g) = Guest::new("-o MaxSessions=1").await else {
            return;
        };
        let ran = g.dir.join("ran");
        let count = format!("echo x >> {}", ran.display());
        assert!(g.run_with(&count, 60, &CancelSignal::new()).await.is_err());
        let begun = Instant::now();
        assert!(g.run_with(&count, 60, &CancelSignal::new()).await.is_err());
        assert!(begun.elapsed() < Duration::from_millis(100));
        assert!(!ran.exists(), "nothing of it ran");
    }

    #[tokio::test]
    async fn a_late_command_that_agentpc_moved_is_not_taken_for_a_cancelled_one() {
        let Some(g) = Guest::new("").await else {
            return;
        };
        g.say("true").await;
        let ran = g.dir.join("ran");
        let count = format!("echo x >> {}; echo ok", ran.display());
        // Its shell gets going after the check has kept it from starting, and before the check
        // is back to say so.
        *g.late.lock().unwrap() = format!("sleep {}", QUIET.as_secs_f64() + 1.0);
        *g.check.lock().unwrap() = "sleep 2.5";
        assert_eq!(g.say(&count).await, "ok");
        assert_eq!(std::fs::read_to_string(&ran).unwrap(), "x\n", "once");
        let id = g.ids.lock().unwrap()[1];
        let left = |e: &str| g.dir.join(format!("agentpc-bg/{id}.{e}")).exists();
        assert!(left("cancel") && !left("fg") && !left("pid") && !left("proof"));
    }

    #[tokio::test]
    async fn stopping_a_command_that_has_not_started_yet_wins_over_moving_it() {
        let Some(g) = Guest::new("").await else {
            return;
        };
        g.say("true").await;
        let ran = g.dir.join("ran");
        let count = format!("echo x >> {}", ran.display());
        *g.late.lock().unwrap() = format!("sleep {}", QUIET.as_secs_f64() + 1.5);
        let (f, ()) = tokio::join!(g.run(&count), async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            let id = *g.ids.lock().unwrap().last().unwrap();
            let said = g.bash(&linux_stop_for(id, None)).await;
            assert_eq!(said.status.code(), Some(3), "nothing recorded yet");
        });
        assert_eq!((f.start, f.code), (Start::Absent, Some(98)));
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(!ran.exists(), "neither here nor over another connection");
    }

    #[tokio::test]
    async fn a_slow_guest_that_cannot_be_checked_still_finishes_the_command() {
        let Some(g) = Guest::new("").await else {
            return;
        };
        g.say("true").await;
        *g.late.lock().unwrap() = format!("sleep {}", QUIET.as_secs_f64() + 2.0);
        *g.check.lock().unwrap() = "BLIND";
        let f = g.run("echo done").await;
        assert_eq!((f.start, f.code), (Start::Seen, Some(0)));
        assert_eq!(f.stdout.text(), "done");
    }

    #[tokio::test]
    async fn a_command_to_a_vm_that_cannot_be_reached_is_given_up_long_before_its_timeout() {
        let Some(g) = Guest::new("").await else {
            return;
        };
        let sshd = g.sshd_pid().await;
        *g.late.lock().unwrap() = "sleep 20".into();
        *g.check.lock().unwrap() = "DEAD";
        let begun = Instant::now();
        let f = g.run("echo late").await;
        assert!(matches!(f.probe, Some(Probe::Unreachable(_))), "{f:?}");
        assert!(!f.timed_out && begun.elapsed() < QUIET * 3);
        *g.check.lock().unwrap() = "";
        assert_ne!(g.sshd_pid().await, sshd, "nor used by the next one");
    }

    #[tokio::test]
    async fn a_timeout_longer_than_the_clock_can_say_is_none() {
        let Some(g) = Guest::new("").await else {
            return;
        };
        let done = g.run_with("true", u64::MAX, &CancelSignal::new()).await;
        assert_eq!(done.unwrap().1.code, Some(0));
    }

    #[tokio::test]
    async fn a_command_cancelled_or_out_of_time_while_connecting_sends_nothing() {
        let Some(g) = Guest::new("").await else {
            return;
        };
        let ran = g.dir.join("ran");
        let command = format!("echo x >> {}", ran.display());
        let signal = CancelSignal::new();
        signal.fire(crate::execution::CancelSource::Request);
        let (_, f) = g.run_with(&command, 60, &signal).await.unwrap();
        assert!(f.request_cancelled.is_some() && f.cancel == Some(Cancel::NotStarted));
        let (_, f) = g.run_with(&command, 0, &CancelSignal::new()).await.unwrap();
        assert!(f.timed_out && f.cancel == Some(Cancel::NotStarted));
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(!ran.exists());
    }
}
