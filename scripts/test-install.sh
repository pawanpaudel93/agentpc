#!/bin/sh
# install.sh against stubs: which release it takes, what it installs, and what it runs on each
# system. Nothing is downloaded or installed, and the home directory is a temporary one.
#
#   scripts/test-install.sh [BINARY]
#
# With BINARY (this computer's release build), its archive holds that instead of a stub, so the
# real `mcp-install` and `doctor` run too.
set -eu
cd "$(dirname "$0")/.."
BINARY=${1:-}
T=$(mktemp -d "${TMPDIR:-/tmp}/agentpc-test-install.XXXXXX")
trap 'rm -rf "$T"' EXIT
n=0 C=$T
fail() {
  echo "FAIL $*" >&2
  [ ! -f "$C/out" ] || sed 's/^/    /' "$C/out" >&2
  exit 1
}

# What install.sh may use from the real system; everything else is a stub or missing.
mkdir "$T/base"
for tool in awk basename cat chmod cp dirname find grep gzip head mkdir mktemp mv rm sed sh tar touch; do
  ln -s "$(command -v "$tool")" "$T/base/$tool"
done
sum=$(command -v sha256sum || command -v shasum)
ln -s "$sum" "$T/base/$(basename "$sum")"

stub() { # stub NAME: a script from stdin
  { echo '#!/bin/sh'; cat; } >"$BIN/$1"
  chmod +x "$BIN/$1"
}

# setup SYSTEM MACHINE: a computer without QEMU, and a release for it.
setup() {
  n=$((n + 1))
  C="$T/$n"
  BIN="$C/bin"
  mkdir "$C" "$BIN" "$C/home" "$C/release"
  : >"$C/log"
  stub uname <<EOF
case "\$1" in -s) echo $1 ;; *) echo $2 ;; esac
EOF
  # The last argument is the URL and the one after -o the file.
  stub curl <<EOF
while [ \$# -gt 1 ]; do [ "\$1" != -o ] || out=\$2; shift; done
cp "$C/release/\${1##*/}" "\$out"
EOF
  stub id <<'EOF'
echo 1000
EOF
  stub sudo <<EOF
echo "sudo \$*" >>"$C/log"
"\$@"
EOF
}

release() { # release TARGET
  name="agentpc-9.9.9-$1"
  mkdir "$C/release/$name"
  if [ -n "$BINARY" ]; then
    cp "$BINARY" "$C/release/$name/agentpc"
  else
    # Its doctor is satisfied once a package manager has run.
    cat >"$C/release/$name/agentpc" <<EOF
#!/bin/sh
echo "agentpc \$*" >>"$C/log"
[ "\$1" != doctor ] || [ -f "$C/home/packages" ] || { echo "  FAIL qemu — install it"; exit 1; }
EOF
    chmod +x "$C/release/$name/agentpc"
  fi
  tar -C "$C/release" -czf "$C/release/$name.tar.gz" "$name"
  (cd "$C/release" && if command -v sha256sum >/dev/null; then sha256sum "$name.tar.gz"; else
    shasum -a 256 "$name.tar.gz"
  fi >"$name.tar.gz.sha256")
}

manager() { # manager NAME: a package manager that records its command
  stub "$1" <<EOF
echo "$1 \$*" >>"$C/log"
touch "$C/home/packages"
EOF
}

install() {
  env -i HOME="$C/home" SHELL="${TEST_SHELL:-/bin/bash}" TMPDIR="$C" AGENTPC_VERSION=9.9.9 \
    NEW="${NEW-}" PATH="$BIN:$T/base" sh <install.sh >"$C/out" 2>&1
}
ran() { grep -qxF "$1" "$C/log" || { cat "$C/log" >&2; fail "did not run: $1"; }; }
installed() { [ -x "$C/home/.local/bin/agentpc" ] || fail "$1: no binary"; }

if [ -n "$BINARY" ]; then
  setup Linux "$(uname -m)"
  release "$(uname -m)-unknown-linux-musl"
  install || fail "the real binary"
  installed "the real binary"
  grep -q 'Other MCP clients' "$C/out" || fail "mcp-install did not run"
  grep -Eq '(ok  |FAIL|warn) KVM' "$C/out" || fail "doctor did not run"
  echo "ok   the release binary"
  exit
fi

# One line per package manager and processor: its commands must name these packages.
while read -r pm machine first packages; do
  setup Linux "$machine"
  case "$machine" in arm64) target=aarch64 ;; *) target=$machine ;; esac
  release "$target-unknown-linux-musl"
  manager "$pm"
  install || fail "$pm $machine"
  installed "$pm $machine"
  ran "agentpc mcp-install"
  line=$(grep "^sudo $pm.* $first " "$C/log") || fail "$pm $machine: $(cat "$C/log")"
  for p in $packages; do
    case " $line " in *" $p "*) ;; *) fail "$pm $machine: no $p in: $line" ;; esac
  done
  grep -qF "$C/home/.local/bin" "$C/home/.bashrc" || fail "$pm $machine: PATH"
  echo "ok   $pm on $machine"
done <<'EOF'
apt-get x86_64 install --no-install-recommends qemu-system-x86 ovmf ipxe-qemu seabios qemu-block-extra qemu-utils openssh-client xz-utils
apt-get aarch64 install --no-install-recommends qemu-system-arm qemu-efi-aarch64 ipxe-qemu seabios qemu-block-extra qemu-utils openssh-client xz-utils
dnf x86_64 install qemu-system-x86 edk2-ovmf qemu-img openssh-clients xz
dnf arm64 install qemu-system-aarch64 edk2-aarch64 qemu-img openssh-clients xz
pacman x86_64 -S qemu-full edk2-ovmf openssh xz
pacman aarch64 -S qemu-full edk2-aarch64 openssh xz
zypper x86_64 install qemu-x86 qemu-ovmf-x86_64 qemu-img openssh-clients xz
zypper aarch64 install qemu-arm qemu-uefi-aarch64 qemu-img openssh-clients xz
EOF

setup Linux x86_64
release x86_64-unknown-linux-musl
manager apt-get
stub xz </dev/null
touch "$C/home/packages"
install || fail "nothing missing"
! grep -q '^sudo\|^apt-get' "$C/log" || fail "installed packages that were there"
echo "ok   nothing to install"

setup Linux x86_64
release x86_64-unknown-linux-musl
install || fail "no package manager"
grep -q 'install QEMU (x86_64)' "$C/out" || fail "no package manager: no advice"
rm "$BIN/sudo"
manager apt-get
install || fail "no sudo"
grep -q 'as root, run: apt-get install' "$C/out" || fail "no sudo: no advice"
echo "ok   packages left to the user"

# What the user's environment calls NEW isn't the installer's to delete.
setup Linux x86_64
mkdir "$C/home/mine"
! NEW=$C/home/mine install || fail "installed without a release"
[ -d "$C/home/mine" ] || fail "deleted what \$NEW named"
echo "ok   a failed download"

# Ctrl-C while sudo asks for the password ends the installer.
setup Linux x86_64
release x86_64-unknown-linux-musl
manager apt-get
stub sudo <<'EOF'
kill -INT $PPID
exit 1
EOF
! install || fail "went on after Ctrl-C"
! grep -q mcp-install "$C/log" || fail "Ctrl-C: registered the MCP server"
echo "ok   Ctrl-C"

setup Darwin arm64
release aarch64-apple-darwin
stub qemu-system-aarch64 </dev/null
manager apt-get
TEST_SHELL=/bin/bash install || fail "a Mac"
installed "a Mac"
! grep -q 'apt-get' "$C/log" || fail "a Mac: package manager"
grep -qF .local/bin "$C/home/.bash_profile" || fail "a Mac: PATH"
grep -q 'agentpc image build macos' "$C/out" || fail "a Mac: next steps"
echo "ok   a Mac"

setup Linux riscv64
! install || fail "riscv64 was accepted"
grep -q 'x86_64 or ARM64' "$C/out" || fail "riscv64: message"
setup FreeBSD amd64
! install || fail "FreeBSD was accepted"
setup Linux x86_64
release x86_64-unknown-linux-musl
echo "0000  x" >"$C/release/agentpc-9.9.9-x86_64-unknown-linux-musl.tar.gz.sha256"
! install || fail "a wrong checksum was accepted"
grep -q 'checksum mismatch' "$C/out" || fail "wrong checksum: message"
[ ! -e "$C/home/.local" ] || fail "wrong checksum: installed anyway"
echo "ok   refusals"
