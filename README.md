<img src="assets/logo.svg" alt="agentpc logo" width="96" height="96">

# agentpc

[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
![Platform: macOS on Apple Silicon, Linux](https://img.shields.io/badge/platform-Apple%20Silicon%20%7C%20Linux-lightgrey)
![MCP server](https://img.shields.io/badge/MCP-server-8A2BE2)

**Instant, resettable Windows, Ubuntu and Arch Linux desktops for AI agents on your Mac or Linux computer, and macOS ones on a Mac.**

Website: <https://agentpc.pawanpaudel.com.np>

agentpc gives AI agents (Claude Code, Claude Desktop, Codex, Cursor, Gemini CLI, VS Code, or
any MCP client) real desktop computers to work in: create a VM in seconds, let the agent click,
type, take screenshots and run commands, then reset it to a clean state. It is a single Rust
binary that runs VMs with QEMU on Apple's hypervisor or Linux's KVM (on a Mac, macOS guests in Apple's Virtualization framework) and serves them to agents over MCP.
It also works [on cloud machines without KVM](#cloud-machines-without-kvm).

## Contents

- [Features](#features)
- [Requirements](#requirements)
- [Installation](#installation)
- [Quick start](#quick-start)
- [Using it with AI agents](#using-it-with-ai-agents)
- [CLI reference](#cli-reference)
- [Images](#images)
- [Configuration](#configuration)
- [How it works](#how-it-works)
- [Troubleshooting & guest tips](#troubleshooting--guest-tips)
- [Uninstalling](#uninstalling)
- [Security](#security)
- [Development](#development)
- [License](#license)

## Features

- **Instant VMs.** New VMs resume from a saved snapshot of a running desktop: ready in
  ~1 s (Ubuntu, Arch), 1–3 s (macOS) or ~4 s (Windows). `reset` returns a VM to a clean state just as fast.
- **Checkpoints.** Save a running VM (disk and memory) before a risky step and return to that
  exact state in seconds.
- **Real desktops.** Windows 11 (ARM), macOS, Ubuntu 24.04 or another release (XFCE), and Arch Linux
  ARM (XFCE), each with a desktop-control server agents can drive:
  [cua-driver](https://github.com/trycua/cua) on all of them.
- **One MCP server for everything.** Agents create, drive, screenshot and delete VMs
  themselves. Works with any MCP client; `agentpc mcp-install` sets up the popular ones.
- **Shell and screen access.** Run PowerShell or bash over SSH; take PNG screenshots straight
  from the hypervisor in ~40 ms, even while a guest is booting or hung (not in [containers](#cloud-machines-without-kvm)).
- **Files and ports.** Copy files and folders between your Mac and a VM, and reach servers
  running inside a VM from your Mac.
- **Agent-ready guests.** 1280x800 desktops with a browser (Edge on Windows, Chrome on macOS and Ubuntu, Chromium on Arch)
  and the pop-ups, update restarts and background jobs that interrupt unattended work turned off.
- **Watch along.** Every VM has a browser viewer, so you can see what the agent is doing. Use
  `agentpc create ubuntu --open` or MCP `open_in_browser: true` to open it in the Mac’s
  default browser after readiness; neither opens a tab by default.
- **x86 apps.** x64 Windows apps run through Prism; `ubuntu-x86apps` / `arch-x86apps` run
  x86_64 Linux programs and amd64 containers through [FEX](https://fex-emu.com).
- **Any version, side by side.** Run Ubuntu 22.04, 24.04 and 26.04, or several Windows 11
  releases, at the same time. Each image records its OS version, source and build date.
- **Cloud machines too.** Where there is no KVM, as on many cloud machines, Ubuntu, Arch and t3os VMs run as containers at
  full speed, and Windows in slow software emulation ([details](#cloud-machines-without-kvm); needs an agentpc newer than 0.2.2).
- **Local and private.** Everything runs on your Mac and listens on `127.0.0.1` (one caveat for macOS
  VMs under [Security](#security)).

## Requirements

This is for a Mac; for Linux, see [Linux hosts](#linux-hosts). Elsewhere in these docs, "the Mac" is the
computer agentpc runs on, whichever it is.

| Requirement | Details |
| --- | --- |
| Hardware | Apple Silicon Mac (M1 or later; tested on M4) |
| OS | A macOS version QEMU supports: the current one and, for up to two years, the previous one (tested on macOS 15) |
| Runtime | [QEMU](https://www.qemu.org) from Homebrew (the installer handles it, installing Homebrew too if needed) |
| Memory | 4 GB per running Ubuntu or Arch VM, 8 GB per running Windows, macOS or t3os VM |
| Disk | up to ~10 GB per Ubuntu or Arch image, ~30 GB per Windows image, ~23 GB per macOS image (each including its snapshot); a t3os build needs ~40 GB free; a macOS build needs ~70 GB free, ~18 GB of it for the download, which stays in the cache, on an APFS volume. On Linux, Ubuntu, Arch and Windows images take 1–4 GB more for [faster starts](#how-it-works) |

## Installation

```sh
curl -fsSL https://agentpc.pawanpaudel.com.np/install.sh | sh
```

The installer:

1. downloads the latest release and verifies its checksum,
2. installs `agentpc` to `~/.local/bin` (no `sudo`) and adds it to your `PATH`,
3. installs QEMU if it's missing: with Homebrew on a Mac (installing Homebrew first if needed,
   which asks for your password once), with `sudo` and the distribution's package manager on Linux,
4. registers the MCP server with the agents it finds (`agentpc mcp-install`),
5. checks everything with `agentpc doctor`.

To upgrade later, run `agentpc update` (or `agentpc update --check` to just look); rerunning the
installer works too. Installer options:

| Variable | Effect |
| --- | --- |
| `AGENTPC_VERSION=0.1.0` | Install a specific version |
| `AGENTPC_INSTALL_DIR=<dir>` | Install somewhere other than `~/.local/bin` |
| `AGENTPC_NO_MCP=1` | Skip registering the MCP server |

To build from source instead, see [Development](#development).

### Linux hosts

The same installer works on x86_64 and ARM64 Linux, and `agentpc update` too. The binary is static, so it
doesn't depend on the distribution.

- **KVM.** VMs are fast with `/dev/kvm`: virtualization turned on in the computer's firmware settings, or nested
  virtualization in a VM. If you may not use it, `agentpc doctor` says how to join the `kvm` group.
  Where there is none, as on many cloud machines, Ubuntu and Arch VMs run as containers at full speed, and
  Windows ones in slow software emulation: see [Cloud machines without KVM](#cloud-machines-without-kvm).
- **QEMU 8.2 or newer** (Ubuntu 24.04, Debian 13). The installer gets it, with its UEFI firmware, `qemu-img`, the
  OpenSSH client and `xz`, from `apt`, `dnf` (Fedora; RHEL and its rebuilds don't package this QEMU), `pacman` or `zypper`. It prints the command before
  running it; without one of these or `sudo` it says what to install.
- **Claude Desktop** and VS Code are registered in `~/.config` (or `$XDG_CONFIG_HOME`).
- Tested on x86_64 only so far: with KVM on an AMD processor, without it on an Intel one. ARM64 Linux is built but untried.
- VMs run on the computer's own processor type. The published Ubuntu and Arch images are ARM64;
  on an x86_64 computer, the first `agentpc create ubuntu` or `agentpc create arch` builds an
  x86_64 image instead (Arch is then Arch Linux itself, not Arch Linux ARM). Those run x86
  programs directly, so they have no `x86apps` variants. On ARM64 those need an ARMv8.4 processor,
  which a Raspberry Pi or an Ampere Altra isn't.
- **Disk.** Checkpoints, restores and VMs made from a checkpoint don't copy the VM's disk: on Btrfs and
  XFS files share their blocks, and on ext4 a checkpoint freezes the disk's file and the VM goes on in a
  new one on top of it. There, many checkpoints or much replaced data are merged in the background later,
  which does copy ([how](#how-it-works)). File systems without either (and without hard links, such as exFAT) copy it whole.
  agentpc 0.2.1 and older copy it whole on ext4 too, with the VM paused.
- **Speed.** With an agentpc newer than 0.2.1 on an 8-core cloud computer with KVM (itself a VM, on ext4),
  a new Ubuntu VM was ready in 0.2 to 0.3 s and a Windows one in about 7 s; `run_command` in an Ubuntu VM
  answered in about 7 ms, and restoring its checkpoint took 0.3 to 0.6 s. Installing Windows for its image took 46 min there,
  not the ~14 min of a Mac.
- Windows images are built from the ISO for the computer's processor type: `agentpc image build
  windows` downloads Microsoft's x64 or ARM64 one. On x86_64 only 25H2 has a download; other
  releases need `--iso <path>`. Unpacking the drivers needs `xz`.
- macOS VMs are written for x86_64 computers only, and **not yet tried on a real one**. See
  [macOS on Linux](#macos-on-linux).

### Cloud machines without KVM

Many cloud machines have no `/dev/kvm`: they are VMs themselves, and KVM inside one (nested virtualization) depends on
the provider and the machine type, and often has to be turned on. Where you can, turn it on, as it is the fastest for
Windows and macOS: for example with `--cpu-options NestedVirtualization=enabled` on
[Amazon EC2](https://docs.aws.amazon.com/AWSEC2/latest/UserGuide/amazon-ec2-nested-virtualization.html) or
`--enable-nested-virtualization` on [Google Cloud](https://docs.cloud.google.com/compute/docs/instances/nested-virtualization/enabling),
both only for some machine types.

Without it, an agentpc newer than 0.2.2 works too. It picks the way by itself, and the tools are the same:

| Guest | Runs | Speed |
| --- | --- | --- |
| Ubuntu (any release, and t3os), Arch | directly on the computer's processor, as a **container** with the same disk, desktop and network | full |
| Windows | in QEMU's software emulation | many times slower than with KVM |
| macOS (x86_64 computers) | in QEMU's software emulation, **not yet tried with macOS itself**: see [macOS on Linux](#macos-on-linux) | many times slower than with KVM |

`agentpc doctor` says which way VMs run and what is missing, and `list_vms` and each start tell the agent.

Measured on a 4-core, 15 GB cloud machine without KVM, with Ubuntu 24.04:

| Step | Ubuntu, container | Ubuntu, emulation | Windows, emulation |
| --- | --- | --- | --- |
| Build the image (once) | ~2.5 min (t3os: ~6 min) | ~25 min | 1 h 15 min to 1 h 40 min |
| New VM, or `reset_vm` | ~2 s | ~6 s | ~14 s |
| `run_command` | ~0.1 s | ~0.4 s | ~6 s (a background job's start or status: ~9 s) |
| Screenshot | under 0.1 s | under 0.1 s | under 0.1 s |
| Checkpoint / restore | ~0.3 s / ~2 s | ~2 s / ~4 s | ~17 s / ~15 s |
| Start a stopped VM | ~2 s | ~70 s | ~6 min |
| Open a web page in Chrome | ~2 s | ~30 s | not measured |
| agentpc's own test of all tools (`scripts/smoke.py`) | ~1 min 40 s (t3os: ~2 min 35 s) | ~10 min | 18 to 31 min |

A newer or specially compiled QEMU doesn't help: 11.2 built with every optimization started Windows more slowly than
Ubuntu 24.04's 8.2 (~200 s and ~150 s until it answered SSH).

**Containers.** The guest's own disk is started with its own systemd, users, desktop and network, but on this
computer's kernel, because only a guest's kernel needs KVM. So:

- **It isn't as closed as a VM.** `root` in it is an unprivileged user outside, but it shares the kernel, and
  a hole in that is a way out. For programs you don't trust, use a computer with KVM, or set `AGENTPC_CONTAINERS=0`:
  `--offline` cuts a container off from the network, but doesn't make it a VM. (32-bit x86 programs have no sockets in an offline one.)
- **Building the Arch image** is the one time `root` in the container is this computer's own, as the build makes and mounts
  file systems: the packages it installs run with those rights. `AGENTPC_CONTAINERS=0` avoids that (the build takes longer).
- **Checkpoints save the disk, not the memory**: restoring one starts the VM, which takes a few seconds. They copy all
  the VM has written so far, except on Btrfs and XFS.
- Kernel modules can't be loaded, and `uname -r` shows this computer's kernel.
- Screenshots and the viewer show the guest's own display server: nothing before its desktop starts, or once that hangs.
  `read_vm_log` works then.
- They need Linux 5.12 or newer, cgroup2, root with the right to mount and to make namespaces (an ordinary Docker container
  hasn't got that), `/dev/fuse`, `/dev/net/tun`, loop devices, and `qemu-storage-daemon` (it comes with QEMU) and
  `e2fsprogs`. Where one is missing, Ubuntu and Arch VMs run in emulation too.

**Emulation** is used for Windows and macOS, and for all with `AGENTPC_CONTAINERS=0`:

- **Build the image beforehand**, in the machine's setup and not in an agent's first `create_vm`. Keep `~/.agentpc` if
  the machine is thrown away after each session, or it is built again.
- **Checkpoint a VM that is set up**, and restore it, instead of repeating slow installs. Stopping one is what costs a slow start.
- Give `run_command` a longer `timeout` or `background: true`, and `get_window_state` a `timeout_ms` of 30000 for a browser window.
- One VM uses up to 4 of the computer's cores. Run few at once.
- **Windows**: `launch_app` finds apps by name too slowly here and may give up; pass the program's `path` instead, and look for
  its window with `list_windows` without a `pid`.
- **Building Windows**: install two more packages before `agentpc image build windows` (`sudo apt install wimtools ntfs-3g`). With
  them, and what containers need, agentpc copies Windows' files to its disk itself. Without them Windows' installer does,
  which takes over an hour longer. Such an image also leaves out apps that take long to prepare (Xbox, Teams, Widgets,
  Outlook and others; the Store has them), **turns off Microsoft Defender** and file indexing, which take most of an
  emulated processor. If agentpc couldn't copy the files, and Windows' installer did, all of those are there.

An image built in emulation has no snap, and no "command not found" hints: `sudo systemctl unmask --now snapd.socket
snapd.service` brings snap back in an emulated VM. VMs get the computer's proxy and certificates, see
[Networking](#networking). ARM64 computers without KVM are untried.

## Quick start

**Ubuntu:**

```sh
agentpc create ubuntu        # first run: downloads (~1.2 GB) and prepares the image; then ~1 s per VM
```

**Arch Linux ARM:**

```sh
agentpc create arch          # first run: downloads and prepares the image; then ~1 s per VM
```

**Windows:** Microsoft's license doesn't allow redistributing Windows images, so each Mac
builds its own once. agentpc downloads the official Windows 11 ARM64 ISO from Microsoft
(7.3 GB, checksum-verified) unless you already have one:

```sh
agentpc image build windows    # once: download + ~14 min install; or pass --iso <path>
agentpc create windows         # ~4 s per VM
```

**macOS:** built once on your Mac too, from Apple's own restore image (~18 GB):

```sh
agentpc image build macos      # once: download + ~11 min; this Mac's own macOS release
agentpc create macos
```

macOS guests are experimental. See [macOS guest tips](#macos-guest-tips) for their limits.

Then ask your agent something like:

- *"Create an Ubuntu VM, open a terminal and run `uname -a`."*
- *"Reset ubuntu-1 and check that my install script works on a clean machine."*
- *"Open Notepad on windows-1, type a short note and show me a screenshot."*

To watch a VM yourself, open the viewer URL printed by `agentpc info <name>`. To paste text
from the Mac into the VM, press Cmd+V on the VM's screen in the viewer (or use its Paste
button): agentpc puts the text on the VM's clipboard and presses Shift+Insert there, which
pastes in apps and Linux terminals alike. In Chromium browsers (Chrome, Brave, Edge), a switch in
the Paste panel (off by default, remembered per browser) makes a right-click on the VM's screen
also bring along text newly copied on the Mac, so the VM's own right-click Paste uses it; the
browser asks once to let the viewer see the clipboard. Leave it off if you copy secrets on the Mac
while untrusted software runs in the VM: every right-click then hands it the Mac clipboard.
Otherwise, and in Safari and Firefox, the VM's own paste uses Mac text only after a Cmd+V or the
button. Cmd+A, X, Z, Shift+Z, F and S act as their Ctrl versions in the VM, and Cmd+C copies with
Ctrl+Insert, which also works in terminals (in a Linux terminal, Cmd+Z suspends the running program
as Ctrl+Z does, `fg` resumes it, and Cmd+S pauses output until Ctrl+Q). Other Cmd keys reach the VM
as its Windows/Super key; Cmd+W, T, N, Q and Tab stay with the browser and the Mac. A macOS VM
gets every other Cmd key as Cmd, and Cmd+V pastes there too. Ubuntu and Arch images need
`xclip` for this: an image made by an older agentpc gets it with `agentpc image snapshot ubuntu`
(Ubuntu) or `agentpc image build arch` (Arch).

## Using it with AI agents

agentpc is an MCP server (`agentpc mcp`, stdio). One server handles every VM.

### Claude plugin

In Claude Code, install the agentpc plugin. It bundles the MCP server with a skill that
teaches Claude when and how to use the VMs:

```text
/plugin marketplace add pawanpaudel93/agentpc
/plugin install agentpc@agentpc
```

The plugin runs the installed `agentpc` binary, so install that first
(see [Installation](#installation)). When the plugin is installed it already registers the MCP
server for Claude Code, so `agentpc mcp-install` skips Claude Code to avoid a duplicate.

### Other agents

**Register it** with every supported agent that's installed (the installer does this):

```sh
agentpc mcp-install                  # or pick: agentpc mcp-install claude claude-desktop codex
```

Supported: Claude Code, Claude Desktop, Codex, Cursor, Gemini CLI and VS Code (restart Claude
Desktop after registering). Updating an existing JSON `mcpServers.agentpc` or Codex
`[mcp_servers.agentpc]` entry preserves custom environment/options while refreshing the
managed command and arguments, and keeps the comments and blank lines around them. Config
is written through a private temporary file. Invalid config is refused, not replaced;
multiline TOML values are edited as complete values. For any other MCP client, add:

```json
{
  "mcpServers": {
    "agentpc": { "command": "agentpc", "args": ["mcp"] }
  }
}
```

This repository also contains project-level configs (`.mcp.json`, `.codex/config.toml`,
`.cursor/mcp.json`, `.gemini/settings.json`, `.vscode/mcp.json`), so agents opened in a clone
pick the server up automatically.

### cmux

[cmux](https://cmux.com) runs agents in terminal panes on a Mac. Agents there use agentpc's MCP
server as in any terminal, and `agentpc ssh <name>` opens a shell in a pane. To give a Linux VM a
cmux workspace of its own, where browser panes open the VM's `localhost` and agents in the VM notify
your sidebar, connect with [`cmux ssh`](https://cmux.com/docs/ssh):

```sh
agentpc list                         # SLOT shows the VM's number, here 1: port 47000 + 1
cmux ssh agent@127.0.0.1 -p 47001 -i ~/.agentpc/id_ed25519 \
  -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null
```

The last two options are needed because another VM can take the same port later, with another host
key. They are safe here: the connection doesn't leave your Mac. mosh isn't installed in the VMs, so
`--transport mosh` continues over SSH.

### Tools

| Tool | Description |
| --- | --- |
| `list_vms` | VMs (owner, state, size, checkpoints, viewer and, for running x86apps VMs, `x86_tso`) and the available images with their OS versions |
| `create_vm` | Create a VM (optionally of a given version, size, or offline) and wait until its desktop is ready. Retrying it with the same `name` and image in the same session returns the VM already created, booting it if it was stopped. `open_in_browser: true` opens its viewer in the Mac’s default browser after readiness (default false; per-call only). Browser-launch failure warns without failing creation. `from_checkpoint: "<vm>/<label>"` makes a new, independent VM from a checkpoint's disk instead: it boots cold, `os`/`version` may be omitted (if given, they must be the source's image), and the checkpoint's memory, port forwards, owner, `offline` and job records are not carried over. Errors before any work: `invalid_checkpoint_ref`, `no_such_vm`, `no_such_checkpoint`, `image_mismatch` |
| `start_vm` / `stop_vm` | Boot a stopped VM / shut one down cleanly |
| `reset_vm` | Discard all changes: back to a fresh copy of the image |
| `checkpoint_vm` / `restore_vm` | Save a VM's disk and memory under a label; go back to it in seconds. A running VM's guest first writes its pending data to disk (at most ~10 s, or ~80 s on Windows without KVM; otherwise the reply says "not flushed") |
| `delete_checkpoint` | Delete one checkpoint by label; the VM is untouched |
| `delete_vm` | Delete a VM with its disk and checkpoints |
| `take_screenshot` | PNG screenshot from the hypervisor; `save_to` also writes it to a path on your Mac |
| `run_command` | Run a command (PowerShell on Windows, bash on macOS, Ubuntu and Arch); returns typed `structuredContent` plus the readable exit code, stdout and stderr (each stream trimmed to its first and last 10,000 characters). At a foreground run's `timeout` (default 120 s) agentpc attempts to stop it and keeps its partial output, and the reply says whether the stop was confirmed. A foreground run whose request is cancelled or whose client disconnects is stopped the same way (`request_cancelled`); `background: true` returns a detached job id for `get_job_status` that cancellation does not stop |
| `get_job_status` | Check a job by its id: queued, running, exited (with its code), stopped, ended without an exit code, or missing, plus its log. `wait_seconds` (0 to 30, default 0) waits without ever stopping the job; `cursor` reads the log incrementally. Also takes the `job_id` of a foreground run whose outcome was uncertain |
| `list_jobs` | Find jobs again when their id was lost (a cancelled or disconnected `run_command`, a lost reply): the VM's job records, newest id first, as metadata only (id, kind, state, exit code, stop reason, which records exist, file times), never a command, environment, output or log. `limit` 1 to 100 (default 20); `next_cursor` continues below the last job shown. Read-only |
| `wait_for_service` | Wait until a TCP port accepts a connection, or an HTTP path answers its expected status (default 200, redirects not followed), on the VM's own `127.0.0.1`; `timeout_seconds` 1 to 120 (default 30). Optionally ends early when a `run_command` `job_id` is proven to have failed. Read-only: it never stops or restarts the service or the job |
| `stop_job` | Stop a background job (or a foreground run's `job_id`) and everything it started (on Linux its systemd scope, which processes that detach stay in, when the guest has a user manager, else the processes marked with the job and their descendants, as on macOS; on Windows its process tree). For a job that already exited, it stops only what the job left running |
| `upload_file` / `download_file` | Copy files or folders between your Mac and a VM (to and from macOS VMs, folders keep their symbolic links; a download leaves out those that lead out of the folder, and names them) |
| `forward_port` | Reach a server running in a VM from your Mac (TCP over an SSH tunnel, works even for servers bound to the guest's own `127.0.0.1`, or on macOS `::1`; or `protocol: "udp"` for a UDP server listening on `0.0.0.0`) |
| `list_forwards` / `delete_forward` | List a VM's active port forwards / stop one by its host port (and optional protocol) |
| `read_vm_log` | Read the tail of a VM's `qemu` or `serial` log, for when a VM won't boot or the desktop is unreachable (macOS VMs only have `qemu`) |
| `list_desktop_tools` | List the desktop-control tools inside a VM, with each one's required arguments and whether it's read-only (or one tool's full schema, with its annotations); a wrong name returns close matches |
| `use_desktop_tool` | Call one of them: click, type, launch apps, read the UI tree, … A call with wrong arguments or a wrong name returns the tool's arguments or close matches. Marked destructive |
| `inspect_desktop` | The read-only twin of `use_desktop_tool`, with the same arguments: it runs a tool only if the VM's driver explicitly marks it read-only, and refuses anything else before dispatching it |

If a desktop-tool reply starts with a reconnect note (the VM or its driver restarted), earlier
snapshot ids and browser sessions are gone: take a new snapshot and run `browser_prepare` again.

VMs an MCP session created, started, reset or restored are stopped (never deleted) when the
session ends, unless `AGENTPC_KEEP_RUNNING=1`. If the session's server was killed instead, the
next MCP server to start stops them; `list_vms` marks such VMs `owner_running: false`, and
`create_vm` with the same name and image hands one back to the session that asks. Session shutdown is
bounded at about 45 s per VM (lock wait, ACPI shutdown, then a forced quit); a VM another
session has taken over is left alone.

#### Command results and job output

`run_command` and `get_job_status` return `structuredContent` that matches the `outputSchema` they
declare (`schema_version` 1), next to the readable text scripts have always parsed. The text is the
legacy `exit code: N` / `STATE: ...` form in a single block, not a JSON copy, so clients that join text
blocks see no extra output. Read the typed fields and `isError`; the full contract is in
[AGENTS.md](AGENTS.md).

- **`run_command`:** `state` is `exited`, `timed_out`, `not_started`, `connection_lost`, `started` or
  `cancelled`. It carries `request_cancelled`, `exit_code`, `stdout`, `stderr` with byte counts and truncation flags, `termination_confirmed`,
  `effect_unknown`, `recovery_action`, an `execution_id` (null only when the call failed before one was issued, such as an unknown VM) and, when you need a handle, a `job_id`.
  Every nonzero exit, timeout, failed start or lost connection is a tool error, even a timed-out
  command whose own exit code is known to be 0.
- **Timeouts:** at `timeout`, agentpc attempts to stop the command and what it started and keeps the
  partial stdout and stderr. `termination_confirmed: true` means it verified that none of the processes
  it identified is left: on Linux the command's own systemd cgroup (a transient user scope, or a group in that of the login it shares) when the guest's user
  manager is available, the processes marked with its execution id and their descendants (all that is
  checked without a user manager), and its verified root; on Windows its verified process tree, and on
  macOS the marked processes, their descendants and the verified root, both best effort. It is not a sandbox guarantee. System services, other systemd units and Windows services,
  scheduled tasks and WMI-created processes are not covered. A command whose exit code the VM recorded
  but whose run had not ended by the timeout (a child it left may have held its output, or it ended right
  at the deadline) returns that exit code with `timed_out: true`, after cleanup verified that none of the
  processes it identified remains. If it can't confirm the stop (`termination_confirmed: false`), or the
  connection was lost before the command's end was known (`connection_lost` with `effect_unknown: true`),
  `effect_unknown` is true and the `job_id` works with `get_job_status` and `stop_job`; a
  `connection_lost` with `effect_unknown: false` carries the recorded `exit_code` and no `job_id`; commands are never retried automatically, and only `recovery_action: retry` means one
  provably never ran. The reply follows a timeout within a few seconds usually, and about 50 seconds at
  most.
- **Cancellation:** a foreground `run_command` is stopped in the VM, as at a timeout, when its request is
  cancelled (`notifications/cancelled`), the client disconnects or the MCP session ends. The result has
  `request_cancelled: true` and is a tool error: `cancelled` with `termination_confirmed: true` when the
  stop was verified, `exited` with the command's code when it had already finished, `not_started` when it
  never began (no retry is suggested), or `cancelled` with `termination_confirmed: false`,
  `effect_unknown: true` and `recovery_action: stop_job` when the stop could not be verified. A client that
  cancelled usually never receives that reply: find the run again with `list_jobs`, then
  `get_job_status` reports `stopped` with `stop_reason: request_cancelled` (or `not_started`). A request
  cancelled before anything was sent starts nothing. A **background** start is detached on purpose:
  cancelling its request, disconnecting or ending the session does not stop the job; use `stop_job`.
  `AGENTPC_KEEP_RUNNING=1` keeps the VMs, not the foreground commands, and a hard kill of the MCP server
  cleans up nothing (the job records stay in the VM).
- **Foreground exit codes** are the low 8 bits SSH reports (Windows `exit -1` reads 255). A Linux or
  macOS foreground command is limited to 92 KiB (94,208 UTF-8 bytes) of text, checked before anything is sent
  (a bigger one is `not_started`, with no retry); for a bigger script, `upload_file` it and run the
  file.
- **`get_job_status`:** without `wait_seconds` or `cursor` it answers at once with the last `tail_lines`
  lines (at most 16 KiB) and a `next_cursor`. With `wait_seconds` it waits for the job to leave `running`
  (with a `cursor`, for new output) and returns the current state with `wait_timed_out: true` if
  nothing happened; a wait never stops the job. A `cursor` (a `next_cursor`, or `"start"`) returns at most
  16 KiB from that byte position and advances by exactly what it returned, so output is neither repeated
  nor skipped; UTF-8 characters are never split. A cursor that no longer matches the log (VM reset or
  restored, guest reboot, log replaced, shortened or rewritten) is reset and said so
  (`cursor_reset`, `cursor_reset_reason`); that detection is best effort. `missing` means nothing has
  recorded itself under the id yet, which doesn't prove it never started. An unreachable VM is an
  error, never reported as `ended`.
- **`list_jobs`:** read-only, metadata only (`job_id`, `kind`, `state`, `exit_code`, `stop_reason`,
  `log_available`, `records`, `recorded_at`, `finished_at`, a `note` on an unresolved entry), newest id
  first, `limit` 1 to 100 (default 20). When `has_more` is true, pass `next_cursor` as `cursor`; pages
  continue below the last job shown within the VM as the first page saw it, so jobs created meanwhile do
  not shift them. A cursor from before a VM reset, restore or recreation is `cursor_stale`: the VM's
  generation changed and its records may differ from what the earlier pages listed (a restored checkpoint
  can keep some), so the listing cannot safely continue; call again without a cursor. The listing is
  best effort, not an immutable history: records age out, and a huge job directory keeps only its first
  entries (`scan_truncated`), so jobs may be missing. A `queued`, `missing` or `unknown` entry is
  unresolved, not proof the command never started. Cancelling the call abandons only the listing.
- **`wait_for_service`:** polls only the VM's own IPv4 `127.0.0.1` (and `::1` on macOS; never another
  host, a URL or a proxy). `protocol: "tcp"` (default) is ready when a connection is accepted; `"http"` is ready when one
  `GET path` (`/` by default, a path not a URL; no credentials in it, because it is echoed in the result
  and visible in the VM's process list) returns `expected_status` (default 200). `path` and
  `expected_status` are HTTP-only and refused with `tcp`. Redirects are not followed, and no response
  body, header or guest text is returned: the result has `state` (`ready`, `timed_out`, `job_failed`,
  `cancelled`, `error`), the last `tcp` / `http_outcome` (`status_matched`, `redirect`,
  `status_mismatched`, `no_response`, `malformed`) / `http_status`, `attempts`, `waited_ms` and `error_code`
  (such as `probe_unsupported` when the guest's bash has no `/dev/tcp` or it has no `timeout` command).
  Anything but `ready` is a tool error, and `timed_out` keeps the last observation. `timeout_seconds` bounds
  the waiting, not the wall clock: a call can run about 5 s past it (on Windows without KVM, up to about 25 s). With `job_id` the wait ends early
  (`job_failed`) only for a proven failure: a nonzero exit, a stopped job or one that never started; a job
  that exited 0 (a server may outlive its wrapper), is queued, running, missing or unreadable is not
  failure. Ready describes the endpoint, not a process: nothing checks who owns the port, so it does not
  prove the job started it. Waiting never stops the service or the job, and cancelling it only stops
  probing, but each probe makes short-lived connections (and one GET), so it can consume a one-shot
  listener.
- **`inspect_desktop`** checks the driver's own `readOnlyHint` before each dispatch and refuses an
  unmarked, unknown or not read-only tool before dispatching it, with nothing run (looking up the
  annotations does ask the VM's driver). The marking is the driver's claim, a guard
  against mistakes rather than a guarantee. Compact observation: `get_window_state` with
  `include_screenshot: false` returns the element tree without a screenshot, and its `query` argument
  narrows what comes back.

### Approval prompts

Every desktop action goes through `use_desktop_tool`, which is marked destructive, so clients that
confirm tool calls ask before each click or keystroke. `inspect_desktop` is marked read-only and only
runs tools the driver marks read-only, so clients can auto-approve looking while still confirming
acting. To approve agentpc's tools up front:

| Client | Setting |
| --- | --- |
| Claude Code | Allow `mcp__agentpc` (all of its tools) with `/permissions`, or in `permissions.allow` in settings |
| Codex | `default_tools_approval_mode = "approve"` under `[mcp_servers.agentpc]` in `~/.codex/config.toml` |
| Gemini CLI | `"trust": true` on the `agentpc` server in `~/.gemini/settings.json` |
| Others | The client's own tool-approval settings |

That approves every agentpc tool, including `upload_file` and `download_file`, which read and write
files on your Mac. The VMs themselves are throwaway: `reset_vm` undoes anything done inside one.

| Guest | Desktop | Desktop-control server |
| --- | --- | --- |
| Windows | Windows 11 (ARM64), 1280x800, Edge | [cua-driver](https://github.com/trycua/cua) (over SSH) |
| macOS | macOS 14 or newer, up to your Mac's, 1280x800, Safari and Google Chrome | [cua-driver](https://github.com/trycua/cua) (over SSH) |
| Ubuntu | Ubuntu 24.04 or another release, XFCE on X11, 1280x800, Google Chrome; double-clicking a `.deb` installs it | [cua-driver](https://github.com/trycua/cua) (over SSH) |
| Arch | Arch Linux ARM (rolling), XFCE on X11, 1280x800, Chromium; `sudo pacman -Syu --noconfirm <pkg>` | [cua-driver](https://github.com/trycua/cua) (over SSH) |

[AGENTS.md](AGENTS.md) has usage tips for agents.

## CLI reference

### VMs

Commands that act on VMs take several names (`agentpc stop a b`), check them all before
doing anything, and carry on past a failure (exit status 1 if any failed). Every command has
`--help`.

| Command | Description |
| --- | --- |
| `agentpc create <image> [name] [--memory GB] [--cpus N] [--offline] [--open]` | Create a VM from `ubuntu`, `windows`, `macos`, `arch`, `t3os` or a version such as `ubuntu-22.04`; fetches Ubuntu and Arch images if missing. A name is up to 64 letters, digits, `.` `-` `_`. `--memory` is 2–64 GB, `--cpus` 1–16 (default 4), for macOS at least 4 GB and 2; a non-default size boots cold instead of resuming. `--offline`: no internet or access to this Mac. `--open` (alias `--open-in-browser`): open the ready VM’s viewer in the Mac’s default browser; off by default |
| `agentpc create --from <vm>/<label> [--name NAME] [image] [--memory GB] [--cpus N] [--offline] [--open]` | Create a VM from a checkpoint of another VM (running or stopped): a copy of its disk and firmware vars, booted cold, so `--memory`/`--cpus` are free. An image, if given, must be the source's. Its memory, port forwards and agentpc job records are not carried over; deleting the source or the checkpoint later doesn't affect it (deleting the source VM deletes its checkpoints, so create first). MCP: `create_vm` with `from_checkpoint` |
| `agentpc list [--json]` (`ls`) | VMs and images; `--json` gives the same data as the MCP `list_vms` tool |
| `agentpc info <name>` | Viewer URL (with the VNC password), SSH and VNC details, checkpoints, and on x86apps VMs how x86 programs run (`x86 programs: FEX, hardware\|emulated TSO`) |
| `agentpc start <name>… \| --all` | Boot stopped VMs |
| `agentpc stop <name>… \| --all` | Shut VMs down cleanly; disks are kept. An Arch image captured before agentpc handed the power button to logind waits out a ~3 min timeout on each stop until `agentpc image snapshot <image>` refreshes it |
| `agentpc reset <name>…` | Discard all changes: back to a fresh copy of the image |
| `agentpc rm <name>…` (`delete`) | Delete VMs with their disks and checkpoints |
| `agentpc checkpoint <name> <label> [-d]` | Save a VM's disk and memory (a running VM pauses ~5 s), or delete a checkpoint |
| `agentpc restore <name> <label>` | Put a VM back exactly as it was at a checkpoint (resumes in seconds) |
| `agentpc ssh <name> [command]` | Run a command, or open a shell with no command |
| `agentpc screenshot <name> [file]` | Save a PNG screenshot |
| `agentpc cp <src> <dst>` | Copy files; the VM side is `<name>:<path>`, e.g. `agentpc cp app.msi windows-1:Downloads/` |
| `agentpc forward <name> <guest-port> [host-port]` | Forward `127.0.0.1:<host-port>` to a port in a running VM (over SSH). `--udp` forwards UDP instead (to a guest server on `0.0.0.0`). `--list` shows a VM's forwards; `--rm <host-port>` stops one (add `--udp`/`--tcp` to pick a protocol) |

### Image commands

| Command | Description |
| --- | --- |
| `agentpc image pull <image>` | Download a published image, e.g. `ubuntu`, `ubuntu-22.04`, `ubuntu-x86apps`, `t3os`, `arch`, `arch-x86apps` or a pinned `ubuntu-24.04-YYYYMMDD` / `arch-rolling-YYYYMMDD`. Pulling again after a failure continues where the download stopped |
| `agentpc image build <image> [--iso <path>]` | Build an image locally (Ubuntu ~3 min, Arch ~6 min, `ubuntu-x86apps` ~8 min, `arch-x86apps` and `t3os` ~10 min, Windows ~14 min + ISO download, macOS ~11 min + ~18 GB download; Windows takes about 1.5 h [without KVM](#cloud-machines-without-kvm); for macOS `--iso` takes a restore image, `.ipsw`). macOS on x86_64 Linux needs `--accept-apple-license`, and its `--iso` is a `BaseSystem.dmg` |
| `agentpc image ls` (`list`) | List local images with their OS versions |
| `agentpc image info <image>` | Version, source, build date and desktop server of an image |
| `agentpc image rm <image>…` (`delete`) | Delete local images (refused while VMs, or a build, pull or snapshot, use one) |
| `agentpc image snapshot <image>` | Apply this agentpc's guest setup to the image and recapture the snapshot VMs resume from (build and pull do this); its VMs must be deleted first |
| `agentpc image push <image>` | Maintainers: publish an Ubuntu or Arch image to ghcr.io |

### Setup

| Command | Description |
| --- | --- |
| `agentpc mcp` | Run the MCP server on stdio (what agents launch) |
| `agentpc mcp-install [clients…]` | Register the MCP server with agents (skips Claude Code when the plugin is installed; raises Codex's MCP timeouts so slow builds and boots don't trip it) |
| `agentpc mcp-uninstall [clients…]` | Remove it from agents again |
| `agentpc update [--check]` | Update to the latest release (checksum-verified; images and VMs are kept; `agentpc list` then marks images whose guest setup is older, and `agentpc image snapshot <image>` refreshes one). Alias: `upgrade`. If the binary's directory isn't writable, it suggests `sudo agentpc update` or reinstalling with `AGENTPC_INSTALL_DIR` |
| `agentpc doctor` | Check prerequisites, with the macOS and QEMU versions (warns below macOS 15, where x86apps VMs get emulated TSO, and below QEMU 9.0; on Linux QEMU below 8.2 is a failure) |
| `agentpc clean [-n]` | Free disk space: downloads fetched again when needed (ISOs, cloud images, macOS restore images, the ~830 MB Arch Linux ARM tarball), leftovers of interrupted builds, pulls or checkpoints, and other versions' TSO libraries. Never touches images or VMs, and keeps what a running build, pull or push uses ("kept …"); lists images no VM uses |
| `agentpc uninstall [--keep-data] [-y]` | Remove agentpc (see [Uninstalling](#uninstalling)) |
| `agentpc completions <shell>` | Print tab completion for bash, zsh, fish, elvish or PowerShell, e.g. `agentpc completions zsh > ~/.zfunc/_agentpc` |

## Images

An **image** is a read-only disk with the OS, desktop and agent tools installed. Every VM is a
copy-on-write clone of an image, so a VM starts from a clean install and costs only a few MB.

Images are named `<os>-<version>`, and several can be installed side by side; each VM
remembers which one it came from. A bare `ubuntu` means `ubuntu-24.04`, a bare `arch` means
`arch-rolling`, and a bare `windows` (or `windows-11`) means `windows-11-25h2`. A bare
`macos` means your Mac's own release (such as `macos-26`). To save a long build, `create` and
`image info` fall back to your newest installed Windows 11 or macOS image if the default isn't built. Pin the
full name when the release matters, e.g. in test harnesses.

| Image | Source | How to get it |
| --- | --- | --- |
| `ubuntu` = `ubuntu-24.04` | Official Ubuntu 24.04 cloud image | `image pull` (automatic on first `create`) or `image build` |
| `ubuntu-<release>` | Any release in [cloud-images.ubuntu.com/releases](https://cloud-images.ubuntu.com/releases/), e.g. `22.04`, `26.04` | `image build ubuntu-22.04`, or `image pull` if published |
| `ubuntu-x86apps` = `ubuntu-24.04-x86apps` | Ubuntu 24.04 that also runs x86_64 and i386 Linux programs (see [x86_64 Linux programs](#x86_64-linux-programs)) | `image pull` (automatic on first `create`; built locally, ~8 min, if the download fails) or `image build ubuntu-x86apps` |
| `ubuntu-22.04-x86apps` | 22.04 with x86 programs (x86apps is for 22.04 and 24.04 only) | `image build ubuntu-22.04-x86apps`, or `image pull` if published |
| `t3os` = `ubuntu-26.04-t3os` | Ubuntu 26.04 with [t3os](https://github.com/pingdotgg/t3os): T3 Code, Claude Code, Codex and a screen per agent (see [t3os](#t3os)) | `image pull` if published (tried on first `create`; else built locally, ~10 min), or `image build t3os` |
| `arch` = `arch-rolling` | [Arch Linux ARM](https://archlinuxarm.org) (a community port of Arch), installed from its aarch64 tarball in an Ubuntu helper VM | `image pull` (automatic on first `create`; built locally, ~6 min, if the download fails) or `image build arch` (needs the Ubuntu image, fetched if missing) |
| `arch-x86apps` = `arch-rolling-x86apps` | Arch Linux ARM that also runs x86_64 and i386 Linux programs (see [x86_64 Linux programs](#x86_64-linux-programs)) | `image pull` (automatic on first `create`; built locally, ~10 min, if the download fails) or `image build arch-x86apps` |
| `windows-11-25h2` (`windows`) | Windows 11 25H2 (Home/Pro), 7.3 GB ISO from Microsoft | `image build windows` |
| `windows-11-24h2`, `windows-11-23h2` | Earlier Windows 11 releases (Home/Pro) | `image build windows-11-23h2` (on x86_64 Linux with `--iso <path>`) |
| `windows-<name>` | Your own Windows 11 ARM64 Home/Pro ISO | `image build windows-<name> --iso <path>` |
| `macos` = `macos-<your Mac's release>` | Apple's newest restore image of that release (~18 GB) | `image build macos` |
| `macos-15`, `macos-26`, … | An older release (14 or newer, no newer than your Mac's) | `image build macos-15`; `--iso <file>.ipsw` for one agentpc knows no download for |

Only ARM64 Windows runs at native speed on Apple Silicon, so x64-only releases aren't offered,
and Windows 10's ARM64 build hangs at boot on Apple Silicon, so Windows 11 is the minimum.
The unattended install uses the Home/Pro setup key, so Enterprise and LTSC ISOs aren't
supported. An ISO in `~/Downloads` is used when its file name shows the release being built;
`--iso` with a release name must match it too (a 24H2 ISO can't become `windows-11-25h2`).
Windows runs unactivated (a watermark, nothing else); activate it with your own key if you
need to.

Images are clean installs, like a customer's new PC: Windows has no Visual C++ redistributable,
no .NET (only the built-in .NET Framework 4.8.1) and no PowerShell 7. A program that runs on
your machine but fails in a VM with a missing `VCRUNTIME140.dll` or similar is missing a
dependency its installer should provide. Microsoft's evaluation ISOs aren't offered: they install already expired and shut
down every hour.

Microsoft serves only its current ARM64 ISOs; the older ones download from archive mirrors
(archive.org, bobpony.com). Every ISO is checked against a pinned SHA-256, so a mirror can't
substitute a modified file, and kept in `~/.agentpc/cache`. Downloads use up to 8 connections, and building again
after an interrupted one continues it. All are en-us; for another
language, download it yourself and pass `--iso`.

```sh
agentpc image build ubuntu-22.04     # ~3 min
agentpc create ubuntu-22.04          # VMs from different versions run side by side
```

Each image records what it is (`agentpc image info <image>`):

```json
{
  "os": "windows",
  "version": "Windows 11 Pro 25H2 (build 26200.6584)",
  "version_id": "11-25H2",
  "arch": "arm64",
  "base": "Windows 11 25H2 (Home/Pro) ISO, ARM64, en-us",
  "built": "20260927",
  "agentpc": "0.1.0",
  "desktop_server": "cua-driver 0.92.2",
  "iso_sha256": "32cde007…"
}
```

Published images live in one package, `ghcr.io/pawanpaudel93/agentpc`, tagged by image
name. Windows and macOS images can't be redistributed:

| Tag | Meaning | Pull with |
| --- | --- | --- |
| `ubuntu-24.04` | Newest build of Ubuntu 24.04 (also tagged `ubuntu`) | `agentpc image pull ubuntu` |
| `ubuntu-<release>` | Newest build of another release | `agentpc image pull ubuntu-22.04` |
| `ubuntu-24.04-YYYYMMDD` | One specific build (pinned; can't be built locally) | `agentpc image pull ubuntu-24.04-YYYYMMDD` |
| `ubuntu-24.04-x86apps` | Newest build of Ubuntu 24.04 with x86 programs | `agentpc image pull ubuntu-x86apps` |
| `ubuntu-24.04-x86apps-YYYYMMDD` | One specific build (pinned; can't be built locally) | `agentpc image pull ubuntu-24.04-x86apps-YYYYMMDD` |
| `ubuntu-26.04-t3os` | Newest build of t3os, without Claude Code, T3 Code and Chrome: as with t3os itself, your computer gets those from their makers, while it sets up the download | `agentpc image pull t3os` |
| `ubuntu-26.04-t3os-YYYYMMDD` | One specific build (pinned; can't be built locally) | `agentpc image pull t3os-YYYYMMDD` |
| `arch-rolling` | Newest build of Arch Linux ARM (also tagged `arch`) | `agentpc image pull arch` |
| `arch-rolling-YYYYMMDD` | One specific build (pinned; can't be built locally) | `agentpc image pull arch-rolling-YYYYMMDD` |
| `arch-rolling-x86apps` | Newest build of Arch Linux ARM with x86 programs | `agentpc image pull arch-x86apps` |
| `arch-rolling-x86apps-YYYYMMDD` | One specific build (pinned; can't be built locally) | `agentpc image pull arch-rolling-x86apps-YYYYMMDD` |

A pinned build is download-only: `image build` refuses it, and a `create` whose download fails
doesn't fall back to building today's instead. Short names work too (`ubuntu-x86apps-YYYYMMDD`
is `ubuntu-24.04-x86apps-YYYYMMDD`). A push updates rolling tags but leaves an
existing dated tag untouched, even after recapturing the local image. The dated tag
still selects its original publication, not necessarily the current rolling image.
Publishers on different machines must serialize pushes for a new date: without
registry-side immutable tags, a tag check and creation are not atomic.

## Configuration

| Variable | Default | Description |
| --- | --- | --- |
| `AGENTPC_HOME` | `~/.agentpc` | Where images, VMs, keys and caches live. On a Mac, macOS VMs need it on an APFS volume |
| `AGENTPC_APPLE_SMC_KEY` | what the file `~/.agentpc/apple-smc-key` holds | macOS on Linux only: the key itself, from your own Apple computer (see [macOS on Linux](#macos-on-linux)) |
| `AGENTPC_IMAGE_REPO` | `ghcr.io/pawanpaudel93/agentpc` | Package for `image pull`/`push` (tagged by image name) |
| `WIN_ISO` | an earlier download, a matching ISO in `~/Downloads`, else a download | Windows ISO used by `image build windows-…` without `--iso` |
| `AGENTPC_MAPPED_RAM` | on for Linux, off for a Mac | `0` or `1` turns starting VMs from [saved memory kept as a file](#how-it-works) off or on. Never used for macOS VMs |
| `AGENTPC_CONTAINERS` | unset | `0` runs Ubuntu and Arch VMs in emulation on a Linux computer without KVM, not [as containers](#cloud-machines-without-kvm) |
| `AGENTPC_GUEST_PROXY` | unset | On a Linux computer, `0` keeps its [proxy and certificates](#networking) from VMs; `1` also hands over a proxy whose address has a login in it (this computer's other users can then read that in its process list as a VM starts) |
| `AGENTPC_KEEP_RUNNING` | unset | `1` keeps VMs running when the MCP session that started them ends |

Each VM gets its own ports on `127.0.0.1`, derived from its slot number `n` (an existing VM
moves to its new ports the next time it starts):

| On a Mac | On Linux | Use |
| --- | --- | --- |
| `47000 + n` | `23000 + n` | SSH |
| `47200 + n` | `23200 + n` | noVNC WebSocket (for the viewer) |
| `47300 + n` | `23300 + n` | VNC |
| `8100` | `8100` | Browser viewer, shared by all VMs |

The guest login is `agent` / `agent` for the desktop and `sudo`; SSH takes only agentpc's key
(password logins are off). Each VM also has its own VNC password (see
[Security](#security)).

## How it works

- **Hypervisor.** VMs run in QEMU with Apple's Hypervisor.framework (HVF), natively on Apple
  Silicon, with nothing else in between.
- **macOS guests** run in Apple's Virtualization framework instead, since QEMU can't run current
  macOS. A helper process per VM (a copy of agentpc, signed on your Mac with the entitlement the
  framework asks for) takes QEMU's place, on the same network, ports and commands. If your Mac
  can't save a macOS VM's memory, the image has no snapshot and its VMs boot instead of resuming.
- **Instant start.** After building or downloading an image, agentpc boots it once, waits
  until the desktop and its control server are running, and saves the VM's memory. New VMs
  resume from that saved state instead of booting (~1 s / ~4 s instead of ~15 s / ~25 s). A
  `start` after `stop` is a normal boot; `reset` resumes a fresh copy again.
- **Saved memory as a file (Linux).** The saved memory is also kept as a plain file, which a small
  library loaded into QEMU (`src/hugemem.c`) copies into the new VM with several threads, where QEMU
  alone would read it with one. If less memory is free than that takes (plus 1 GB), the VM maps the file
  copy-on-write instead: it takes only the memory it changes and shares the rest with the other VMs
  of the image, but it is slower, as each small piece costs a page fault at its first use. The file takes disk
  space about equal to the memory in use (1–4 GB) per image, and per checkpoint once it has been
  restored; it is made with the snapshot, or in the background after the first VM that lacks it.
  Without it (little disk space, a VM of another size, a damaged file) QEMU reads the memory
  itself. A VM that maps the file needs it for as long as it runs, so the disk that holds
  `~/.agentpc` has to stay there. `AGENTPC_MAPPED_RAM=0` turns all this off. On a Mac it is off, as it
  hasn't been tried there; `AGENTPC_MAPPED_RAM=1` turns it on.
- **Checkpoints.** A checkpoint pauses the VM for a few seconds, writes its memory to a file
  and clones its disk (a copy-on-write clone on APFS, Btrfs and XFS, so it costs nothing until the
  VM writes more). On ext4, which can't share blocks between files, the disk file is frozen as a
  layer instead (`layer-<id>.qcow2` in the VM's directory) and the VM goes on in an empty overlay on
  it. The first write to each 64 KB after a checkpoint is slower. QEMU merges layers into the disk in
  the background, while the VM runs: those nothing needs any more once they aren't much bigger than what was
  written since, and all but the big ones at the bottom once there are 8 (16 right after a restore).
  Layers other VMs share (`create --from`) wait for the latter. One VM merges at a time, and only
  if the disk has room for what is copied and 2 GB more. A checkpoint made during a merge waits for it, with the VM
  running; after 2 minutes, or if there are 32 layers and never was room for a merge, it is refused, and the VM
  runs on. Restoring resumes from
  checkpoints like a new VM does. Each checkpoint of a running VM
  takes disk space about equal to the memory in use (3–4 GB for Windows); `agentpc checkpoint
  <name> <label> --delete` removes one, and deleting the VM removes all of them. The memory of one
  that the running VM was restored from takes its space until that VM stops.
- **VMs from a checkpoint.** `create --from <vm>/<label>` (MCP `from_checkpoint`) clones the
  checkpoint's disk and firmware vars into a new VM (copy-on-write clones, or on ext4 hard links to
  the disk's layers), under the source VM's lock and the image lock, and boots it cold; the new disk
  needs the image only, whatever happens to the source. Before it
  returns, agentpc deletes its own job records in the guest (`~/agentpc-bg`; on Windows also its
  `agentpc-bg-<id>` scheduled tasks), so `list_jobs` starts empty. A checkpoint of a running VM
  first has the guest flush its writes, so the copied disk holds them.
- **One SSH login for many commands (Linux VMs).** Commands an agent runs in an Ubuntu or Arch VM share
  a login, which saves each one its own. Before each command agentpc checks in the VM that a new login
  would be the same, so a changed group, `/etc/environment`, limit or PAM or sshd setting counts for the
  very next command. One idle login per VM stays open for up to 10 minutes. macOS and Windows VMs get a login per command.
- **Snapshots stay local.** A memory snapshot depends on the Mac's chip and QEMU version, so
  only the disk is published; the snapshot is recaptured after each pull, which takes one boot. A `create`
  that finds an image without one, because its pull was cut short, takes it first (after a failed try, not for six hours). Each
  snapshot records the QEMU machine type, so it still resumes after a QEMU upgrade. The snapshot's
  disk holds only what differs from the image's, which is written uncompressed (VMs read it faster)
  while that boot runs. An image published with an older guest setup gets this agentpc's in its
  snapshot, which VMs of another size then boot from. A snapshot from an older agentpc is a full
  copy until `agentpc image snapshot <image>` takes it again.
- **Robustness.** `create` checks free disk and RAM up front and `checkpoint` checks disk;
  restore is atomic (a failed one leaves the VM as it was) and resumes a VM that was left paused;
  operations on one VM are serialized, and a stale pid file from a crash is detected rather than
  trusted. The guest clock follows the Mac's time zone. SSH keepalives hold long calls open, a
  desktop tool call gives up after 120 s, and a viewer that won't start no longer fails a VM
  start. The browser viewer (noVNC) is downloaded against a pinned checksum.
- **Image distribution.** Ubuntu and Arch images are OCI artifacts on GitHub Container Registry: a
  compressed qcow2 split into 64 MB parts, downloaded ten at a time and checksum-verified. A pull
  checks free disk space first. A dropped connection continues where its part stopped, and so does
  pulling again after an interrupted download. Every layer and the image config are checked against their manifest
  digest and size, and the joined disk must pass `qemu-img check` before it replaces the
  current image.
- **Pinned downloads.** What an image build fetches is pinned and verified: FEX by tag and
  commit, the Ubuntu and Arch x86 root filesystems and cua-driver's installers and binaries by
  SHA-256, the Arch Linux ARM tarball by its signature, and Chrome from Google's signed apt
  repository. Builds and snapshots check that the guest runs the pinned cua-driver.
- **Windows build.** agentpc writes a small setup disk next to the ISO: an unattended-install
  answer file (adapted from [dockur/windows-arm](https://github.com/dockur/windows-arm)), Red
  Hat's ARM64 virtio drivers, and a first-logon script that installs OpenSSH and cua-driver (telemetry off).
  On x86_64 Linux, and wherever there is no KVM, OpenSSH is a release of Microsoft's own (v9.5.0.0p1-Beta, pinned), elsewhere Windows Update's, which takes about 10 minutes longer.
  Windows Setup then runs in QEMU with no clicks; if that script fails, the build stops at once
  (see `C:\OEM\failed.txt` and `C:\OEM\setup.log` in the guest) instead of timing out.
- **macOS build.** Apple's installer writes the restore image to a new disk and agentpc creates the
  `agent` user. It then boots Recovery and types, over VNC, the command that turns System Integrity
  Protection off: without that, nothing but a person can grant cua-driver the Accessibility and
  Screen Recording permissions it needs. Last it installs cua-driver (pinned by SHA-256, telemetry
  off) and Google Chrome (checked against Google's signature). The user and permission steps follow
  [trycua](https://github.com/trycua/cua)'s methods (MIT).
- **Ubuntu build.** The official cloud image is provisioned with cloud-init: XFCE on X11,
  auto-login, and cua-driver (pinned, so tool names match these docs; telemetry off). cloud-init is then disabled so clones don't re-provision. To opt in to cua-driver's telemetry, run `cua-driver telemetry enable` in the VM.
- **Arch build.** A clone of the Ubuntu image gets a blank second disk, and a script installs
  the Arch Linux ARM tarball onto it: systemd-boot, XFCE on X11 with auto-login, Chromium and
  the same pinned cua-driver. That disk becomes the image. The verified tarball is kept in
  `~/.agentpc/cache/alarm` for the next build (`agentpc clean` removes it).
- **x86apps build.** On `ubuntu-x86apps` and `arch-x86apps`, `guests/<os>/x86apps.sh` builds
  [FEX](https://fex-emu.com) (tag and commit pinned there) from source as a static-pie with
  `guests/ubuntu/fex.patch` (so x86 containers work) and installs an x86 root filesystem: Ubuntu's
  as a squashfs the kernel mounts read-only at boot (not FEX through FUSE, which a sandboxed
  service can't), Arch Linux's unpacked so `fex-pacman` can add packages to it.
  QEMU for these VMs loads `src/hvf_tso.c`, which turns on the CPU's TSO mode; agentpc checks
  the result after each boot and tells FEX, which falls back to emulating x86 memory ordering
  when TSO is off.
- **t3os build.** On `t3os`, `guests/ubuntu/t3os.sh` downloads the newest t3os release and
  runs its own setup scripts in the guest, in place of its USB installer. Not in the image: its
  disk layout, newer kernel and network watchdog, and its install ping is off.
- **Agent-ready guests.** Each time a snapshot is captured, a prepare script turns off what
  interrupts unattended work (Windows SmartScreen, updates, first-run and tip pop-ups; Ubuntu's
  background apt jobs and SSH welcome text; Arch's pacman timers; macOS's automatic updates, security ones
  included, and its screen lock), compiles PowerShell for this very Windows (a new one recompiles it at every start, 5 s
  each time; now a command takes under 1 s) and turns off Windows' tasks for that, and installs Google Chrome on Ubuntu for
  cua-driver's browser tools (Arch's image ships Chromium).

## Troubleshooting & guest tips

- **Check the setup:** `agentpc doctor`.
- **See the screen:** `agentpc screenshot <name>`, or open the viewer URL from
  `agentpc info <name>`.
- **Logs** for each VM are in `~/.agentpc/instances/<name>/`: `qemu.log` (QEMU errors) and
  `serial.log` (guest console; macOS VMs have none).
- **A VM is in a bad state:** `agentpc reset <name>`.
- **`image build`/`pull`/`rm` refuses:** VMs still depend on that image; `agentpc rm` them
  first. Build and rm also refuse while a running build uses the image (an Arch build runs in
  a clone of the Ubuntu image), and rm while a pull or snapshot of it runs; try again when it
  finishes. A pinned `…-YYYYMMDD` image can only be pulled.
- **An image build or snapshot says the guest runs another cua-driver:** the image was built
  by a different agentpc version; rebuild it with `agentpc image build <image>`.
- **After an update, macOS VMs:** restart your agent's session before it makes one, since an MCP
  server started by an older agentpc doesn't know them. Before going back to a version without
  macOS support, delete the macOS VMs and images (`agentpc rm`, `agentpc image rm`): it can't
  read them.
- **`checkpoint` is refused because the VM's disk files are being merged** (Linux on ext4, a slow disk
  or much data): the VM runs on; try again in a few minutes.
- **Going back to agentpc 0.2.1 or older on ext4:** it can't make a VM from a checkpoint that a newer
  one took there (`create --from`). Restoring and everything else on such VMs works.
- **`agentpc update` can't write to its directory** (e.g. a root-owned `/usr/local/bin`): run
  `sudo agentpc update`, or reinstall there with `AGENTPC_INSTALL_DIR=<dir>`.

### Networking

Each VM sits behind QEMU's user-mode NAT, so VMs are isolated from each other but share the
Mac's network (a VPN or proxy configured on the Mac applies to a VM's outbound traffic).

- **Reach a server in a VM from the Mac:** `agentpc forward <name> <guest-port> [host-port]`
  (MCP: `forward_port`), then connect to `127.0.0.1:<host-port>`. It tunnels over SSH, so it
  reaches a server bound to the guest's own `127.0.0.1` (or, on macOS, to `::1`, which is what
  `localhost` means to Vite and Node there) and the Windows firewall doesn't apply.
  A forward lasts until the VM stops or you remove it (`--rm <host-port>` / `delete_forward`);
  `--list` (MCP: `list_forwards`) shows a VM's forwards.
- **UDP servers** (games, DNS, QUIC, relays): add `--udp` (MCP: `protocol: "udp"`). A UDP
  forward is a QEMU host forward rather than an SSH tunnel, so it reaches the guest's network
  address (`10.0.2.15`): the server must listen on `0.0.0.0`, not `127.0.0.1`, and on Windows
  it needs a firewall rule. It's dropped on stop, restore and reset like a TCP forward, and
  isn't available on offline VMs.
- **Reach the Mac from a guest:** `10.0.2.2` is the Mac host — the NAT maps it to the Mac's
  loopback, so a dev server listening on `127.0.0.1` or `0.0.0.0` is reachable at
  `10.0.2.2:<port>` from inside the VM.
- **VM to VM:** there's no direct route. Forward the server VM's port to the Mac
  (`forward_port(B, guest_port, host_port)`), then from the other VM connect to
  `10.0.2.2:<host_port>`. For UDP pass `protocol: "udp"` and have B's server listen on `0.0.0.0`.
- **Offline VMs** (`--offline` / `offline: true`) can't reach `10.0.2.2` or the internet, but
  TCP ports you forward from the Mac still reach them. UDP forwards don't work there: the
  offline network drops every UDP datagram the guest sends, replies included.
- **Proxy / CA on Linux hosts:** Ubuntu, Arch and Windows VMs get the proxy that agentpc's own environment names
  (`https_proxy`, `http_proxy` and `no_proxy`, in either case) and the certificates the computer's owner added to
  its trusted ones (as files in the folders `update-ca-certificates` and `update-ca-trust` read, or with `trust anchor`), at each start (needs an agentpc newer than 0.2.2). A proxy on the computer's own `127.0.0.1`
  becomes `10.0.2.2` in the guest. Logins, `sudo`, `apt` and the browser use them (on Windows new logins, the browsers, PowerShell and
  services). A browser can't use a proxy with a login in its address, and Windows itself only an `http://` one without. Proxy settings
  you made in a VM yourself stay (in `/etc/environment`, a profile or apt's settings on Linux). Images you push never contain any of it;
  the snapshot this computer's own VMs resume from does.
  A proxy address with a login in it is only handed over with [`AGENTPC_GUEST_PROXY=1`](#configuration); `0` turns all of this off.
  Certificates that add up to more than 12,000 characters are not given to Windows VMs, and over 60,000 to none.
- **Corporate proxy / CA elsewhere:** a guest inherits no proxy settings from a Mac, and macOS guests none at all. Set `HTTP_PROXY`
  and `HTTPS_PROXY` inside the guest, and import your corporate root CA with
  `Import-Certificate` (Windows), `update-ca-certificates` (Ubuntu),
  `sudo trust anchor --store <cert>` (Arch) or `sudo security add-trusted-cert -d -r trustRoot
  -k /Library/Keychains/System.keychain <cert>` (macOS, in a Terminal on its
  desktop: its password dialog can't be answered over SSH).

### Guest reboots

Rebooting a guest (a Windows Update install, some installers) drops the SSH connection. Call
`start_vm` on the same VM — it waits until the desktop is ready again even when the VM is
already running — then rerun the command. If its reply was `connection_lost` with
`effect_unknown: true`, check what it did first with `get_job_status` and its `job_id`.

### Windows guest tips

- **GUI installers return immediately.** Run them silently and wait for the process:
  `Start-Process installer.exe -ArgumentList '/S' -Wait -PassThru` (the switch varies:
  `/S`, `/silent`, `/quiet`), then check its `ExitCode`. A `run_command` process ends when
  the command returns, so start servers and GUI apps with `background: true`.
- **Windows Update is disabled** in the image (the `wuauserv` service is stopped and set to
  Disabled, and the `NoAutoUpdate` policy is set) so updates never interrupt a task. This also
  blocks optional features that fetch from Windows Update — DISM `/online` (e.g. .NET 3.5) and
  `Add-WindowsCapability` (RSAT, language packs; OpenSSH is already installed). To use one,
  re-enable it temporarily and set it back afterwards:

  ```powershell
  Set-Service wuauserv -StartupType Manual; Start-Service wuauserv
  # … Add-WindowsCapability / DISM …
  Stop-Service wuauserv; Set-Service wuauserv -StartupType Disabled
  ```

- **Defender real-time protection is on** (usually off in an image built without KVM, see [there](#cloud-machines-without-kvm)). agentpc only disables SmartScreen, not Defender, so
  Defender may quarantine a freshly built or unsigned test binary. Exclude your work directory
  with `Add-MpPreference -ExclusionPath C:\work`, or turn real-time monitoring off with
  `Set-MpPreference -DisableRealtimeMonitoring $true` (Tamper Protection may block the latter).
- **x64 apps run through emulation** (not on x86_64 Linux). The guest is Windows 11 ARM64. x64 and x86 programs
  (installers, desktop apps, CLIs) run through Windows' built-in Prism emulation, roughly 2–4×
  slower than native; x64 drivers, kernel-mode software and anti-cheat don't run. Prefer an
  ARM64 build when a download offers one.

### macOS guest tips

- **Tested with macOS 15** (15.6.1) so far.
- **Two at a time.** Apple allows two running macOS VMs per Mac; `create` and `start` refuse a third.
- **No newer than your Mac.** A Mac can only install its own macOS release or an older one.
- **On APFS.** `~/.agentpc` (or `AGENTPC_HOME`) must be on an APFS volume: anywhere else each copy of
  a VM's disk would take its full 80 GB, so agentpc refuses.
- **On a Mac used only over SSH**, log in once at its screen (Screen Sharing works) and unlock the
  login keychain (`security unlock-keychain login.keychain`). Apple's framework needs both, and its
  own error may not say so.
- **System Integrity Protection is off** in the guest (see [How it works](#how-it-works)), so don't
  test there what depends on it.
- **Clean install.** Homebrew and the Xcode command line tools aren't installed; bash is 3.2 and the
  shell tools are BSD's. `agent` has passwordless `sudo`.
- **No Apple Account.** Don't sign in to one: every VM of an image shares the image's machine identity
  (serial number, UUID). Apple advises against running two such VMs at the same time; agentpc allows
  it and says so when the second one starts.
- **Checkpoints without memory.** Where Apple's framework can't save a VM's memory, `checkpoint` keeps
  the disk only and says so; `restore` then boots it.
- **Images stay on your Mac.** Apple's license doesn't allow redistributing them, so `image pull` and
  `image push` refuse macOS.

### macOS on Linux

Experimental: the build has only been run with a stand-in for macOS, not with macOS itself. Without KVM it is
software emulation, which an agentpc newer than 0.2.2 tries: expect an install to take many hours.

**Apple's license allows macOS only on Apple-branded computers**, and in VMs only on ones already
running macOS. agentpc includes no Apple software; whether you may do this on your computer is for
you to know, and the build doesn't start without `--accept-apple-license`.

An x86_64 computer needs:

- 90 GB of free disk, and for any speed KVM and a processor with AVX2 (Intel from 2013 on, AMD Ryzen);
- KVM, where there is one, set to ignore unknown processor registers: `echo 'options kvm ignore_msrs=1' | sudo tee
  /etc/modprobe.d/agentpc-kvm.conf`, then restart;
- the 64-character key from your Apple computer's SMC chip, in `~/.agentpc/apple-smc-key` or
  `$AGENTPC_APPLE_SMC_KEY`. agentpc doesn't include it.

```sh
agentpc image build macos --accept-apple-license   # macOS 15; macos-26 is the only other release
agentpc create macos
```

The build gets Recovery from Apple's server and checks Apple's signature (or takes your own
`BaseSystem.dmg` with `--iso`), and Recovery downloads and installs macOS. If unpacking it fails,
install `dmg2img`. VMs start through [OpenCore](https://github.com/acidanthera/OpenCorePkg), which
agentpc downloads and checks.

If saved memory doesn't bring macOS back on your computer, the build notices: VMs then boot instead
of resuming, and checkpoints keep the disk only. The two-VM limit and the tips above
about the guest itself apply too; the APFS, login and release ones are for Macs.
macOS on ARM64 Linux isn't supported.

### Arch guest tips

- **Packages:** `sudo pacman -Syu --noconfirm <pkg>` (Arch doesn't support partial upgrades).
  The first `-Syu` may upgrade the whole system, so give `run_command` a longer `timeout` or
  `background: true`; after a kernel upgrade, reboot (`start_vm`) before loading new modules.
- **`/tmp` is a tmpfs**, cleared at every boot (unlike Ubuntu's); keep files elsewhere.

### t3os

[t3os](https://github.com/pingdotgg/t3os) turns a PC into a box for coding agents: a set of scripts
on Ubuntu 26.04 that adds [T3 Code](https://t3.codes), Claude Code, Codex, common dev tools and a
private screen for each agent session. The `t3os` image has it on agentpc's Ubuntu, so you can use it
without a spare PC (`agentpc create t3os`, or `create_vm` with `os: "t3os"`). It is an early alpha,
and agentpc is not affiliated with it. It needs an agentpc newer than 0.2.1.

- **Sign in** in the VM: `claude auth login`, `codex login --device-auth`, `gh auth login`.
- **T3 Code** is installed but not started, because its first start makes the identity and secrets
  of that one VM. Run `t3 up --lan --yes` in it, forward its port with `agentpc forward <name> 3773
  3773`, and pair your T3 Code with the link that `t3 pair` prints, with `127.0.0.1:3773` as its
  address.
- **Tailscale** is off for the same reason: `sudo systemctl enable --now tailscaled`, then
  `sudo tailscale up --operator=$USER`.
- **The desktop** in agentpc's viewer, its screenshots and its desktop tools is t3os's main screen, with
  its own background and bar, 1440x900. Click **t3os** in the bar, or press Super+A, to watch an agent's
  screen or to open a browser or a terminal. Images built with agentpc 0.2.3 or older show
  Ubuntu's XFCE desktop instead: build the image again to get this.
- **Agent screens** are X displays of their own (`:101` up). Their VNC password is `agent`.
- A VM gets 8 GB of memory, 4 CPUs and a 64 GB disk, which is what t3os asks for in a VM.
- **A new t3os release** needs a new image, not a new agentpc: delete the VMs of the old one and
  run `agentpc image build t3os`, which always takes the newest release (a published image has
  the one of its day). To keep a VM, ask
  an agent in it to update t3os (`t3os update`). `t3os info` shows both versions.
- **Not in it:** t3os's disk layout, its newer kernel and its network watchdog. Its install ping is
  off, and so are the automatic updates of Ubuntu, Chrome and Tailscale, security ones included, as
  in every agentpc image. Claude Code and Codex still update themselves each hour.
- On Apple Silicon and other ARM64 computers the image is ARM64, which t3os itself doesn't
  support: seven of its dev tools come from Ubuntu's packages instead.

### x86_64 Linux programs

On an x86_64 Linux computer the guests run these directly, so this section doesn't apply.

On other computers the Ubuntu and Arch guests are arm64. For x86_64 (and i386) Linux programs, create a VM from
the `ubuntu-x86apps` or `arch-x86apps` image (`agentpc create ubuntu-x86apps`, or `create_vm`
with `version: "x86apps"`). It adds [FEX](https://fex-emu.com), which translates each x86 program
to arm64 as it runs; the kernel and desktop stay native. Run the program directly (`./tool`).

- **Speed.** Most code runs about 2× slower than native, JIT runtimes such as Node about
  6–7×. On macOS 15 or later, agentpc also switches these VMs' CPUs to TSO, x86's
  memory ordering, so FEX needn't emulate it: multithreaded code runs up to ~40% faster, and
  native arm64 code isn't slowed. `agentpc list --json` (`list_vms`) shows which a VM got as
  `x86_tso`: `hardware` or `emulated`. FEX keeps translated code in `~/.cache/fex-emu`, so a
  program's second start is several times faster than its first.
- **Libraries.** x86 programs find the common libraries (libc, libstdc++, GTK, ...) in an x86
  tree the image ships (x86 Ubuntu or x86 Arch Linux). On Ubuntu, install anything else as the
  amd64 package: `sudo apt install libfoo:amd64` (the image has amd64 package sources set up),
  or an amd64 `.deb` with `sudo apt install ./app_amd64.deb`; its install scripts (run by the
  native dpkg) see an x86_64 machine in `uname -m`, `arch` and `dpkg --print-architecture`, so
  vendor packages that check pass. Installing an amd64 library can
  upgrade its arm64 twin, since both must be the same version. Arch has no multiarch, so on
  `arch-x86apps` x86 programs use FEX's x86 Arch Linux tree, and
  `sudo fex-pacman -Sy --noconfirm --needed <pkg>` installs more x86 packages into it (the x86
  `pacman`, run in a chroot, pinned to that tree's Arch Linux Archive date so nothing is
  partially upgraded).
- **Go programs** crash under FEX unless `GODEBUG=asyncpreemptoff=1`; the image sets it for
  x86 programs.
- **x86 Electron and Chromium apps** (VS Code, Slack, Chrome, ...) abort at launch with a
  `zygote_host` error: FEX can't create the namespaces Chromium's sandbox uses. Launch them
  with `--no-sandbox` (e.g. `code --no-sandbox`).
- **x86 containers** work: install Docker or Podman (on Arch: `sudo pacman -Syu --noconfirm
  docker && sudo systemctl start docker`) and run `docker run --platform linux/amd64 <image>`.
  FEX runs them from the image's own x86 files.
- **x86 services** run under systemd, as system users without a home too (FEX then keeps its
  config and code cache in the unit's `StateDirectory=` or a private `/tmp/fex-emu-<uid>`). A
  unit with `MemoryDenyWriteExecute=` or `LockPersonality=` would stop FEX, as it stops any JIT,
  so a systemd generator (`/etc/systemd/system-generators/agentpc-fex`) relaxes those two for
  every unit whose `ExecStart` is an x86 program; native services keep them, and `systemctl cat`
  shows the drop-in. A unit that runs its x86 program another way (a script) needs
  `sudo fex-unit <unit>` (`--undo` removes it); without it the service dies at start with a
  SIGSEGV inside FEX and an AArch64 core dump, which looks like an application crash. With
  `ProtectSystem=strict`, give the unit a writable directory (`StateDirectory=` or `PrivateTmp=`).
- **x86-only installers** that check `uname -m` run unmodified under the x86 bash:
  `sudo FEXBash ./install.sh`. Its `uname`, `useradd`, `systemctl` and other tools then run as
  x86 programs, so the script sees an x86_64 machine. For a paste block
  (`curl ... | sudo VAR=... bash -s -- args`), start `FEXBash` and paste it there: the real
  `sudo` is setuid and runs natively, so FEXBash puts its own `sudo` first on `PATH`, which has
  the real one start the command through FEXBash and keeps it x86.
- **Not covered:** x86 kernel modules and drivers. It's translation, not an x86 machine.

### Hardware limits

Guests have a fixed 1280x800 display (t3os 1440x900), no audio device, and a 2D-only virtio GPU (no 3D/GPU
acceleration; WebGL is software-rendered or unavailable). macOS VMs draw with Apple's
paravirtual GPU instead.

## Uninstalling

```sh
agentpc uninstall            # asks first; -y skips the prompt
```

This stops all VMs, removes the MCP server from every agent `mcp-install` registered it with,
deletes `~/.agentpc` (images, VMs, checkpoints and keys; `--keep-data` keeps them) and the
`agentpc` binary. It leaves shared things alone and lists them: the PATH line the installer
added (`~/.local/bin` is used by other tools too), QEMU (`brew uninstall qemu` if nothing else
needs it) and the Claude plugin (`/plugin uninstall agentpc@agentpc`).

To only reclaim disk space, `agentpc clean` deletes what can be downloaded again, and
`agentpc image rm <image>` deletes an image you no longer use.

## Security

- Everything listens on `127.0.0.1` only, with one possible exception: a macOS VM's VNC port
  (`47300 + n`) is opened by Apple's framework, which takes no address to bind to, so it may also
  accept connections from your network. It asks for the VM's VNC password; the macOS firewall can
  block it. agentpc checks when the VM starts and warns if the port answers on your network address.
- The desktop-control servers inside the VMs are unauthenticated; any process on your Mac can
  reach them.
- Each VM has its own VNC password (`vnc-pass`, mode 0600, in its instance dir). The viewer URL
  from `agentpc info <name>` carries it (`&password=…`) so the browser viewer connects without a
  prompt; a native VNC client (`vnc://127.0.0.1:<port>`) asks for it — copy it from that URL or
  read `~/.agentpc/instances/<name>/vnc-pass`.
- Guests use the fixed login `agent` / `agent` for the desktop and `sudo`. SSH takes only
  agentpc's key, since every VM's SSH port is reachable from the other VMs and local users.
- `~/.agentpc` is private to you (0700): it holds guest disks, RAM checkpoints and the SSH key.
- The browser viewer link carries the VNC password after `#`, which no request sends, and is
  only given out when the server on port 8100 is agentpc's own. Commands verify
  the viewer with a fresh HMAC-SHA256 challenge; the private identity key is never served
  over HTTP, and an observed response cannot authenticate a different challenge.
- macOS VMs have System Integrity Protection off, and SSH sessions in them may record the screen,
  control apps and read all files; apps may reach the Mac (`10.0.2.2`) without asking. This changes the guest only, never your Mac.
  They install no updates by themselves, security ones included, and their screen never locks.
- To keep agents unblocked, Windows VMs have UAC prompts, SmartScreen and Windows Update turned
  off. Don't use them for anything that needs those protections.
- VMs can reach the internet and, through its gateway `10.0.2.2`, services on your Mac. Create
  a VM with `--offline` (`offline: true` in `create_vm`) to cut both off, e.g. for untrusted
  software (not where VMs run as [containers](#cloud-machines-without-kvm)); SSH, the viewer and forwarded ports keep working.
- The MCP tools carry annotations: `list_vms`, `take_screenshot`, `list_desktop_tools`,
  `inspect_desktop`, `get_job_status`, `list_jobs`, `wait_for_service`, `list_forwards` and `read_vm_log` are read-only, and tools that discard or overwrite state (including `download_file`, which writes
  to your Mac) are marked destructive, so clients can auto-approve or confirm accordingly.
- Treat VMs as throwaway sandboxes, not as a place for secrets.

## Development

```sh
cargo build --release                  # target/release/agentpc
scripts/check.sh                       # all CI checks, including site SEO/link checks
scripts/smoke.py --bin target/release/agentpc   # drives fresh VMs through the MCP server
python3 scripts/lifecycle-stress.py --bin target/release/agentpc --rounds 3
```

The lifecycle stress suite requires an existing, current Ubuntu snapshot; it never
downloads or builds images. It briefly holds an idle image lock to delay cloning,
checks that queued start/delete calls wait for initialization, and verifies a one-worker
MCP server remains responsive. It then races named creates, starts, stops and deletes
and checks killed-session orphan recovery and graceful session shutdown. It uses only
uniquely named task-owned VMs, deletes them afterward, and refuses to start when
unrelated running orphan VMs could be reaped. Logs omit raw MCP responses and
viewer credentials. CI checks its syntax; run it locally, on a Mac or Linux.

Run the smoke test after changing guest scripts, the desktop driver or the MCP gateway (rebuild
the affected images first). It checks that guests open apps without first-run dialogs, that the
desktop tools read and type, and that the gateway explains bad arguments.

Guest provisioning files in `guests/` are embedded into the binary. [AGENTS.md](AGENTS.md)
describes the code layout for contributors and coding agents.

<details>
<summary>Releasing (maintainers)</summary>

1. On an up-to-date, clean `main`, run `scripts/release.sh X.Y.Z` (needs `gh` logged in,
   Node for `npx`, `jq`, and for the Linux builds `brew install zig cargo-zigbuild` and
   `rustup target add aarch64-unknown-linux-musl x86_64-unknown-linux-musl`). It sets the version everywhere (skipped when `Cargo.toml` is
   already at X.Y.Z), runs the CI checks, builds `dist/` (a tarball each for macOS, ARM64 Linux and x86_64 Linux, MCP bundle
   `agentpc-X.Y.Z.mcpb`, their `.sha256` files, a filled-in `server.json` and `NOTES.md`,
   the release notes grouped from the Conventional Commit subjects since the last tag), then
   asks before it commits `chore: release vX.Y.Z`, tags `vX.Y.Z`, pushes `main` and the tag,
   and creates the GitHub Release. `--dry-run` stops after building `dist/`.
2. Publish the Linux images (`ubuntu`, `ubuntu-x86apps`, `t3os`, `arch` and `arch-x86apps`): log `oras` in with a
   token that can write packages (`gh auth refresh -s write:packages`, then
   `gh auth token | oras login ghcr.io -u <user> --password-stdin`), then for each image run
   `agentpc image build <image>` and `agentpc image push <image>`. A push uploads 64 MB parts,
   retries failures and links the package to this repo; make the package public once in its
   settings.
3. Publish to the MCP Registry: `brew install mcp-publisher`, `mcp-publisher login github`,
   then `mcp-publisher publish dist/server.json`.

</details>

## License

[MIT](LICENSE) © 2026 Pawan Paudel
