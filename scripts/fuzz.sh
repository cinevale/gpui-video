#!/bin/sh
# Runs every fuzz target in fuzz/ for SECONDS each (default 600, 10 minutes, as the app's fuzzing), on the
# pinned stable toolchain: the same coverage instrumentation `cargo fuzz` uses, without the address sanitizer (which
# needs nightly; the code under test has no unsafe). Usage: scripts/fuzz.sh [SECONDS] [TARGET...]
# A crash stops the run and leaves its input in fuzz/artifacts/<target>/: turn it into a regression test.
set -eu
cd "$(dirname "$0")/../fuzz"

seconds="${1:-600}"
[ $# -gt 0 ] && shift
targets="${*:-subtitle_timing}"
host="$(rustc -vV | sed -n 's/^host: //p')"

echo "== fmt and clippy (fuzz targets)"
cargo fmt --check
RUSTFLAGS="--cfg fuzzing" cargo clippy --locked --bins -- -D warnings

echo "== build (coverage-instrumented, --cfg fuzzing)"
# --target keeps the flags off build scripts and proc macros, as cargo fuzz does.
RUSTFLAGS="--cfg fuzzing -Cpasses=sancov-module -Cllvm-args=-sanitizer-coverage-level=4 \
-Cllvm-args=-sanitizer-coverage-inline-8bit-counters -Cllvm-args=-sanitizer-coverage-pc-table \
-Cllvm-args=-sanitizer-coverage-trace-compares -Cdebug-assertions -Coverflow-checks" \
    cargo build --locked --release --target "$host" --bins

for t in $targets; do
    echo "== $t for ${seconds}s"
    mkdir -p "corpus/$t" "artifacts/$t"
    "target/$host/release/$t" -max_total_time="$seconds" -print_final_stats=1 \
        -artifact_prefix="artifacts/$t/" "corpus/$t" "seeds/$t"
done
echo "fuzzing passed: $targets, ${seconds}s each"
