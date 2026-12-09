use std::mem::{offset_of, size_of};

use windows::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, NO_ERROR};
use windows::Win32::NetworkManagement::IpHelper::{
    GetExtendedTcpTable, MIB_TCPROW_OWNER_PID, MIB_TCPTABLE_OWNER_PID, TCP_TABLE_OWNER_PID_LISTENER,
};
use windows::Win32::Networking::WinSock::AF_INET;

/// Matches an IPv4 listener bound to exactly 127.0.0.1 with the given port and owner.
pub fn owns_loopback_listener(port: u16, pid: u32) -> bool {
    let mut size = 0;
    // SAFETY: A null buffer with a writable size asks Win32 for the required size.
    let status = unsafe {
        GetExtendedTcpTable(
            None,
            &mut size,
            false,
            AF_INET.0.into(),
            TCP_TABLE_OWNER_PID_LISTENER,
            0,
        )
    };
    if status != ERROR_INSUFFICIENT_BUFFER.0 {
        return false;
    }
    for _ in 0..3 {
        let mut storage = vec![0_u32; (size as usize).div_ceil(size_of::<u32>())];
        // SAFETY: The buffer is DWORD-aligned, writable for at least `size` bytes, and does not
        // overlap the size pointer. Only a successful write is interpreted as table data.
        let status = unsafe {
            GetExtendedTcpTable(
                Some(storage.as_mut_ptr().cast()),
                &mut size,
                false,
                AF_INET.0.into(),
                TCP_TABLE_OWNER_PID_LISTENER,
                0,
            )
        };
        if status == ERROR_INSUFFICIENT_BUFFER.0 {
            continue;
        }
        if status != NO_ERROR.0 {
            return false;
        }
        let header = offset_of!(MIB_TCPTABLE_OWNER_PID, table);
        let Some(&count) = storage.first() else {
            return false;
        };
        let count = count as usize;
        let capacity = std::cmp::min(size as usize, storage.len() * size_of::<u32>());
        if header > capacity || count > (capacity - header) / size_of::<MIB_TCPROW_OWNER_PID>() {
            return false;
        }
        // SAFETY: Win32 writes aligned, initialized rows of six DWORDs. The offset and verified
        // count keep the slice inside the storage, which is not changed while rows are borrowed.
        let rows = unsafe {
            std::slice::from_raw_parts(
                storage
                    .as_ptr()
                    .byte_add(header)
                    .cast::<MIB_TCPROW_OWNER_PID>(),
                count,
            )
        };
        return rows.iter().any(|row| {
            row.dwLocalAddr.to_ne_bytes() == [127, 0, 0, 1]
                && u16::from_be(row.dwLocalPort as u16) == port
                && row.dwOwningPid == pid
        });
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn matches_the_actual_pid_port_and_address() {
        let local = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let any = TcpListener::bind(("0.0.0.0", 0)).unwrap();
        let pid = std::process::id();
        assert!(owns_loopback_listener(
            local.local_addr().unwrap().port(),
            pid
        ));
        assert!(!owns_loopback_listener(
            local.local_addr().unwrap().port(),
            pid.wrapping_add(1)
        ));
        assert!(!owns_loopback_listener(
            any.local_addr().unwrap().port(),
            pid
        ));
    }
}
