//! The scripts agentpc runs in a macOS guest, run for real by this machine's bash: on a Mac
//! (CI) by its own bash 3.2 and tools, elsewhere with stand-ins for the few that differ
//! (`sysctl`, BSD `stat`, `ps -E`, `sudo`).

#[allow(dead_code)]
#[path = "../src/execution.rs"]
mod execution;
#[allow(dead_code)]
#[path = "../src/jobs.rs"]
mod jobs;
#[allow(dead_code)]
#[path = "../src/readiness.rs"]
mod readiness;

use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use base64::Engine;
use execution::*;
use jobs::*;

const SYSCTL: &str = r#"#!/bin/bash
[ "$*" = "-n kern.bootsessionuuid" ] && cat "$HOME/boot"
"#;

const STAT: &str = r#"#!/bin/bash
l=; [ "$1" = -L ] && { l=-L; shift; }
[ "$1" = -f ] || exit 1
f=$(printf %s "$2" | sed 's/%z/%s/; s/%m/%Y/')
PATH=/usr/bin:/bin exec stat $l -c "$f" "$3"
"#;

const PS: &str = r#"#!/bin/bash
[ "$1" = -axEww ] || PATH=/usr/bin:/bin exec ps "$@"
for d in /proc/[0-9]*; do
  echo "${d#/proc/} $(tr '\0\n' '  ' < $d/cmdline) $(tr '\0\n' '  ' < $d/environ)"
done 2>/dev/null
"#;

/// The real one would drop the PATH that leads to these stand-ins.
const SUDO: &str = r#"#!/bin/bash
[ "$1" = -n ] && shift
exec "$@"
"#;

/// A directory standing for a macOS VM's home.
struct Mac(PathBuf);

impl Drop for Mac {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl Mac {
    fn new(name: &str) -> Self {
        use std::os::unix::fs::PermissionsExt;
        let home = std::env::temp_dir().join(format!("agentpc-mac-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(home.join("bin")).unwrap();
        if !cfg!(target_os = "macos") {
            for (tool, body) in [
                ("sysctl", SYSCTL),
                ("bsdstat", STAT),
                ("ps", PS),
                ("sudo", SUDO),
            ] {
                let p = home.join("bin").join(tool);
                std::fs::write(&p, body).unwrap();
                std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
        }
        let mac = Self(home);
        mac.boot("BOOT-A");
        mac
    }

    fn boot(&self, id: &str) {
        std::fs::write(self.0.join("boot"), format!("{id}\n")).unwrap();
    }

    fn command(&self, script: &str) -> Command {
        let script = if cfg!(target_os = "macos") {
            script.to_string()
        } else {
            script.replace("/usr/bin/stat ", "bsdstat ")
        };
        let mut c = Command::new("/bin/bash");
        c.args(["-c", &script]).env("HOME", &self.0).env(
            "PATH",
            format!("{}/bin:/usr/bin:/bin:/usr/sbin:/sbin", self.0.display()),
        );
        c
    }

    fn run(&self, script: &str) -> Output {
        self.command(script).output().unwrap()
    }

    fn file(&self, name: &str) -> PathBuf {
        self.0.join("agentpc-bg").join(name)
    }

    fn status(&self, id: u64) -> GuestReport {
        let r = jobs::Request::new("vm", id, 50, Duration::ZERO, None, "gen".into());
        let out = self.run(&macos_script(id, &r.query()));
        assert!(out.status.success(), "{}", stderr(&out));
        parse_report(&out.stdout)
            .unwrap_or_else(|e| panic!("{e}: {}\n{}", stdout(&out), stderr(&out)))
    }

    fn start(&self, id: u64, command: &str) {
        let b64 = base64::engine::general_purpose::STANDARD.encode(command);
        let out = self.run(&macos_background(id, &b64, "A=1"));
        assert!(out.status.success(), "{}", stderr(&out));
        let said = stdout(&out);
        let lines: Vec<&str> = said.lines().collect();
        assert_eq!(lines.len(), 2, "{said}");
        assert!(lines[0].parse::<u32>().is_ok(), "{said}");
        assert_eq!(lines[1], self.file(&format!("{id}.log")).to_string_lossy());
    }

    fn probe(&self, id: u64) -> Probe {
        Probe::parse(&stdout(&self.run(&macos_probe(id))))
    }
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}
fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < deadline, "{what} never happened");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn alive(pid: &str) -> bool {
    Command::new("bash")
        .args(["-c", r#"kill -0 "$1""#, "kill", pid.trim()])
        .stderr(Stdio::null())
        .status()
        .unwrap()
        .success()
}

/// Whether `ps -E` shows the environment of the system's own programs, by which a detached
/// process is found. Not on a Mac with System Integrity Protection, which macOS guests have off.
fn shows_environments() -> bool {
    if !cfg!(target_os = "macos") {
        return true;
    }
    let mut child = Command::new("/bin/sleep")
        .arg("30")
        .env("AGENTPC_TEST_MARK", "1")
        .spawn()
        .unwrap();
    let out = Command::new("ps")
        .args(["-Eww", "-o", "command=", "-p", &child.id().to_string()])
        .output()
        .unwrap();
    let _ = child.kill();
    let _ = child.wait();
    stdout(&out).contains("AGENTPC_TEST_MARK=1")
}

#[test]
fn every_script_parses() {
    let list = ListRequest::new("vm", Some(5), None).unwrap().query();
    for script in [
        macos_foreground(1, "echo 'a \"b\"'", "A=1"),
        macos_background(1, "ZWNobw==", "A=1"),
        macos_probe(1),
        macos_stop_script(1, false),
        macos_stop_script(1, true),
        macos_list_script(&list),
    ] {
        let out = Command::new("/bin/bash")
            .args(["-n", "-c", &script])
            .output()
            .unwrap();
        assert!(out.status.success(), "{}\n{script}", stderr(&out));
        // Nothing here exists on a Mac. (GC, shared with Linux, tolerates its absence.)
        for linux_only in ["systemd", "setsid", "/proc/", "pgrep -s"] {
            assert!(!script.contains(linux_only), "{linux_only}:\n{script}");
        }
    }
}

#[test]
fn a_foreground_run_keeps_its_streams_and_records_its_code() {
    let mac = Mac::new("fg");
    let command = "echo \"out $0 ${AGENTPC_CMD-unset} é 'q'\"; echo err >&2; exit 300";
    let out = mac.run(&macos_foreground(7, command, "A=1"));
    assert_eq!(out.status.code(), Some(300 & 0xff), "{}", stderr(&out));
    assert_eq!(stdout(&out), "out bash unset é 'q'\n");
    assert_eq!(stderr(&out), "\u{1e}agentpc-started:7\nerr\n");
    assert_eq!(mac.probe(7), Probe::Exited(300 & 0xff));
    assert_eq!(mac.status(7).state, JobState::Exited);
    // A tombstone keeps a late start from running; an unknown id gets one.
    assert_eq!(mac.probe(8), Probe::NotStarted);
    let out = mac.run(&macos_foreground(8, "echo ran", "A=1"));
    assert_eq!(stdout(&out), "");
}

/// One run in 32 also clears old records in the background; bash reported that job's end, too.
#[test]
fn clearing_old_records_adds_nothing_to_a_runs_output() {
    let mac = Mac::new("clear");
    let script = macos_foreground(14, "sleep 0.5; echo out", "A=1");
    let always = script.replace("$((RANDOM % 32))", "0");
    assert_ne!(script, always);
    let out = mac.run(&always);
    assert_eq!(stdout(&out), "out\n");
    assert_eq!(stderr(&out), "\u{1e}agentpc-started:14\n");
}

#[test]
fn a_background_job_runs_on_and_is_stopped_with_all_it_started() {
    let mac = Mac::new("bg");
    // `set -m` gives the second sleep a process group of its own, as a detached server has.
    mac.start(
        9,
        "echo hello; sleep 60 & echo $! > ~/child; set -m; sleep 60 & echo $! > ~/detached; wait",
    );
    wait_until("the job's children", || mac.0.join("detached").exists());
    let s = mac.status(9);
    assert_eq!(s.state, JobState::Running);
    assert_eq!(mac.probe(9), Probe::Running);
    let pid = |f: &str| std::fs::read_to_string(mac.0.join(f)).unwrap();
    let (child, detached) = (pid("child"), pid("detached"));
    assert!(alive(&child) && alive(&detached));

    let out = mac.run(&macos_stop_script(9, false));
    assert!(out.status.success(), "{}{}", stdout(&out), stderr(&out));
    assert!(stdout(&out).contains("stopped job 9"), "{}", stdout(&out));
    assert!(!alive(&child), "the child was left running");
    if shows_environments() {
        assert!(!alive(&detached), "the detached child was left running");
    } else {
        eprintln!("this Mac's `ps -E` hides the job's mark; its detached child isn't checked");
        let _ = Command::new("kill").arg(detached.trim()).status();
    }
    assert_eq!(mac.status(9).state, JobState::Stopped);
}

/// Processes that end between being listed and being looked at were waited for in vain.
#[test]
fn a_job_that_keeps_starting_short_processes_is_stopped() {
    let mac = Mac::new("busy");
    mac.start(
        13,
        "for i in 1 2 3 4; do (while :; do sleep 0.02; done) & done; echo up; wait",
    );
    wait_until("its output", || {
        std::fs::read_to_string(mac.file("13.log")).is_ok_and(|l| l.contains("up"))
    });
    let out = mac.run(&macos_stop_script(13, false));
    assert!(out.status.success(), "{}{}", stdout(&out), stderr(&out));
    assert_eq!(mac.status(13).state, JobState::Stopped);
}

#[test]
fn a_finished_job_reports_its_code_and_log() {
    let mac = Mac::new("done");
    mac.start(10, "echo one; echo two >&2; exit 4");
    wait_until("the exit record", || mac.file("10.exit").exists());
    let s = mac.status(10);
    assert_eq!((s.state, s.exit_code), (JobState::Exited, Some(4)));
    assert_eq!(s.data, b"one\ntwo\n");

    let q = ListRequest::new("vm", Some(5), None).unwrap().query();
    let out = mac.run(&macos_list_script(&q));
    let list =
        parse_list_report(&out.stdout, &q).unwrap_or_else(|e| panic!("{e}: {}", stderr(&out)));
    assert_eq!(list.entries.len(), 1);
    assert_eq!(list.entries[0].id, 10);
    assert_eq!(list.entries[0].state, JobState::Exited);
}

/// After a reboot the recorded pid can be anyone's: it is neither running nor stopped.
#[test]
#[cfg(not(target_os = "macos"))]
fn a_job_of_an_earlier_boot_is_never_signalled() {
    let mac = Mac::new("reboot");
    let mut other = Command::new("sleep").arg("60").spawn().unwrap();
    std::fs::create_dir_all(mac.0.join("agentpc-bg")).unwrap();
    std::fs::write(mac.file("11.log"), "").unwrap();
    std::fs::write(mac.file("11.pid"), other.id().to_string()).unwrap();
    let start = "set -- $(TZ=UTC0 LC_ALL=C ps -o lstart= -p $P); echo $1_$2_$3_$4_$5";
    let started = Command::new("bash")
        .args(["-c", start])
        .env("P", other.id().to_string())
        .output()
        .unwrap();
    std::fs::write(mac.file("11.proof"), format!("BOOT-A {}", stdout(&started))).unwrap();
    assert_eq!(
        mac.probe(11),
        Probe::Running,
        "the proof matches in this boot"
    );
    mac.boot("BOOT-B");
    assert_eq!(mac.probe(11), Probe::Gone);
    let out = mac.run(&macos_stop_script(11, false));
    assert!(stdout(&out).contains("not running"), "{}", stdout(&out));
    assert!(other.try_wait().unwrap().is_none(), "a stranger was killed");
    other.kill().unwrap();
    let _ = other.wait();
}

#[test]
fn a_cancelled_foreground_run_is_stopped() {
    let mac = Mac::new("cancel");
    let mut run = mac
        .command(&macos_foreground(12, "sleep 60", "A=1"))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    wait_until("the proof", || {
        std::fs::read_to_string(mac.file("12.proof")).is_ok_and(|p| p.ends_with('\n'))
    });
    let out = mac.run(&macos_stop_for(12, Some(StopCause::RequestCancelled)));
    let cancel = Cancel::from_stop(out.status.code(), false, &stdout(&out), 45);
    assert!(
        matches!(cancel, Cancel::Stopped { .. }),
        "{cancel:?} {}",
        stderr(&out)
    );
    run.wait().unwrap();
}

#[test]
fn the_service_probe_needs_no_gnu_timeout() {
    use readiness::*;
    let mac = Mac::new("probe");
    let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = server.local_addr().unwrap().port();
    let probe = |port: u16, protocol: &str| {
        let r = Request::new("vm", port.into(), Some(protocol), None, None, None, None).unwrap();
        let started = Instant::now();
        let out = mac.run(&macos_probe_script(&r.query(), Duration::from_secs(2)));
        let seen = parse_probe(&out.stdout, r.protocol)
            .unwrap_or_else(|e| panic!("{e}: {}{}", stdout(&out), stderr(&out)));
        (seen, started.elapsed())
    };
    assert_eq!(probe(port, "tcp").0.connect, Connect::Open);
    // Accepted by the backlog but never answered: cut off, not waited for.
    let (seen, took) = probe(port, "http");
    assert_eq!(seen.http, Some(HttpReply::NoResponse));
    assert!(took < Duration::from_secs(8), "{took:?}");
    drop(server);
    assert_eq!(probe(port, "tcp").0.connect, Connect::Refused);
    // A server on `localhost` there has only ::1. A machine without IPv6 shows at least that the
    // second address is tried, with another in its place.
    let v6 = std::net::TcpListener::bind("[::1]:0").ok();
    let second = if v6.is_some() { "::1" } else { "127.0.0.2" };
    let server = v6.unwrap_or_else(|| std::net::TcpListener::bind("127.0.0.2:0").unwrap());
    let port = server.local_addr().unwrap().port();
    let r = Request::new("vm", port.into(), Some("http"), None, None, None, None).unwrap();
    let script = macos_probe_script(&r.query(), Duration::from_secs(2));
    assert_eq!(script.matches(" ::1;").count(), 1);
    let out = mac.run(&script.replace(" ::1;", &format!(" {second};")));
    let seen = parse_probe(&out.stdout, r.protocol).unwrap();
    assert_eq!(seen.connect, Connect::Open);
    assert_eq!(seen.http, Some(HttpReply::NoResponse));
}

/// `diskutil` with the build's 80 GB disk as disk2, its Data volume at $ROOT/data and its EFI
/// partition at $ROOT/esp.
const DISKUTIL: &str = r#"#!/bin/bash
echo "$*" >>"$ROOT/calls"
case "$*" in
  "info disk0") echo "   Disk Size:                 67.1 MB (67108864 Bytes) (exactly 131072 512-Byte-Units)" ;;
  "info disk2") echo "   Disk Size:                 85.9 GB (85899345920 Bytes) (exactly 167772160 512-Byte-Units)" ;;
  "info disk3s5") echo "   Mount Point:               $ROOT/data" ;;
  "info disk2s1") echo "   Mount Point:               $ROOT/esp" ;;
  "apfs list") cat "$ROOT/apfs" ;;
  info*) echo "Could not find disk"; exit 1 ;;
esac
"#;

const APFS: &str = "|   +-> Volume disk3s1 0A\n|   |   APFS Volume Disk (Role):   disk3s1 (System)\n\
                    |   +-> Volume disk3s5 0B\n|   |   APFS Volume Disk (Role):   disk3s5 (Data)\n";

/// recovery.sh for `stage` in a stand-in for Recovery: what it left as `result`, and its log.
fn recovery(mac: &Mac, stage: &str) -> (String, String) {
    use std::os::unix::fs::PermissionsExt;
    let (root, media) = (mac.0.clone(), mac.0.join("media"));
    std::fs::create_dir_all(media.join("EFI/OC")).unwrap();
    std::fs::create_dir_all(media.join("EFI/BOOT")).unwrap();
    std::fs::create_dir_all(root.join("esp")).unwrap();
    let guests = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("guests/macos");
    for f in ["recovery.sh", "firstboot.sh", "firstboot.plist"] {
        std::fs::copy(guests.join(f), media.join(f)).unwrap();
    }
    for (f, body) in [
        ("stage", stage),
        ("ssh.pub", "key"),
        ("final.plist", "final"),
        ("EFI/OC/config.plist", "setup"),
        ("EFI/BOOT/BOOTx64.efi", "boot"),
        ("EFI/BOOT/.contentVisibility", "Disabled"),
    ] {
        std::fs::write(media.join(f), body).unwrap();
    }
    let none = "#!/bin/bash\n";
    for (tool, body) in [
        ("diskutil", DISKUTIL),
        ("shutdown", none),
        ("halt", none),
        ("chown", none),
        ("sleep", none),
    ] {
        let p = root.join("bin").join(tool);
        std::fs::write(&p, body).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let _ = std::fs::remove_dir(root.join("lock"));
    Command::new("/bin/bash")
        .arg(media.join("recovery.sh"))
        .env("PATH", format!("{}/bin:/usr/bin:/bin", root.display()))
        .env("ROOT", &root)
        .env("AGENTPC_ROOT", &root)
        .env("AGENTPC_LOCK", root.join("lock"))
        .status()
        .unwrap();
    let read = |f| std::fs::read_to_string(media.join(f)).unwrap_or_default();
    (read("result").trim().into(), read("log"))
}

#[test]
fn recovery_installs_macos_on_the_disk_of_the_given_size() {
    use std::os::unix::fs::PermissionsExt;
    let mac = Mac::new("install");
    let (result, log) = recovery(&mac, "install 1234");
    assert_eq!(result, "failed: no disk of 1234 bytes", "{log}");
    assert!(
        !std::fs::read_to_string(mac.0.join("calls"))
            .unwrap()
            .contains("erase")
    );

    let (result, _) = recovery(&mac, "install 85899345920");
    assert_eq!(result, "failed: Recovery has no macOS installer");

    let tools = mac.0.join("Install macOS Sequoia.app/Contents/Resources");
    std::fs::create_dir_all(&tools).unwrap();
    let tool = tools.join("startosinstall");
    std::fs::write(&tool, "#!/bin/bash\necho \"$*\" >\"$ROOT/installed\"\n").unwrap();
    std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
    let (result, _) = recovery(&mac, "install 85899345920");
    assert_eq!(result, "failed: the macOS installer did not restart the VM");
    let calls = std::fs::read_to_string(mac.0.join("calls")).unwrap();
    assert!(
        calls.contains("eraseDisk APFS Macintosh HD GPT disk2\n"),
        "{calls}"
    );
    assert_eq!(
        std::fs::read_to_string(mac.0.join("installed")).unwrap(),
        "--agreetolicense --volume /Volumes/Macintosh HD\n"
    );
}

#[test]
fn recovery_sets_up_the_installed_system() {
    let mac = Mac::new("configure");
    std::fs::write(mac.0.join("apfs"), "").unwrap();
    let configure = || recovery(&mac, "configure 85899345920");
    assert_eq!(configure().0, "incomplete: no Data volume");
    std::fs::write(mac.0.join("apfs"), APFS).unwrap();
    assert_eq!(configure().0, "incomplete: no user database");

    let data = mac.0.join("data");
    std::fs::create_dir_all(data.join("private/var/db/dslocal/nodes/Default/users")).unwrap();
    let (result, log) = configure();
    assert_eq!(result, "ok", "{log}");
    for f in [
        "data/private/var/db/.AppleSetupDone",
        "data/private/var/db/agentpc/firstboot.sh",
        "data/private/var/db/agentpc/ssh.pub",
        "data/Library/LaunchDaemons/com.agentpc.firstboot.plist",
        "esp/EFI/BOOT/BOOTx64.efi",
        "esp/EFI/BOOT/.contentVisibility",
    ] {
        assert!(mac.0.join(f).exists(), "{f}");
    }
    let config = std::fs::read_to_string(mac.0.join("esp/EFI/OC/config.plist")).unwrap();
    assert_eq!(config, "final");
}

/// The numbers macos.rs writes for a build on a Mac (`login_stamp`).
#[test]
fn the_first_boot_script_numbers_a_release_as_macos_does() {
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("guests/macos/firstboot.sh");
    let stamps = |version: &str, build: &str| {
        let out = Command::new("/bin/bash")
            .args(["-c", r#". "$0"; stamps "$1" "$2""#])
            .arg(&script)
            .args([version, build])
            .env("AGENTPC_SOURCE", "1")
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    };
    assert_eq!(stamps("27.0", "26A428"), "452984832 54539648");
    assert_eq!(stamps("15.7.3", "24G419"), "252117760 50738272");
    for build in ["24G419a", "24G5419", "", "G"] {
        assert_eq!(stamps("15.7.3", build), "", "{build}");
    }
}
