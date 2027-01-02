---
name: agentpc
description: Use agentpc to get an instant, resettable Windows, macOS, Ubuntu or Arch Linux ARM desktop VM on the user's own computer (a Mac or Linux). Use it when a task needs a real, clean Windows, macOS or Linux machine, such as testing an installer, script or app on a fresh OS, reproducing a platform-specific bug, operating a GUI application, running x86_64 Linux programs or amd64 containers on a Mac, or taking screenshots of a desktop, and when the user mentions agentpc or asks for a Windows, macOS, Ubuntu or Arch Linux (ARM) VM.
---

# agentpc: instant, resettable desktops

agentpc runs Windows 11, macOS, Ubuntu (24.04 by default, or another release) and Arch Linux ARM
VMs locally and exposes them through the `agentpc` MCP server. A new VM is ready in about 1 s
(Ubuntu, Arch) or 4 s (Windows) and can be reset to a clean install just as fast, so treat VMs as
throwaway sandboxes.

## If the tools are missing

If the agentpc tools (`list_vms`, `create_vm`, ...) aren't available, the `agentpc` binary isn't installed or isn't on `PATH`.
Tell the user to install it (Apple Silicon Mac, or x86_64 or ARM64 Linux; without KVM it needs a version newer than 0.2.2, and Windows VMs are slow), then restart the session:

```sh
curl -fsSL https://agentpc.pawanpaudel.com.np/install.sh | sh
```

## Tools

"The Mac" below is the computer agentpc runs on, which can also be a Linux one. On an x86_64 Linux
computer guests are x86_64 too: x64 Windows and x86 Linux programs run directly, so ignore what is
said about `x86apps`, FEX and Prism, and Ubuntu and Arch images are built on first use, not downloaded.
i386 programs on Ubuntu first need `sudo dpkg --add-architecture i386 && sudo apt update`, then their
libraries (`libc6:i386`). A checkpoint pauses a running VM while its memory is saved, on ext4 too: its
disk is not copied. Space a deleted checkpoint held there can be freed a while later, as the VM runs.
Rarely (a slow disk, much data) `checkpoint_vm` is refused after 2 minutes because the VM's disk files are
being merged: the VM runs on, so try again in a few minutes. (agentpc 0.2.1 and older copy the whole
disk on ext4, with the VM paused.)
In Linux VMs, commands share an SSH login while a new one would give them the same: a changed group,
`/etc/environment`, limit or PAM or sshd setting counts for the very next command. Only a PAM or sshd
setup file edited in place with its old date kept goes unnoticed, until the next login.

| Tool | Use |
| --- | --- |
| `list_vms` | VMs (owner, state, size, checkpoints, viewer and, for running x86apps VMs, `x86_tso`) and the available images with OS versions. Start here. |
| `create_vm(os, version?, name?, memory_gb?, cpus?, offline?, open_in_browser?, from_checkpoint?)` | New VM (`ubuntu`, `windows`, `macos`, `arch` or `t3os`, optionally a version such as `22.04`, `x86apps` or `22.04-x86apps`; x86apps is for 22.04 and 24.04 only); returns when the desktop is ready. `name`: up to 64 letters, digits, `.` `-` `_`; retrying with the same `name` and image in the same session returns the VM already made (booting it if stopped). `memory_gb` 2–64, `cpus` 1–16 (default 4); macos needs at least 4 GB and 2. `offline: true` cuts it off from the internet and this Mac. `open_in_browser: true` opens the ready VM’s viewer in the Mac’s default browser (default false; not a saved VM setting). A browser-launch failure warns without failing creation. `from_checkpoint: "<vm>/<label>"` makes a new, independent VM from that checkpoint's disk (the source may be running or stopped; `os` may then be omitted, and `os`/`version`, if given, must be the source's image): it boots cold (~15 s Ubuntu and Arch, ~25 s Windows), so `memory_gb`/`cpus` are free; the checkpoint's memory, port forwards, owner, `offline` and job records are not carried over (`list_jobs` starts empty), and deleting the source or the checkpoint later doesn't affect it. Retrying with the same `name` and `from_checkpoint` returns the VM already made. Errors before any work: `invalid_checkpoint_ref`, `no_such_vm`, `no_such_checkpoint`, `image_mismatch`. |
| `start_vm` / `stop_vm` | Boot a stopped VM / shut one down |
| `reset_vm(name)` | Discard all changes: back to a clean install |
| `checkpoint_vm(name, label)` / `restore_vm(name, label)` / `delete_checkpoint(name, label)` | Save the VM's disk and memory; go back to that state in seconds; or drop one checkpoint. On a running VM the guest first writes its pending data to disk (at most ~10 s, or ~80 s on Windows without KVM; if that fails the reply says "not flushed" and the checkpoint is still saved). `create_vm(from_checkpoint)` starts new VMs from a checkpoint |
| `delete_vm(name)` | Delete a VM with its disk and checkpoints |
| `take_screenshot(name, save_to?)` | PNG screenshot; works even while booting or hung (a container's only while its desktop is up; else `read_vm_log`). `save_to` also writes it to a Mac path |
| `run_command(name, command, timeout?, background?)` | Shell command: PowerShell on Windows, bash on macOS, Ubuntu and Arch. Returns typed `structuredContent` (`state`, `exit_code`, `stdout`, `stderr`, `timed_out`, `termination_confirmed`, `effect_unknown`, `job_id`, ...) plus the readable `exit code: N` text; each stream is trimmed to its first and last 10,000 characters. At a foreground run's `timeout` (default 120 s) agentpc attempts to stop it and returns its partial output, and the reply says whether the stop was confirmed; `background: true` (servers, long jobs) returns a job id to poll with `get_job_status`. See "Running commands" |
| `get_job_status(name, id, tail_lines?, wait_seconds?, cursor?)` | Job state (queued, running, exited with its code, stopped, ended without an exit code, or missing) plus its log, typed. `wait_seconds` (0 by default, at most 30) waits without ever stopping the job; `cursor` reads the log incrementally. Also takes a foreground run's `job_id`. See "Watching jobs" |
| `list_jobs(name, limit?, cursor?)` | Find jobs again when their id was lost (a cancelled or disconnected `run_command`): the VM's job records, newest id first, metadata only, never a command or output. `limit` 1 to 100 (default 20); `next_cursor` continues. Read-only. See "Finding jobs again" |
| `wait_for_service(name, guest_port, protocol?, timeout_seconds?, path?, expected_status?, job_id?)` | Wait until a TCP port accepts a connection, or an HTTP path answers its expected status, on the VM's own `127.0.0.1`. `timeout_seconds` 1 to 120 (default 30). Read-only: never stops the service or a job. See "Waiting for a service" |
| `stop_job(name, id)` | Stop a background job (or a foreground run's `job_id`) and everything it started (best effort on macOS: what carries the job's mark, and its descendants); for an exited job, only what it left running |
| `upload_file` / `download_file` | Copy files or folders between this Mac and a VM. To and from macOS VMs, folders keep their symbolic links, so an app keeps its signature. A download leaves out links that lead out of the folder, and names them |
| `forward_port(name, guest_port, host_port?, protocol?)` | Reach a server in the VM from the Mac at `127.0.0.1:<host_port>` (a free port if omitted). TCP (default) is an SSH tunnel: reaches a server on the guest's own `127.0.0.1` (on macOS also `::1`, where `localhost` servers listen). `protocol: "udp"` is a QEMU host forward: the guest server must listen on `0.0.0.0`; not on offline VMs. Lasts until the VM stops |
| `list_forwards(name)` / `delete_forward(name, host_port, protocol?)` | List a VM's forwards (with protocol) / stop one |
| `read_vm_log(name, which, tail_lines?)` | Tail a VM's `qemu` or `serial` log when it won't boot or the desktop is unreachable. macOS VMs only have `qemu` |
| `list_desktop_tools(name, tool?)` | Desktop-control tools in that VM with their required arguments and read-only marks, or one tool's full schema with its annotations |
| `use_desktop_tool(name, tool, arguments?)` | Call a GUI tool: click, type, launch apps, read the UI tree. A wrong name returns close matches. Marked destructive |
| `inspect_desktop(name, tool, arguments?)` | Read-only twin of `use_desktop_tool` (same arguments): runs a tool only if the VM's driver explicitly marks it read-only, and refuses anything else before dispatching it. See "Looking without acting" |

## How to work

1. `list_vms` to see images and existing VMs, then `create_vm` your own VM for the task with a
   name that identifies it (e.g. the task or your agent name). Don't reuse a VM you didn't create.
2. Prefer `run_command` for anything a shell can do. It's faster and more reliable than the GUI.
   Use `upload_file` to bring in what you need to test (an installer, a script, a build).
3. Before a risky or slow-to-redo step (an installer, a config change), `checkpoint_vm` so
   `restore_vm` can undo it in seconds instead of rebuilding from `reset_vm`. Port forwards
   (TCP and UDP) must be set up again after a restore.
4. For GUI work, loop: look (`take_screenshot`, or `inspect_desktop` with a UI-snapshot tool), act
   (`use_desktop_tool`), then look again to verify.
5. Call `list_desktop_tools` once per VM to learn the exact tool names and required arguments.
   A call with wrong arguments returns that tool's argument list; a wrong tool name returns
   close matches ("did you mean ..."). The desktop driver is pinned per image so tools match
   these docs: don't update it inside a VM (`reset_vm` restores it). If a reply starts with a
   reconnect note (the VM or its driver restarted), earlier snapshot ids and browser sessions
   are gone: take a new snapshot and run `browser_prepare` again.
6. When finished, `delete_vm` VMs you created, unless the user wants to keep them.

## Running commands

`run_command` returns `structuredContent` (its `outputSchema`, `schema_version` 1) and one text block
holding the readable `exit code: N` / `--- stdout ---` / `--- stderr ---` text. The text is not a JSON
copy, so a client that joins text blocks sees the same text as ever. Read the typed fields and trust
`isError`:

- `state`: `exited` (`exit_code` is its code), `timed_out`, `not_started` (it never ran),
  `connection_lost` (SSH failed while it may have been running), `started` (a background job) or
  `cancelled` (its request was cancelled and agentpc tried to stop it; see "Cancellation").
- `stdout`, `stderr`, `stdout_bytes`, `stderr_bytes`, `stdout_truncated`, `stderr_truncated`,
  `output_truncated`; `timed_out`, `request_cancelled`, `termination_confirmed`, `effect_unknown`, `recovery_action`, `error`;
  `execution_id` (issued to each run; null only when the call failed before one was, such as an unknown or stopped VM), `job_id` (background jobs, and foreground runs whose fate is
  uncertain) and `log_path`.
- `isError` is true for any nonzero exit, any timeout (even when the command's own code is known to be
  0), any cancelled request, and any run that did not start or lost its connection. It is false only for exit 0 and a
  background start. Foreground exit codes are the low 8 bits SSH reports (Windows `exit -1` reads 255).
- At `timeout`, agentpc attempts to stop the command and what it started, and keeps the partial output.
  `termination_confirmed: true` means it verified that none of the processes it identified is left: on
  Linux the command's own systemd cgroup (a transient user scope, or a group in that of the login it shares) when the guest's user manager is available, the
  processes marked with its execution id and their descendants (all that is checked without a user
  manager, where a process that clears its environment and detaches can be missed), and its verified
  root; on Windows its verified process tree (best effort: a process whose launcher had exited can be
  missed); on macOS the marked processes, their descendants and the verified root, best effort. It is not a sandbox guarantee. System services (`systemctl`), other systemd units, and Windows
  services, scheduled tasks and WMI-created processes are not covered. With
  `termination_confirmed: false` or `effect_unknown: true` (`connection_lost` with `effect_unknown: true`
  included) it may still be running: use `job_id` with `get_job_status` / `stop_job` and don't rerun it
  before you know. A `connection_lost` with `effect_unknown: false` carries the VM's recorded `exit_code`
  (it finished; its output may be incomplete) and a null `job_id`. `retry` in
  `recovery_action` means it provably never ran; agentpc never retries a command itself.
- After a timeout the reply usually follows within a few seconds, and at most about 50 seconds later
  while agentpc finishes its bounded cleanup.
- A command whose exit code the VM recorded but whose run had not ended by the timeout (a child it left
  may have held its output, or it ended right at the deadline) returns that exit code with
  `timed_out: true`, after cleanup verified that none of the processes agentpc identified remains: start
  servers with `background: true`.
- On Linux and macOS a foreground command is limited to 92 KiB (94,208 UTF-8 bytes) of text (base64 in one SSH
  command line, and an environment string, each capped at 128 KiB by Linux's kernel). agentpc checks it
  before sending: a bigger one is `not_started` with no `execution_id` and no `recovery_action`. For a
  bigger script, `upload_file` it and run the file.

## Cancellation

A foreground `run_command` whose request is cancelled (the client's `notifications/cancelled`), whose
client disconnects or whose MCP session ends is stopped in the VM like a timeout (bounded, identity
checked, never retried), with `request_cancelled: true` and `isError`:

- `state: cancelled` with `termination_confirmed: true`: stopped and verified. `state: exited` with its
  `exit_code`: it had already finished. `state: not_started` (no `recovery_action`): it never began.
  `state: cancelled` with `termination_confirmed: false`, `effect_unknown: true` and
  `recovery_action: stop_job`: it may still be running; use the `job_id` with `get_job_status` /
  `stop_job` and don't rerun it before you know.
- A client that cancelled usually never receives the reply. Find the run with `list_jobs`; then
  `get_job_status` shows `stopped` with `stop_reason: request_cancelled` (or `not_started`).
- A `background: true` start is detached on purpose: cancelling its request, disconnecting or ending
  the session does not stop the job. End it with `stop_job`. A hard kill of the MCP server cleans up
  nothing; the job records stay in the VM.

## Watching jobs

`get_job_status` also returns typed `structuredContent` (`state`: `queued`, `running`, `exited`,
`stopped`, `ended`, `not_started`, `missing`, `unknown`; `exit_code`, `kind`, `stop_reason`, `log_tail`
or `output`, `has_more`, `next_cursor`, `cursor_reset`, `cursor_reset_reason`, `wait_timed_out`, `note`,
`error_code`) next to its `STATE: ...` text.

- `get_job_status {name, id}` answers at once with the last `tail_lines` (default 50) lines, at most
  16 KiB, as before, plus a `next_cursor` at the end of what it read.
- `wait_seconds` (0 to 30, default 0) waits for the job to leave `running`, or with a `cursor` for new
  output, then returns the current state with `wait_timed_out: true` if nothing happened. A wait only
  waits: it never stops the job. For longer waits call again with the last `next_cursor`.
- `cursor` (a `next_cursor`, or `"start"`) reads the log from that point, at most 16 KiB a reply; the
  next cursor advances by exactly the bytes returned, so reads neither repeat nor skip output (`has_more`
  says call again). It is opaque. UTF-8 characters are never split across reads; invalid bytes become
  U+FFFD with `invalid_utf8: true`; a byte-order mark is consumed unseen.
- A cursor that no longer matches (VM reset or restored, guest rebooted, log replaced, shortened,
  rewritten or removed) comes back with `cursor_reset: true` and a `cursor_reset_reason`, restarted at
  the log's beginning: discard what you assumed. Detection is best effort (it can miss a guest clock
  step, a Windows log recreated within NTFS tunneling, or a log rewritten with the same first 64 bytes).
- `missing` means nothing has recorded itself under that id yet. That does not prove the command never
  started: don't blindly retry. An unreachable VM is an error (`state: unknown`), never `ended`.
- An exited job that left a child running still reports its own exit code. A foreground `job_id` has
  status only (exited with its code, stopped at its timeout, or not started), no log to replay.

## Finding jobs again

`list_jobs {name, limit?, cursor?}` is read-only and returns typed `structuredContent` (`jobs`,
`limit`, `has_more`, `next_cursor`, `scan_truncated`, `note`, `error_code`) and one readable text block.
Per job: `job_id`, `kind`, `state`, `exit_code`, `stop_reason`, `log_available`, `records`,
`recorded_at`, `finished_at` and a `note` for an unresolved entry: never a command, environment, output,
log text or path.

- Newest id first; `limit` 1 to 100 (default 20, else `invalid_limit`). When `has_more` is true pass
  `next_cursor` as `cursor`: the next page continues below the last job shown, so jobs created meanwhile
  do not shift it.
- A cursor from before the VM was reset, restored or recreated is `cursor_stale`: the VM's generation
  changed, its records may differ from what the earlier pages listed (a restored checkpoint can keep
  some), so the listing cannot safely continue. Call again without a cursor. `invalid_cursor` is a
  malformed cursor or one of another VM.
- Best effort, not an immutable history: records age out, and a huge directory keeps only its first
  entries (`scan_truncated`), so jobs may be missing. A `queued`, `missing` or `unknown` entry is
  unresolved, not proof the command never started; don't blindly rerun it.
- Cancelling the call abandons only the listing; it writes nothing and stops nothing.

## Waiting for a service

`wait_for_service {name, guest_port, protocol?, timeout_seconds?, path?, expected_status?, job_id?}`
looks only at the VM's own IPv4 `127.0.0.1` (and `::1` on macOS; not another host, a URL or a proxy)
and is read-only.

- `protocol: "tcp"` (default): ready when a connection is accepted. `"http"`: ready when one `GET path`
  (`/` by default; a path, not a URL; no credentials in it, because it is echoed back and visible in the
  VM's process list) answers `expected_status` (default 200). `path` and `expected_status` are HTTP-only
  and refused with `tcp`. Redirects are not followed; no body, header or guest text is returned.
- `timeout_seconds` is 1 to 120 (default 30) and bounds the waiting, not the wall clock: a call can run
  about 5 s past it (on Windows without KVM, up to about 25 s), so with a short client timeout use a shorter one and call again.
- The result has `state` (`ready`, `timed_out`, `job_failed`, `cancelled`, `error`), the last `tcp`
  (`accepted`, `refused`, `timed_out`, `failed`, `unsupported`) or `http_outcome` (`status_matched`,
  `redirect`, `status_mismatched`, `no_response`, `malformed`) with `http_status`, `attempts`, `waited_ms`
  and `error_code`. Anything but `ready` is an error; `timed_out` keeps the last observation. No probe
  answer at all is `error` (`guest_unreachable`, `bad_guest_reply`), never a guess. `probe_unsupported`
  means the guest's bash has no `/dev/tcp` or it has no `timeout` command: check with `run_command`.
- `job_id` ends the wait early (`job_failed`) only for a proven failure: nonzero exit, stopped, or never
  started. Exited 0 (a server may outlive its wrapper), queued, running, ended without a code, missing or
  unreadable are not failure.
- Ready describes the endpoint, not a process: nothing checks who owns the port, so it does not prove
  `job_id` or any program is serving. Waiting never stops, restarts or signals the service or the job;
  cancelling it only stops probing. Each probe makes short-lived connections (and one GET), so it can
  consume a one-shot listener: don't point it at one.

## Looking without acting

`inspect_desktop` takes `use_desktop_tool`'s arguments but is annotated read-only (not destructive,
open-world: results can include web page text). It asks the VM's driver for the tool's annotations
before each dispatch and runs only a tool the driver explicitly marks `readOnlyHint: true`
(`list_desktop_tools` shows `[read-only]`); a tool marked otherwise, unmarked or unknown is refused
before it is dispatched (looking up the annotations does ask the VM's driver). After a dropped call the driver is asked again on the new connection, and the
call is re-sent only if the old connection had listed the tool read-only and the new one still does. The
marking is the driver's own claim: a guard against mistakes, not against a mislabelling driver.
Compact observation: `get_window_state` with `include_screenshot: false` returns the element tree
without a screenshot, and its `query` argument narrows it (`list_desktop_tools` with `tool` shows the
pinned driver's schema). Tools that act still go through `use_desktop_tool`.

## Windows (desktop tools from cua-driver)

- `launch_app` takes a name such as `notepad` and returns the `pid` and `window_id`s. It
  launches without stealing focus.
- `get_window_state(pid, window_id)` returns a `snapshot_id` and numbered elements; `click` and
  `type_text` take element `[N]` as `"element_token": "<snapshot_id>:N"`. (In an image made by agentpc
  0.2.4 or older they take `snapshot_id` and `element_index`, and pages are driven with
  `browser_navigate`, `browser_click` and `browser_type`: see `list_desktop_tools`.)
- `get_desktop_state` returns a screenshot of the whole screen.
- Input goes to the app in the background. Keys typed into whatever has focus (e.g. after
  `ctrl+l`), scroll, drag and right-click often need `"delivery_mode": "foreground"`; a reply
  that says "not verified" or "retry with foreground" means use it.
- If `get_window_state` comes back with no elements (modern Notepad does this), act by pixels:
  pass `x`/`y` read from the screenshot of that window's latest `get_window_state` call, which
  must have included one (the default). Also check for another window of the same app (a pop-up or dialog). Browser
  page content appears a few seconds after load; read again if it's missing.
- Modern apps (Notepad, Settings) ignore raw shortcuts like `ctrl+s`: use `invoke_menu` with a
  path such as `["File", "Save as"]`, or click the menu items.
- Dialogs, menus and pop-ups are separate windows: `list_windows` again to find them.
  Classic file dialogs don't take `set_value`: click the "File name" field, then `type_text`
  in the foreground. Several buttons can share a name (e.g. "Open"); pick the plain button,
  not the dropdown.
- The taskbar, Start menu and desktop aren't listed windows: use `click` with
  `"scope": "desktop"` and screen coordinates (`"button": "right"` for the desktop menu).
  `foreground_unavailable` can come back even when the click worked; check with a screenshot.
- `run_command` runs PowerShell as the `agent` administrator. The screen is 1280x800.
- Processes started over `run_command` end when the command returns: start servers and GUI apps
  with `background: true`. `forward_port` tunnels over SSH, so it reaches a server on the guest's
  own `127.0.0.1` with no Windows firewall change; a `protocol: "udp"` forward reaches the
  guest's network address, so its server must listen on `0.0.0.0` and be allowed through the
  firewall (`New-NetFirewallRule -Direction Inbound -Protocol UDP -LocalPort <port> -Action Allow`).
- SmartScreen, Windows Update and first-run pop-ups are turned off. Edge is the browser.
- It's a clean install: no Visual C++ redistributable, no .NET (only .NET Framework 4.8.1),
  no PowerShell 7. A missing `VCRUNTIME140.dll` means the app under test doesn't ship its
  runtime; report that rather than installing it, unless the user asks.

## macOS (desktop tools from cua-driver)

- `launch_app` takes a `bundle_id` (preferred, e.g. `com.apple.TextEdit`) or a `name` and returns
  the `pid` and its `windows`. `get_window_state` returns a `snapshot_id` and numbered elements,
  used as on Windows.
- Safari and Google Chrome are installed. To read a page: `launch_app` with
  `bundle_id: "com.google.Chrome"` and the URL in `urls`, then `get_window_state` on the window it
  returns. Don't use `additional_arguments` for it: an app that already runs never gets those, and
  the old page stays.
- `run_command` runs bash 3.2 as `agent`, with passwordless `sudo` and macOS's own (BSD) tools.
  Homebrew and the Xcode tools are not installed. The screen is 1280x800.
- System Integrity Protection is off in the guest, so don't use it to test what depends on SIP.
- Apple allows two running macOS VMs per Mac: stop or delete one before starting a third. VMs of
  one image share its machine identity (serial number, UUID), which a reply notes when two run together.
- A `checkpoint_vm` reply of "disk only" means this Mac can't save a macOS VM's memory:
  `restore_vm` then boots it.
- If a macOS VM can't start on a Mac that is only used over SSH, the user must log in at its screen
  once (Screen Sharing works) and unlock the login keychain.

## Ubuntu (desktop tools from cua-driver, XFCE on X11)

- `get_desktop_state` returns a screenshot plus the `pid` and `window_id` values other
  tools need.
- Keyboard and mouse tools need `"delivery_mode": "foreground"`.
- `launch_app` takes a command name such as `xfce4-terminal`.
- `run_command` runs bash as `agent`, with passwordless `sudo`. The screen is 1280x800.
- Opening a `.deb` (a double-click, or `xdg-open`) installs it with apt in a terminal window
  that closes on success and stays open on a failure.
- Google Chrome is installed. To read a page: `launch_app` with `name: "google-chrome"` and
  the URL in `additional_arguments`, then `get_window_state` on its window; the page's text,
  links and fields are in the tree.
- To drive a page with the browser tools: `browser_prepare` with `allow_launch: true` and
  `profile: {"mode": "isolated_new"}` returns a `target_id`, a `tab_id`, the `prepared_pid` and
  the `window_id`; then `browser_cdp` sends the tab one DevTools command: `Page.navigate` with a
  `url`, `Runtime.evaluate` with an `expression` and `returnByValue: true` (to read, fill or click),
  or `Input.*` with `"delivery_mode": "foreground"`. `get_browser_state` with the pid, the window
  and `include_snapshot: true` lists the page's elements. Pass the same `session` label on every
  call. A session ends after about 5 minutes without calls, or if the driver connection drops
  (the reply then says so): run `browser_prepare` again. `launch_app` with `urls` returns no pid.

## Arch (Arch Linux ARM: like Ubuntu, with pacman and Chromium)

- Arch Linux ARM is a community port of Arch. The desktop, `run_command` and desktop tools
  work as on Ubuntu.
- The browser is Chromium: use `name: "chromium"` wherever Ubuntu uses `"google-chrome"`;
  the browser tools work the same.
- Install packages with `sudo pacman -Syu --noconfirm <pkg>`: Arch doesn't support partial
  upgrades, and an image's package lists age. The first `-Syu` may upgrade the whole system:
  give `run_command` a longer `timeout` or `background: true`. After a kernel upgrade, reboot
  with `start_vm` before loading new modules.
- `/tmp` is a tmpfs, cleared at every boot (unlike Ubuntu's).

## Guest tips

- **Reaching the Mac / other VMs.** From a guest, `10.0.2.2` is the Mac host (a Mac dev server
  on `127.0.0.1` or `0.0.0.0` is reachable there). VMs can't reach each other directly: to let VM
  A hit a server in VM B, `forward_port(B, guest_port, host_port)`, then from A connect to
  `10.0.2.2:<host_port>`; for UDP pass `protocol: "udp"` and have B's server listen on `0.0.0.0`
  (a Windows guest also needs a firewall rule for it). An `offline: true` VM can't reach
  `10.0.2.2`; its forwarded TCP ports still work (UDP forwards don't). Every VM's own address
  is `10.0.2.15`, so a service that advertises its address advertises the same one from each
  VM; peers elsewhere reach it only through a forward.
- **Reboots.** A reboot (Windows Update, some installers) drops SSH. Call `start_vm` on the same
  VM — it waits until the desktop is ready again — then rerun the command. If its reply was
  `connection_lost` with `effect_unknown: true`, check it first with `get_job_status` and its `job_id`.
- **GUI installers** return immediately; run them silently and wait:
  `Start-Process installer.exe -ArgumentList '/S' -Wait -PassThru` (check `.ExitCode`).
- **Windows Update is disabled** in the image, which breaks DISM/`Add-WindowsCapability` optional
  features (.NET 3.5, RSAT, language packs). Re-enable temporarily:
  `Set-Service wuauserv -StartupType Manual; Start-Service wuauserv`, then set it back to `Disabled`.
- **Defender real-time protection is on** (only SmartScreen is disabled; an image built without KVM usually has it off) and may quarantine freshly
  built or unsigned test binaries. Exclude a path: `Add-MpPreference -ExclusionPath C:\work`
  (Tamper Protection can block `Set-MpPreference -DisableRealtimeMonitoring $true`).
- **x64 apps run, slower.** Windows is ARM64; x64 and x86 programs (installers, desktop apps,
  CLIs) run through Windows' built-in Prism emulation, roughly 2–4× slower than native. x64
  drivers, kernel-mode software and anti-cheat don't. Prefer an ARM64 build when one exists.
- **No KVM (many cloud machines).** With a `containers` note in `list_vms`, Ubuntu and Arch VMs run as
  containers: at full speed, but they share the computer's kernel (no kernel modules, not for hostile
  programs), and `checkpoint_vm` copies their disk only, so `restore_vm` starts them anew. Windows and macOS VMs there,
  and all with an `emulated` note, run in software emulation, many times slower: give commands longer
  timeouts or run them in the background, wait longer for windows, and make few VMs. On Windows there, `launch_app` may give up on a name:
  pass the program's `path` (`C:\Windows\System32\notepad.exe`) instead, and find its window with
  `list_windows` without a `pid`, as such a program may hand over to another process. If `get_window_state`
  says `capture_unavailable` (no screenshot in time), call it again as it was: it has no
  `capture_timeout_ms`, whatever the message says. (Needs an agentpc
  newer than 0.2.2; older ones refuse to start VMs there.)
- **Proxy / corporate CA.** On a Linux host, Ubuntu, Arch and Windows guests get its proxy (`https_proxy`, …) and added
  certificates at each start (agentpc newer than 0.2.2). macOS guests, and all on a Mac, inherit no proxy; set `HTTP(S)_PROXY` inside it and
  import a corporate root with `Import-Certificate` (Windows), `update-ca-certificates` (Ubuntu),
  `sudo trust anchor --store <cert>` (Arch) or `sudo security add-trusted-cert -d -r trustRoot -k
  /Library/Keychains/System.keychain <cert>` (macOS, in a Terminal on its desktop: its password dialog
  can't be answered over SSH).
  Mac VPNs apply automatically (the VM's NAT rides the Mac's network).
- **No GPU acceleration** (2D virtio GPU: WebGL is software or off; macOS draws with Apple's
  paravirtual GPU), **no audio device**, fixed
  1280x800 (t3os 1440x900).

## Rules

- Act only on VMs you created. Never `reset_vm`, `stop_vm`, `restore_vm` or `delete_vm` a VM
  you didn't create unless the user asks. VMs are resettable: `reset_vm` your own broken one
  instead of repairing it, and `delete_vm` it when done.
- Open the Mac’s browser only when the user asks to watch: `create_vm` with
  `open_in_browser: true`. Omit it otherwise; the viewer is still available. It is a per-call
  action, so a retry with it set can open another tab.
- To test untrusted software or offline behaviour, `create_vm` with `offline: true`: no internet
  and no access to the Mac, while `run_command`, files, desktop tools and `forward_port` work.
  Not for untrusted software where `list_vms` has a `containers` note: those VMs share the
  computer's kernel.
- For a heavy build, `create_vm` accepts `memory_gb` and `cpus`; a non-default size boots
  cold (~25 s Windows, ~15 s Ubuntu and Arch) instead of resuming in seconds.
- To set something up once and start many VMs from it: set up your VM, `checkpoint_vm` it,
  then `create_vm(from_checkpoint: "<vm>/<label>", name: ...)` for each new VM. Each one is
  independent (its own disk, owner, size and `offline`), boots cold (Windows takes a normal
  boot, not the seconds-long resume), and starts with no job records and no port forwards. It
  keeps the image's guest identity (hostname, agentpc's SSH key). To reuse one VM per task
  instead, `restore_vm` the checkpoint: that is fastest. Deleting a VM deletes its checkpoints,
  so create from a checkpoint before deleting its source. CLI: `agentpc create --from
  <vm>/<label> --name <name>`.
- Output that needs more than 10,000 characters from each end (`output_truncated`): write it to a
  file in the VM and `download_file` it.
- Don't create VMs you won't use. Each running VM uses 4 GB (Ubuntu, Arch) or 8 GB (Windows, macOS, Ubuntu t3os) of RAM.
- The first `create_vm ubuntu` downloads the Ubuntu image (~1.2 GB). Another Ubuntu release
  (`version: "22.04"`, `"26.04"`, ...) is fetched or built the same way (~3 min). A dated
  version (`"24.04-YYYYMMDD"`) pins one published build: download-only, never built.
- `create_vm arch` (rolling release; no version needed, `x86apps`, or `rolling-YYYYMMDD` /
  `rolling-x86apps-YYYYMMDD` to pin a published build)
  downloads the Arch image on first use, or builds it locally (~6 min) if the download fails.
- **t3os** (T3 Code, Claude Code, Codex and a private screen per agent, on Ubuntu 26.04): `create_vm(os:
  "t3os")`, 8 GB; the first one downloads the image, or builds it (~10 min) if none is published. T3 Code is installed
  but not started: `t3 up --lan --yes`, then `forward_port` 3773 and `t3 pair` for the pairing link.
  The user signs in to the agents themselves. The viewer and the
  desktop tools here show t3os's main screen (1440x900, Openbox with a bar at the bottom, no XFCE; an older
  image has the usual desktop). Its agents' screens are separate X displays. `t3os doctor` checks the guest.
  It needs an agentpc newer than 0.2.1.
- **x86 Linux programs** (x86_64 and i386) need an x86apps VM: `create_vm(os: "ubuntu" or
  "arch", version: "x86apps")`. FEX translates them to arm64, about 2× slower (JIT runtimes
  like Node 6–7×); run them directly (`./tool`). Go programs work (the image sets
  `GODEBUG=asyncpreemptoff=1` for them). x86 containers work too: install Docker (`sudo apt
  install docker.io` on Ubuntu; `sudo pacman -Syu --noconfirm docker && sudo systemctl start
  docker` on Arch), then `docker run --platform linux/amd64 ...`. x86 Electron/Chromium apps
  (VS Code, Slack, ...) need `--no-sandbox`. A missing x86 library on Ubuntu: `sudo apt install
  libfoo:amd64`; an x86 app's `.deb`: `sudo apt install ./app_amd64.deb` (its install scripts see
  an x86_64 machine, so ones that check `uname -m` pass). Arch has no multiarch: x86 programs there use FEX's x86 Arch Linux tree, and
  `sudo fex-pacman -Sy --noconfirm --needed <pkg>` installs more x86 packages into it.
  x86 systemd services run too, hardened ones included: for a unit whose `ExecStart` is an
  x86 program, a generator relaxes `MemoryDenyWriteExecute=` and `LockPersonality=` (they stop
  FEX, as they stop any JIT). If a unit runs its x86 program another way (a script) and dies
  at start with a SIGSEGV inside FEX, `sudo fex-unit <unit>` does the same. A big x86 program
  takes longer to get going on its first start (FEX translates it; later starts reuse the
  cache), so a health check right after `systemctl start` may need a retry. An installer that
  refuses non-x86_64 (`uname -m`) runs
  unmodified under the x86 bash: `sudo FEXBash ./install.sh` (its `uname` and tools then run as
  x86 programs). For a paste block (`curl ... | sudo bash -s`), start `FEXBash` and paste it
  there: FEXBash's `sudo` keeps the command x86.
  `list_vms` shows `x86_tso`: `hardware` (fast; needs macOS 15+) or `emulated`. The first
  create downloads the image, or builds it locally (~8 min Ubuntu, ~10 min Arch) if the
  download fails.
- Windows images can't be downloaded. If `list_vms` shows no Windows image, ask the user to
  build one once (~14 min) and don't start it yourself:
  `agentpc image build windows` (downloads the official ISO from Microsoft, 7.3 GB). Other
  versions: `windows-11-24h2`, `windows-11-23h2` (on x86_64 Linux with `--iso <path>`). Pass `version` (e.g. `"11-24h2"`) when the
  Windows release matters; without it you get 25H2, or the newest Windows 11 image installed.
- macOS images can't be downloaded either. If there is none, ask the user to build one once with
  `agentpc image build macos` (~11 min, ~18 GB from Apple, ~70 GB free disk with it); `version` is a major
  release such as `"26"`, no newer than the Mac's own. On an x86_64 Linux host the command also needs
  `--accept-apple-license`: only the user can accept that license, so never run it with the flag yourself.
- Don't put real credentials or secrets into a VM. The guest login is `agent` / `agent` (desktop
  and sudo; SSH takes only agentpc's key), and the VMs are reachable from anything on the Mac.
- VMs you create, start, reset or restore are stopped (never deleted) when the session ends,
  unless `AGENTPC_KEEP_RUNNING=1`. If a session's server is killed instead, the
  next agentpc MCP server to start stops them. `list_vms` shows `owner_running: false` for a VM
  whose session is gone; if you created it (a restarted session), `create_vm` with its name and
  image takes it back.
- If a tool's options look older than what agentpc does (an OS or image `list_vms` shows that
  `create_vm` doesn't list), your tool definitions predate an agentpc update: reconnect the
  agentpc MCP server or start a new session. `list_vms` says when the binary was replaced.
- An image in `list_vms` with `outdated` set was captured by an older agentpc, so it lacks newer
  guest fixes; tell the user the command it gives (don't run it yourself; it needs that image's
  VMs deleted).
