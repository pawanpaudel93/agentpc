//! Guest-side scripts for checkpoint_vm's flush, for create_vm(from_checkpoint)'s job-record
//! cleanup, for copying files and folders, for the viewer's paste, and for what every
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

/// What `merge_folder` says when a copy is one for scp.
pub const FOR_SCP: &str = "AGENTPC_FOR_SCP";

/// `unpack_folder` for a Linux guest, with the result `scp -r` has there: the files' times are
/// of the copy, and one that is there already is written in place, with its own permissions.
/// tar would replace it, so into an existing folder it unpacks apart, and the files are written
/// from there. Where scp would write through a link to a folder, or say why it can't write, it
/// leaves the copy to scp, before anything is written.
pub fn merge_folder(guest: &str, name: &str) -> String {
    format!(
        r#"{}; n={}; if [ -d "$p" ] && [ -n "$n" ]; then p=$p/$n; fi
if [ ! -e "$p" ] && [ ! -L "$p" ]; then mkdir "$p" && {GUEST_TAR} -xmf - -C "$p"; exit; fi
for_scp() {{ echo {FOR_SCP} >&2; exit 1; }}
[ -d "$p" ] && [ -w "$p" ] && t=$(mktemp -d /var/tmp/agentpc-copy.XXXXXXXX) || for_scp
trap 'chmod -R u+rwx "$t"; rm -rf "$t"' EXIT
{GUEST_TAR} -xmf - -C "$t" || for_scp
case $p in /*) ;; *) p=$PWD/$p ;; esac
there=()
while IFS= read -r -d '' e; do
  to=$p/${{e#?/}}
  if [[ $e = d/* && ! -L $to && -d $to && -w $to && -x $to ]] || [[ ! -e $to && ! -L $to ]]; then continue; fi
  [[ $e = f/* && -f $to && -w $to ]] || for_scp
  there+=("${{e#f/}}")
done < <(find "$t" -mindepth 1 \( -type d -o -type f \) -printf '%y/%P\0' -o -delete)
if [ ${{#there[@]}} -gt 0 ] && command -v perl >/dev/null; then
  (cd "$t" && printf '%s\0' "${{there[@]}}" | P=$p perl -n0e '{OVERWRITE}') || exit 1
fi
cp -r "$t/." "$p""#,
        set_path(guest),
        quote(name)
    )
}

/// Perl: write each file it is told of over the one of that name in $P, and delete it here.
/// `cp` empties the old one first, which makes ext4 write each new one to disk when it's closed
/// (about ten times slower). It does the ones left, or all without a
/// perl, and says why where one can't be opened (a program that runs), as `scp` does.
const OVERWRITE: &str = r#"use Fcntl; chomp; $to = "$ENV{P}/$_";
sysopen(my $in, $_, O_RDONLY) && sysopen(my $out, $to, O_WRONLY) or next;
while ($n = sysread($in, $b, 1 << 18) // die "$_: $!\n") {
  for ($o = 0; $o < $n; $o += $w) { $w = syswrite($out, $b, $n - $o, $o) // die "$to: $!\n" }
}
truncate($out, -s $in) && close $out or die "$to: $!\n"; unlink"#;

/// Bash, on a Linux guest: a file or folder as `scp -r` would read it, following links. First
/// says which: `folder`, then a tar of what is in it, or `file <permissions>`, then its content.
/// Exits 3, having said nothing, for anything else, which scp can say more about.
pub fn send(guest: &str) -> String {
    // GNU tar's exit code 1 is for a file that changed while it was read, which scp doesn't
    // mind, but also for one it left out, a link that leads nowhere, or filled up with zeros.
    // Links that lead back to a folder above them it would follow for ever.
    format!(
        r#"{}; if [ -d "$p" ]; then
if LC_ALL=C find -L "$p" -false 2>&1 | grep -q 'File system loop'; then exit 3; fi
echo folder; exec 3>&1
said=$({GUEST_TAR} --format=gnu --hard-dereference -chf - -C "$p" . 2>&1 >&3); c=$?
printf '%s\n' "$said" >&2; [ $c = 1 ] || exit $c
case $said in *"File removed before"*|*"File shrank"*) exit 1 ;; esac
elif [ -f "$p" ] && [ -r "$p" ]; then stat -L -c 'file %a' -- "$p" && exec cat -- "$p"
else exit 3; fi"#,
        set_path(guest)
    )
}

/// PowerShell 5.1: write the pending data of every fixed NTFS volume with a drive letter to disk
/// with `fsutil volume flush` (Windows' documented way to flush a whole volume), or where that
/// fails, `Write-VolumeCache`: loading that cmdlet alone takes seconds, and half a minute in
/// emulation. Exits nonzero if a volume could not be flushed.
pub const WINDOWS_FLUSH: &str = r#"$found = 0
foreach ($v in [IO.DriveInfo]::GetDrives()) {
  if ($v.DriveType -ne 'Fixed' -or -not $v.IsReady -or $v.DriveFormat -ne 'NTFS') { continue }
  $letter = $v.Name.Substring(0, 1); $found++
  fsutil volume flush "${letter}:" | Out-Null
  # A letter given to a folder (`subst`) is no volume.
  if ($LASTEXITCODE -and (Get-Volume -DriveLetter $letter -ErrorAction SilentlyContinue)) { Write-VolumeCache -DriveLetter $letter -ErrorAction Stop }
}
if (-not $found) { exit 1 }"#;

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
pub const NETWORK_FAILED: &str = "agentpc-failed: network";

/// Printed by a ready guest that wants the time, on a line of its own.
pub const TIME_WANTED: &str = "agentpc-time?";

/// Printed before the Windows name the guest found for the Mac's time zone.
pub const ZONE_NAME: &str = "agentpc-zone: ";

/// A guest reply's lines (Windows PowerShell may start its output with a UTF-8 BOM).
pub fn said_lines(said: &str) -> impl Iterator<Item = &str> {
    said.lines()
        .map(|l| l.trim_start_matches('\u{feff}').trim())
}

/// There while the desktop starts over, so that the next try waits for that if one is cut short.
const NEW_DESKTOP: &str = "/run/agentpc-new-desktop";

/// `ops::ready_and_settled`'s script for a Linux guest. If `ready` succeeds, it asks for the time
/// (`TIME_WANTED`) and settles the guest (see `ops::settle_guest`) with the one that comes back on
/// standard input, in seconds since 1970 (not in a container, whose clock is this computer's); every step runs, and the exit code is 0. Else it
/// exits with 1. `network` is `hostnet::command`. A guest that has just booted gets that before it is
/// ready, and `booted` is the file with what an earlier start gave it: the desktop may be up by then
/// with the old settings, which it and the user's systemd hand to each program they start, so both
/// start over.
pub fn linux_settle(
    ready: &str,
    zone: Option<&str>,
    fex: Option<&str>,
    network: &str,
    booted: Option<&str>,
) -> String {
    let mut s = format!("network() {{ {network}; }}; ");
    if let Some(given) = booted {
        s += &format!(
            "old=$(cat {given} 2>/dev/null); network >&2 </dev/null; \
             if [ -n \"$old\" ] && [ \"$old\" != \"$(cat {given} 2>/dev/null)\" ]; then \
             sudo touch {NEW_DESKTOP}; fi; \
             if [ -e {NEW_DESKTOP} ]; then was=$(pgrep -xo xfce4-session); \
             sudo flock {NEW_DESKTOP}.lock sh -c \"[ -e {NEW_DESKTOP} ] || exit 0; \
             systemctl stop lightdm; systemctl restart user@$(id -u); systemctl start lightdm; \
             rm -f {NEW_DESKTOP}\" \
             >&2 </dev/null; n=0; \
             while [ -n \"$was\" ] && kill -0 \"$was\" 2>/dev/null && [ $n -lt 50 ]; do \
             n=$((n + 1)); sleep 0.1; done; fi; "
        );
    }
    s += &format!(
        "{ready} || exit 1; echo '{TIME_WANTED}'; IFS= read -r t; \
         [ -d /run/agentpc ] || sudo date -s \"@$t\" >/dev/null || echo '{CLOCK_FAILED}'"
    );
    if let Some(mode) = fex {
        s += &format!("; sudo /usr/local/sbin/agentpc-fex-tso {mode} >&2 || echo '{FEX_FAILED}'");
    }
    s += &format!("; network >&2 || echo '{NETWORK_FAILED}'");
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
/// guest looked it up; `network` is `hostnet::windows_command`. `ms` was the time when PowerShell
/// was asked for; it can take seconds to get here.
pub fn windows_settle(ms: u128, zone: Option<&str>, known: Option<&str>, network: &str) -> String {
    let mut s = format!(
        "try {{ $up = (Get-Date) - [Diagnostics.Process]::GetCurrentProcess().StartTime; \
         Set-Date -Date ([DateTimeOffset]::FromUnixTimeMilliseconds({ms}).LocalDateTime + $up) \
         -ErrorAction Stop | Out-Null }} catch {{ [Console]::Error.WriteLine($_); '{CLOCK_FAILED}' }}\n"
    );
    s += &format!(
        "try {{ {network} }} catch {{ [Console]::Error.WriteLine($_); '{NETWORK_FAILED}' }}\n"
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
