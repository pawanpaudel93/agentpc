//! ssh getting its connection from agentpc (src/dial.rs), with the real binary and the real ssh,
//! and a listener in the VM's place.
#![cfg(target_os = "linux")]

use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Stdio};

/// The first port of the VMs' SSH ports on Linux (`instance::SSH_BASE`).
const SSH_BASE: u16 = 23000;

#[test]
fn runs_from_a_folder_whose_name_is_not_utf8() {
    use std::os::unix::ffi::OsStrExt;
    let name = std::ffi::OsStr::from_bytes(b"caf\xe9/agentpc");
    let status = std::os::unix::process::CommandExt::arg0(
        &mut Command::new(env!("CARGO_BIN_EXE_agentpc")),
        name,
    )
    .arg("--version")
    .stdout(Stdio::null())
    .status()
    .unwrap();
    assert!(status.success());
}

#[test]
fn ssh_and_scp_reach_the_vm_through_agentpc() {
    let home = std::env::temp_dir().join(format!("agentpc-dial-test-{}", std::process::id()));
    let vm = home.join("instances/vm");
    std::fs::create_dir_all(&vm).unwrap();
    let guest = (SSH_BASE + 1000..)
        .find_map(|p| std::net::TcpListener::bind(("127.0.0.1", p)).ok())
        .unwrap();
    let slot = guest.local_addr().unwrap().port() - SSH_BASE;
    std::fs::write(vm.join("image"), "ubuntu-24.04").unwrap();
    std::fs::write(vm.join("slot"), slot.to_string()).unwrap();
    // The binary's path needs quoting; the shell in the user's $SHELL doesn't work.
    let exe = home.join("agent pc's 100%h");
    std::fs::copy(env!("CARGO_BIN_EXE_agentpc"), &exe).unwrap();
    // Says what ssh and scp were started with, then is them. (scp starts ssh by its full path.)
    let bin = home.join("bin");
    std::fs::create_dir(&bin).unwrap();
    let path = std::env::var("PATH").unwrap();
    for name in ["ssh", "scp"] {
        let said = home.join("said");
        let script = format!(
            "#!/bin/sh\necho \"$@\" >>'{}'\nPATH='{path}' exec {name} -F none \"$@\"\n",
            said.display()
        );
        std::fs::write(bin.join(name), script).unwrap();
        let mode = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(bin.join(name), mode).unwrap();
    }

    for (args, dialled) in [
        (["ssh", "vm", "true"], false),
        (["cp", "vm:file", "/tmp/"], true),
    ] {
        let mut agentpc = Command::new(&exe)
            .args(args)
            .env("AGENTPC_HOME", &home)
            .env("PATH", format!("{}:{path}", bin.display()))
            .env("SHELL", "/bin/false")
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // A wait with an end: a connection that never comes must not hang the test.
        guest.set_nonblocking(true).unwrap();
        let mut conn = (0..100).find_map(|_| {
            std::thread::sleep(std::time::Duration::from_millis(100));
            guest.accept().ok()
        });
        let mut hello = [0; 8];
        if let Some((conn, _)) = &mut conn {
            conn.set_nonblocking(false).unwrap();
            conn.read_exact(&mut hello).unwrap();
        }
        drop(conn);
        let mut said = String::new();
        let _ = agentpc.stderr.take().unwrap().read_to_string(&mut said);
        agentpc.wait().unwrap();
        assert_eq!(&hello, b"SSH-2.0-", "{args:?}: {said}");
        let argv = std::fs::read_to_string(home.join("said")).unwrap();
        assert!(argv.contains("ProxyUseFdpass=yes"), "{argv}");
        assert_eq!(!argv.contains("ProxyCommand=none"), dialled, "{argv}");
        std::fs::remove_file(home.join("said")).unwrap();
    }
    std::fs::remove_dir_all(&home).unwrap();
}
