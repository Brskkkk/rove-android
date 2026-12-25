// Android entry for the focused C++ player. Rendering is Vulkan only,
// through the device system loader (libvulkan.so): there is deliberately
// no second graphics path in this app.
//
// A real pipeline (unit cube, depth, push-constant MVP + color) draws
// buildRenderList(session.world(), camera) every frame, with the Rove
// bridge session polled on the frame loop and MotionEvents (all
// pointers) routed GUI-first -> joystick / look into OrbitCamera. The
// character controller binds camera focus to the local character and
// publishes poses each frame while Playing. m9/m10 wiring: the native
// Luau VM runs embedded PlayerModule + replicated game scripts, the
// GUI is rebuilt from the live world each Playing frame, GUI taps fire
// Activated/MouseButton1Click into Luau, and GUI elements draw as
// ortho quads. Asset slice: rbxassetid meshes/textures fetch off-thread
// through the Rove bridge session, decode in the core, and upload here
// as Vulkan vertex buffers / images+samplers; CSG union bytes render
// when parsed, everything else falls back to procedural shapes.
#define VK_USE_PLATFORM_ANDROID_KHR 1
#include <vulkan/vulkan.h>
#include <android/input.h>
#include <android/keycodes.h>
#include "android_native_app_glue.h"
#include <android/log.h>
#include <android/native_window.h>
#include <cmath>
#include <cstddef>
#include <cstring>
#include <ctime>
#include <map>
#include <memory>
#include <vector>
#include "cube_spv.h"
#include "roveplayer/assets.hpp"
#include "roveplayer/bridge.hpp"
#include "roveplayer/camera.hpp"
#include "roveplayer/character.hpp"
#include "roveplayer/gui.hpp"
#include "roveplayer/input.hpp"
#include "roveplayer/luau_vm.hpp"
#include "roveplayer/player_scripts.hpp"
#include "roveplayer/place_entry.hpp"
#include "roveplayer/render_list.hpp"
#include "roveplayer/session.hpp"

#define LOGI(...) __android_log_print(ANDROID_LOG_INFO, "roveplayer", __VA_ARGS__)
#define LOGE(...) __android_log_print(ANDROID_LOG_ERROR, "roveplayer", __VA_ARGS__)
#define VK_CALL(x) do { VkResult _r = (x); if (_r != VK_SUCCESS) { LOGE("vk failed %d at %s:%d", (int)_r, __FILE__, __LINE__); } } while (0)

namespace {
struct Vertex { float pos[3]; float norm[3]; float uv[2]; float col[4]; };
// Unit cube, 36 vertices, faces +X -X +Y -Y +Z -Z.
const Vertex kCube[36] = {
    // +X
    {{ .5f,-.5f,-.5f},{1,0,0},{0,0},{1,1,1,1}}, {{ .5f, .5f,-.5f},{1,0,0},{0,0},{1,1,1,1}}, {{ .5f, .5f, .5f},{1,0,0},{0,0},{1,1,1,1}},
    {{ .5f,-.5f,-.5f},{1,0,0},{0,0},{1,1,1,1}}, {{ .5f, .5f, .5f},{1,0,0},{0,0},{1,1,1,1}}, {{ .5f,-.5f, .5f},{1,0,0},{0,0},{1,1,1,1}},
    // -X
    {{-.5f,-.5f, .5f},{-1,0,0},{0,0},{1,1,1,1}}, {{-.5f, .5f, .5f},{-1,0,0},{0,0},{1,1,1,1}}, {{-.5f, .5f,-.5f},{-1,0,0},{0,0},{1,1,1,1}},
    {{-.5f,-.5f, .5f},{-1,0,0},{0,0},{1,1,1,1}}, {{-.5f, .5f,-.5f},{-1,0,0},{0,0},{1,1,1,1}}, {{-.5f,-.5f,-.5f},{-1,0,0},{0,0},{1,1,1,1}},
    // +Y
    {{-.5f, .5f,-.5f},{0,1,0},{0,0},{1,1,1,1}}, {{-.5f, .5f, .5f},{0,1,0},{0,0},{1,1,1,1}}, {{ .5f, .5f, .5f},{0,1,0},{0,0},{1,1,1,1}},
    {{-.5f, .5f,-.5f},{0,1,0},{0,0},{1,1,1,1}}, {{ .5f, .5f, .5f},{0,1,0},{0,0},{1,1,1,1}}, {{ .5f, .5f,-.5f},{0,1,0},{0,0},{1,1,1,1}},
    // -Y
    {{-.5f,-.5f, .5f},{0,-1,0},{0,0},{1,1,1,1}}, {{-.5f,-.5f,-.5f},{0,-1,0},{0,0},{1,1,1,1}}, {{ .5f,-.5f,-.5f},{0,-1,0},{0,0},{1,1,1,1}},
    {{-.5f,-.5f, .5f},{0,-1,0},{0,0},{1,1,1,1}}, {{ .5f,-.5f,-.5f},{0,-1,0},{0,0},{1,1,1,1}}, {{ .5f,-.5f, .5f},{0,-1,0},{0,0},{1,1,1,1}},
    // +Z
    {{-.5f,-.5f, .5f},{0,0,1},{0,0},{1,1,1,1}}, {{ .5f,-.5f, .5f},{0,0,1},{0,0},{1,1,1,1}}, {{ .5f, .5f, .5f},{0,0,1},{0,0},{1,1,1,1}},
    {{-.5f,-.5f, .5f},{0,0,1},{0,0},{1,1,1,1}}, {{ .5f, .5f, .5f},{0,0,1},{0,0},{1,1,1,1}}, {{-.5f, .5f, .5f},{0,0,1},{0,0},{1,1,1,1}},
    // -Z
    {{ .5f,-.5f,-.5f},{0,0,-1},{0,0},{1,1,1,1}}, {{-.5f,-.5f,-.5f},{0,0,-1},{0,0},{1,1,1,1}}, {{-.5f, .5f,-.5f},{0,0,-1},{0,0},{1,1,1,1}},
    {{ .5f,-.5f,-.5f},{0,0,-1},{0,0},{1,1,1,1}}, {{-.5f, .5f,-.5f},{0,0,-1},{0,0},{1,1,1,1}}, {{ .5f, .5f,-.5f},{0,0,-1},{0,0},{1,1,1,1}},
};
struct Push {
    rove::Mat4 mvp;
    float color[4];
    float uvScaleOffset[4];
    float useTexture;
    float vcolMode;
    float pad[2];
};
static_assert(sizeof(Push) == 112, "push constants must stay within the 128-byte guarantee");
struct GpuMesh {
    VkBuffer buffer = VK_NULL_HANDLE;
    VkDeviceMemory memory = VK_NULL_HANDLE;
    uint32_t count = 0;
};
struct GpuTex {
    VkImage image = VK_NULL_HANDLE;
    VkDeviceMemory memory = VK_NULL_HANDLE;
    VkImageView view = VK_NULL_HANDLE;
};

// 3x5 bitmap glyphs for the place-entry keypad (the shell's only text).
const char* const* glyphFor(char c) {
    static const char* const d0[5] = {"111","101","101","101","111"};
    static const char* const d1[5] = {"010","110","010","010","111"};
    static const char* const d2[5] = {"111","001","111","100","111"};
    static const char* const d3[5] = {"111","001","111","001","111"};
    static const char* const d4[5] = {"101","101","111","001","001"};
    static const char* const d5[5] = {"111","100","111","001","111"};
    static const char* const d6[5] = {"111","100","111","101","111"};
    static const char* const d7[5] = {"111","001","001","010","010"};
    static const char* const d8[5] = {"111","101","111","101","111"};
    static const char* const d9[5] = {"111","101","111","001","111"};
    static const char* const lC[5] = {"111","100","100","100","111"};
    static const char* const lL[5] = {"100","100","100","100","111"};
    static const char* const lR[5] = {"110","101","110","101","101"};
    static const char* const lD[5] = {"110","101","101","101","110"};
    static const char* const lE[5] = {"111","100","110","100","111"};
    static const char* const lJ[5] = {"001","001","001","101","010"};
    static const char* const lO[5] = {"010","101","101","101","010"};
    static const char* const lI[5] = {"111","010","010","010","111"};
    static const char* const lN[5] = {"101","111","111","101","101"};
    static const char* const lA[5] = {"010","101","111","101","101"};
    static const char* const lP[5] = {"110","101","110","100","100"};
    static const char* const lT[5] = {"111","010","010","010","010"};
    if (c >= 'a' && c <= 'z') c = (char)(c - 'a' + 'A');
    switch (c) {
        case '0': return d0; case '1': return d1; case '2': return d2;
        case '3': return d3; case '4': return d4; case '5': return d5;
        case '6': return d6; case '7': return d7; case '8': return d8;
        case '9': return d9; case 'C': return lC; case 'L': return lL;
        case 'R': return lR; case 'D': return lD; case 'E': return lE;
        case 'J': return lJ; case 'O': return lO; case 'I': return lI;
        case 'N': return lN; case 'A': return lA; case 'P': return lP;
        case 'T': return lT;
        default: return nullptr;
    }
}

} // namespace

struct VkShell {
    VkInstance inst = VK_NULL_HANDLE;
    VkPhysicalDevice phys = VK_NULL_HANDLE;
    VkDevice dev = VK_NULL_HANDLE;
    VkQueue queue = VK_NULL_HANDLE;
    uint32_t qfam = 0;
    VkSurfaceKHR surf = VK_NULL_HANDLE;
    VkSwapchainKHR swap = VK_NULL_HANDLE;
    VkFormat fmt = VK_FORMAT_B8G8R8A8_UNORM;
    VkExtent2D extent{0, 0};
    std::vector<VkImage> images;
    std::vector<VkImageView> views;
    std::vector<VkFramebuffer> fbs;
    VkImage depthImage = VK_NULL_HANDLE;
    VkDeviceMemory depthMem = VK_NULL_HANDLE;
    VkImageView depthView = VK_NULL_HANDLE;
    VkRenderPass rp = VK_NULL_HANDLE;
    VkPipeline pipeline = VK_NULL_HANDLE;
    VkPipelineLayout pipeLayout = VK_NULL_HANDLE;
    VkBuffer vbuf = VK_NULL_HANDLE;
    VkDeviceMemory vbufMem = VK_NULL_HANDLE;
    VkDescriptorSetLayout descLayout = VK_NULL_HANDLE;
    VkDescriptorPool descPool = VK_NULL_HANDLE;
    VkDescriptorSet descSet = VK_NULL_HANDLE;
    VkSampler sampler = VK_NULL_HANDLE;
    VkImage whiteImage = VK_NULL_HANDLE;
    VkDeviceMemory whiteMem = VK_NULL_HANDLE;
    VkImageView whiteView = VK_NULL_HANDLE;
    std::map<std::string, GpuMesh> gpuMeshes;
    std::map<std::string, GpuTex> gpuTexs;
    std::map<std::string, rove::MeshData> procCache;
    uint32_t blockCount = 36;
    VkCommandPool pool = VK_NULL_HANDLE;
    VkCommandBuffer cmd = VK_NULL_HANDLE;
    VkSemaphore semA = VK_NULL_HANDLE, semD = VK_NULL_HANDLE;
    VkFence fence = VK_NULL_HANDLE;
    ANativeWindow* window = nullptr;
    bool ready = false;

    uint32_t findMemType(uint32_t typeBits, VkMemoryPropertyFlags want) {
        VkPhysicalDeviceMemoryProperties props{};
        vkGetPhysicalDeviceMemoryProperties(phys, &props);
        for (uint32_t i = 0; i < props.memoryTypeCount; ++i) {
            if ((typeBits & (1u << i)) && (props.memoryTypes[i].propertyFlags & want) == want) return i;
        }
        return 0;
    }

    bool init(ANativeWindow* win) {
        teardown();
        window = win;
        const char* instExt[] = {VK_KHR_SURFACE_EXTENSION_NAME, VK_KHR_ANDROID_SURFACE_EXTENSION_NAME};
        VkApplicationInfo appInfo{};
        appInfo.sType = VK_STRUCTURE_TYPE_APPLICATION_INFO;
        appInfo.apiVersion = VK_API_VERSION_1_0;
        VkInstanceCreateInfo ici{};
        ici.sType = VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO;
        ici.pApplicationInfo = &appInfo;
        ici.enabledExtensionCount = 2;
        ici.ppEnabledExtensionNames = instExt;
        if (vkCreateInstance(&ici, nullptr, &inst) != VK_SUCCESS) { LOGE("no vulkan instance"); return false; }
        VkAndroidSurfaceCreateInfoKHR sci{};
        sci.sType = VK_STRUCTURE_TYPE_ANDROID_SURFACE_CREATE_INFO_KHR;
        sci.window = win;
        auto createSurf = (PFN_vkCreateAndroidSurfaceKHR)vkGetInstanceProcAddr(inst, "vkCreateAndroidSurfaceKHR");
        if (!createSurf || createSurf(inst, &sci, nullptr, &surf) != VK_SUCCESS) { LOGE("no surface"); teardown(); return false; }
        uint32_t physCount = 0;
        vkEnumeratePhysicalDevices(inst, &physCount, nullptr);
        if (!physCount) { LOGE("no physical device"); teardown(); return false; }
        std::vector<VkPhysicalDevice> devs(physCount);
        vkEnumeratePhysicalDevices(inst, &physCount, devs.data());
        phys = devs[0];
        VkPhysicalDeviceProperties props{};
        vkGetPhysicalDeviceProperties(phys, &props);
        LOGI("vulkan device: %s", props.deviceName);
        std::vector<VkQueueFamilyProperties> qprops;
        uint32_t qn = 0;
        vkGetPhysicalDeviceQueueFamilyProperties(phys, &qn, nullptr);
        qprops.resize(qn);
        vkGetPhysicalDeviceQueueFamilyProperties(phys, &qn, qprops.data());
        bool foundQueue = false;
        for (uint32_t i = 0; i < qn; ++i) {
            VkBool32 present = VK_FALSE;
            vkGetPhysicalDeviceSurfaceSupportKHR(phys, i, surf, &present);
            if ((qprops[i].queueFlags & VK_QUEUE_GRAPHICS_BIT) && present) { qfam = i; foundQueue = true; break; }
        }
        if (!foundQueue) { LOGE("no graphics+present queue"); teardown(); return false; }
        float prio = 1.0f;
        VkDeviceQueueCreateInfo qci{};
        qci.sType = VK_STRUCTURE_TYPE_DEVICE_QUEUE_CREATE_INFO;
        qci.queueFamilyIndex = qfam; qci.queueCount = 1; qci.pQueuePriorities = &prio;
        const char* devExt[] = {VK_KHR_SWAPCHAIN_EXTENSION_NAME};
        VkDeviceCreateInfo dci{};
        dci.sType = VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO;
        dci.queueCreateInfoCount = 1; dci.pQueueCreateInfos = &qci;
        dci.enabledExtensionCount = 1; dci.ppEnabledExtensionNames = devExt;
        if (vkCreateDevice(phys, &dci, nullptr, &dev) != VK_SUCCESS) { LOGE("no device"); teardown(); return false; }
        vkGetDeviceQueue(dev, qfam, 0, &queue);
        if (!makeSwapchain()) { teardown(); return false; }
        VkFenceCreateInfo fenceInfo{};
        fenceInfo.sType = VK_STRUCTURE_TYPE_FENCE_CREATE_INFO;
        fenceInfo.flags = VK_FENCE_CREATE_SIGNALED_BIT;
        VK_CALL(vkCreateFence(dev, &fenceInfo, nullptr, &fence));
        VkSemaphoreCreateInfo semInfo{};
        semInfo.sType = VK_STRUCTURE_TYPE_SEMAPHORE_CREATE_INFO;
        VK_CALL(vkCreateSemaphore(dev, &semInfo, nullptr, &semA));
        VK_CALL(vkCreateSemaphore(dev, &semInfo, nullptr, &semD));
        ready = true;
        LOGI("vulkan shell ready %ux%u", extent.width, extent.height);
        return true;
    }

    VkShaderModule makeModule(const uint32_t* code, uint32_t words) {
        VkShaderModule m = VK_NULL_HANDLE;
        VkShaderModuleCreateInfo ci{};
        ci.sType = VK_STRUCTURE_TYPE_SHADER_MODULE_CREATE_INFO;
        ci.codeSize = words * sizeof(uint32_t);
        ci.pCode = code;
        if (vkCreateShaderModule(dev, &ci, nullptr, &m) != VK_SUCCESS) return VK_NULL_HANDLE;
        return m;
    }

    bool createVertexBuffer(const rove::MeshData& md, GpuMesh& out) {
        out.count = static_cast<uint32_t>(md.vertexCount());
        if (!out.count) return false;
        std::vector<Vertex> verts;
        verts.resize(out.count);
        for (uint32_t i = 0; i < out.count; ++i) {
            Vertex& v = verts[i];
            v.pos[0] = md.positions[i * 3]; v.pos[1] = md.positions[i * 3 + 1]; v.pos[2] = md.positions[i * 3 + 2];
            v.norm[0] = md.normals[i * 3]; v.norm[1] = md.normals[i * 3 + 1]; v.norm[2] = md.normals[i * 3 + 2];
            if (md.uvs.size() >= static_cast<size_t>(i * 2 + 2)) { v.uv[0] = md.uvs[i * 2]; v.uv[1] = md.uvs[i * 2 + 1]; }
            if (i < md.colors.size()) {
                v.col[0] = md.colors[i][0]; v.col[1] = md.colors[i][1];
                v.col[2] = md.colors[i][2]; v.col[3] = md.colors[i][3];
            } else { v.col[0] = v.col[1] = v.col[2] = v.col[3] = 1.0f; }
        }
        VkBufferCreateInfo vbi{};
        vbi.sType = VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO;
        vbi.size = verts.size() * sizeof(Vertex); vbi.usage = VK_BUFFER_USAGE_VERTEX_BUFFER_BIT;
        vbi.sharingMode = VK_SHARING_MODE_EXCLUSIVE;
        if (vkCreateBuffer(dev, &vbi, nullptr, &out.buffer) != VK_SUCCESS) return false;
        VkMemoryRequirements req{};
        vkGetBufferMemoryRequirements(dev, out.buffer, &req);
        VkMemoryAllocateInfo mai{};
        mai.sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO;
        mai.allocationSize = req.size;
        mai.memoryTypeIndex = findMemType(req.memoryTypeBits, VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT | VK_MEMORY_PROPERTY_HOST_COHERENT_BIT);
        if (vkAllocateMemory(dev, &mai, nullptr, &out.memory) != VK_SUCCESS) { vkDestroyBuffer(dev, out.buffer, nullptr); out.buffer = VK_NULL_HANDLE; return false; }
        void* mapped = nullptr;
        vkMapMemory(dev, out.memory, 0, verts.size() * sizeof(Vertex), 0, &mapped);
        if (mapped) { std::memcpy(mapped, verts.data(), verts.size() * sizeof(Vertex)); vkUnmapMemory(dev, out.memory); }
        vkBindBufferMemory(dev, out.buffer, out.memory, 0);
        return true;
    }
    GpuMesh* meshBufferFor(const std::string& key, const rove::MeshData& md) {
        auto it = gpuMeshes.find(key);
        if (it != gpuMeshes.end()) return &it->second;
        GpuMesh gm;
        if (!createVertexBuffer(md, gm)) return nullptr;
        auto inserted = gpuMeshes.emplace(key, gm);
        return &inserted.first->second;
    }
    bool createTexture(const rove::ImageData& img, GpuTex& out) {
        if (img.empty()) return false;
        VkDeviceSize bytes = static_cast<VkDeviceSize>(img.rgba.size());
        VkBuffer stage = VK_NULL_HANDLE;
        VkDeviceMemory stageMem = VK_NULL_HANDLE;
        VkBufferCreateInfo sbi{};
        sbi.sType = VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO;
        sbi.size = bytes; sbi.usage = VK_BUFFER_USAGE_TRANSFER_SRC_BIT;
        sbi.sharingMode = VK_SHARING_MODE_EXCLUSIVE;
        if (vkCreateBuffer(dev, &sbi, nullptr, &stage) != VK_SUCCESS) return false;
        VkMemoryRequirements req{};
        vkGetBufferMemoryRequirements(dev, stage, &req);
        VkMemoryAllocateInfo mai{};
        mai.sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO;
        mai.allocationSize = req.size;
        mai.memoryTypeIndex = findMemType(req.memoryTypeBits, VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT | VK_MEMORY_PROPERTY_HOST_COHERENT_BIT);
        if (vkAllocateMemory(dev, &mai, nullptr, &stageMem) != VK_SUCCESS) { vkDestroyBuffer(dev, stage, nullptr); return false; }
        void* mapped = nullptr;
        vkMapMemory(dev, stageMem, 0, bytes, 0, &mapped);
        if (mapped) { std::memcpy(mapped, img.rgba.data(), img.rgba.size()); vkUnmapMemory(dev, stageMem); }
        vkBindBufferMemory(dev, stage, stageMem, 0);
        VkImageCreateInfo ii{};
        ii.sType = VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO;
        ii.imageType = VK_IMAGE_TYPE_2D; ii.format = VK_FORMAT_R8G8B8A8_UNORM;
        ii.extent = {static_cast<uint32_t>(img.width), static_cast<uint32_t>(img.height), 1};
        ii.mipLevels = 1; ii.arrayLayers = 1; ii.samples = VK_SAMPLE_COUNT_1_BIT;
        ii.tiling = VK_IMAGE_TILING_OPTIMAL; ii.usage = VK_IMAGE_USAGE_TRANSFER_DST_BIT | VK_IMAGE_USAGE_SAMPLED_BIT;
        ii.sharingMode = VK_SHARING_MODE_EXCLUSIVE; ii.initialLayout = VK_IMAGE_LAYOUT_UNDEFINED;
        if (vkCreateImage(dev, &ii, nullptr, &out.image) != VK_SUCCESS) {
            vkDestroyBuffer(dev, stage, nullptr); vkFreeMemory(dev, stageMem, nullptr); return false;
        }
        VkMemoryRequirements ireq{};
        vkGetImageMemoryRequirements(dev, out.image, &ireq);
        VkMemoryAllocateInfo imai{};
        imai.sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO;
        imai.allocationSize = ireq.size;
        imai.memoryTypeIndex = findMemType(ireq.memoryTypeBits, VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT);
        if (vkAllocateMemory(dev, &imai, nullptr, &out.memory) != VK_SUCCESS) {
            vkDestroyImage(dev, out.image, nullptr); out.image = VK_NULL_HANDLE;
            vkDestroyBuffer(dev, stage, nullptr); vkFreeMemory(dev, stageMem, nullptr); return false;
        }
        vkBindImageMemory(dev, out.image, out.memory, 0);
        VkCommandBuffer one = VK_NULL_HANDLE;
        VkCommandBufferAllocateInfo cai{};
        cai.sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO;
        cai.commandPool = pool; cai.level = VK_COMMAND_BUFFER_LEVEL_PRIMARY; cai.commandBufferCount = 1;
        if (vkAllocateCommandBuffers(dev, &cai, &one) != VK_SUCCESS) {
            vkDestroyImage(dev, out.image, nullptr); vkFreeMemory(dev, out.memory, nullptr); out.image = VK_NULL_HANDLE; out.memory = VK_NULL_HANDLE;
            vkDestroyBuffer(dev, stage, nullptr); vkFreeMemory(dev, stageMem, nullptr); return false;
        }
        VkCommandBufferBeginInfo bi{};
        bi.sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO;
        bi.flags = VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT;
        vkBeginCommandBuffer(one, &bi);
        VkImageMemoryBarrier bar{};
        bar.sType = VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER;
        bar.oldLayout = VK_IMAGE_LAYOUT_UNDEFINED; bar.newLayout = VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL;
        bar.srcAccessMask = 0; bar.dstAccessMask = VK_ACCESS_TRANSFER_WRITE_BIT;
        bar.image = out.image; bar.subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1};
        vkCmdPipelineBarrier(one, VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT, VK_PIPELINE_STAGE_TRANSFER_BIT, 0, 0, nullptr, 0, nullptr, 1, &bar);
        VkBufferImageCopy region{};
        region.bufferOffset = 0; region.bufferRowLength = 0; region.bufferImageHeight = 0;
        region.imageSubresource = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 0, 1};
        region.imageExtent = {static_cast<uint32_t>(img.width), static_cast<uint32_t>(img.height), 1};
        vkCmdCopyBufferToImage(one, stage, out.image, VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL, 1, &region);
        bar.oldLayout = VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL; bar.newLayout = VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL;
        bar.srcAccessMask = VK_ACCESS_TRANSFER_WRITE_BIT; bar.dstAccessMask = VK_ACCESS_SHADER_READ_BIT;
        vkCmdPipelineBarrier(one, VK_PIPELINE_STAGE_TRANSFER_BIT, VK_PIPELINE_STAGE_FRAGMENT_SHADER_BIT, 0, 0, nullptr, 0, nullptr, 1, &bar);
        vkEndCommandBuffer(one);
        VkSubmitInfo si{};
        si.sType = VK_STRUCTURE_TYPE_SUBMIT_INFO;
        si.commandBufferCount = 1; si.pCommandBuffers = &one;
        vkQueueSubmit(queue, 1, &si, VK_NULL_HANDLE);
        vkQueueWaitIdle(queue);
        vkFreeCommandBuffers(dev, pool, 1, &one);
        vkDestroyBuffer(dev, stage, nullptr); vkFreeMemory(dev, stageMem, nullptr);
        VkImageViewCreateInfo vi{};
        vi.sType = VK_STRUCTURE_TYPE_IMAGE_VIEW_CREATE_INFO;
        vi.image = out.image; vi.viewType = VK_IMAGE_VIEW_TYPE_2D; vi.format = VK_FORMAT_R8G8B8A8_UNORM;
        vi.subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1};
        return vkCreateImageView(dev, &vi, nullptr, &out.view) == VK_SUCCESS;
    }
    GpuTex* textureForKey(const std::string& key, const rove::ImageData& img) {
        auto it = gpuTexs.find(key);
        if (it != gpuTexs.end()) return &it->second;
        GpuTex gt;
        if (!createTexture(img, gt)) return nullptr;
        auto inserted = gpuTexs.emplace(key, gt);
        return &inserted.first->second;
    }
    void bindTexture(VkCommandBuffer command, VkImageView view) {
        if (!view || !descSet) return;
        VkDescriptorImageInfo info{};
        info.sampler = sampler; info.imageView = view;
        info.imageLayout = VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL;
        VkWriteDescriptorSet write{};
        write.sType = VK_STRUCTURE_TYPE_WRITE_DESCRIPTOR_SET;
        write.dstSet = descSet; write.dstBinding = 0; write.dstArrayElement = 0;
        write.descriptorType = VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER; write.descriptorCount = 1;
        write.pImageInfo = &info;
        vkUpdateDescriptorSets(dev, 1, &write, 0, nullptr);
        vkCmdBindDescriptorSets(command, VK_PIPELINE_BIND_POINT_GRAPHICS, pipeLayout, 0, 1, &descSet, 0, nullptr);
    }
    void clearGpuAssets() {
        if (!dev) return;
        vkDeviceWaitIdle(dev);
        for (auto& kv : gpuMeshes) {
            if (kv.second.buffer) vkDestroyBuffer(dev, kv.second.buffer, nullptr);
            if (kv.second.memory) vkFreeMemory(dev, kv.second.memory, nullptr);
        }
        gpuMeshes.clear();
        for (auto& kv : gpuTexs) {
            if (kv.second.view) vkDestroyImageView(dev, kv.second.view, nullptr);
            if (kv.second.image) vkDestroyImage(dev, kv.second.image, nullptr);
            if (kv.second.memory) vkFreeMemory(dev, kv.second.memory, nullptr);
        }
        gpuTexs.clear();
        if (whiteView) { vkDestroyImageView(dev, whiteView, nullptr); whiteView = VK_NULL_HANDLE; }
        if (whiteImage) { vkDestroyImage(dev, whiteImage, nullptr); whiteImage = VK_NULL_HANDLE; }
        if (whiteMem) { vkFreeMemory(dev, whiteMem, nullptr); whiteMem = VK_NULL_HANDLE; }
        procCache.clear();
    }
    bool ensureWhiteTexture(const rove::ImageData& fallback) {
        (void)fallback;
        if (whiteView) return true;
        rove::ImageData white;
        white.width = 1; white.height = 1; white.rgba = {255, 255, 255, 255};
        GpuTex gt;
        if (!createTexture(white, gt)) return false;
        whiteImage = gt.image; whiteMem = gt.memory; whiteView = gt.view;
        return true;
    }

    bool makePipelineAndCube() {
        VkShaderModule vs = makeModule(kCubeVertSpv, kCubeVertSpvCount);
        VkShaderModule fs = makeModule(kCubeFragSpv, kCubeFragSpvCount);
        if (!vs || !fs) { LOGE("shader module create failed"); return false; }
        VkPipelineShaderStageCreateInfo stages[2]{};
        stages[0].sType = VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_CREATE_INFO;
        stages[0].stage = VK_SHADER_STAGE_VERTEX_BIT; stages[0].module = vs; stages[0].pName = "main";
        stages[1].sType = VK_STRUCTURE_TYPE_PIPELINE_SHADER_STAGE_CREATE_INFO;
        stages[1].stage = VK_SHADER_STAGE_FRAGMENT_BIT; stages[1].module = fs; stages[1].pName = "main";
        VkVertexInputBindingDescription bind{0, sizeof(Vertex), VK_VERTEX_INPUT_RATE_VERTEX};
        VkVertexInputAttributeDescription attrs[4]{};
        attrs[0] = {0, 0, VK_FORMAT_R32G32B32_SFLOAT, offsetof(Vertex, pos)};
        attrs[1] = {0, 1, VK_FORMAT_R32G32B32_SFLOAT, offsetof(Vertex, norm)};
        attrs[2] = {0, 2, VK_FORMAT_R32G32_SFLOAT, offsetof(Vertex, uv)};
        attrs[3] = {0, 3, VK_FORMAT_R32G32B32A32_SFLOAT, offsetof(Vertex, col)};
        VkPipelineVertexInputStateCreateInfo vi{};
        vi.sType = VK_STRUCTURE_TYPE_PIPELINE_VERTEX_INPUT_STATE_CREATE_INFO;
        vi.vertexBindingDescriptionCount = 1; vi.pVertexBindingDescriptions = &bind;
        vi.vertexAttributeDescriptionCount = 4; vi.pVertexAttributeDescriptions = attrs;
        VkPipelineInputAssemblyStateCreateInfo ia{};
        ia.sType = VK_STRUCTURE_TYPE_PIPELINE_INPUT_ASSEMBLY_STATE_CREATE_INFO;
        ia.topology = VK_PRIMITIVE_TOPOLOGY_TRIANGLE_LIST;
        VkPipelineViewportStateCreateInfo vp{};
        vp.sType = VK_STRUCTURE_TYPE_PIPELINE_VIEWPORT_STATE_CREATE_INFO;
        vp.viewportCount = 1; vp.scissorCount = 1;
        VkPipelineRasterizationStateCreateInfo rs{};
        rs.sType = VK_STRUCTURE_TYPE_PIPELINE_RASTERIZATION_STATE_CREATE_INFO;
        rs.polygonMode = VK_POLYGON_MODE_FILL; rs.cullMode = VK_CULL_MODE_NONE;
        rs.frontFace = VK_FRONT_FACE_COUNTER_CLOCKWISE; rs.lineWidth = 1.0f;
        VkPipelineMultisampleStateCreateInfo ms{};
        ms.sType = VK_STRUCTURE_TYPE_PIPELINE_MULTISAMPLE_STATE_CREATE_INFO;
        ms.rasterizationSamples = VK_SAMPLE_COUNT_1_BIT;
        VkPipelineDepthStencilStateCreateInfo ds{};
        ds.sType = VK_STRUCTURE_TYPE_PIPELINE_DEPTH_STENCIL_STATE_CREATE_INFO;
        ds.depthTestEnable = VK_TRUE; ds.depthWriteEnable = VK_TRUE;
        ds.depthCompareOp = VK_COMPARE_OP_LESS;
        VkPipelineColorBlendAttachmentState blend{};
        blend.blendEnable = VK_TRUE;
        blend.srcColorBlendFactor = VK_BLEND_FACTOR_SRC_ALPHA;
        blend.dstColorBlendFactor = VK_BLEND_FACTOR_ONE_MINUS_SRC_ALPHA;
        blend.colorWriteMask = VK_COLOR_COMPONENT_R_BIT | VK_COLOR_COMPONENT_G_BIT |
                               VK_COLOR_COMPONENT_B_BIT | VK_COLOR_COMPONENT_A_BIT;
        VkPipelineColorBlendStateCreateInfo cb{};
        cb.sType = VK_STRUCTURE_TYPE_PIPELINE_COLOR_BLEND_STATE_CREATE_INFO;
        cb.attachmentCount = 1; cb.pAttachments = &blend;
        VkDynamicState dyn[2] = {VK_DYNAMIC_STATE_VIEWPORT, VK_DYNAMIC_STATE_SCISSOR};
        VkPipelineDynamicStateCreateInfo dynInfo{};
        dynInfo.sType = VK_STRUCTURE_TYPE_PIPELINE_DYNAMIC_STATE_CREATE_INFO;
        dynInfo.dynamicStateCount = 2; dynInfo.pDynamicStates = dyn;
        // One combined image sampler (binding 0, fragment), updated per draw.
        VkDescriptorSetLayoutBinding dlb{};
        dlb.binding = 0; dlb.descriptorType = VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER;
        dlb.descriptorCount = 1; dlb.stageFlags = VK_SHADER_STAGE_FRAGMENT_BIT;
        VkDescriptorSetLayoutCreateInfo dli{};
        dli.sType = VK_STRUCTURE_TYPE_DESCRIPTOR_SET_LAYOUT_CREATE_INFO;
        dli.bindingCount = 1; dli.pBindings = &dlb;
        if (vkCreateDescriptorSetLayout(dev, &dli, nullptr, &descLayout) != VK_SUCCESS) return false;
        VkDescriptorPoolSize dps{VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER, 1};
        VkDescriptorPoolCreateInfo dpi{};
        dpi.sType = VK_STRUCTURE_TYPE_DESCRIPTOR_POOL_CREATE_INFO;
        dpi.maxSets = 1; dpi.poolSizeCount = 1; dpi.pPoolSizes = &dps;
        if (vkCreateDescriptorPool(dev, &dpi, nullptr, &descPool) != VK_SUCCESS) return false;
        VkDescriptorSetAllocateInfo dsai{};
        dsai.sType = VK_STRUCTURE_TYPE_DESCRIPTOR_SET_ALLOCATE_INFO;
        dsai.descriptorPool = descPool; dsai.descriptorSetCount = 1; dsai.pSetLayouts = &descLayout;
        if (vkAllocateDescriptorSets(dev, &dsai, &descSet) != VK_SUCCESS) return false;
        VkSamplerCreateInfo smi{};
        smi.sType = VK_STRUCTURE_TYPE_SAMPLER_CREATE_INFO;
        smi.magFilter = VK_FILTER_LINEAR; smi.minFilter = VK_FILTER_LINEAR;
        smi.addressModeU = VK_SAMPLER_ADDRESS_MODE_REPEAT;
        smi.addressModeV = VK_SAMPLER_ADDRESS_MODE_REPEAT;
        smi.addressModeW = VK_SAMPLER_ADDRESS_MODE_REPEAT;
        smi.mipmapMode = VK_SAMPLER_MIPMAP_MODE_LINEAR;
        smi.minLod = 0.0f; smi.maxLod = 0.0f;
        if (vkCreateSampler(dev, &smi, nullptr, &sampler) != VK_SUCCESS) return false;
        VkPushConstantRange range{VK_SHADER_STAGE_VERTEX_BIT, 0, sizeof(Push)};
        VkPipelineLayoutCreateInfo pli{};
        pli.sType = VK_STRUCTURE_TYPE_PIPELINE_LAYOUT_CREATE_INFO;
        pli.setLayoutCount = 1; pli.pSetLayouts = &descLayout;
        pli.pushConstantRangeCount = 1; pli.pPushConstantRanges = &range;
        if (vkCreatePipelineLayout(dev, &pli, nullptr, &pipeLayout) != VK_SUCCESS) return false;
        VkGraphicsPipelineCreateInfo gpi{};
        gpi.sType = VK_STRUCTURE_TYPE_GRAPHICS_PIPELINE_CREATE_INFO;
        gpi.stageCount = 2; gpi.pStages = stages;
        gpi.pVertexInputState = &vi; gpi.pInputAssemblyState = &ia;
        gpi.pViewportState = &vp; gpi.pRasterizationState = &rs;
        gpi.pMultisampleState = &ms; gpi.pDepthStencilState = &ds;
        gpi.pColorBlendState = &cb; gpi.pDynamicState = &dynInfo;
        gpi.layout = pipeLayout; gpi.renderPass = rp; gpi.subpass = 0;
        VkResult pr = vkCreateGraphicsPipelines(dev, VK_NULL_HANDLE, 1, &gpi, nullptr, &pipeline);
        vkDestroyShaderModule(dev, vs, nullptr);
        vkDestroyShaderModule(dev, fs, nullptr);
        if (pr != VK_SUCCESS) { LOGE("pipeline create failed %d", (int)pr); return false; }
        // Unit-cube vertex buffer (host-visible; milestone-cheap upload).
        VkBufferCreateInfo vbi{};
        vbi.sType = VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO;
        vbi.size = sizeof(kCube); vbi.usage = VK_BUFFER_USAGE_VERTEX_BUFFER_BIT;
        vbi.sharingMode = VK_SHARING_MODE_EXCLUSIVE;
        if (vkCreateBuffer(dev, &vbi, nullptr, &vbuf) != VK_SUCCESS) return false;
        VkMemoryRequirements req{};
        vkGetBufferMemoryRequirements(dev, vbuf, &req);
        VkMemoryAllocateInfo mai{};
        mai.sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO;
        mai.allocationSize = req.size;
        mai.memoryTypeIndex = findMemType(req.memoryTypeBits, VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT | VK_MEMORY_PROPERTY_HOST_COHERENT_BIT);
        if (vkAllocateMemory(dev, &mai, nullptr, &vbufMem) != VK_SUCCESS) return false;
        void* mapped = nullptr;
        vkMapMemory(dev, vbufMem, 0, sizeof(kCube), 0, &mapped);
        if (mapped) { std::memcpy(mapped, kCube, sizeof(kCube)); vkUnmapMemory(dev, vbufMem); }
        vkBindBufferMemory(dev, vbuf, vbufMem, 0);
        return true;
    }

    bool makeDepth() {
        VkImageCreateInfo ii{};
        ii.sType = VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO;
        ii.imageType = VK_IMAGE_TYPE_2D; ii.format = VK_FORMAT_D32_SFLOAT;
        ii.extent = {extent.width, extent.height, 1};
        ii.mipLevels = 1; ii.arrayLayers = 1; ii.samples = VK_SAMPLE_COUNT_1_BIT;
        ii.tiling = VK_IMAGE_TILING_OPTIMAL; ii.usage = VK_IMAGE_USAGE_DEPTH_STENCIL_ATTACHMENT_BIT;
        ii.sharingMode = VK_SHARING_MODE_EXCLUSIVE; ii.initialLayout = VK_IMAGE_LAYOUT_UNDEFINED;
        if (vkCreateImage(dev, &ii, nullptr, &depthImage) != VK_SUCCESS) return false;
        VkMemoryRequirements req{};
        vkGetImageMemoryRequirements(dev, depthImage, &req);
        VkMemoryAllocateInfo mai{};
        mai.sType = VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO;
        mai.allocationSize = req.size;
        mai.memoryTypeIndex = findMemType(req.memoryTypeBits, VK_MEMORY_PROPERTY_DEVICE_LOCAL_BIT);
        if (vkAllocateMemory(dev, &mai, nullptr, &depthMem) != VK_SUCCESS) return false;
        vkBindImageMemory(dev, depthImage, depthMem, 0);
        VkImageViewCreateInfo vi{};
        vi.sType = VK_STRUCTURE_TYPE_IMAGE_VIEW_CREATE_INFO;
        vi.image = depthImage; vi.viewType = VK_IMAGE_VIEW_TYPE_2D; vi.format = VK_FORMAT_D32_SFLOAT;
        vi.subresourceRange = {VK_IMAGE_ASPECT_DEPTH_BIT, 0, 1, 0, 1};
        return vkCreateImageView(dev, &vi, nullptr, &depthView) == VK_SUCCESS;
    }

    bool makeSwapchain() {
        VkSurfaceCapabilitiesKHR caps{};
        VK_CALL(vkGetPhysicalDeviceSurfaceCapabilitiesKHR(phys, surf, &caps));
        uint32_t fmtCount = 0;
        vkGetPhysicalDeviceSurfaceFormatsKHR(phys, surf, &fmtCount, nullptr);
        std::vector<VkSurfaceFormatKHR> fmts(fmtCount);
        vkGetPhysicalDeviceSurfaceFormatsKHR(phys, surf, &fmtCount, fmts.data());
        fmt = VK_FORMAT_B8G8R8A8_UNORM;
        for (auto& f : fmts) if (f.format == VK_FORMAT_B8G8R8A8_UNORM) { fmt = f.format; break; }
        if (!fmts.empty() && fmts[0].format == VK_FORMAT_UNDEFINED) fmt = VK_FORMAT_B8G8R8A8_UNORM;
        extent = caps.currentExtent;
        if (extent.width == UINT32_MAX) {
            extent.width = (uint32_t)ANativeWindow_getWidth(window);
            extent.height = (uint32_t)ANativeWindow_getHeight(window);
        }
        uint32_t imgCount = caps.minImageCount + 1;
        if (caps.maxImageCount && imgCount > caps.maxImageCount) imgCount = caps.maxImageCount;
        VkSwapchainCreateInfoKHR sci{};
        sci.sType = VK_STRUCTURE_TYPE_SWAPCHAIN_CREATE_INFO_KHR;
        sci.surface = surf; sci.minImageCount = imgCount; sci.imageFormat = fmt;
        sci.imageColorSpace = VK_COLOR_SPACE_SRGB_NONLINEAR_KHR;
        sci.imageExtent = extent; sci.imageArrayLayers = 1;
        sci.imageUsage = VK_IMAGE_USAGE_COLOR_ATTACHMENT_BIT;
        sci.imageSharingMode = VK_SHARING_MODE_EXCLUSIVE;
        sci.preTransform = caps.currentTransform;
        sci.compositeAlpha = VK_COMPOSITE_ALPHA_OPAQUE_BIT_KHR;
        sci.presentMode = VK_PRESENT_MODE_FIFO_KHR;
        sci.clipped = VK_TRUE;
        if (vkCreateSwapchainKHR(dev, &sci, nullptr, &swap) != VK_SUCCESS) { LOGE("no swapchain"); return false; }
        uint32_t n = 0;
        vkGetSwapchainImagesKHR(dev, swap, &n, nullptr);
        images.resize(n);
        vkGetSwapchainImagesKHR(dev, swap, &n, images.data());
        views.resize(n);
        for (uint32_t i = 0; i < n; ++i) {
            VkImageViewCreateInfo vi{};
            vi.sType = VK_STRUCTURE_TYPE_IMAGE_VIEW_CREATE_INFO;
            vi.image = images[i]; vi.viewType = VK_IMAGE_VIEW_TYPE_2D; vi.format = fmt;
            vi.subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1};
            VK_CALL(vkCreateImageView(dev, &vi, nullptr, &views[i]));
        }
        if (!makeDepth()) { LOGE("depth target failed"); return false; }
        VkAttachmentDescription atts[2]{};
        atts[0].format = fmt; atts[0].samples = VK_SAMPLE_COUNT_1_BIT;
        atts[0].loadOp = VK_ATTACHMENT_LOAD_OP_CLEAR; atts[0].storeOp = VK_ATTACHMENT_STORE_OP_STORE;
        atts[0].initialLayout = VK_IMAGE_LAYOUT_UNDEFINED; atts[0].finalLayout = VK_IMAGE_LAYOUT_PRESENT_SRC_KHR;
        atts[1].format = VK_FORMAT_D32_SFLOAT; atts[1].samples = VK_SAMPLE_COUNT_1_BIT;
        atts[1].loadOp = VK_ATTACHMENT_LOAD_OP_CLEAR; atts[1].storeOp = VK_ATTACHMENT_STORE_OP_DONT_CARE;
        atts[1].initialLayout = VK_IMAGE_LAYOUT_UNDEFINED; atts[1].finalLayout = VK_IMAGE_LAYOUT_DEPTH_STENCIL_ATTACHMENT_OPTIMAL;
        VkAttachmentReference cref{0, VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL};
        VkAttachmentReference dref{1, VK_IMAGE_LAYOUT_DEPTH_STENCIL_ATTACHMENT_OPTIMAL};
        VkSubpassDescription sub{};
        sub.pipelineBindPoint = VK_PIPELINE_BIND_POINT_GRAPHICS;
        sub.colorAttachmentCount = 1; sub.pColorAttachments = &cref; sub.pDepthStencilAttachment = &dref;
        VkRenderPassCreateInfo rpi{};
        rpi.sType = VK_STRUCTURE_TYPE_RENDER_PASS_CREATE_INFO;
        rpi.attachmentCount = 2; rpi.pAttachments = atts;
        rpi.subpassCount = 1; rpi.pSubpasses = &sub;
        if (vkCreateRenderPass(dev, &rpi, nullptr, &rp) != VK_SUCCESS) return false;
        fbs.resize(n);
        for (uint32_t i = 0; i < n; ++i) {
            VkImageView fbViews[2] = {views[i], depthView};
            VkFramebufferCreateInfo fi{};
            fi.sType = VK_STRUCTURE_TYPE_FRAMEBUFFER_CREATE_INFO;
            fi.renderPass = rp; fi.attachmentCount = 2; fi.pAttachments = fbViews;
            fi.width = extent.width; fi.height = extent.height; fi.layers = 1;
            VK_CALL(vkCreateFramebuffer(dev, &fi, nullptr, &fbs[i]));
        }
        if (!makePipelineAndCube()) { LOGE("pipeline/cube failed"); return false; }
        VkCommandPoolCreateInfo cpi{};
        cpi.sType = VK_STRUCTURE_TYPE_COMMAND_POOL_CREATE_INFO;
        cpi.queueFamilyIndex = qfam;
        VK_CALL(vkCreateCommandPool(dev, &cpi, nullptr, &pool));
        VkCommandBufferAllocateInfo cai{};
        cai.sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_ALLOCATE_INFO;
        cai.commandPool = pool; cai.level = VK_COMMAND_BUFFER_LEVEL_PRIMARY; cai.commandBufferCount = 1;
        VK_CALL(vkAllocateCommandBuffers(dev, &cai, &cmd));
        return true;
    }

    void drawFrame(const rove::PlayerSession& session, const rove::OrbitCamera& camera,
                       const rove::PlaceEntry* entry, const rove::GuiScreen* gui,
                       rove::AssetCache* assets = nullptr) {
        if (!ready) return;
        uint32_t img = 0;
        VkResult r = vkAcquireNextImageKHR(dev, swap, UINT64_MAX, semA, VK_NULL_HANDLE, &img);
        if (r == VK_ERROR_OUT_OF_DATE_KHR || r == VK_SUBOPTIMAL_KHR) { recreate(); return; }
        if (r != VK_SUCCESS) return;
        VK_CALL(vkWaitForFences(dev, 1, &fence, VK_TRUE, UINT64_MAX));
        VK_CALL(vkResetFences(dev, 1, &fence));
        VK_CALL(vkResetCommandBuffer(cmd, 0));
        VkCommandBufferBeginInfo bi{};
        bi.sType = VK_STRUCTURE_TYPE_COMMAND_BUFFER_BEGIN_INFO;
        VK_CALL(vkBeginCommandBuffer(cmd, &bi));
        double aspect = extent.height ? (double)extent.width / (double)extent.height : 1.0;
        rove::Mat4 proj = rove::perspectiveMatrix(1.2217, aspect, 0.1, 1000.0);
        rove::Mat4 view = rove::viewMatrix(camera.frame());
        rove::Mat4 vp = rove::matMul(proj, view);
        std::vector<rove::DrawCommand> draws = rove::buildRenderList(session.world(), camera.eyePosition());
        VkClearValue clears[2]{};
        clears[0].color = {{0.45f, 0.62f, 0.82f, 1.0f}};
        clears[1].depthStencil = {1.0f, 0};
        VkRenderPassBeginInfo rbi{};
        rbi.sType = VK_STRUCTURE_TYPE_RENDER_PASS_BEGIN_INFO;
        rbi.renderPass = rp; rbi.framebuffer = fbs[img];
        rbi.renderArea = {{0, 0}, extent};
        rbi.clearValueCount = 2; rbi.pClearValues = clears;
        vkCmdBeginRenderPass(cmd, &rbi, VK_SUBPASS_CONTENTS_INLINE);
        VkViewport viewport{0.0f, 0.0f, (float)extent.width, (float)extent.height, 0.0f, 1.0f};
        vkCmdSetViewport(cmd, 0, 1, &viewport);
        VkRect2D scissor{{0, 0}, extent};
        vkCmdSetScissor(cmd, 0, 1, &scissor);
        vkCmdBindPipeline(cmd, VK_PIPELINE_BIND_POINT_GRAPHICS, pipeline);
        if (!whiteView) { rove::ImageData unused; ensureWhiteTexture(unused); }
        VkDeviceSize offset = 0;
        VkBuffer boundBuf = VK_NULL_HANDLE;
        auto clampf = [](double v) { return (float)(v < 0.0 ? 0.0 : (v > 1.0 ? 1.0 : v)); };
        for (const auto& d : draws) {
            std::shared_ptr<const rove::MeshData> meshHolder;
            std::shared_ptr<const rove::ImageData> texHolder;
            if (assets) {
                if (d.isUnion && !d.unionKey.empty()) {
                    assets->ensureUnion(d.unionKey, d.unionBytes);
                    meshHolder = assets->unionMeshFor(d.unionKey);
                } else if (!d.meshId.empty()) {
                    assets->requestMesh(d.meshId);
                    meshHolder = assets->meshFor(d.meshId);
                }
                if (!d.textureId.empty()) {
                    assets->requestTexture(d.textureId);
                    texHolder = assets->textureFor(d.textureId);
                }
            }
            GpuMesh* gm = nullptr;
            rove::Mat4 model;
            float vcolMode = 0.0f;
            if (meshHolder) {
                std::string key = d.isUnion ? d.unionKey : rove::AssetCache::meshKeyFor(d.meshId);
                gm = meshBufferFor(key, *meshHolder);
                if (gm) {
                    model = rove::meshModelMatrix(d, meshHolder->extent, meshHolder->center);
                    if (!meshHolder->colors.empty())
                        vcolMode = meshHolder->colorsTint ? 1.0f : 2.0f;
                }
            }
            if (!gm) {
                std::string key = "shape:" + std::to_string(static_cast<int>(d.shape));
                auto proc = procCache.find(key);
                if (proc == procCache.end()) {
                    auto inserted = procCache.emplace(key, rove::proceduralGeometry(d.shape));
                    proc = inserted.first;
                }
                gm = meshBufferFor(key, proc->second);
                model = rove::modelMatrix(d);
                vcolMode = 0.0f;
            }
            if (!gm) continue;
            bool textured = false;
            VkImageView texView = whiteView;
            if (meshHolder && texHolder && meshHolder->hasUvs) {
                GpuTex* gt = textureForKey(rove::AssetCache::textureKeyFor(d.textureId), *texHolder);
                if (gt && gt->view) { texView = gt->view; textured = true; }
            }
            if (gm->buffer != boundBuf) {
                vkCmdBindVertexBuffers(cmd, 0, 1, &gm->buffer, &offset);
                boundBuf = gm->buffer;
            }
            bindTexture(cmd, texView);
            Push push{};
            push.mvp = rove::matMul(vp, model);
            push.color[0] = clampf(d.color.x);
            push.color[1] = clampf(d.color.y);
            push.color[2] = clampf(d.color.z);
            double a = 1.0 - d.transparency;
            push.color[3] = clampf(a < 0.0 ? 0.0 : (a > 1.0 ? 1.0 : a));
            push.uvScaleOffset[0] = 1.0f; push.uvScaleOffset[1] = 1.0f;
            push.useTexture = textured ? 1.0f : 0.0f;
            push.vcolMode = vcolMode;
            vkCmdPushConstants(cmd, pipeLayout, VK_SHADER_STAGE_VERTEX_BIT, 0, sizeof(Push), &push);
            vkCmdDraw(cmd, gm->count, 1, 0, 0);
        }

        {
            VkDeviceSize boff = 0;
            vkCmdBindVertexBuffers(cmd, 0, 1, &vbuf, &boff);
            bindTexture(cmd, whiteView);
        }
        if (gui) {
            // Live game/Core GUI: non-ScreenGui elements as ortho quads
            // in draw order, bg alpha from BackgroundTransparency,
            // bitmap text centered in the element rect. ScreenGui roots
            // are skipped (they cover the viewport; their children are
            // the visible elements).
            std::vector<const rove::GuiElement*> elements;
            gui->collectDrawElements(elements);
            rove::Mat4 guiOrtho = rove::orthoMatrix((double)extent.width, (double)extent.height);
            auto clamp01 = [](double v) { return (float)(v < 0.0 ? 0.0 : (v > 1.0 ? 1.0 : v)); };
            auto pushGuiQuad = [&](double cx, double cy, double z, double w, double h,
                                   float r, float g, float b, float a) {
                rove::DrawCommand q;
                q.position = {cx, cy, z};
                q.size = {w, h, 1.0};
                Push pc{};
                pc.mvp = rove::matMul(guiOrtho, rove::modelMatrix(q));
                pc.color[0] = r; pc.color[1] = g; pc.color[2] = b; pc.color[3] = a;
                vkCmdPushConstants(cmd, pipeLayout, VK_SHADER_STAGE_VERTEX_BIT, 0, sizeof(Push), &pc);
                vkCmdDraw(cmd, blockCount, 1, 0, 0);
            };
            for (const rove::GuiElement* el : elements) {
                if (!el || el->className == "ScreenGui") continue;
                if (el->abs.w <= 0.0 || el->abs.h <= 0.0) continue;
                double alpha = 1.0 - el->bgTransparency;
                if (alpha > 0.01) {
                    pushGuiQuad(el->abs.x + el->abs.w / 2.0, el->abs.y + el->abs.h / 2.0,
                                -0.4, el->abs.w, el->abs.h,
                                clamp01(el->bgColor.x), clamp01(el->bgColor.y),
                                clamp01(el->bgColor.z), clamp01(alpha));
                }
                if (!el->text.empty()) {
                    double charH = el->abs.h * 0.5;
                    double cell = charH / 5.0;
                    double adv = cell * 4.0;
                    double totalW = adv * (double)el->text.size() - cell;
                    double x0 = el->abs.x + el->abs.w / 2.0 - totalW / 2.0;
                    double cy = el->abs.y + el->abs.h / 2.0;
                    for (size_t i = 0; i < el->text.size(); ++i) {
                        const char* const* rows = glyphFor(el->text[i]);
                        if (!rows) continue;
                        for (int rr = 0; rr < 5; ++rr)
                            for (int cc = 0; cc < 3; ++cc)
                                if (rows[rr][cc] == '1')
                                    pushGuiQuad(x0 + (double)i * adv + cc * cell + cell * 0.5,
                                                cy - charH * 0.5 + rr * cell + cell * 0.5,
                                                -0.8, cell * 0.82, cell * 0.82,
                                                1.0f, 1.0f, 1.0f, 1.0f);
                    }
                }
            }
        }

        if (entry) {
            // Home place-ID entry (session Idle/Failed): display strip,
            // keypad quads with 3x5 bitmap labels, error line above.
            rove::Mat4 ortho = rove::orthoMatrix((double)extent.width, (double)extent.height);
            auto pushQuad = [&](double cx, double cy, double z, double w, double h,
                                float r, float g, float b) {
                rove::DrawCommand q;
                q.position = {cx, cy, z};
                q.size = {w, h, 1.0};
                Push pc{};
                pc.mvp = rove::matMul(ortho, rove::modelMatrix(q));
                pc.color[0] = r; pc.color[1] = g; pc.color[2] = b; pc.color[3] = 1.0f;
                vkCmdPushConstants(cmd, pipeLayout, VK_SHADER_STAGE_VERTEX_BIT, 0, sizeof(Push), &pc);
                vkCmdDraw(cmd, blockCount, 1, 0, 0);
            };
            auto drawText = [&](const std::string& text, double cx, double cy,
                                double charH, float r, float g, float b) {
                double cell = charH / 5.0;
                double adv = cell * 4.0;
                double totalW = adv * (double)text.size() - cell;
                double x0 = cx - totalW / 2.0;
                for (size_t i = 0; i < text.size(); ++i) {
                    const char* const* rows = glyphFor(text[i]);
                    if (!rows) continue;
                    for (int rr = 0; rr < 5; ++rr)
                        for (int cc = 0; cc < 3; ++cc)
                            if (rows[rr][cc] == '1')
                                pushQuad(x0 + (double)i * adv + cc * cell + cell * 0.5,
                                         cy - charH * 0.5 + rr * cell + cell * 0.5,
                                         -0.8, cell * 0.82, cell * 0.82, r, g, b);
                }
            };
            double vw = (double)extent.width, vh = (double)extent.height;
            rove::Rect disp = rove::placeEntryDisplayRect(vw, vh);
            pushQuad(disp.x + disp.w / 2, disp.y + disp.h / 2, -0.4, disp.w, disp.h,
                     0.85f, 0.86f, 0.88f);
            if (!entry->text().empty())
                drawText(entry->text(), disp.x + disp.w / 2, disp.y + disp.h / 2,
                         disp.h * 0.62, 0.08f, 0.08f, 0.1f);
            for (const auto& k : rove::placeEntryLayout(vw, vh)) {
                float r = 0.16f, g = 0.17f, b = 0.2f;
                if (k.kind == rove::EntryKey::Kind::Join) { r = 0.13f; g = 0.5f; b = 0.24f; }
                else if (k.kind != rove::EntryKey::Kind::Digit) { r = 0.5f; g = 0.2f; b = 0.18f; }
                pushQuad(k.rect.x + k.rect.w / 2, k.rect.y + k.rect.h / 2, -0.4,
                         k.rect.w, k.rect.h, r, g, b);
                drawText(k.label, k.rect.x + k.rect.w / 2, k.rect.y + k.rect.h / 2,
                         k.rect.h * 0.5, 1.0f, 1.0f, 1.0f);
            }
            if (!entry->error().empty())
                drawText(entry->error(), vw / 2, disp.y - 14, 18, 1.0f, 0.35f, 0.3f);
        }
        vkCmdEndRenderPass(cmd);
        VK_CALL(vkEndCommandBuffer(cmd));
        VkPipelineStageFlags waitStage = VK_PIPELINE_STAGE_COLOR_ATTACHMENT_OUTPUT_BIT;
        VkSubmitInfo si{};
        si.sType = VK_STRUCTURE_TYPE_SUBMIT_INFO;
        si.waitSemaphoreCount = 1; si.pWaitSemaphores = &semA; si.pWaitDstStageMask = &waitStage;
        si.commandBufferCount = 1; si.pCommandBuffers = &cmd;
        si.signalSemaphoreCount = 1; si.pSignalSemaphores = &semD;
        VK_CALL(vkQueueSubmit(queue, 1, &si, fence));
        VkPresentInfoKHR pi{};
        pi.sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR;
        pi.waitSemaphoreCount = 1; pi.pWaitSemaphores = &semD;
        pi.swapchainCount = 1; pi.pSwapchains = &swap; pi.pImageIndices = &img;
        r = vkQueuePresentKHR(queue, &pi);
        if (r == VK_ERROR_OUT_OF_DATE_KHR || r == VK_SUBOPTIMAL_KHR) recreate();
    }

    void recreate() {
        if (!window) return;
        ANativeWindow* w = window;
        teardown();
        if (!init(w)) LOGE("recreate failed");
    }

    void teardown() {
        ready = false;
        if (dev) {
            vkDeviceWaitIdle(dev);
            clearGpuAssets();
            if (descPool) { vkDestroyDescriptorPool(dev, descPool, nullptr); descPool = VK_NULL_HANDLE; }
            if (descLayout) { vkDestroyDescriptorSetLayout(dev, descLayout, nullptr); descLayout = VK_NULL_HANDLE; }
            if (sampler) { vkDestroySampler(dev, sampler, nullptr); sampler = VK_NULL_HANDLE; }
            descSet = VK_NULL_HANDLE;
            if (pool) vkDestroyCommandPool(dev, pool, nullptr);
            if (pipeline) vkDestroyPipeline(dev, pipeline, nullptr);
            if (pipeLayout) vkDestroyPipelineLayout(dev, pipeLayout, nullptr);
            if (vbuf) vkDestroyBuffer(dev, vbuf, nullptr);
            if (vbufMem) vkFreeMemory(dev, vbufMem, nullptr);
            for (auto fb : fbs) if (fb) vkDestroyFramebuffer(dev, fb, nullptr);
            if (depthView) vkDestroyImageView(dev, depthView, nullptr);
            if (depthImage) vkDestroyImage(dev, depthImage, nullptr);
            if (depthMem) vkFreeMemory(dev, depthMem, nullptr);
            for (auto v : views) if (v) vkDestroyImageView(dev, v, nullptr);
            if (rp) vkDestroyRenderPass(dev, rp, nullptr);
            if (swap) vkDestroySwapchainKHR(dev, swap, nullptr);
            if (fence) vkDestroyFence(dev, fence, nullptr);
            if (semA) vkDestroySemaphore(dev, semA, nullptr);
            if (semD) vkDestroySemaphore(dev, semD, nullptr);
            vkDestroyDevice(dev, nullptr);
        }
        if (inst) {
            if (surf) vkDestroySurfaceKHR(inst, surf, nullptr);
            vkDestroyInstance(inst, nullptr);
        }
        inst = VK_NULL_HANDLE; phys = VK_NULL_HANDLE; dev = VK_NULL_HANDLE;
        queue = VK_NULL_HANDLE; surf = VK_NULL_HANDLE; swap = VK_NULL_HANDLE;
        rp = VK_NULL_HANDLE; pipeline = VK_NULL_HANDLE; pipeLayout = VK_NULL_HANDLE;
        vbuf = VK_NULL_HANDLE; vbufMem = VK_NULL_HANDLE;
        depthImage = VK_NULL_HANDLE; depthMem = VK_NULL_HANDLE; depthView = VK_NULL_HANDLE;
        pool = VK_NULL_HANDLE; cmd = VK_NULL_HANDLE;
        fence = VK_NULL_HANDLE; semA = VK_NULL_HANDLE; semD = VK_NULL_HANDLE;
        images.clear(); views.clear(); fbs.clear();
    }
};

struct MainCtx {
    VkShell* shell = nullptr;
    rove::InputRouter* input = nullptr;
    rove::PlaceEntry* entry = nullptr;
    rove::PlayerSession* session = nullptr;
    rove::NativeLuauVm* vm = nullptr;
    double vw = 0, vh = 0;   // last known viewport, for keypad hit-tests
};

static void handleCmd(android_app* app, int32_t command) {
    auto* ctx = (MainCtx*)app->userData;
    VkShell* shell = ctx ? ctx->shell : nullptr;
    switch (command) {
        case APP_CMD_INIT_WINDOW:
            if (app->window && shell) shell->init(app->window);
            break;
        case APP_CMD_TERM_WINDOW:
            if (shell) shell->teardown();
            break;
        case APP_CMD_RESUME:
            LOGI("resumed");
            break;
        default:
            break;
    }
}

// MotionEvents (all pointers) -> InputRouter (GUI tap first, then
// joystick / look). A Down the router consumed as a GUI tap fires
// Activated + MouseButton1Click into the Luau VM here. The orbit
// camera rotates from these events and its focus follows the
// character via CharacterController (m8c).
static int32_t handleInput(android_app* app, AInputEvent* event) {
    auto* ctx = (MainCtx*)app->userData;
    if (!ctx) return 0;
    bool entryActive = ctx->session && ctx->entry &&
        (ctx->session->state() == rove::PlayerSession::State::Idle ||
         ctx->session->state() == rove::PlayerSession::State::Failed);
    auto submitJoin = [&](uint64_t placeId) {
        std::string err;
        if (!ctx->session->joinPlace(placeId, err)) {
            LOGE("join place %llu failed: %s", (unsigned long long)placeId, err.c_str());
        } else {
            LOGI("joining place %llu", (unsigned long long)placeId);
        }
    };
    if (AInputEvent_getType(event) == AINPUT_EVENT_TYPE_KEY) {
        if (!entryActive) return 0;
        if (AKeyEvent_getAction(event) != AKEY_EVENT_ACTION_DOWN) return 1;
        int32_t kc = AKeyEvent_getKeyCode(event);
        rove::EntryKey key;
        if (kc >= AKEYCODE_0 && kc <= AKEYCODE_9) {
            key.kind = rove::EntryKey::Kind::Digit;
            key.digit = (char)('0' + (kc - AKEYCODE_0));
        } else if (kc >= AKEYCODE_NUMPAD_0 && kc <= AKEYCODE_NUMPAD_9) {
            key.kind = rove::EntryKey::Kind::Digit;
            key.digit = (char)('0' + (kc - AKEYCODE_NUMPAD_0));
        } else if (kc == AKEYCODE_DEL) {
            key.kind = rove::EntryKey::Kind::Backspace;
        } else if (kc == AKEYCODE_ENTER || kc == AKEYCODE_NUMPAD_ENTER) {
            key.kind = rove::EntryKey::Kind::Join;
        } else if (kc == AKEYCODE_ESCAPE) {
            key.kind = rove::EntryKey::Kind::Clear;
        } else {
            return 0;
        }
        uint64_t joined = 0;
        if (rove::applyPlaceEntryKey(*ctx->entry, key, joined)) submitJoin(joined);
        return 1;
    }
    if (!ctx->input || AInputEvent_getType(event) != AINPUT_EVENT_TYPE_MOTION) return 0;
    int32_t rawAction = AMotionEvent_getAction(event);
    int32_t action = rawAction & AMOTION_EVENT_ACTION_MASK;
    size_t pointerCount = (size_t)AMotionEvent_getPointerCount(event);
    if (pointerCount == 0) pointerCount = 1;
    int32_t actionIndex = (rawAction & AMOTION_EVENT_ACTION_POINTER_INDEX_MASK) >>
                          AMOTION_EVENT_ACTION_POINTER_INDEX_SHIFT;
    if (actionIndex < 0 || (size_t)actionIndex >= pointerCount) actionIndex = 0;
    if (entryActive) {
        // Home entry owns the screen: keypad taps only, no camera routing.
        if (action == AMOTION_EVENT_ACTION_DOWN || action == AMOTION_EVENT_ACTION_POINTER_DOWN) {
            double x = AMotionEvent_getX(event, (size_t)actionIndex);
            double y = AMotionEvent_getY(event, (size_t)actionIndex);
            auto keys = rove::placeEntryLayout(ctx->vw, ctx->vh);
            const rove::EntryKey* hit = rove::hitPlaceEntryKey(keys, x, y);
            if (hit) {
                uint64_t joined = 0;
                if (rove::applyPlaceEntryKey(*ctx->entry, *hit, joined)) submitJoin(joined);
            }
        }
        return 1;
    }
    auto sendTouch = [&](rove::TouchEvent::Type type, size_t idx) {
        int32_t pointerId = AMotionEvent_getPointerId(event, idx);
        double x = AMotionEvent_getX(event, idx);
        double y = AMotionEvent_getY(event, idx);
        uint64_t tapsBefore = ctx->input->guiTapCount;
        ctx->input->onTouch(rove::TouchEvent{type, pointerId, x, y});
        // A GUI-first Down consumed by InputRouter fires the game's
        // Activated + MouseButton1Click here (game UIs were dead in v9
        // because taps never reached Luau).
        if (type == rove::TouchEvent::Type::Down &&
            ctx->input->guiTapCount != tapsBefore && ctx->input->lastGuiTap && ctx->vm) {
            rove::InstanceId tapId = (rove::InstanceId)*ctx->input->lastGuiTap;
            ctx->vm->fireActivated(tapId, x, y);
            ctx->vm->fireEvent(tapId, "MouseButton1Click", x, y);
            LOGI("gui tap fired id=%llu", (unsigned long long)tapId);
        }
    };
    if (action == AMOTION_EVENT_ACTION_DOWN || action == AMOTION_EVENT_ACTION_POINTER_DOWN) {
        sendTouch(rove::TouchEvent::Type::Down, (size_t)actionIndex);
    } else if (action == AMOTION_EVENT_ACTION_MOVE) {
        for (size_t i = 0; i < pointerCount; ++i) sendTouch(rove::TouchEvent::Type::Move, i);
    } else if (action == AMOTION_EVENT_ACTION_POINTER_UP) {
        sendTouch(rove::TouchEvent::Type::Up, (size_t)actionIndex);
    } else if (action == AMOTION_EVENT_ACTION_UP) {
        sendTouch(rove::TouchEvent::Type::Up, 0);
    } else if (action == AMOTION_EVENT_ACTION_CANCEL) {
        for (size_t i = 0; i < pointerCount; ++i) sendTouch(rove::TouchEvent::Type::Up, i);
    }
    return 1;
}

void android_main(android_app* app) {
    VkShell shell;
    rove::RoveBridgeTransport transport(rove::nativeBridgeApi());
    rove::PlayerSession session(transport);
    rove::NativeLuauVm vm;
    rove::OrbitCamera camera;
    rove::GuiScreen gui;
    gui.viewport = {0, 0, 800, 450};
    rove::InputRouter input(camera, &gui, 800, 450);
    rove::CharacterController character;
    rove::PlaceEntry entry;
    rove::AssetCache assets([&session](uint64_t id, std::optional<uint64_t> version,
                                       uint64_t /*place*/, std::vector<uint8_t>& out) {
        return session.fetchAssetBytes(id, version, out);
    });
    MainCtx ctx{&shell, &input, &entry, &session, &vm};
    app->userData = &ctx;
    app->onAppCmd = handleCmd;
    app->onInputEvent = handleInput;
    if (rove::nativeBridgeApi().complete()) {
        LOGI("rove bridge linked; place-ID entry shown while session is idle");
    } else {
        LOGE("rove bridge NOT linked in this build (nativeBridgeApi incomplete)");
    }
    struct timespec lastTs {};
    bool haveTs = false;
    uint64_t vmGeneration = 0;
    bool vmAttached = false;
    bool playerScriptsInstalled = false;
    double vmElapsed = 0.0;
    LOGI("roveplayer android_main start");
    while (!app->destroyRequested) {
        int events = 0;
        android_poll_source* source = nullptr;
        int timeout = shell.ready ? 0 : 100;
        int rc = ALooper_pollOnce(timeout, nullptr, &events, (void**)&source);
        if (rc >= 0 && source) {
            source->process(app, source);
            continue;
        }
        if (shell.ready) {
            if (shell.extent.width && shell.extent.height) {
                gui.viewport = {0, 0, (double)shell.extent.width, (double)shell.extent.height};
                gui.layout();
                input.setViewport((double)shell.extent.width, (double)shell.extent.height);
                ctx.vw = (double)shell.extent.width;
                ctx.vh = (double)shell.extent.height;
            }
            session.frame();
            double dt = 1.0 / 60.0;
            {
                struct timespec now {};
                if (clock_gettime(CLOCK_MONOTONIC, &now) == 0) {
                    if (haveTs) {
                        dt = (double)(now.tv_sec - lastTs.tv_sec) +
                             (double)(now.tv_nsec - lastTs.tv_nsec) / 1e9;
                        if (dt < 0.0) dt = 0.0;
                        if (dt > 0.1) dt = 0.1;
                    }
                    lastTs = now;
                    haveTs = true;
                }
            }
            assets.setPlaceId(session.currentPlace());
            if (session.state() == rove::PlayerSession::State::Playing) {
                if (!vmAttached || session.gpuGeneration() != vmGeneration) {
                    vmGeneration = session.gpuGeneration();
                    assets.reset();
                    shell.clearGpuAssets();
                    vm.resetForNewPlace();
                    vm.attachWorld(session.world());
                    playerScriptsInstalled = false;
                    vmElapsed = 0.0;
                    vmAttached = true;
                    LOGI("luau vm attached for place gen=%llu", (unsigned long long)vmGeneration);
                }
                bool hasDataModel = false;
                for (const rove::Instance* n : session.world().all()) {
                    if (n->className == "DataModel") { hasDataModel = true; break; }
                }
                if (hasDataModel) {
                    vm.refreshGlobals();
                    if (!playerScriptsInstalled &&
                        rove::installPlayerModuleScripts(session.world())) {
                        playerScriptsInstalled = true;
                        LOGI("PlayerModule scripts installed");
                    }
                    std::string scriptErr;
                    if (!vm.runWorldScripts(scriptErr) && !scriptErr.empty()) {
                        LOGE("world scripts error: %s", scriptErr.c_str());
                    }
                    gui.rebuildFromWorld(session.world());
                    gui.layout();
                } else {
                    gui.roots.clear();
                }
                vmElapsed += dt;
                vm.stepFrame(dt, vmElapsed);
                if (!vm.output().empty()) {
                    LOGI("luau output: %s", vm.output().c_str());
                    vm.clearOutput();
                }
                bool jump = input.consumeJumpPressed();
                auto stepResult = character.step(session, input.moveDirection(), jump, dt);
                if (stepResult.resolved) camera.followTarget(character.focusPosition());
            } else {
                character.reset();
                vmAttached = false;
                playerScriptsInstalled = false;
                vmElapsed = 0.0;
                gui.roots.clear();
            }
            bool entryShown = session.state() == rove::PlayerSession::State::Idle ||
                              session.state() == rove::PlayerSession::State::Failed;
            shell.drawFrame(session, camera, entryShown ? &entry : nullptr,
                          session.state() == rove::PlayerSession::State::Playing ? &gui : nullptr,
                          &assets);
        }
    }
    assets.reset();
    session.leave();
    shell.teardown();
    LOGI("roveplayer android_main exit");
}
