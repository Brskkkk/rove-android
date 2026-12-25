// Android entry for the focused C++ player. Rendering is Vulkan only,
// through the device system loader (libvulkan.so): there is deliberately
// no second graphics path in this app. This milestone compiles and runs
// a clear/present shell on the window; the game draw list (render_list)
// is consumed by the renderer milestone that follows.
#define VK_USE_PLATFORM_ANDROID_KHR 1
#include <vulkan/vulkan.h>
#include "android_native_app_glue.h"
#include <android/log.h>
#include <android/native_window.h>
#include <cstring>
#include <vector>

#define LOGI(...) __android_log_print(ANDROID_LOG_INFO, "roveplayer", __VA_ARGS__)
#define LOGE(...) __android_log_print(ANDROID_LOG_ERROR, "roveplayer", __VA_ARGS__)
#define VK_CALL(x) do { VkResult _r = (x); if (_r != VK_SUCCESS) { LOGE("vk failed %d at %s:%d", (int)_r, __FILE__, __LINE__); } } while (0)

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
    VkRenderPass rp = VK_NULL_HANDLE;
    VkCommandPool pool = VK_NULL_HANDLE;
    VkCommandBuffer cmd = VK_NULL_HANDLE;
    VkSemaphore semA = VK_NULL_HANDLE, semD = VK_NULL_HANDLE;
    VkFence fence = VK_NULL_HANDLE;
    ANativeWindow* window = nullptr;
    bool ready = false;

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
        // First graphics queue family that can also present to our surface.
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
        fenceInfo.flags = VK_FENCE_CREATE_SIGNALED_BIT;  // first frame waits on a signaled fence
        VK_CALL(vkCreateFence(dev, &fenceInfo, nullptr, &fence));
        VkSemaphoreCreateInfo semInfo{};
        semInfo.sType = VK_STRUCTURE_TYPE_SEMAPHORE_CREATE_INFO;
        VK_CALL(vkCreateSemaphore(dev, &semInfo, nullptr, &semA));
        VK_CALL(vkCreateSemaphore(dev, &semInfo, nullptr, &semD));
        ready = true;
        LOGI("vulkan shell ready %ux%u", extent.width, extent.height);
        return true;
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
        VkAttachmentDescription att{};
        att.format = fmt; att.samples = VK_SAMPLE_COUNT_1_BIT;
        att.loadOp = VK_ATTACHMENT_LOAD_OP_CLEAR; att.storeOp = VK_ATTACHMENT_STORE_OP_STORE;
        att.initialLayout = VK_IMAGE_LAYOUT_UNDEFINED; att.finalLayout = VK_IMAGE_LAYOUT_PRESENT_SRC_KHR;
        VkAttachmentReference ref{0, VK_IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL};
        VkSubpassDescription sub{}; sub.pipelineBindPoint = VK_PIPELINE_BIND_POINT_GRAPHICS;
        sub.colorAttachmentCount = 1; sub.pColorAttachments = &ref;
        VkRenderPassCreateInfo rpi{};
        rpi.sType = VK_STRUCTURE_TYPE_RENDER_PASS_CREATE_INFO;
        rpi.attachmentCount = 1; rpi.pAttachments = &att;
        rpi.subpassCount = 1; rpi.pSubpasses = &sub;
        if (vkCreateRenderPass(dev, &rpi, nullptr, &rp) != VK_SUCCESS) return false;
        fbs.resize(n);
        for (uint32_t i = 0; i < n; ++i) {
            VkFramebufferCreateInfo fi{};
            fi.sType = VK_STRUCTURE_TYPE_FRAMEBUFFER_CREATE_INFO;
            fi.renderPass = rp; fi.attachmentCount = 1; fi.pAttachments = &views[i];
            fi.width = extent.width; fi.height = extent.height; fi.layers = 1;
            VK_CALL(vkCreateFramebuffer(dev, &fi, nullptr, &fbs[i]));
        }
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

    void drawFrame() {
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
        VkClearValue clear{};
        clear.color = {{0.05f, 0.08f, 0.12f, 1.0f}};
        VkRenderPassBeginInfo rbi{};
        rbi.sType = VK_STRUCTURE_TYPE_RENDER_PASS_BEGIN_INFO;
        rbi.renderPass = rp; rbi.framebuffer = fbs[img];
        rbi.renderArea = {{0, 0}, extent};
        rbi.clearValueCount = 1; rbi.pClearValues = &clear;
        vkCmdBeginRenderPass(cmd, &rbi, VK_SUBPASS_CONTENTS_INLINE);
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
            if (pool) vkDestroyCommandPool(dev, pool, nullptr);
            for (auto fb : fbs) if (fb) vkDestroyFramebuffer(dev, fb, nullptr);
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
        rp = VK_NULL_HANDLE; pool = VK_NULL_HANDLE; cmd = VK_NULL_HANDLE;
        fence = VK_NULL_HANDLE; semA = VK_NULL_HANDLE; semD = VK_NULL_HANDLE;
        images.clear(); views.clear(); fbs.clear();
    }
};

static void handleCmd(android_app* app, int32_t cmd) {
    auto* shell = (VkShell*)app->userData;
    switch (cmd) {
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

void android_main(android_app* app) {
    VkShell shell;
    app->userData = &shell;
    app->onAppCmd = handleCmd;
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
        if (shell.ready) shell.drawFrame();
    }
    shell.teardown();
    LOGI("roveplayer android_main exit");
}
