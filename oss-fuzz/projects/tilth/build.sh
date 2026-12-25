#!/bin/bash -eu
# OSS-Fuzz build script for tilth.
#
# Builds every target in fuzz/fuzz_targets/, then copies the libfuzzer
# binaries and the seeds to the location OSS-Fuzz expects ($OUT).
#
# To test locally with the OSS-Fuzz harness:
#     git clone https://github.com/google/oss-fuzz && cd oss-fuzz
#     python infra/helper.py build_image tilth
#     python infra/helper.py build_fuzzers tilth
#     python infra/helper.py check_build tilth

cd $SRC/tilth

# cargo-fuzz build wires up libfuzzer with the right sanitizer flags.
cargo +nightly fuzz build -O

for target in $(cargo +nightly fuzz list); do
    cp "fuzz/target/x86_64-unknown-linux-gnu/release/$target" "$OUT/$target"
    if [ -d "fuzz/seeds/$target" ]; then
        zip -j "$OUT/${target}_seed_corpus.zip" "fuzz/seeds/$target"/*
    fi
done
