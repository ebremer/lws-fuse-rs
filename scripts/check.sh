#!/bin/bash
# All checks, on this computer: scripts/check.sh [--here]. They are to pass before anything is pushed.
# On Windows it runs in Git Bash, and does them for Linux as well, in WSL. `--here` leaves that out.
# It needs cargo-deny (`cargo install cargo-deny`), and what README.md says is needed to build and mount.
set -uo pipefail
cd "$(dirname "$0")/.." || exit 1
oldest=$(sed -n 's/^rust-version = "\(.*\)"/\1/p' Cargo.toml)
case "$(uname -s)" in
    MINGW* | MSYS*) system=windows ;;
    Linux) system=linux ;;
    *) echo "There are no checks for $(uname -s)." >&2 && exit 1 ;;
esac
if [[ $system = linux && $PWD = /mnt/* ]]; then
    # In WSL, where the disks of Windows are slow, and have what was built for Windows.
    export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-$HOME/.cache/lws-fuse-rs/target}
fi
built=${CARGO_TARGET_DIR:-$PWD/target}
logs=$(mktemp -d)
trap 'rm -rf --one-file-system "$logs"' EXIT

# step <name> <command...>: does one check, and shows what it has printed only if it fails.
step() {
    local name=$1 log started=$SECONDS
    log=$(mktemp -p "$logs")
    shift
    if "$@" > "$log" 2>&1; then
        echo "ok      $name ($((SECONDS - started)) s)"
    else
        # Without what went well.
        local fine='^ *(Compiling|Checking|Downloaded|Finished|Doc-tests) |^test .* ok$|^test result: ok|^running [0-9]+ tests?$|^$'
        { echo "FAILED  $name"; grep -vE "$fine" "$log" | tail -80; } | sed '2,$s/^/        /'
        return 1
    fi
}

# all <process...>: waits for all of them, and fails if one has.
all() {
    local failed=0 process
    for process in "$@"; do wait "$process" || failed=1; done
    return $failed
}

with_oldest() {
    rustup toolchain list | grep -q "^$oldest" || rustup toolchain install "$oldest" --profile minimal --no-self-update || return 1
    CARGO_TARGET_DIR=$built/oldest cargo "+$oldest" check --workspace --all-targets --locked
}

compile() {
    step "$system: Rust $oldest" with_oldest & local other=$!
    step "$system: clippy" cargo clippy --workspace --all-targets --locked -- -D warnings \
        && step "$system: build" cargo test --workspace --locked --no-run
    local failed=$?
    all $other && return $failed
}

run_tests() {
    if [ $system = linux ]; then
        # In memory, as some tests are in a hurry, and a busy disk can take its time.
        TMPDIR=$(mktemp -d -p /dev/shm) && export TMPDIR
        trap 'rm -rf --one-file-system "$logs" "$TMPDIR"' EXIT
    fi
    step "$system: tests" cargo test --workspace --locked --no-fail-fast
}

in_wsl() { MSYS_NO_PATHCONV=1 wsl.exe --cd "$(cygpath -w "$PWD")" -e bash -lc "scripts/check.sh $1" < /dev/null; }

case ${1:-} in
    compile | run_tests) "$1" && exit 0 || exit 1 ;; # for the part in WSL
    --here) linux=no ;;
    '') [ $system = windows ] && linux=yes || linux=no ;;
    *) sed -n '2,4s/^# //p' "$0" >&2 && exit 2 ;;
esac
started=$SECONDS
[ $linux = yes ] && systems="Windows and Linux" || systems="${system^} only"
step "format" cargo fmt --all --check & checks=($!)
step "licences and advisories" cargo deny check & checks+=($!)
compile & checks+=($!)
[ $linux = no ] || { in_wsl compile & checks+=($!); }
all "${checks[@]}" || { echo "Not all checks have passed, so the tests were not run." && exit 1; }
run_tests & checks=($!)
[ $linux = no ] || { in_wsl run_tests & checks+=($!); }
all "${checks[@]}" || { echo "Not all checks have passed." && exit 1; }
echo "All checks have passed, on $systems ($((SECONDS - started)) s)."
