//! The networks this PC is connected to, as Windows rates them. On a network Windows calls
//! public, such as a café's Wi-Fi, its firewall is strictest, and mkc announces itself nowhere
//! there: its name, OS and key would tell strangers who is around.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr};

use anyhow::{Context, Result};
use windows::Win32::NetworkManagement::IpHelper::{
    GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST, GetAdaptersAddresses,
    IP_ADAPTER_ADDRESSES_LH,
};
use windows::Win32::Networking::NetworkListManager::{
    INetworkListManager, NLM_NETWORK_CATEGORY_DOMAIN_AUTHENTICATED, NLM_NETWORK_CATEGORY_PRIVATE,
    NetworkListManager,
};
use windows::Win32::Networking::WinSock::{AF_INET, AF_UNSPEC, SOCKADDR_IN};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};

const ERROR_BUFFER_OVERFLOW: u32 = 111;

/// How Windows rates a network.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Category {
    /// Strangers may be on it; the firewall lets in only what the user allowed for public
    /// networks.
    Public,
    /// A home or work network the user said they trust.
    Private,
    /// A network of a domain this PC belongs to.
    Domain,
}

impl Category {
    pub fn name(self) -> &'static str {
        match self {
            Self::Public => "public",
            Self::Private => "private",
            Self::Domain => "domain",
        }
    }
}

/// A network this PC is connected to.
#[derive(Debug, Clone)]
pub struct Network {
    /// The name Windows shows for it, such as a Wi-Fi network's.
    pub name: String,
    pub category: Category,
    /// This PC's IPv4 addresses on it.
    pub addresses: Vec<IpAddr>,
}

/// The networks this PC is connected to. Blocks briefly; run it off the async threads.
pub fn connected() -> Result<Vec<Network>> {
    // SAFETY: initialises COM for this thread, undone below when it succeeded.
    let initialised = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok();
    let result = list();
    if initialised {
        // SAFETY: pairs the successful initialisation above, after every COM object is gone.
        unsafe { CoUninitialize() };
    }
    result
}

fn list() -> Result<Vec<Network>> {
    let addresses = adapter_addresses()?;
    // SAFETY: COM is initialised on this thread; the class is Windows' own.
    let manager: INetworkListManager =
        unsafe { CoCreateInstance(&NetworkListManager, None, CLSCTX_ALL) }
            .context("asking Windows about its networks")?;
    // SAFETY: the manager is a live COM object.
    let connections =
        unsafe { manager.GetNetworkConnections() }.context("listing the network connections")?;
    let mut networks: Vec<Network> = Vec::new();
    loop {
        let mut item = [None];
        let mut fetched = 0u32;
        // SAFETY: the slice has room for the one item asked for; `fetched` is written.
        if unsafe { connections.Next(&mut item, Some(&raw mut fetched)) }.is_err() || fetched == 0 {
            break;
        }
        let Some(connection) = item[0].take() else {
            break;
        };
        // SAFETY: the connection is a live COM object.
        let (Ok(adapter), Ok(network)) = (unsafe { connection.GetAdapterId() }, unsafe {
            connection.GetNetwork()
        }) else {
            continue;
        };
        // SAFETY: the network is a live COM object.
        let category = match unsafe { network.GetCategory() } {
            Ok(NLM_NETWORK_CATEGORY_PRIVATE) => Category::Private,
            Ok(NLM_NETWORK_CATEGORY_DOMAIN_AUTHENTICATED) => Category::Domain,
            _ => Category::Public,
        };
        // SAFETY: as above.
        let name = unsafe { network.GetName() }
            .map(|name| name.to_string())
            .unwrap_or_default();
        let key = format!("{adapter:?}").to_ascii_lowercase();
        let found = addresses.get(&key).cloned().unwrap_or_default();
        match networks
            .iter_mut()
            .find(|known| known.name == name && known.category == category)
        {
            Some(known) => known.addresses.extend(found),
            None => networks.push(Network {
                name,
                category,
                addresses: found,
            }),
        }
    }
    Ok(networks)
}

/// Each network adapter's IPv4 addresses, by its GUID in lower case without braces.
fn adapter_addresses() -> Result<HashMap<String, Vec<IpAddr>>> {
    let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
    let mut size = 16 * 1024u32;
    let mut buffer: Vec<u64>;
    loop {
        // u64s keep the adapter records aligned.
        buffer = vec![0u64; (size as usize).div_ceil(8)];
        // SAFETY: the buffer holds `size` bytes, which the call is told; it writes the size
        // needed when that is too few.
        let code = unsafe {
            GetAdaptersAddresses(
                u32::from(AF_UNSPEC.0),
                flags,
                None,
                Some(buffer.as_mut_ptr().cast()),
                &raw mut size,
            )
        };
        match code {
            0 => break,
            ERROR_BUFFER_OVERFLOW => {}
            code => anyhow::bail!("listing the network adapters failed with error {code}"),
        }
    }
    let mut by_adapter = HashMap::new();
    let mut adapter = buffer.as_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
    while !adapter.is_null() {
        // SAFETY: GetAdaptersAddresses wrote a linked list of records into the buffer, which
        // lives until the end of this function; each `Next` is null or the next record.
        let record = unsafe { &*adapter };
        // SAFETY: the adapter's name is a NUL-terminated string in the buffer.
        let name = unsafe { record.AdapterName.to_string() }.unwrap_or_default();
        let key = name
            .trim_matches(|c| c == '{' || c == '}')
            .to_ascii_lowercase();
        let mut addresses = Vec::new();
        let mut unicast = record.FirstUnicastAddress;
        while !unicast.is_null() {
            // SAFETY: as above, for the address list.
            let entry = unsafe { &*unicast };
            let socket = entry.Address.lpSockaddr;
            // SAFETY: a non-null socket address in the buffer, whose family says its type.
            if !socket.is_null() && unsafe { (*socket).sa_family } == AF_INET {
                // SAFETY: an AF_INET address is a SOCKADDR_IN.
                let ipv4 = unsafe { *socket.cast::<SOCKADDR_IN>() };
                // SAFETY: every view of the union is a plain 32-bit address.
                let raw = unsafe { ipv4.sin_addr.S_un.S_addr };
                addresses.push(IpAddr::V4(Ipv4Addr::from(u32::from_be(raw))));
            }
            unicast = entry.Next;
        }
        by_adapter.insert(key, addresses);
        adapter = record.Next;
    }
    Ok(by_adapter)
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_networks_can_be_listed() {
        // CI's runners have a network; what matters is that listing works, not what it finds.
        let networks = super::connected().unwrap();
        for network in &networks {
            assert!(
                !network.name.is_empty() || !network.addresses.is_empty(),
                "{network:?}"
            );
        }
    }
}
