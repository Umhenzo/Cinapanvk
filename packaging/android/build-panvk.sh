#!/usr/bin/env bash
# Builds and stages the Android AdrenoTools loader hooks and the pinned PanVK ICD.
set -euo pipefail

repo_root="$(git rev-parse --show-toplevel)"
out="${CINNABAR_ANDROID_OUT:-$repo_root/target/android}"
libs="${CINNABAR_ANDROID_LIB_DIR:-$out/stage/lib/arm64-v8a}"
sdk="${ANDROID_HOME:?set ANDROID_HOME to the Android SDK}"
ndk="${ANDROID_NDK_HOME:-$sdk/ndk/28.2.13676358}"
abi=arm64-v8a
work="$out/panvk-build"
source_dir="$work/libadrenotools"
build_dir="$work/libadrenotools-build"
driver_zip="$work/Mesa-PanVK-Android-v26.3.1-795ca7ff-adrenotools.zip"

adrenotools_revision=8fae8ce254dfc1344527e05301e43f37dea2df80
driver_url=https://github.com/zenithblue-oss/panvk-kbase-android/releases/download/panvk-kbase-v26.3.1/Mesa-PanVK-Android-v26.3.1-795ca7ff-adrenotools.zip
driver_zip_sha256=7e2e9987bbebefb06f52b2570e61e6208503d4d3a10a395b97aea9b6e1fad9e4
driver_library_sha256=62c2b3f98ca987d5ab50b6f01e2d2c1c5b3ee995fe93666aa5da9415f65c3348

mkdir -p "$libs" "$work"
if [[ ! -d "$source_dir/.git" ]]; then
    git clone https://github.com/bylaws/libadrenotools.git "$source_dir"
fi
git -C "$source_dir" fetch --tags origin
git -C "$source_dir" checkout --detach "$adrenotools_revision"
git -C "$source_dir" submodule sync --recursive
git -C "$source_dir" submodule update --init --recursive

cmake -S "$source_dir" -B "$build_dir" -G Ninja \
    -DCMAKE_TOOLCHAIN_FILE="$ndk/build/cmake/android.toolchain.cmake" \
    -DANDROID_ABI="$abi" \
    -DANDROID_PLATFORM=android-29 \
    -DANDROID_STL=c++_shared \
    -DCMAKE_ANDROID_STL_TYPE=c++_shared \
    -DCMAKE_CXX_STANDARD=20 \
    -DCMAKE_BUILD_TYPE=Release \
    -DBUILD_SHARED_LIBS=ON
cmake --build "$build_dir" --parallel

for library in \
    libadrenotools.so \
    libmain_hook.so \
    libhook_impl.so \
    libfile_redirect_hook.so \
    libgsl_alloc_hook.so; do
    source_library="$(find "$build_dir" -type f -name "$library" -print -quit)"
    if [[ -z "$source_library" ]]; then
        echo "AdrenoTools build did not produce $library" >&2
        exit 1
    fi
    install -m 0755 "$source_library" "$libs/$library"
done

curl --fail --location --retry 3 --output "$driver_zip" "$driver_url"
echo "$driver_zip_sha256  $driver_zip" | sha256sum --check --status
unzip -p "$driver_zip" libvulkan_panfrost.so > "$libs/libvulkan_panfrost.so"
echo "$driver_library_sha256  $libs/libvulkan_panfrost.so" | sha256sum --check --status

printf 'PanVK driver bundle staged in %s\n' "$libs"
