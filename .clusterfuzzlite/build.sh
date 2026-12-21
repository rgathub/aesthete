#!/bin/bash -eu
# Builds the fuzz targets in fuzz/ into $OUT. ClusterFuzzLite runs this inside
# the image built from the Dockerfile next to it.

cargo fuzz build -O --debug-assertions

for target in fuzz/fuzz_targets/*.rs; do
  name=$(basename "$target" .rs)
  cp "fuzz/target/x86_64-unknown-linux-gnu/release/$name" "$OUT/"
  (cd "fuzz/seeds/$name" && zip -q "$OUT/${name}_seed_corpus.zip" ./*)
done
