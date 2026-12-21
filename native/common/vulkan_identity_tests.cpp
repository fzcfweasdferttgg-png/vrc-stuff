#include "vulkan_identity.hpp"

#include <string>
#include <vector>

int main() {
    using prototype_1::VulkanIdentity;
    int failures = 0;
    const auto check = [&failures](bool condition) {
        if (!condition) ++failures;
    };

    const std::vector<VulkanIdentity> identities{
        {"AMD Radeon RX 7900 XTX", "0000:03:00.0"},
        {"NVIDIA GeForce RTX 5060 Ti", "0000:07:00.0"},
    };
    check(prototype_1::select_unique_bdf(identities, "AMD Radeon RX 7900 XTX") == "0000:03:00.0");
    check(prototype_1::select_unique_bdf(identities, "NVIDIA GeForce RTX 5060 Ti") == "0000:07:00.0");
    check(prototype_1::select_unique_bdf(identities, "missing").empty());
    check(prototype_1::select_unique_bdf(identities, "").empty());

    const auto ambiguous = std::vector<VulkanIdentity>{
        {"Same GPU", "0000:03:00.0"},
        {"Same GPU", "0000:07:00.0"},
    };
    check(prototype_1::select_unique_bdf(ambiguous, "Same GPU").empty());

    const auto native_id = std::vector<VulkanIdentity>{{"Same GPU", ""}, {"Same GPU", ""}};
    check(prototype_1::select_unique_bdf(native_id, "Same GPU").empty());
    return failures == 0 ? 0 : 1;
}
