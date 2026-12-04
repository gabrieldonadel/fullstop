#!/bin/sh
# Installs the latest fullstop release and runs `fullstop install`. No sudo, no Rust.
#   curl -fsSL https://raw.githubusercontent.com/gabrieldonadel/fullstop/main/install.sh | sh
set -eu

repo=gabrieldonadel/fullstop
dir="${FULLSTOP_INSTALL_DIR:-$HOME/.local/bin}"

case "$(uname -s)" in
  Linux) os=linux ;;
  Darwin) os=macos ;;
  *) echo "fullstop: this script supports Linux and macOS. On Windows, use install.ps1." >&2; exit 1 ;;
esac
case "$(uname -m)" in
  x86_64 | amd64) arch=x86_64 ;;
  arm64 | aarch64) arch=aarch64 ;;
  *) echo "fullstop: unsupported CPU: $(uname -m)" >&2; exit 1 ;;
esac
asset="fullstop-$os-$arch"

mkdir -p "$dir"
tmp="$dir/.fullstop.download"
if ! curl -fsSL "https://github.com/$repo/releases/latest/download/$asset" -o "$tmp" 2>/dev/null; then
  # A private repository needs an authenticated download.
  if ! { command -v gh >/dev/null && gh release download --repo "$repo" --pattern "$asset" --output "$tmp" --clobber; }; then
    echo "fullstop: cannot download $asset from github.com/$repo" >&2
    exit 1
  fi
fi
chmod +x "$tmp"
mv "$tmp" "$dir/fullstop"

echo "fullstop: installed $dir/fullstop"
"$dir/fullstop" install

case ":$PATH:" in
  *":$dir:"*) ;;
  *) echo "To use the \`fullstop\` command, add $dir to your PATH." ;;
esac
