// SPDX-License-Identifier: GPL-3.0-or-later
// Minimal headless PS5 ggml-rpc-server v12.0.0 title (PPSA99590) with DirectMemory hole telemetry
#include "ggml-backend.h"
#include "ggml-rpc.h"
#include "ps5platform/heap.h"

#include <algorithm>
#include <atomic>
#include <cerrno>
#include <cinttypes>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <fstream>
#include <pthread.h>
#include <string>
#include <sys/stat.h>
#include <unistd.h>
#include <vector>
#include <vulkan/vulkan_core.h>

extern "C" PFN_vkVoidFunction vk_icdGetInstanceProcAddr(VkInstance instance, const char * name);
extern "C" PFN_vkVoidFunction vkGetInstanceProcAddr(VkInstance instance, const char * name) {
    return vk_icdGetInstanceProcAddr(instance, name);
}
extern "C" PFN_vkVoidFunction vk_common_GetDeviceProcAddr(VkDevice device, const char * name);
extern "C" void vk_common_GetPhysicalDeviceFeatures2(VkPhysicalDevice dev, VkPhysicalDeviceFeatures2 * features);
extern "C" void vk_common_CmdCopyBuffer(VkCommandBuffer cmd, VkBuffer src, VkBuffer dst, uint32_t n,
                                        const VkBufferCopy * regions);

extern "C" PFN_vkVoidFunction vkGetDeviceProcAddr(VkDevice device, const char * name) {
    return vk_common_GetDeviceProcAddr(device, name);
}
extern "C" void vkGetPhysicalDeviceFeatures2(VkPhysicalDevice dev, VkPhysicalDeviceFeatures2 * features) {
    vk_common_GetPhysicalDeviceFeatures2(dev, features);
}
extern "C" void vkCmdCopyBuffer(VkCommandBuffer cmd, VkBuffer src, VkBuffer dst, uint32_t n,
                                const VkBufferCopy * regions) {
    vk_common_CmdCopyBuffer(cmd, src, dst, n, regions);
}

extern "C" {
int sceKernelSendNotificationRequest(uint32_t device, void * request, size_t size, int blocking);
int sceKernelUsleep(uint32_t microseconds);
int sceSystemServicePowerTick(void);
int64_t sceKernelGetDirectMemorySize(void);
int32_t sceKernelAvailableDirectMemorySize(int64_t search_start, int64_t search_end, size_t alignment,
                                           int64_t * physical_start, size_t * available);
int32_t sceKernelAvailableFlexibleMemorySize(size_t * available);
void radv_ps5_winsys_heap_usage(uint64_t * pool_bytes, uint64_t * available_bytes, uint64_t * driver_bytes);
}

namespace {

FILE * g_log = nullptr;
ggml_backend_dev_t g_vk_dev = nullptr;
std::atomic<uint64_t> g_client_seq{0};

void log_msg(const char * text) {
    if (!text) return;
    if (g_log) {
        std::fputs(text, g_log);
        std::fflush(g_log);
    }
}

struct DmemHole {
    int64_t start;
    uint64_t size;
};

static constexpr int64_t kDmemPage = 0x4000; // 16 KiB OrbisOS direct-memory granule
static constexpr size_t kMaxHoles = 64;

void walk_dmem_holes(int64_t lo, int64_t hi, std::vector<DmemHole> & holes) {
    if (hi - lo < kDmemPage || holes.size() >= kMaxHoles) return;
    int64_t phys = -1;
    size_t avail = 0;
    if (sceKernelAvailableDirectMemorySize(lo, hi, (size_t)kDmemPage, &phys, &avail) != 0 || avail < (size_t)kDmemPage || phys < lo) {
        return;
    }
    int64_t hole_end = phys + (int64_t)avail;
    if (hole_end > hi) hole_end = hi;
    holes.push_back({phys, (uint64_t)(hole_end - phys)});
    if (phys - lo >= kDmemPage) walk_dmem_holes(lo, phys, holes);
    if (hi - hole_end >= kDmemPage) walk_dmem_holes(hole_end, hi, holes);
}

void log_dmem_telemetry(const char * tag) {
    const int64_t pool_raw = sceKernelGetDirectMemorySize();
    const uint64_t pool = pool_raw > 0 ? (uint64_t)pool_raw : 0;

    std::vector<DmemHole> holes;
    holes.reserve(kMaxHoles);
    if (pool_raw > 0) walk_dmem_holes(0, pool_raw, holes);
    std::sort(holes.begin(), holes.end(), [](const DmemHole & a, const DmemHole & b) { return a.start < b.start; });

    uint64_t total_free = 0;
    uint64_t largest_hole = 0;
    for (const auto & h : holes) {
        total_free += h.size;
        if (h.size > largest_hole) largest_hole = h.size;
    }

    uint64_t r_pool = 0, r_avail = 0, r_driver = 0;
    radv_ps5_winsys_heap_usage(&r_pool, &r_avail, &r_driver);

    size_t vk_free = 0, vk_total = 0;
    if (g_vk_dev) ggml_backend_dev_memory(g_vk_dev, &vk_free, &vk_total);

    struct ps5_heap_stats hs = {};
    ps5_heap_stats(&hs);

    size_t flex_avail = 0;
    sceKernelAvailableFlexibleMemorySize(&flex_avail);

    std::string out;
    out.reserve(1024);
    char line[512];
    std::snprintf(line, sizeof(line),
        "[dmem-map] %s | pool=%.1fMiB vk_free=%.1fMiB radv_avail=%.1fMiB radv_drv=%.2fMiB "
        "holes=%zu total_free=%.1fMiB largest=%.1fMiB heap=%.2fMiB(peak=%.2f,segs=%u) flex=%.1fMiB\n",
        tag,
        pool / 1048576.0, vk_free / 1048576.0, r_avail / 1048576.0, r_driver / 1048576.0,
        holes.size(), total_free / 1048576.0, largest_hole / 1048576.0,
        hs.mapped_bytes / 1048576.0, hs.peak_bytes / 1048576.0, hs.segments,
        flex_avail / 1048576.0);
    out += line;

    const bool fragmented = (total_free > largest_hole + (16ULL << 20));
    const bool verbose = fragmented || std::strcmp(tag, "boot") == 0 ||
                         std::strcmp(tag, "after_client_1") == 0 ||
                         std::strcmp(tag, "after_client_50") == 0 ||
                         std::strcmp(tag, "after_client_100") == 0;
    if (verbose) {
        int64_t cursor = 0;
        for (size_t i = 0; i < holes.size(); ++i) {
            if (holes[i].start > cursor) {
                std::snprintf(line, sizeof(line),
                    "[dmem-map]   PINNED [%.2f .. %.2f MiB] (%.2f MiB)\n",
                    cursor / 1048576.0, holes[i].start / 1048576.0, (holes[i].start - cursor) / 1048576.0);
                out += line;
            }
            const int64_t end = holes[i].start + (int64_t)holes[i].size;
            std::snprintf(line, sizeof(line),
                "[dmem-map]   HOLE %zu [%.2f .. %.2f MiB] (%.2f MiB)\n",
                i, holes[i].start / 1048576.0, end / 1048576.0, holes[i].size / 1048576.0);
            out += line;
            cursor = end;
        }
        if (pool_raw > cursor) {
            std::snprintf(line, sizeof(line),
                "[dmem-map]   PINNED [%.2f .. %.2f MiB] (%.2f MiB)\n",
                cursor / 1048576.0, pool_raw / 1048576.0, (pool_raw - cursor) / 1048576.0);
            out += line;
        }
    } else if (!holes.empty()) {
        const int64_t end = holes[0].start + (int64_t)holes[0].size;
        std::snprintf(line, sizeof(line),
            "[dmem-map]   HOLE 0 [%.2f .. %.2f MiB] (%.2f MiB)\n",
            holes[0].start / 1048576.0, end / 1048576.0, holes[0].size / 1048576.0);
        out += line;
    }
    log_msg(out.c_str());

}

void notify(const char * msg) {
    struct NotifyReq {
        int type;
        int req_id;
        int priority;
        int msg_id;
        int target_id;
        int user_id;
        int unk1;
        int unk2;
        int app_id;
        int error_num;
        int unk3;
        unsigned char use_icon_image_uri;
        char message[1024];
        char icon_uri[1024];
        char unk[1024];
    };
    NotifyReq req = {};
    req.target_id = -1;
    std::snprintf(req.message, sizeof(req.message), "%s", msg);
    sceKernelSendNotificationRequest(0, &req, sizeof(req), 0);
}

std::string trim(std::string s) {
    while (!s.empty() && (s.back() == '\r' || s.back() == '\n' || s.back() == ' ' || s.back() == '\t')) s.pop_back();
    size_t i = 0;
    while (i < s.size() && (s[i] == ' ' || s[i] == '\t')) ++i;
    return s.substr(i);
}

void load_env_file(const char * path) {
    std::ifstream in(path);
    if (!in) return;
    std::string line;
    while (std::getline(in, line)) {
        line = trim(line);
        if (line.empty() || line[0] == '#') continue;
        const size_t eq = line.find('=');
        if (eq == std::string::npos || eq == 0) continue;
        std::string key = line.substr(0, eq);
        std::string val = line.substr(eq + 1);
        for (const char * pfx : { "RADV_", "MESA_", "ACO_", "GGML_" }) {
            if (key.rfind(pfx, 0) == 0) {
                setenv(key.c_str(), val.c_str(), 1);
                break;
            }
        }
    }
}

std::string read_endpoint(const char * path, const char * fallback) {
    std::ifstream in(path);
    if (!in) return fallback;
    std::string line;
    while (std::getline(in, line)) {
        line = trim(line);
        if (!line.empty() && line[0] != '#') return line;
    }
    return fallback;
}

struct WorkerArgs {
    std::string endpoint;
    std::string cache_dir;
    std::atomic<bool> done{false};
};

void * rpc_thread_main(void * raw) {
    auto * args = static_cast<WorkerArgs *>(raw);
    ggml_log_set([](ggml_log_level, const char * text, void *) { log_msg(text); }, nullptr);
    ggml_backend_load_all();

    ggml_backend_reg_t vulkan = ggml_backend_reg_by_name("Vulkan");
    if (!vulkan) {
        log_msg("[ps5mesh-rpc] ERROR: no Vulkan backend registered\n");
        notify("PS5Mesh RPC v12 ERROR: no Vulkan backend");
        args->done.store(true);
        return nullptr;
    }

    ggml_backend_dev_t device = nullptr;
    for (size_t i = 0; i < ggml_backend_reg_dev_count(vulkan); ++i) {
        auto cand = ggml_backend_reg_dev_get(vulkan, i);
        auto type = ggml_backend_dev_type(cand);
        if (type == GGML_BACKEND_DEVICE_TYPE_GPU || type == GGML_BACKEND_DEVICE_TYPE_IGPU) {
            device = cand;
            break;
        }
    }
    if (!device) {
        log_msg("[ps5mesh-rpc] ERROR: no Vulkan GPU device found\n");
        notify("PS5Mesh RPC v12 ERROR: no Vulkan GPU device");
        args->done.store(true);
        return nullptr;
    }
    g_vk_dev = device;

    size_t free_b = 0, total_b = 0;
    ggml_backend_dev_memory(device, &free_b, &total_b);
    char buf[512];
    std::snprintf(buf, sizeof(buf),
        "[ps5mesh-rpc] Starting RPC v%d.%d.%d on %s | dev=%s (%s) | free=%.2f / %.2f GiB | cache=%s\n",
        RPC_PROTO_MAJOR_VERSION, RPC_PROTO_MINOR_VERSION, RPC_PROTO_PATCH_VERSION,
        args->endpoint.c_str(),
        ggml_backend_dev_name(device), ggml_backend_dev_description(device),
        free_b / 1073741824.0, total_b / 1073741824.0,
        args->cache_dir.empty() ? "(disabled)" : args->cache_dir.c_str());
    log_msg(buf);
    log_dmem_telemetry("boot");

    char toast[256];
    std::snprintf(toast, sizeof(toast), "PS5Mesh RPC v12 READY: %s (%.1f GiB RADV)",
                  args->endpoint.c_str(), free_b / 1073741824.0);
    notify(toast);

    const char * cache_c = args->cache_dir.empty() ? nullptr : args->cache_dir.c_str();
    ggml_backend_rpc_start_server(args->endpoint.c_str(), cache_c, 6, 1, &device);
    log_msg("[ps5mesh-rpc] ggml_backend_rpc_start_server returned\n");
    args->done.store(true);
    return nullptr;
}

} // namespace

extern "C" void ggml_rpc_on_client_closed(void) {
    uint64_t seq = ++g_client_seq;
    char tag[64];
    std::snprintf(tag, sizeof(tag), "after_client_%" PRIu64, seq);
    log_dmem_telemetry(tag);
}

int main() {
    mkdir("/data/PS5LM", 0777);
    mkdir("/data/PS5LM/rpc-v12-cache", 0777);
    unlink("/data/PS5LM/quit-v12");

    g_log = std::fopen("/data/PS5LM/rpc-v12.log", "w");
    log_msg("[ps5mesh-rpc] boot\n");

    setenv("HOME", "/data/PS5LM", 1);
    setenv("RADV_PS5_SUBMIT_THREAD", "1", 0);
    load_env_file("/data/PS5LM/env.txt");

    WorkerArgs args;
    args.endpoint = read_endpoint("/data/PS5LM/rpc-v12.txt", "0.0.0.0:30054");
    args.cache_dir = "";

    pthread_attr_t attr;
    pthread_attr_init(&attr);
    pthread_attr_setstacksize(&attr, 16u << 20);
    pthread_t th{};
    if (pthread_create(&th, &attr, rpc_thread_main, &args) == 0) {
        pthread_detach(th);
    } else {
        log_msg("[ps5mesh-rpc] ERROR: pthread_create failed\n");
        args.done.store(true);
    }
    pthread_attr_destroy(&attr);

    int tick = 0;
    while (!args.done.load()) {
        if (access("/data/PS5LM/quit-v12", F_OK) == 0) {
            unlink("/data/PS5LM/quit-v12");
            log_msg("[ps5mesh-rpc] quit-v12 requested\n");
            break;
        }
        if (++tick >= 15) {
            sceSystemServicePowerTick();
            tick = 0;
        }
        sceKernelUsleep(1000000);
    }

    if (g_log) std::fclose(g_log);
    _Exit(0);
}
