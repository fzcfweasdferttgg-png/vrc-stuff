//! Resolve Vulkan devices that lack `VK_EXT_pci_bus_info` on Windows.
//!
//! ggml already selects a process-local device handle. This module only restores
//! its persistent PCI identity through Vulkan's Windows LUID and D3DKMT. It never
//! falls back to an ordinal GPU index and rejects ambiguous identical names.
#![allow(unsafe_code)]

use std::sync::OnceLock;

#[derive(Clone, Debug, Eq, PartialEq)]
struct VulkanIdentity {
    description: String,
    pci_bdf: String,
}

fn select_unique_bdf(identities: &[VulkanIdentity], description: &str) -> Option<String> {
    if description.is_empty() {
        return None;
    }
    let mut matches = identities
        .iter()
        .filter(|identity| identity.description == description && !identity.pci_bdf.is_empty());
    let first = matches.next()?;
    if matches.next().is_some() {
        return None;
    }
    Some(first.pci_bdf.clone())
}

pub fn pci_bdf_for_description(description: &str) -> Option<String> {
    static IDENTITIES: OnceLock<Vec<VulkanIdentity>> = OnceLock::new();
    select_unique_bdf(
        IDENTITIES.get_or_init(enumerate_windows_identities),
        description,
    )
}

#[cfg(windows)]
fn enumerate_windows_identities() -> Vec<VulkanIdentity> {
    enumerate_vulkan_devices()
}

#[cfg(not(windows))]
fn enumerate_windows_identities() -> Vec<VulkanIdentity> {
    Vec::new()
}

#[cfg(windows)]
fn pci_bdf_from_luid(luid_bytes: [u8; 8]) -> Option<String> {
    use std::ffi::c_void;

    use windows::Wdk::Graphics::Direct3D::{
        D3DKMT_ADAPTERADDRESS, D3DKMT_CLOSEADAPTER, D3DKMT_OPENADAPTERFROMLUID,
        D3DKMT_QUERYADAPTERINFO, D3DKMTCloseAdapter, D3DKMTOpenAdapterFromLuid,
        D3DKMTQueryAdapterInfo, KMTQAITYPE_ADAPTERADDRESS, KMTQAITYPE_ADAPTERADDRESS_RENDER,
    };
    use windows::Win32::Foundation::LUID;

    let luid = LUID {
        LowPart: u32::from_ne_bytes(luid_bytes[..4].try_into().ok()?),
        HighPart: i32::from_ne_bytes(luid_bytes[4..].try_into().ok()?),
    };
    let mut open = D3DKMT_OPENADAPTERFROMLUID {
        AdapterLuid: luid,
        ..Default::default()
    };
    let address_size = u32::try_from(size_of::<D3DKMT_ADAPTERADDRESS>()).ok()?;
    // SAFETY: `open` is a valid writable D3DKMT input/output structure and the
    // LUID comes directly from Vulkan's fixed eight-byte deviceLUID field.
    if unsafe { D3DKMTOpenAdapterFromLuid(&raw mut open) }.is_err() {
        return None;
    }

    let mut address = D3DKMT_ADAPTERADDRESS::default();
    let mut query = D3DKMT_QUERYADAPTERINFO {
        hAdapter: open.hAdapter,
        Type: KMTQAITYPE_ADAPTERADDRESS,
        pPrivateDriverData: (&raw mut address).cast::<c_void>(),
        PrivateDriverDataSize: address_size,
    };
    // SAFETY: the adapter remains open, and `address` is writable for exactly
    // `PrivateDriverDataSize` bytes as required by KMTQAITYPE_ADAPTERADDRESS.
    let mut status = unsafe { D3DKMTQueryAdapterInfo(&raw mut query) };
    if status.is_err() {
        query.Type = KMTQAITYPE_ADAPTERADDRESS_RENDER;
        // SAFETY: same live adapter and output structure as above, using the
        // render-adapter query variant on WDDM versions that require it.
        status = unsafe { D3DKMTQueryAdapterInfo(&raw mut query) };
    }
    let close = D3DKMT_CLOSEADAPTER {
        hAdapter: open.hAdapter,
    };
    // SAFETY: this closes the exact handle opened above, once, on every path.
    let close_status = unsafe { D3DKMTCloseAdapter(&raw const close) };
    if status.is_err() || close_status.is_err() {
        return None;
    }

    // D3DKMT's legacy adapter address describes PCI domain zero. Non-zero
    // domains continue to require VK_EXT_pci_bus_info instead of this fallback.
    Some(format!(
        "0000:{:02x}:{:02x}.{:x}",
        address.BusNumber, address.DeviceNumber, address.FunctionNumber
    ))
}

#[cfg(windows)]
fn enumerate_vulkan_devices() -> Vec<VulkanIdentity> {
    use std::ffi::CStr;

    use ash::{Entry, vk};

    struct InstanceGuard(ash::Instance);
    impl Drop for InstanceGuard {
        fn drop(&mut self) {
            // SAFETY: this instance was created successfully by this guard and
            // has not been destroyed elsewhere. No device objects are owned here.
            unsafe { self.0.destroy_instance(None) };
        }
    }

    // SAFETY: the system Vulkan loader is resolved dynamically, preserving the
    // CPU-only posture when vulkan-1.dll is absent.
    let entry = unsafe { Entry::load() };
    let Ok(entry) = entry else {
        return Vec::new();
    };
    let app_info = vk::ApplicationInfo::default()
        .application_name(c"prototype-1-pci-identity")
        .api_version(vk::API_VERSION_1_1);
    let create_info = vk::InstanceCreateInfo::default().application_info(&app_info);
    // SAFETY: `app_info` and `create_info` contain only valid borrowed strings
    // and no layers/extensions. The successful instance is destroyed by guard.
    let Ok(instance) = (unsafe { entry.create_instance(&create_info, None) }) else {
        return Vec::new();
    };
    let instance = InstanceGuard(instance);
    // SAFETY: the instance is live and output points to a plain count/device
    // array managed by ash. A 64-device bound prevents unbounded host input.
    let Ok(devices) = (unsafe { instance.0.enumerate_physical_devices() }) else {
        return Vec::new();
    };
    if devices.is_empty() || devices.len() > 64 {
        return Vec::new();
    }

    let mut out = Vec::new();
    for device in devices {
        let mut id = vk::PhysicalDeviceIDProperties::default();
        let mut properties = vk::PhysicalDeviceProperties2::default().push_next(&mut id);
        // SAFETY: the physical device belongs to the live instance and `id`
        // remains borrowed by `properties` for the duration of this call.
        unsafe {
            instance
                .0
                .get_physical_device_properties2(device, &mut properties);
        };
        // SAFETY: Vulkan guarantees `deviceName` is NUL-terminated within the
        // fixed array. Invalid UTF-8 is rejected rather than lossy-matched.
        let description = match (unsafe {
            CStr::from_ptr(properties.properties.device_name.as_ptr())
        })
        .to_str()
        {
            Ok(name) => name.to_owned(),
            Err(_) => continue,
        };
        if id.device_luid_valid == vk::FALSE {
            continue;
        }
        let Some(pci_bdf) = pci_bdf_from_luid(id.device_luid) else {
            continue;
        };
        out.push(VulkanIdentity {
            description,
            pci_bdf,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn unique_description_resolves_and_ambiguity_fails_closed() {
        let identities = vec![
            VulkanIdentity {
                description: "AMD Radeon RX 7900 XTX".to_owned(),
                pci_bdf: "0000:03:00.0".to_owned(),
            },
            VulkanIdentity {
                description: "NVIDIA GeForce RTX 5060 Ti".to_owned(),
                pci_bdf: "0000:07:00.0".to_owned(),
            },
        ];
        assert_eq!(
            select_unique_bdf(&identities, "AMD Radeon RX 7900 XTX").as_deref(),
            Some("0000:03:00.0")
        );
        assert!(select_unique_bdf(&identities, "missing").is_none());
        assert!(select_unique_bdf(&identities, "").is_none());

        let ambiguous = vec![
            VulkanIdentity {
                description: "Same GPU".to_owned(),
                pci_bdf: "0000:03:00.0".to_owned(),
            },
            VulkanIdentity {
                description: "Same GPU".to_owned(),
                pci_bdf: "0000:07:00.0".to_owned(),
            },
        ];
        assert!(select_unique_bdf(&ambiguous, "Same GPU").is_none());
    }
}
