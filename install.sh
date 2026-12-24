#!/bin/sh
# Builds Pyrofetch and installs it to ~/.local/bin (or $PREFIX/bin).
set -eu
cd "$(dirname "$0")"

for tool in cargo fastfetch; do
    command -v "$tool" >/dev/null 2>&1 || { echo "pyrofetch: please install $tool first" >&2; exit 1; }
done

bin="${PREFIX:-$HOME/.local}/bin"
cargo build --release --locked
mkdir -p "$bin"
install -m 755 target/release/pyrofetch "$bin/pyrofetch"
echo "Installed $bin/pyrofetch"

case ":$PATH:" in
    *":$bin:"*) ;;
    *) echo "Add $bin to your PATH to run it by name." ;;
esac
