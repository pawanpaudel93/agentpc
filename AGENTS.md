# agentpc — instructions for coding agents

This repo runs instant, resettable Windows, Ubuntu and Arch Linux desktop VMs on an Apple Silicon Mac or a Linux computer (and macOS ones on a Mac) and
exposes them to you through one MCP server, `agentpc` (`agentpc mcp`). It is
preconfigured for Claude Code (`.mcp.json`), Codex (`.codex/config.toml`), Gemini CLI
(`.gemini/settings.json`), Cursor (`.cursor/mcp.json`) and VS Code (`.vscode/mcp.json`),
all launching the installed `agentpc` binary. If the `agentpc` tools are missing, the user
can run `agentpc mcp-install` (or install first: see README.md).

## Using the VMs

"The Mac" below is the computer agentpc runs on, which can also be a Linux one. On an x86_64 Linux
computer guests are x86_64 too: x64 Windows and x86 Linux programs run directly, so ignore what is
said about `x86apps`, FEX and Prism, and Ubuntu and Arch images are built on first use, not downloaded.
i386 programs on Ubuntu first need `sudo dpkg --add-architecture i386 && sudo apt update`, then their
libraries (`libc6:i386`). Without KVM (many cloud machines) `list_vms` has a `containers` note: Ubuntu and Arch VMs then run as containers, at full speed,
but share the computer's kernel (no kernel modules, not for hostile programs), and `checkpoint_vm` saves their disk only. Windows and macOS VMs
there, and all when the note is `emulated`, run in software emulation, many times slower: give commands longer timeouts or run them in the background, and make few VMs. On Windows there, `launch_app` may
give up on a name: pass the program's `path` (`C:\Windows\System32\notepad.exe`) instead, and find its window with
`list_windows` without a `pid`, as such a program may hand over to another process. If `get_window_state` says
`capture_unavailable` (no screenshot in time), call it again as it was: it has no `capture_timeout_ms`, whatever the message says.
A checkpoint pauses a running VM while its memory is saved, on ext4 too: its
disk is not copied. Space a deleted checkpoint held there can be freed a while later, as the VM runs.
Rarely (a slow disk, much data) `checkpoint_vm` is refused after 2 minutes because the VM's disk files are
being merged: the VM runs on, so try again in a few minutes.

| Tool | Use |
| --- | --- |
| `list_vms` | VMs (owner, state, size, checkpoints, viewer and, for running x86apps VMs, `x86_tso`) and the images (with OS version) they come from. Start here. |
| `create_vm(os, version?, name?, memory_gb?, cpus?, offline?, open_in_browser?, from_checkpoint?)` | New clone: ubuntu/arch ~1 s, windows ~4 s (resumed from a snapshot); macos resumes too when the image has a snapshot, else boots. Returns when ready; `name` is up to 64 letters, digits, `.` `-` `_`. Retrying with the same `name` and image in the same session returns the VM it already made (booting it if stopped). `memory_gb` 2–64, `cpus` 1–16 (default 4); macos needs at least 4 GB and 2. `offline` cuts off the internet. `open_in_browser: true` opens the ready VM’s viewer in the Mac’s default browser (default false; not a saved VM setting). A browser-launch failure warns without failing creation. `from_checkpoint: "<vm>/<label>"` makes a new, independent VM from that checkpoint's disk (the source may be running or stopped; `os` may then be omitted, and `os`/`version`, if given, must be the source's image): it boots cold (~15 s Ubuntu and Arch, ~25 s Windows), so `memory_gb`/`cpus` are free; the checkpoint's memory, port forwards, owner, `offline` and job records are not carried over (`list_jobs` starts empty), and deleting the source or the checkpoint later doesn't affect it. Retrying with the same `name` and `from_checkpoint` returns the VM already made. Errors before any work: `invalid_checkpoint_ref`, `no_such_vm`, `no_such_checkpoint`, `image_mismatch`. |
| `start_vm` / `stop_vm` / `reset_vm` / `delete_vm` | Lifecycle. `reset_vm` = back to a clean install. |
| `checkpoint_vm(name, label)` / `restore_vm(name, label)` / `delete_checkpoint(name, label)` | Save disk + memory before a risky step; restore in seconds; or drop one checkpoint. On a running VM the guest first writes its pending data to disk (`sync`; `fsutil volume flush` on Windows; a full volume sync on macOS; at most ~10 s, or ~80 s on Windows without KVM); if that fails the reply says "not flushed" and the checkpoint is still saved. A checkpoint is also where `create_vm(from_checkpoint)` starts new VMs. |
| `take_screenshot(name, save_to?)` | Hypervisor screenshot; works even while booting or hung (a container's only while its desktop is up; else `read_vm_log`). `save_to` also writes the PNG to a Mac path. |
| `run_command(name, command, timeout?, background?)` | Shell over SSH: PowerShell on windows, bash on macos, ubuntu and arch. Returns a typed result (`structuredContent`, see "Running commands") plus the readable `exit code: N` / stdout / stderr text; each stream is trimmed to its first and last 10,000 characters. At a foreground run's `timeout` (default 120 s) agentpc attempts to stop it, and the reply says whether that was confirmed; `background: true` returns a job id you poll with `get_job_status`. |
| `get_job_status(name, id, tail_lines?, wait_seconds?, cursor?)` | State of a background job (queued, running, exited with its code, stopped, ended without an exit code, or missing) plus its log, as a typed result. `wait_seconds` (0 by default, at most 30) waits without ever stopping the job; `cursor` reads the log incrementally. Also takes the `job_id` of a foreground run whose outcome was uncertain. See "Watching jobs". |
| `list_jobs(name, limit?, cursor?)` | Find jobs again, newest id first, when a `job_id` was lost (a cancelled or disconnected `run_command`, a lost reply): per job its id, kind, state, exit code, stop reason and which records exist, never a command or output. `limit` 1 to 100 (default 20); `has_more` with `next_cursor` gives the next page. Read-only. See "Finding jobs again". |
| `wait_for_service(name, guest_port, protocol?, timeout_seconds?, path?, expected_status?, job_id?)` | Wait until a TCP port accepts a connection, or an HTTP path answers its expected status, on the VM's own `127.0.0.1`. `timeout_seconds` 1 to 120 (default 30). Read-only: it never stops or restarts the service or a job. See "Waiting for a service". |
| `stop_job(name, id)` | Stop a background job, or a foreground run's `job_id`, and everything it started (on Linux its systemd scope, which processes that detach stay in, when the guest has a user manager, else the processes marked with the job and their descendants, as on macOS; on Windows its process tree). For a job that already exited, it stops only what the job left running. |
| `upload_file` / `download_file` | Copy files or folders between the Mac and a VM. To and from macOS VMs, folders keep their symbolic links, so an app keeps its signature. A download leaves out links that lead out of the folder, and names them. |
| `forward_port(name, guest_port, host_port?, protocol?)` | Reach a server in the VM from the Mac at `127.0.0.1:<host_port>` (a free port if omitted). TCP (default) is an SSH tunnel: reaches a server on the guest's own `127.0.0.1` (on macOS also `::1`, where `localhost` servers listen). `protocol: "udp"` is a QEMU host forward: the guest server must listen on `0.0.0.0`; not on offline VMs. Lasts until the VM stops. |
| `list_forwards(name)` / `delete_forward(name, host_port, protocol?)` | List a VM's forwards (with protocol) / stop one. |
| `read_vm_log(name, which, tail_lines?)` | Tail a VM's `qemu` or `serial` log when it won't boot or the desktop is unreachable. macOS VMs only have `qemu` (their helper's log). |
| `list_desktop_tools(name, tool?)` | Desktop-control tools in that VM with their required arguments and read-only marks, or one tool's full schema (with its annotations). |
| `use_desktop_tool(name, tool, arguments?)` | Call one of those tools (click, type, launch, snapshot…). Wrong arguments or a wrong name return the argument list or close matches. Marked destructive. |
| `inspect_desktop(name, tool, arguments?)` | The read-only twin of `use_desktop_tool`, with the same arguments: it runs a tool only if that VM's driver explicitly marks it read-only, and refuses anything else before dispatching it. See "Looking without acting". |

Work in a loop: look (`take_screenshot`, or `inspect_desktop` with a snapshot tool) → act (`use_desktop_tool`) →
look again to verify. Prefer `run_command` for anything a shell can do; use `use_desktop_tool` for GUI-only work.

**Windows** (desktop tools from cua-driver): `launch_app` takes a name such as `notepad` and
returns the `pid` and `window_id`s. `get_window_state(pid, window_id)` returns a `snapshot_id`
and numbered elements; `click`/`type_text` take element `[N]` as `"element_token": "<snapshot_id>:N"`
(in an image made by agentpc 0.2.4 or older, `snapshot_id` and `element_index` instead). Typing into the
focused field, scroll, drag and right-click often need `"delivery_mode": "foreground"`.

**Ubuntu** (desktop tools from cua-driver, XFCE on X11): `get_desktop_state` returns a
screenshot plus window pid/window_id values to pass to other tools. Keyboard and mouse
tools need `"delivery_mode": "foreground"`. `launch_app` takes a command name such as
`xfce4-terminal`. Google Chrome is installed: `launch_app` `google-chrome` with the URL in
`additional_arguments`, then `get_window_state`, reads a page; `browser_prepare` and `browser_cdp` drive one
(the MCP server's instructions and the plugin skill give the call sequence). Opening a `.deb`
(a double-click, or `xdg-open`) installs it with apt in a terminal window that closes on success.

**Arch** (Arch Linux ARM, a community port of Arch; same XFCE desktop and tools as Ubuntu):
the browser is Chromium, so `launch_app` `chromium` where Ubuntu uses `google-chrome`.
Install packages with `sudo pacman -Syu --noconfirm <pkg>` (Arch doesn't support partial
upgrades, and an image's package lists age); the first `-Syu` may upgrade the whole system, so
give `run_command` a longer `timeout` or `background: true`, and after a kernel upgrade reboot
with `start_vm` before loading new modules. `/tmp` is a tmpfs, cleared at every boot.

**macOS** (desktop tools from cua-driver): `launch_app` takes a `bundle_id` (preferred, e.g.
`com.apple.TextEdit`) or a `name`, and returns the `pid` and its `windows`; elements work as on
Windows. Safari and Google Chrome are installed: `launch_app` `com.google.Chrome` with the URL in
`urls`, then `get_window_state`, reads a page (not in `additional_arguments`: an app that already
runs never gets those). `run_command` runs bash as
`agent`, with passwordless `sudo`; its tools are macOS's own (BSD), and Homebrew and the Xcode
tools are not installed. System Integrity Protection is off in the guest. At most two macOS VMs
run at once per Mac (Apple's limit): stop or delete one before starting a third. VMs of one image
share its machine identity (serial number, UUID), which a reply notes when two run together. A
`checkpoint_vm` reply of "disk only" means this Mac can't save a macOS VM's memory: `restore_vm`
then boots it. If a macOS VM can't start on a Mac that is only used over SSH, the user must log in
at its screen once (Screen Sharing works) and unlock the login keychain.

`list_desktop_tools` shows each tool's required arguments, and a call with wrong arguments returns
the tool's argument list (a wrong tool name returns close matches). If `get_window_state` comes
back with no elements, act by pixels (`x`/`y` from that call's screenshot, which must be the
window's latest). The driver
is pinned per image; don't update it inside a VM. If a reply starts with a reconnect note (the VM
or its driver restarted), earlier snapshot ids and browser sessions are gone: take a new
snapshot and run `browser_prepare` again.

### Running commands

`run_command` replies with `structuredContent` (declared as the tool's `outputSchema`,
`schema_version` 1) and one text block. The text is what scripts have always read: `exit code: N`
then `--- stdout ---` / `--- stderr ---` sections, or `started in the background (id N, ...)`. It is
not a JSON copy, so a client that joins text blocks gets exactly that. Read the typed fields, not
the text, and trust `isError`:

- `state`: `exited` (it ran to its end; `exit_code` is its code), `timed_out`, `not_started` (it never
  ran), `connection_lost` (SSH failed while it may have been running), `started` (a background job) or
  `cancelled` (the request was cancelled while the command ran and agentpc tried to stop it; see
  "Cancellation").
- `stdout`, `stderr` (the trimmed text), `stdout_bytes`, `stderr_bytes`, `stdout_truncated`,
  `stderr_truncated`, `output_truncated` (whether any part was left out; write big output to a file
  and `download_file` it).
- `timed_out`, `request_cancelled`, `termination_confirmed`, `effect_unknown`, `recovery_action`, `error`.
- `execution_id` (issued to each run; null only when the call failed before one was, such as an unknown or stopped VM), `job_id` (set for a background job, and for a foreground
  run whose fate is uncertain: it is the handle for `get_job_status` and `stop_job`) and `log_path`.

`isError` is true for every nonzero exit, every timeout, every cancelled request, and every run that did
not start or lost its connection. It is false only for exit code 0 and for a background start. A timeout is an error even when
the command's own exit code is known to be 0.

Foreground exit codes are what SSH sees, the low 8 bits (on Windows `exit -1` and `exit 511` read 255).
Background jobs keep the code their wrapper recorded.

In Linux VMs, commands share an SSH login while a new one would give them the same: a changed group,
`/etc/environment`, limit or PAM or sshd setting counts for the very next command. Only a PAM or sshd
setup file edited in place with its old date kept goes unnoticed, until the next login.

**Timeouts.** At `timeout`, agentpc tries to stop the command and what it started, and keeps the
partial stdout and stderr:

- `termination_confirmed: true` means agentpc verified that none of the processes it identified is
  left. On Linux those are the command's own systemd cgroup (a transient user scope, or a group in that of the login it shares) when the guest's user manager is
  available, the processes marked with its execution id and their descendants (all that is checked when
  there is no user manager, where a process that clears its environment and detaches can be missed), and
  its verified root. On Windows it is the verified process tree, best effort: a process whose launcher had
  already exited can be missed. On macOS it is the marked processes, their descendants and the verified
  root, best effort. It is not a sandbox guarantee. System services a command starts
  (`systemctl`), other systemd units, and Windows services, scheduled tasks and WMI-created processes are
  not covered.
- `termination_confirmed: false` or `effect_unknown: true` (which includes `connection_lost` with
  `effect_unknown: true`) mean it may still be running. `job_id` is set: call `get_job_status` and, if
  needed, `stop_job` with it. A `connection_lost` with `effect_unknown: false` is different: the VM
  recorded the command's exit (`exit_code`), so only its output may be incomplete, and `job_id` is null.
  A guest process is only signalled after its pid and start time are proven to be the command's, never
  by a bare pid.
- The cleanup is bounded. The reply usually follows the timeout within a few seconds, and in the worst
  case about 50 seconds later.
- A command whose exit code the VM recorded, but whose run had not ended by the timeout (a child it left
  may have held its output open, or it ended right at the deadline), comes back with that exit code and
  `timed_out: true`; agentpc's cleanup then verified that none of the processes it identified remains
  (`termination_confirmed: true`). Start servers with `background: true`.
- `recovery_action` says what to do next: `get_job_status` or `stop_job` (with `job_id`), `start_vm`,
  `inspect_vm` (look at the VM before running it again), or `retry`, only when the command provably
  never ran. agentpc never retries a command itself. Don't retry one whose `effect_unknown` is true
  until you have checked what it did.

#### Cancellation

A foreground `run_command` is cancelled when its request is (the client sends `notifications/cancelled`),
when the client disconnects, or when the MCP session ends. agentpc then stops it in the VM the way a
timeout does (bounded, identity-checked, never retried) and `request_cancelled` is true:

| What the stop found | `state` | Other fields |
| --- | --- | --- |
| Stopped, verified | `cancelled` | `termination_confirmed: true`, `error` starts `request cancelled:` |
| It had already exited | `exited` | its `exit_code`, `termination_confirmed: true` |
| It never started | `not_started` | no `recovery_action` (nothing to retry) |
| The stop could not be verified | `cancelled` | `termination_confirmed: false`, `effect_unknown: true`, a `job_id`, `recovery_action: stop_job` |

- A client that cancelled normally never receives this reply (the protocol drops it). Recover the run
  with `list_jobs` and read it with `get_job_status`: `stopped` with `stop_reason: request_cancelled`, or
  `not_started` when the request was cancelled before the command's wrapper began.
- A request cancelled before anything was sent starts nothing. A completed call is never cancelled.
- A background start is detached by design: cancelling its request, disconnecting or ending the session
  does not stop the job. Stop it with `stop_job`.
- The session shutdown stops foreground runs and the VMs this session owns within one existing budget
  (`AGENTPC_KEEP_RUNNING=1` still spares the VMs, not the foreground commands). After a hard kill
  (SIGKILL) of the server nothing is cleaned up; the job records stay in the VM for `list_jobs` and
  `get_job_status`. A disconnect starts cleanup up to about 5 s later (the MCP library drains first).

A foreground command on Linux or macOS is limited to 92 KiB (94,208 bytes of UTF-8) of command text: it travels
base64-encoded in one SSH command line and once more in an environment string, each capped by Linux's kernel
at 128 KiB. agentpc checks the size before sending anything: a bigger command comes back `not_started`
with no `execution_id` and no `recovery_action` (the same command would fail again). For a bigger script,
`upload_file` it and run the file. Background jobs are not held to this number.

### Watching jobs

`get_job_status(name, id, tail_lines?, wait_seconds?, cursor?)` takes a background job's id, or the
`job_id` of a foreground run. Its `structuredContent` (`outputSchema`, `schema_version` 1) has `state`
(`queued`, `running`, `exited`, `stopped`, `ended`, `not_started`, `missing`, `unknown`), `exit_code`,
`kind` (`background` or `foreground`), `stop_reason`, `log_tail` or `output`, `output_bytes`,
`output_truncated`, `invalid_utf8`, `has_more`, `next_cursor`, `cursor_reset`, `cursor_reset_reason`,
`wait_timed_out`, `waited_ms`, `note`, `error` and `error_code`. The text keeps the `STATE: ...` line
and `--- log tail ---`.

- With neither `wait_seconds` nor `cursor` it behaves as it always did: it answers at once with the last
  `tail_lines` (default 50) lines, at most 16 KiB of them, and now also a `next_cursor` at the end of
  what that call read.
- `wait_seconds` (0 to 30, default 0; more is an `invalid_wait_seconds` error) waits for the job to
  leave `running`, or, with a `cursor`, for new output or a reset. If neither happens it returns the
  current state with `wait_timed_out: true`. A wait only waits: it never stops the job. A slow VM can
  make the reply run about 2 seconds past the wait (Windows without KVM: up to about 16); if the check at the deadline does not answer, the
  last good state comes back with a note saying so. To wait longer, call again with the last
  `next_cursor`.
- `cursor` is a `next_cursor` from an earlier reply about this VM and job, or `"start"`. It is opaque:
  don't build or edit one. A reply holds at most 16 KiB of log and its `next_cursor` advances by exactly
  the bytes it returned, so repeated reads neither repeat nor skip output; `has_more: true` means call
  again. A UTF-8 character cut by the end of a read is held for the next one, invalid bytes become
  U+FFFD with `invalid_utf8: true`, and a UTF-8 byte-order mark is consumed without being shown.
- When a cursor no longer matches (the VM was reset or restored, the guest rebooted, or the log was
  replaced, shortened, rewritten or removed), the reply has `cursor_reset: true` and a
  `cursor_reset_reason` (`vm_changed`, `reboot`, `log_replaced`, `log_shrunk`, `log_rewritten`,
  `log_missing`), and restarts at the beginning of the current log: discard what you assumed.
  Detection is best effort. It can miss a guest clock step, a Windows log recreated within the file
  system's tunneling window, and a log truncated and rewritten with the same first 64 bytes that is at
  least as long as the cursor's offset.
- `missing` means nothing in the VM has recorded itself under that id (yet). That does not prove the
  command never started, so don't blindly retry it: a slow launch may still arrive. A VM that can't be
  reached is an error with `state: unknown` and an `error_code` (`guest_unreachable`, `bad_guest_reply`,
  `no_such_vm`, `vm_not_running`, `invalid_cursor`), never `ended`.
- An `exited` job reports its own exit code even if it left a child running (`stop_job` stops that child).
- A foreground handle has status only (`kind: foreground`: exited with its code, stopped at its timeout,
  or not started). Its output went to the `run_command` reply, so there is no log to replay.

### Finding jobs again

`list_jobs(name, limit?, cursor?)` lists the job records in a VM, newest id first. `structuredContent`
(`outputSchema`, `schema_version` 1; one readable text block, no JSON copy) has `jobs`, `limit`,
`has_more`, `next_cursor`, `listed_at`, `scan_truncated`, `continuation`, `note`, `error` and `error_code`.
It is read-only and only metadata: per job `job_id`, `kind` (`foreground`, `background`, `unknown`),
`state` (the `get_job_status` states), `exit_code`, `stop_reason` (`timeout`, `stop_job`,
`request_cancelled`), `log_available`, `records` (which record files exist), `recorded_at` and
`finished_at` (file-system times, null when unknown), and a `note` for an unresolved record. It never
returns a command, environment, output, log text or path.

- `limit` is 1 to 100 (default 20); anything else is `invalid_limit`. Pass `next_cursor` as `cursor` for
  the next page. Pages continue below the last job shown, within the VM as the first page saw it, so
  jobs created meanwhile (higher ids) neither join nor shift a traversal; a job deleted meanwhile is
  absent and one created at a lower id can still appear on a later page.
- A cursor belongs to one VM and one VM generation. A malformed one, or one from another VM, is
  `invalid_cursor`. A cursor from before the VM was reset, restored or recreated is `cursor_stale`:
  the generation changed, so the records may differ from what the earlier pages listed (a restored
  checkpoint can keep some of them) and the listing cannot safely continue. It is never silently
  restarted: call `list_jobs` again without a cursor. Other `error_code`s: `no_such_vm`,
  `vm_not_running`, `guest_unreachable`, `bad_guest_reply`, `guest_unreadable`, `request_cancelled`.
- The listing is best effort, not an immutable history. Records age out (foreground records after about
  a day); a directory over 20,000 entries keeps only the entries retained first, flagged by
  `scan_truncated: true`, and may then omit even the newest jobs. A damaged exit record degrades that one
  entry to `state: unknown` without hiding older jobs.
- `queued`, `missing`, `unknown` and `kind: unknown` entries are unresolved. They are not proof the
  command never started and not advice to rerun it; check with `get_job_status`.
- Cancelling the `list_jobs` request abandons only the listing (`request_cancelled`); no job is touched.
  Listing writes nothing and stops nothing, and it does not read any log.

### Waiting for a service

`wait_for_service(name, guest_port, protocol?, timeout_seconds?, path?, expected_status?, job_id?)` polls
until a service in the VM answers. It looks only at the VM's own IPv4 `127.0.0.1` (no other host,
no URL, no proxy; a service listening only on `::1` shows as refused, except on macOS, where `::1`
is tried too) and it is read-only: it never
stops, restarts or signals the service or a job, and cancelling it only stops probing.

- `protocol` `tcp` (default) is ready when a connection to `guest_port` (1 to 65535) is accepted.
  `http` is ready when one `GET path` answers `expected_status` (100 to 599, default 200). `path` is a
  path starting with `/` (default `/`), not a URL; `path` and `expected_status` are HTTP-only and refused
  with `tcp` (the input schema advertises no default for them). Redirects are not followed, and no
  header, credential or body is sent or returned. Do not put credentials in `path` or its query: it is
  echoed in the result and visible in the VM's process list.
- `timeout_seconds` is 1 to 120 (default 30). It bounds the waiting, not the wall clock: a call can run
  about 5 s past it (on Windows without KVM, up to about 25 s) while a last probe finishes, so a client with a short request timeout should use a
  shorter `timeout_seconds` and call again. Probing is async and monotonic, and polls about every
  500 ms.
- The result is one typed object and one readable text block: `state` (`ready`, `timed_out`,
  `job_failed`, `cancelled`, `error`), `criterion_met`, the last observation (`tcp`: `accepted`,
  `refused`, `timed_out`, `failed`, `unsupported`; `http_outcome`: `status_matched`, `redirect`,
  `status_mismatched`, `no_response`, `malformed`; `http_status` as a number only), `attempts`,
  `waited_ms`, `timeout_seconds`, `job`, `note`, `error`, `error_code`. Anything but `ready` is a tool
  error. `timed_out` keeps the last observation. If no probe ever got an answer the state is `error`
  (`guest_unreachable` or `bad_guest_reply`), never a guessed "not ready". Argument errors
  (`invalid_port`, `invalid_protocol`, `invalid_timeout`, `invalid_path`, `invalid_status`,
  `invalid_argument`) are refused before any VM work; others are `no_such_vm`, `vm_not_running`,
  `timeout`, `job_failed`, `request_cancelled` and `probe_unsupported`. `probe_unsupported` ends the
  wait at once: the guest's bash lacks `/dev/tcp` or the guest has no `timeout` command; check the port
  with `run_command` instead.
- `job_id` (a `run_command` job or execution id) ends the wait early with `job_failed` only for a
  proven failure: a nonzero exit, `stopped` (`stop_job`, timeout or `request_cancelled`), or
  `not_started`. A job that exited 0 (a server may outlive its wrapper), is `queued`, `running`,
  `ended` without an exit code, `missing`, `unknown` or unreadable is not failure. If the endpoint is
  ready, ready wins and the note says the job failed. If the latest check did not complete, a
  `timed_out`, `job_failed` or `cancelled` result says its observation is from an earlier check.
- Ready describes the endpoint, not a process: a TCP connection proves only that something accepted
  it, an HTTP match only that the status matched. It does not show which process serves the port (there
  is no endpoint ownership check), so it does not prove `job_id` or any program started it.
- Each probe makes short-lived connections (two on a refusal, to explain it) and one GET, which can
  consume a one-shot listener or a single-use endpoint. Do not point it at one. The probe is read-only:
  no file, forward or signal is created.

### Looking without acting

`inspect_desktop(name, tool, arguments?)` takes the same arguments as `use_desktop_tool` but is annotated
read-only (not destructive, open-world: what it returns can include web page text). Before each
dispatch it asks the VM's driver for the tool's annotations and runs the tool only if the driver
explicitly says `readOnlyHint: true` (`list_desktop_tools` shows `[read-only]`). A tool the driver marks
otherwise, leaves unmarked, or doesn't know is refused before it is dispatched, with nothing run (looking up the annotations does ask the VM's
driver). After a
dropped call the driver is asked again on the new connection, so an old classification is never reused,
and the call is re-sent only if the connection it was sent on had listed the tool read-only and the new
one still does. The driver's marking is its own claim: a guard against mistakes, not against a driver or
guest that mislabels a tool.

Observation can be compact. `get_window_state` with `include_screenshot: false` returns the element tree
without a screenshot, and its `query` argument narrows what comes back (`list_desktop_tools` with `tool`
shows the pinned driver's full schema). `use_desktop_tool` is unchanged: it is still the route for tools
that act, it is marked destructive, and driver updates inside a VM stay blocked.

### Guest tips

- **Networking.** VMs are isolated behind user-mode NAT. From a guest, `10.0.2.2` is the Mac
  host (a Mac server on `127.0.0.1`/`0.0.0.0` is reachable at `10.0.2.2:<port>`). For VM-to-VM,
  `forward_port(B, guest_port, host_port)` then connect from A to `10.0.2.2:<host_port>`; for
  UDP pass `protocol: "udp"` and have B's server listen on `0.0.0.0` (a Windows guest also needs
  a firewall rule for it). An offline VM can't reach `10.0.2.2` but forwarded TCP ports still
  work (UDP forwards don't: its network drops the guest's UDP). Every VM's own address is
  `10.0.2.15`, so a service that advertises its address advertises the same one from each VM;
  peers elsewhere reach it only through a forward. On a Linux host, Ubuntu, Arch and
  Windows guests get its proxy (`https_proxy`, …) and added certificates at each start. macOS guests, and all on a Mac, inherit no
  proxy; set `HTTP(S)_PROXY` and import a corporate CA in the guest itself (on
  macOS in a Terminal on its desktop, since the password dialog can't be answered over SSH: `sudo
  security add-trusted-cert -d -r trustRoot -k /Library/Keychains/System.keychain <cert>`).
- **Reboots** (Windows Update, some installers) drop SSH: call `start_vm` (it waits until the
  VM is ready again), then rerun the command. If its reply was `connection_lost` with
  `effect_unknown: true`, check it first with `get_job_status` and its `job_id`.
- **Windows:** GUI installers return at once — `Start-Process x.exe -ArgumentList '/S' -Wait
  -PassThru` and check `ExitCode`. Windows Update is disabled (`wuauserv` off + `NoAutoUpdate`),
  which blocks DISM/`Add-WindowsCapability`; re-enable with `Set-Service wuauserv -StartupType
  Manual; Start-Service wuauserv`, then set it back to `Disabled`. Defender real-time protection
  is on (only SmartScreen is off; in an image built without KVM Defender is usually off too) and may quarantine test binaries — `Add-MpPreference
  -ExclusionPath C:\work`. The guest is ARM64; x64 and x86 programs run through Windows' Prism
  emulation (roughly 2–4× slower), but x64 drivers and kernel-mode software don't. Prefer an
  ARM64 build when one exists.
- **t3os** (T3 Code, Claude Code, Codex and a private screen per agent, on Ubuntu 26.04): `create_vm(os:
  "t3os")`, 8 GB; the first one downloads the image, or builds it (~10 min) if none is published. T3 Code is installed
  but not started: `t3 up --lan --yes`, then `forward_port` 3773 and `t3 pair` for the pairing link.
  The user signs in to the agents themselves. The viewer and the
  desktop tools here show t3os's main screen (1440x900, Openbox with a bar at the bottom, no XFCE; an older
  image has the usual desktop). Its agents' screens are separate X displays. `t3os doctor` checks the guest.
- **x86 Linux programs** (x86_64 and i386) need an x86apps VM: `create_vm(os: "ubuntu" or
  "arch", version: "x86apps")`. FEX translates them to arm64, about 2× slower (JIT runtimes like
  Node 6–7×); run them directly (`./tool`). Go programs work. x86 containers work with `docker
  run --platform linux/amd64` (install Docker first: `sudo apt install docker.io` on Ubuntu,
  `sudo pacman -Syu --noconfirm docker && sudo systemctl start docker` on Arch). x86
  Electron/Chromium apps need `--no-sandbox`. A missing x86 library on Ubuntu: `sudo apt install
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
  `list_vms` shows `x86_tso`: `hardware` (fast; needs macOS 15+) or `emulated`.
- Guests are 1280x800 (t3os 1440x900) with no audio device and a 2D-only GPU (no acceleration), except that macOS
  draws with Apple's paravirtual GPU.

### Rules

- Instances are resettable; create your own uniquely named VM per task and `reset_vm` it
  instead of repairing a broken one. Don't reset, stop, restore or delete a VM you didn't
  create unless the user asks.
- Don't create instances you won't use, and `delete_vm` your instances when done.
  Each running VM takes 4 GB (ubuntu, arch) or 8 GB (windows, macos, ubuntu t3os) of RAM.
- To set something up once and start many VMs from it: set up your VM, `checkpoint_vm` it,
  then `create_vm(from_checkpoint: "<vm>/<label>", name: ...)` for each new VM. Each one is
  independent (its own disk, owner, size and `offline`), boots cold (Windows takes a normal
  boot, not the seconds-long resume), and starts with no job records and no port forwards. It
  keeps the image's guest identity (hostname, agentpc's SSH key). To reuse one VM per task
  instead, `restore_vm` the checkpoint: that is fastest. Deleting a VM deletes its checkpoints,
  so create from a checkpoint before deleting its source. CLI: `agentpc create --from
  <vm>/<label> --name <name>`.
- `create_vm ubuntu` downloads the Ubuntu image on first use (~1.2 GB); pass `version`
  (e.g. "22.04") for another release, or `version: "x86apps"` (`ubuntu-24.04-x86apps`; also
  "22.04-x86apps": x86apps is for 22.04 and 24.04 only) for Ubuntu that also runs x86 Linux programs (downloaded on first use, or built locally, ~8 min,
  if the download fails). `create_vm arch` (`arch-rolling`; `version` may be `x86apps`, or pin
  a published build, `rolling-YYYYMMDD` / `rolling-x86apps-YYYYMMDD`) downloads the Arch image
  on first use, or builds it locally (~6 min; ~10 min for x86apps) if the download fails.
  A dated version (`24.04-YYYYMMDD`, `rolling-YYYYMMDD`, …) is download-only, never built.
  A Windows image must be built by the user once:
  `agentpc image build windows` (downloads the ISO; ~14 min), or another version
  (`windows-11-24h2`, `windows-11-23h2`; `agentpc image build --help` lists them; on x86_64 Linux those need `--iso <path>`).
  So must a macOS image: `agentpc image build macos` (this Mac's own release; downloads ~18 GB
  from Apple, ~11 min, ~70 GB free disk with the download), or `macos-15`, `macos-26` (no newer than the Mac's).
  On an x86_64 Linux host it is `agentpc image build macos --accept-apple-license` (macOS 15, or
  `macos-26`; experimental): only the user can accept that license, so never add the flag yourself.
  If `list_vms` shows no windows or macos image, ask the user to run that. Don't start a build
  yourself unless asked.
- Open the host browser only when the user asks to watch: `create_vm` with
  `open_in_browser: true`. Omit it otherwise; the viewer is still available. Retrying with
  it set can open another tab; it is an action, not part of the VM’s saved configuration.
- The login for every guest is `agent` / `agent` (desktop and sudo; SSH takes only agentpc's
  key). Everything binds to 127.0.0.1, except perhaps a macOS VM's password-protected VNC port,
  which Apple's framework opens.
- VMs you create, start, reset or restore over MCP are stopped (never deleted) when the
  session ends, unless `AGENTPC_KEEP_RUNNING=1`. If a session's server is killed instead, the
  next agentpc MCP server to start stops them. `list_vms` shows `owner_running: false` for a VM
  whose session is gone; if you created it (a restarted session), `create_vm` with its name and
  image takes it back.
- If a tool's options look older than what agentpc does (an OS or image `list_vms` shows that
  `create_vm` doesn't list), your tool definitions predate an agentpc update: reconnect the
  agentpc MCP server or start a new session. `list_vms` says when the binary was replaced.
- An image in `list_vms` with `outdated` set was captured by an older agentpc, so it lacks newer
  guest fixes; tell the user the command it gives (don't run it yourself; it needs that image's
  VMs deleted).

## Working on this repo

- Commits follow Conventional Commits: `feat:`, `fix:`, `docs:`, `refactor:`, `test:`,
  `ci:` or `chore:`, then a short imperative subject; add a brief bullet body only if needed.
- Rust, single binary `agentpc` (CLI + MCP server). `src/main.rs` is the CLI; modules:
  `instance` (VMs, images, on-disk layout), `qemu`, `mapped` (a saved VM's memory as a file; `src/hugemem.c`, built by `build.rs`, is loaded into QEMU to copy it into huge pages, or to map it when memory is short), `vz` (macOS VMs, see below), `ops` (lifecycle),
  `hostnet` (the Linux host's proxy and added certificates, given to Linux and Windows guests at each start and
  to a build's VM only while it works: they must never end up in an image),
  `guest` (guest scripts for the checkpoint flush, job-record cleanup and each start's settings),
  `shared_ssh` (the SSH connections a Linux VM's commands share: each command first checks in the
  VM that a new login would be the same, so a group added by one is still visible to the next, and
  moves to another connection only if it provably never started; it asks ssh's control socket for
  sessions itself, which saves starting an `ssh` process for each),
  `poll_ssh` (the same for a wait's repeated polls of a macOS or Windows VM, where user commands
  always get a connection each),
  `dial` (on Linux, connects `ssh` and `scp` to a VM ~40 ms sooner, as their proxy command),
  `screen` (screenshots), `qcow2` (new VM disks), `viewer` (browser viewer), `image` (build/snapshot), `macos` (the macOS build), `registry` (pull/push), `fetch` (ISOs and other big build downloads), `untar` (folders copied out of a VM), `setup` (`doctor`, `mcp-install`, `clean`, `uninstall`), `update` (self-update), `mcp` (the server).
- macOS guests run in Apple's Virtualization framework, not QEMU: `qemu::launch` starts a hidden
  helper (`agentpc __vz-run <instance dir>/`, a copy of the binary signed ad hoc with the
  virtualization entitlement) that behaves like QEMU: same pid file, log, QMP socket and ports.
  Its network is QEMU's user-mode NAT in a QEMU without a machine (`vz/net.rs`). Disks are raw
  (`disk.img`), cloned with APFS. Only `vz/host.rs` needs macOS to compile. The build
  (`src/macos.rs`) installs Apple's restore image, creates `agent`, turns off SIP in Recovery by
  typing over VNC and runs `guests/macos/setup.sh`; the images are never pushed or pulled. The
  guest's bash is 3.2 and its tools are BSD's; `tests/macos_guest.rs` runs the job and probe
  scripts, on a Mac with its own.
- On an x86_64 Linux host macOS runs in QEMU instead (`Os::in_vz()` tells which), through OpenCore
  (version and sha256 pinned in `src/macos_x86.rs`, which holds the build and QEMU options). The
  build starts Apple's Recovery twice with a FAT setup disk and types the command for
  `guests/macos/recovery.sh` over VNC: once to install macOS, once to add `firstboot.sh` and OpenCore
  to its disk. Never add Apple's SMC key or any Apple file to the repo. After changing OpenCore's
  pin or settings, run its own checker: `AGENTPC_HOME=$(mktemp -d) cargo test opencore_accepts --
  --ignored`. No macOS has been installed this way yet: it needs a real Linux computer.
- Ports derive from the instance slot n: SSH 47000+n, noVNC websocket 47200+n,
  VNC 47300+n (on Linux 23000+n, 23200+n, 23300+n); the shared browser viewer is on 8100.
- `src/host.rs` holds what differs between macOS and Linux hosts, and between ARM64 and
  x86_64: the accelerator, UEFI firmware and QEMU machine. VMs run on the host's processor type.
  Without `/dev/kvm` they are `emulated` (QEMU's TCG), and every limit on a boot or build is
  multiplied by `patience`. A saved memory is only resumed by the same kind of accelerator.
- `src/container.rs` and `src/container/linux.rs` run Linux guests without KVM at full speed: a hidden
  helper (`agentpc __ct-run <instance dir>/`) behaves like QEMU, as for macOS, but starts the guest's disk
  (shown as a file by `qemu-storage-daemon`) in a user namespace of its own, with systemd as its first process
  and Xvnc as its display. What only a container needs is in the guest's `/run`; only Xvnc and one unused
  PAM service (`agentpc-autologin`) are on its disk, so an image works both ways. Ubuntu and Arch images are built that way
  too. `AGENTPC_CONTAINERS=0` emulates them instead; test both after changing a guest's setup.
- `src/wim.rs` copies Windows' files to a new disk itself where the installer would be emulated; then
  `guests/windows/fill.cmd`, the answer file's first command in Windows PE, does the rest of what Setup would (boot
  files, drivers, scripts), and leaves out apps that take an emulated computer over 30 minutes to prepare. If either fails, the build starts over with a blank disk and lets Setup install Windows as elsewhere.
- `guests/ubuntu/`, `guests/arch/` and `guests/windows/` are written for ARM64; the `*_X86_64*`
  tables in `image.rs` list what an x86_64 guest gets instead (bump cua-driver's checksums there
  too). x86_64 images have their own registry
  tags (`amd64-ubuntu-24.04`), so a push never replaces an ARM64 image.
- Guest assets in `guests/` are embedded in the binary. A Windows build writes them to a
  FAT `setup.img`: `Autounattend.xml` drives Setup, `SetupComplete.cmd` runs after it, and
  `oem/setup.ps1` runs at first logon; `guests/ubuntu/user-data` is the Ubuntu cloud-init.
  An Arch build runs `guests/arch/build.sh` in a clone of the Ubuntu image, installing Arch
  Linux ARM onto a blank second disk (`/dev/vdb`) that becomes the image.
  `guests/<os>/prepare.*` runs in the guest every time a snapshot is captured (agent defaults:
  no pop-ups or updates, Chrome on Ubuntu, Chromium flags on Arch), so it also upgrades
  existing and pulled images. On Windows `native.ps1` runs after it and compiles PowerShell, so that
  commands start fast. A change to any of these marks existing images outdated.
  On `ubuntu-<release>-x86apps` images (22.04 and 24.04, which have a pinned x86 root filesystem), `guests/ubuntu/x86apps.sh` runs first: FEX (tag and
  commit pinned there) built static-pie from source with `guests/ubuntu/fex.patch` (so x86
  containers work; bumping the pin may need the patch rebased), its x86 root filesystem,
  amd64 apt sources, and `agentpc-fex-tso`. On `arch-rolling-x86apps`, `guests/arch/x86apps.sh`
  does the same with the same patch and an unpacked x86 Arch Linux root filesystem (no multiarch;
  `fex-pacman` installs x86 packages into it in a chroot). QEMU for those VMs loads `src/hvf_tso.c` (built by
  `build.rs`) to turn on the CPU's TSO mode; after each boot `ops` tells FEX which mode it got.
  On `ubuntu-26.04-t3os`, `guests/ubuntu/t3os.sh` runs after `prepare.sh` (t3os keeps the Chrome that
  installs) and follows t3os's own setup with its newest release: its `build.sh`, `late.sh`, first
  boot and `desktop.sh`, with stand-ins for the USB stick, so a new t3os needs only a new image
  build. Last, it makes the VM's own screen (`:0`, what the viewer and the tools show) t3os's main
  screen: a login session in place of XFCE, a second name `:99` for it, and t3os's own window manager
  and bar services on it. Don't add edits that depend on the text of its files. Nothing that identifies one machine
  may stay in the image (T3 Code's `~/.t3/userdata`, Tailscale's state, Codex's `installation_id`):
  all VMs would share it. A change to `t3os.sh` reaches a new image only, not an existing one.
  Claude Code, Chrome (Playwright's Chromium too) and T3 Code (it contains Cursor's SDK) may not be
  shared, and t3os has each PC get them from their makers, so `image push` takes them out of the published copy, and the guest setup installs them again after a pull.
  Shell helpers the Linux guest scripts install (the FEX systemd generator, FEXBash's `sudo`,
  `fex-unit`, the dpkg maintainer-script wrappers, the `.deb` opener) are files in
  `guests/helpers/`, uploaded to `/tmp/agentpc-helpers` before the scripts run and tested
  without a VM by `scripts/test-guest-helpers.sh` (CI runs it with dash and bash).
  Changes take effect on the next `agentpc image build`, which refuses while VMs of that image exist.
  What guests download is pinned (except t3os and its tools: always the newest): FEX by tag and commit, the x86 root filesystems and
  cua-driver's installers and binaries by sha256, and the SSH server of x86_64 or emulated Windows builds
  (`windows_ssh_server` in `image.rs`). Bumping cua-driver means `CUA_DRIVER_VERSION`
  in `image.rs` plus the version and sha256s in each guest's setup (a unit test checks the
  versions); builds and snapshots refuse a guest running another version.
- Images are `<os>-<version>` (`Image` in `instance.rs`); a bare OS means its default version.
- Linux releases are static musl binaries, which `release.sh` cross-compiles on the Mac with
  cargo-zigbuild. `install.sh` and `update.rs` pick a release by its target name, so keep the three
  in step. After changing `install.sh`, run `sh scripts/test-install.sh` (stubs, installs nothing).
- State (images, keys, instances) lives in `~/.agentpc` (`AGENTPC_HOME` overrides).
- `plugin/` is the Claude plugin (MCP server + `skills/agentpc/SKILL.md`), listed by
  `.claude-plugin/marketplace.json`. Keep the skill's tool guidance in sync with the
  "Using the VMs" section above; check with `claude plugin validate plugin --strict`.
- Verify with `scripts/check.sh` (every CI check: fmt, clippy, tests, shellcheck, the guest
  helper tests, the Arch power-key test, static-site SEO/link checks (including the tool count and
  the recovery/readiness vocabulary every document must carry), smoke.py's concurrent client and VM-free
  protocol checks, VM test script syntax and plugin validation;
  `release.sh` runs it too) plus a real instance (`agentpc create
  ubuntu`, then the MCP tools). Unit tests can't cover the VM paths. After changing `guests/`, the desktop
  driver or the MCP gateway, rebuild the affected images and run `scripts/smoke.py --bin
  target/release/agentpc`: it drives fresh VMs through the MCP server like an agent does.
- For lifecycle or ownership changes, also run `python3 scripts/lifecycle-stress.py --bin
  target/release/agentpc --rounds 3`. It uses fresh task-owned Ubuntu VMs from an existing,
  current snapshot, never downloads/builds images, and deletes its VMs afterward. It refuses
  to start when unrelated running orphan VMs could be reaped; do not bypass that guard.
- Never commit `target/`.
