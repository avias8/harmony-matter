//! Which network adapter the Matter bridge uses on Windows, and what it tells rs-matter
//! about it.
//!
//! rs-matter's own Windows fallback (`GenericNetifs`, built on `if-addrs`) reports no MAC
//! address, does not see link-local IPv6 addresses, and would take any adapter, including
//! the virtual ones of WSL, Hyper-V or a VPN. This module asks Windows directly and picks the
//! adapter that is on the home LAN.

use std::net::{Ipv4Addr, Ipv6Addr};

use rs_matter::dm::clusters::gen_diag::{InterfaceTypeEnum, NetifDiag, NetifInfo};
use rs_matter::dm::networks::NetChangeNotif;
use rs_matter::error::Error;

/// `IfType` values of the IANA interface type registry.
const IF_TYPE_ETHERNET: u32 = 6;
const IF_TYPE_WIFI: u32 = 71;

#[derive(Debug, Clone, PartialEq)]
pub struct Adapter {
    /// The name Windows shows in Network Connections, e.g. `Ethernet 2`.
    pub name: String,
    pub description: String,
    pub index: u32,
    pub mac: [u8; 6],
    pub if_type: u32,
    pub up: bool,
    pub has_gateway: bool,
    pub ipv4: Vec<Ipv4Addr>,
    pub ipv6: Vec<Ipv6Addr>,
}

impl Adapter {
    fn has_lan_ipv4(&self) -> bool {
        self.ipv4
            .iter()
            .any(|a| !a.is_loopback() && !a.is_link_local())
    }

    pub fn has_ipv6(&self) -> bool {
        self.ipv6.iter().any(|a| !a.is_loopback())
    }

    /// A physical Ethernet or Wi-Fi adapter that is connected to a network with a router.
    fn is_lan(&self) -> bool {
        self.up
            && matches!(self.if_type, IF_TYPE_ETHERNET | IF_TYPE_WIFI)
            && self.has_gateway
            && self.has_lan_ipv4()
    }
}

/// Picks the adapter for Matter: the one named by `wanted` if given, else the first LAN
/// adapter, Ethernet before Wi-Fi.
pub fn choose<'a>(adapters: &'a [Adapter], wanted: Option<&str>) -> Option<&'a Adapter> {
    if let Some(name) = wanted {
        return adapters.iter().find(|a| a.name.eq_ignore_ascii_case(name));
    }
    let lan = || adapters.iter().filter(|a| a.is_lan());
    lan()
        .find(|a| a.if_type == IF_TYPE_ETHERNET)
        .or_else(|| lan().next())
}

/// The adapter named by `HARMONY_MATTER_INTERFACE`, if set.
pub fn wanted_from_env() -> Option<String> {
    std::env::var("HARMONY_MATTER_INTERFACE")
        .ok()
        .filter(|s| !s.is_empty())
}

/// What rs-matter sees: only the chosen adapter.
pub struct LanNetif {
    wanted: Option<String>,
    /// Last problem logged, so that the 5 s poll does not repeat it.
    last_problem: std::sync::Mutex<String>,
}

impl LanNetif {
    pub fn new(wanted: Option<String>) -> Self {
        Self {
            wanted,
            last_problem: std::sync::Mutex::new(String::new()),
        }
    }

    fn report(&self, problem: String) {
        let mut last = self.last_problem.lock().unwrap();
        if *last != problem {
            if problem.is_empty() {
                log::info!("network adapter is ready for Matter");
            } else {
                log::warn!("{problem}");
            }
            *last = problem;
        }
    }
}

impl NetifDiag for LanNetif {
    fn netifs(&self, f: &mut dyn FnMut(&NetifInfo) -> Result<(), Error>) -> Result<(), Error> {
        let adapters = match adapters() {
            Ok(adapters) => adapters,
            Err(e) => {
                self.report(format!("cannot list network adapters: {e}"));
                return Ok(());
            }
        };
        let Some(adapter) = choose(&adapters, self.wanted.as_deref()) else {
            self.report(match &self.wanted {
                Some(name) => format!("network adapter \"{name}\" not found"),
                None => "no connected Ethernet or Wi-Fi adapter found".to_string(),
            });
            return Ok(());
        };
        if !adapter.up {
            self.report(format!(
                "network adapter \"{}\" is not connected",
                adapter.name
            ));
        } else if !adapter.has_ipv6() {
            self.report(format!(
                "network adapter \"{}\" has no IPv6 address: Matter needs IPv6. Enable \
                 \"Internet Protocol Version 6 (TCP/IPv6)\" on it; until then the bridge cannot be found",
                adapter.name
            ));
        } else {
            self.report(String::new());
        }
        // rs-matter advertises at most 4 IPv6 addresses and drops the rest. The link-local
        // one is the one Matter controllers on the LAN use, so it goes first.
        let mut ipv6 = adapter.ipv6.clone();
        ipv6.sort_by_key(|a| !a.is_unicast_link_local());
        ipv6.truncate(4);
        let mut hw_addr = [0u8; 8];
        hw_addr[..6].copy_from_slice(&adapter.mac);
        f(&NetifInfo {
            name: &adapter.name,
            operational: adapter.up,
            offprem_svc_reachable_ipv4: None,
            offprem_svc_reachable_ipv6: None,
            hw_addr: &hw_addr,
            ipv4_addrs: &adapter.ipv4,
            ipv6_addrs: &ipv6,
            netif_type: match adapter.if_type {
                IF_TYPE_ETHERNET => InterfaceTypeEnum::Ethernet,
                IF_TYPE_WIFI => InterfaceTypeEnum::WiFi,
                _ => InterfaceTypeEnum::Unspecified,
            },
            netif_index: adapter.index,
        })
    }
}

impl NetChangeNotif for LanNetif {
    /// Polls: rs-matter re-reads the adapter after each wake-up and compares.
    async fn wait_changed(&self) {
        async_io::Timer::after(std::time::Duration::from_secs(5)).await;
    }
}

/// Lists the adapters Windows knows, with their unicast addresses.
#[cfg(windows)]
pub fn adapters() -> std::io::Result<Vec<Adapter>> {
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        GAA_FLAG_INCLUDE_GATEWAYS, GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER,
        GAA_FLAG_SKIP_MULTICAST, GetAdaptersAddresses, IP_ADAPTER_ADDRESSES_LH,
    };
    use windows_sys::Win32::NetworkManagement::Ndis::IfOperStatusUp;
    use windows_sys::Win32::Networking::WinSock::{
        AF_INET, AF_INET6, AF_UNSPEC, IpDadStatePreferred, SOCKADDR_IN, SOCKADDR_IN6,
    };

    const ERROR_BUFFER_OVERFLOW: u32 = 111;
    let flags = GAA_FLAG_INCLUDE_GATEWAYS
        | GAA_FLAG_SKIP_ANYCAST
        | GAA_FLAG_SKIP_MULTICAST
        | GAA_FLAG_SKIP_DNS_SERVER;

    // u64 elements keep the buffer aligned for the structures Windows writes into it.
    let mut buf: Vec<u64> = vec![0; 4096];
    loop {
        let mut size = (buf.len() * 8) as u32;
        // SAFETY: `buf` is writable for `size` bytes and outlives the call.
        let rc = unsafe {
            GetAdaptersAddresses(
                u32::from(AF_UNSPEC),
                flags,
                std::ptr::null(),
                buf.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>(),
                &mut size,
            )
        };
        match rc {
            0 => break,
            ERROR_BUFFER_OVERFLOW => buf.resize((size as usize).div_ceil(8) + 512, 0),
            code => return Err(std::io::Error::from_raw_os_error(code as i32)),
        }
    }

    /// SAFETY: `p` is null or points to a NUL-terminated UTF-16 string.
    unsafe fn wide(p: *const u16) -> String {
        if p.is_null() {
            return String::new();
        }
        let mut len = 0;
        // SAFETY: see the function contract.
        unsafe {
            while *p.add(len) != 0 {
                len += 1;
            }
            String::from_utf16_lossy(std::slice::from_raw_parts(p, len))
        }
    }

    let mut out = Vec::new();
    let mut cursor = buf.as_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
    // SAFETY: on success Windows filled `buf` with a linked list of adapter records whose
    // pointers all point into `buf`, which stays alive and unchanged for the whole loop.
    unsafe {
        while !cursor.is_null() {
            let a = &*cursor;
            let mut adapter = Adapter {
                name: wide(a.FriendlyName),
                description: wide(a.Description),
                index: if a.Anonymous1.Anonymous.IfIndex != 0 {
                    a.Anonymous1.Anonymous.IfIndex
                } else {
                    a.Ipv6IfIndex
                },
                mac: [0; 6],
                if_type: a.IfType,
                up: a.OperStatus == IfOperStatusUp,
                has_gateway: !a.FirstGatewayAddress.is_null(),
                ipv4: Vec::new(),
                ipv6: Vec::new(),
            };
            if a.PhysicalAddressLength == 6 {
                adapter.mac.copy_from_slice(&a.PhysicalAddress[..6]);
            }
            let mut unicast = a.FirstUnicastAddress;
            while !unicast.is_null() {
                let u = &*unicast;
                let sockaddr = u.Address.lpSockaddr;
                if !sockaddr.is_null() && u.DadState == IpDadStatePreferred {
                    match (*sockaddr).sa_family {
                        AF_INET => {
                            let v4 = &*sockaddr.cast::<SOCKADDR_IN>();
                            adapter
                                .ipv4
                                .push(Ipv4Addr::from(v4.sin_addr.S_un.S_addr.to_ne_bytes()));
                        }
                        AF_INET6 => {
                            let v6 = &*sockaddr.cast::<SOCKADDR_IN6>();
                            adapter.ipv6.push(Ipv6Addr::from(v6.sin6_addr.u.Byte));
                        }
                        _ => {}
                    }
                }
                unicast = u.Next;
            }
            out.push(adapter);
            cursor = a.Next;
        }
    }
    Ok(out)
}

#[cfg(not(windows))]
pub fn adapters() -> std::io::Result<Vec<Adapter>> {
    Err(std::io::Error::other(
        "adapter listing is only implemented for Windows",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn adapter(
        name: &str,
        if_type: u32,
        up: bool,
        gateway: bool,
        v4: &str,
        v6: &[&str],
    ) -> Adapter {
        Adapter {
            name: name.into(),
            description: String::new(),
            index: 1,
            mac: [0; 6],
            if_type,
            up,
            has_gateway: gateway,
            ipv4: vec![v4.parse().unwrap()],
            ipv6: v6.iter().map(|a| a.parse().unwrap()).collect(),
        }
    }

    /// The adapters of the development PC on 2026-12-10, shortened.
    fn pc() -> Vec<Adapter> {
        vec![
            adapter(
                "vEthernet (WSL (Hyper-V firewall))",
                6,
                true,
                false,
                "172.25.208.1",
                &["fe80::1"],
            ),
            adapter("NordLynx", 53, false, false, "10.5.0.2", &[]),
            adapter("MediaTek Wi-Fi 7", 71, true, true, "10.0.0.177", &[]),
            adapter("Ethernet", 6, false, false, "169.254.55.189", &[]),
            adapter("Ethernet 2", 6, true, true, "10.0.0.67", &[]),
        ]
    }

    #[test]
    fn prefers_wired_lan_over_wifi_and_virtual_adapters() {
        assert_eq!(choose(&pc(), None).unwrap().name, "Ethernet 2");
    }

    #[test]
    fn falls_back_to_wifi() {
        let mut list = pc();
        list.retain(|a| a.name != "Ethernet 2");
        assert_eq!(choose(&list, None).unwrap().name, "MediaTek Wi-Fi 7");
    }

    #[test]
    fn a_named_adapter_wins_even_when_it_is_down() {
        assert_eq!(choose(&pc(), Some("ethernet")).unwrap().name, "Ethernet");
        assert!(choose(&pc(), Some("nope")).is_none());
    }

    #[test]
    fn nothing_suitable() {
        let list = vec![adapter(
            "vEthernet",
            6,
            true,
            false,
            "172.25.208.1",
            &["fe80::1"],
        )];
        assert!(choose(&list, None).is_none());
    }

    #[cfg(windows)]
    #[test]
    fn lists_real_adapters() {
        let list = adapters().unwrap();
        assert!(!list.is_empty());
        assert!(list.iter().all(|a| !a.name.is_empty()));
    }
}
