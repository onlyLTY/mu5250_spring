#!/bin/sh
set -eu

export PATH="$HOME/.cargo/bin:$PATH"
cd "$(dirname "$0")/.."
target=aarch64-unknown-linux-musl
cargo zigbuild --locked --target "$target" --workspace --release --bins --target-dir target

mkdir -p dist
for bin in mu5250-boot mu5250-bootctl mu5250-qmi-cli mu5250d mu5250-ctl mu5250-ui; do
    install -m 755 "target/$target/release/$bin" "dist/$bin"
done
make -C native/ipacm-shim
file dist/mu5250* dist/libmu5250_ipacm_shim.so
