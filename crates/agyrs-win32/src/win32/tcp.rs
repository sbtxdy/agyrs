//! Native IPv4/IPv6 TCP listener enumeration and job/process port ownership verification
//! backed by `GetExtendedTcpTable`.

use std::collections::{HashMap, HashSet};
use std::io;
use std::mem::size_of;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use windows_sys::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, FALSE, NO_ERROR};
use windows_sys::Win32::NetworkManagement::IpHelper::{
    GetExtendedTcpTable, MIB_TCP6ROW_OWNER_PID, MIB_TCPROW_OWNER_PID, TCP_TABLE_OWNER_PID_LISTENER,
};
use windows_sys::Win32::Networking::WinSock::{AF_INET, AF_INET6};

use super::handle::win32_error;
use super::job::CommandJob;
use super::proc_info::{
    DirectMetadataResult, ProcessMetadata, query_process_metadata_direct, resolve_direct_metadata,
    snapshot_process_names,
};

const ERROR_NOT_SUPPORTED: u32 = 50;
const ERROR_NO_DATA: u32 = 232;
const MAX_TCP_TABLE_BYTES: u32 = 16 * 1024 * 1024;

/// A TCP listener bound on a specific port along with owning process metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TcpListenerInfo {
    pub pid: u32,
    pub protocol: String,
    pub address: String,
    pub port: u16,
    pub name: String,
    pub image_path: String,
    pub command_line: String,
}

/// Ownership determination for a loopback TCP port relative to a command job or root PID.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PortOwnerInfo {
    pub owner_pid: Option<u32>,
    pub owned_by_job: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LoopbackMatch {
    Exact,
    Wildcard,
    Other,
}

fn decode_win32_port(raw_port: u32) -> u16 {
    let bytes = raw_port.to_ne_bytes();
    u16::from_be_bytes([bytes[0], bytes[1]])
}

fn classify_v4(addr: Ipv4Addr) -> LoopbackMatch {
    if addr == Ipv4Addr::LOCALHOST {
        LoopbackMatch::Exact
    } else if addr == Ipv4Addr::UNSPECIFIED {
        LoopbackMatch::Wildcard
    } else {
        LoopbackMatch::Other
    }
}

fn classify_v6(addr: Ipv6Addr, mapped_v4: bool) -> LoopbackMatch {
    let expected_exact = if mapped_v4 {
        Ipv4Addr::LOCALHOST.to_ipv6_mapped()
    } else {
        Ipv6Addr::LOCALHOST
    };
    if addr == expected_exact {
        LoopbackMatch::Exact
    } else if addr == Ipv6Addr::UNSPECIFIED {
        LoopbackMatch::Wildcard
    } else {
        LoopbackMatch::Other
    }
}

fn fetch_tcp_table(family: u16) -> io::Result<Option<Vec<u32>>> {
    // Pre-allocate 8 KiB (2048 u32 words, ~300 IPv4 / ~140 IPv6 listener rows) so common hosts
    // complete in a single `GetExtendedTcpTable` syscall instead of size-probe + fetch.
    const INITIAL_TCP_TABLE_WORDS: usize = 2048;
    let mut buf = vec![0u32; INITIAL_TCP_TABLE_WORDS];
    let mut size = (buf.len() * size_of::<u32>()) as u32;
    // SAFETY: `buf` is 4-byte aligned and writable for `size` bytes.
    let mut err = unsafe {
        GetExtendedTcpTable(
            buf.as_mut_ptr().cast(),
            &mut size,
            FALSE,
            u32::from(family),
            TCP_TABLE_OWNER_PID_LISTENER,
            0,
        )
    };
    if err == NO_ERROR {
        return Ok((size > 0).then_some(buf));
    }
    if err == ERROR_NOT_SUPPORTED || err == ERROR_NO_DATA {
        return Ok(None);
    }

    for _ in 0..3 {
        if err != ERROR_INSUFFICIENT_BUFFER || !(4..=MAX_TCP_TABLE_BYTES).contains(&size) {
            break;
        }
        let words = (size as usize).div_ceil(size_of::<u32>());
        buf.resize(words, 0);
        let mut allocated = (buf.len() * size_of::<u32>()) as u32;
        // SAFETY: `buf` is 4-byte aligned and writable for `allocated` bytes.
        err = unsafe {
            GetExtendedTcpTable(
                buf.as_mut_ptr().cast(),
                &mut allocated,
                FALSE,
                u32::from(family),
                TCP_TABLE_OWNER_PID_LISTENER,
                0,
            )
        };
        if err == NO_ERROR {
            return Ok(Some(buf));
        }
        if err == ERROR_NOT_SUPPORTED || err == ERROR_NO_DATA {
            return Ok(None);
        }
        size = allocated;
    }

    Err(win32_error(err))
}

fn for_each_tcp_rows<Row>(family: u16, mut on_row: impl FnMut(&Row)) -> io::Result<()> {
    const {
        assert!(std::mem::align_of::<Row>() <= std::mem::align_of::<u32>() && size_of::<Row>() > 0);
    }
    let Some(buf) = fetch_tcp_table(family)? else {
        return Ok(());
    };
    let Some(&raw_count) = buf.first() else {
        return Ok(());
    };
    let allocated_bytes = buf.len() * size_of::<u32>();
    let count = raw_count as usize;
    if count > (allocated_bytes.saturating_sub(size_of::<u32>())) / size_of::<Row>() {
        let label = if family == AF_INET { "IPv4" } else { "IPv6" };
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{label} TCP listener table row count exceeded allocated buffer"),
        ));
    }
    let Some(tail) = buf.get(1..) else {
        return Ok(());
    };
    // SAFETY: `tail` (`buf[1..]`) is 4-byte aligned (checked at compile time against `align_of::<Row>()`)
    // and contains `count` contiguous `Row` entries within `allocated_bytes`.
    let rows = unsafe { std::slice::from_raw_parts(tail.as_ptr().cast::<Row>(), count) };
    for row in rows {
        on_row(row);
    }
    Ok(())
}

fn for_each_v4_listener(
    port: Option<u16>,
    mut on_match: impl FnMut(Ipv4Addr, u32, u16),
) -> io::Result<()> {
    for_each_tcp_rows::<MIB_TCPROW_OWNER_PID>(AF_INET, |row| {
        let local = decode_win32_port(row.dwLocalPort);
        if row.dwOwningPid != 0 && port.is_none_or(|p| p == local) {
            on_match(
                Ipv4Addr::from(row.dwLocalAddr.to_ne_bytes()),
                row.dwOwningPid,
                local,
            );
        }
    })
}

fn for_each_v6_listener(
    port: Option<u16>,
    mut on_match: impl FnMut(Ipv6Addr, u32, u16),
) -> io::Result<()> {
    for_each_tcp_rows::<MIB_TCP6ROW_OWNER_PID>(AF_INET6, |row| {
        let local = decode_win32_port(row.dwLocalPort);
        if row.dwOwningPid != 0 && port.is_none_or(|p| p == local) {
            on_match(Ipv6Addr::from(row.ucLocalAddr), row.dwOwningPid, local);
        }
    })
}

fn resolve_listener_metadata(
    pid: u32,
    direct: DirectMetadataResult,
    name_snapshot: &mut Option<HashMap<u32, String>>,
    capture_snapshot: impl FnOnce() -> HashMap<u32, String>,
) -> Option<ProcessMetadata> {
    resolve_direct_metadata(pid, direct, || {
        name_snapshot
            .get_or_insert_with(capture_snapshot)
            .get(&pid)
            .cloned()
    })
}

/// Enumerates deduplicated IPv4 (`tcp4`) and IPv6 (`tcp6`) TCP listeners bound to `port`.
pub fn enumerate_tcp_listeners(port: u16) -> io::Result<Vec<TcpListenerInfo>> {
    enumerate_tcp_listeners_filtered(Some(port), None, None)
}

/// Queries the local listener tables once per family, filtering before reading process metadata.
pub fn enumerate_tcp_listeners_filtered(
    port: Option<u16>,
    owner: Option<u32>,
    address: Option<IpAddr>,
) -> io::Result<Vec<TcpListenerInfo>> {
    let mut results = Vec::new();
    let mut seen = HashSet::new();
    let mut proc_cache: HashMap<u32, Option<ProcessMetadata>> = HashMap::new();
    let mut name_snapshot: Option<HashMap<u32, String>> = None;

    let mut push_row = |pid: u32, ip: IpAddr, port: u16| {
        if owner.is_some_and(|wanted| wanted != pid)
            || address.is_some_and(|wanted| wanted != ip)
            || !seen.insert((pid, ip, port))
        {
            return;
        }
        let meta = proc_cache.entry(pid).or_insert_with(|| {
            resolve_listener_metadata(
                pid,
                query_process_metadata_direct(pid),
                &mut name_snapshot,
                snapshot_process_names,
            )
        });
        let (name, image_path, command_line) = match meta {
            Some(m) => (m.name.clone(), m.image_path.clone(), m.command_line.clone()),
            None => (String::new(), String::new(), String::new()),
        };
        results.push(TcpListenerInfo {
            pid,
            protocol: if ip.is_ipv4() { "tcp4" } else { "tcp6" }.to_string(),
            address: ip.to_string(),
            port,
            name,
            image_path,
            command_line,
        });
    };

    for_each_v4_listener(port, |addr, pid, local| push_row(pid, addr.into(), local))?;
    for_each_v6_listener(port, |addr, pid, local| push_row(pid, addr.into(), local))?;
    Ok(results)
}

fn resolve_port_owner_buckets(
    exact: &[u32],
    wildcard: &[u32],
    root_pid: u32,
    job: Option<&CommandJob>,
) -> PortOwnerInfo {
    let owners = if !exact.is_empty() { exact } else { wildcard };
    if owners.is_empty() {
        return PortOwnerInfo {
            owner_pid: None,
            owned_by_job: None,
        };
    }

    let mut first: Option<bool> = None;
    for &owner in owners {
        let owned = match job {
            Some(cmd_job) => cmd_job.contains_pid(owner),
            None => Some(owner == root_pid),
        };
        let Some(is_owned) = owned else {
            return PortOwnerInfo {
                owner_pid: None,
                owned_by_job: None,
            };
        };
        if let Some(prev) = first
            && prev != is_owned
        {
            return PortOwnerInfo {
                owner_pid: None,
                owned_by_job: None,
            };
        }
        first = Some(is_owned);
    }

    PortOwnerInfo {
        owner_pid: Some(owners[0]),
        owned_by_job: first,
    }
}

fn push_unique_owner(kind: LoopbackMatch, pid: u32, exact: &mut Vec<u32>, wildcard: &mut Vec<u32>) {
    let bucket = match kind {
        LoopbackMatch::Exact => exact,
        LoopbackMatch::Wildcard => wildcard,
        LoopbackMatch::Other => return,
    };
    if !bucket.contains(&pid) {
        bucket.push(pid);
    }
}

/// Determines whether a loopback listener on `(host, port)` belongs to `job` (or matches `root_pid`).
///
/// Prefers exact loopback bindings over wildcard (`0.0.0.0` / `::`) bindings, accounts for dual-stack
/// IPv4-mapped IPv6 (`::ffff:127.0.0.1`) when `host == "127.0.0.1"`, and returns indeterminate
/// (`owner_pid: None, owned_by_job: None`) if multiple listeners disagree on ownership.
pub fn lookup_port_owner(
    host: &str,
    port: u16,
    root_pid: u32,
    job: Option<&CommandJob>,
) -> io::Result<PortOwnerInfo> {
    let mut exact: Vec<u32> = Vec::new();
    let mut wildcard: Vec<u32> = Vec::new();

    if host == "::1" {
        for_each_v6_listener(Some(port), |addr, pid, _| {
            push_unique_owner(classify_v6(addr, false), pid, &mut exact, &mut wildcard);
        })?;
    } else {
        for_each_v4_listener(Some(port), |addr, pid, _| {
            push_unique_owner(classify_v4(addr), pid, &mut exact, &mut wildcard);
        })?;
        for_each_v6_listener(Some(port), |addr, pid, _| {
            push_unique_owner(classify_v6(addr, true), pid, &mut exact, &mut wildcard);
        })?;
    }

    Ok(resolve_port_owner_buckets(&exact, &wildcard, root_pid, job))
}

/// Inspect both `127.0.0.1` and `::1` loopback listeners on `port` in one pass over the IPv4 and
/// IPv6 kernel listener tables (zero TCP SYN handshake stall when the port is not yet bound).
pub fn probe_loopback_port_owners(
    port: u16,
    root_pid: u32,
    job: Option<&CommandJob>,
) -> io::Result<(PortOwnerInfo, PortOwnerInfo)> {
    let mut v4_exact: Vec<u32> = Vec::new();
    let mut v4_wildcard: Vec<u32> = Vec::new();
    let mut v6_exact: Vec<u32> = Vec::new();
    let mut v6_wildcard: Vec<u32> = Vec::new();

    for_each_v4_listener(Some(port), |addr, pid, _| {
        push_unique_owner(classify_v4(addr), pid, &mut v4_exact, &mut v4_wildcard);
    })?;
    for_each_v6_listener(Some(port), |addr, pid, _| {
        push_unique_owner(
            classify_v6(addr, true),
            pid,
            &mut v4_exact,
            &mut v4_wildcard,
        );
        push_unique_owner(
            classify_v6(addr, false),
            pid,
            &mut v6_exact,
            &mut v6_wildcard,
        );
    })?;

    Ok((
        resolve_port_owner_buckets(&v4_exact, &v4_wildcard, root_pid, job),
        resolve_port_owner_buckets(&v6_exact, &v6_wildcard, root_pid, job),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_loopback_wildcard_and_ipv4_mapped_addresses() {
        assert_eq!(classify_v4(Ipv4Addr::LOCALHOST), LoopbackMatch::Exact);
        assert_eq!(classify_v4(Ipv4Addr::UNSPECIFIED), LoopbackMatch::Wildcard);
        assert_eq!(
            classify_v4(Ipv4Addr::new(192, 168, 1, 10)),
            LoopbackMatch::Other
        );

        assert_eq!(
            classify_v6(Ipv6Addr::LOCALHOST, false),
            LoopbackMatch::Exact
        );
        assert_eq!(
            classify_v6(Ipv6Addr::UNSPECIFIED, false),
            LoopbackMatch::Wildcard
        );
        assert_eq!(
            classify_v6(Ipv4Addr::LOCALHOST.to_ipv6_mapped(), true),
            LoopbackMatch::Exact
        );
        assert_eq!(
            classify_v6(Ipv4Addr::LOCALHOST.to_ipv6_mapped(), false),
            LoopbackMatch::Other
        );
        assert_eq!(
            classify_v6(Ipv6Addr::UNSPECIFIED, true),
            LoopbackMatch::Wildcard
        );
    }

    #[test]
    fn decodes_network_byte_order_port_from_low_word() {
        let raw = u32::from_ne_bytes([0x1F, 0x90, 0x00, 0x00]); // 8080
        assert_eq!(decode_win32_port(raw), 8080);
    }

    #[test]
    fn filtered_enumeration_keeps_distinct_ports_for_the_same_listener_owner() {
        let first = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let second = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let pid = std::process::id();
        let addr = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let rows = enumerate_tcp_listeners_filtered(None, Some(pid), Some(addr)).unwrap();
        assert!(
            rows.iter()
                .all(|row| row.pid == pid && row.address == "127.0.0.1")
        );
        for listener in [&first, &second] {
            let port = listener.local_addr().unwrap().port();
            assert_eq!(rows.iter().filter(|row| row.port == port).count(), 1);
            let other = enumerate_tcp_listeners_filtered(
                Some(port),
                Some(pid),
                Some(IpAddr::V6(Ipv6Addr::LOCALHOST)),
            )
            .unwrap();
            assert!(other.iter().all(|row| row.protocol == "tcp6"));
        }
    }

    #[test]
    fn enumerates_and_identifies_ephemeral_loopback_listener() {
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").expect("ephemeral bind should succeed");
        let port = listener.local_addr().unwrap().port();
        let self_pid = std::process::id();

        let listeners =
            enumerate_tcp_listeners(port).expect("enumerate_tcp_listeners should succeed");
        let found = listeners.iter().find(|row| {
            row.pid == self_pid && row.protocol == "tcp4" && row.address == "127.0.0.1"
        });
        assert!(found.is_some(), "expected self listener in {listeners:?}");
        assert!(!found.unwrap().name.is_empty());

        let owner = lookup_port_owner("127.0.0.1", port, self_pid, None)
            .expect("lookup_port_owner should succeed");
        assert_eq!(
            owner,
            PortOwnerInfo {
                owner_pid: Some(self_pid),
                owned_by_job: Some(true),
            }
        );

        let empty_job = CommandJob::create().expect("empty CommandJob should create");
        let foreign = lookup_port_owner("127.0.0.1", port, self_pid, Some(&empty_job))
            .expect("lookup_port_owner with empty job should succeed");
        assert_eq!(
            foreign,
            PortOwnerInfo {
                owner_pid: Some(self_pid),
                owned_by_job: Some(false),
            }
        );

        drop(listener);
    }

    #[test]
    fn resolves_access_denied_and_empty_name_via_single_lazy_snapshot() {
        use std::cell::Cell;

        let mut snap: Option<HashMap<u32, String>> = None;
        let capture_calls = Cell::new(0usize);
        let make_snap = || {
            capture_calls.set(capture_calls.get() + 1);
            HashMap::from([
                (4320u32, "AcerDIAgent.exe".to_string()),
                (5000u32, "svc.exe".to_string()),
            ])
        };

        let normal = resolve_listener_metadata(
            100,
            DirectMetadataResult::Resolved(ProcessMetadata {
                pid: 100,
                name: "app.exe".to_string(),
                image_path: r"C:\app.exe".to_string(),
                command_line: "app.exe".to_string(),
            }),
            &mut snap,
            make_snap,
        )
        .expect("resolved metadata should stay Some");
        assert_eq!(normal.name, "app.exe");
        assert_eq!(capture_calls.get(), 0);

        let elevated = resolve_listener_metadata(
            4320,
            DirectMetadataResult::AccessDenied,
            &mut snap,
            make_snap,
        )
        .expect("elevated service present in snapshot should resolve name");
        assert_eq!(elevated.pid, 4320);
        assert_eq!(elevated.name, "AcerDIAgent.exe");
        assert!(elevated.image_path.is_empty());
        assert!(elevated.command_line.is_empty());
        assert_eq!(capture_calls.get(), 1);

        assert!(
            resolve_listener_metadata(
                9999,
                DirectMetadataResult::AccessDenied,
                &mut snap,
                make_snap
            )
            .is_none()
        );
        assert_eq!(capture_calls.get(), 1);

        let ppl = resolve_listener_metadata(
            5000,
            DirectMetadataResult::Resolved(ProcessMetadata {
                pid: 5000,
                name: String::new(),
                image_path: String::new(),
                command_line: String::new(),
            }),
            &mut snap,
            make_snap,
        )
        .expect("empty-name resolved metadata should fill from snapshot");
        assert_eq!(ppl.name, "svc.exe");
        assert_eq!(capture_calls.get(), 1);

        assert!(
            resolve_listener_metadata(1, DirectMetadataResult::Unavailable, &mut snap, make_snap)
                .is_none()
        );
    }
}
