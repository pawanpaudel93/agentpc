#!/bin/sh
# Tests for guests/helpers/, the shell helpers agentpc installs in Linux guests, run without a
# VM: stubs stand in for sudo, FEXBash, uname and dpkg (AGENTPC_REAL), and fake ELF headers
# for programs. HELPER_SH is the shell the helpers run under (default sh); CI runs it with
# dash (Ubuntu's /bin/sh) and bash (Arch's): HELPER_SH=dash dash scripts/test-guest-helpers.sh
set -u
sh_=${HELPER_SH:-sh}
cd "$(dirname "$0")/../guests/helpers" || exit 1
helpers=$PWD
t=$(mktemp -d)
trap 'rm -rf "$t"' EXIT
fails=0
check() { # name expected actual
    if [ "$2" = "$3" ]; then
        echo "ok    $1"
    else
        echo "FAIL  $1"
        echo "      want: $2"
        echo "      got:  $3"
        fails=$((fails + 1))
    fi
}

# --- stubs: each prints how it was called ---
mkdir -p "$t/real"
for c in sudo FEXBash; do
    printf '#!/bin/sh\nprintf "%%s|" %s "$@"; echo\n' "$c" > "$t/real/$c"
done
printf '#!/bin/sh\ncase "$*" in -m) echo aarch64 ;; -a) echo "Linux vm 6.8.0 aarch64 GNU/Linux" ;; *) echo "uname $*" ;; esac\n' \
    > "$t/real/uname"
cp "$t/real/uname" "$t/real/arch"
printf '#!/bin/sh\necho "real-dpkg $*"\n' > "$t/real/dpkg"
chmod 755 "$t/real"/*
export AGENTPC_REAL="$t/real"

# --- fexbash-sudo ---
sudo_() { "$sh_" "$helpers/fexbash-sudo" "$@"; }
x='FEXBash|-c|exec "$@"|fexbash'
check "sudo cmd" "sudo|/x/$x|id|" "$(sudo_ id | sed "s|$t/real|/x|g")"
check "sudo VAR=v cmd args" "sudo|V=1|/x/$x|bash|-s|--|a|" "$(sudo_ V=1 bash -s -- a | sed "s|$t/real|/x|g")"
check "sudo -u user cmd" "sudo|-u|agent|/x/$x|id|" "$(sudo_ -u agent id | sed "s|$t/real|/x|g")"
check "sudo -Eu user cmd (bundled)" "sudo|-Eu|agent|/x/$x|id|" "$(sudo_ -Eu agent id | sed "s|$t/real|/x|g")"
check "sudo -uagent cmd (attached)" "sudo|-uagent|/x/$x|id|" "$(sudo_ -uagent id | sed "s|$t/real|/x|g")"
check "sudo --user agent cmd" "sudo|--user|agent|/x/$x|id|" "$(sudo_ --user agent id | sed "s|$t/real|/x|g")"
check "sudo --user=agent cmd" "sudo|--user=agent|/x/$x|id|" "$(sudo_ --user=agent id | sed "s|$t/real|/x|g")"
check "sudo -E -- cmd" "sudo|-E|--|/x/$x|id|" "$(sudo_ -E -- id | sed "s|$t/real|/x|g")"
check "sudo -l passes through" "sudo|-l|" "$(sudo_ -l)"
check "sudo -v passes through" "sudo|-v|" "$(sudo_ -v)"
check "sudo -k alone passes through" "sudo|-k|" "$(sudo_ -k)"
check "sudo -k cmd still runs the command as x86" "sudo|-k|/x/$x|id|" "$(sudo_ -k id | sed "s|$t/real|/x|g")"
check "sudo -i opens an x86 bash" "sudo|-i|/x/FEXBash|" "$(sudo_ -i | sed "s|$t/real|/x|g")"
check "bare sudo is the real sudo's (no shell)" "sudo|" "$(sudo_)"
check "sudo -ki opens an x86 bash" "sudo|-ki|/x/FEXBash|" "$(sudo_ -ki | sed "s|$t/real|/x|g")"
check "sudo -s opens an x86 bash" "sudo|-s|/x/FEXBash|" "$(sudo_ -s | sed "s|$t/real|/x|g")"
check "sudo --login opens an x86 bash" "sudo|--login|/x/FEXBash|" "$(sudo_ --login | sed "s|$t/real|/x|g")"
check "sudo -E alone is the real sudo's" "sudo|-E|" "$(sudo_ -E)"
check "an argument with spaces survives" "sudo|/x/$x|sh|-c|echo a b|" "$(sudo_ sh -c 'echo a b' | sed "s|$t/real|/x|g")"

# --- maintscript-uname / maintscript-dpkg ---
mkdir -p "$t/bin"
cp "$helpers/maintscript-uname" "$t/bin/uname"
cp "$helpers/maintscript-uname" "$t/bin/arch"
cp "$helpers/maintscript-dpkg" "$t/bin/dpkg"
chmod 755 "$t/bin"/*
u() { "$sh_" "$t/bin/uname" "$@"; }
a() { "$sh_" "$t/bin/arch" "$@"; }
d() { "$sh_" "$t/bin/dpkg" "$@"; }
check "uname -m outside a maintainer script" aarch64 "$(u -m)"
check "uname -m in an amd64 maintainer script" x86_64 "$(DPKG_MAINTSCRIPT_ARCH=amd64 u -m)"
check "uname -a in an amd64 maintainer script" "Linux vm 6.8.0 x86_64 GNU/Linux" \
    "$(DPKG_MAINTSCRIPT_ARCH=amd64 u -a)"
check "uname -m in an i386 maintainer script" i686 "$(DPKG_MAINTSCRIPT_ARCH=i386 u -m)"
check "uname -m in an arm64 maintainer script" aarch64 "$(DPKG_MAINTSCRIPT_ARCH=arm64 u -m)"
printf '#!/bin/sh\nexit 7\n' > "$t/real/failing"; chmod 755 "$t/real/failing"
cp "$helpers/maintscript-uname" "$t/bin/failing"
DPKG_MAINTSCRIPT_ARCH=amd64 "$sh_" "$t/bin/failing" -m >/dev/null 2>&1
check "a failing command's status survives the wrapper" 7 "$?"
check "arch in an amd64 maintainer script" x86_64 "$(DPKG_MAINTSCRIPT_ARCH=amd64 a -m)"
check "dpkg --print-architecture outside" "real-dpkg --print-architecture" "$(d --print-architecture)"
check "dpkg --print-architecture in amd64" amd64 "$(DPKG_MAINTSCRIPT_ARCH=amd64 d --print-architecture)"
check "dpkg -l in amd64 is the real dpkg" "real-dpkg -l" "$(DPKG_MAINTSCRIPT_ARCH=amd64 d -l)"

# --- agentpc-fex (the systemd generator) ---
elf() { # path e_machine: a file with an ELF header for that machine (62 x86_64, 3 i386, 183 arm64)
    printf '\177ELF' > "$1"
    head -c 14 /dev/zero >> "$1"
    printf "$(printf '\\%03o\\%03o' "$(($2 % 256))" "$(($2 / 256))")" >> "$1"
    head -c 40 /dev/zero >> "$1"
    chmod 755 "$1"
}
elf "$t/x86prog" 62
elf "$t/i386prog" 3
elf "$t/armprog" 183
mkdir -p "$t/etc" "$t/run" "$t/lib" "$t/sp ace"
elf "$t/sp ace/prog" 62
export AGENTPC_UNIT_DIRS="$t/etc $t/run $t/lib"
unit() { # dir name body
    printf '[Service]\n%s\n' "$3" > "$1/$2"
}
hard='MemoryDenyWriteExecute=yes'
unit "$t/lib" x86.service "ExecStart=$t/x86prog --flag
$hard"
unit "$t/lib" i386.service "ExecStart=-@$t/i386prog
LockPersonality=yes"
unit "$t/lib" arm.service "ExecStart=$t/armprog
$hard"
unit "$t/lib" soft.service "ExecStart=$t/x86prog"
unit "$t/lib" quoted.service "ExecStart=\"$t/sp ace/prog\" arg
$hard"
# A native unit whose x86 ExecStart comes from a drop-in in /run.
unit "$t/lib" dropin.service "ExecStart=$t/armprog
$hard"
mkdir -p "$t/run/dropin.service.d"
printf '[Service]\nExecStart=\nExecStart=%s\n' "$t/x86prog" > "$t/run/dropin.service.d/10-x86.conf"
# An x86 unit a drop-in switches to a native program; the /etc copy hides the /lib one.
unit "$t/lib" back.service "ExecStart=$t/x86prog
$hard"
mkdir -p "$t/lib/back.service.d" "$t/etc/back.service.d"
printf '[Service]\nExecStart=%s\n' "$t/x86prog" > "$t/lib/back.service.d/50-x.conf"
printf '[Service]\nExecStart=\nExecStart=%s\n' "$t/armprog" > "$t/etc/back.service.d/50-x.conf"
# The /etc unit file overrides the /lib one.
unit "$t/lib" over.service "ExecStart=$t/armprog
$hard"
unit "$t/etc" over.service "ExecStart=$t/x86prog
$hard"
# A oneshot unit with two ExecStart=: an x86 one, then a native one; systemd runs both.
unit "$t/lib" multi.service "Type=oneshot
ExecStart=$t/x86prog
ExecStart=$t/armprog
$hard"
# A unit hardened only by a later-sorting drop-in of its own: ours must sort after it.
unit "$t/lib" late.service "ExecStart=$t/x86prog"
mkdir -p "$t/lib/late.service.d"
printf '[Service]\nMemoryDenyWriteExecute=yes\n' > "$t/lib/late.service.d/zzz-hardening.conf"
"$sh_" "$helpers/agentpc-fex" "$t/out"
# Hardening for many units at once: a prefix drop-in, a template drop-in, all services.
w=$t/wide; mkdir -p "$w/lib" "$w/etc"
unit "$w/lib" app-web.service "ExecStart=$t/x86prog"
unit "$w/lib" app-arm.service "ExecStart=$t/armprog"
unit "$w/lib" job@.service "ExecStart=$t/i386prog %i"
unit "$w/lib" plain.service "ExecStart=$t/x86prog"
mkdir -p "$w/etc/app-.service.d" "$w/etc/job@.service.d"
printf '[Service]\nLockPersonality=yes\n' > "$w/etc/app-.service.d/harden.conf"
printf '[Service]\nMemoryDenyWriteExecute=yes\n' > "$w/etc/job@.service.d/harden.conf"
AGENTPC_UNIT_DIRS="$w/etc $w/lib" "$sh_" "$helpers/agentpc-fex" "$w/out"
check "prefix and template drop-ins: their x86 units relaxed, others not" \
    "app-web.service.d job@.service.d " "$(cd "$w/out" 2>/dev/null && ls -d -- *.d | sort | tr '\n' ' ')"
mkdir -p "$w/etc/service.d"
printf '[Service]\nMemoryDenyWriteExecute=yes\n' > "$w/etc/service.d/harden.conf"
rm -rf "$w/out"
AGENTPC_UNIT_DIRS="$w/etc $w/lib" "$sh_" "$helpers/agentpc-fex" "$w/out"
check "an all-services drop-in: every x86 service relaxed" \
    "app-web.service.d job@.service.d plain.service.d " "$(cd "$w/out" 2>/dev/null && ls -d -- *.d | sort | tr '\n' ' ')"
got=$(cd "$t/out" 2>/dev/null && ls -d -- *.d | sort | tr '\n' ' ')
check "generator relaxes exactly the hardened x86 units" \
    "dropin.service.d i386.service.d late.service.d multi.service.d over.service.d quoted.service.d x86.service.d " "$got"
check "ours sorts after a unit's zzz-hardening.conf" "zzz-hardening~agentpc-fex.conf" "$(ls "$t/out/late.service.d")"
check "and after it in byte order" "zzz-hardening~agentpc-fex.conf" \
    "$(printf '%s\n' zzz-hardening.conf zzz-hardening~agentpc-fex.conf | LC_ALL=C sort | tail -n 1)"
check "generator drop-in content" "[Service] MemoryDenyWriteExecute=no LockPersonality=no" \
    "$(grep -v '^#' "$t/out/x86.service.d/zz-agentpc-fex.conf" | tr '\n' ' ' | sed 's/ $//')"
check "the drop-in sorts after the unit's own (hardening.conf, 50-x.conf)" zz-agentpc-fex.conf \
    "$(printf '%s\n' hardening.conf 50-x.conf zz-agentpc-fex.conf | sort | tail -1)"

# --- fex-unit (writes /etc/systemd/system/<unit>.d; here a scratch dir) ---
fu=$t/fexunit; mkdir -p "$fu/bin" "$fu/etc"
printf '#!/bin/sh\necho 0\n' > "$fu/bin/id"
# systemctl show -p DropInPaths prints the unit's drop-ins; daemon-reload does nothing.
printf '#!/bin/sh\n[ "$1" = show ] && cat "%s/dropins" 2>/dev/null; exit 0\n' "$fu" > "$fu/bin/systemctl"
chmod 755 "$fu/bin"/*
fexunit() { PATH="$fu/bin:$PATH" AGENTPC_SYSTEMD_DIR="$fu/etc" "$sh_" "$helpers/fex-unit" "$@" >/dev/null; }
: > "$fu/dropins"
fexunit demo
check "fex-unit with no other drop-ins writes zz-fex.conf" zz-fex.conf "$(ls "$fu/etc/demo.service.d")"
# A unit's own hardening drop-in whose name happens to end in fex.conf must still sort first.
printf '%s\n' /usr/lib/systemd/system/demo.service.d/zzz-fex.conf > "$fu/dropins"
fexunit demo
check "fex-unit sorts after a unit's zzz-fex.conf" "zzz-fex~fex.conf" "$(ls "$fu/etc/demo.service.d")"
# Its own earlier drop-in doesn't count, and a rerun replaces it rather than adding another.
printf '%s\n' "$fu/etc/demo.service.d/zz-fex.conf" > "$fu/dropins"
fexunit demo
check "fex-unit ignores only its own names" zz-fex.conf "$(ls "$fu/etc/demo.service.d")"
fexunit demo --undo
check "fex-unit --undo removes its drop-in" "" "$(ls "$fu/etc" 2>/dev/null)"

# --- agentpc-host-network ---
g=$t/guest
mkdir -p "$g/etc/ssl/certs" "$g/etc/sudoers.d" "$g/etc/apt/apt.conf.d" "$t/net"
# It can't read one with BAD in it.
printf '#!/bin/sh\nfor f; do :; done\n! grep -q BAD "$f" || exit 1\necho 1234abcd\n' > "$t/net/openssl"
printf '#!/bin/sh\necho "$*" >> "%s/updates"\n' "$t" > "$t/net/update-ca-certificates"
chmod 755 "$t/net"/*
printf 'PATH="/usr/bin"' > "$g/etc/environment"
echo vm7 > "$g/etc/hostname"
echo '# bashrc' > "$g/etc/bash.bashrc"
echo stock > "$g/etc/ssl/certs/ca-certificates.crt"
: > "$g/etc/ssl/certs/1234abcd.0"
network() { AGENTPC_ROOT=$g PATH="$t/net:$PATH" "$sh_" "$helpers/agentpc-host-network" "$(printf "$1" | base64 | tr -d '\n')"; }
cert='-----BEGIN CERTIFICATE-----\nQUJD\nREVG\n-----END CERTIFICATE-----\n'
files() { (cd "$g" && find . -type f -o -type l | sort | tr '\n' ' '); }
before=$(files)
bad='-----BEGIN CERTIFICATE-----\nBAD0\n-----END CERTIFICATE-----\n'
network "https_proxy=http://10.0.2.2:3128\nno_proxy=localhost,.corp,a.test,10.0.0.0/8\n$bad$cert" 2>/dev/null
check "logins get the proxy and the certificates" \
    'PATH="/usr/bin"|https_proxy=http://10.0.2.2:3128|HTTPS_PROXY=http://10.0.2.2:3128|no_proxy=localhost,.corp,a.test,10.0.0.0/8,vm7|NO_PROXY=localhost,.corp,a.test,10.0.0.0/8,vm7|SSL_CERT_FILE=/etc/ssl/certs/ca-certificates.crt|REQUESTS_CA_BUNDLE=/etc/ssl/certs/ca-certificates.crt|NODE_EXTRA_CA_CERTS=/etc/ssl/certs/ca-certificates.crt|' \
    "$(grep -v '^#' "$g/etc/environment" | tr '\n' '|')"
check "sudo keeps them" \
    'Defaults env_keep += "https_proxy HTTPS_PROXY no_proxy NO_PROXY SSL_CERT_FILE REQUESTS_CA_BUNDLE NODE_EXTRA_CA_CERTS "' \
    "$(cat "$g/etc/sudoers.d/agentpc-host-network")"
check "apt gets the proxy" 'Acquire::https::Proxy "http://10.0.2.2:3128";' "$(cat "$g/etc/apt/apt.conf.d/95agentpc-host-network")"
check "the browser gets both" \
    '{"CACertificates": ["QUJDREVG"], "ProxySettings": {"ProxyMode": "fixed_servers", "ProxyServer": "https=http://10.0.2.2:3128", "ProxyBypassList": "localhost,corp,.corp,a.test,.a.test,10.0.0.0/8"}}' \
    "$(cat "$g/etc/opt/chrome/policies/managed/agentpc-host-network.json")"
check "the certificate joins the trusted ones" "stock 2" \
    "$(head -n 1 "$g/etc/ssl/certs/ca-certificates.crt") $(grep -c 'CERTIFICATE' "$g/etc/ssl/certs/ca-certificates.crt")"
check "and is found by its hash, beside another with the same" "agentpc-host-2.pem" "$(readlink "$g/etc/ssl/certs/1234abcd.1")"
once=$(files; cat "$g/etc/environment")
network "https_proxy=http://10.0.2.2:3128\nno_proxy=localhost,.corp,a.test,10.0.0.0/8\n$bad$cert"
check "the same settings again change nothing" "$once" "$(files; cat "$g/etc/environment")"
network "http_proxy=http://10.0.2.2:1\nhttps_proxy=http://10.0.2.2:2\n"
echo 'HTTPS_PROXY=http://mine:1' >> "$g/etc/environment"
echo 'Acquire { http { Proxy "http://mine:1"; }; };' > "$g/etc/apt/apt.conf.d/80proxy"
# The same settings as before: only the user's have changed.
network "http_proxy=http://10.0.2.2:1\nhttps_proxy=http://10.0.2.2:2\n"
check "a proxy the user set stays" "HTTPS_PROXY=http://mine:1|http_proxy=http://10.0.2.2:1|HTTP_PROXY=http://10.0.2.2:1|" \
    "$(grep -i 'https*_proxy=' "$g/etc/environment" | tr '\n' '|')"
check "also apt's" 80proxy "$(ls "$g/etc/apt/apt.conf.d")"
printf 'http_proxy=mine\nno_proxy=mine\n' >> "$g/etc/environment"
network "http_proxy=http://10.0.2.2:1\nhttps_proxy=http://10.0.2.2:2\n"
check "sudo gets no empty list" "" "$(cat "$g/etc/sudoers.d/agentpc-host-network" 2>/dev/null)"
sed -i.old '/mine/d' "$g/etc/environment" && rm "$g/etc/environment.old"
rm "$g/etc/apt/apt.conf.d/80proxy"
network "http_proxy=http://10.0.2.2:1\nhttps_proxy=http://10.0.2.2:2\n"
check "and once it is gone the computer's is back" "https_proxy=http://10.0.2.2:2" "$(grep '^https_proxy=' "$g/etc/environment")"
echo untouched > "$g/etc/agentpc-host-network.env"
network "http_proxy=http://10.0.2.2:1\nhttps_proxy=http://10.0.2.2:2\n"
check "nothing is done without a change" untouched "$(cat "$g/etc/agentpc-host-network.env")"
network "http_proxy=http://a:p&<x@10.0.2.2:1\nhttps_proxy=socks5h://10.0.2.2:9999\n"
check "new settings replace the old ones" "https_proxy=socks5h://10.0.2.2:9999" "$(grep '^https_proxy' "$g/etc/environment")"
check "a shell reads them as they are" "http://a:p&<x@10.0.2.2:1" "$("$sh_" -c '. "$1"; echo "$http_proxy"' x "$g/etc/agentpc-host-network.env")"
check "so does a login shell" "set -a; . /etc/agentpc-host-network.env; set +a" "$(cat "$g/etc/profile.d/agentpc-host-network.sh")"
check "the browser gets what it can use, by its name" '"ProxyServer": "https=socks5://10.0.2.2:9999"' \
    "$(grep -o '"ProxyServer": "[^"]*"' "$g/etc/opt/chrome/policies/managed/agentpc-host-network.json")"
check "certificates no longer given are dropped" "--fresh" "$(cat "$t/updates")"
rm -f "$g/etc/ssl/certs/agentpc-host-2.pem" "$g/etc/ssl/certs/1234abcd.1" # update-ca-certificates does
network ""
check "no settings leave nothing behind" "$before" "$(files)"
check "nor in the environment" 'PATH="/usr/bin"' "$(cat "$g/etc/environment")"
check "nor in bash's setup" '# bashrc' "$(cat "$g/etc/bash.bashrc")"
# A computer that stops while they are taken back.
network "https_proxy=http://10.0.2.2:1\n$cert"
mv "$t/net/update-ca-certificates" "$t/net/works"
printf '#!/bin/sh\nexit 1\n' > "$t/net/update-ca-certificates"
chmod 755 "$t/net/update-ca-certificates"
network "" 2>/dev/null
mv "$t/net/works" "$t/net/update-ca-certificates"
: > "$t/updates"
[ ! -e "$g/etc/agentpc-host-network" ] || network ""
check "what was cut short is done at the next start" "--fresh" "$(cat "$t/updates")"
check "and then over" "" "$(ls "$g/etc/agentpc-host-network" 2>/dev/null)"

echo
if [ "$fails" -gt 0 ]; then
    echo "$fails failed"
    exit 1
fi
echo "all passed"
