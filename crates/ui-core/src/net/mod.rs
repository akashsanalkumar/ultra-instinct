//! Network adapter discovery.
//!
//! Adapters are identified by `(if_index, MAC, friendly_name)`, never by IP or subnet:
//! two phone tethers can both sit on `192.168.42.x`.
//! Hotplug / DHCP / sleep-resume tracking arrives in Phase 1; socket binding
//! (`bind` + `IP_UNICAST_IF`) in Phase 0.5.

pub mod hostlimit;
pub mod proxy;
pub mod routed;

use ui_ipc::{AdapterInfo, AdapterKind};

/// Active (oper-status up), non-loopback, non-tunnel adapters.
pub fn list_adapters() -> anyhow::Result<Vec<AdapterInfo>> {
    imp::list_adapters()
}

/// Classify by IF type + driver description. Phone tethers report as Ethernet
/// (`IF_TYPE_ETHERNET_CSMACD`), so they are recognised by their RNDIS/NCM driver name.
fn classify(if_type: u32, description: &str) -> AdapterKind {
    const IF_TYPE_ETHERNET_CSMACD: u32 = 6;
    const IF_TYPE_IEEE80211: u32 = 71;
    let d = description.to_ascii_lowercase();
    let tether = ["rndis", "remote ndis", "ncm", "usb ethernet", "tether", "android", "iphone", "apple mobile"]
        .iter()
        .any(|k| d.contains(k));
    match if_type {
        _ if tether => AdapterKind::UsbTether,
        IF_TYPE_IEEE80211 => AdapterKind::Wifi,
        IF_TYPE_ETHERNET_CSMACD => AdapterKind::Ethernet,
        _ => AdapterKind::Other,
    }
}

#[cfg(windows)]
mod imp {
    use std::net::{Ipv4Addr, Ipv6Addr};

    use anyhow::bail;
    use ui_ipc::AdapterInfo;
    use windows_sys::Win32::Foundation::{ERROR_BUFFER_OVERFLOW, NO_ERROR};
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        GAA_FLAG_INCLUDE_GATEWAYS, GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER,
        GAA_FLAG_SKIP_MULTICAST, GetAdaptersAddresses, IP_ADAPTER_ADDRESSES_LH,
    };
    use windows_sys::Win32::Networking::WinSock::{
        AF_INET, AF_INET6, AF_UNSPEC, SOCKADDR, SOCKADDR_IN, SOCKADDR_IN6,
    };

    const IF_OPER_STATUS_UP: i32 = 1;
    const IF_TYPE_SOFTWARE_LOOPBACK: u32 = 24;
    const IF_TYPE_TUNNEL: u32 = 131;

    pub fn list_adapters() -> anyhow::Result<Vec<AdapterInfo>> {
        let flags = GAA_FLAG_INCLUDE_GATEWAYS
            | GAA_FLAG_SKIP_ANYCAST
            | GAA_FLAG_SKIP_MULTICAST
            | GAA_FLAG_SKIP_DNS_SERVER;

        // u64 backing store keeps the buffer 8-byte aligned for IP_ADAPTER_ADDRESSES_LH.
        let mut size: u32 = 16 * 1024;
        let mut buf: Vec<u64>;
        let mut attempts = 0;
        loop {
            buf = vec![0u64; (size as usize).div_ceil(8)];
            let head = buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH;
            // SAFETY: `head` points to `size` writable, aligned bytes.
            let rc = unsafe {
                GetAdaptersAddresses(AF_UNSPEC as u32, flags, std::ptr::null(), head, &mut size)
            };
            match rc {
                NO_ERROR => break,
                ERROR_BUFFER_OVERFLOW if attempts < 4 => attempts += 1,
                _ => bail!("GetAdaptersAddresses failed: error {rc}"),
            }
        }

        let mut out = Vec::new();
        let mut cur = buf.as_ptr() as *const IP_ADAPTER_ADDRESSES_LH;
        while !cur.is_null() {
            // SAFETY: the OS filled a valid linked list inside `buf`, which outlives this loop.
            let a = unsafe { &*cur };
            cur = a.Next;

            if a.OperStatus != IF_OPER_STATUS_UP
                || a.IfType == IF_TYPE_SOFTWARE_LOOPBACK
                || a.IfType == IF_TYPE_TUNNEL
            {
                continue;
            }

            let description = unsafe { wide_to_string(a.Description) };
            let mac = a.PhysicalAddress[..(a.PhysicalAddressLength as usize).min(8)]
                .iter()
                .map(|b| format!("{b:02X}"))
                .collect::<Vec<_>>()
                .join("-");

            let (mut ipv4, mut ipv6) = (Vec::new(), Vec::new());
            let mut ua = a.FirstUnicastAddress;
            while !ua.is_null() {
                let u = unsafe { &*ua };
                ua = u.Next;
                // SAFETY: lpSockaddr points to a sockaddr of the advertised family.
                unsafe {
                    let sa = u.Address.lpSockaddr as *const SOCKADDR;
                    if sa.is_null() {
                        continue;
                    }
                    match (*sa).sa_family {
                        AF_INET => {
                            let sin = &*(sa as *const SOCKADDR_IN);
                            ipv4.push(Ipv4Addr::from(sin.sin_addr.S_un.S_addr.to_ne_bytes()).to_string());
                        }
                        AF_INET6 => {
                            let sin6 = &*(sa as *const SOCKADDR_IN6);
                            ipv6.push(Ipv6Addr::from(sin6.sin6_addr.u.Byte).to_string());
                        }
                        _ => {}
                    }
                }
            }

            out.push(AdapterInfo {
                // SAFETY: reading the IfIndex arm of the length/index union.
                if_index: unsafe { a.Anonymous1.Anonymous.IfIndex },
                mac,
                friendly_name: unsafe { wide_to_string(a.FriendlyName) },
                kind: super::classify(a.IfType, &description),
                description,
                ipv4,
                ipv6,
                has_gateway: !a.FirstGatewayAddress.is_null(),
                link_speed_bps: a.ReceiveLinkSpeed,
            });
        }
        Ok(out)
    }

    /// # Safety
    /// `p` must be null or a valid NUL-terminated UTF-16 string.
    unsafe fn wide_to_string(p: *const u16) -> String {
        if p.is_null() {
            return String::new();
        }
        let mut len = 0;
        while unsafe { *p.add(len) } != 0 {
            len += 1;
        }
        String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(p, len) })
    }
}

#[cfg(not(windows))]
mod imp {
    pub fn list_adapters() -> anyhow::Result<Vec<ui_ipc::AdapterInfo>> {
        Ok(Vec::new())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_tethers_by_driver_name() {
        assert_eq!(classify(6, "Remote NDIS based Internet Sharing Device"), AdapterKind::UsbTether);
        assert_eq!(classify(6, "Realtek PCIe 2.5GbE Family Controller"), AdapterKind::Ethernet);
        assert_eq!(classify(71, "Intel(R) Wi-Fi 6E AX211"), AdapterKind::Wifi);
    }

    #[test]
    fn enumerates_without_error() {
        let adapters = list_adapters().unwrap();
        for a in &adapters {
            assert!(a.if_index > 0, "{a:?}");
        }
    }
}
