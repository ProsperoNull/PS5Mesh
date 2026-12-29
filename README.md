# PS5Mesh: Zero-Restart PlayStation 5 Direct-Memory Reclamation & RPC v12 Compute

**Fixing the ~4–5 GiB post-unload VRAM trap in PlayStation 5 RADV Vulkan compute (`PS5_Mesa`, `PS5_PayloadSDK`, and `llama.cpp` `ggml-rpc`), enabling infinite zero-restart model swaps and native FW 14.23 RPC v12 + DFlash-2 multi-GPU inference.**

<p align="center">
  <img src="assets/dmem-before-after.svg" alt="PS5 Physical Direct-Memory Pool Before vs. After Unload" width="100%">
</p>

## What Is This? (In Plain English)

A PlayStation 5 has **16 GB of very fast GPU memory (`448 GB/s`)**, roughly the same memory bandwidth as a desktop RTX 5060 Ti. Using `llama.cpp`, a jailbroken PS5 can act as an extra GPU over your home network, teaming up with desktop GPUs to run large local AI models that won't fit on a single PC card.

**The problem:** Previously, unloading an AI model on the PS5's open-source Vulkan driver stranded **1 GB to 5+ GB of memory**. The memory was technically free, but tiny long-lived driver buffers and thread stacks had landed right in the middle of it (like leaving a few cars parked across the middle of an empty lot so no big truck can pull in). Switching models meant **closing and relaunching the PS5 app every time**.

**What `PS5Mesh` fixes:** We found all four places leaving those small objects in the middle of memory and packed them cleanly against the far ceiling instead. That leaves **`12.16 GB` (`99.76%` of the pool)** as one unbroken block after every unload:
- **100 back-to-back AI model swaps** on a single PS5 (FW `14.23`) with **zero app restarts** and **`0.00 MiB` of memory drift**.
- **Seamless 30B multi-GPU hot-swapping** right on the same live PS5 session (`8.91 GB` streamed to the PS5 alongside an RTX 5060 Ti and RTX 2070 at **`16.09 tokens/sec`**), then cleanly unloaded back to `99.13%` free.

Everything below gives the low-level hardware breakdown, upstream C/C++ patches, raw benchmarks, and step-by-step instructions to run it on your own console.

---

## Summary of Results

On jailbroken PlayStation 5 consoles running Mesa RADV (`PS5_Mesa` + `PS5_PayloadSDK`), OrbisOS grants a homebrew title a **`12,480 MiB` (`12.19 GiB`)** unified GDDR6 direct-memory pool (`448 GB/s`). Previously, unloading an LLM in place left **`1.07 GiB` to `5.24 GiB`** of that pool unusable (`PS5LM` documents `11.01 GiB → 5.77 GiB` after a single 27B run), forcing both standalone PS5LM and PS5LM Fleet workers to kill and relaunch the console title via `LoadExec` between models.

By instrumenting the live console with a **16 KiB recursive OrbisOS direct-memory partition walker** (`sceKernelAvailableDirectMemorySize`), we isolated **four independent causes across three upstream codebases** and fixed all four in ~250 lines of C/C++:

| Metric | Before (Unpatched) | After (`PS5Mesh` Patches) |
|---|---|---|
| **Usable contiguous pool after 1× 0.5B (`-c 32768`)** | `11,389.0 MiB` (`-1,069 MiB` trapped across 55 holes) | **`12,450.6 MiB`** (`99.76%` in single `HOLE 0`) |
| **Usable contiguous pool after 1× 26B–27B model** | `5,908–8,506 MiB` (`-3.95` to `-5.24 GiB` trapped) | **`12,371.8 MiB`** after **`8.91 GB`** 30B shard (`99.13%`) |
| **100 consecutive full-GPU model swaps (zero restarts)** | Fails / requires `LoadExec` title restart | **`100 / 100` verified, `0` restarts, `+0.00 MiB` drift** |
| **Idle RADV driver VRAM after session close** | Retained `prealloc` / staging / zombie BOs | **`1.53 MiB`** flat across all 100 swaps |
| **Upstream `PS5_PayloadSDK` host unit test suite** | Baseline | **`199 / 199` checks pass** (`-Wall -Wextra -Werror`) |
| **Firmware & `llama.cpp` wire compatibility** | Public `PS5LM` targets FW `7.00–13.60` (RPC v8/v10) | **Native PS5 FW `14.23`** (`0x14230000`) + **RPC v12.0.0** (`b13792+`) |
| **30B + `DFlash-2` multi-GPU (RTX 5060 Ti + RTX 2070 + PS5)** | Incompatible with public RPC v8/v10 builds | **`16.09 tok/s`** warm (Wi-Fi) / **`65.56 tok/s`** pp & **`889 Mbps`** load (`1 GbE`) |
| **26B MoE (`gemma-4-26B-A4B`) multi-GPU over direct `1 GbE`** | `1.23–2.22 tok/s` over Wi-Fi (RTT-bound) | **`35.17 tok/s`** warm (`0.119 ms` RTT, `99.72%` reclaimed on swap) |

---

## Root-Cause Analysis (16 KiB Hardware X-Ray)

Running our recursive `sceKernelAvailableDirectMemorySize()` walker immediately after unloading a single `Qwen2.5-0.5B-Instruct-Q4_K_M` (`-c 32768 -ctk f16 -ctv f16 -fa on`) session on an **unpatched** PS5 FW 14.23 build revealed that **99.8% of the model and KV cache had actually been freed** (`radv_drv = 2.45 MiB`, `total_free = 12,449.5 MiB`), yet `vk_free` and `largest` dropped to **`11,389.0 MiB`** (`-1,069 MiB` trapped):

```text
[dmem-map] after_client_23 | pool=12480.0MiB vk_free=11389.0MiB radv_avail=11389.0MiB radv_drv=2.45MiB
                             holes=55 total_free=12449.5MiB largest=11389.0MiB
  HOLE 16 [  23.95 ..   397.75 MiB] (  373.80 MiB)  <-- freed model weights (trapped)
  PINNED  [ 397.75 ..   397.95 MiB] (    0.20 MiB)  <-- 4x 16 KiB RADV shader BOs (64 KiB aligned)
  HOLE 20 [ 397.95 ..  1082.25 MiB] (  684.30 MiB)  <-- freed KV cache (trapped)
  PINNED  [1082.25 ..  1088.27 MiB] (    6.02 MiB)  <-- 3x 2 MiB cached pthread stacks (threads.c!)
  PINNED  [1088.31 ..  1090.95 MiB] (    2.64 MiB)  <-- 33x 16 KiB RADV shader BOs (48 KiB gaps)
  HOLE 54 [1090.95 .. 12480.00 MiB] (11389.05 MiB)  <-- only upper hole reported as "free VRAM"
```

Full verbatim dumps: [bench/dmem-map-before-unpatched.txt](bench/dmem-map-before-unpatched.txt) vs. [bench/dmem-map-after-patched.txt](bench/dmem-map-after-patched.txt).

On a larger model (`gemma-4-26B` 3.75 GiB shard, or a 27B 5+ GiB model), those exact same tiny shader BOs and 2 MiB thread stacks allocate bottom-up immediately *above* the model's weights and KV cache, bisecting the 12.19 GiB physical pool at the `4–5.3 GiB` mark so that freeing the model leaves a giant lower hole that `radv_ps5_memory_available_bytes()` cannot report and large contiguous allocations cannot span.

<p align="center">
  <img src="assets/architecture-4-layer-fix.svg" alt="PS5Mesh Four-Layer Fix Stack" width="100%">
</p>

### The Four Independent Fixes

1. **`PS5_Mesa`: Top-down physical placement for small & `window32` BOs + zombie reaping** ([patches/01-ps5-mesa-direct-memory-reclamation.patch](patches/01-ps5-mesa-direct-memory-reclamation.patch))
   - `radv_ps5_platform.c`: Added `radv_ps5_find_top_hole()` / `radv_ps5_alloc_direct()` so all `window32` BOs (RADV shader binaries, descriptors, rings) and BOs `< 16 MiB` allocate **top-down from the physical ceiling (`12,480 MiB`)** while large weight/KV allocations continue bottom-up from `0`. Because `window32` GPU VAs (`0x200000000..0x300000000`) are virtual-mapped independently of physical offsets, top-down physical placement is completely safe for `window32`.
   - `radv_ps5_bo.c` & `radv_ps5_winsys.c`: Reap completed GPU-in-flight BO zombies (`radv_ps5_zombies_reap_queue`) on `heap_usage()` and `buffer_create()`, plus drain/wait on `ws->queue` and retry once on direct-memory allocation failure (`radv_ps5_zombies_drain_all`).
2. **`PS5_Mesa`: Fix `2× allocated_vram` double-count & sum free holes** ([patches/01-ps5-mesa-direct-memory-reclamation.patch](patches/01-ps5-mesa-direct-memory-reclamation.patch))
   - `radv_physical_device.c`: `radv_query_heap_info()` previously assigned `driver` to *both* `allocated_vram` and `allocated_vram_vis`, which downstream budget math summed to `2 * driver`. Setting `allocated_vram = 0; allocated_vram_vis = driver;` fixes the 2× over-reporting.
   - `radv_ps5_platform.c`: Bounded recursive summation in `radv_ps5_memory_available_bytes()` reports true total available direct memory across holes rather than only the single largest hole.
   - *(Upstream note: `PS5_Mesa` `main` landed equivalent fixes for these two accounting bugs in `75238ae4` and `5f77400d` after the older revision pinned by `PS5LM`. Top-down physical placement in Fix #1 and Fix #3 is not yet on `PS5_Mesa` or `PS5_PayloadSDK` `main`.)*
3. **`PS5_PayloadSDK`: Top-down placement for cached thread stacks, heap fallback, shm & exec** ([patches/02-ps5-payload-sdk-top-down-direct-memory.patch](patches/02-ps5-payload-sdk-top-down-direct-memory.patch))
   - Even after fixing 100% of RADV BOs, a lone **`6.00 MiB` mid-pool pin** remained at `[1064.25 .. 1070.25 MiB]`: `platform/src/threads.c` allocates `2 MiB` stacks from direct memory when `ggml-vulkan` spawns parallel shader-compile threads and permanently retains up to `STACK_CACHE = 32` freed stacks.
   - Added a shared alignment-aware `ps5p_alloc_direct_top_down()` helper in `platform/src/placement.{h,c}` and switched `threads.c`, `heap.c` (direct-memory fallback when flexible memory hits its 64 MiB reserve), `shm.c`, and `exec.c` onto it. Passes all **199 / 199** upstream `ps5-platform` host unit tests cleanly under `-Wall -Wextra -Werror`.
4. **`llama.cpp` `ggml-rpc`: Backend session recycle + PS5 TCP window tuning** ([patches/03a-llama-cpp-ggml-rpc-recycle-backend.patch](patches/03a-llama-cpp-ggml-rpc-recycle-backend.patch), [patches/03b-llama-cpp-ggml-rpc-ps5-tcp-window.patch](patches/03b-llama-cpp-ggml-rpc-ps5-tcp-window.patch))
   - `ggml-rpc.cpp`: When a client session that allocated buffers or ran compute disconnects, recycle `ggml_backend_t` (`ggml_backend_free` + `ggml_backend_dev_init`), releasing retained `ggml-vulkan` `prealloc_x`/`y`/`split_k`/staging/descriptor/command pools while preserving `vk_instance`'s warm compiled shader cache (cutting steady-state `radv_drv` in half from `3.05 MiB` → `1.53 MiB` and `holes` from `55` → `16`).
   - `transport.cpp`: Requests `512 KiB` `SO_RCVBUF`/`SO_SNDBUF` on PS5 sockets (verified via `ss -ti` `snd_wnd: 524288` on FW 14.23, confirming the kernel honors 512 KiB rather than capping at 64 KiB) with `TCP_NODELAY`. Paired with host-side `tcp_bbr` + `fq`, weight streaming over Wi-Fi reached **`346–441 Mbps` sustained (`479 Mbps` peak)** with **`0` retransmits** over `8.91 GB`.

---

## Benchmarks

### 1. 100-Consecutive-Swap Zero-Restart Stress Test

Executed on a single fat PlayStation 5 (FW 14.23) running our headless RPC v12.0.0 title (`title/main.cpp`), driven by our standalone Rust harness ([bench/ps5mesh-swap-bench](bench/ps5mesh-swap-bench)) alternating `Qwen2.5-0.5B-Instruct-Q4_K_M` (`469 MiB` weights + `~684 MiB` KV) ↔ `SmolLM2-135M-Instruct-Q8_0` (`139 MiB` weights + `~384 MiB` KV) at **`-c 32768 -ctk f16 -ctv f16 -fa on`** (100% offloaded to PS5 `RPC0`), verifying factual output and capturing a fresh kernel `[dmem-map]` snapshot after every single swap.

<p align="center">
  <img src="assets/100-swap-stability.svg" alt="100 Consecutive Full-GPU Model Swaps Stability Chart" width="100%">
</p>

```text
Swaps verified : 100/100 (100% pass, ZERO console restarts, 103 total sessions on process)
Telemetry rows : 100/100 fresh per-swap kernel direct-memory snapshots
Total duration : 711.1s (7.11s/swap avg | ~9.5s Qwen2.5 @ ~30 t/s | ~4.1s SmolLM2 @ ~62 t/s)
Largest hole   : first=12450.6 MiB | last=12450.6 MiB | min=12450.6 MiB | max=12450.6 MiB | drift=+0.00 MiB
Min vk_free    : 12452.5 MiB | Max radv_drv: 1.53 MiB | Max heap: 60.00 MiB | Min flex: 137.0 MiB
```

Full 100-row dataset: [bench/100-swap-results.csv](bench/100-swap-results.csv).

### 2. 30B Multi-GPU + `DFlash-2` Hot-Swap (Same Live PS5 Process, Zero Restarts)

Immediately after swap #103, **without restarting the PS5 title**, we loaded **`Muse-Glimmer-1.5-30B-Q4_K_P` (`18 GiB`)** + **`dflash-Muse-Glimmer-1.5-30B-Q4_0` (`1.5 GiB`, `block_size=16, n_max=7`)** across three `448 GB/s` GPUs:
- **Node A (Host):** RTX 5060 Ti 8 GB CUDA (`5,537 / 8,151 MiB`, target tail + DFlash-2 draft model)
- **Node B (1 GbE):** RTX 2070 8 GB CUDA (`6,932 / 8,192 MiB`)
- **Node C (Wi-Fi):** PlayStation 5 `12.19 GiB` RADV RPC v12.0.0 (**`8,908,844,111` bytes = `8.91 GB`** streamed over TCP BBR at `346–441 Mbps`, `479 Mbps` peak, `snd_wnd = 524,288`, `0` retransmits)

| Prompt | Cached / Prompt Tokens | Output Tokens | Prefill | Decode | DFlash-2 Acceptance (Mean Len) |
|---|---:|---:|---:|---:|---|
| Cold 64-tok prose | `0` / `167` | `64` | **`40.45 tok/s`** | `7.61 tok/s` | `27.3%` (`39/143`, len `2.70`) |
| Warm 64-tok technical | `145` / `27` | `64` | `10.15 tok/s` | **`16.09 tok/s`** | **`58.8%`** (`50/85`, len **`4.85`**) |
| Warm 200-tok Rust code | `145` / `38` | `200` | `14.40 tok/s` | **`11.11 tok/s`** | `24.2%` (`125/516`, len `2.69`) |

**Post-30B Unload & Resilience Proof (zero console restarts across 106 total sessions):**
- **Session #104 (abrupt client crash recovery):** An earlier `20,22,11` split OOM'd on the host's 8 GB RTX 5060 Ti after streaming ~6.4 GiB to the PS5 and abruptly severed the socket. The PS5 server cleanly reclaimed all ~6.4 GiB into **`HOLE 0 [2.00 .. 12,426.00 MiB] = 12,424.0 MiB` (`99.55%`)**.
- **Session #105 (clean unload of `8.91 GB` 30B shard):** After completing all three 30B + DFlash-2 prompts and unloading, the PS5 returned **`HOLE 0 [2.00 .. 12,373.75 MiB] = 12,371.75 MiB` (`12.08 GiB` = `99.13%` of the pool)**. Even when the CPU heap spiked to `182 MiB` during 30B graph setup and spilled `35.72 MiB` into direct memory, our `heap.c` top-down patch packed it cleanly at the ceiling (`[12,373.75 .. 12,480.00 MiB]`) with zero mid-pool fragmentation.
- **Session #106 (immediate hot-swap back to `Qwen2.5-0.5B`):** Loaded immediately after the 30B unload on the same live console process and generated verified output (`"100°C"`) with zero restarts.

Raw logs and timings: [bench/multi-gpu-30b-swap.txt](bench/multi-gpu-30b-swap.txt).

### 3. Direct USB 3.0 `1 GbE` vs. Wi-Fi (Breaking the MoE RTT Wall)

Connecting the PS5 directly to the host PC over a dedicated USB 3.0 Gigabit Ethernet adapter (`1000Mb/s Full Duplex`, `0.118–0.119 ms` min RTT, `0` retransmits, `0.0%` `rwnd_limited`) produced two major results across back-to-back zero-restart swaps:

| Workload (RTX 5060 Ti + RTX 2070 + PS5) | Wi-Fi (`~7.7 ms` RTT) | Direct USB 2.0 (`480M` cap) | Direct USB 3.0 `1 GbE` (`0.12 ms` RTT) |
|---|---|---|---|
| **`gemma-4-26B-A4B` (26B MoE, `3.76 GB` on PS5) warm decode** | `1.23–2.22 tok/s` | n/a | **`35.17 tok/s`** (`21.27` cold, `31.78` pp) |
| **`Muse-Glimmer-1.5-30B + DFlash-2` (`8.91 GB`) weight transfer** | `346–479 Mbps` | `372 Mbps` (`262.8s` wall) | **`889 Mbps` delivery / `969 Mbps` BBR peak (`135.1s` wall)** |
| **`glimmer-4bit` cold prefill (64-tok prompt)** | `40.45 tok/s` | `30.20 tok/s` | **`65.56 tok/s`** (`14.08 tok/s` decode) |
| **`glimmer-4bit` warm 64-tok (same prompt, `42/133` draft)** | n/a | `7.73 tok/s` (`11.6s`) | **`12.19 tok/s`** (`7.8s`, `+58%`) |
| **`glimmer-4bit` warm 200-tok Rust (same prompt, `135/431` draft)** | `11.11 tok/s` | `10.91 tok/s` (`21.2s`) | **`14.23 tok/s`** (`15.8s`, `+30%`) |

- **Why MoE jumped 16x–28x:** Over Wi-Fi (`~7.7 ms` RTT), un-drafted MoE models (`gemma-4-26B-A4B`) stall on synchronous per-layer RPC round-trips. Dropping RTT to `0.119 ms` over direct `1 GbE` eliminated the RTT wall completely (`35.17 tok/s` warm) and unloaded cleanly back to **`HOLE 0 = 12,445.38 MiB` (`99.72%`, `radv_drv = 1.19 MiB`)** before hot-swapping straight into `glimmer-4bit` with zero console restarts.
- **Why USB 3.0 beat USB 2.0 on `DFlash-2` too:** Across 3 prompts, `DFlash-2` returned `123.7 MB` of target feature tensors from the PS5 back to the host. Half-duplex USB 2.0 (`480M`) bottlenecked both bulk loading (`372 Mbps`) and feature return; moving the same ASIX AX88179 adapter to a USB 3.0 (`5000M`) port doubled cold load throughput to `889 Mbps` (`969 Mbps` BBR peak) and boosted both prefill (`65.56 tok/s`) and decode (`14.23 tok/s`).

---

## Honest Limitations & Negative Results

- **Wi-Fi vs. wired Ethernet matters hugely for MoE models:** Running `gemma-4-26B-A4B` (`3.76 GB` shard on PS5) over Wi-Fi RTT was limited to `1.23–2.22 tok/s` (warm prefill `3.87–5.24 tok/s`). Over direct wired `1 GbE` (`0.119 ms` min RTT), the exact same model jumped to **`35.17 tok/s`** warm. If you must stay on Wi-Fi, dense models paired with multi-token verification (`DFlash-2`) amortize the network round-trip much better (`11.1–16.1 tok/s`).
- **OrbisOS title `/data` write throttle:** Direct POSIX writes from a title to `/data` hit OrbisOS throttling (~1.2–2 MB/s after ~1.4–2 GB, and heavy latency penalties under high-frequency `fflush()`). Local RPC disk caching (`-c`) is intentionally disabled in `title/main.cpp` in favor of direct-to-VRAM BBR streaming, and `[dmem-map]` logging is buffered to a single flush per real model unload.
- **Ceiling high-water mark for host heap:** The first time a process compiles a much larger model (e.g. stepping from 0.5B to 30B), `dlmalloc` retains some ceiling-packed direct-memory segments (`12,450.6 → 12,371.8 MiB`, `-78.8 MiB` at the ceiling). Because these stay strictly above `HOLE 0`, they do not fragment the main arena and remain bounded by the largest model run.
- **Single-console verification so far:** All measurements above were collected on one fat PS5 running FW 14.23. Independent verification on other PS5 units and firmware versions (7.00–14.23) is welcomed. Open an issue or PR with your `100-swap-results.csv`.

---

## Repository Layout

```text
PS5Mesh/
├── patches/
│   ├── 01-ps5-mesa-direct-memory-reclamation.patch       # MIT (for mihawk-99/PS5_Mesa)
│   ├── 02-ps5-payload-sdk-top-down-direct-memory.patch   # GPL-3.0-or-later (for mihawk-99/PS5_PayloadSDK)
│   ├── 03a-llama-cpp-ggml-rpc-recycle-backend.patch      # MIT (for ggml-org/llama.cpp)
│   └── 03b-llama-cpp-ggml-rpc-ps5-tcp-window.patch       # MIT (for ggml-org/llama.cpp)
├── title/
│   ├── main.cpp                                          # Headless PS5 RPC v12.0.0 worker + 16 KiB dmem walker
│   ├── param.json                                        # Isolated title metadata (PPSA99590)
│   ├── icon0.png                                         # Custom 512x512 PS5Mesh home-screen icon
│   └── build_ps5mesh.sh                                  # Reproducible container build script
├── bench/
│   ├── ps5mesh-swap-bench/                               # Standalone Rust 100-swap verification harness
│   ├── dmem-map-before-unpatched.txt                     # Raw unpatched 16 KiB hardware hole map
│   ├── dmem-map-after-patched.txt                        # Raw patched 16 KiB hole map at swap #100
│   ├── 100-swap-results.csv                              # Full 100-swap per-iteration telemetry
│   └── multi-gpu-30b-swap.txt                            # 30B glimmer-4bit + DFlash-2 & post-unload proof
└── assets/                                               # Vector SVG figures rendered directly from telemetry
```

---

## Installing & Running on Your Own PS5

**How it works in one sentence:** You build a lightweight headless PS5 app (`PPSA99590`), copy it to your jailbroken PS5 over FTP, launch it, and point `llama.cpp` on your PC at the PS5's local IP address so your PC can offload AI layers straight onto the PS5's GPU.

Everything here runs in an **isolated title slot (`PPSA99590`)** so it will not overwrite or conflict with existing `PS5LM` (`PPSA99575`), `PS5LM Plus` (`PPSA99581`), or `PS5SD` (`PPSA99576`) installations.

### Prerequisites
- **PlayStation 5 on jailbreakable firmware (`7.00`–`14.23`, built and verified live on FW `14.23`)** with:
  - `ftpsrv` running on port `2121`
  - `elfldr` running on port `9021` (optional, for hands-free remote launches)
  - A homebrew launcher / mounter (e.g., ShadowMount Plus / Itemzflow)
- **Why FW `14.23` needs this setup:** Public `PS5LM` / `PS5LM Fleet` releases target firmware `7.00–13.60` and older `llama.cpp` (`b11827`, RPC v8/v10). `PS5Mesh` builds a native **FW `14.23`** (`0x14230000`) worker linked directly against current **`llama.cpp` `b13792+` (RPC v12.0.0 + `DFlash-2`)**:
  - `eboot.bin` is linked with `--module-sdk 0x02000009 --companion-sdk 0x08050001` so it boots cleanly on FW `14.23` as well as earlier firmwares.
  - `launch-PPSA99590.elf` is compiled with `ps5-payload-dev/sdk` `master` (`SDK50_DIR`, which adds `0x14230000` CRT support) so `elfldr :9021` can launch the title remotely on FW `14.23`.
  - FW `14.23`'s TCP stack was verified live to honor **`512 KiB` `SO_RCVBUF`/`SO_SNDBUF`** (`ss -ti` `snd_wnd: 524288`), allowing `346–479 Mbps` direct-to-VRAM streaming over Wi-Fi with TCP BBR.
- **Linux host** (x86_64) with `podman` or `docker`, `git`, `cargo` (for the Rust benchmark harness), and `llama.cpp` (`b13792` or newer) built with `-DGGML_RPC=ON`.

### Step 1: Clone Dependencies & Apply Patches

```bash
# 1. Clone PS5LM (brings in PS5_Vulkan, PS5_Mesa, PS5_PayloadSDK build setup) and llama.cpp
git clone https://github.com/cobanov/PS5LM.git /path/to/PS5LM
git clone https://github.com/ggml-org/llama.cpp.git /path/to/llama.cpp
git -C /path/to/llama.cpp checkout b13792   # or newer RPC v12 revision

# 2. Apply Patch 1 to PS5_Mesa (RADV top-down BOs, zombie reap, 2x budget fix)
git -C /path/to/PS5LM/.deps/native-ci-src/PS5_Mesa apply \
  /path/to/PS5Mesh/patches/01-ps5-mesa-direct-memory-reclamation.patch

# 3. Install Patch 2 into PS5LM's SDK patch queue (PS5_PayloadSDK top-down stacks/heap/shm/exec)
cp /path/to/PS5Mesh/patches/02-ps5-payload-sdk-top-down-direct-memory.patch \
  /path/to/PS5LM/patches/sdk/0006-platform-top-down-direct-memory.patch

# 4. Apply Patches 3a + 3b to llama.cpp (session backend recycle + 512 KiB PS5 TCP window)
git -C /path/to/llama.cpp apply \
  /path/to/PS5Mesh/patches/03a-llama-cpp-ggml-rpc-recycle-backend.patch \
  /path/to/PS5Mesh/patches/03b-llama-cpp-ggml-rpc-ps5-tcp-window.patch
```

Rebuild `libvulkan_radeon.ps5.a` inside `PS5_Vulkan` after applying Patch 1 (an incremental `ninja` rebuild of `PS5_Mesa` takes ~5 seconds once the base RADV build exists). For **FW 14.23** remote launching, make sure `SDK50_DIR` contains `ps5-payload-dev/sdk` `master` (with `0x14230000` CRT support).

### Step 2: Build the PS5 RPC v12 Title (`PPSA99590`)

```bash
PS5LM_DIR=/path/to/PS5LM \
LLAMA_DIR=/path/to/llama.cpp \
V12_DIR=/path/to/PS5Mesh/title \
SDK50_DIR=/path/to/ps5-payload-sdk \
  bash title/build_ps5mesh.sh
```

This produces:
- `title/build/title/PPSA99590/eboot.bin`: signed FSELF headless RPC v12.0.0 worker
- `title/build/title/PPSA99590/sce_module/libc.prx`: clean-room runtime
- `title/build/title/PPSA99590/sce_sys/param.json` + icons
- `title/build/launch-PPSA99590.elf`: optional remote launcher payload for `elfldr :9021`

### Step 3: Deploy & Launch on Your PS5

1. **Upload the title folder via FTP (`ftpsrv :2121`)** to `/data/homebrew/PPSA99590/`:
   ```bash
   PS5_IP=192.168.1.50
   # Upload eboot.bin, sce_module/libc.prx, and sce_sys/param.json (plus icon0.png)
   curl --ftp-create-dirs -T title/build/title/PPSA99590/eboot.bin \
     "ftp://$PS5_IP:2121/data/homebrew/PPSA99590/eboot.bin" --quote "SITE CHMOD 755 /data/homebrew/PPSA99590/eboot.bin"
   curl --ftp-create-dirs -T title/build/title/PPSA99590/sce_module/libc.prx \
     "ftp://$PS5_IP:2121/data/homebrew/PPSA99590/sce_module/libc.prx" --quote "SITE CHMOD 755 /data/homebrew/PPSA99590/sce_module/libc.prx"
   curl --ftp-create-dirs -T title/build/title/PPSA99590/sce_sys/param.json \
     "ftp://$PS5_IP:2121/data/homebrew/PPSA99590/sce_sys/param.json"
   curl --ftp-create-dirs -T title/build/title/PPSA99590/sce_sys/icon0.png \
     "ftp://$PS5_IP:2121/data/homebrew/PPSA99590/sce_sys/icon0.png"
   ```
2. **Set the listen address** in `/data/PS5LM/rpc-v12.txt` (one line, e.g. `192.168.1.50:30054`, or omit to bind `0.0.0.0:30054`):
   ```bash
   printf '%s:30054\n' "$PS5_IP" | curl --ftp-create-dirs -T - "ftp://$PS5_IP:2121/data/PS5LM/rpc-v12.txt"
   ```
3. **Mount & launch:**
   - Mount `/data/homebrew/PPSA99590` with ShadowMount (or your homebrew mounter) and open **PS5Mesh RPC v12** from the PS5 home screen, **or** launch hands-free over the network via `elfldr`:
     ```bash
     nc -N "$PS5_IP" 9021 < title/build/launch-PPSA99590.elf
     ```
   - Watch the PS5 notification toast (`PS5Mesh RPC v12 READY: ... (12.2 GiB RADV)`) or inspect live logs over FTP:
     ```bash
     curl -s "ftp://$PS5_IP:2121/data/PS5LM/rpc-v12.log" | tail -n 30
     ```
   - To exit cleanly without killing the app: upload an empty file to `/data/PS5LM/quit-v12`.

### Step 4: Connect `llama.cpp` From Your Desktop / Multi-GPU Host

1. **Enable TCP BBR + `fq` on your Linux host** (prevents Cubic Wi-Fi receive-window stalls and pushes PS5 weight streaming to `340–479 Mbps`):
   ```bash
   sudo sysctl -w net.core.default_qdisc=fq net.ipv4.tcp_congestion_control=bbr
   ```
2. **Run a single model 100% on the PS5:**
   ```bash
   llama-completion --rpc 192.168.1.50:30054 -dev RPC0 -ngl 99 \
     -m Qwen2.5-0.5B-Instruct-Q4_K_M.gguf -c 32768 -fa on -p "Water boils at"
   ```
3. **Pool the PS5 with desktop GPUs + `DFlash-2` speculative decoding:**
   ```bash
   llama-server --rpc 192.168.1.50:30054,192.168.1.51:50052 \
     -m Muse-Glimmer-1.5-30B-Q4_K_P.gguf \
     -md dflash-Muse-Glimmer-1.5-30B-Q4_0.gguf \
     --spec-type draft-dflash2 --device-draft CUDA0 --gpu-layers-draft 99 --spec-draft-n-max 7 \
     --fit off -ngl 99 --tensor-split 28,21,4 -c 32768 -ctk q8_0 -ctv q8_0 -fa on
   ```
   *(Tip: pass `--fit off` with an explicit `--tensor-split` so `llama.cpp` skips slow remote probe passes over Wi-Fi and places the largest weight shard on the PS5's `12.16 GiB` pool while keeping draft/compute headroom on your host CUDA GPU.)*

### Step 5: Reproduce the 100-Swap Benchmark

```bash
cd bench/ps5mesh-swap-bench
cargo build --release
PS5_HOST=192.168.1.50 \
LLAMA_BIN=/path/to/llama-completion \
MODEL_A=/path/to/Qwen2.5-0.5B-Instruct-Q4_K_M.gguf \
MODEL_B=/path/to/SmolLM2-135M-Instruct-Q8_0.gguf \
  ./target/release/ps5mesh-swap-bench 100 ./100-swap-results.csv
```

---

## Upstream Credits & Licensing

This work builds directly on top of the PS5 Vulkan and inference ecosystem created by:
- **Mihawk-99** (`PS5_Mesa`, `PS5_Vulkan`, `PS5_PayloadSDK`)
- **BlackBearReloaded** (clean-room PS5 runtime foundations)
- **cobanov** (`PS5LM`, whose `docs/CONSOLE.md` documented the `11.01 → 5.77 GiB` memory loss)
- **john-tornblom** (`ps5-payload-dev/sdk`, `elfldr`, `ftpsrv`)
- **ggml-org** (`llama.cpp`, `ggml-vulkan`, `ggml-rpc`, and `DFlash-2`)

Each patch matches its upstream project's license; see [LICENSE](LICENSE).

---

## Support

If these patches saved you from `LoadExec` title restarts or helped your multi-GPU rig and you want to help fund additional test hardware (GPUs, 2.5/10GbE networking, and console/handheld test nodes): [ko-fi.com/prosperonull](https://ko-fi.com/prosperonull).
