#[cfg(test)]
pub(crate) mod tests;

use crate::Error;
use std::{ffi::CString, num::NonZeroU32, str::FromStr};

// Ultra Instinct patch: Windows support.
// On Windows the device "name" is a comma-separated list of interface indices
// ("6" or "6,41"). Each new socket is pinned with IP_UNICAST_IF/IPV6_UNICAST_IF
// to the next index in the list (round-robin), so outgoing peer connections are
// spread across adapters.
#[derive(Debug, Clone)]
pub struct BindDevice {
    #[allow(unused)]
    index: NonZeroU32,
    #[allow(unused)]
    name: CString,
    #[cfg(windows)]
    indices: std::sync::Arc<[NonZeroU32]>,
    #[cfg(windows)]
    next: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

#[cfg(windows)]
mod win {
    #[link(name = "ws2_32")]
    unsafe extern "system" {
        pub fn setsockopt(s: usize, level: i32, optname: i32, optval: *const u8, optlen: i32) -> i32;
        pub fn WSAGetLastError() -> i32;
    }
    pub const IPPROTO_IP: i32 = 0;
    pub const IPPROTO_IPV6: i32 = 41;
    pub const IP_UNICAST_IF: i32 = 31;
    pub const IPV6_UNICAST_IF: i32 = 31;
}

impl BindDevice {
    #[cfg(not(windows))]
    pub fn new_from_name(name: &str) -> crate::Result<Self> {
        let name = CString::new(name).map_err(|_| Error::BindDeviceInvalid)?;

        let index = unsafe { libc::if_nametoindex(name.as_ptr()) };
        let index = NonZeroU32::new(index)
            .ok_or_else(|| Error::BindDeviceInvalidError(std::io::Error::last_os_error()))?;
        Ok(Self { index, name })
    }

    #[cfg(windows)]
    pub fn new_from_name(name: &str) -> crate::Result<Self> {
        let indices: Vec<NonZeroU32> = name
            .split(',')
            .map(|p| p.trim().parse::<u32>().ok().and_then(NonZeroU32::new))
            .collect::<Option<_>>()
            .ok_or(Error::BindDeviceInvalid)?;
        let index = *indices.first().ok_or(Error::BindDeviceInvalid)?;
        let name = CString::new(name).map_err(|_| Error::BindDeviceInvalid)?;
        Ok(Self {
            index,
            name,
            indices: indices.into(),
            next: Default::default(),
        })
    }

    pub fn index(&self) -> NonZeroU32 {
        self.index
    }

    pub fn name(&self) -> &str {
        // We constructed from a string so this can't fail
        unsafe { std::str::from_utf8_unchecked(self.name.to_bytes()) }
    }

    #[cfg(target_os = "macos")]
    pub fn bind_sref(&self, sref: &socket2::Socket, is_v6: bool) -> crate::Result<()> {
        if is_v6 {
            sref.bind_device_by_index_v6(Some(self.index))
                .map_err(Error::BindDeviceSetDeviceError)
        } else {
            sref.bind_device_by_index_v4(Some(self.index))
                .map_err(Error::BindDeviceSetDeviceError)
        }
    }

    #[cfg(not(any(target_os = "macos", windows)))]
    pub fn bind_sref(&self, sref: &socket2::Socket, _is_v6: bool) -> crate::Result<()> {
        let name = self.name.as_bytes_with_nul();
        sref.bind_device(Some(name))
            .map_err(Error::BindDeviceSetDeviceError)
    }

    #[cfg(windows)]
    pub fn bind_sref(&self, sref: &socket2::Socket, is_v6: bool) -> crate::Result<()> {
        use std::os::windows::io::AsRawSocket;
        let i = self.next.fetch_add(1, std::sync::atomic::Ordering::Relaxed) % self.indices.len();
        let index = self.indices[i].get();
        // IPv4 wants the index in network byte order, IPv6 in host order.
        let (level, opt, value) = if is_v6 {
            (win::IPPROTO_IPV6, win::IPV6_UNICAST_IF, index)
        } else {
            (win::IPPROTO_IP, win::IP_UNICAST_IF, index.to_be())
        };
        let rc = unsafe {
            win::setsockopt(sref.as_raw_socket() as usize, level, opt, (&value as *const u32).cast(), 4)
        };
        if rc != 0 {
            let code = unsafe { win::WSAGetLastError() };
            return Err(Error::BindDeviceSetDeviceError(std::io::Error::from_raw_os_error(code)));
        }
        Ok(())
    }
}

impl FromStr for BindDevice {
    type Err = crate::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::new_from_name(s)
    }
}
