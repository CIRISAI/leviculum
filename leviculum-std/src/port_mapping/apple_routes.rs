//! +ciris (leviculum#125): the IPv4 default gateway from the route table of
//! an Apple system. An app on an iPhone may not start `route`, and a Mac need
//! not: `sysctl` hands out the same table.
//!
//! The parser takes bytes, so it is tested everywhere. Only the thin reader
//! around it needs the system.
#![cfg_attr(not(target_vendor = "apple"), allow(dead_code))]

use std::net::Ipv4Addr;

/// The size of `struct rt_msghdr` (`<net/route.h>`), and where the two fields
/// read here are in it.
const HEADER: usize = 92;
const FLAGS_AT: usize = 8;
const ADDRS_AT: usize = 12;

const RTF_UP: u32 = 0x1;
const RTF_GATEWAY: u32 = 0x2;
/// The route holds for one interface only. The default route of an interface
/// that is not the way out has it: cellular while Wi-Fi is up, or Wi-Fi under
/// a VPN.
const RTF_IFSCOPE: u32 = 0x0100_0000;

const RTA_DST: u32 = 0x1;
const RTA_GATEWAY: u32 = 0x2;
const RTA_NETMASK: u32 = 0x4;

const AF_INET: u8 = 2;

/// The numbers above are this system's. `libc` has them for macOS alone; iOS
/// has the same kernel, and so the same `<net/route.h>`.
#[cfg(target_os = "macos")]
const _: () = {
    use std::mem::{offset_of, size_of};
    assert!(size_of::<libc::rt_msghdr>() == HEADER);
    assert!(offset_of!(libc::rt_msghdr, rtm_flags) == FLAGS_AT);
    assert!(offset_of!(libc::rt_msghdr, rtm_addrs) == ADDRS_AT);
    assert!(libc::RTF_UP as u32 == RTF_UP);
    assert!(libc::RTF_GATEWAY as u32 == RTF_GATEWAY);
    assert!(libc::RTA_DST as u32 == RTA_DST);
    assert!(libc::RTA_GATEWAY as u32 == RTA_GATEWAY);
    assert!(libc::RTA_NETMASK as u32 == RTA_NETMASK);
    assert!(libc::AF_INET as u8 == AF_INET);
};

/// The gateway `route -n get default` names, without the command.
#[cfg(target_vendor = "apple")]
pub(crate) fn default_gateway_v4() -> Option<Ipv4Addr> {
    let mut name = [
        libc::CTL_NET,
        libc::PF_ROUTE,
        0,
        libc::AF_INET,
        libc::NET_RT_FLAGS,
        RTF_GATEWAY as libc::c_int,
    ];
    let mut read = |table: *mut libc::c_void, len: &mut usize| {
        // SAFETY: `name` is the six integers this sysctl takes, and nothing
        // is set. The kernel writes no more than `*len` bytes to `table`,
        // which has that many, or is null where only the size is asked for,
        // and leaves in `*len` how many they are.
        let code = unsafe {
            libc::sysctl(
                name.as_mut_ptr(),
                name.len() as libc::c_uint,
                table,
                len,
                std::ptr::null_mut(),
                0,
            )
        };
        code == 0
    };
    // The table may grow between the two calls: then ask for the size again.
    for _ in 0..3 {
        let mut len = 0;
        if !read(std::ptr::null_mut(), &mut len) || len == 0 {
            return None;
        }
        let mut table = vec![0u8; len];
        if read(table.as_mut_ptr().cast(), &mut len) {
            table.truncate(len);
            return default_gateway_in(&table);
        }
    }
    None
}

/// The default route's gateway in what `sysctl` returned: one message for
/// each route, a header and the socket addresses `rtm_addrs` names, in the
/// order of its bits.
///
/// Every length in it is checked against the bytes there are. One that is
/// wrong ends the walk, since nothing then says where the next message is.
pub(crate) fn default_gateway_in(mut table: &[u8]) -> Option<Ipv4Addr> {
    while let Some(len) = table.first_chunk() {
        let len = usize::from(u16::from_ne_bytes(*len));
        if len < HEADER {
            return None;
        }
        let (message, rest) = table.split_at_checked(len)?;
        if let Some(gateway) = gateway_of_default_route(message) {
            return Some(gateway);
        }
        table = rest;
    }
    None
}

fn gateway_of_default_route(message: &[u8]) -> Option<Ipv4Addr> {
    let (header, mut addrs) = message.split_at_checked(HEADER)?;
    let word = |at: usize| Some(u32::from_ne_bytes(*header.get(at..)?.first_chunk()?));
    let (flags, present) = (word(FLAGS_AT)?, word(ADDRS_AT)?);
    if flags & (RTF_UP | RTF_GATEWAY | RTF_IFSCOPE) != RTF_UP | RTF_GATEWAY
        || present & (RTA_DST | RTA_GATEWAY) != RTA_DST | RTA_GATEWAY
    {
        return None;
    }
    // A socket address has its length in the first byte and is padded to a
    // multiple of four. The kernel cuts zeros off the end, down to a length of
    // 0 for the mask of the default route, which still takes four bytes.
    let mut next = || {
        let len = usize::from(*addrs.first()?);
        let addr = addrs.get(..len)?;
        addrs = addrs.get(len.max(1).next_multiple_of(4)..)?;
        Some(addr)
    };
    let destination = next()?;
    let gateway = next()?;
    let mask = if present & RTA_NETMASK != 0 {
        next()?
    } else {
        &[]
    };
    // The bytes before the address say nothing: in a mask they are filler.
    let is_zero = |addr: &[u8]| addr.iter().skip(4).take(4).all(|b| *b == 0);
    match gateway {
        [_, AF_INET, _, _, a, b, c, d, ..] if is_zero(destination) && is_zero(mask) => {
            Some(Ipv4Addr::new(*a, *b, *c, *d)).filter(|ip| !ip.is_unspecified())
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One message as the kernel writes it (`RTM_GET`, version 5).
    fn route(flags: u32, present: u32, addrs: &[&[u8]]) -> Vec<u8> {
        let mut m = vec![0u8; HEADER];
        for addr in addrs {
            m.extend_from_slice(addr);
        }
        let len = u16::try_from(m.len()).unwrap();
        m[..2].copy_from_slice(&len.to_ne_bytes());
        m[2..4].copy_from_slice(&[5, 4]);
        m[FLAGS_AT..][..4].copy_from_slice(&flags.to_ne_bytes());
        m[ADDRS_AT..][..4].copy_from_slice(&present.to_ne_bytes());
        m
    }

    fn inet(ip: [u8; 4]) -> Vec<u8> {
        let mut sa = vec![16, AF_INET, 0, 0];
        sa.extend_from_slice(&ip);
        sa.resize(16, 0);
        sa
    }

    const DST_GW_MASK: u32 = RTA_DST | RTA_GATEWAY | RTA_NETMASK;
    /// `UGSc`, as netstat writes it: up, gateway, static, cloning.
    const UP_GATEWAY: u32 = 0x1_0803;
    /// The mask of a default route, as in [`MAC_MESSAGE`].
    const NO_MASK: &[u8] = &[0, AF_INET, 0, 0];

    fn default_via(flags: u32, gateway: [u8; 4]) -> Vec<u8> {
        route(
            flags,
            DST_GW_MASK,
            &[&inet([0; 4]), &inet(gateway), NO_MASK],
        )
    }

    // The addresses of the next three were read from real Macs: they are
    // vectors of golang.org/x/net v0.65.0, route/address_darwin_test.go.

    /// 192.168.86.0/24, on the link of interface 4: the gateway is a link
    /// address, 20 bytes long, and the mask is cut to seven bytes, the first
    /// three of them filler.
    fn mac_lan() -> Vec<u8> {
        let gateway = [
            0x14, 0x12, 0x4, 0x0, 0x6, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0,
            0x0, 0x0, 0x0,
        ];
        let mask = [0x7, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x0];
        route(
            UP_GATEWAY,
            DST_GW_MASK,
            &[&inet([192, 168, 86, 0]), &gateway, &mask],
        )
    }

    /// 100.113.0.0/16, over the VPN interface utun4319.
    fn mac_vpn() -> Vec<u8> {
        let gateway = [
            0x14, 0x12, 0x21, 0x00, 0x01, 0x08, 0x00, 0x00, 0x75, 0x74, 0x75, 0x6e, 0x34, 0x33,
            0x31, 0x39, 0x00, 0x00, 0x00, 0x00,
        ];
        let mask = [0x06, 0x02, 0x00, 0x00, 0xff, 0xff, 0x00, 0x00];
        route(
            UP_GATEWAY,
            DST_GW_MASK,
            &[&inet([100, 113, 0, 0]), &gateway, &mask],
        )
    }

    /// A whole message, header included (golang/go#70528): the default route
    /// of one interface, for all its flags say without a gateway. Its mask has
    /// length 0 and takes four bytes.
    #[rustfmt::skip]
    const MAC_MESSAGE: [u8; 132] = [
        0x84, 0x00, 0x05, 0x04, 0x01, 0x00, 0x00, 0x00, 0x03, 0x08, 0x00, 0x01,
        0x15, 0x00, 0x00, 0x00, 0x1b, 0x01, 0x00, 0x00, 0xf5, 0x5a, 0x00, 0x00,
        0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x02, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x02, 0x00, 0x00, 0x14, 0x12, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    ];

    /// A Mac on Wi-Fi with a VPN up beside it, the default route last.
    fn table() -> Vec<u8> {
        [
            MAC_MESSAGE.to_vec(),
            // The way out of another interface: not the system's.
            default_via(UP_GATEWAY | RTF_IFSCOPE, [10, 0, 0, 1]),
            mac_lan(),
            mac_vpn(),
            // 0.0.0.0/1, the half of the internet a VPN takes.
            route(
                UP_GATEWAY,
                DST_GW_MASK,
                &[
                    &inet([0; 4]),
                    &inet([10, 8, 0, 1]),
                    &[5, 0, 0, 0, 0x80, 0, 0, 0],
                ],
            ),
            // One host through a router, as a VPN keeps its own server
            // reachable: it has no mask at all.
            route(
                UP_GATEWAY,
                RTA_DST | RTA_GATEWAY,
                &[&inet([203, 0, 113, 9]), &inet([10, 0, 0, 3])],
            ),
            // Not up.
            default_via(UP_GATEWAY & !RTF_UP, [10, 0, 0, 2]),
            default_via(UP_GATEWAY, [192, 168, 86, 1]),
        ]
        .concat()
    }

    const GATEWAY: Option<Ipv4Addr> = Some(Ipv4Addr::new(192, 168, 86, 1));

    #[test]
    fn the_default_route_is_found_among_the_others() {
        assert_eq!(default_gateway_in(&table()), GATEWAY);
        // Whatever comes after it.
        let more = [table(), mac_lan(), vec![0xff; 7]].concat();
        assert_eq!(default_gateway_in(&more), GATEWAY);
    }

    #[test]
    fn a_destination_of_length_0_is_the_default_too() {
        let gateway = inet([192, 168, 86, 1]);
        for (present, addrs) in [
            (DST_GW_MASK, vec![NO_MASK, &gateway, NO_MASK]),
            (RTA_DST | RTA_GATEWAY, vec![NO_MASK, &gateway]),
        ] {
            let m = route(UP_GATEWAY, present, &addrs);
            assert_eq!(default_gateway_in(&m), GATEWAY);
        }
    }

    #[test]
    fn where_no_default_route_has_a_router_there_is_none() {
        let without = &table()[..table().len() - 128];
        assert_eq!(default_gateway_in(without), None);
        assert_eq!(default_gateway_in(&[]), None);
        let on_the_link = route(
            UP_GATEWAY,
            DST_GW_MASK,
            &[&inet([0; 4]), &mac_vpn()[HEADER + 16..][..20], NO_MASK],
        );
        assert_eq!(default_gateway_in(&on_the_link), None);
        assert_eq!(default_gateway_in(&default_via(UP_GATEWAY, [0; 4])), None);
    }

    /// Cut off anywhere, the table gives no answer from a message that is not
    /// all there.
    #[test]
    fn a_table_cut_off_anywhere_gives_no_wrong_answer() {
        let table = table();
        for end in 0..table.len() {
            assert_eq!(default_gateway_in(&table[..end]), None, "cut at {end}");
        }
        // The same with the message itself saying that it is that short.
        let message = default_via(UP_GATEWAY, [192, 168, 86, 1]);
        for end in 0..message.len() {
            let mut cut = message[..end].to_vec();
            if end >= 2 {
                cut[..2].copy_from_slice(&(end as u16).to_ne_bytes());
            }
            assert_eq!(default_gateway_in(&cut), None, "said to be {end} long");
        }
    }

    /// Lengths that lie: no panic, no read past the end, no endless walk. With
    /// every byte of the table set to every value, then with noise.
    #[test]
    fn no_table_makes_it_panic_or_hang() {
        let good = table();
        for at in 0..good.len() {
            let mut bad = good.clone();
            for value in 0..=u8::MAX {
                bad[at] = value;
                let _ = default_gateway_in(&bad);
            }
        }
        let mut seed = 0x2545_f491_4f6c_dd1d_u64;
        let mut noise = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed as u8
        };
        for round in 0..50_000 {
            let mut bad: Vec<u8> = (0..round % 300).map(|_| noise()).collect();
            // A length that holds and flags that pass, so the noise is read
            // as addresses.
            if bad.len() >= HEADER {
                let len = bad.len() as u16;
                bad[..2].copy_from_slice(&len.to_ne_bytes());
                bad[FLAGS_AT..][..4].copy_from_slice(&UP_GATEWAY.to_ne_bytes());
                bad[ADDRS_AT..][..4].copy_from_slice(&u32::MAX.to_ne_bytes());
            }
            let _ = default_gateway_in(&bad);
        }
    }

    /// On a Mac: the same answer as the command it stands in for.
    #[cfg(target_os = "macos")]
    #[test]
    fn it_says_what_the_route_command_says() {
        let out = std::process::Command::new("route")
            .args(["-n", "get", "default"])
            .output()
            .expect("route runs");
        let told = super::super::netinfo::parse_route_get(&String::from_utf8_lossy(&out.stdout));
        assert_eq!(default_gateway_v4(), told);
    }
}
