//! What this process and the commands it ran have cost, as counted by the operating system.

use std::time::Duration;

/// Cost of this process and of the commands it ran with their descendants, exited ones included.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResourceSnapshot {
    /// Highest committed memory of the whole tree at one instant, not resident memory.
    pub peak_memory_bytes: u64,
    pub cpu_user: Duration,
    pub cpu_kernel: Duration,
}

/// `Err` means "not measured" and says why, so that an unknown never reads as zero.
/// There is nothing to read before `runner::run` has launched a first command, though
/// what this process already holds and has burned by then is counted. Windows is the
/// only platform with a counter.
pub fn snapshot() -> Result<ResourceSnapshot, String> {
    crate::runner::own_usage()
}

/// The machine's physical memory, both figures read at one instant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PhysicalMemory {
    pub total_bytes: u64,
    /// Reusable without a disk write; not a reservation.
    pub available_bytes: u64,
}

pub fn physical_memory_bytes() -> Result<u64, String> {
    physical_memory().map(|memory| memory.total_bytes)
}

#[cfg(windows)]
pub fn physical_memory() -> Result<PhysicalMemory, String> {
    use windows_sys::Win32::Foundation::GetLastError;
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};

    let mut status = MEMORYSTATUSEX {
        dwLength: size_of::<MEMORYSTATUSEX>() as u32,
        ..MEMORYSTATUSEX::default()
    };
    // SAFETY: `status` is writable and carries the size required by the API.
    if unsafe { GlobalMemoryStatusEx(&mut status) } == 0 {
        // SAFETY: reads the calling thread's last-error value.
        return Err(format!(
            "GlobalMemoryStatusEx failed: os error {}",
            unsafe { GetLastError() }
        ));
    }
    Ok(PhysicalMemory {
        total_bytes: status.ullTotalPhys,
        available_bytes: status.ullAvailPhys,
    })
}

#[cfg(not(windows))]
pub fn physical_memory() -> Result<PhysicalMemory, String> {
    Err("physical memory is not measured on this platform".to_string())
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn available_memory_is_part_of_the_physical_total() {
        let memory = physical_memory().unwrap();
        assert!(memory.available_bytes > 0);
        assert!(memory.available_bytes <= memory.total_bytes, "{memory:?}");
        assert_eq!(physical_memory_bytes().unwrap(), memory.total_bytes);
    }
}
