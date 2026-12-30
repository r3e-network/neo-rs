#!/usr/bin/env bash
set -euo pipefail

# neo-rs one-line installer
# Usage:
#   curl -fsSL https://github.com/r3e-network/neo-rs/releases/latest/download/install.sh | bash
#   curl -fsSL https://github.com/r3e-network/neo-rs/releases/download/v1.3.2/install.sh | bash -s -- --version v1.3.2
#
# Environment variables:
#   NEO_RS_VERSION         Release tag to install (default: latest)
#   NEO_RS_INSTALL_DIR     Destination directory for binaries
#   NEO_RS_NO_MODIFY_PATH  Set to 1 to skip editing shell profile files
#   NEO_RS_FROM_SOURCE     Set to 1 to force building from source with cargo
#   NEO_RS_REPO            GitHub repo owner/name (default: r3e-network/neo-rs)

REPO="${NEO_RS_REPO:-r3e-network/neo-rs}"
VERSION="${NEO_RS_VERSION:-latest}"
INSTALL_DIR="${NEO_RS_INSTALL_DIR:-}"
NO_MODIFY_PATH="${NEO_RS_NO_MODIFY_PATH:-0}"
FROM_SOURCE="${NEO_RS_FROM_SOURCE:-0}"
BINARIES=("neo-node" "neo-anvil" "neo-validator")

say() {
  printf '%s\n' "neo-rs-install: $*"
}

err() {
  printf '%s\n' "neo-rs-install: error: $*" >&2
  exit 1
}

need_cmd() {
  command -v "$1" >/dev/null 2>&1
}

usage() {
  cat <<'EOF'
Install neo-rs (neo-node, neo-anvil, neo-validator).

USAGE:
  install.sh [OPTIONS]

OPTIONS:
  --version <tag>       Release version/tag to install (default: latest, e.g. v1.3.2)
  --install-dir <path>  Directory to install binaries into
  --no-modify-path      Do not append install directory to shell profile PATH
  --from-source         Build from source for the local Rust host using cargo
  -h, --help            Show this help message

ENVIRONMENT:
  NEO_RS_VERSION, NEO_RS_INSTALL_DIR, NEO_RS_NO_MODIFY_PATH=1,
  NEO_RS_FROM_SOURCE=1, NEO_RS_REPO (default: r3e-network/neo-rs)
EOF
}

while [ "$#" -gt 0 ]; do
  case "$1" in
    --version)
      [ "$#" -ge 2 ] || err "--version requires a value"
      VERSION="$2"
      shift 2
      ;;
    --version=*)
      VERSION="${1#*=}"
      shift
      ;;
    --install-dir)
      [ "$#" -ge 2 ] || err "--install-dir requires a value"
      INSTALL_DIR="$2"
      shift 2
      ;;
    --install-dir=*)
      INSTALL_DIR="${1#*=}"
      shift
      ;;
    --no-modify-path)
      NO_MODIFY_PATH=1
      shift
      ;;
    --from-source)
      FROM_SOURCE=1
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      err "unknown option: $1 (try --help)"
      ;;
  esac
done

TMP_DIR="$(mktemp -d 2>/dev/null || mktemp -d -t 'neo-rs-install')"
STAGE_DIR=""
cleanup() {
  rm -rf "$TMP_DIR"
  if [ -n "$STAGE_DIR" ]; then rm -rf "$STAGE_DIR"; fi
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

download_file() {
  local url="$1"
  local dest="$2"
  if need_cmd curl; then
    curl -fL --retry 3 --connect-timeout 15 -o "$dest" "$url"
  elif need_cmd wget; then
    wget -qO "$dest" "$url"
  else
    err "neither curl nor wget is installed"
  fi
}

download_file_optional() {
  local url="$1"
  local dest="$2"
  if need_cmd curl; then
    local http_code
    http_code="$(curl -sSL --retry 2 --connect-timeout 15 -o "$dest" -w '%{http_code}' "$url" || true)"
    if [ "$http_code" = "200" ]; then
      return 0
    fi
    rm -f "$dest"
    if [ "$http_code" = "404" ]; then
      return 2
    fi
    return 1
  elif need_cmd wget; then
    if wget -qO "$dest" "$url"; then
      return 0
    fi
    rm -f "$dest"
    return 2
  else
    err "neither curl nor wget is installed"
  fi
}

resolve_latest_tag() {
  local latest_url="https://github.com/${REPO}/releases/latest"
  local effective=""
  if need_cmd curl; then
    effective="$(curl -fsSLI -o /dev/null -w '%{url_effective}' "$latest_url" 2>/dev/null || true)"
  elif need_cmd wget; then
    effective="$(wget --spider --max-redirect=5 -S "$latest_url" 2>&1 | awk '/^  Location: / { loc=$2 } END { gsub(/\r/, "", loc); print loc }' || true)"
  fi

  local tag=""
  case "$effective" in
    */releases/tag/*)
      tag="${effective##*/}"
      ;;
  esac

  if [ -z "$tag" ]; then
    local api_json=""
    local api_url="https://api.github.com/repos/${REPO}/releases/latest"
    if need_cmd curl; then
      api_json="$(curl -fsSL "$api_url" 2>/dev/null || true)"
    elif need_cmd wget; then
      api_json="$(wget -qO- "$api_url" 2>/dev/null || true)"
    fi
    tag="$(printf '%s' "$api_json" | sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' | head -n 1)"
  fi

  [ -n "$tag" ] || err "failed to resolve latest release tag for ${REPO}"
  printf '%s' "$tag"
}

compute_sha256() {
  local file="$1"
  if need_cmd sha256sum; then
    sha256sum "$file" | awk '{print tolower($1)}'
  elif need_cmd shasum; then
    shasum -a 256 "$file" | awk '{print tolower($1)}'
  elif need_cmd openssl; then
    openssl dgst -sha256 "$file" | awk '{print tolower($NF)}'
  else
    err "cannot verify SHA-256 checksum: install sha256sum, shasum, or openssl"
  fi
}

detect_platform() {
  local raw_os raw_arch
  raw_os="$(uname -s)"
  raw_arch="$(uname -m)"

  case "$raw_arch" in
    x86_64|amd64) ARCH="x86_64" ;;
    aarch64|arm64) ARCH="aarch64" ;;
    *) err "no prebuilt archive for ${raw_arch}. Try --from-source with a native Rust toolchain" ;;
  esac

  case "$raw_os" in
    Linux)
      TARGET="${ARCH}-unknown-linux-gnu"
      ARCHIVE_EXT="tar.gz"
      BIN_EXT=""
      ;;
    Darwin)
      TARGET="${ARCH}-apple-darwin"
      ARCHIVE_EXT="tar.gz"
      BIN_EXT=""
      ;;
    MINGW*|MSYS*|CYGWIN*)
      TARGET="${ARCH}-pc-windows-msvc"
      ARCHIVE_EXT="zip"
      BIN_EXT=".exe"
      ;;
    *)
      err "unsupported operating system: ${raw_os}"
      ;;
  esac
}

default_install_dir() {
  if [ -n "$INSTALL_DIR" ]; then
    printf '%s' "$INSTALL_DIR"
    return
  fi
  if [ "$(id -u)" -eq 0 ] && [ -d /usr/local/bin ] && [ -w /usr/local/bin ]; then
    printf '%s' "/usr/local/bin"
  else
    printf '%s' "${HOME}/.local/bin"
  fi
}

install_binary_atomic() {
  local dest_dir="$1"
  local bin_name="$2"
  local target="${dest_dir}/${bin_name}"
  local prev_tmp="${dest_dir}/.${bin_name}.prev.$$"

  if [ -f "$target" ]; then
    if cp -f "$target" "$prev_tmp" 2>/dev/null; then
      chmod 0755 "$prev_tmp" 2>/dev/null || true
      mv -f "$prev_tmp" "${target}.prev" 2>/dev/null || rm -f "$prev_tmp"
    fi
  fi
  # Atomic same-filesystem rename replaces the inode cleanly even while an older
  # neo-node binary is still running (avoids Linux ETXTBSY "Text file busy").
  if ! mv -f "$STAGE_DIR/$bin_name" "$target"; then
    err "failed to atomically install ${target}"
  fi
}

install_tools() {
  local src="$1" dest="$2" tag="$3" bin name
  # Stage all three before replacing any installed tool. Probe the node on
  # the destination filesystem because the download directory can be noexec.
  mkdir -p "$dest"
  STAGE_DIR="$(mktemp -d "$dest/.neo-rs-install.XXXXXXXX")"
  for bin in "${BINARIES[@]}"; do
    name="${bin}${BIN_EXT}"
    if [ ! -f "$src/$name" ] || [ ! -s "$src/$name" ]; then
      err "missing or empty binary: $name"
    fi
    [ ! -d "$dest/$name" ] || err "binary destination is a directory: $dest/$name"
    cp "$src/$name" "$STAGE_DIR/$name"
    chmod 0755 "$STAGE_DIR/$name"
  done
  VER_OUTPUT="$("$STAGE_DIR/neo-node$BIN_EXT" --version)" || err "neo-node --version failed for $tag"
  VER_OUTPUT="${VER_OUTPUT%$'\r'}"
  [ "$VER_OUTPUT" = "neo-node ${tag#v}" ] || err "neo-node version does not match $tag"
  for bin in "${BINARIES[@]}"; do
    install_binary_atomic "$dest" "${bin}${BIN_EXT}"
  done
}

install_from_source() {
  local tag="$1"
  local dest="$2"
  if ! need_cmd cargo; then
    cat >&2 <<EOF
neo-rs-install: building ${tag} from source requires cargo.
Install Rust first, then re-run this installer:
  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
  curl -fsSL https://github.com/${REPO}/releases/latest/download/install.sh | bash -s -- --from-source
EOF
    exit 1
  fi
  need_cmd rustc || err "source installation requires rustc -vV to identify the local Rust host"

  local src_url="https://github.com/${REPO}/archive/refs/tags/${tag}.tar.gz"
  local src_tar="${TMP_DIR}/neo-rs-src.tar.gz"
  local src_dir="${TMP_DIR}/src"
  mkdir -p "$src_dir"

  say "downloading source archive for ${tag}..."
  download_file "$src_url" "$src_tar"
  tar -xzf "$src_tar" -C "$src_dir" --strip-components=1

  # Query the checkout's selected toolchain, including its rust-toolchain.toml.
  # A user Cargo target may be a cross build. The installer needs runnable tools.
  local host node_features="full,ai-first,tee"
  host="$(cd "$src_dir" && rustc -vV | sed -n 's/^host: //p')" ||
    err "rustc -vV failed. Check the Rust toolchain required by ${tag}."
  host="${host%$'\r'}"
  [[ "$host" =~ ^[a-zA-Z0-9_]+(-[a-zA-Z0-9_.]+){2,}$ ]] ||
    err "rustc -vV did not report a valid host triple"
  case "$host" in
    *-windows-*) BIN_EXT=".exe" ;;
    *) BIN_EXT="" ;;
  esac
  if [ "$host" = "x86_64-pc-windows-msvc" ]; then
    node_features="full,ai-first,tee,windows-tpm"
  fi
  say "building neo-node (${node_features}), neo-anvil and neo-validator for ${host}..."
  (
    cd "$src_dir"
    # Keep both builds in this temporary checkout even with CARGO_TARGET_DIR.
    cargo build --release --locked --target "$host" --target-dir target -p neo-node --features "${node_features}"
    cargo build --release --locked --target "$host" --target-dir target -p neo-anvil -p neo-validator
  )

  install_tools "${src_dir}/target/${host}/release" "$dest" "$tag"

  local cfg_dir="${XDG_CONFIG_HOME:-$HOME/.config}/neo-rs"
  if [ -f "${src_dir}/config/config.example.toml" ] && [ ! -f "${cfg_dir}/config.example.toml" ]; then
    mkdir -p "$cfg_dir"
    cp "${src_dir}/config/config.example.toml" "${cfg_dir}/config.example.toml"
  fi
}

add_to_path_if_needed() {
  local dir="$1"
  case ":${PATH}:" in
    *":${dir}:"*) return 0 ;;
  esac

  if [ "$NO_MODIFY_PATH" = "1" ]; then
    say "note: ${dir} is not on PATH (--no-modify-path set)"
    return 0
  fi

  local line="export PATH=\"${dir}:\$PATH\""
  local updated=0
  local profile
  for profile in "${HOME}/.bashrc" "${HOME}/.zshrc" "${HOME}/.profile"; do
    if [ -f "$profile" ]; then
      if ! grep -Fq "$dir" "$profile" 2>/dev/null; then
        printf '\n# Added by neo-rs installer\n%s\n' "$line" >> "$profile"
        say "added ${dir} to PATH in ${profile}"
      fi
      updated=1
    fi
  done

  local fish_dir="${XDG_CONFIG_HOME:-$HOME/.config}/fish/conf.d"
  if [ -d "$fish_dir" ]; then
    local fish_file="${fish_dir}/neo-rs.fish"
    if [ ! -f "$fish_file" ] || ! grep -Fq "$dir" "$fish_file" 2>/dev/null; then
      printf '# Added by neo-rs installer\nfish_add_path "%s"\n' "$dir" > "$fish_file"
      say "added ${dir} to PATH in ${fish_file}"
    fi
    updated=1
  fi

  if [ "$updated" -eq 0 ]; then
    printf '\n# Added by neo-rs installer\n%s\n' "$line" >> "${HOME}/.profile"
    say "added ${dir} to PATH in ${HOME}/.profile"
  fi

  say "restart your shell or run: export PATH=\"${dir}:\$PATH\""
}

# Normalize version tag
if [ "$VERSION" = "latest" ] || [ -z "$VERSION" ]; then
  TAG="$(resolve_latest_tag)"
else
  case "$VERSION" in
    v*) TAG="$VERSION" ;;
    *) TAG="v${VERSION}" ;;
  esac
fi

INSTALL_DIR="$(default_install_dir)"

if [ "$FROM_SOURCE" = "1" ]; then
  install_from_source "$TAG" "$INSTALL_DIR"
else
  detect_platform
  say "installing neo-rs ${TAG} (${TARGET}) -> ${INSTALL_DIR}"
  ASSET="neo-rs-${TAG}-${TARGET}.${ARCHIVE_EXT}"
  PKG_NAME="neo-rs-${TAG}-${TARGET}"
  BASE_URL="https://github.com/${REPO}/releases/download/${TAG}"
  ARCHIVE_PATH="${TMP_DIR}/${ASSET}"
  SUM_PATH="${TMP_DIR}/${ASSET}.sha256"

  set +e
  download_file_optional "${BASE_URL}/${ASSET}" "$ARCHIVE_PATH"
  dl_rc=$?
  set -e

  if [ "$dl_rc" -eq 2 ]; then
    say "prebuilt archive not published for ${TARGET} (${TAG}); falling back to source build"
    install_from_source "$TAG" "$INSTALL_DIR"
  elif [ "$dl_rc" -ne 0 ]; then
    err "failed to download ${BASE_URL}/${ASSET}"
  else
    say "downloading checksum ${ASSET}.sha256..."
    download_file "${BASE_URL}/${ASSET}.sha256" "$SUM_PATH"

    EXPECTED="$(awk '{print tolower($1); exit}' "$SUM_PATH")"
    ACTUAL="$(compute_sha256 "$ARCHIVE_PATH")"
    if [ -z "$EXPECTED" ] || [ "$EXPECTED" != "$ACTUAL" ]; then
      err "SHA-256 verification failed for ${ASSET}: expected ${EXPECTED:-<empty>}, got ${ACTUAL}"
    fi
    say "SHA-256 verified (${ACTUAL})"

    EXTRACT_DIR="${TMP_DIR}/extract"
    mkdir -p "$EXTRACT_DIR"
    if [ "$ARCHIVE_EXT" = "tar.gz" ]; then
      need_cmd tar || err "tar is required to extract ${ASSET}"
      tar -xzf "$ARCHIVE_PATH" -C "$EXTRACT_DIR"
    else
      if need_cmd powershell.exe && need_cmd cygpath; then
        WIN_ARCHIVE="$(cygpath -w "$ARCHIVE_PATH")"
        WIN_EXTRACT="$(cygpath -w "$EXTRACT_DIR")"
        powershell.exe -NoProfile -Command "Expand-Archive -Path '${WIN_ARCHIVE}' -DestinationPath '${WIN_EXTRACT}' -Force"
      elif need_cmd unzip; then
        # PowerShell 5.1 Compress-Archive encodes backslashes in zip entries,
        # causing Info-ZIP unzip to emit a warning and exit 1 even on success.
        set +e
        unzip -q "$ARCHIVE_PATH" -d "$EXTRACT_DIR"
        uz_rc=$?
        set -e
        [ "$uz_rc" -le 1 ] || err "unzip failed with exit code ${uz_rc}"
      elif need_cmd powershell.exe; then
        powershell.exe -NoProfile -Command "Expand-Archive -Path '${ARCHIVE_PATH}' -DestinationPath '${EXTRACT_DIR}' -Force"
      else
        err "unzip is required to extract ${ASSET}"
      fi
    fi

    PKG_DIR="${EXTRACT_DIR}/${PKG_NAME}"
    [ -d "$PKG_DIR" ] || err "unexpected archive layout: missing ${PKG_NAME}/"

    install_tools "$PKG_DIR" "$INSTALL_DIR" "$TAG"

    cfg_dir="${XDG_CONFIG_HOME:-$HOME/.config}/neo-rs"
    if [ -f "${PKG_DIR}/config/config.example.toml" ] && [ ! -f "${cfg_dir}/config.example.toml" ]; then
      mkdir -p "$cfg_dir"
      cp "${PKG_DIR}/config/config.example.toml" "${cfg_dir}/config.example.toml"
    fi
  fi
fi

add_to_path_if_needed "$INSTALL_DIR"

say "installed ${VER_OUTPUT} in ${INSTALL_DIR}"
cat <<EOF

Installed commands:
  ${INSTALL_DIR}/neo-node${BIN_EXT}       Neo N3 full-node daemon (MDBX + StaticFiles, NCSP fast sync, AI OODA)
  ${INSTALL_DIR}/neo-anvil${BIN_EXT}      Local in-memory & remote-fork developer sandbox
  ${INSTALL_DIR}/neo-validator${BIN_EXT}  Online state-root validator & JSON-RPC safety gateway

Quick start:
  neo-node --network mainnet    # Start syncing Neo N3 MainNet
  neo-node --network testnet    # Start syncing Neo N3 TestNet
  neo-anvil                     # Launch local developer sandbox
  neo-validator --help          # Inspect safety gateway options
EOF
