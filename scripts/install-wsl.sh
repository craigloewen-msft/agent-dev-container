#!/usr/bin/env bash
# Installs agent-dev-container for use inside a WSL distro.
#
#   curl -fsSL https://raw.githubusercontent.com/craigloewen-msft/agent-dev-container/main/scripts/install-wsl.sh | bash
#   bash scripts/install-wsl.sh            # from a clone
#
# agent-dev-container.exe stays a Windows program; this installs, in this distro:
#   - WSLc-remote (`wslc`, plus the patched `wslc-remote-unfsd` NFS server it needs) from this repo's
#     third_party/wslc-remote, at the same ref, to share this distro's folders with containers;
#   - the `agent-dev-container` launcher, which runs agent-dev-container.exe through interop.
# Then it checks that containers can reach this distro (`wslc _check`).
#
# Options (or environment variables):
#   --ref REF      git ref to install from     (AGENT_DEV_CONTAINER_REF, default main)
#   --dir DIR      install directory           (AGENT_DEV_CONTAINER_INSTALL_DIR, default ~/.local/bin)
#   --skip-deps    don't build unfsd           (AGENT_DEV_CONTAINER_SKIP_DEPS=1)
#
# agent-dev-container.exe is found at $AGENT_DEV_CONTAINER_EXE, else on the Windows PATH,
# else in %LOCALAPPDATA%\Programs\agent-dev-container (install.ps1) or %USERPROFILE%\.cargo\bin.
set -euo pipefail

REPO_SLUG="${AGENT_DEV_CONTAINER_REPO:-craigloewen-msft/agent-dev-container}"
REF="${AGENT_DEV_CONTAINER_REF:-main}"
INSTALL_DIR="${AGENT_DEV_CONTAINER_INSTALL_DIR:-$HOME/.local/bin}"
SKIP_DEPS="${AGENT_DEV_CONTAINER_SKIP_DEPS:-0}"
CONF_DIR="${XDG_CONFIG_HOME:-$HOME/.config}/agent-dev-container"

info() { printf '\033[36m[agent-dev-container]\033[0m %s\n' "$*" >&2; }
warn() { printf '\033[33m[agent-dev-container] warning:\033[0m %s\n' "$*" >&2; }
die()  { printf '\033[31m[agent-dev-container] error:\033[0m %s\n' "$*" >&2; exit 1; }

usage() {
  sed -n '2,${/^#/!q;p}' "${BASH_SOURCE[0]}" 2>/dev/null | sed 's/^# \{0,1\}//' || true
  exit 0
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --ref)       shift; [[ $# -gt 0 ]] || die "--ref requires an argument"; REF="$1" ;;
    --ref=*)     REF="${1#*=}" ;;
    --dir)       shift; [[ $# -gt 0 ]] || die "--dir requires an argument"; INSTALL_DIR="$1" ;;
    --dir=*)     INSTALL_DIR="${1#*=}" ;;
    --skip-deps) SKIP_DEPS=1 ;;
    -h|--help)   usage ;;
    *)           die "unknown option '$1' (try --help)" ;;
  esac
  shift
done

# ---------------------------------------------------------------------------
# Preflight

grep -qiE 'microsoft|wsl' /proc/version 2>/dev/null \
  || die "this is not a WSL distro; on Windows, run agent-dev-container.exe directly"
[[ -e /proc/sys/fs/binfmt_misc/WSLInterop || -e /proc/sys/fs/binfmt_misc/WSLInterop-late ]] \
  || die "WSL interop is off in this distro; enable it ([interop] enabled=true in /etc/wsl.conf) and restart the distro"
command -v wslpath >/dev/null 2>&1 || die "wslpath is missing; is this a WSL 2 distro?"

if ! command -v wslc.exe >/dev/null 2>&1 && [[ ! -f "/mnt/c/Program Files/WSL/wslc.exe" ]]; then
  die "wslc.exe was not found; agent-dev-container needs WSL 3.0.5 or later (run 'wsl --update' on Windows)"
fi

# The Windows user profile, as a path in this distro.
windows_profile() {
  local profile
  profile="$(cd /mnt/c 2>/dev/null && cmd.exe /d /c 'echo %USERPROFILE%' 2>/dev/null | tr -d '\r')" || return 1
  [[ -n "$profile" && "$profile" != *%* ]] || return 1
  wslpath -u "$profile"
}

find_exe() {
  local exe
  if [[ -n "${AGENT_DEV_CONTAINER_EXE:-}" ]]; then
    [[ -f "$AGENT_DEV_CONTAINER_EXE" ]] && { echo "$AGENT_DEV_CONTAINER_EXE"; return 0; }
    die "AGENT_DEV_CONTAINER_EXE is set to $AGENT_DEV_CONTAINER_EXE, which does not exist"
  fi
  if exe="$(command -v agent-dev-container.exe 2>/dev/null)"; then echo "$exe"; return 0; fi
  local profile
  if profile="$(windows_profile)"; then
    for exe in "$profile/AppData/Local/Programs/agent-dev-container/agent-dev-container.exe" \
               "$profile/.cargo/bin/agent-dev-container.exe"; do
      [[ -f "$exe" ]] && { echo "$exe"; return 0; }
    done
  fi
  return 1
}

EXE="$(find_exe)" || die "agent-dev-container.exe was not found. Install it on Windows first (see
  https://github.com/$REPO_SLUG#quick-start), then run this again, or set AGENT_DEV_CONTAINER_EXE
  to its path in this distro (e.g. /mnt/c/Users/me/AppData/Local/Programs/agent-dev-container/agent-dev-container.exe)."
info "using $EXE"
for file in wslcsdk.dll mxc-wslc-gateway.tar; do
  [[ -f "$(dirname "$EXE")/$file" ]] \
    || warn "$file is not next to $EXE; agent-dev-container.exe needs it there"
done

# ---------------------------------------------------------------------------
# Get WSLc-remote and the launcher: from this clone, or downloaded at REF.

TMP_DIR="$(mktemp -d)"
trap 'rm -rf "$TMP_DIR"' EXIT

self_dir=""
if [[ -n "${BASH_SOURCE[0]:-}" && -f "${BASH_SOURCE[0]}" ]]; then
  self_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
fi

if [[ -n "$self_dir" && -f "$self_dir/../third_party/wslc-remote/wslc" && -f "$self_dir/wsl/agent-dev-container" ]]; then
  info "installing from local checkout: $(cd "$self_dir/.." && pwd)"
  WSLC_REMOTE_SRC="$self_dir/../third_party/wslc-remote"
  LAUNCHER_SRC="$self_dir/wsl/agent-dev-container"
else
  command -v curl >/dev/null 2>&1 || die "curl is required to download agent-dev-container's WSL files"
  base="https://raw.githubusercontent.com/$REPO_SLUG/$REF"
  info "downloading from $REPO_SLUG@$REF"
  WSLC_REMOTE_SRC="$TMP_DIR/wslc-remote"
  mkdir -p "$WSLC_REMOTE_SRC"
  for f in wslc install.sh; do
    curl -fsSL "$base/third_party/wslc-remote/$f" -o "$WSLC_REMOTE_SRC/$f" \
      || die "download failed: $base/third_party/wslc-remote/$f"
  done
  LAUNCHER_SRC="$TMP_DIR/agent-dev-container"
  curl -fsSL "$base/scripts/wsl/agent-dev-container" -o "$LAUNCHER_SRC" \
    || die "download failed: $base/scripts/wsl/agent-dev-container"
fi
head -n1 "$LAUNCHER_SRC" | grep -q '^#!' || die "the downloaded launcher is not a script (got HTML?)"

# ---------------------------------------------------------------------------
# Install

wslc_args=(--dir "$INSTALL_DIR")
[[ "$SKIP_DEPS" == 1 ]] && wslc_args+=(--skip-deps)
info "installing WSLc-remote"
# From a folder holding `wslc`, WSLc-remote's installer installs that copy.
bash "$WSLC_REMOTE_SRC/install.sh" "${wslc_args[@]}" || die "installing WSLc-remote failed"

mkdir -p "$INSTALL_DIR" "$CONF_DIR"
install -m 0755 "$LAUNCHER_SRC" "$INSTALL_DIR/agent-dev-container"
info "installed $INSTALL_DIR/agent-dev-container"
# The environment still overrides these, so they're written unexpanded.
# shellcheck disable=SC2016
{
  echo "# Written by agent-dev-container's install-wsl.sh."
  printf 'AGENT_DEV_CONTAINER_EXE=${AGENT_DEV_CONTAINER_EXE:-%q}\n' "$EXE"
  printf 'AGENT_DEV_CONTAINER_WSLC=${AGENT_DEV_CONTAINER_WSLC:-%q}\n' "$INSTALL_DIR/wslc"
} >"$CONF_DIR/wsl.conf"
info "wrote $CONF_DIR/wsl.conf"

# ---------------------------------------------------------------------------
# Check

info "checking that containers can reach this distro (wslc _check)"
if ! PATH="$INSTALL_DIR:$PATH" "$INSTALL_DIR/wslc" _check; then
  warn "the check failed. Folders in this distro are served on 127.0.0.1 here and reached from
  the container's VM through WSL's localhost forwarding: make sure it's on (the default, or
  networkingMode=mirrored in %USERPROFILE%\\.wslconfig), then run '$INSTALL_DIR/wslc _check' again."
fi

case ":$PATH:" in
  *":$INSTALL_DIR:"*) ;;
  *) warn "$INSTALL_DIR is not on this shell's PATH; open a new shell, or run: export PATH=\"$INSTALL_DIR:\$PATH\"" ;;
esac
info "done. In a folder in this distro, run: agent-dev-container claude"
