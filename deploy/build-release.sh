#!/usr/bin/env bash
# Builds the pingmesh binary the Probes and Controllers run: static, x86_64 Linux (musl).
# Works on macOS (Apple silicon or Intel) and Linux. Run from anywhere.
#
#   deploy/build-release.sh --check    only check this machine, and say what to install
#   deploy/build-release.sh            check, then build
#
# Output: target/x86_64-unknown-linux-musl/release/pingmesh (what install-controller.sh uses).
#
# Why this is not just `cargo build`: the VMs are x86_64 Linux, and the Agent uses Linux-only
# system calls, so the project does not compile for macOS at all. On a Mac you always
# cross-compile. zig supplies the C cross-compiler that a dependency (aws-lc) needs.
#
# Written for bash 3.2 (macOS's /bin/bash): no arrays, no associative arrays.
set -eu

target=x86_64-unknown-linux-musl
here="$(cd "$(dirname "$0")" && pwd)"
repo="$(cd "$here/.." && pwd)"
os="$(uname -s)"
arch="$(uname -m)"
check_only=0
[ "${1:-}" = "--check" ] && check_only=1

problems=""
add() { problems="$problems
  - $1"; }
have() { command -v "$1" >/dev/null 2>&1; }
brew_hint() { if [ "$os" = Darwin ]; then echo "$1"; else echo "$2"; fi; }

echo "Checking this machine ($os $arch) ..."

# --- Rust: it must be rustup's, because cross-compiling needs the target's standard library.
if have rustup; then
  echo "  ok   rustup, $(rustc --version 2>/dev/null | cut -d' ' -f1-2)"
  if rustup target list --installed 2>/dev/null | grep -qx "$target"; then
    echo "  ok   Rust target $target"
  else
    add "missing Rust target:  rustup target add $target"
  fi
elif have cargo; then
  add "cargo is installed but not through rustup (for example Homebrew's 'rust' formula), which cannot add the $target standard library. Install rustup and put it first on PATH: $(brew_hint 'brew install rustup && rustup-init -y   (Homebrew rustup is keg-only: add  export PATH=\"\$(brew --prefix rustup)/bin:\$HOME/.cargo/bin:\$PATH\"  to ~/.zshrc, then open a new shell)' 'curl --proto =https --tlsv1.2 -sSf https://sh.rustup.rs | sh')"
else
  add "no Rust toolchain: $(brew_hint 'brew install rustup && rustup-init -y   (Homebrew rustup is keg-only: add  export PATH=\"\$(brew --prefix rustup)/bin:\$HOME/.cargo/bin:\$PATH\"  to ~/.zshrc, then open a new shell)' 'curl --proto =https --tlsv1.2 -sSf https://sh.rustup.rs | sh')"
fi

# --- A C cross-compiler. Linux x86_64 can use musl-gcc; everything else uses zig.
builder=zigbuild
if [ "$os" = Linux ] && [ "$arch" = x86_64 ] && have musl-gcc; then
  builder=cargo
  echo "  ok   musl-gcc"
else
  if have zig; then echo "  ok   zig $(zig version 2>/dev/null)"; else add "missing zig:  $(brew_hint 'brew install zig' 'install zig (https://ziglang.org/download/) or, on x86_64 Linux, apt-get install musl-tools')"; fi
  if have cargo-zigbuild; then echo "  ok   cargo-zigbuild"; else add "missing cargo-zigbuild:  $(brew_hint 'brew install cargo-zigbuild' 'cargo install --locked cargo-zigbuild')"; fi
fi

# --- What the deploy tools need on this workstation.
if have python3 && python3 -c 'import sys; sys.exit(0 if sys.version_info >= (3, 9) else 1)' 2>/dev/null; then
  echo "  ok   python3 $(python3 -c 'import sys; print("%d.%d" % sys.version_info[:2])')"
else
  add "python3 3.9 or newer is needed by deploy/pingmesh-vultr:  $(brew_hint 'xcode-select --install   (or: brew install python)' 'install python3')"
fi
for t in ssh scp ssh-keygen git; do
  have "$t" && echo "  ok   $t" || add "missing $t:  $(brew_hint 'xcode-select --install' 'install the OpenSSH client and git')"
done
[ "$os" = Darwin ] && ! xcode-select -p >/dev/null 2>&1 && add "Xcode command line tools are missing:  xcode-select --install"

if [ -n "$problems" ]; then
  printf '\nNot ready. Fix the following, then run this again:%s\n' "$problems" >&2
  exit 1
fi
echo "Ready."
[ "$check_only" = 1 ] && exit 0

echo
echo "Building ($builder) -- the first build takes a few minutes ..."
cd "$repo"
if [ "$builder" = cargo ]; then
  cargo build --release --target "$target" -p pingmesh
else
  cargo zigbuild --release --target "$target" -p pingmesh
fi

bin="${CARGO_TARGET_DIR:-$repo/target}/$target/release/pingmesh"
[ -x "$bin" ] || { echo "build finished but $bin is missing" >&2; exit 1; }
desc="$(file "$bin" 2>/dev/null || true)"
case "$desc" in
  *"x86-64"*"statically linked"*|*"x86-64"*"static-pie linked"*) ;;
  *) echo "warning: $bin does not look like a static x86-64 binary: $desc" >&2 ;;
esac
echo
echo "Built $bin ($(du -h "$bin" | cut -f1))"
echo "$desc" | sed 's/^[^:]*: /  /'
if [ "$os" = Linux ] && [ "$arch" = x86_64 ]; then "$bin" agent version; fi
echo "Next: deploy/install-controller.sh uses this file by default."
