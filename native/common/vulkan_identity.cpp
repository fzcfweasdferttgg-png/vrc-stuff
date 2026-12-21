#include "vulkan_identity.hpp"

namespace prototype_1 {

std::string select_unique_bdf(const std::vector<VulkanIdentity>& identities,
                              const std::string& description) {
    if (description.empty()) return {};
    const VulkanIdentity* match = nullptr;
    for (const auto& identity : identities) {
        if (identity.description != description || identity.pci_bdf.empty()) continue;
        if (match != nullptr) return {};
        match = &identity;
    }
    return match != nullptr ? match->pci_bdf : std::string();
}

} // namespace prototype_1

#if defined(_WIN32) && defined(PROTOTYPE_1_WITH_VULKAN)

#include <windows.h>

#include <vulkan/vulkan.h>

#include <cstdio>
#include <cstring>
#include <utility>
#include <vector>

namespace prototype_1 {
namespace {

using D3DKMT_HANDLE = UINT;
constexpr UINT KMTQAITYPE_ADAPTERADDRESS_VALUE = 6;
constexpr UINT KMTQAITYPE_ADAPTERADDRESS_RENDER_VALUE = 53;

struct D3DKMT_OPENADAPTERFROMLUID_DATA {
    LUID AdapterLuid;
    D3DKMT_HANDLE hAdapter;
};
struct D3DKMT_CLOSEADAPTER_DATA {
    D3DKMT_HANDLE hAdapter;
};
struct D3DKMT_ADAPTERADDRESS_DATA {
    UINT BusNumber;
    UINT DeviceNumber;
    UINT FunctionNumber;
};
struct D3DKMT_QUERYADAPTERINFO_DATA {
    D3DKMT_HANDLE hAdapter;
    UINT Type;
    void* pPrivateDriverData;
    UINT PrivateDriverDataSize;
};

extern "C" {
__declspec(dllimport) LONG WINAPI D3DKMTOpenAdapterFromLuid(D3DKMT_OPENADAPTERFROMLUID_DATA*);
__declspec(dllimport) LONG WINAPI D3DKMTCloseAdapter(const D3DKMT_CLOSEADAPTER_DATA*);
__declspec(dllimport) LONG WINAPI D3DKMTQueryAdapterInfo(D3DKMT_QUERYADAPTERINFO_DATA*);
}

std::string pci_bdf_from_luid(const LUID& luid) {
    D3DKMT_OPENADAPTERFROMLUID_DATA open{};
    open.AdapterLuid = luid;
    if (D3DKMTOpenAdapterFromLuid(&open) < 0) return {};

    D3DKMT_ADAPTERADDRESS_DATA address{};
    D3DKMT_QUERYADAPTERINFO_DATA query{};
    query.hAdapter = open.hAdapter;
    query.Type = KMTQAITYPE_ADAPTERADDRESS_VALUE;
    query.pPrivateDriverData = &address;
    query.PrivateDriverDataSize = sizeof(address);
    LONG status = D3DKMTQueryAdapterInfo(&query);
    if (status < 0) {
        query.Type = KMTQAITYPE_ADAPTERADDRESS_RENDER_VALUE;
        status = D3DKMTQueryAdapterInfo(&query);
    }
    const D3DKMT_CLOSEADAPTER_DATA close{open.hAdapter};
    const LONG close_status = D3DKMTCloseAdapter(&close);
    if (status < 0 || close_status < 0) return {};

    // D3DKMT's legacy adapter address describes the Windows PCI domain-zero
    // location. Non-zero domains continue to require VK_EXT_pci_bus_info.
    char bdf[16]{};
    std::snprintf(bdf, sizeof(bdf), "0000:%02x:%02x.%x", address.BusNumber,
                  address.DeviceNumber, address.FunctionNumber);
    return bdf;
}

struct ModuleGuard {
    HMODULE value = nullptr;
    ~ModuleGuard() {
        if (value != nullptr) FreeLibrary(value);
    }
};

struct InstanceGuard {
    VkInstance value = VK_NULL_HANDLE;
    PFN_vkDestroyInstance destroy = nullptr;
    ~InstanceGuard() {
        if (value != VK_NULL_HANDLE && destroy != nullptr) destroy(value, nullptr);
    }
};

} // namespace

std::vector<VulkanIdentity> enumerate_windows_vulkan_identities() {
    std::vector<VulkanIdentity> out;
    ModuleGuard module{LoadLibraryW(L"vulkan-1.dll")};
    if (module.value == nullptr) return out;

    const auto get_proc = reinterpret_cast<PFN_vkGetInstanceProcAddr>(
        reinterpret_cast<void*>(GetProcAddress(module.value, "vkGetInstanceProcAddr")));
    const auto create_instance = reinterpret_cast<PFN_vkCreateInstance>(
        reinterpret_cast<void*>(GetProcAddress(module.value, "vkCreateInstance")));
    const auto destroy_instance = reinterpret_cast<PFN_vkDestroyInstance>(
        reinterpret_cast<void*>(GetProcAddress(module.value, "vkDestroyInstance")));
    const auto enumerate_devices = reinterpret_cast<PFN_vkEnumeratePhysicalDevices>(
        reinterpret_cast<void*>(GetProcAddress(module.value, "vkEnumeratePhysicalDevices")));
    if (get_proc == nullptr || create_instance == nullptr || destroy_instance == nullptr ||
        enumerate_devices == nullptr) {
        return out;
    }

    VkApplicationInfo app{};
    app.sType = VK_STRUCTURE_TYPE_APPLICATION_INFO;
    app.pApplicationName = "prototype-1-pci-identity";
    app.apiVersion = VK_API_VERSION_1_1;
    VkInstanceCreateInfo create_info{};
    create_info.sType = VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO;
    create_info.pApplicationInfo = &app;
    InstanceGuard instance{};
    instance.destroy = destroy_instance;
    if (create_instance(&create_info, nullptr, &instance.value) != VK_SUCCESS) return out;

    auto properties2 = reinterpret_cast<PFN_vkGetPhysicalDeviceProperties2>(
        reinterpret_cast<void*>(get_proc(instance.value, "vkGetPhysicalDeviceProperties2")));
    if (properties2 == nullptr) {
        properties2 = reinterpret_cast<PFN_vkGetPhysicalDeviceProperties2>(
            reinterpret_cast<void*>(get_proc(instance.value, "vkGetPhysicalDeviceProperties2KHR")));
    }
    if (properties2 == nullptr) return out;

    uint32_t count = 0;
    if (enumerate_devices(instance.value, &count, nullptr) != VK_SUCCESS || count == 0 || count > 64) {
        return out;
    }
    std::vector<VkPhysicalDevice> devices(count);
    if (enumerate_devices(instance.value, &count, devices.data()) != VK_SUCCESS ||
        count > devices.size()) {
        return out;
    }
    devices.resize(count);

    for (const auto device : devices) {
        VkPhysicalDeviceIDProperties id{};
        id.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_ID_PROPERTIES;
        VkPhysicalDeviceProperties2 properties{};
        properties.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PROPERTIES_2;
        properties.pNext = &id;
        properties2(device, &properties);
        if (id.deviceLUIDValid != VK_TRUE) continue;

        LUID luid{};
        static_assert(sizeof(luid) == sizeof(id.deviceLUID), "Windows LUID layout mismatch");
        std::memcpy(&luid, id.deviceLUID, sizeof(luid));
        std::string bdf = pci_bdf_from_luid(luid);
        if (bdf.empty()) continue;
        out.push_back(VulkanIdentity{properties.properties.deviceName, std::move(bdf)});
    }
    return out;
}

} // namespace prototype_1

#else

namespace prototype_1 {
std::vector<VulkanIdentity> enumerate_windows_vulkan_identities() { return {}; }
} // namespace prototype_1

#endif
