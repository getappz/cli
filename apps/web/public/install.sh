#!/bin/sh
# Installs appz-code from a GitHub release:  curl -fsSL https://code.appz.dev/install.sh | sh
# APPZ_CODE_VERSION pins a version; APPZ_CODE_BIN_DIR and APPZ_CODE_RELEASE_BASE_URL
# change where it installs from and to.
set -eu

main() {
  repo="getappz/cli"
  base="${APPZ_CODE_RELEASE_BASE_URL:-https://github.com/$repo/releases/download}"
  base="${base%/}"
  app_home="${T3CODE_HOME:-$HOME/.appz}"
  bin_dir="${APPZ_CODE_BIN_DIR:-$HOME/.local/bin}"

  fail() {
    printf 'appz-code install: %s\n' "$1" >&2
    exit 1
  }

  version="${APPZ_CODE_VERSION:-}"
  if [ -z "$version" ]; then
    # The repository also releases the appz CLI, so "latest" is not ours to read.
    version="$(curl -fsSL "https://api.github.com/repos/$repo/releases?per_page=100" |
      grep -o '"tag_name": *"appz-code-v[0-9][0-9.]*"' | head -n 1 |
      sed 's/.*appz-code-v//; s/"$//')"
    [ -n "$version" ] || fail "appz-code has no published release yet."
  fi

  case "$(uname -s)" in
    Linux) os=linux ;;
    Darwin) os=darwin ;;
    *) fail "unsupported system: $(uname -s). On Windows use install.ps1." ;;
  esac
  case "$(uname -m)" in
    x86_64 | amd64) arch=x64 ;;
    arm64 | aarch64) arch=arm64 ;;
    *) fail "unsupported processor: $(uname -m)" ;;
  esac
  archive="appz-code-$version-$os-$arch.tar.gz"
  target="$app_home/app/$version"

  if [ ! -x "$target/appz-code" ]; then
    staging="$(mktemp -d)"
    trap 'rm -rf "$staging"' EXIT
    echo "Downloading appz-code $version..."
    curl -fsSL "$base/appz-code-v$version/SHA256SUMS" -o "$staging/SHA256SUMS" ||
      fail "could not download the checksums"
    curl -fsSL "$base/appz-code-v$version/$archive" -o "$staging/$archive" ||
      fail "appz-code $version has no build for $os-$arch"
    expected="$(grep " \*\{0,1\}$archive\$" "$staging/SHA256SUMS" | cut -d' ' -f1)"
    if command -v sha256sum >/dev/null 2>&1; then
      actual="$(sha256sum "$staging/$archive" | cut -d' ' -f1)"
    else
      actual="$(shasum -a 256 "$staging/$archive" | cut -d' ' -f1)"
    fi
    [ -n "$expected" ] && [ "$actual" = "$expected" ] ||
      fail "checksum mismatch for $archive; nothing was installed"
    tar -xzf "$staging/$archive" -C "$staging"
    mkdir -p "$app_home/app"
    rm -rf "$target"
    mv "$staging/appz-code-$version-$os-$arch" "$target"
  fi

  # A script rather than a link: macOS would report the link, and the client sits beside the binary.
  mkdir -p "$bin_dir"
  printf '#!/bin/sh\nexec "%s/appz-code" "$@"\n' "$target" >"$bin_dir/appz-code"
  chmod +x "$bin_dir/appz-code"

  case ":$PATH:" in
    *":$bin_dir:"*) ;;
    *) printf 'Add %s to your PATH to run appz-code by name.\n' "$bin_dir" ;;
  esac
  printf 'Installed appz-code %s. To use this computer from anywhere:\n  appz-code serve --share\n' "$version"
}

# Read to the end before running, so a cut-off download does nothing.
main
