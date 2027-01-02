#!/bin/sh
# t3os (https://github.com/pingdotgg/t3os) for `ubuntu-26.04-t3os` images: T3 Code, Claude Code,
# Codex, dev tools and a private screen per agent session. Applied (as root) whenever the image's
# snapshot is captured, after prepare.sh, whose Chrome (which Google also has for ARM64) t3os
# keeps. t3os itself is set up once, when the image is built.
#
# This follows t3os's own setup (its docs/setup-by-hand.md) with its newest release: build.sh,
# late.sh, t3os-firstboot and desktop.sh, but in agentpc's Ubuntu 26.04 instead of from a USB
# stick, which would erase a disk and exists only for x86_64. So a new release needs a new build of the
# image and no change here. Changes to t3os's files are few, and don't depend on their exact text.
# An existing image keeps its release: t3os doesn't support running its setup on a finished system.
#
# Left out, because it is for a PC: the disk layout, the newer kernel, the network watchdog and the
# install ping. Left to each VM, because all VMs of the image would share them: the identity and
# secrets of T3 Code and Tailscale, and the ids of Claude Code and Codex.
set -eu
export DEBIAN_FRONTEND=noninteractive

stamp=/var/lib/agentpc/t3os
state=/var/lib/t3os
releases=https://github.com/pingdotgg/t3os/releases/latest/download

# Output goes to a log; on failure its tail goes to stderr, which agentpc shows.
run() {
    "$@" >"$work/log" 2>&1 || { echo "t3os: $1 failed:" >&2; tail -n 40 "$work/log" >&2; exit 1; }
}
# Run as the login user, with the programs in $work/bin first.
as_agent() {
    runuser -u agent -- env -i -C /home/agent HOME=/home/agent USER=agent LOGNAME=agent \
        SHELL=/bin/bash LANG=C.UTF-8 XDG_RUNTIME_DIR="/run/user/$(id -u agent)" T3OS_HOME="$work/keys" \
        PATH="$work/bin:/home/agent/.local/bin:$PATH" "$@"
}

if [ ! -e "$stamp" ]; then
    # Not in /tmp: in Ubuntu 26.04 that is memory.
    work=$(mktemp -d /var/tmp/agentpc-t3os.XXXXXX)
    # A container has the computer's kernel, with its settings, and no boot loader. What t3os does
    # to them as it is set up, by these names, then does nothing.
    mine=
    if [ -d /run/agentpc ]; then
        for name in sysctl update-grub; do
            [ ! -e "/usr/local/sbin/$name" ] || continue
            printf '#!/bin/sh\n' > "/usr/local/sbin/$name"
            chmod 755 "/usr/local/sbin/$name"
            mine="$mine /usr/local/sbin/$name"
        done
    fi
    # shellcheck disable=SC2086 # a list
    trap 'rm -rf "$work" /target /cdrom/t3os $mine' EXIT
    chmod 755 "$work"
    mkdir "$work/bin" "$work/keys"

    apt-get -o DPkg::Lock::Timeout=300 update -q >/dev/null
    apt-get -o DPkg::Lock::Timeout=300 install -y -q nftables xfsprogs >/dev/null

    curl -fsSL --retry 5 "$releases/t3os.tar.gz" | tar -xz -C "$work"
    src=$work/t3os
    # t3os downloads these tools as x86_64 programs if they are missing, and takes no other
    # processor. For ARM64, Ubuntu has them, and this `uname` lets the script get to the others.
    if [ "$(uname -m)" != x86_64 ]; then
        apt-get -o DPkg::Lock::Timeout=300 install -y -q git-delta lazygit just tokei yt-dlp cloc tig >/dev/null
        sed -i '1a uname() { [ "$*" = -m ] && echo x86_64 || command uname "$@"; }' "$src/stick/install-linux-user.sh"
    fi
    # The virtual machine's kernel stays; t3os takes one for new PCs from the next Ubuntu.
    echo 'kernel_package=linux-image-virtual' >> "$src/stick/root/usr/local/lib/t3os/packages.sh"
    rm -f "$src/stick/root/etc/apt/sources.list.d/t3os-kernel.sources" \
        "$src/stick/root/etc/apt/preferences.d/t3os-kernel" "$src/stick/root/etc/apt/apt.conf.d/52t3os-kernel"
    cat >> "$src/stick/root/etc/t3os/AGENTS.md" <<'EOF'
- This is an agentpc virtual machine, not a PC: it has no Wi-Fi, no GPU, Ubuntu's own kernel and one disk without LVM. The best way to a newer t3os is a new image: `agentpc image build t3os` on the computer that runs agentpc. In an update of this one, skip what is about the kernel, disks and Wi-Fi.
- T3 Code is installed but not running. To start it: `t3 up --lan --yes`, then `t3 pair`. To join a tailnet: `sudo systemctl enable --now tailscaled`, then `sudo tailscale up --operator=$USER`.
- The main screen, `:99`, is what the user sees in agentpc's viewer. Here `:0` is another name for it. The VNC password of the screens is `agent`.
EOF
    # Here `:0` is the main screen too, so t3os must also give an agent that inherits it a private one.
    sed -i '1a [[ ${DISPLAY:-} != :0 ]] || DISPLAY=:99' "$src/stick/root/usr/local/lib/t3os/agent-shell.sh"

    # Step 1, build.sh, on the user's computer: the files and settings for the stick. It then puts
    # them into Ubuntu's ISO, for which this `xorriso` does nothing.
    cat > "$work/bin/xorriso" <<'EOF'
#!/bin/sh
for last; do :; done
case " $* " in
    *" -extract "*) echo 'path: ubuntu-server-minimal.ubuntu-server.squashfs' > "$last" ;;
    *) while [ "$1" != -outdev ]; do shift; done; : > "$2" ;;
esac
EOF
    # desktop.sh's `ssh` to the PC, and late.sh's `curtin`: both only run the command, here.
    cat > "$work/bin/ssh" <<'EOF'
#!/bin/sh
while [ "$1" = -o ]; do shift 2; done
shift
exec bash -c "$*"
EOF
    printf '#!/bin/sh\nshift 2\nexec "$@"\n' > "$work/bin/curtin"
    chmod 755 "$work"/bin/*
    # The guest keeps its SSH host key and its login, agent / agent. That is the agent screens' VNC
    # password too; they listen on the guest's 127.0.0.1.
    cp /etc/ssh/ssh_host_ed25519_key /etc/ssh/ssh_host_ed25519_key.pub "$work/keys/"
    printf agent > "$work/keys/vnc-password"
    echo unused > "$work/unused"
    run env PATH="$work/bin:$PATH" BASE_ISO="$work/unused" T3OS_LAYER="$work/unused" OUT_ISO="$work/unused.iso" \
        T3OS_HOME="$work/keys" SSH_KEYS_FILE=/home/agent/.ssh/authorized_keys T3OS_USER=agent \
        T3OS_HOSTNAME=t3os T3OS_TIMEZONE=UTC T3OS_PASSWORD_HASH="$(openssl passwd -6 agent)" \
        T3OS_INSTALL_PING=0 bash "$src/stick/build.sh"

    # Step 2, late.sh, in the installer: it copies them into the new system at /target.
    mkdir -p /cdrom
    rm -rf /cdrom/t3os /target
    cp -R "$src/stick/.cache/stage/t3os" /cdrom/t3os
    ln -s / /target
    chattr -a "$state/history.jsonl" 2>/dev/null || true
    # Its progress screen would switch this screen away from the desktop.
    run env PATH="$work/bin:$PATH" TERMINAL=/dev/null sh "$src/stick/late.sh"
    rm -rf /cdrom/t3os /target
    systemctl disable -q net-watchdog.timer 2>/dev/null || true
    # A PC without a screen ignores its power key, but that key is how agentpc shuts a VM down.
    printf '[Login]\nHandlePowerKey=poweroff\n' > /etc/systemd/logind.conf.d/99-agentpc.conf
    systemctl reload systemd-logind.service
    systemctl daemon-reload
    sysctl -q --system >/dev/null
    systemctl start t3os-firewall.service

    # Step 3, its first boot. It leaves a stamp per finished step, so another try goes on where the
    # last one stopped. The restart at its end comes when agentpc saves the image.
    rm -f "$state"/*.done "$state/done" "$state/retry"
    touch "$state/storage.done"
    mkdir -p /run/t3os-firstboot
    cat > "$work/firstboot" <<'EOF'
systemctl() { [ "$1" = reboot ] || command systemctl "$@"; }
export -f systemctl
exec /usr/local/sbin/t3os-firstboot
EOF
    try=1
    until bash "$work/firstboot" >"$work/log" 2>&1; do
        [ "$try" -lt 3 ] || { echo "t3os: its first boot failed:" >&2; tail -n 40 "$work/log" >&2; exit 1; }
        try=$((try + 1))
        sleep 20
    done
    # It also ends without a step that keeps failing, and says so. An image needs them all.
    # Older releases write it to the first of these.
    said=$(cat /etc/issue /etc/issue.d/*.issue 2>/dev/null | grep 't3os: ' || true)
    if ! echo "$said" | grep -q 't3os: ready'; then
        echo "t3os: its first boot ended without saying that it is ready: $said" >&2
        tail -n 40 "$work/log" >&2
        exit 1
    fi

    # The swap of t3os's disk layout, which this disk doesn't have, at the size it takes there: an
    # eighth of a small disk.
    if ! grep -q ' swap ' /etc/fstab; then
        fallocate -l 8G /swapfile
        chmod 600 /swapfile
        mkswap -L swap /swapfile >/dev/null
        echo '/swapfile none swap sw 0 0' >> /etc/fstab
        # Not in a container, whose swap is the computer's.
        [ -d /run/agentpc ] || swapon /swapfile
    fi

    # A VM makes these for itself when it first starts T3 Code or Tailscale.
    as_agent systemctl --user disable -q --now t3code.service
    find /home/agent/.t3/userdata -mindepth 1 -maxdepth 1 ! -name settings.json -exec rm -rf {} +
    systemctl disable -q --now tailscaled.service
    rm -rf /var/lib/tailscale/*

    # Step 4, desktop.sh, from the user's computer: the agent screens.
    chown -R agent:agent "$src" "$work/keys"
    run as_agent bash "$src/stick/desktop.sh" t3os

    # On a PC with t3os the monitor only shows text, and t3os's main screen is a virtual one, `:99`,
    # which one opens over the network. A VM's screen, `:0`, is what agentpc's viewer, screenshots
    # and desktop tools show. So here that one is the main screen: `:99` is a second name of it, where
    # t3os's own services put its window manager and bar, and its VNC port shares it.
    run apt-get -o DPkg::Lock::Timeout=300 install -y -q tigervnc-scraping-server
    mkdir -p /etc/systemd/user/t3os-display.service.d
    cat > /etc/systemd/user/t3os-display.service.d/agentpc.conf <<'EOF'
# agentpc: the main screen is this VM's own screen, so this only shares it.
[Service]
ExecStart=
ExecStart=/usr/bin/X0tigervnc -display :99 -localhost -rfbport 5999 -SecurityTypes VncAuth \
  -PasswordFile %h/.config/t3os/vncpasswd -AlwaysShared -AcceptSetDesktopSize=0 -desktop %H
EOF
    # systemd deletes what is older than 10 days in this folder.
    echo 'x /tmp/.X11-unix/X99' > /etc/tmpfiles.d/agentpc-t3os.conf
    cat > /usr/local/bin/agentpc-t3os-session <<'EOF'
#!/bin/sh
# The login session of this VM's screen, `:0`: it makes it t3os's main screen, `:99`.
# The size of t3os's screens. A container's screen has no such mode yet.
out=$(xrandr | sed -n 's/ connected.*//p' | head -n 1)
xrandr --output "$out" --mode 1440x900 || {
    xrandr --newmode t3os-1440x900 106.5 1440 1528 1672 1904 900 903 909 934
    xrandr --addmode "$out" t3os-1440x900
    xrandr --output "$out" --mode t3os-1440x900
}
# As in t3os, the services of this user have no screen of their own accord: an agent that T3 Code
# starts would take this one, and not a private one.
systemctl --user unset-environment DISPLAY XAUTHORITY
# The bar comes last: a window manager that finds it there gives it the keyboard, and new windows
# don't get it.
up() {
    i=0
    until "$@" >/dev/null 2>&1 || [ "$((i += 1))" -gt 100 ]; do sleep 0.1; done
}
manager() { xprop -root _NET_SUPPORTING_WM_CHECK | grep '#'; }
# At a boot it can already wait for one, and then it ignores a stop for up to 15 s.
systemctl --user kill -s KILL t3os-panel
systemctl --user stop t3os-panel
systemctl --user restart t3os-display t3os-wm
up manager
systemctl --user restart t3os-panel
up xdotool search --onlyvisible --class tint2
# The name by which agentpc finds out that the desktop is up.
printf xfce4-session > "/proc/$$/comm"
# The desktop ends with this script, so not when somebody's `pkill sleep` ends the sleep.
trap 'kill $!; exit' TERM HUP
while :; do
    sleep infinity &
    wait $!
done
EOF
    chmod 755 /usr/local/bin/agentpc-t3os-session
    cat > /usr/share/xsessions/agentpc-t3os.desktop <<'EOF'
[Desktop Entry]
Type=Application
Name=t3os
Exec=/usr/local/bin/agentpc-t3os-session
EOF
    cat > /etc/lightdm/lightdm.conf.d/60-agentpc-t3os.conf <<'EOF'
[Seat:*]
autologin-session=agentpc-t3os
user-session=agentpc-t3os
display-setup-script=ln -sfn X0 /tmp/.X11-unix/X99
EOF
    # Start it, with the rest of the user's services, as at a boot.
    systemctl stop lightdm.service
    systemctl restart "user@$(id -u agent).service"
    systemctl start lightdm.service
    i=0
    until as_agent env DISPLAY=:99 sh -c 'xprop -root _NET_SUPPORTING_WM_CHECK | grep "#" &&
        xdotool search --onlyvisible --class tint2 && ss -ltnH | grep "127.0.0.1:5999 "' >/dev/null 2>&1; do
        i=$((i + 1))
        [ "$i" -le 60 ] || { echo "t3os: its main screen did not start" >&2; exit 1; }
        sleep 1
    done

    systemctl unmask --runtime apt-daily.timer apt-daily-upgrade.timer apt-daily.service \
        apt-daily-upgrade.service >/dev/null 2>&1
    apt-get clean
    fstrim -a >/dev/null 2>&1 || true
    mkdir -p "${stamp%/*}"
    touch "$stamp"
fi

# t3os updates Claude Code and Codex each hour. Not while the image is made: that can write their
# ids again.
agent_systemctl() {
    runuser -u agent -- env XDG_RUNTIME_DIR="/run/user/$(id -u agent)" systemctl --user "$@"
}
agent_systemctl stop t3os-update-agents.timer t3os-update-agents.service

# A downloaded image comes without the programs that may not be shared (`agentpc image push` leaves
# them out): Claude Code, Chrome, which prepare.sh installs, and T3 Code, which has parts of others
# in it. This is how t3os installs them.
install_missing() { # name, program, command
    [ ! -x "$2" ] || return 0
    log=$(mktemp)
    if ! runuser -l agent -c "set -o pipefail; $3" >"$log" 2>&1 || [ ! -x "$2" ]; then
        echo "t3os: installing $1 failed:" >&2
        tail -n 40 "$log" >&2
        exit 1
    fi
    rm -f "$log"
}
install_missing "Claude Code" /home/agent/.local/bin/claude \
    'curl -fsSL --retry 5 https://downloads.claude.ai/claude-code-releases/bootstrap.sh | bash -s latest'
install_missing "T3 Code" /home/agent/.local/bin/t3 'curl -fsSL --retry 5 https://t3.codes/install.sh | sh'

# Playwright's Chromium is Google's build too, so it is also missing there. t3os's script installs
# what is missing; as in t3os, a failed download of this one stops nothing.
if [ ! -d /home/agent/.cache/ms-playwright ]; then
    runuser -l agent -c 'bash /usr/local/share/t3os/install-linux-user.sh' >/dev/null 2>&1 || true
fi

# Claude Code and Codex give themselves ids when they run, as desktop.sh, T3 Code and the update
# make them do. VMs would share them, so each makes its own.
rm -f /home/agent/.codex/installation_id /home/agent/.codex/*.sqlite*
runuser -u agent -- sh -c 'cd /home/agent && umask 077 && rm -rf .claude/backups &&
    jq "del(.userID, .machineID)" .claude.json > .claude.json.new && mv .claude.json.new .claude.json'

# VMs resume from what runs now, so the agent screens must be up (their socket's file can be from
# the last boot).
i=0
until runuser -u agent -- t3os-space list >/dev/null 2>&1; do
    i=$((i + 1))
    [ "$i" -le 240 ] || { echo "t3os: the agent screens did not start" >&2; exit 1; }
    sleep 1
done

# Its next update is at the next full hour, as if it had just run.
runuser -u agent -- sh -c 'd=/home/agent/.local/share/systemd/timers
    mkdir -p "$d" && touch "$d/stamp-t3os-update-agents.timer"'
agent_systemctl start t3os-update-agents.timer
