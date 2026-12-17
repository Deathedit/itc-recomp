//! Device memory shared between the renderer's Vulkan device and the
//! window's (same GPU and driver): an fd on Linux (VK_KHR_external_memory_fd),
//! an NT handle on Windows (VK_KHR_external_memory_win32).

use anyhow::Result;
use ash::vk;
use std::ffi::CStr;

#[cfg(unix)]
mod sys {
    use super::*;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

    pub const EXTENSION: &CStr = ash::khr::external_memory_fd::NAME;
    pub const HANDLE_TYPE: vk::ExternalMemoryHandleTypeFlags = vk::ExternalMemoryHandleTypeFlags::OPAQUE_FD;
    pub type Device = ash::khr::external_memory_fd::Device;
    pub type Handle = OwnedFd;

    pub fn export(dev: &Device, memory: vk::DeviceMemory) -> Result<Handle> {
        let info = vk::MemoryGetFdInfoKHR::default().memory(memory).handle_type(HANDLE_TYPE);
        Ok(unsafe { OwnedFd::from_raw_fd(dev.get_memory_fd(&info)?) })
    }

    pub fn import(d: &ash::Device, handle: Handle, info: vk::MemoryAllocateInfo) -> Result<vk::DeviceMemory> {
        let mut import = vk::ImportMemoryFdInfoKHR::default().handle_type(HANDLE_TYPE).fd(handle.as_raw_fd());
        let memory = unsafe { d.allocate_memory(&info.push_next(&mut import), None)? };
        // A successful import owns the fd.
        std::mem::forget(handle);
        Ok(memory)
    }
}

#[cfg(windows)]
mod sys {
    use super::*;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};

    pub const EXTENSION: &CStr = ash::khr::external_memory_win32::NAME;
    pub const HANDLE_TYPE: vk::ExternalMemoryHandleTypeFlags = vk::ExternalMemoryHandleTypeFlags::OPAQUE_WIN32;
    pub type Device = ash::khr::external_memory_win32::Device;
    pub type Handle = OwnedHandle;

    pub fn export(dev: &Device, memory: vk::DeviceMemory) -> Result<Handle> {
        let info = vk::MemoryGetWin32HandleInfoKHR::default().memory(memory).handle_type(HANDLE_TYPE);
        Ok(unsafe { OwnedHandle::from_raw_handle(dev.get_memory_win32_handle(&info)? as *mut _) })
    }

    /// The import never owns an NT handle: it's closed here either way (the
    /// memory lives on).
    pub fn import(d: &ash::Device, handle: Handle, info: vk::MemoryAllocateInfo) -> Result<vk::DeviceMemory> {
        let mut import = vk::ImportMemoryWin32HandleInfoKHR::default().handle_type(HANDLE_TYPE).handle(handle.as_raw_handle() as vk::HANDLE);
        Ok(unsafe { d.allocate_memory(&info.push_next(&mut import), None)? })
    }
}

pub use sys::{Device, EXTENSION, HANDLE_TYPE, Handle, export, import};

/// Whether to share, for a device with these extensions
/// (`ITC_SHARED_PRESENT=0` off).
pub fn wanted(has: impl Fn(&CStr) -> bool) -> bool {
    has(EXTENSION) && std::env::var("ITC_SHARED_PRESENT").map_or(true, |v| v != "0")
}
