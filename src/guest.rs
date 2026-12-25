//! Guest-side scripts for checkpoint_vm's flush, for create_vm(from_checkpoint)'s job-record
//! cleanup, for copying folders, for the viewer's paste, and for what every
//! start sets in the guest (clock, time zone, FEX). No `crate::` dependencies, so tests/guest.rs runs them for real (bash, and pwsh when
//! this machine has it). The Windows ones are raw PowerShell 5.1: `ops::windows_command` wraps
//! them for the guest's SSH shell.

/// Bash: write the guest's pending data (page cache) to disk.
pub const LINUX_FLUSH: &str = "sync";

/// The same on macOS, whose `sync` only starts the writes: `fsctl` (system call 242) on the
/// volume all of the user's data is on, with FSIOC_SYNC_VOLUME and
/// FSCTL_SYNC_FULLSYNC | FSCTL_SYNC_WAIT (xnu's bsd/sys/fsctl.h). No command of macOS's does it,
/// but its perl can (whose `syscall` takes strings from variables only). Exits nonzero if it
/// could not.
pub const MACOS_FLUSH: &str = r#"sudo -n /usr/bin/perl -e 'my ($vol, $how) = ("/System/Volumes/Data", pack("L", 3)); syscall(242, $vol, 0x80044101, $how, 0) == 0 or die "sync: $!\n"'"#;

/// `s` as one word of bash.
fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// Bash: `$p` is the path `guest`, as scp takes it: from the home folder, which `~` names too.
fn set_path(guest: &str) -> String {
    format!(
        r#"p={}; case $p in "~") p=$HOME ;; "~/"*) p=$HOME/${{p#"~/"}} ;; "") p=. ;; esac; case $p in -*) p=./$p ;; esac"#,
        quote(guest)
    )
}

const GUEST_TAR: &str = "COPYFILE_DISABLE=1 LC_ALL=en_US.UTF-8 /usr/bin/tar";

/// Bash: succeeds if `guest` is a folder.
pub fn is_folder(guest: &str) -> String {
    format!(r#"{}; [ -d "$p" ]"#, set_path(guest))
}

/// Bash: a tar of what is in the folder `guest`, with its symbolic links as they are.
pub fn pack_folder(guest: &str) -> String {
    format!(r#"{}; {GUEST_TAR} -cf - -C "$p" ."#, set_path(guest))
}

/// Bash: unpack such a tar as scp would copy a folder `name` to `guest`: into it if it is a
/// folder already, else as it.
pub fn unpack_folder(guest: &str, name: &str) -> String {
    format!(
        r#"{}; n={}; if [ -d "$p" ] && [ -n "$n" ]; then p=$p/$n; fi; [ -d "$p" ] || mkdir "$p" || exit 1; {GUEST_TAR} -xf - -C "$p""#,
        set_path(guest),
        quote(name)
    )
}

/// What `unpack_new_folder` says when the folder is there already.
pub const FOLDER_EXISTS: &str = "AGENTPC_FOLDER_EXISTS";

/// `unpack_folder`, but only as a new folder, and with the files' times as scp leaves them.
pub fn unpack_new_folder(guest: &str, name: &str) -> String {
    format!(
        r#"{}; n={}; if [ -d "$p" ] && [ -n "$n" ]; then p=$p/$n; fi; if [ -e "$p" ] || [ -L "$p" ]; then echo {FOLDER_EXISTS} >&2; exit 1; fi; mkdir "$p" && {GUEST_TAR} -xmf - -C "$p""#,
        set_path(guest),
        quote(name)
    )
}

/// PowerShell 5.1: write the pending data of every fixed NTFS volume with a drive letter (the
/// system drive if none is listed) to disk: `Write-VolumeCache`, or where that cmdlet is
/// missing, `FlushFileBuffers` on the volume handle (Windows' documented way to flush a whole
/// volume). Exits nonzero if a volume could not be flushed.
pub const WINDOWS_FLUSH: &str = r#"$vols = @(Get-Volume -ErrorAction SilentlyContinue | Where-Object { $_.DriveType -eq 'Fixed' -and $_.FileSystem -eq 'NTFS' -and $_.DriveLetter })
if (-not $vols.Count) { $vols = @([pscustomobject]@{ DriveLetter = "$env:SystemDrive".TrimEnd(':') }) }
if (Get-Command Write-VolumeCache -ErrorAction SilentlyContinue) {
  foreach ($v in $vols) { Write-VolumeCache -DriveLetter $v.DriveLetter -ErrorAction Stop }
} else {
  Add-Type -TypeDefinition @"
using System; using System.Runtime.InteropServices;
public static class AgentpcFlush {
  [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
  static extern IntPtr CreateFileW(string name, uint access, uint share, IntPtr sa, uint disposition, uint flags, IntPtr template);
  [DllImport("kernel32.dll", SetLastError = true)]
  static extern bool FlushFileBuffers(IntPtr handle);
  [DllImport("kernel32.dll")]
  static extern bool CloseHandle(IntPtr handle);
  public static bool Volume(string letter) {
    IntPtr h = CreateFileW("\\\\.\\" + letter + ":", 0x40000000, 3, IntPtr.Zero, 3, 0, IntPtr.Zero);
    if (h == new IntPtr(-1)) return false;
    try { return FlushFileBuffers(h); } finally { CloseHandle(h); }
  }
}
"@
  foreach ($v in $vols) { if (-not [AgentpcFlush]::Volume("$($v.DriveLetter)")) { exit 1 } }
}"#;

/// The line both job-record scripts print once agentpc's job records are gone.
pub const CLEARED: &str = "AGENTPC_CLEARED";

/// Bash: delete agentpc's job records in a Linux guest, the directory `~/agentpc-bg` (the only
/// place list_jobs and get_job_status read; a job's systemd scope does not survive the cold
/// boot), and nothing else. A symlink there is removed, never followed. Prints CLEARED, or
/// exits 1.
pub const LINUX_CLEAR_RECORDS: &str = r#"d=~/agentpc-bg
rm -rf -- "$d" || exit 1
if [ -e "$d" ] || [ -L "$d" ]; then exit 1; fi
echo AGENTPC_CLEARED"#;

/// PowerShell 5.1: the same in a Windows guest: `%USERPROFILE%\agentpc-bg` and the scheduled
/// tasks background jobs ran as (`agentpc-bg-<id>`; get_job_status reads them too, and nothing
/// unregisters them when a job ends). `Directory.Delete` removes a junction there without
/// following it. Other tasks and files are left alone. Listing every task (no wildcard, so no
/// "no match" error to tell apart) must succeed: a Task Scheduler that can't answer yet, or a
/// task that won't unregister, fails the cleanup. Names match case-sensitively, to the end.
/// Prints CLEARED, or exits 1.
pub const WINDOWS_CLEAR_RECORDS: &str = r#"$d = "$env:USERPROFILE\agentpc-bg"
if ([IO.Directory]::Exists($d)) { [IO.Directory]::Delete($d, $true) }
elseif ([IO.File]::Exists($d)) { [IO.File]::Delete($d) }
if ([IO.Directory]::Exists($d) -or [IO.File]::Exists($d)) { exit 1 }
function AgentpcJobTasks { @(Get-ScheduledTask -ErrorAction Stop | Where-Object { $_.TaskName -cmatch '^agentpc-bg-[1-9][0-9]{0,19}\z' }) }
try {
  foreach ($t in (AgentpcJobTasks)) { Unregister-ScheduledTask -TaskName $t.TaskName -TaskPath $t.TaskPath -Confirm:$false -ErrorAction Stop }
  if ((AgentpcJobTasks).Count) { exit 1 }
} catch { exit 1 }
'AGENTPC_CLEARED'"#;

/// Printed by the settle scripts, one per line, for a step that failed.
pub const CLOCK_FAILED: &str = "agentpc-failed: clock";
pub const ZONE_FAILED: &str = "agentpc-failed: zone";
pub const FEX_FAILED: &str = "agentpc-failed: fex";

/// Printed by a ready guest that wants the time, on a line of its own.
pub const TIME_WANTED: &str = "agentpc-time?";

/// Printed before the Windows name the guest found for the Mac's time zone.
pub const ZONE_NAME: &str = "agentpc-zone: ";

/// A guest reply's lines (Windows PowerShell may start its output with a UTF-8 BOM).
pub fn said_lines(said: &str) -> impl Iterator<Item = &str> {
    said.lines()
        .map(|l| l.trim_start_matches('\u{feff}').trim())
}

/// `ops::ready_and_settled`'s script for a Linux guest. If `ready` succeeds, it asks for the time
/// (`TIME_WANTED`) and settles the guest (see `ops::settle_guest`) with the one that comes back on
/// standard input, in seconds since 1970; every step runs, and the exit code is 0. Else it
/// exits with 1.
pub fn linux_settle(ready: &str, zone: Option<&str>, fex: Option<&str>) -> String {
    let mut s = format!(
        "{ready} || exit 1; echo '{TIME_WANTED}'; IFS= read -r t; \
         sudo date -s \"@$t\" >/dev/null || echo '{CLOCK_FAILED}'"
    );
    if let Some(mode) = fex {
        s += &format!("; sudo /usr/local/sbin/agentpc-fex-tso {mode} >&2 || echo '{FEX_FAILED}'");
    }
    if let Some(tz) = zone {
        s += &format!("; sudo timedatectl set-timezone {tz} || echo '{ZONE_FAILED}'");
    }
    s
}

/// `ops::settle_guest`'s script for a macOS guest, the same without the question.
pub fn macos_settle(ms: u128, zone: Option<&str>) -> String {
    let mut s = format!(
        "sudo date -f %s {} >/dev/null || echo '{CLOCK_FAILED}'",
        ms / 1000
    );
    if let Some(tz) = zone {
        s += &format!(
            "; sudo systemsetup -settimezone {tz} >/dev/null 2>&1 || echo '{ZONE_FAILED}'"
        );
    }
    s
}

/// `ops::settle_guest`'s script for Windows. `known` is the zone's Windows name when an earlier
/// guest looked it up.
pub fn windows_settle(ms: u128, zone: Option<&str>, known: Option<&str>) -> String {
    let mut s = format!(
        "try {{ Set-Date -Date ([DateTimeOffset]::FromUnixTimeMilliseconds({ms}).LocalDateTime) \
         -ErrorAction Stop | Out-Null }} catch {{ [Console]::Error.WriteLine($_); '{CLOCK_FAILED}' }}\n"
    );
    match (zone, known) {
        (None, _) => {}
        (Some(_), Some(name)) => s += &format!("$w = '{name}'\n"),
        // Windows PowerShell 5.1 (.NET Framework) can't map IANA ids, but Windows ships ICU.
        (Some(tz), None) => {
            s += &format!(
                r#"$w = $null
try {{
Add-Type -ErrorAction Stop -TypeDefinition @"
using System; using System.Runtime.InteropServices; using System.Text;
public static class AgentpcIcu {{
  [DllImport("icu.dll", CharSet = CharSet.Unicode)]
  static extern int ucal_getWindowsTimeZoneID(string id, int len, StringBuilder w, int cap, ref int st);
  public static string Win(string iana) {{
    var sb = new StringBuilder(128); int st = 0;
    int n = ucal_getWindowsTimeZoneID(iana, iana.Length, sb, sb.Capacity, ref st);
    return (st > 0 || n <= 0) ? null : sb.ToString(0, n);
  }}
}}
"@
$w = [AgentpcIcu]::Win('{tz}')
if ($w) {{ '{ZONE_NAME}' + $w }}
}} catch {{ [Console]::Error.WriteLine($_) }}
"#
            );
        }
    }
    if zone.is_some() {
        s += &format!(
            "if ($w) {{ tzutil /s $w }}\n\
             if (-not $w -or $LASTEXITCODE) {{ '{ZONE_FAILED}' }}\n"
        );
    }
    s + "exit 0"
}

/// What the Linux paste script prints when the image has no xclip.
pub const NO_XCLIP: &str = "AGENTPC_NO_XCLIP";

/// Bash, run with the desktop session's environment (`DISPLAY` and the rest): put the text on
/// stdin on both X selections for the viewer's paste: CLIPBOARD (what Ctrl+V and menus paste)
/// and PRIMARY (what terminals paste on Shift+Insert, the key the viewer presses). xclip keeps a
/// selection: it reads the file, then forks a child that holds it until something else takes
/// it. Its parent can exit before the child owns the selection, so this waits (up to ~2 s)
/// until each selection reads back what was sent. The text only ever sits in a 0600 temp file,
/// removed on exit. Prints NO_XCLIP and exits 3 when the image lacks xclip; exits 1 on any
/// other failure.
pub const LINUX_PASTE: &str = r#"umask 077
command -v xclip >/dev/null 2>&1 || { cat >/dev/null; echo AGENTPC_NO_XCLIP; exit 3; }
f=$(mktemp "${TMPDIR:-/tmp}/agentpc-paste.XXXXXX") || exit 1
trap 'rm -f "$f" "$f.got"' EXIT
cat >"$f" || exit 1
for sel in clipboard primary; do
  xclip -selection "$sel" -i "$f" </dev/null >/dev/null 2>&1 || { echo "xclip could not set the $sel selection"; exit 1; }
done
for sel in clipboard primary; do
  i=0
  until xclip -selection "$sel" -o 2>/dev/null | head -c 4096 >"$f.got" && head -c 4096 "$f" | cmp -s - "$f.got"; do
    i=$((i + 1))
    [ "$i" -lt 40 ] || { echo "the $sel selection did not take the text"; exit 1; }
    sleep 0.05
  done
done"#;

/// The same in a macOS guest. SSH sets no locale, and pbcopy would then read the text as Mac Roman.
pub const MACOS_PASTE: &str = "LC_CTYPE=UTF-8 pbcopy || { echo 'pbcopy failed'; exit 1; }";

/// PowerShell 5.1: the same in a Windows guest. The clipboard belongs to the logged-in
/// desktop session, which SSH (Session 0) can't reach, so the text goes to a temp file and a
/// one-off scheduled task in the interactive session runs `Set-Clipboard` (under a headless
/// console, so no window takes the focus the following paste key needs). The task, the file and
/// its folder are removed whatever happens. Exits 1 with the reason on failure.
pub const WINDOWS_PASTE: &str = r#"$d = Join-Path $env:TEMP ('agentpc-paste-' + [guid]::NewGuid().ToString('N'))
$text = Join-Path $d 'text'; $done = Join-Path $d 'done'; $ps = Join-Path $d 'set.ps1'
New-Item -ItemType Directory -Force $d | Out-Null
$err = $null
try {
  $ms = New-Object IO.MemoryStream
  [Console]::OpenStandardInput().CopyTo($ms)
  [IO.File]::WriteAllBytes($text, $ms.ToArray())
  $set = "try { Set-Clipboard -Value ([IO.File]::ReadAllText('$text', [Text.Encoding]::UTF8)); `$r = 'ok' } catch { `$r = 'Set-Clipboard failed: ' + `$_ }; [IO.File]::WriteAllText('$done.tmp', `$r); Move-Item '$done.tmp' '$done'"
  [IO.File]::WriteAllText($ps, $set, (New-Object Text.UTF8Encoding $true))
  $task = Split-Path $d -Leaf
  $a = New-ScheduledTaskAction -Execute 'conhost.exe' -Argument "--headless powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File `"$ps`""
  $p = New-ScheduledTaskPrincipal -UserId $env:USERNAME -LogonType Interactive
  $s = New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -ExecutionTimeLimit (New-TimeSpan -Minutes 1)
  Register-ScheduledTask -TaskName $task -Action $a -Principal $p -Settings $s -Force | Out-Null
  try {
    Start-ScheduledTask -TaskName $task
    $until = (Get-Date).AddSeconds(15)
    while (-not (Test-Path $done) -and (Get-Date) -lt $until) { Start-Sleep -Milliseconds 100 }
  } finally {
    Unregister-ScheduledTask -TaskName $task -Confirm:$false -ErrorAction SilentlyContinue
  }
  if (-not (Test-Path $done)) { $err = 'the clipboard task did not finish within 15 s' }
  elseif (($r = [IO.File]::ReadAllText($done)) -ne 'ok') { $err = $r }
} catch {
  $err = "$_"
} finally {
  Remove-Item -Recurse -Force $d -ErrorAction SilentlyContinue
}
if ($err) { $err; exit 1 }"#;
