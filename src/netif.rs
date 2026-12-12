//! Which network adapter the Matter bridge uses, and what it tells rs-matter about it.
//! Written for Windows first; on Linux (the hub) the same choice is made from `/sys` and
//! `/proc`.
//!
//! rs-matter's own Windows fallback (`GenericNetifs`, built on `if-addrs`) reports no MAC
//! address, does not see link-local IPv6 addresses, and would take any adapter, including
//! the virtual ones of WSL, Hyper-V or a VPN. This module asks Windows directly and picks the
//! adapter that is on the home LAN.

use std::net::{Ipv4Addr, Ipv6Addr};

use rs_matter::dm::clusters::gen_diag::{InterfaceTypeEnum, NetifDiag, NetifInfo};
use rs_matter::dm::networks::NetChangeNotif;
use rs_matter::error::Error;

/// What to do when the adapter has no IPv6 address.
#[cfg(windows)]
pub const IPV6_HINT: &str = "Enable \"Internet Protocol Version 6 (TCP/IPv6)\" on this adapter";
#[cfg(not(windows))]
pub const IPV6_HINT: &str = "The kernel needs IPv6 (on the hub: the ipv6 module, SPEC.md phase 2)";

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
        self.ipv4.iter().any(|a| {
            !a.is_loopback()
                && !a.is_link_local()
                && !a.is_unspecified()
                && !a.is_multicast()
                && !a.is_broadcast()
        })
    }

    pub fn has_ipv6(&self) -> bool {
        self.ipv6.iter().any(|a| {
            !a.is_loopback()
                && !a.is_unspecified()
                && !a.is_multicast()
                && a.to_ipv4_mapped().is_none()
        })
    }

    /// A physical Ethernet or Wi-Fi adapter that is connected to a network with a router.
    fn is_lan(&self) -> bool {
        self.up
            && matches!(self.if_type, IF_TYPE_ETHERNET | IF_TYPE_WIFI)
            && self.has_gateway
            && self.has_lan_ipv4()
    }
}

/// Honor an explicit interface. Prefer a LAN with both IPv4 and usable IPv6,
/// then Ethernet. Keep an IPv4-only candidate for diagnostics during IPv6 startup.
pub fn choose<'a>(adapters: &'a [Adapter], wanted: Option<&str>) -> Option<&'a Adapter> {
    if let Some(name) = wanted {
        return adapters.iter().find(|a| a.name.eq_ignore_ascii_case(name));
    }
    adapters
        .iter()
        .filter(|a| a.is_lan())
        .min_by_key(|a| (!a.has_ipv6(), a.if_type != IF_TYPE_ETHERNET))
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
                "network adapter \"{}\" has no IPv6 address: Matter needs IPv6. {}; until \
                 then the bridge cannot be found",
                adapter.name, IPV6_HINT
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

/// Lists the network interfaces of a Linux system (the hub), from `/sys/class/net`,
/// `/proc/net` and `getifaddrs`.
#[cfg(target_os = "linux")]
pub fn adapters() -> std::io::Result<Vec<Adapter>> {
    use std::fs::read_to_string;

    // Without the IPv6 kernel module this file does not exist: then there is no IPv6.
    let ipv6 = parse_if_inet6(&read_to_string("/proc/net/if_inet6").unwrap_or_default());
    let gateways = parse_default_routes(&read_to_string("/proc/net/route").unwrap_or_default());
    let ipv4 = linux::ipv4_addresses()?;

    let mut out = Vec::new();
    for entry in std::fs::read_dir("/sys/class/net")? {
        let dir = entry?.path();
        let Some(name) = dir.file_name().and_then(|n| n.to_str()).map(str::to_string) else {
            continue;
        };
        let field = |file: &str| read_to_string(dir.join(file)).unwrap_or_default();
        // ARPHRD_ETHER is 1; Wi-Fi interfaces have it too and are told apart by a
        // `wireless` or `phy80211` entry.
        let if_type = match field("type").trim() {
            "1" if dir.join("wireless").exists() || dir.join("phy80211").exists() => IF_TYPE_WIFI,
            "1" => IF_TYPE_ETHERNET,
            _ => 0,
        };
        // Administratively up (IFF_UP) and the link has a carrier. The `flags` file never
        // shows IFF_RUNNING, and `carrier` cannot be read while the interface is down.
        let flags = u32::from_str_radix(field("flags").trim().trim_start_matches("0x"), 16);
        let up = flags.is_ok_and(|f| f & 0x1 != 0) && field("carrier").trim() == "1";
        out.push(Adapter {
            description: name.clone(),
            index: field("ifindex").trim().parse().unwrap_or(0),
            mac: parse_mac(field("address").trim()).unwrap_or_default(),
            if_type,
            up,
            has_gateway: gateways.contains(&name),
            ipv4: ipv4
                .iter()
                .filter(|(n, _)| *n == name)
                .map(|(_, a)| *a)
                .collect(),
            ipv6: ipv6
                .iter()
                .filter(|(n, _)| *n == name)
                .map(|(_, a)| *a)
                .collect(),
            name,
        });
    }
    out.sort_by_key(|a| a.index);
    Ok(out)
}

#[cfg(not(any(windows, target_os = "linux")))]
pub fn adapters() -> std::io::Result<Vec<Adapter>> {
    Err(std::io::Error::other(
        "adapter listing is only implemented for Windows and Linux",
    ))
}

/// `/proc/net/if_inet6`: one address per line as 32 hex digits, then interface index,
/// prefix length, scope, flags (hex) and interface name. Addresses that are not usable yet
/// (tentative) or never (duplicate) are left out.
#[cfg_attr(not(any(test, target_os = "linux")), allow(dead_code))]
fn parse_if_inet6(text: &str) -> Vec<(String, Ipv6Addr)> {
    const IFA_F_DADFAILED: u32 = 0x08;
    const IFA_F_TENTATIVE: u32 = 0x40;
    text.lines()
        .filter_map(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            let [addr, _index, _prefix, _scope, flags, name] = fields.as_slice() else {
                return None;
            };
            let flags = u32::from_str_radix(flags, 16).ok()?;
            if addr.len() != 32 || flags & (IFA_F_DADFAILED | IFA_F_TENTATIVE) != 0 {
                return None;
            }
            let addr = u128::from_str_radix(addr, 16).ok()?;
            Some((name.to_string(), Ipv6Addr::from(addr)))
        })
        .collect()
}

/// `/proc/net/route`: the names of the interfaces that have a default route through a
/// router.
#[cfg_attr(not(any(test, target_os = "linux")), allow(dead_code))]
fn parse_default_routes(text: &str) -> Vec<String> {
    const RTF_GATEWAY: u32 = 0x2;
    text.lines()
        .skip(1)
        .filter_map(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            let (name, destination, flags) = (fields.first()?, fields.get(1)?, fields.get(3)?);
            let flags = u32::from_str_radix(flags, 16).ok()?;
            (*destination == "00000000" && flags & RTF_GATEWAY != 0).then(|| name.to_string())
        })
        .collect()
}

/// `aa:bb:cc:dd:ee:ff`.
#[cfg_attr(not(any(test, target_os = "linux")), allow(dead_code))]
fn parse_mac(text: &str) -> Option<[u8; 6]> {
    let mut mac = [0u8; 6];
    let mut parts = text.split(':');
    for byte in mac.iter_mut() {
        *byte = u8::from_str_radix(parts.next()?, 16).ok()?;
    }
    parts.next().is_none().then_some(mac)
}

#[cfg(target_os = "linux")]
mod linux {
    use std::ffi::CStr;
    use std::net::Ipv4Addr;

    /// The IPv4 address of every interface, by interface name. Linux has no file that lists
    /// them plainly, so this asks `getifaddrs`.
    pub fn ipv4_addresses() -> std::io::Result<Vec<(String, Ipv4Addr)>> {
        let mut out = Vec::new();
        let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
        // SAFETY: `getifaddrs` fills `list` with a linked list that stays valid until
        // `freeifaddrs`; every pointer is checked for null before it is read, and an
        // address is read as `sockaddr_in` only when its family says it is one.
        unsafe {
            if libc::getifaddrs(&mut list) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            let mut cursor = list;
            while !cursor.is_null() {
                let entry = &*cursor;
                if !entry.ifa_addr.is_null()
                    && !entry.ifa_name.is_null()
                    && i32::from((*entry.ifa_addr).sa_family) == libc::AF_INET
                {
                    let addr = &*(entry.ifa_addr as *const libc::sockaddr_in);
                    let name = CStr::from_ptr(entry.ifa_name)
                        .to_string_lossy()
                        .into_owned();
                    out.push((name, Ipv4Addr::from(u32::from_be(addr.sin_addr.s_addr))));
                }
                cursor = entry.ifa_next;
            }
            libc::freeifaddrs(list);
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_linux_ipv6_addresses() {
        let text = "\
fe80000000000000021122fffe334455 03 40 20 80     ath0
20010db8000000000000000000000001 03 40 00 00     ath0
20010db8000000000000000000000002 03 40 00 40     ath0
20010db8000000000000000000000003 03 40 00 08     ath0
00000000000000000000000000000001 01 80 10 80       lo
garbage line
";
        assert_eq!(
            parse_if_inet6(text),
            [
                (
                    "ath0".to_string(),
                    "fe80::211:22ff:fe33:4455".parse().unwrap()
                ),
                ("ath0".to_string(), "2001:db8::1".parse().unwrap()),
                ("lo".to_string(), Ipv6Addr::LOCALHOST),
            ],
            "tentative and duplicate addresses are left out"
        );
        assert!(parse_if_inet6("").is_empty());
    }

    #[test]
    fn parses_linux_default_routes() {
        let text = "\
Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT
ath0\t00000000\t0100000A\t0003\t0\t0\t0\t00000000\t0\t0\t0
ath0\t0000000A\t00000000\t0001\t0\t0\t0\t00FFFFFF\t0\t0\t0
usb0\t00000000\t00000000\t0001\t0\t0\t0\t00000000\t0\t0\t0
";
        assert_eq!(parse_default_routes(text), ["ath0"]);
    }

    #[test]
    fn parses_mac_addresses() {
        assert_eq!(
            parse_mac("00:11:22:aa:BB:ff"),
            Some([0, 0x11, 0x22, 0xaa, 0xbb, 0xff])
        );
        assert_eq!(parse_mac("00:11:22:aa:bb"), None);
        assert_eq!(parse_mac("00:11:22:aa:bb:cc:dd"), None);
        assert_eq!(parse_mac(""), None);
    }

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
    fn ipv4_only_ethernet_does_not_hide_matter_ready_wifi() {
        let mut list = pc();
        list[2].ipv6.push("fe80::2".parse().unwrap());
        assert_eq!(choose(&list, None).unwrap().name, "MediaTek Wi-Fi 7");
        assert_eq!(
            choose(&list, Some("Ethernet 2")).unwrap().name,
            "Ethernet 2"
        );
        list[4].ipv6.push("fe80::4".parse().unwrap());
        assert_eq!(choose(&list, None).unwrap().name, "Ethernet 2");
    }

    #[test]
    fn invalid_addresses_do_not_make_a_lan_ready() {
        let a = adapter(
            "wifi",
            IF_TYPE_WIFI,
            true,
            true,
            "0.0.0.0",
            &["::", "::1", "::ffff:192.0.2.1", "ff02::1"],
        );
        assert!(!a.has_ipv6());
        assert!(!a.has_lan_ipv4());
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
