#!/bin/bash
# Runs in macOS Recovery while a Linux computer builds a macOS image (src/macos_x86.rs), from the
# setup disk it is on. Twice: to install macOS, and once that is done to give the new system
# its first-boot setup and boot loader. Recovery has few tools, so this sticks to bash and
# diskutil. The host reads `started`, `log` and `result` from the disk.
media=${0%/*}
# The host types the command again when it saw no `started`.
mkdir "${AGENTPC_LOCK:-/tmp/agentpc}" 2>/dev/null || exit 0
exec >"$media/log" 2>&1
echo yes >"$media/started"
sync

finish() {
    echo "$1" >"$media/result"
    sync
    sleep 2
    shutdown -h now
    halt
    exit
}

# field <disk> <name>: a value `diskutil info` prints.
field() {
    local line
    diskutil info "$1" | while IFS= read -r line; do
        case $line in
            *"$2:"*)
                line=${line#*"$2:"}
                echo "${line#"${line%%[![:space:]]*}"}"
                break
                ;;
        esac
    done
}

# The disk to install on, by its exact size: nothing else here is this big.
target_disk() {
    local i
    for i in 0 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20; do
        case $(field "disk$i" "Disk Size") in
            *"($1 Bytes)"*)
                echo "disk$i"
                return
                ;;
        esac
    done
    return 1
}

data_volume() {
    local line
    diskutil apfs list | while IFS= read -r line; do
        case $line in
            *"APFS Volume Disk (Role):"*"(Data)"*)
                line=${line#*"(Role):"}
                line=${line%"(Data)"*}
                echo "${line//[[:space:]]/}"
                break
                ;;
        esac
    done
}

# `slow`: how many times longer than usual to wait.
read -r stage size slow <"$media/stage"
disk=$(target_disk "$size") || finish "failed: no disk of $size bytes"
echo "$stage on $disk"

case $stage in
    install)
        diskutil eraseDisk APFS "Macintosh HD" GPT "$disk" || finish "failed: could not erase $disk"
        for tool in "${AGENTPC_ROOT:-}"/Install\ macOS*.app/Contents/Resources/startosinstall; do
            [ -x "$tool" ] || finish "failed: Recovery has no macOS installer"
            # It restarts the VM when macOS is downloaded and ready to install.
            "$tool" --agreetolicense --volume "/Volumes/Macintosh HD" ||
                finish "failed: the macOS installer stopped ($?)"
            sleep "${AGENTPC_RESTART_LIMIT:-$((900 * ${slow:-1}))}"
            finish "failed: the macOS installer did not restart the VM"
        done
        ;;
    configure)
        data=$(data_volume)
        [ -n "$data" ] || finish "incomplete: no Data volume"
        diskutil mount "$data"
        diskutil enableOwnership "$data"
        root=$(field "$data" "Mount Point")
        [ -d "$root/private/var/db/dslocal/nodes/Default/users" ] ||
            finish "incomplete: no user database"
        setup=$root/private/var/db/agentpc
        daemon=$root/Library/LaunchDaemons/com.agentpc.firstboot.plist
        if ! { mkdir -p "$setup" "$root/Library/LaunchDaemons" &&
            cp "$media/firstboot.sh" "$media/ssh.pub" "$setup/" &&
            cp "$media/firstboot.plist" "$daemon" &&
            chown -R root:wheel "$setup" "$daemon" &&
            chmod 755 "$setup" "$setup/firstboot.sh" &&
            chmod 644 "$setup/ssh.pub" "$daemon" &&
            : >"$root/private/var/db/.AppleSetupDone"; }; then
            finish "failed: could not write the first-boot setup"
        fi
        # The boot loader moves to the disk's own EFI partition, so VMs need no other disk.
        diskutil mount "${disk}s1" || finish "failed: could not mount the EFI partition"
        esp=$(field "${disk}s1" "Mount Point")
        if ! { mkdir -p "$esp/EFI" &&
            cp -R "$media/EFI/BOOT" "$media/EFI/OC" "$esp/EFI/" &&
            cp "$media/final.plist" "$esp/EFI/OC/config.plist"; }; then
            finish "failed: could not install the boot loader"
        fi
        sync
        diskutil unmount "${disk}s1"
        diskutil unmount "$data"
        finish ok
        ;;
esac
finish "failed: unknown stage $stage"
