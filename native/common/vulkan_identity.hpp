#pragma once

#include <string>
#include <vector>

namespace prototype_1 {

struct VulkanIdentity {
    std::string description;
    std::string pci_bdf;
};

// Returns a PCI BDF only when exactly one Vulkan physical device has the
// requested description. Ambiguous identical names fail closed.
std::string select_unique_bdf(const std::vector<VulkanIdentity>& identities,
                              const std::string& description);

// Enumerates Vulkan devices through the system loader without adding a
// load-time vulkan-1.dll dependency. Empty means unavailable or unresolved.
std::vector<VulkanIdentity> enumerate_windows_vulkan_identities();

} // namespace prototype_1
