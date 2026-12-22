#!/bin/sh
# Finish a macOS image, once per build, as root: the desktop driver (cua-driver) in the
# logged-in desktop, with the privacy grants that a person would otherwise click through.
# Needs System Integrity Protection off (the build turns it off in Recovery first): macOS
# keeps those grants in a database only it may write. Runs under macOS's bash 3.2.
set -eu
PATH=/usr/bin:/bin:/usr/sbin:/sbin
export PATH

die() {
    echo "setup: $*" >&2
    exit 1
}

# This edits security settings, so only ever in a virtual Mac.
[ "$(sysctl -n kern.hv_vmm_present)" = 1 ] || die "not a virtual Mac"
# On an Intel guest the boot loader turns it off, which csrutil can call a custom configuration.
case $(csrutil status) in
    *"status: disabled"* | *"Filesystem Protections: disabled"*) ;;
    *) die "System Integrity Protection is still on" ;;
esac

# --- cua-driver ---------------------------------------------------------------------------
version=0.30.3
case $(uname -m) in
    arm64)
        arch=arm64
        sha256=48bb0dc46477455691a75ecea442ea2b9fb6b65151c93b8aad7ce194b64a8818
        ;;
    x86_64)
        arch=x86_64
        sha256=ba2cd2959b79e38bc929cbfffb5858abc5dac0e621abc43f7bdfbe329fba2c93
        ;;
    *) die "no cua-driver for $(uname -m)" ;;
esac
name=cua-driver-rs-$version-darwin-$arch
app=/Applications/CuaDriver.app
tmp=$(mktemp -d /tmp/agentpc-setup.XXXXXX)
trap 'rm -rf "$tmp"' EXIT
curl -fsSL --retry 3 -o "$tmp/driver.tar.gz" \
    "https://github.com/trycua/cua/releases/download/cua-driver-rs-v$version/$name.tar.gz"
echo "$sha256  $tmp/driver.tar.gz" | shasum -a 256 -c - >/dev/null || die "cua-driver checksum mismatch"
tar -xzf "$tmp/driver.tar.gz" -C "$tmp"
rm -rf "$app"
ditto "$tmp/$name/CuaDriver.app" "$app"
chown -R root:wheel "$app"
codesign --verify --deep --strict "$app" || die "cua-driver's signature is broken"
client=$(/usr/libexec/PlistBuddy -c 'Print :CFBundleIdentifier' "$app/Contents/Info.plist")
driver=$app/Contents/MacOS/cua-driver
mkdir -p /usr/local/bin
ln -sf "$driver" /usr/local/bin/cua-driver
sudo -u agent -H "$driver" telemetry disable >/dev/null || true

# --- Privacy grants -----------------------------------------------------------------------
# Accessibility and screen recording for the driver, bound to its signature. The method is
# trycua's seed-tcc-guest.sh (MIT). `timeout` waits for tccd, which writes there too.
codesign -d -r- "$app" 2>/dev/null | sed -n 's/^\(# \)\{0,1\}designated => //p' > "$tmp/requirement"
[ -s "$tmp/requirement" ] || die "cua-driver has no signing requirement"
csreq -r "$tmp/requirement" -b "$tmp/csreq"
csreq=$(od -An -tx1 -v "$tmp/csreq" | tr -d ' \n')
# SSH sessions too, so that `osascript` and `screencapture` work in run_command, and with Full
# Disk Access: without it they can't read Downloads, Desktop and Documents, and nobody is asked.
ssh=/usr/libexec/sshd-keygen-wrapper
db="/Library/Application Support/com.apple.TCC/TCC.db"
grant() { # service client type csreq
    printf "%s" "('$1','$2',$3,2,2,1,$4,0,0,'UNUSED',NULL,strftime('%s','now'))"
}
sqlite3 -cmd '.timeout 30000' "$db" "BEGIN IMMEDIATE;
INSERT OR REPLACE INTO access(service,client,client_type,auth_value,auth_reason,auth_version,
  csreq,flags,indirect_object_identifier_type,indirect_object_identifier,
  indirect_object_code_identity,last_modified) VALUES
$(grant kTCCServiceAccessibility "$client" 0 "X'$csreq'"),
$(grant kTCCServiceScreenCapture "$client" 0 "X'$csreq'"),
$(grant kTCCServicePostEvent "$client" 0 "X'$csreq'"),
$(grant kTCCServiceAccessibility "$ssh" 1 NULL),
$(grant kTCCServiceScreenCapture "$ssh" 1 NULL),
$(grant kTCCServicePostEvent "$ssh" 1 NULL),
$(grant kTCCServiceSystemPolicyAllFiles "$ssh" 1 NULL);
COMMIT;"
rows=$(sqlite3 -cmd '.timeout 30000' "$db" "SELECT count(*) FROM access WHERE auth_value=2 AND
  client='$client' AND service IN ('kTCCServiceAccessibility','kTCCServiceScreenCapture');")
[ "$rows" = 2 ] || die "macOS did not keep the driver's privacy grants"
killall tccd 2>/dev/null || true

# macOS 15 and newer ask again, now and then, about every app that records the screen.
# Dates far ahead put that off for good.
agent_do() { sudo -u agent -H "$@"; }
approvals="/Users/agent/Library/Group Containers/group.com.apple.replayd"
agent_do mkdir -p "$approvals"
later=3024-01-01T00:00:00Z
{
    printf '%s\n' '<?xml version="1.0" encoding="UTF-8"?>' '<plist version="1.0"><dict>'
    printf '%s\n' "<key>$client</key><dict>" \
        '<key>kScreenCaptureAlertableUsageCount</key><integer>0</integer>' \
        "<key>kScreenCaptureApprovalLastAlerted</key><date>$later</date>" \
        "<key>kScreenCaptureApprovalLastUsed</key><date>$later</date>" \
        "<key>kScreenCapturePrivacyHintDate</key><date>$later</date>" \
        '<key>kScreenCapturePrivacyHintPolicy</key><integer>2592000</integer></dict></dict></plist>'
} > "$tmp/approvals.plist"
plutil -convert binary1 "$tmp/approvals.plist"
install -o agent -g staff -m 644 "$tmp/approvals.plist" "$approvals/ScreenCaptureApprovals.plist"

# --- Local network ------------------------------------------------------------------------
# The Mac (10.0.2.2) is on the VM's own network, which macOS 15 and newer keep apps such as
# Chrome from until someone clicks Allow. Apple's setting (TN3179, macOS 15.5) opens it to all;
# it counts from the next boot, and the build restarts after this script.
defaults write com.apple.network.local-network AllowedEthernetLocalNetworkAddresses \
    -array 10.0.2.0/24

# --- The driver's daemon ------------------------------------------------------------------
# In the desktop session, where it can see the screen; `cua-driver mcp` over SSH talks to it.
plist=/Library/LaunchAgents/com.agentpc.cua-driver.plist
cat > "$plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key><string>com.agentpc.cua-driver</string>
    <key>ProgramArguments</key>
    <array>
        <string>$driver</string>
        <string>serve</string>
        <string>--no-permissions-gate</string>
    </array>
    <key>EnvironmentVariables</key>
    <dict><key>CUA_DRIVER_RS_TELEMETRY_ENABLED</key><string>0</string></dict>
    <key>LimitLoadToSessionType</key><string>Aqua</string>
    <key>RunAtLoad</key><true/>
    <key>KeepAlive</key><true/>
</dict>
</plist>
EOF
chown root:wheel "$plist"
chmod 644 "$plist"
plutil -lint "$plist" >/dev/null

# What `agentpc` waits for, with the daemon, before it calls a VM ready.
touch /var/db/agentpc-ready
