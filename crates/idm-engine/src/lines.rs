//! The ways out to the internet this PC has at the same time.
//!
//! A laptop on the office cable with its Wi-Fi still on, or on Wi-Fi with a
//! phone plugged in, has two lines and uses one: Windows picks the best and
//! sends everything there. A download can be made of both.
//!
//! Never round a VPN. Somebody who turned one on wants what they do to go
//! through it, and the lines underneath are exactly what it is hiding. So when
//! Windows sends its traffic anywhere but down a real network card, there are
//! no other lines to speak of.

use std::net::{IpAddr, Ipv4Addr};

/// One network card, as far as this goes.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Card {
    index: u32,
    name: String,
    address: Option<Ipv4Addr>,
    /// Something to plug in or an aerial, not a program behaving like one.
    real: bool,
    connected: bool,
    /// It leads to a router. Without that it is a network, not a way out.
    leads_out: bool,
}

/// What there is to download over.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct Lines {
    /// What Windows calls each, the one it uses itself first.
    pub names: Vec<String>,
    /// The addresses of all but that first one.
    #[serde(skip)]
    pub others: Vec<IpAddr>,
    /// Everything goes through a VPN, or something else that is not a card.
    pub covered: bool,
}

/// `usual` is the one Windows sends things down when nobody says otherwise.
fn choose(cards: &[Card], usual: Option<u32>) -> Lines {
    let Some(first) = cards.iter().find(|card| Some(card.index) == usual) else {
        return Lines { covered: usual.is_some(), ..Lines::default() };
    };
    if !first.real {
        return Lines { covered: true, ..Lines::default() };
    }
    let mut lines = Lines { names: vec![first.name.clone()], ..Lines::default() };
    for card in cards {
        if card.index != first.index
            && card.real
            && card.connected
            && card.leads_out
            && let Some(address) = card.address
        {
            lines.names.push(card.name.clone());
            lines.others.push(address.into());
        }
    }
    lines
}

/// What there is right now. Asked for each download, since a cable is pulled
/// out and a phone plugged in without anybody telling this program.
pub fn now() -> Lines {
    #[cfg(windows)]
    {
        choose(&windows::cards(), windows::usual())
    }
    #[cfg(not(windows))]
    Lines::default()
}

#[cfg(windows)]
mod windows {
    use std::net::Ipv4Addr;

    use windows::Win32::Foundation::{ERROR_BUFFER_OVERFLOW, NO_ERROR};
    use windows::Win32::NetworkManagement::IpHelper::{
        GAA_FLAG_INCLUDE_GATEWAYS, GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER,
        GAA_FLAG_SKIP_MULTICAST, GetAdaptersAddresses, GetBestInterface, GetIfEntry2,
        IP_ADAPTER_ADDRESSES_LH, MIB_IF_ROW2,
    };
    use windows::Win32::NetworkManagement::Ndis::IfOperStatusUp;
    use windows::Win32::Networking::WinSock::{AF_INET, SOCKADDR_IN, SOCKET_ADDRESS};

    use super::Card;

    /// The one that leads to the internet at large.
    pub fn usual() -> Option<u32> {
        // Any public address does; nothing is sent to it.
        let somewhere = u32::from_ne_bytes([1, 1, 1, 1]);
        let mut index = 0;
        // SAFETY: `index` outlives the call.
        let outcome = unsafe { GetBestInterface(somewhere, &mut index) };
        (outcome == NO_ERROR.0).then_some(index)
    }

    pub fn cards() -> Vec<Card> {
        let flags = GAA_FLAG_INCLUDE_GATEWAYS
            | GAA_FLAG_SKIP_ANYCAST
            | GAA_FLAG_SKIP_MULTICAST
            | GAA_FLAG_SKIP_DNS_SERVER;
        let mut size = 16 * 1024u32;
        // A card can appear between being told the size and asking again.
        for _ in 0..4 {
            // Of u64, because what is written there has pointers in it.
            let mut room = vec![0u64; (size as usize).div_ceil(8)];
            let first = room.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
            // SAFETY: `room` is `size` bytes long, aligned, and outlives `first`.
            let outcome = unsafe {
                GetAdaptersAddresses(AF_INET.0 as u32, flags, None, Some(first), &mut size)
            };
            if outcome == ERROR_BUFFER_OVERFLOW.0 {
                continue;
            }
            if outcome != NO_ERROR.0 {
                return Vec::new();
            }
            let mut cards = Vec::new();
            let mut next = first.cast_const();
            // SAFETY: a list Windows has just written into `room`, whose links
            // point into it and end with a null.
            while let Some(card) = unsafe { next.as_ref() } {
                cards.push(unsafe { read(card) });
                next = card.Next;
            }
            return cards;
        }
        Vec::new()
    }

    /// # Safety
    /// `card` has to be one Windows filled in, with what it points to.
    unsafe fn read(card: &IP_ADAPTER_ADDRESSES_LH) -> Card {
        let index = unsafe { card.Anonymous1.Anonymous.IfIndex };
        let addresses = unsafe { card.FirstUnicastAddress.as_ref() };
        let router = unsafe { card.FirstGatewayAddress.as_ref() };
        Card {
            index,
            name: unsafe { card.FriendlyName.to_string() }.unwrap_or_default(),
            address: addresses.and_then(|one| unsafe { ipv4(&one.Address) }),
            real: is_real(index),
            connected: card.OperStatus == IfOperStatusUp,
            leads_out: router.is_some(),
        }
    }

    /// # Safety
    /// What `address` points to has to be there.
    unsafe fn ipv4(address: &SOCKET_ADDRESS) -> Option<Ipv4Addr> {
        let whose = unsafe { address.lpSockaddr.as_ref() }?;
        if whose.sa_family != AF_INET {
            return None;
        }
        let whole = unsafe { &*address.lpSockaddr.cast::<SOCKADDR_IN>() };
        Some(Ipv4Addr::from(unsafe { whole.sin_addr.S_un.S_addr }.to_ne_bytes()))
    }

    /// Whether there is a socket or an aerial to it. What kind it says it is
    /// does not tell: several VPNs say they are a network cable.
    fn is_real(index: u32) -> bool {
        const HARDWARE: u8 = 1;
        const HAS_A_CONNECTOR: u8 = 1 << 2;
        let mut row = MIB_IF_ROW2 { InterfaceIndex: index, ..Default::default() };
        // SAFETY: `row` names the card and outlives the call.
        if unsafe { GetIfEntry2(&mut row) } != NO_ERROR {
            return false;
        }
        let what = row.InterfaceAndOperStatusFlags._bitfield;
        what & HARDWARE != 0 && what & HAS_A_CONNECTOR != 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn card(index: u32, name: &str) -> Card {
        Card {
            index,
            name: name.into(),
            address: Some(Ipv4Addr::new(192, 0, 2, index as u8)),
            real: true,
            connected: true,
            leads_out: true,
        }
    }

    #[test]
    fn a_second_line_is_used_beside_the_usual_one() {
        let lines = choose(&[card(1, "Wi-Fi"), card(2, "Ethernet")], Some(2));
        assert_eq!(lines.names, ["Ethernet", "Wi-Fi"]);
        assert_eq!(lines.others, [IpAddr::from([192, 0, 2, 1])]);
        assert!(!lines.covered);
    }

    #[test]
    fn a_vpn_is_never_gone_round() {
        let vpn = Card { real: false, ..card(9, "VPN") };
        let lines = choose(&[card(1, "Wi-Fi"), card(2, "Ethernet"), vpn], Some(9));
        assert_eq!(lines, Lines { covered: true, ..Lines::default() });
        // Nor one that is not in the list at all.
        assert!(choose(&[card(1, "Wi-Fi")], Some(7)).covered);
    }

    #[test]
    fn what_does_not_lead_to_the_internet_is_not_a_line() {
        let cards = [
            card(1, "Wi-Fi"),
            Card { connected: false, ..card(2, "Ethernet") },
            Card { leads_out: false, ..card(3, "Printer") },
            Card { real: false, ..card(4, "Virtual") },
            Card { address: None, ..card(5, "Waking up") },
        ];
        let lines = choose(&cards, Some(1));
        assert_eq!(lines.names, ["Wi-Fi"]);
        assert!(lines.others.is_empty());
        assert_eq!(choose(&cards, None), Lines::default(), "nothing is connected");
    }

    #[test]
    fn asking_windows_works() {
        let lines = now();
        assert_eq!(lines.others.len(), lines.names.len().saturating_sub(1), "{lines:?}");
    }
}
