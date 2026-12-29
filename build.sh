#!/bin/sh
set -eu
cd "$(dirname "$0")"
: "${ZIG:=zig}"
for arch in ${PLUGIN_ARCHES:-arm64}; do
    if [ "$arch" != android-arm64 ]; then ZIG=$(command -v "$ZIG"); export ZIG; break; fi
done
tools="$PWD/target/zig-tools"
out="$PWD/dist"
mkdir -p "$tools" "$out"

cat > "$tools/cc" <<'EOF'
#!/bin/sh
original=$#
while [ "$original" -gt 0 ]; do
    case "$1" in
        --target=*|-Wl,--fix-cortex-a53-843419) ;;
        *) set -- "$@" "$1" ;;
    esac
    shift
    original=$((original - 1))
done
exec "$ZIG" cc -target "$JARVIS_ZIG_TARGET" ${JARVIS_ZIG_CPU:+-mcpu="$JARVIS_ZIG_CPU"} "$@"
EOF
printf '#!/bin/sh\nexec "$ZIG" ar "$@"\n' > "$tools/ar"
chmod +x "$tools/cc" "$tools/ar"

PATCH_CFG="$tools/patch.toml"
: > "$PATCH_CFG"
if [ -n "${SDK_PATH:-}" ] && [ -d "$SDK_PATH" ]; then
    printf '[patch."https://github.com/newfpv/YaJarvis"]\njarvis-plugin-sdk = { path = "%s" }\n' "$SDK_PATH" > "$PATCH_CFG"
fi

if [ "${RUN_TESTS:-1}" = "1" ]; then
    cargo test --config "$PATCH_CFG"
fi

for arch in ${PLUGIN_ARCHES:-arm64}; do
    case "$arch" in
        arm64)
            target=aarch64-unknown-linux-musl
            export JARVIS_ZIG_TARGET=aarch64-linux-musl JARVIS_ZIG_CPU=
            ;;
        armv7)
            target=armv7-unknown-linux-musleabihf
            export JARVIS_ZIG_TARGET=arm-linux-musleabihf JARVIS_ZIG_CPU=cortex_a7
            ;;
        android-arm64)
            # Станции на Android: bionic и clang из NDK вместо musl и zig.
            target=aarch64-linux-android
            ;;
        *) echo "Unknown architecture: $arch" >&2; exit 1 ;;
    esac
    env_target=$(printf '%s' "$target" | tr - _)
    if [ "$arch" = android-arm64 ]; then
        ndk_bin=$(echo "${ANDROID_NDK_HOME:?нужен Android NDK r25 или новее}"/toolchains/llvm/prebuilt/*/bin)
        export "CC_$env_target=$ndk_bin/aarch64-linux-android23-clang" "AR_$env_target=$ndk_bin/llvm-ar"
        export "CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER=$ndk_bin/aarch64-linux-android23-clang"
    else
        export "CC_$env_target=$tools/cc" "AR_$env_target=$tools/ar"
    fi
    cargo build --release --target "$target" --config "$PATCH_CFG"
    python3 - "$arch" "target/$target/release/plugin" "$out/jarvis-plugin-$arch.zip" <<'PY'
import hashlib, json, os, sys, zipfile
arch, binary, path = sys.argv[1:]
manifest = json.load(open("plugin.json", encoding="utf-8"))
manifest["arch"] = arch
with zipfile.ZipFile(path, "w", zipfile.ZIP_DEFLATED) as z:
    z.writestr("plugin.json", json.dumps(manifest, ensure_ascii=False))
    z.write(binary, manifest["main"])
print(f"BUILT {arch}: bin={os.path.getsize(binary)}B zip={os.path.getsize(path)}B sha256={hashlib.sha256(open(path,'rb').read()).hexdigest()}")
PY
done
echo RADIO_RUST_BUILD_OK
