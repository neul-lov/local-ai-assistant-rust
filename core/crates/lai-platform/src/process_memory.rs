//! Process and system memory measurement.
//!
//! macOS (production): libproc `proc_pid_rusage` and Mach `host_statistics64`. `phys_footprint` is
//! what Activity Monitor shows as "Memory" and, on Apple silicon, includes the process's Metal/GPU
//! allocations in unified memory, so it captures MLX and llama.cpp model buffers.
//!
//! Linux (development and tests): `/proc/<pid>/status` `VmRSS` stands in for the footprint,
//! `/proc/meminfo` gives total / available memory and `/proc/<pid>/stat` the process group.

use lai_contracts::components::resources::{SystemMemory, SystemMemoryProbe};
use lai_contracts::errors::{LaiError, LaiResult};

pub use imp::{model_process_bytes, phys_footprint, process_group_members};

/// Total physical footprint of a process group and how many processes it has.
pub fn group_footprint(pgid: i32) -> (Option<i64>, usize) {
    let members = process_group_members(pgid);
    let known: Vec<i64> = members
        .iter()
        .filter_map(|&pid| phys_footprint(pid))
        .collect();
    let total = if known.is_empty() {
        None
    } else {
        Some(known.iter().sum())
    };
    (total, members.len())
}

/// `SystemMemoryProbe`: total RAM and currently available memory.
///
/// macOS: available = free + inactive + purgeable + speculative pages. Linux: `MemAvailable`.
#[derive(Clone, Debug)]
pub struct HostMemoryProbe {
    total: i64,
}

/// The name used by the Python core and the rest of the port.
pub type DarwinMemoryProbe = HostMemoryProbe;

impl HostMemoryProbe {
    pub fn new() -> LaiResult<Self> {
        let total = imp::total_memory().map_err(|e| {
            LaiError::internal("could not read the total memory size")
                .detail("error", e.to_string())
        })?;
        Ok(Self { total })
    }

    pub fn total_bytes(&self) -> i64 {
        self.total
    }
}

impl SystemMemoryProbe for HostMemoryProbe {
    fn system_memory(&self) -> SystemMemory {
        let available = imp::available_memory().unwrap_or(0);
        SystemMemory {
            total_bytes: self.total,
            available_bytes: available.min(self.total),
        }
    }
}

// --------------------------------------------------------------------------- macOS

#[cfg(target_os = "macos")]
mod imp {
    use std::ffi::{c_int, c_void};

    const RUSAGE_INFO_V2: c_int = 2;
    const HOST_VM_INFO64: c_int = 4;
    const KERN_SUCCESS: c_int = 0;
    const PROC_PGRP_ONLY: u32 = 2;

    #[repr(C)]
    #[derive(Default)]
    struct RusageInfoV2 {
        ri_uuid: [u8; 16],
        ri_user_time: u64,
        ri_system_time: u64,
        ri_pkg_idle_wkups: u64,
        ri_interrupt_wkups: u64,
        ri_pageins: u64,
        ri_wired_size: u64,
        ri_resident_size: u64,
        ri_phys_footprint: u64,
        ri_proc_start_abstime: u64,
        ri_proc_exit_abstime: u64,
        ri_child_user_time: u64,
        ri_child_system_time: u64,
        ri_child_pkg_idle_wkups: u64,
        ri_child_interrupt_wkups: u64,
        ri_child_pageins: u64,
        ri_child_elapsed_abstime: u64,
        ri_diskio_bytesread: u64,
        ri_diskio_byteswritten: u64,
    }

    #[repr(C)]
    #[derive(Default)]
    struct VmStatistics64 {
        free_count: u32,
        active_count: u32,
        inactive_count: u32,
        wire_count: u32,
        zero_fill_count: u64,
        reactivations: u64,
        pageins: u64,
        pageouts: u64,
        faults: u64,
        cow_faults: u64,
        lookups: u64,
        hits: u64,
        purges: u64,
        purgeable_count: u32,
        speculative_count: u32,
        decompressions: u64,
        compressions: u64,
        swapins: u64,
        swapouts: u64,
        compressor_page_count: u32,
        throttled_count: u32,
        external_page_count: u32,
        internal_page_count: u32,
        total_uncompressed_pages_in_compressor: u64,
    }

    extern "C" {
        fn proc_pid_rusage(pid: c_int, flavor: c_int, buffer: *mut c_void) -> c_int;
        fn proc_listpids(kind: u32, typeinfo: u32, buffer: *mut c_void, buffersize: c_int)
            -> c_int;
        fn mach_host_self() -> u32;
        fn host_statistics64(host: u32, flavor: c_int, info: *mut c_int, count: *mut u32) -> c_int;
    }

    fn rusage(pid: i32) -> Option<RusageInfoV2> {
        let mut info = RusageInfoV2::default();
        // SAFETY: `info` is a correctly laid out rusage_info_v2 buffer.
        let rc = unsafe {
            proc_pid_rusage(pid, RUSAGE_INFO_V2, (&mut info as *mut RusageInfoV2).cast())
        };
        (rc == 0).then_some(info)
    }

    /// Physical footprint of `pid` in bytes, or `None` if the process is gone or not ours.
    pub fn phys_footprint(pid: i32) -> Option<i64> {
        rusage(pid).map(|info| info.ri_phys_footprint as i64)
    }

    /// Memory a model engine process holds: the larger of its physical footprint and its resident
    /// size. llama.cpp maps GGUF weights with `mmap` and Metal uses them in place; those clean,
    /// file-backed pages count toward resident size but not toward the footprint.
    pub fn model_process_bytes(pid: i32) -> Option<i64> {
        rusage(pid).map(|info| info.ri_phys_footprint.max(info.ri_resident_size) as i64)
    }

    /// Live processes in the process group `pgid` (empty if there are none).
    pub fn process_group_members(pgid: i32) -> Vec<i32> {
        if pgid <= 1 {
            return Vec::new();
        }
        let mut capacity = 256usize;
        loop {
            let mut buffer = vec![0 as c_int; capacity];
            let size = (capacity * std::mem::size_of::<c_int>()) as c_int;
            // SAFETY: `buffer` holds `size` bytes.
            let used = unsafe {
                proc_listpids(
                    PROC_PGRP_ONLY,
                    pgid as u32,
                    buffer.as_mut_ptr().cast(),
                    size,
                )
            };
            if used <= 0 {
                return Vec::new();
            }
            let count = used as usize / std::mem::size_of::<c_int>();
            if count < capacity {
                return buffer[..count].iter().copied().filter(|&p| p > 0).collect();
            }
            capacity *= 4;
        }
    }

    pub fn total_memory() -> std::io::Result<i64> {
        let mut value: u64 = 0;
        let mut size = std::mem::size_of::<u64>();
        let name = c"hw.memsize";
        // SAFETY: `value`/`size` describe a valid u64 buffer; `name` is NUL-terminated.
        let rc = unsafe {
            libc::sysctlbyname(
                name.as_ptr(),
                (&mut value as *mut u64).cast(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        if rc != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(value as i64)
    }

    pub fn available_memory() -> Option<i64> {
        let mut stats = VmStatistics64::default();
        let mut count = (std::mem::size_of::<VmStatistics64>() / std::mem::size_of::<i32>()) as u32;
        // SAFETY: `stats` is a vm_statistics64 buffer of `count` integers.
        let rc = unsafe {
            host_statistics64(
                mach_host_self(),
                HOST_VM_INFO64,
                (&mut stats as *mut VmStatistics64).cast(),
                &mut count,
            )
        };
        if rc != KERN_SUCCESS {
            return None;
        }
        // SAFETY: sysconf has no preconditions.
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as i64;
        let pages = stats.free_count as i64
            + stats.inactive_count as i64
            + stats.purgeable_count as i64
            + stats.speculative_count as i64;
        Some(pages * page)
    }
}

// --------------------------------------------------------------------------- Linux / other

#[cfg(not(target_os = "macos"))]
mod imp {
    use std::fs;

    fn status_kib(pid: i32, field: &str) -> Option<i64> {
        if pid <= 0 {
            return None;
        }
        let text = fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
        text.lines().find_map(|line| {
            let rest = line.strip_prefix(field)?.strip_prefix(':')?;
            rest.split_whitespace().next()?.parse::<i64>().ok()
        })
    }

    /// Resident size of `pid` in bytes (`VmRSS`), or `None` if the process is gone.
    pub fn phys_footprint(pid: i32) -> Option<i64> {
        status_kib(pid, "VmRSS").map(|kib| kib * 1024)
    }

    /// Same as [`phys_footprint`] on Linux (resident size already counts mapped weights).
    pub fn model_process_bytes(pid: i32) -> Option<i64> {
        phys_footprint(pid)
    }

    fn pgrp_of(stat: &str) -> Option<i32> {
        // `pid (comm) state ppid pgrp ...`; comm may contain spaces and parentheses.
        let rest = &stat[stat.rfind(')')? + 1..];
        rest.split_whitespace().nth(2)?.parse().ok()
    }

    /// Live processes in the process group `pgid` (empty if there are none).
    pub fn process_group_members(pgid: i32) -> Vec<i32> {
        if pgid <= 1 {
            return Vec::new();
        }
        let Ok(entries) = fs::read_dir("/proc") else {
            return Vec::new();
        };
        let mut members: Vec<i32> = entries
            .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse::<i32>().ok())
            .filter(|pid| {
                fs::read_to_string(format!("/proc/{pid}/stat"))
                    .ok()
                    .and_then(|s| pgrp_of(&s))
                    == Some(pgid)
            })
            .collect();
        members.sort_unstable();
        members
    }

    fn meminfo_kib(field: &str) -> Option<i64> {
        let text = fs::read_to_string("/proc/meminfo").ok()?;
        text.lines().find_map(|line| {
            let rest = line.strip_prefix(field)?.strip_prefix(':')?;
            rest.split_whitespace().next()?.parse::<i64>().ok()
        })
    }

    pub fn total_memory() -> std::io::Result<i64> {
        meminfo_kib("MemTotal")
            .map(|kib| kib * 1024)
            .ok_or_else(|| std::io::Error::other("MemTotal missing from /proc/meminfo"))
    }

    pub fn available_memory() -> Option<i64> {
        meminfo_kib("MemAvailable").map(|kib| kib * 1024)
    }

    #[cfg(test)]
    #[test]
    fn parses_pgrp_with_odd_comm() {
        assert_eq!(pgrp_of("12 (a) b (c)) S 1 77 77 0"), Some(77));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phys_footprint_of_this_process() {
        let own = phys_footprint(std::process::id() as i32).expect("own footprint");
        assert!(own > 1_000_000, "{own}");
        assert_eq!(phys_footprint(999_999_999), None);
        assert!(model_process_bytes(std::process::id() as i32).unwrap() >= own);
    }

    #[test]
    fn system_memory_is_sane() {
        let probe = HostMemoryProbe::new().unwrap();
        let mem = probe.system_memory();
        assert!(mem.total_bytes > 0);
        assert!(mem.available_bytes > 0 && mem.available_bytes <= mem.total_bytes);
    }

    #[test]
    fn group_footprint_of_own_group() {
        // SAFETY: getpgrp has no preconditions.
        let pgid = unsafe { libc::getpgrp() };
        let members = process_group_members(pgid);
        if pgid > 1 {
            assert!(members.contains(&(std::process::id() as i32)));
            let (total, count) = group_footprint(pgid);
            assert_eq!(count, members.len());
            assert!(total.unwrap() > 0);
        }
        assert!(process_group_members(1).is_empty());
        assert_eq!(group_footprint(0), (None, 0));
    }
}
