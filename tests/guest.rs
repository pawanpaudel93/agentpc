//! Runs the guest scripts in src/guest.rs for real: the bash ones under local bash with a temp
//! HOME, the PowerShell ones under pwsh (when this machine has it) with stand-ins for the
//! Windows-only cmdlets. A test binary of its own, like tests/jobs.rs: it spawns processes,
//! which must not run beside the lock tests in the main binary.

#[allow(dead_code)]
#[path = "../src/guest.rs"]
mod guest;

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use guest::*;

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn tempdir() -> TempDir {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    let d = std::env::temp_dir().join(format!(
        "agentpc-guest-test-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::SeqCst)
    ));
    std::fs::create_dir_all(&d).unwrap();
    TempDir(d)
}

/// `script` under bash with `home` as HOME.
fn bash(home: &Path, script: &str) -> Output {
    Command::new("bash")
        .args(["-c", script])
        .env("HOME", home)
        .output()
        .unwrap()
}

/// `pwsh` with an `XDG_CACHE_HOME` of its own (never the user's `~/.cache`), as in
/// tests/jobs.rs. Keep the dir until the child has ended.
fn pwsh_command() -> (Command, TempDir) {
    let cache = tempdir();
    let mut cmd = Command::new("pwsh");
    cmd.env("XDG_CACHE_HOME", &cache.0);
    // pwsh on macOS reads its own arguments from the kernel to spot a login shell, and that
    // read fails now and then under load (errno 5, then SIGABRT). This variable skips it.
    cmd.env("__PWSH_LOGIN_CHECKED", "1");
    (cmd, cache)
}

fn have_pwsh() -> bool {
    let (mut cmd, _cache) = pwsh_command();
    let ok = cmd
        .args(["-NoProfile", "-Command", "exit 0"])
        .output()
        .is_ok();
    if !ok {
        eprintln!("no pwsh here; skipped");
    }
    ok
}

const PARSE: &str = "$e = $null; $t = $null; \
    [void][System.Management.Automation.Language.Parser]::ParseInput($env:AGENTPC_PS, [ref]$t, [ref]$e); \
    if ($e.Count) { $e | ForEach-Object { $_.ToString() }; exit 1 }";

fn parses_in_pwsh(script: &str) {
    let (mut cmd, _cache) = pwsh_command();
    let out = cmd
        .args(["-NoProfile", "-NonInteractive", "-Command", PARSE])
        .env("AGENTPC_PS", script)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{:?}\n{}\n{}\n{script}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// `stubs` then `script` then `tail`, under pwsh; (status ok, stdout).
fn pwsh_run(stubs: &str, script: &str, tail: &str, profile: Option<&Path>) -> (bool, String) {
    let (mut cmd, _cache) = pwsh_command();
    cmd.args(["-NoProfile", "-NonInteractive", "-Command"])
        .arg(format!("{stubs}\n{script}\n{tail}"));
    if let Some(p) = profile {
        cmd.env("USERPROFILE", p);
    }
    let out = cmd.output().unwrap();
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
    )
}

#[test]
fn the_linux_flush_is_sync_and_parses() {
    assert_eq!(LINUX_FLUSH, "sync");
    let out = Command::new("bash")
        .args(["-n", "-c", LINUX_FLUSH])
        .output()
        .unwrap();
    assert!(out.status.success());
}

#[test]
fn the_macos_flush_waits_for_the_data_volume() {
    let out = Command::new("bash")
        .args(["-n", "-c", MACOS_FLUSH])
        .output()
        .unwrap();
    assert!(out.status.success());
    // _IOW('A', 1, uint32_t): an ioctl that copies 4 bytes in.
    let sync_volume = 0x8000_0000u32 | 4 << 16 | u32::from(b'A') << 8 | 1;
    assert!(MACOS_FLUSH.contains(&format!("{sync_volume:#x}")));
    assert!(MACOS_FLUSH.contains(r#""/System/Volumes/Data""#));
    // Its perl really runs, up to the kernel's answer: the number is another call here, whose
    // failure perl reports as its own only if it got that far. On a Mac it needs root.
    if Command::new("perl").arg("-v").output().is_ok() {
        let home = tempdir();
        let script = MACOS_FLUSH
            .strip_prefix("sudo -n /usr/bin/")
            .expect("sudo runs perl");
        let out = bash(&home.0, script);
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success() || err.starts_with("sync: "), "{out:?}");
    }
}

/// A framework as an app holds it: its links are what its signature covers.
fn framework(at: &Path) {
    std::fs::create_dir_all(at.join("Versions/A")).unwrap();
    std::fs::write(at.join("Versions/A/F"), "code").unwrap();
    std::os::unix::fs::symlink("A", at.join("Versions/Current")).unwrap();
    std::os::unix::fs::symlink("Versions/Current/F", at.join("F")).unwrap();
}

fn is_framework(at: &Path) {
    let link = |p: &str| std::fs::read_link(at.join(p)).unwrap_or_else(|e| panic!("{p}: {e}"));
    assert_eq!(link("Versions/Current"), Path::new("A"));
    assert_eq!(link("F"), Path::new("Versions/Current/F"));
    assert_eq!(std::fs::read_to_string(at.join("F")).unwrap(), "code");
}

#[test]
fn folders_go_to_and_from_macos_with_their_links() {
    let home = tempdir();
    let home = &home.0;
    let odd = "It's -a $HOME \"dir\"";
    framework(&home.join(odd));
    let copy = |from: &str, to: &str, name: &str| {
        let script = format!(
            "cd \"$HOME\"; ( {} ) | ( {} )",
            pack_folder(from),
            unpack_folder(to, name)
        );
        bash(home, &script)
    };
    // As a new folder, then into that one under its name; from the home folder and by full path.
    for (from, to, name, made) in [
        (odd, "new one", "F", "new one"),
        (odd, "~/new one", "In.framework", "new one/In.framework"),
        ("~/new one/In.framework", "-dash", "F", "-dash"),
        ("-dash", "-dash/", "It's", "-dash/It's"),
        (&home.join(odd).to_string_lossy(), "empty/", "", "empty"),
    ] {
        let out = copy(from, to, name);
        assert!(out.status.success(), "{from} to {to}: {out:?}");
        is_framework(&home.join(made));
    }
    // Copied again: the links stay links.
    assert!(copy(odd, "~/new one", "In.framework").status.success());
    is_framework(&home.join("new one/In.framework"));
    // A parent that isn't there fails, as with scp.
    assert!(!copy(odd, "no/such/place", "F").status.success());
    assert!(!home.join("no").exists());

    for (path, folder) in [(odd, true), ("~", true), ("", true), ("nothing", false)] {
        let out = bash(home, &format!("cd \"$HOME\"; {}", is_folder(path)));
        assert_eq!(out.status.success(), folder, "{path:?}");
    }
}

/// What `scp -r` leaves of a folder copied over another, `merge_folder` must too.
#[cfg(target_os = "linux")]
#[test]
fn a_folder_is_merged_as_scp_would() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
    let home = tempdir();
    let home = &home.0;
    std::fs::create_dir_all(home.join("from/sub")).unwrap();
    for (f, text, mode) in [
        ("sub/f", "new", 0o755),
        ("run", "#!", 0o755),
        ("link", "through", 0o644),
        ("fixed", "text", 0o444),
    ] {
        std::fs::write(home.join("from").join(f), text).unwrap();
        let mode = std::fs::Permissions::from_mode(mode);
        std::fs::set_permissions(home.join("from").join(f), mode).unwrap();
    }
    let copy = |to: &str| {
        let unpack = merge_folder(to, "it's");
        let script = format!("cd \"$HOME\"; ( {} ) | ( {unpack} )", pack_folder("from"));
        let out = bash(home, &script);
        let said = String::from_utf8_lossy(&out.stderr).contains(FOR_SCP);
        (out.status.success(), said)
    };
    let read = |p: &str| std::fs::read_to_string(home.join(p)).unwrap();
    let mode = |p: &str| home.join(p).metadata().unwrap().permissions().mode() & 0o777;
    // As a new folder, and as one in a folder that is there.
    std::fs::create_dir(home.join("there")).unwrap();
    for (to, made) in [("new", "new"), ("~/there", "there/it's")] {
        assert_eq!(copy(to), (true, false), "{to}");
        assert_eq!(read(&format!("{made}/sub/f")), "new", "{to}");
        assert_eq!(mode(&format!("{made}/sub/f")) & 0o700, 0o700, "{to}");
    }
    // Over what is there: written in place, through links, and nothing else touched.
    let old = home.join("there/it's");
    std::fs::write(old.join("sub/f"), "a longer old text").unwrap();
    std::fs::set_permissions(old.join("sub/f"), std::fs::Permissions::from_mode(0o600)).unwrap();
    std::fs::write(old.join("mine"), "kept").unwrap();
    std::fs::write(home.join("target"), "old").unwrap();
    std::fs::remove_file(old.join("link")).unwrap();
    symlink("../../target", old.join("link")).unwrap();
    std::fs::set_permissions(old.join("fixed"), std::fs::Permissions::from_mode(0o644)).unwrap();
    let inode = old.join("sub/f").metadata().unwrap().ino();
    assert_eq!(copy("there"), (true, false));
    assert_eq!(read("there/it's/sub/f"), "new");
    assert_eq!(old.join("sub/f").metadata().unwrap().ino(), inode);
    assert_eq!(mode("there/it's/sub/f"), 0o600);
    assert_eq!(read("there/it's/mine"), "kept");
    assert_eq!(read("target"), "through");
    // The same without the guest's perl.
    std::fs::write(old.join("sub/f"), "a longer old text").unwrap();
    let unpack = merge_folder("there", "it's");
    let script = format!(
        "command() {{ false; }}; cd \"$HOME\"; ( {} ) | ( {unpack} )",
        pack_folder("from")
    );
    assert!(bash(home, &script).status.success());
    assert_eq!(read("there/it's/sub/f"), "new");
    assert_eq!(mode("there/it's/sub/f"), 0o600);
    // One that can't be written, a program that runs, keeps none of the others back.
    std::fs::copy("/bin/sleep", old.join("run")).unwrap();
    std::fs::write(old.join("sub/f"), "old").unwrap();
    // Enough of them that some come after it.
    for i in 0..20 {
        std::fs::write(home.join(format!("from/{i}")), "new").unwrap();
        std::fs::write(old.join(i.to_string()), "old").unwrap();
    }
    let mut program = std::process::Command::new(old.join("run"))
        .arg("60")
        .spawn()
        .unwrap();
    assert_eq!(copy("there"), (false, false));
    program.kill().unwrap();
    program.wait().unwrap();
    assert_eq!(read("there/it's/sub/f"), "new");
    for i in 0..20 {
        assert_eq!(read(&format!("there/it's/{i}")), "new");
    }
    assert_ne!(old.join("run").metadata().unwrap().len(), 2);
    // Left to scp: a link to a folder in a folder's place, a link that leads nowhere, a file.
    std::fs::create_dir(home.join("elsewhere")).unwrap();
    std::fs::remove_dir_all(old.join("sub")).unwrap();
    symlink("../../elsewhere", old.join("sub")).unwrap();
    std::fs::remove_file(old.join("fixed")).unwrap();
    std::fs::write(old.join("run"), "old").unwrap();
    assert_eq!(copy("there"), (false, true));
    // With nothing written yet: scp couldn't open a read-only file made here again.
    assert!(!old.join("fixed").exists());
    assert_eq!(read("there/it's/run"), "old");
    symlink("nowhere", home.join("dangling")).unwrap();
    assert_eq!(copy("dangling"), (false, true));
    assert_eq!(copy("target"), (false, true));
    // A missing parent is an error for scp too.
    assert_eq!(copy("no/such/place"), (false, false));
}

#[test]
fn the_windows_flush_parses() {
    if !have_pwsh() {
        return;
    }
    parses_in_pwsh(WINDOWS_FLUSH);
}

/// `fsutil` and the volume cmdlets exist only on Windows: stand-ins. Drives C and D are fixed NTFS;
/// E is removable, F is FAT32 and G an empty card reader. `fsutil` fails for `$global:old`, like
/// one that can't flush, and both for `$global:failOn`. `$global:folder` is a folder's letter.
const VOLUME_STUBS: &str = r#"function Drive($Name, $DriveType, $DriveFormat, $IsReady = $true) { [pscustomobject]@{ Name = $Name; DriveType = $DriveType; DriveFormat = $DriveFormat; IsReady = $IsReady } }
$global:drives = @((Drive 'C:\' Fixed NTFS), (Drive 'D:\' Fixed NTFS), (Drive 'E:\' Removable NTFS), (Drive 'F:\' Fixed FAT32), (Drive 'G:\' Fixed $null $false))
$global:flushed = @()
function fsutil { if ("$args" -notmatch '^volume flush ([A-Z]):$') { throw "fsutil $args" }; $l = $Matches[1]; $global:LASTEXITCODE = [int]($l -in $global:old, $global:failOn); if (-not $global:LASTEXITCODE) { $global:flushed += $l } }
function Get-Volume { [CmdletBinding()] param($DriveLetter) if ("$DriveLetter" -ne $global:folder) { 'a volume' } }
function Write-VolumeCache { [CmdletBinding()] param($DriveLetter) if ("$DriveLetter" -eq $global:failOn) { throw "flush of $DriveLetter failed" }; $global:flushed += "cache $DriveLetter" }"#;

/// Whether the flush succeeds, and what it printed, after `set`.
fn windows_flush(set: &str) -> (bool, String) {
    let drives = "[IO.DriveInfo]::GetDrives()";
    assert!(WINDOWS_FLUSH.contains(drives));
    pwsh_run(
        &format!(
            "$global:old = ''; $global:failOn = ''; $global:folder = ''\n{VOLUME_STUBS}\n{set}"
        ),
        &WINDOWS_FLUSH.replace(drives, "$global:drives"),
        "\"FLUSHED $($global:flushed -join ',')\"",
        None,
    )
}

#[test]
fn the_windows_flush_writes_every_fixed_ntfs_volume_and_nothing_else() {
    if !have_pwsh() {
        return;
    }
    let (ok, out) = windows_flush("");
    assert!(ok, "{out}");
    assert!(out.contains("FLUSHED C,D"), "{out}");
    let (ok, out) = windows_flush("$global:old = 'C'");
    assert!(ok, "{out}");
    assert!(out.contains("FLUSHED cache C,D"), "{out}");
    let (ok, out) = windows_flush("$global:failOn = 'D'; $global:folder = 'D'");
    assert!(ok, "{out}");
    assert!(out.contains("FLUSHED C"), "{out}");
}

#[test]
fn a_failing_windows_flush_exits_nonzero() {
    if !have_pwsh() {
        return;
    }
    for set in ["$global:failOn = 'D'", "$global:drives = @()"] {
        let (ok, out) = windows_flush(set);
        assert!(!ok, "{out}");
        assert!(!out.contains("FLUSHED"), "{out}");
    }
}

// =============================================================================================
// The host's proxy and certificates in a Windows guest

/// A registry, certificate store and `netsh` of its own. A certificate that says `ABC` is none.
const WINDOWS_NETWORK_STUBS: &str = r#"$global:reg = @{}; $global:winhttp = ''; $global:roots = @(); $env:COMPUTERNAME = 'VM7'
function Key($Path, $Name) { (($Path -split '\\')[-1]) + '.' + $Name }
function Get-ItemProperty { param($Path, $ErrorAction) $o = [pscustomobject]@{}; $p = ($Path -split '\\')[-1] + '.'; foreach ($k in @($global:reg.Keys)) { if ($k.StartsWith($p)) { $o | Add-Member $k.Substring($p.Length) $global:reg[$k] } }; $o }
function Set-ItemProperty { param($Path, $Name, $Value, $Type) $global:reg[(Key $Path $Name)] = $Value }
function Remove-ItemProperty { [CmdletBinding()] param($Path, $Name) $global:reg.Remove((Key $Path $Name)) }
function netsh { $global:LASTEXITCODE = 0
  if ("$args" -eq 'winhttp show proxy') { if ($global:winhttp) { "Proxy: $($global:winhttp)" } else { 'Direct' } }
  elseif ("$args" -eq 'winhttp reset proxy') { $global:winhttp = '' }
  elseif ("$args" -match '^winhttp set proxy proxy-server=(\S+) ') { $global:winhttp = $Matches[1] }
  else { throw "netsh $args" } }
function New-Object { param($TypeName, $ArgumentList)
  if ($TypeName -match 'X509Store$') { $s = [pscustomobject]@{}; $s | Add-Member ScriptMethod Open { }; $s | Add-Member ScriptMethod Close { }
    $s | Add-Member ScriptMethod Add { $global:roots += $args[0] }; $s | Add-Member ScriptMethod Remove { $gone = $args[0]; $global:roots = @($global:roots | Where-Object { $_ -ne $gone }) }; return $s }
  $said = [Text.Encoding]::ASCII.GetString($ArgumentList[0]); if ($said -eq 'ABC') { throw 'not a certificate' }; $said }
function Give($Lines) { Apply ([Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes($Lines -join "`n"))) }
function Say($What) { "$What " + ((@($global:reg.Keys) | Sort-Object | ForEach-Object { "$_=$($global:reg[$_])" }) -join ' ') + " winhttp=$($global:winhttp) roots=$($global:roots -join ',')" }"#;

#[test]
fn a_windows_guest_gets_the_hosts_network_and_keeps_what_its_user_set() {
    if !have_pwsh() {
        return;
    }
    let script = include_str!("../guests/windows/host-network.ps1");
    parses_in_pwsh(script);
    // Off Windows a backslash separates no folders.
    let here = script
        .replace(r"$env:ProgramData\agentpc", "$env:ProgramData/agentpc")
        .replace(r"$dir\host", "$dir/host");
    let data = tempdir();
    let pem = |body| format!("-----BEGIN CERTIFICATE-----\n{body}\n-----END CERTIFICATE-----");
    let (ok, out) = pwsh_run(
        &format!(
            "$env:ProgramData = '{}'\n{WINDOWS_NETWORK_STUBS}\nfunction Apply {{\n{here}\n}}",
            data.0.display()
        ),
        &format!(
            r#"$certs = "{bad}", "{good}"
Give (@('http_proxy=http://10.0.2.2:1', 'https_proxy=http://a@b:2', 'no_proxy=.corp,a.test,10.0.0.0/8') + $certs); Say given
$global:reg['Environment.HTTP_PROXY'] = 'mine'; $global:reg['Internet Settings.ProxyServer'] = 'mine:1'; $global:winhttp = 'mine:1'
Give $certs; Say certificates
Give @('http_proxy=http://10.0.2.2:3'); Say again
Give @(); Say nothing
$global:reg = @{{}}; $global:winhttp = ''
Give @('http_proxy=http://10.0.2.2:3'); Give @(); Say clean"#,
            bad = pem("QUJD"),
            good = pem("REVG"),
        ),
        "",
        None,
    );
    assert!(ok, "{out}");
    let pem_at = format!("{}/agentpc/host-network.pem", data.0.display());
    let on = "Internet Settings.ProxyEnable=1";
    let mine = format!(
        "{on} Internet Settings.ProxyOverride=corp;*.corp;a.test;*.a.test;<local> Internet Settings.ProxyServer=mine:1 winhttp=mine:1"
    );
    assert_eq!(
        out.lines().collect::<Vec<_>>(),
        [
            format!(
                "given Environment.HTTP_PROXY=http://10.0.2.2:1 Environment.HTTPS_PROXY=http://a@b:2 \
                 Environment.NO_PROXY=.corp,a.test,10.0.0.0/8,VM7 Environment.NODE_EXTRA_CA_CERTS={pem_at} \
                 {on} Internet Settings.ProxyOverride=corp;*.corp;a.test;*.a.test;<local> \
                 Internet Settings.ProxyServer=http=10.0.2.2:1 winhttp=http=10.0.2.2:1 roots=DEF"
            ),
            format!(
                "certificates Environment.HTTP_PROXY=mine Environment.NODE_EXTRA_CA_CERTS={pem_at} \
                 {mine} roots=DEF"
            ),
            format!("again Environment.HTTP_PROXY=mine {mine} roots="),
            format!("nothing Environment.HTTP_PROXY=mine {mine} roots="),
            "clean Internet Settings.ProxyEnable=0 winhttp= roots=".to_string(),
        ]
    );
}

// =============================================================================================
// Job-record cleanup (create_vm from_checkpoint)

fn cleared(out: &str) -> bool {
    out.lines().any(|l| l.trim() == CLEARED)
}

#[test]
fn the_linux_cleanup_parses() {
    let out = Command::new("bash")
        .args(["-n", "-c", LINUX_CLEAR_RECORDS])
        .output()
        .unwrap();
    assert!(out.status.success());
}

#[test]
fn linux_cleanup_deletes_only_the_job_directory() {
    let t = tempdir();
    let home = t.0.join("home");
    let bg = home.join("agentpc-bg");
    std::fs::create_dir_all(bg.join("nested")).unwrap();
    for f in [
        "1700000000001.sh",
        "1700000000001.log",
        "1700000000002.fg",
        "nested/x",
    ] {
        std::fs::write(bg.join(f), "x").unwrap();
    }
    std::fs::write(home.join("keep.txt"), "mine").unwrap();
    std::fs::create_dir_all(home.join("agentpc-bg-other")).unwrap();
    let out = bash(&home, LINUX_CLEAR_RECORDS);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(cleared(&String::from_utf8_lossy(&out.stdout)));
    assert!(!bg.exists());
    assert!(home.join("keep.txt").is_file());
    assert!(home.join("agentpc-bg-other").is_dir());
    // Nothing left to delete: still cleared.
    let again = bash(&home, LINUX_CLEAR_RECORDS);
    assert!(again.status.success());
    assert!(cleared(&String::from_utf8_lossy(&again.stdout)));
}

#[test]
fn linux_cleanup_removes_a_symlink_without_following_it() {
    let t = tempdir();
    let home = t.0.join("home");
    let outside = t.0.join("outside");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("precious"), "x").unwrap();
    std::os::unix::fs::symlink(&outside, home.join("agentpc-bg")).unwrap();
    let out = bash(&home, LINUX_CLEAR_RECORDS);
    assert!(out.status.success());
    assert!(std::fs::symlink_metadata(home.join("agentpc-bg")).is_err());
    assert!(outside.join("precious").is_file());
}

#[test]
fn linux_cleanup_fails_when_it_cannot_delete() {
    use std::os::unix::fs::PermissionsExt;
    let uid = Command::new("id").arg("-u").output().unwrap();
    if String::from_utf8_lossy(&uid.stdout).trim() == "0" {
        eprintln!("running as root: permissions don't stop it; skipped");
        return;
    }
    let t = tempdir();
    let home = t.0.join("home");
    std::fs::create_dir_all(home.join("agentpc-bg")).unwrap();
    std::fs::write(home.join("agentpc-bg/1.log"), "x").unwrap();
    std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o555)).unwrap();
    let out = bash(&home, LINUX_CLEAR_RECORDS);
    std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(!out.status.success());
    assert!(!cleared(&String::from_utf8_lossy(&out.stdout)));
}

/// Get-ScheduledTask and Unregister-ScheduledTask exist only on Windows: stand-ins that keep a
/// task list (every task when called without -TaskName). Only `agentpc-bg-<digits>` (no leading
/// zero, this exact case) are agentpc's job tasks.
const TASK_STUBS: &str = r#"$global:tasks = [System.Collections.ArrayList]@('agentpc-bg-1700000000001', 'agentpc-bg-42', 'agentpc-bg-x', 'agentpc-bg-0', 'agentpc-bg-12-extra', 'AGENTPC-BG-43', 'UserTask')
function Get-ScheduledTask { [CmdletBinding()] param($TaskName) @($global:tasks) | Where-Object { -not $TaskName -or $_ -like $TaskName } | ForEach-Object { [pscustomobject]@{ TaskName = $_; TaskPath = '\' } } }
function Unregister-ScheduledTask { [CmdletBinding()] param($TaskName, $TaskPath, [switch]$Confirm) if (-not $global:stuck) { $global:tasks.Remove($TaskName) } }"#;

#[test]
fn the_windows_cleanup_parses() {
    if !have_pwsh() {
        return;
    }
    parses_in_pwsh(WINDOWS_CLEAR_RECORDS);
}

#[test]
fn windows_cleanup_deletes_the_job_directory_and_only_agentpc_job_tasks() {
    if !have_pwsh() {
        return;
    }
    let t = tempdir();
    let profile = t.0.join("p");
    std::fs::create_dir_all(&profile).unwrap();
    // Off Windows a backslash is part of a file name: "$USERPROFILE\agentpc-bg" is this sibling.
    let bg = t.0.join("p\\agentpc-bg");
    std::fs::create_dir_all(&bg).unwrap();
    std::fs::write(bg.join("42.ps1"), "x").unwrap();
    let keep = t.0.join("p\\keep.txt");
    std::fs::write(&keep, "mine").unwrap();
    let (ok, out) = pwsh_run(
        &format!("$global:stuck = $false\n{TASK_STUBS}"),
        WINDOWS_CLEAR_RECORDS,
        "\"LEFT $($global:tasks -join ',')\"",
        Some(&profile),
    );
    assert!(ok, "{out}");
    assert!(cleared(&out), "{out}");
    assert!(
        out.contains("LEFT agentpc-bg-x,agentpc-bg-0,agentpc-bg-12-extra,AGENTPC-BG-43,UserTask"),
        "{out}"
    );
    assert!(!bg.exists());
    assert!(keep.is_file());
}

#[test]
fn windows_cleanup_fails_when_a_job_task_stays() {
    if !have_pwsh() {
        return;
    }
    let t = tempdir();
    let profile = t.0.join("p");
    std::fs::create_dir_all(&profile).unwrap();
    let (ok, out) = pwsh_run(
        &format!("$global:stuck = $true\n{TASK_STUBS}"),
        WINDOWS_CLEAR_RECORDS,
        "",
        Some(&profile),
    );
    assert!(!ok, "{out}");
    assert!(!cleared(&out), "{out}");
}

#[test]
fn windows_cleanup_fails_when_it_cannot_list_the_tasks() {
    if !have_pwsh() {
        return;
    }
    let t = tempdir();
    let profile = t.0.join("p");
    std::fs::create_dir_all(&profile).unwrap();
    // Task Scheduler not available yet (a cold boot): listing fails, so nothing is proven gone.
    let stub = "function Get-ScheduledTask { [CmdletBinding()] param($TaskName) \
                Write-Error 'The Task Scheduler service is not available' }";
    let (ok, out) = pwsh_run(stub, WINDOWS_CLEAR_RECORDS, "", Some(&profile));
    assert!(!ok, "{out}");
    assert!(!cleared(&out), "{out}");
}

#[test]
fn windows_cleanup_fails_when_a_task_will_not_unregister() {
    if !have_pwsh() {
        return;
    }
    let t = tempdir();
    let profile = t.0.join("p");
    std::fs::create_dir_all(&profile).unwrap();
    // The later definition replaces the stand-in's Unregister-ScheduledTask.
    let stubs = format!(
        "$global:stuck = $false\n{TASK_STUBS}\n\
         function Unregister-ScheduledTask {{ [CmdletBinding()] param($TaskName, $TaskPath, [switch]$Confirm) \
         throw 'Access is denied' }}"
    );
    let (ok, out) = pwsh_run(&stubs, WINDOWS_CLEAR_RECORDS, "", Some(&profile));
    assert!(!ok, "{out}");
    assert!(!cleared(&out), "{out}");
}

#[test]
fn the_desktop_starts_over_when_what_an_earlier_start_gave_it_changed() {
    let dir = tempdir();
    let (state, calls, marker) = (
        dir.0.join("state"),
        dir.0.join("calls"),
        dir.0.join("marker"),
    );
    let systemctl = dir.0.join("systemctl");
    let log = format!("#!/bin/sh\necho \"$*\" >> '{}'\n", calls.display());
    std::fs::write(&systemctl, log).unwrap();
    std::fs::set_permissions(&systemctl, PermissionsExt::from_mode(0o755)).unwrap();
    // `waited` is what happens while another one has the lock.
    let restarts = |before: Option<&str>, network: &str, cut_short: bool, waited: &str| {
        for f in [&state, &marker] {
            let _ = std::fs::remove_file(f);
        }
        std::fs::write(&calls, "").unwrap();
        if let Some(text) = before {
            std::fs::write(&state, text).unwrap();
        }
        if cut_short {
            std::fs::write(&marker, "").unwrap();
        }
        let given = state.to_string_lossy();
        // It isn't ready yet: what it gets doesn't wait for that.
        let script = linux_settle("false", None, None, network, Some(&given))
            .replace("/run/agentpc-new-desktop", &marker.to_string_lossy());
        let stubs = format!(
            "flock() {{ shift; {waited}; \"$@\"; }}; sudo() {{ \"$@\"; }}; pgrep() {{ :; }}; \
             id() {{ echo 7; }}"
        );
        let out = Command::new("/bin/sh")
            .args(["-c", &format!("{stubs}\n{script}")])
            .env("PATH", format!("{}:/usr/bin:/bin", dir.0.display()))
            .env("STATE", &state)
            .env("MARKER", &marker)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(1), "{out:?}");
        assert!(!marker.exists());
        std::fs::read_to_string(&calls).unwrap()
    };
    let again = "stop lightdm\nrestart user@7\nstart lightdm\n";
    let change = "echo b > \"$STATE\"";
    assert_eq!(restarts(Some("a"), change, false, ":"), again);
    assert_eq!(restarts(Some("a"), "rm \"$STATE\"", false, ":"), again);
    assert_eq!(restarts(Some("a"), "true", false, ":"), "");
    assert_eq!(restarts(None, change, false, ":"), "");
    assert_eq!(restarts(Some("a"), "false", false, ":"), "");
    // An earlier try that was cut short is done again, or waited for if it still goes on.
    assert_eq!(restarts(Some("b"), "true", true, ":"), again);
    assert_eq!(restarts(Some("b"), "true", true, "rm \"$MARKER\""), "");
}

/// Run a Linux settle script with a `sudo` that records its arguments and fails for
/// commands starting with one of `fail`. Returns (stdout, recorded calls).
fn run_linux_settle(script: &str, fail: &str) -> (String, String) {
    let dir = tempdir();
    let sudo = "sudo() { echo \"$*\" >> \"$CALLS\"; echo noise; \
                case \" $FAIL \" in *\" $1 \"*) return 1;; esac; }";
    // An empty PATH besides: the script must never reach a real sudo, which would set this
    // machine's clock.
    let mut out = Command::new("/bin/sh")
        .args(["-c", &format!("{sudo}\n{script}")])
        .env("PATH", &dir.0)
        .env("CALLS", dir.0.join("calls"))
        .env("FAIL", fail)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // A script that asks nothing may have ended.
    let _ = std::io::Write::write_all(&mut out.stdin.take().unwrap(), b"1700000000.042\n");
    let out = out.wait_with_output().unwrap();
    let calls = std::fs::read_to_string(dir.0.join("calls")).unwrap();
    assert!(out.status.success(), "{out:?}");
    (String::from_utf8(out.stdout).unwrap(), calls)
}

#[test]
fn a_linux_guest_is_settled_in_one_script_and_each_step_reports_its_own_failure() {
    let script = linux_settle(
        "true",
        Some("Asia/Kathmandu"),
        Some("hardware"),
        "sudo host-network",
        None,
    );
    let calls = "date -s @1700000000.042\n\
                 /usr/local/sbin/agentpc-fex-tso hardware\n\
                 host-network\n\
                 timedatectl set-timezone Asia/Kathmandu\n";
    let failures = |said: &str| {
        said_lines(said)
            .filter(|l| l.starts_with("agentpc-failed"))
            .map(String::from)
            .collect::<Vec<_>>()
    };
    let (said, did) = run_linux_settle(&script, "");
    assert_eq!((failures(&said), did.as_str()), (vec![], calls));
    // One step failing stops no other.
    let (said, did) = run_linux_settle(&script, "date timedatectl");
    assert_eq!(failures(&said), [CLOCK_FAILED, ZONE_FAILED]);
    assert_eq!(did, calls);
    let (said, _) = run_linux_settle(&script, "/usr/local/sbin/agentpc-fex-tso");
    assert_eq!(failures(&said), [FEX_FAILED]);
    let (said, _) = run_linux_settle(&script, "host-network");
    assert_eq!(failures(&said), [NETWORK_FAILED]);
    // Zone already applied, not an x86apps guest: only the clock.
    let (_, did) = run_linux_settle(&linux_settle("true", None, None, "true", None), "");
    assert_eq!(did, "date -s @1700000000.042\n");
    // The time only once the guest is ready, after what a login may print.
    assert_eq!(said_lines(&said).next(), Some(TIME_WANTED));
}

#[test]
fn a_macos_guest_is_settled_the_same_way() {
    let script = macos_settle(1_700_000_000_042, Some("Asia/Kathmandu"));
    let calls = "date -f %s 1700000000\nsystemsetup -settimezone Asia/Kathmandu\n";
    let (said, did) = run_linux_settle(&script, "");
    assert_eq!((said.as_str(), did.as_str()), ("", calls));
    let (said, did) = run_linux_settle(&script, "date systemsetup");
    assert_eq!(said, format!("{CLOCK_FAILED}\n{ZONE_FAILED}\n"));
    assert_eq!(did, calls);
    let (_, did) = run_linux_settle(&macos_settle(5_000, None), "");
    assert_eq!(did, "date -f %s 5\n");
}

#[test]
fn a_windows_guest_looks_its_zone_up_only_when_no_guest_has() {
    let lookup = windows_settle(1, Some("Asia/Kathmandu"), None, "");
    assert!(lookup.contains("AgentpcIcu]::Win('Asia/Kathmandu')"));
    let known = windows_settle(
        1_700_000_000_000,
        Some("Asia/Kathmandu"),
        Some("Nepal Standard Time"),
        "",
    );
    assert!(known.contains("$w = 'Nepal Standard Time'") && !known.contains("Add-Type"));
    assert!(!windows_settle(1, None, None, "").contains("tzutil"));

    if !have_pwsh() {
        return;
    }
    let run = |script: &str, stubs: &str| {
        let (ok, said) = pwsh_run(stubs, script, "", None);
        assert!(ok, "{said}");
        said_lines(&said).map(String::from).collect::<Vec<_>>()
    };
    // Stand-ins for the commands only Windows has.
    let ok = "function Set-Date { [CmdletBinding()] param($Date) \
              [Console]::WriteLine('clock ' + $Date.ToUniversalTime().ToString('s')) }\n\
              function tzutil { \"set $($args[1])\"; $global:LASTEXITCODE = 0 }";
    let bad = "function Set-Date { [CmdletBinding()] param($Date) throw 'no' }\n\
               function tzutil { $global:LASTEXITCODE = 1 }";
    assert_eq!(
        run(&known, ok),
        ["clock 2023-11-14T22:13:20", "set Nepal Standard Time"]
    );
    assert_eq!(run(&known, bad), [CLOCK_FAILED, ZONE_FAILED]);
    // No icu.dll off Windows, so the lookup fails; the clock and the reply survive it.
    assert_eq!(run(&lookup, ok), ["clock 1970-01-01T00:00:00", ZONE_FAILED]);
    assert_eq!(
        run(&windows_settle(1, None, None, ""), ok),
        ["clock 1970-01-01T00:00:00"]
    );
}

/// `script` under bash with `path` as PATH, `tmp` as TMPDIR, `input` on stdin and `env` set.
fn bash_fed(script: &str, path: &str, tmp: &Path, input: &[u8], env: &[(&str, &Path)]) -> Output {
    use std::io::Write;
    use std::process::Stdio;
    let mut cmd = Command::new("bash");
    cmd.args(["-c", script])
        .env("PATH", path)
        .env("TMPDIR", tmp)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in env {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().unwrap();
    child.stdin.take().unwrap().write_all(input).unwrap();
    child.wait_with_output().unwrap()
}

/// A stand-in xclip, called as `xclip -selection SEL -i FILE` or `xclip -selection SEL -o`:
/// `-i` keeps FILE's bytes in `$XCLIP_STORE.SEL` (or fails when XCLIP_FAIL is set), `-o` prints
/// them (or XCLIP_OTHER's, as if another program owned that selection).
fn fake_xclip(dir: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let bin = dir.join("xclip");
    std::fs::write(
        &bin,
        r#"#!/bin/sh
[ "$1" = -selection ] || exit 2
sel=$2
case "$3" in
  -o) if [ -n "$XCLIP_OTHER" ]; then cat "$XCLIP_OTHER"; else cat "$XCLIP_STORE.$sel"; fi ;;
  -i) [ -z "$XCLIP_FAIL" ] || exit 1; cp "$4" "$XCLIP_STORE.$sel" ;;
  *) exit 2 ;;
esac
"#,
    )
    .unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
}

fn empty(dir: &Path) -> bool {
    std::fs::read_dir(dir).unwrap().next().is_none()
}

#[test]
fn linux_paste_puts_the_exact_text_on_both_selections_and_leaves_no_file() {
    let t = tempdir();
    let (bin, tmp) = (t.0.join("bin"), t.0.join("tmp"));
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::create_dir_all(&tmp).unwrap();
    fake_xclip(&bin);
    let store = t.0.join("clipboard");
    // Long enough to pass the 4 KiB read-back, with multibyte text, quotes and newlines.
    let text = format!(
        "héllo «wörld» 🙂 $HOME `x` 'q' \"d\"\n{}\nend\n",
        "z".repeat(5000)
    );
    let out = bash_fed(
        LINUX_PASTE,
        &format!("{}:/usr/bin:/bin", bin.display()),
        &tmp,
        text.as_bytes(),
        &[("XCLIP_STORE", &store)],
    );
    assert!(out.status.success(), "{out:?}");
    // Both selections: CLIPBOARD for apps and menus, PRIMARY for terminals' Shift+Insert.
    for sel in ["clipboard", "primary"] {
        let kept = std::fs::read(format!("{}.{sel}", store.display())).unwrap();
        assert_eq!(kept, text.as_bytes(), "{sel}");
    }
    assert!(empty(&tmp), "temp files left behind");
}

#[test]
fn linux_paste_names_a_missing_xclip_and_fails_when_xclip_does() {
    let t = tempdir();
    let (bin, tmp) = (t.0.join("bin"), t.0.join("tmp"));
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::create_dir_all(&tmp).unwrap();
    let store = t.0.join("clipboard");

    // Only what the script needs before it looks for xclip: this computer may have a real one.
    let few = t.0.join("few");
    std::fs::create_dir_all(&few).unwrap();
    for tool in ["bash", "cat"] {
        std::os::unix::fs::symlink(format!("/bin/{tool}"), few.join(tool)).unwrap();
    }
    let out = bash_fed(LINUX_PASTE, few.to_str().unwrap(), &tmp, b"secret", &[]);
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stdout).contains(NO_XCLIP));
    assert!(empty(&tmp));

    fake_xclip(&bin);
    let path = format!("{}:/usr/bin:/bin", bin.display());
    let out = bash_fed(
        LINUX_PASTE,
        &path,
        &tmp,
        b"secret",
        &[("XCLIP_STORE", &store), ("XCLIP_FAIL", &store)],
    );
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(empty(&tmp));

    // Another program keeps the clipboard: the paste gives up instead of claiming success.
    let other = t.0.join("other");
    std::fs::write(&other, "someone else's").unwrap();
    let out = bash_fed(
        LINUX_PASTE,
        &path,
        &tmp,
        b"secret",
        &[("XCLIP_STORE", &store), ("XCLIP_OTHER", &other)],
    );
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stdout).contains("did not take"));
    assert!(empty(&tmp));
    // Nothing the script printed carries the text.
    assert!(!String::from_utf8_lossy(&out.stdout).contains("secret"));
}

/// Task Scheduler and the clipboard exist only on Windows: stand-ins. Starting the task runs
/// its script here, in this session (where `Set-Clipboard` is the stand-in, never this Mac's
/// real clipboard). `$global:clipFails` makes Set-Clipboard throw.
const PASTE_STUBS: &str = r#"$global:clip = $null; $global:registered = @(); $global:unregistered = @()
function Set-Clipboard { param($Value) if ($global:clipFails) { throw 'clipboard busy' }; $global:clip = $Value }
function New-ScheduledTaskAction { param($Execute, $Argument) [pscustomobject]@{ Execute = $Execute; Argument = $Argument } }
function New-ScheduledTaskPrincipal { param($UserId, $LogonType) [pscustomobject]@{ LogonType = $LogonType } }
function New-ScheduledTaskSettingsSet { param([switch]$AllowStartIfOnBatteries, [switch]$DontStopIfGoingOnBatteries, $ExecutionTimeLimit) 'settings' }
function Register-ScheduledTask { param($TaskName, $Action, $Principal, $Settings, [switch]$Force) $global:registered += $TaskName; $global:action = $Action; $global:principal = $Principal }
function Start-ScheduledTask { param($TaskName) if ($global:action.Argument -match '-File "([^"]+)"') { & $Matches[1] } }
function Unregister-ScheduledTask { param($TaskName, [switch]$Confirm, $ErrorAction) $global:unregistered += $TaskName }"#;

/// WINDOWS_PASTE under pwsh with `input` on stdin and `temp` as TEMP; (status ok, stdout).
fn pwsh_paste(stubs: &str, temp: &Path, input: &[u8], tail: &str) -> (bool, String) {
    use std::io::Write;
    use std::process::Stdio;
    let (mut cmd, _cache) = pwsh_command();
    let mut child = cmd
        .args(["-NoProfile", "-NonInteractive", "-Command"])
        .arg(format!(
            "{PASTE_STUBS}\n{stubs}\n& {{\n{WINDOWS_PASTE}\n}}\n{tail}"
        ))
        .env("TEMP", temp)
        .env("USERNAME", "agent")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input).unwrap();
    let out = child.wait_with_output().unwrap();
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
    )
}

#[test]
fn the_windows_paste_parses() {
    if !have_pwsh() {
        return;
    }
    parses_in_pwsh(WINDOWS_PASTE);
}

#[test]
fn windows_paste_sets_the_clipboard_from_the_desktop_session_and_cleans_up() {
    if !have_pwsh() {
        return;
    }
    let t = tempdir();
    let text = "héllo «wörld» 🙂 $env:PATH `n 'q' \"d\"\r\nline two\n";
    let (ok, out) = pwsh_paste(
        "",
        &t.0,
        text.as_bytes(),
        "\"CLIP=$([Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes($global:clip)))\"
         \"TASKS=$($global:registered -join ',')|$($global:unregistered -join ',')\"
         \"RUN=$($global:action.Execute) $($global:principal.LogonType)\"",
    );
    assert!(ok, "{out}");
    use base64::Engine;
    let clip = out
        .lines()
        .find_map(|l| l.strip_prefix("CLIP="))
        .expect("no CLIP line");
    let clip = base64::engine::general_purpose::STANDARD
        .decode(clip.trim())
        .unwrap();
    assert_eq!(String::from_utf8(clip).unwrap(), text);
    let tasks = out.lines().find_map(|l| l.strip_prefix("TASKS=")).unwrap();
    let (made, removed) = tasks.split_once('|').unwrap();
    assert!(made.starts_with("agentpc-paste-"), "{out}");
    assert_eq!(made, removed, "the task must be unregistered");
    assert!(out.contains("RUN=conhost.exe Interactive"), "{out}");
    assert!(empty(&t.0), "temp files left behind");
}

#[test]
fn windows_paste_reports_a_clipboard_failure_and_still_cleans_up() {
    if !have_pwsh() {
        return;
    }
    let t = tempdir();
    let (ok, out) = pwsh_paste("$global:clipFails = $true", &t.0, b"secret", "");
    assert!(!ok, "{out}");
    assert!(out.contains("Set-Clipboard failed"), "{out}");
    assert!(!out.contains("secret"), "{out}");
    assert!(empty(&t.0), "temp files left behind");
}

#[test]
fn the_macos_paste_reads_the_text_as_utf8_and_reports_a_failure() {
    let run = |pbcopy: &str| {
        let out = Command::new("/bin/sh")
            .args(["-c", &format!("pbcopy() {{ {pbcopy}; }}\n{MACOS_PASTE}")])
            .env_remove("LC_CTYPE")
            .output()
            .unwrap();
        (out.status.success(), String::from_utf8(out.stdout).unwrap())
    };
    assert_eq!(run("echo \"$LC_CTYPE\""), (true, "UTF-8\n".into()));
    assert_eq!(run("return 1"), (false, "pbcopy failed\n".into()));
}
