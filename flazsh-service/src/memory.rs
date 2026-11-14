//! Self-reported footprint and page release. A leak should show up as a trend in the
//! daemon's own stats line, not need `leaks` and a person.

/// Physical footprint in KiB: `ri_phys_footprint` on macOS (what Activity Monitor and
/// jetsam count), `VmRSS` on Linux. `None` when the OS refuses.
#[cfg(target_os = "macos")]
pub fn footprint_kb() -> Option<u64> {
    let mut raw: libc::rusage_info_v0 = unsafe { std::mem::zeroed() };
    let result = unsafe {
        libc::proc_pid_rusage(
            libc::getpid(),
            libc::RUSAGE_INFO_V0,
            (&mut raw as *mut libc::rusage_info_v0).cast(),
        )
    };
    (result == 0).then_some(raw.ri_phys_footprint / 1024)
}

#[cfg(not(target_os = "macos"))]
pub fn footprint_kb() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    status
        .lines()
        .find_map(|line| line.strip_prefix("VmRSS:"))?
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}

/// Hand freed-but-held malloc pages back to the OS. An index generation swap frees tens
/// of MB of small allocations that macOS keeps counted in the footprint (32 of 43 MB
/// measured on the live daemon). glibc already trims on free; nothing to do elsewhere.
#[cfg(target_os = "macos")]
pub(crate) fn release_free_pages() {
    extern "C" {
        fn malloc_zone_pressure_relief(zone: *mut std::ffi::c_void, goal: usize) -> usize;
    }
    // A null zone means every zone; a zero goal means as much as possible.
    unsafe { malloc_zone_pressure_relief(std::ptr::null_mut(), 0) };
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn release_free_pages() {}

#[cfg(test)]
mod tests {
    #[test]
    fn footprint_is_reported_and_relief_is_callable() {
        assert!(super::footprint_kb().is_some_and(|kb| kb > 0));
        super::release_free_pages();
    }
}
