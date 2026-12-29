#!/usr/bin/env bash
set -euo pipefail

PS5LM_DIR="${PS5LM_DIR:-/srv/fast/src/PS5LM}"
LLAMA_DIR="${LLAMA_DIR:-/srv/fast/src/llama-b13792}"
V12_DIR="${V12_DIR:-$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)}"
SDK50_DIR="${SDK50_DIR:-/srv/fast/src/ps5-payload-sdk-v050}"
BUILDER_IMAGE="${BUILDER_IMAGE:-ps5-builder:trixie}"
BUILD_JOBS="${BUILD_JOBS:-$(nproc)}"

echo "=== START PS5Mesh RPC v12 BUILD $(date -Is) ==="

podman run --rm --network=host \
  -v "$PS5LM_DIR:/work" \
  -v "$LLAMA_DIR:/llama" \
  -v "$V12_DIR:/v12" \
  -v "$SDK50_DIR:/sdk50" \
  -w /v12 \
  -e BUILD_JOBS="$BUILD_JOBS" \
  -e CMAKE_BUILD_PARALLEL_LEVEL="$BUILD_JOBS" \
  "$BUILDER_IMAGE" \
  bash -c '
    set -euo pipefail
    export LC_ALL=C
    export PATH=/usr/lib/llvm-19/bin:$PATH
    export LLVM_CONFIG=/usr/bin/llvm-config-19

    root=/work
    vk=$root/.deps/native-ci-src/PS5_Vulkan
    sdk=$vk/.deps/native/ps5-payload-sdk
    sdk_fork=$root/.deps/native-ci-src/PS5_PayloadSDK
    radv=$vk/.deps/native/radv-release
    archive=$radv/lib/libvulkan_radeon.ps5.a
    tool=$vk/build/runtime-shim/ps5-native-tool
    headers=/v12/headers
    out=/v12/build
    obj=$out/obj

    export PS5_PAYLOAD_SDK=$sdk PS5_VULKAN_ROOT=$vk
    mkdir -p "$out" "$obj" "$out/stubs"

    # clang resource-dir shim
    builtins=$(clang --print-file-name=libclang_rt.builtins.a)
    [ -f "$builtins" ] || builtins="$(clang --print-resource-dir)/lib/linux/libclang_rt.builtins-x86_64.a"
    shim=/v12/clang-shim
    mkdir -p "$shim/resource/lib/linux"
    ln -sf "$builtins" "$shim/resource/lib/linux/libclang_rt.builtins-x86_64.a"
    printf "#!/bin/sh\n[ \"\$1\" = --print-resource-dir ] && { echo \"%s\"; exit 0; }\nexec clang \"\$@\"\n" "$shim/resource" > "$shim/clang"
    chmod +x "$shim/clang"

    # Vulkan & SPIR-V headers isolated from host libc
    if [ ! -f "$headers/include/vulkan/vulkan.hpp" ]; then
      mkdir -p "$headers/include" "$headers/cmake"
      cp -r /usr/include/vulkan /usr/include/vk_video /usr/include/spirv "$headers/include/"
      cat > "$headers/cmake/SPIRV-HeadersConfig.cmake" <<EOC
add_library(SPIRV-Headers::SPIRV-Headers INTERFACE IMPORTED)
set_target_properties(SPIRV-Headers::SPIRV-Headers PROPERTIES INTERFACE_INCLUDE_DIRECTORIES "$headers/include")
set(SPIRV-Headers_FOUND TRUE)
EOC
    fi

    echo "=== 1. Configure & build llama-b13792 ggml + vulkan + rpc (12 cores) ==="
    flags="-DSUBPROCESS_HAVE_CWD=0 -I$headers/include"
    cxxflags="$flags -fexceptions -fcxx-exceptions -frtti"
    cmake -S /llama -DLLAMA_OPENSSL=OFF -DLLAMA_BUILD_COMMON=OFF -DLLAMA_BUILD_TESTS=OFF -DLLAMA_BUILD_EXAMPLES=OFF -DLLAMA_BUILD_TOOLS=OFF -DLLAMA_BUILD_SERVER=OFF -B "$out/ggml" -G Ninja \
      -DCMAKE_TOOLCHAIN_FILE="$root/ps5/app/toolchain.cmake" \
      -DCMAKE_BUILD_TYPE=Release \
      -DCMAKE_C_FLAGS="$flags" -DCMAKE_CXX_FLAGS="$cxxflags" \
      -DBUILD_SHARED_LIBS=OFF -DGGML_BACKEND_DL=OFF -DGGML_NATIVE=OFF -DGGML_CPU_ALL_VARIANTS=OFF \
      -DGGML_SSE42=ON -DGGML_AVX=ON -DGGML_AVX2=ON -DGGML_FMA=ON -DGGML_F16C=ON -DGGML_BMI2=ON -DGGML_AVX512=OFF \
      -DGGML_OPENMP=OFF -DGGML_CCACHE=OFF -DGGML_VULKAN=ON -DGGML_RPC=ON -DGGML_RPC_RDMA=OFF \
      -DVulkan_INCLUDE_DIR="$headers/include" -DVulkan_LIBRARY="$archive" \
      -DVulkan_GLSLC_EXECUTABLE="$(command -v glslc)" -DSPIRV-Headers_DIR="$headers/cmake" \
      -DMATH_LIBRARY=SceLibcInternal
    cmake --build "$out/ggml" --target ggml ggml-base ggml-cpu ggml-vulkan ggml-rpc -j 12

    echo "=== 2. Build patched SDK platform library, compat, CRT, and main.cpp ==="
    heap=$out/sdk-heap
    rm -rf -- "$heap"
    mkdir -p "$heap/src" "$heap/include/ps5platform"
    sdk_rev=$(<"$sdk/.ps5-sdk-revision")
    git -C "$sdk_fork" archive "$sdk_rev" Makefile.inc include platform | tar -x -C "$heap/src"
    for p in "$root"/patches/sdk/*.patch; do
      patch -s -p1 --fuzz=0 --no-backup-if-mismatch -d "$heap/src" -i "$p"
    done
    make -s -j 12 -C "$heap/src/platform" build/ps5/libps5platform.a
    cp "$heap/src/platform/build/ps5/libps5platform.a" "$heap/libps5platform.a"
    cp "$heap/src/platform/include/ps5platform/"*.h "$heap/include/ps5platform/"

    "$root/ps5/app/ps5cc" -O2 -c "$root/ps5/app/compat_app.c" -o "$obj/compat_app.o"
    rm -f "$obj/libps5app_compat.a"
    "$sdk/bin/llvm-ar" rcs "$obj/libps5app_compat.a" "$obj/compat_app.o"
    "$root/ps5/app/ps5cxx" -std=c++20 -O3 -fno-exceptions -fno-rtti -I "$heap/include" -c "$vk/tooling/native/app_crt.cpp" -o "$obj/app_crt.o"
    "$root/ps5/app/ps5cxx" -std=c++20 -O3 -fexceptions -fcxx-exceptions -I "$heap/include" -c "$root/ps5/app/cpp_runtime.cpp" -o "$obj/app_cpp_runtime.o"
    "$root/ps5/app/ps5cxx" -std=c++20 -O3 -fexceptions -fcxx-exceptions -frtti -I "$heap/include" -I "$headers/include" -I /llama/ggml/include -c /v12/main.cpp -o "$obj/main.o"

    echo "=== 3. Build AGC stubs & link eboot.bin ==="
    agc_imports=$("$sdk/bin/llvm-nm" -u "$archive" 2>/dev/null | awk "{print \$2}" | grep "^sceAgc" | sort -u)
    for lib in libSceAgc libSceAgcDriver; do
      stub_c="$out/stubs/${lib}.c"
      : > "$stub_c"
      for name in $agc_imports; do
        case $lib:$name in
          libSceAgcDriver:sceAgcDriver*) echo "void $name(void) {}" >> "$stub_c" ;;
          libSceAgc:sceAgcDriver*) ;;
          libSceAgc:*) echo "void $name(void) {}" >> "$stub_c" ;;
        esac
      done
      "$root/ps5/app/ps5cc" -O2 -fPIC -c "$stub_c" -o "$obj/${lib}_stub.o"
      "$sdk/bin/prospero-lld" --shared -soname "$lib.prx" -o "$out/stubs/$lib.so" "$obj/${lib}_stub.o"
    done

    source "$vk/tools/radv-link.sh"
    PS5_CLANG="$shim/clang" radv_link_recipe "$vk" "$sdk" "$archive"
    # Swap stock libps5platform.a for our freshly patched build (heap + threads + shm + exec top-down direct memory)
    for i in "${!radv_link_inputs[@]}"; do
      if [ "${radv_link_inputs[$i]}" = "$sdk/target/lib/libps5platform.a" ]; then
        radv_link_inputs[$i]="$heap/libps5platform.a"
      fi
    done

    clean_flags=()
    for f in "${radv_link_flags[@]}"; do
      case $f in --defsym=getaddrinfo=*|--defsym=freeaddrinfo=*) ;; *) clean_flags+=("$f") ;; esac
    done

    mapfile -t libs < <(find "$out/ggml" -name "*.a" | sort)
    "$sdk/bin/prospero-lld" "${radv_linker_script[@]}" --eh-frame-hdr "${clean_flags[@]}" \
      --version-script "$vk/tooling/native/app-symbols.map" --exclude-libs=ALL \
      -e _start -o "$out/llvm-pie.elf" \
      "$obj/app_crt.o" "$obj/app_cpp_runtime.o" "$obj/main.o" \
      --start-group "${libs[@]}" "$obj/libps5app_compat.a" --end-group \
      "$out/stubs/libSceAgc.so" "$out/stubs/libSceAgcDriver.so" \
      "${radv_link_inputs[@]}" \
      --as-needed "$sdk"/target/lib/*.so

    "$tool" link --in "$out/llvm-pie.elf" --out "$out/eboot.elf" \
      --stub-dir "$sdk/target/lib" --stub "$out/stubs/libSceAgc.so" \
      --stub "$out/stubs/libSceAgcDriver.so" --module-sdk 0x02000009 \
      --companion-sdk 0x08050001 --file-name eboot.elf

    app="$out/title/PPSA99590"
    rm -rf -- "$app"
    mkdir -p "$app/sce_sys" "$app/sce_module"
    "$tool" self --sign --in "$out/eboot.elf" --out "$app/eboot.bin" --magic 0x1D3D154F
    cp /v12/param.json "$app/sce_sys/param.json"
    cp "$root/ps5/app/sce_sys/icon0.png" "$app/sce_sys/"
    [ -f "$root/ps5/app/sce_sys/pic0.dds" ] && cp "$root/ps5/app/sce_sys/pic0.dds" "$app/sce_sys/" || true
    [ -f "$root/ps5/app/sce_sys/pic1.dds" ] && cp "$root/ps5/app/sce_sys/pic1.dds" "$app/sce_sys/" || true
    cp "$vk/runtime/libc.prx" "$app/sce_module/libc.prx"
    chmod 755 "$app/eboot.bin" "$app/sce_module/libc.prx"

    # Build remote launcher payload launch-PPSA99590.elf using fw 14.23 SDK (/sdk50)
    PS5_PAYLOAD_SDK=/sdk50 /sdk50/bin/prospero-clang -Wall -Werror -O2 -DTITLE_ID="\"PPSA99590\"" \
      -o "$out/launch-PPSA99590.elf" "$root/ps5/app/launch_app.c" -lSceSystemService -lSceUserService

    echo "=== BUILD SUCCESS ==="
    ls -lh "$app/eboot.bin" "$app/sce_module/libc.prx" "$out/launch-PPSA99590.elf"
  '
echo "=== ALL DONE $(date -Is) ==="
