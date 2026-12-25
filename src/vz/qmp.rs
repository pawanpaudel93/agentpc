//! The control socket of a macOS VM's helper: the part of QEMU's QMP protocol that agentpc
//! uses, so `qemu::Qmp` and everything built on it drives both kinds of VM the same way.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

/// What the socket controls. Calls come from one thread per connection and may block.
pub trait Machine: Send + Sync + 'static {
    /// QEMU's names: `running`, `paused`, …
    fn status(&self) -> String;
    fn pause(&self) -> Result<()>;
    fn resume(&self) -> Result<()>;
    /// Write the paused machine's memory and device state to `to`.
    fn save(&self, to: &Path) -> Result<()>;
    /// Ask the guest to shut down; returns at once.
    fn powerdown(&self) -> Result<()>;
    /// Stop the machine at once and end the helper, after the reply is on its way.
    fn quit(&self);
    /// The display as PNG.
    fn screenshot(&self) -> Result<Vec<u8>>;
    /// A human-monitor command, answered by the VM's network (`hostfwd_add`, `info usernet`).
    fn monitor(&self, line: &str) -> Result<String>;
}

/// Where the last `migrate` (saving or restoring the machine's state) stands.
#[derive(Clone, Debug)]
enum Migration {
    None,
    Active,
    Completed,
    Failed(String),
}

struct Server {
    machine: Arc<dyn Machine>,
    migration: Mutex<Migration>,
}

/// Serve `listener` on threads of its own. `restored` says that the machine was started from
/// saved state, which QEMU reports as a completed migration.
pub fn serve(listener: UnixListener, machine: Arc<dyn Machine>, restored: bool) {
    let server = Arc::new(Server {
        machine,
        migration: Mutex::new(if restored {
            Migration::Completed
        } else {
            Migration::None
        }),
    });
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let server = server.clone();
            std::thread::spawn(move || {
                // A client that hangs up mid-reply is its own problem.
                let _ = server.client(stream);
            });
        }
    });
}

impl Server {
    fn client(self: &Arc<Self>, stream: UnixStream) -> Result<()> {
        let mut out = stream.try_clone()?;
        writeln!(
            out,
            "{}",
            json!({"QMP": {"version": {"package": "agentpc"}, "capabilities": []}})
        )?;
        for line in BufReader::new(stream).lines() {
            let line = line?;
            if line.trim().is_empty() {
                continue;
            }
            let request: Value = serde_json::from_str(&line).unwrap_or_default();
            let command = request["execute"].as_str().unwrap_or_default();
            let mut reply = match self.execute(command, &request["arguments"]) {
                Ok(v) => json!({ "return": v }),
                Err(e) => json!({"error": {"class": "GenericError", "desc": format!("{e:#}")}}),
            };
            if let Some(id) = request.get("id") {
                reply["id"] = id.clone();
            }
            writeln!(out, "{reply}")?;
            if command == "quit" {
                out.flush()?;
                self.machine.quit();
            }
        }
        Ok(())
    }

    fn execute(self: &Arc<Self>, command: &str, args: &Value) -> Result<Value> {
        let done = json!({});
        match command {
            // The VNC server is started with the VM's password; `quit` runs after its reply.
            // Saving to a file has no bandwidth cap to lift.
            "qmp_capabilities" | "set_password" | "migrate-set-parameters" | "quit" => Ok(done),
            "query-status" => {
                let status = self.machine.status();
                Ok(json!({"running": status == "running", "status": status}))
            }
            "stop" => self.machine.pause().map(|()| done),
            "cont" => self.machine.resume().map(|()| done),
            "system_powerdown" => self.machine.powerdown().map(|()| done),
            "migrate" => {
                let to = args["uri"]
                    .as_str()
                    .and_then(|u| u.strip_prefix("file:"))
                    .context("only file: migration is supported")?
                    .to_string();
                {
                    let mut migration = self.migration.lock().unwrap();
                    if matches!(*migration, Migration::Active) {
                        bail!("a save is already in progress");
                    }
                    *migration = Migration::Active;
                }
                let server = self.clone();
                std::thread::spawn(move || {
                    let end = match server.machine.save(Path::new(&to)) {
                        Ok(()) => Migration::Completed,
                        Err(e) => Migration::Failed(format!("{e:#}")),
                    };
                    *server.migration.lock().unwrap() = end;
                });
                Ok(done)
            }
            "query-migrate" => Ok(match self.migration.lock().unwrap().clone() {
                Migration::None => done,
                Migration::Active => json!({"status": "active"}),
                Migration::Completed => json!({"status": "completed"}),
                Migration::Failed(why) => json!({"status": "failed", "error-desc": why}),
            }),
            "screendump" => {
                let to = args["filename"]
                    .as_str()
                    .context("screendump needs a filename")?;
                std::fs::write(to, self.machine.screenshot()?)
                    .with_context(|| format!("write {to}"))?;
                Ok(done)
            }
            "human-monitor-command" => {
                let line = args["command-line"]
                    .as_str()
                    .context("human-monitor-command needs a command-line")?;
                Ok(json!(self.machine.monitor(line)?))
            }
            other => bail!("The command {other} has not been found"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::instance::{Image, Instance};
    use std::sync::atomic::{AtomicBool, Ordering};

    #[derive(Default)]
    struct Fake {
        paused: AtomicBool,
        quit: AtomicBool,
        powerdown: AtomicBool,
        cant_save: AtomicBool,
    }

    impl Machine for Fake {
        fn status(&self) -> String {
            if self.paused.load(Ordering::SeqCst) {
                "paused".into()
            } else {
                "running".into()
            }
        }
        fn pause(&self) -> Result<()> {
            self.paused.store(true, Ordering::SeqCst);
            Ok(())
        }
        fn resume(&self) -> Result<()> {
            self.paused.store(false, Ordering::SeqCst);
            Ok(())
        }
        fn save(&self, to: &Path) -> Result<()> {
            if !self.paused.load(Ordering::SeqCst) {
                bail!("not paused");
            }
            if self.cant_save.load(Ordering::SeqCst) {
                bail!("{} (some device)", crate::vz::CANT_SAVE);
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
            Ok(std::fs::write(to, b"ram")?)
        }
        fn powerdown(&self) -> Result<()> {
            self.powerdown.store(true, Ordering::SeqCst);
            Ok(())
        }
        fn quit(&self) {
            self.quit.store(true, Ordering::SeqCst);
        }
        fn screenshot(&self) -> Result<Vec<u8>> {
            Ok(b"png".to_vec())
        }
        fn monitor(&self, line: &str) -> Result<String> {
            Ok(format!("ran {line}\r\n"))
        }
    }

    /// agentpc's own client, used exactly as for a QEMU VM, against this server.
    #[test]
    fn agentpc_drives_it_like_qemu() {
        use crate::qemu;
        let dir = std::env::temp_dir().join(format!("agentpc-vzqmp-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // On Linux a macOS VM runs in QEMU, with rules of its own (below).
        let name = if crate::host::MACOS {
            "macos-26"
        } else {
            "ubuntu-24.04"
        };
        let image: Image = name.parse().unwrap();
        let mut inst = Instance {
            name: "vm".into(),
            os: image.os,
            image,
            slot: 1,
            dir: dir.clone(),
        };
        let socket = inst.qmp_socket();
        std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
        let _ = std::fs::remove_file(&socket);
        let fake = Arc::new(Fake::default());
        serve(UnixListener::bind(&socket).unwrap(), fake.clone(), true);

        assert_eq!(qemu::status(&inst), Some(qemu::RunState::Running));
        let mut q = qemu::Qmp::connect(&inst).unwrap();
        assert_eq!(
            q.execute("query-migrate", None).unwrap()["status"],
            "completed"
        );
        assert_eq!(q.hmp("info usernet").unwrap(), "ran info usernet");
        let err = q.execute("nope", None).unwrap_err().to_string();
        assert!(err.contains("nope"), "{err}");

        // A checkpoint: pause, save, copy the disk while paused, run on.
        let (state, seen) = (dir.join("state"), AtomicBool::new(false));
        qemu::checkpoint(&inst, &mut q, &state, |_| {
            seen.store(fake.paused.load(Ordering::SeqCst), Ordering::SeqCst);
            Ok(())
        })
        .unwrap();
        assert!(
            seen.load(Ordering::SeqCst),
            "the disk is copied while paused"
        );
        assert_eq!(std::fs::read(&state).unwrap(), b"ram");
        assert_eq!(qemu::status(&inst), Some(qemu::RunState::Running));

        // A save that fails is reported, and the machine still runs on.
        let bad = dir.join("no/such/dir/state");
        let err = qemu::checkpoint(&inst, &mut q, &bad, |_| Ok(())).unwrap_err();
        assert!(format!("{err:#}").contains("saving vm failed"), "{err:#}");
        assert_eq!(qemu::status(&inst), Some(qemu::RunState::Running));

        assert!(!crate::vz::cant_save(&err), "it may work the next time");

        // Where memory can't be saved at all, the disk still is, paused.
        fake.cant_save.store(true, Ordering::SeqCst);
        let (none, seen) = (dir.join("none"), AtomicBool::new(false));
        qemu::checkpoint(&inst, &mut q, &none, |_| {
            seen.store(fake.paused.load(Ordering::SeqCst), Ordering::SeqCst);
            Ok(())
        })
        .unwrap();
        assert!(seen.load(Ordering::SeqCst) && !none.exists());
        assert_eq!(qemu::status(&inst), Some(qemu::RunState::Running));
        assert!(crate::vz::cant_save(
            &qemu::save_state(&inst, &none).unwrap_err()
        ));

        // In QEMU, macOS's memory isn't saved before its image has a snapshot that worked.
        if !crate::host::MACOS {
            fake.cant_save.store(false, Ordering::SeqCst);
            inst.image = "macos-26".parse().unwrap();
            inst.os = inst.image.os;
            let seen = AtomicBool::new(false);
            qemu::checkpoint(&inst, &mut q, &none, |_| {
                seen.store(fake.paused.load(Ordering::SeqCst), Ordering::SeqCst);
                Ok(())
            })
            .unwrap();
            assert!(seen.load(Ordering::SeqCst) && !none.exists());
            assert_eq!(qemu::status(&inst), Some(qemu::RunState::Running));
        }

        q.execute("system_powerdown", None).unwrap();
        assert!(fake.powerdown.load(Ordering::SeqCst));
        q.execute("quit", None).unwrap();
        for _ in 0..100 {
            if fake.quit.load(Ordering::SeqCst) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(fake.quit.load(Ordering::SeqCst));
        let _ = std::fs::remove_file(&socket);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
