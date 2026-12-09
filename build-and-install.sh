#!/usr/bin/env bash
# Builds gitui in release mode and installs the binary into the given folder,
# replacing any binary already there.
set -euo pipefail

if [ $# -ne 1 ] || [ -z "$1" ]; then
	cat >&2 <<'EOF'
Usage: build-and-install.sh <install-folder>

Give the folder on this machine's PATH where the gitui binary that is
run globally lives, so that it is replaced by this build. The folder
differs from machine to machine and nothing in this repository records it:
look it up in your memory, notes or other machine-specific configuration
(or run `which gitui`), and ask the user if you cannot find it. Do not
guess.
EOF
	exit 2
fi

install_dir="$1"
if [ ! -d "$install_dir" ]; then
	echo "Not a folder: $install_dir" >&2
	exit 1
fi

repo_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cd "$repo_dir"

# build.rs embeds the git commit in --version but does not tell cargo to
# rerun when the commit changes, so touch it to keep the version current.
touch build.rs
cargo build --release

target="$install_dir/gitui"
staged="$install_dir/.gitui.new.$$"
trap 'rm -f "$staged"' EXIT

# Copy beside the destination, then rename over it. The rename gives the
# new binary a fresh file instead of overwriting the old one in place:
# on macOS, overwriting a binary that has been run leaves a stale
# code-signature cache, and the new binary is killed when it starts. A
# rename also leaves any running gitui untouched.
cp target/release/gitui "$staged"
chmod 755 "$staged"
mv -f "$staged" "$target"
trap - EXIT

"$target" --version
