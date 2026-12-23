#!/bin/bash
# The first boot of a macOS image built on Linux, as root, before anyone logs in: makes the
# `agent` user, who logs in at boot, lets agentpc in over SSH and restarts. recovery.sh puts it on
# the disk. Runs under macOS's bash 3.2.
PATH=/usr/bin:/bin:/usr/sbin:/sbin
export PATH
here=/private/var/db/agentpc
home=/Users/agent

# loginwindow's note of the release a user last logged in to, as numbers. Without it the user
# counts as new and gets Setup Assistant. Nothing for a build of a form whose number isn't known.
stamps() { # version build
    local major minor patch darwin rest train
    IFS=. read -r major minor patch <<EOF
$1
EOF
    darwin=${2%%[A-Z]*}
    rest=${2#"$darwin"}
    train=${rest:0:1}
    rest=${rest:1}
    case "$darwin,$rest" in *[!0-9,]* | ,* | *,) return ;; esac
    [ "$((10#$rest))" -lt 2048 ] || return
    echo "$((major << 24 | ${minor:-0} << 16 | ${patch:-0} << 8))" \
        "$((darwin << 21 | ($(printf '%d' "'$train") - 65) << 16 | 10#$rest << 5))"
}

main() {
    set -x
    local n=0
    until dscl . -list /Users >/dev/null 2>&1; do
        n=$((n + 1))
        [ "$n" -lt 120 ] || return 1
        sleep 1
    done
    if ! dscl . -read /Users/agent >/dev/null 2>&1; then
        sysadminctl -addUser agent -fullName agent -password agent -home "$home" \
            -shell /bin/bash -admin
        dscl . -read /Users/agent >/dev/null || return 1
    fi
    createhomedir -c -u agent
    [ -d "$home" ] || return 1

    echo "agent ALL=(ALL) NOPASSWD: ALL" >/etc/sudoers.d/agent
    chmod 440 /etc/sudoers.d/agent
    mkdir -p "$home/.ssh"
    cp "$here/ssh.pub" "$home/.ssh/authorized_keys"
    chmod 700 "$home/.ssh"
    chmod 600 "$home/.ssh/authorized_keys"
    chown -R agent:staff "$home/.ssh"
    launchctl enable system/com.openssh.sshd

    # Log in at boot: the password `agent` under Apple's fixed key (macos::kcpassword).
    printf '\x1c\xee\x37\x4d\xa6\xbc\xdd\xea\xa3\xb9\x1f\x7d' >/etc/kcpassword
    chmod 600 /etc/kcpassword
    defaults write /Library/Preferences/com.apple.loginwindow autoLoginUser agent

    # The rest of Setup Assistant's notes come from prepare.sh, over SSH.
    local version build system number
    version=$(sw_vers -productVersion)
    build=$(sw_vers -buildVersion)
    read -r system number <<EOF
$(stamps "$version" "$build")
EOF
    if [ -n "$number" ]; then
        sudo -u agent -H defaults write loginwindow SystemVersionStampAsNumber -int "$system"
        sudo -u agent -H defaults write loginwindow SystemVersionStampAsString "$version"
        sudo -u agent -H defaults write loginwindow BuildVersionStampAsNumber -int "$number"
        sudo -u agent -H defaults write loginwindow BuildVersionStampAsString "$build"
    fi
    sudo -u agent -H defaults write com.apple.SetupAssistant LastSeenCloudProductVersion "$version"
    sudo -u agent -H defaults write com.apple.SetupAssistant LastSeenBuddyBuildVersion "$build"
    # QEMU's keyboard (product 1, vendor 1575) is an ANSI one; macOS would ask at login.
    defaults write /Library/Preferences/com.apple.keyboardtype keyboardtype \
        -dict-add 1-1575-0 -int 40
    touch /var/db/.AppleSetupDone
}

# Tests take only the functions.
[ -z "${AGENTPC_SOURCE:-}" ] || return 0
# After a failure this runs again at the next boot.
main || exit 1
rm -rf "$here" /Library/LaunchDaemons/com.agentpc.firstboot.plist
shutdown -r now
