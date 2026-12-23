#!/bin/sh
# Agent-friendly defaults, applied (as root) whenever an image's snapshot is captured.
# Idempotent. Runs under macOS's bash 3.2.
set -eu
PATH=/usr/bin:/bin:/usr/sbin:/sbin
export PATH
home=/Users/agent

agent_defaults() { sudo -u agent -H defaults "$@"; }

# Never sleep, lock or show a screen saver: nobody is there to wake it.
systemsetup -setsleep Off >/dev/null 2>&1 || true
pmset -a sleep 0 displaysleep 0 disksleep 0 >/dev/null 2>&1 || true
sudo -u agent -H sysadminctl -screenLock off -password agent >/dev/null 2>&1 || true
agent_defaults -currentHost write com.apple.screensaver idleTime -int 0
agent_defaults write com.apple.screensaver idleTime -int 0

# No updates in the background: they take the CPU and restart the VM.
for key in AutomaticCheckEnabled AutomaticDownload AutomaticallyInstallMacOSUpdates \
    ConfigDataInstall CriticalUpdateInstall; do
    defaults write /Library/Preferences/com.apple.SoftwareUpdate "$key" -bool false
done
defaults write /Library/Preferences/com.apple.commerce AutoUpdate -bool false

# Setup Assistant asks about new features after a login unless it saw this very release.
for key in DidSeeAccessibility DidSeeActivationLock DidSeeAppStore DidSeeAppearance \
    DidSeeAppearanceSetup DidSeeApplePaySetup DidSeeAutoUpdatePrompt DidSeeCloudSetup \
    DidSeeExpressSettings DidSeeIntelligence DidSeeLockdownMode DidSeePrivacy DidSeeScreenTime \
    DidSeeSiriSetup DidSeeSoftwareUpdateSetup DidSeeSyncSetup DidSeeSyncSetup2 \
    DidSeeTermsOfAddress DidSeeTouchIDSetup DidSeeTrueToneSetup \
    DidSeeiCloudLoginForStorageServices SkipExpressSettingsUpdating SkipFirstLoginOptimization; do
    agent_defaults write com.apple.SetupAssistant "$key" -bool true
done
agent_defaults write com.apple.SetupAssistant LastSeenCloudProductVersion "$(sw_vers -productVersion)"
agent_defaults write com.apple.SetupAssistant LastSeenBuddyBuildVersion "$(sw_vers -buildVersion)"

# Windows from the last session would come back in every VM.
agent_defaults write com.apple.loginwindow TALLogoutSavesState -bool false
agent_defaults write NSGlobalDomain NSQuitAlwaysKeepsWindows -bool false
agent_defaults write com.apple.CrashReporter DialogType none
# File names as they are, for agents that read them off the screen.
agent_defaults write NSGlobalDomain AppleShowAllExtensions -bool true

# The index would be rebuilt in every VM, at the cost of its first minutes.
mdutil -a -i off >/dev/null 2>&1 || true

# cua-driver's browser tools drive Chromium-family browsers. Google's signature is what is
# pinned, by its developer team, since the download is always the current release.
chrome="/Applications/Google Chrome.app"
if [ ! -d "$chrome" ]; then
    tmp=$(mktemp -d /tmp/agentpc-chrome.XXXXXX)
    curl -fsSL --retry 3 -o "$tmp/chrome.dmg" \
        https://dl.google.com/chrome/mac/universal/stable/GGRO/googlechrome.dmg
    mkdir "$tmp/mnt"
    hdiutil attach -quiet -nobrowse -readonly -mountpoint "$tmp/mnt" "$tmp/chrome.dmg"
    # Without the Finder info on the image's files, which `codesign --strict` refuses.
    ditto --norsrc --noextattr "$tmp/mnt/Google Chrome.app" "$tmp/Google Chrome.app"
    hdiutil detach -quiet "$tmp/mnt" || hdiutil detach -quiet -force "$tmp/mnt"
    if ! codesign --verify --deep --strict \
        -R='anchor apple generic and certificate leaf[subject.OU] = "EQHXZ8M8AV"' \
        "$tmp/Google Chrome.app"; then
        echo "prepare: the Chrome download isn't signed by Google" >&2
        rm -rf "$tmp"
        exit 1
    fi
    ditto "$tmp/Google Chrome.app" "$chrome"
    rm -rf "$tmp"
fi
# With Spotlight off nothing else tells macOS of a copied app, and it can't be opened by its id.
sudo -u agent -H /System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister \
    -f "$chrome"
# No first-run pages, and no updater: VMs are throwaway.
support="$home/Library/Application Support/Google/Chrome"
sudo -u agent -H mkdir -p "$support"
[ -e "$support/First Run" ] || sudo -u agent -H touch "$support/First Run"
# Nor its What's New tab, which would cover the first page an agent opens: on macOS Chrome takes
# PromotionalTabsEnabled only from a device manager.
[ -e "$support/Local State" ] || echo '{"browser":{"last_whats_new_version":9999}}' |
    sudo -u agent -H tee "$support/Local State" >/dev/null
agent_defaults write com.google.Keystone.Agent checkInterval -int 0
for key in DefaultBrowserSettingEnabled MetricsReportingEnabled PromotionalTabsEnabled \
    PasswordManagerEnabled; do
    defaults write /Library/Preferences/com.google.Chrome "$key" -bool false
done

# loginwindow opens Setup Assistant at every login as long as this key is there, whatever its
# value. While Setup Assistant runs, the user's preferences daemon would write it back from
# memory, so the file is changed itself and the daemon ended (it comes back when needed).
login="$home/Library/Preferences/com.apple.loginwindow.plist"
if /usr/libexec/PlistBuddy -c 'Print :MiniBuddyLaunch' "$login" >/dev/null 2>&1; then
    agent_defaults delete com.apple.loginwindow MiniBuddyLaunch >/dev/null 2>&1 || true
    sudo -u agent -H /usr/libexec/PlistBuddy -c 'Delete :MiniBuddyLaunch' "$login" >/dev/null 2>&1 || true
    killall -u agent cfprefsd >/dev/null 2>&1 || true
fi
rm -f "$home/Library/Preferences/ByHost/com.apple.loginwindow."*.plist

# SSH takes agentpc's key only. Every VM's SSH port is reachable from the other VMs (at
# 10.0.2.2) and from other users of this Mac, and the shared agent/agent login would open it
# to them. sshd keeps the first value it reads, so 00- comes before Apple's own drop-in.
mkdir -p /etc/ssh/sshd_config.d
printf '%s\n' '# agentpc: key logins only' 'PasswordAuthentication no' 'KbdInteractiveAuthentication no' \
    > /etc/ssh/sshd_config.d/00-agentpc.conf
# macOS starts sshd per connection, so this holds from the next one.
sshd -t
