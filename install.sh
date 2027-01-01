#!/bin/sh
# agentpc installer: curl -fsSL https://agentpc.pawanpaudel.com.np/install.sh | sh
#
# Environment:
#   AGENTPC_VERSION      version to install, e.g. 0.1.0 (default: latest release)
#   AGENTPC_INSTALL_DIR  where the binary goes (default: $HOME/.local/bin)
#   AGENTPC_NO_MCP=1     skip registering the MCP server with installed agents
#
# Re-running upgrades in place.
set -eu

REPO="pawanpaudel93/agentpc"
INSTALL_DIR="${AGENTPC_INSTALL_DIR:-$HOME/.local/bin}"

say() { printf '\033[1m==>\033[0m %s\n' "$*"; }
warn() { printf '\033[33mwarning:\033[0m %s\n' "$*" >&2; }
die() {
  printf '\033[31merror:\033[0m %s\n' "$*" >&2
  exit 1
}
has() { command -v "$1" >/dev/null 2>&1; }

# --- platform --------------------------------------------------------------
OS=$(uname -s)
case "$OS" in
  Darwin)
    # A Rosetta shell reports x86_64 on Apple Silicon, so ask the kernel as well.
    if [ "$(uname -m)" != "arm64" ] && [ "$(sysctl -n hw.optional.arm64 2>/dev/null || echo 0)" != "1" ]; then
      die "agentpc needs an Apple Silicon Mac (M1 or later); this Mac is $(uname -m)."
    fi
    TARGET="aarch64-apple-darwin"
    ;;
  Linux)
    case "$(uname -m)" in
      x86_64 | amd64) ARCH=x86_64 ;;
      aarch64 | arm64) ARCH=aarch64 ;;
      *) die "agentpc needs an x86_64 or ARM64 computer; this one is $(uname -m)." ;;
    esac
    TARGET="$ARCH-unknown-linux-musl"
    ;;
  *) die "agentpc runs on macOS and Linux only (found $OS)." ;;
esac
has curl || die "curl is required."
if has shasum; then
  sha256() { shasum -a 256 "$1"; }
elif has sha256sum; then
  sha256() { sha256sum "$1"; }
else
  die "shasum or sha256sum is required."
fi
has tar || die "tar is required."

# --- version ---------------------------------------------------------------
if [ -n "${AGENTPC_VERSION:-}" ]; then
  VERSION="${AGENTPC_VERSION#v}"
else
  say "Looking up the latest release"
  TAG=$(curl -fsSL "https://api.github.com/repos/$REPO/releases/latest" 2>/dev/null |
    sed -n 's/.*"tag_name": *"\([^"]*\)".*/\1/p' | head -n 1) || TAG=""
  if [ -z "$TAG" ]; then
    # API rate-limited or unreachable: follow the releases/latest redirect instead.
    TAG=$(curl -fsSLI -o /dev/null -w '%{url_effective}' "https://github.com/$REPO/releases/latest" 2>/dev/null |
      sed -n 's#.*/releases/tag/##p') || TAG=""
  fi
  if [ -z "$TAG" ]; then
    die "no agentpc release is published yet (or GitHub is unreachable).
  Build from source instead:  cargo install --git https://github.com/$REPO
  Or, if you know a published version:  AGENTPC_VERSION=x.y.z curl ... | sh"
  fi
  VERSION="${TAG#v}"
fi

ASSET="agentpc-$VERSION-$TARGET.tar.gz"
URL="https://github.com/$REPO/releases/download/v$VERSION/$ASSET"

# --- download + verify -----------------------------------------------------
TMP=$(mktemp -d "${TMPDIR:-/tmp}/agentpc-install.XXXXXX")
NEW= # not one from the user's environment, which the trap would delete
trap 'rm -rf "$TMP" ${NEW:+"$NEW"}' EXIT
trap 'exit 130' INT TERM

say "Downloading agentpc $VERSION"
curl -fSL --retry 3 --progress-bar -o "$TMP/$ASSET" "$URL" ||
  die "download failed: $URL
  If that is a 404, agentpc $VERSION was not released for this computer ($TARGET)."
curl -fsSL --retry 3 -o "$TMP/$ASSET.sha256" "$URL.sha256" || die "download failed: $URL.sha256"

say "Verifying checksum"
EXPECTED=$(awk '{print $1; exit}' "$TMP/$ASSET.sha256")
ACTUAL=$(sha256 "$TMP/$ASSET" | awk '{print $1}')
[ -n "$EXPECTED" ] && [ "$EXPECTED" = "$ACTUAL" ] ||
  die "checksum mismatch for $ASSET (expected $EXPECTED, got $ACTUAL)."

# As root, tar would otherwise give the binary to the archive's owner.
tar --no-same-owner -xzf "$TMP/$ASSET" -C "$TMP"
SRC=$(find "$TMP" -type f -name agentpc -perm -u+x | head -n 1)
[ -n "$SRC" ] || die "the archive does not contain an agentpc binary."

# --- install ---------------------------------------------------------------
mkdir -p "$INSTALL_DIR"
# Copy then rename, so a running agentpc (e.g. an open MCP session) keeps its old inode.
# A temp name of its own, so two installers at once can't write into each other's copy.
NEW=$(mktemp "$INSTALL_DIR/.agentpc.XXXXXX")
cp "$SRC" "$NEW"
chmod 755 "$NEW"
mv -f "$NEW" "$INSTALL_DIR/agentpc"
BIN="$INSTALL_DIR/agentpc"
say "Installed $BIN"

# --- PATH ------------------------------------------------------------------
shell_rc() {
  default=zsh bashrc=.bash_profile
  # Terminals on Linux don't start login shells, so bash reads .bashrc there.
  [ "$OS" = Darwin ] || default=bash bashrc=.bashrc
  case "$(basename "${SHELL:-$default}")" in
    bash) echo "$HOME/$bashrc" ;;
    fish) echo "$HOME/.config/fish/config.fish" ;;
    zsh) echo "${ZDOTDIR:-$HOME}/.zshrc" ;;
    *) echo "$HOME/.profile" ;;
  esac
}

# add_line FILE LINE: append LINE unless FILE already has it.
add_line() {
  mkdir -p "$(dirname "$1")"
  touch "$1"
  grep -qxF "$2" "$1" || printf '\n%s\n' "$2" >>"$1"
}

RC=$(shell_rc)
case ":$PATH:" in
  *":$INSTALL_DIR:"*) ;;
  *)
    case "$RC" in
      *.fish) add_line "$RC" "fish_add_path \"$INSTALL_DIR\"" ;;
      *) add_line "$RC" "export PATH=\"$INSTALL_DIR:\$PATH\"" ;;
    esac
    say "Added $INSTALL_DIR to PATH in $RC (open a new terminal to pick it up)"
    PATH="$INSTALL_DIR:$PATH"
    ;;
esac

# --- QEMU ------------------------------------------------------------------
install_qemu_macos() {
  if ! has brew; then
    for b in /opt/homebrew/bin/brew /usr/local/bin/brew; do
      [ -x "$b" ] && eval "$("$b" shellenv)" && break
    done
  fi

  if has qemu-system-aarch64; then
    say "QEMU found: $(command -v qemu-system-aarch64)"
  else
    if ! has brew; then
      say "QEMU comes from Homebrew, which is not installed."
      say "Installing Homebrew with its official installer; it asks for your macOS password once."
      if [ -r /dev/tty ]; then
        /bin/bash -c "$(curl -fsSL https://raw.githubusercontent.com/Homebrew/install/HEAD/install.sh)" </dev/tty
      else
        /bin/bash -c "$(curl -fsSL https://raw.githubusercontent.com/Homebrew/install/HEAD/install.sh)"
      fi
      [ -x /opt/homebrew/bin/brew ] || die "Homebrew install did not finish; install it from https://brew.sh and re-run."
      eval "$(/opt/homebrew/bin/brew shellenv)"
      # shellcheck disable=SC2016 # expanded later by the user's shell
      case "$RC" in
        *.fish) add_line "$RC" '/opt/homebrew/bin/brew shellenv | source' ;;
        *) add_line "$RC" 'eval "$(/opt/homebrew/bin/brew shellenv)"' ;;
      esac
    fi
    say "Installing QEMU (brew install qemu)"
    brew install qemu
    has qemu-system-aarch64 || die "qemu-system-aarch64 is still missing after brew install qemu."
  fi
}

# On Linux, QEMU, its UEFI firmware, qemu-img and ssh are separate packages, and image builds
# unpack drivers with xz. doctor knows what is missing: firmware is somewhere else on each
# distribution.
missing_packages() {
  "$BIN" doctor 2>/dev/null | grep -Eq '^ *FAIL (qemu|ssh)' || ! has xz
}

install_qemu_linux() {
  if ! missing_packages; then
    say "QEMU found: $(command -v "qemu-system-$ARCH")"
    return
  fi
  if has apt-get; then
    case "$ARCH" in
      x86_64) set -- qemu-system-x86 ovmf ;;
      *) set -- qemu-system-arm qemu-efi-aarch64 ;;
    esac
    # QEMU only recommends its windows and audio, which agentpc doesn't use (300 MB and more), but
    # also the ROMs of its network card and installer display and disk formats, which it does.
    set -- apt-get install -y --no-install-recommends "$@" ipxe-qemu seabios qemu-block-extra qemu-utils \
      openssh-client xz-utils
  elif has dnf; then
    case "$ARCH" in
      x86_64) set -- qemu-system-x86 edk2-ovmf ;;
      *) set -- qemu-system-aarch64 edk2-aarch64 ;;
    esac
    set -- dnf install -y "$@" qemu-img openssh-clients xz
  elif has pacman; then
    case "$ARCH" in
      x86_64) set -- edk2-ovmf ;;
      *) set -- edk2-aarch64 ;;
    esac
    set -- pacman -S --needed --noconfirm qemu-full "$@" openssh xz
  elif has zypper; then
    case "$ARCH" in
      x86_64) set -- qemu-x86 qemu-ovmf-x86_64 ;;
      *) set -- qemu-arm qemu-uefi-aarch64 ;;
    esac
    set -- zypper --non-interactive install "$@" qemu-img openssh-clients xz
  else
    warn "install QEMU ($ARCH) with its UEFI firmware, qemu-img, the OpenSSH client and xz yourself."
    return
  fi
  if [ "$(id -u)" != 0 ]; then
    if ! has sudo; then
      warn "QEMU is missing; as root, run: $*"
      return
    fi
    set -- sudo "$@"
  fi
  say "Installing QEMU ($*)"
  # A fresh system may have no package lists yet. The package manager must not read this script
  # when it comes in through a pipe; sudo asks for the password on the terminal itself.
  if has apt-get; then
    if [ "$1" = sudo ]; then sudo apt-get update; else apt-get update; fi </dev/null ||
      warn "apt-get update failed; trying with the package lists already here."
  fi
  "$@" </dev/null && return
  warn "that failed; install the packages yourself, then run: agentpc doctor"
  if has pacman; then
    warn "if pacman didn't find them, bring the system up to date first: sudo pacman -Syu"
  elif has dnf && [ ! -e /etc/fedora-release ]; then
    warn "RHEL and its rebuilds (Rocky, Alma, CentOS) don't package the QEMU agentpc needs."
  fi
}

case "$OS" in
  Darwin) install_qemu_macos ;;
  *) install_qemu_linux ;;
esac

# --- MCP + doctor ----------------------------------------------------------
if [ "${AGENTPC_NO_MCP:-0}" != "1" ]; then
  say "Registering the agentpc MCP server with installed agents"
  "$BIN" mcp-install || warn "agentpc mcp-install failed; run it again later."
fi

say "Checking prerequisites (agentpc doctor)"
"$BIN" doctor || warn "agentpc doctor reported problems (see above)."

if [ "$TARGET" = x86_64-unknown-linux-musl ]; then
  FIRST="builds the Ubuntu image, ~5 min" ISO=7.7
  [ -e /dev/kvm ] || FIRST="builds the Ubuntu image, 3-25 min"
  ARCH_LINUX="Arch Linux (Chromium, pacman):"
else
  FIRST="downloads the Ubuntu image" ISO=7.3
  ARCH_LINUX="Arch Linux ARM (Chromium, pacman):"
fi
WINDOWS="~14 min"
if [ "$OS" != Darwin ] && [ ! -e /dev/kvm ]; then
  WINDOWS="1.5 hours or more without KVM"
  case "$VERSION" in
    0.1.* | 0.2.[012]) warn "agentpc $VERSION needs KVM (/dev/kvm), which this computer lacks: only newer versions run VMs here." ;;
  esac
fi

cat <<EOF

agentpc $VERSION is installed.

Next steps:
  agentpc create ubuntu        # first run $FIRST; then ~1 s per VM
  Then ask your agent, e.g. "open a terminal on ubuntu-1 and run uname -a".

  Windows (downloads the official ISO from Microsoft):
  agentpc image build windows   # once, $WINDOWS + $ISO GB download
EOF
[ "$OS" != Darwin ] || cat <<EOF
  macOS (downloads it from Apple):
  agentpc image build macos     # once, ~11 min + ~18 GB download
EOF
echo "  Other versions (ubuntu-22.04, ...): agentpc image build --help"
[ "$TARGET" = x86_64-unknown-linux-musl ] ||
  echo "  x86_64 Linux programs and amd64 containers: agentpc create ubuntu-x86apps (or arch-x86apps)"
cat <<EOF
  $ARCH_LINUX agentpc create arch

Remove it again with: agentpc uninstall
Docs: https://github.com/$REPO
EOF
