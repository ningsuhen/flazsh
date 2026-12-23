//! SDK libproc.h + sys/resource.h RUSAGE_INFO_V0 ABI. No ps/subprocess sampling.
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sample {
    pub user_ns: u64,
    pub system_ns: u64,
    pub resident_bytes: u64,
    pub physical_footprint_bytes: u64,
    pub package_idle_wakeups: u64,
    pub interrupt_wakeups: u64,
    pub direct_children: Option<usize>,
    identity: ([u8; 16], u64),
}

#[derive(Debug, PartialEq, Eq)]
pub struct Delta {
    pub cpu_ns: u64,
    pub package_idle_wakeups: u64,
    pub interrupt_wakeups: u64,
}
impl Sample {
    pub fn delta(self, earlier: Self) -> Option<Delta> {
        if self.identity != earlier.identity {
            return None;
        }
        Some(Delta {
            cpu_ns: self
                .user_ns
                .checked_sub(earlier.user_ns)?
                .checked_add(self.system_ns.checked_sub(earlier.system_ns)?)?,
            package_idle_wakeups: self
                .package_idle_wakeups
                .checked_sub(earlier.package_idle_wakeups)?,
            interrupt_wakeups: self
                .interrupt_wakeups
                .checked_sub(earlier.interrupt_wakeups)?,
        })
    }
}

#[cfg(target_os = "macos")]
fn ticks_to_ns(ticks: u64, numerator: u32, denominator: u32) -> Option<u64> {
    if denominator == 0 {
        return None;
    }
    u64::try_from(u128::from(ticks) * u128::from(numerator) / u128::from(denominator)).ok()
}

#[cfg(target_os = "macos")]
pub fn sample(pid: u32) -> std::io::Result<Sample> {
    #[repr(C)]
    struct Timebase {
        numer: u32,
        denom: u32,
    }
    unsafe extern "C" {
        fn mach_timebase_info(info: *mut Timebase) -> i32;
    }
    let pid =
        i32::try_from(pid).map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
    // SAFETY: `rusage_info_v0` is a plain C struct of integers; all-zero bytes is a valid value.
    let mut raw: libc::rusage_info_v0 = unsafe { std::mem::zeroed() };
    // SAFETY: `raw` is a live, writable `rusage_info_v0` matching the `RUSAGE_INFO_V0` flavor `proc_pid_rusage` fills; the pid is a plain integer and failure is returned as an error.
    let result = unsafe {
        libc::proc_pid_rusage(
            pid,
            libc::RUSAGE_INFO_V0,
            (&mut raw as *mut libc::rusage_info_v0).cast(),
        )
    };
    if result != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let mut timebase = Timebase { numer: 0, denom: 0 };
    // SAFETY: `timebase` is a live, writable struct with the C layout of `mach_timebase_info_data_t`.
    if unsafe { mach_timebase_info(&mut timebase) } != 0 || timebase.denom == 0 {
        return Err(std::io::Error::other("Mach timebase unavailable"));
    }
    let convert = |ticks| {
        ticks_to_ns(ticks, timebase.numer, timebase.denom)
            .ok_or_else(|| std::io::Error::other("CPU time overflow"))
    };
    let mut children = [0i32; 4096];
    let capacity = std::mem::size_of_val(&children);
    // SAFETY: `__error` returns a valid pointer to this thread's errno, so zeroing it is sound.
    unsafe {
        *libc::__error() = 0;
    }
    // SAFETY: `children` is a live buffer and `capacity` is its exact byte size, so `proc_listpids` writes within bounds.
    let count = unsafe {
        libc::proc_listpids(
            6, // PROC_PPID_ONLY, SDK sys/proc_info.h
            pid as u32,
            children.as_mut_ptr().cast(),
            capacity as i32,
        )
    };
    // SAFETY: `__error` returns a valid pointer to this thread's errno.
    let query_errno = unsafe { *libc::__error() };
    let direct_children = if count < 0
        || (count == 0 && query_errno != 0)
        || count as usize >= capacity
        || !(count as usize).is_multiple_of(std::mem::size_of::<i32>())
    {
        None
    } else {
        Some(count as usize / std::mem::size_of::<i32>())
    };
    Ok(Sample {
        user_ns: convert(raw.ri_user_time)?,
        system_ns: convert(raw.ri_system_time)?,
        resident_bytes: raw.ri_resident_size,
        physical_footprint_bytes: raw.ri_phys_footprint,
        package_idle_wakeups: raw.ri_pkg_idle_wkups,
        interrupt_wakeups: raw.ri_interrupt_wkups,
        direct_children,
        identity: (raw.ri_uuid, raw.ri_proc_start_abstime),
    })
}

#[cfg(not(target_os = "macos"))]
pub fn sample(_pid: u32) -> std::io::Result<Sample> {
    Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
}

pub fn report(label: &str, pid: Option<u32>) -> Option<Sample> {
    let Some(pid) = pid else {
        println!("metrics phase={label} available=false reason=daemon_pid_not_provided");
        return None;
    };
    match sample(pid) {
        Ok(value) => {
            println!("metrics phase={label} cpu_user_ns={} cpu_system_ns={} resident_bytes={} physical_footprint_bytes={} package_idle_wakeups={} interrupt_wakeups={} direct_children={:?}", value.user_ns, value.system_ns, value.resident_bytes, value.physical_footprint_bytes, value.package_idle_wakeups, value.interrupt_wakeups, value.direct_children);
            Some(value)
        }
        Err(error) => {
            println!(
                "metrics phase={label} available=false os_error={:?}",
                error.raw_os_error()
            );
            None
        }
    }
}
pub fn report_delta(label: &str, before: Option<Sample>, after: Option<Sample>, wall: Duration) {
    let delta = before
        .zip(after)
        .and_then(|(before, after)| after.delta(before));
    println!(
        "delta phase={label} wall_ns={} counters={delta:?}",
        wall.as_nanos()
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(target_os = "macos")]
    #[test]
    fn mach_ticks_use_rational_timebase_and_overflow_is_missing() {
        assert_eq!(ticks_to_ns(24_000_000, 125, 3), Some(1_000_000_000));
        assert_eq!(ticks_to_ns(1, 1, 0), None);
        assert_eq!(ticks_to_ns(u64::MAX, u32::MAX, 1), None);
    }
    #[test]
    fn restarted_or_regressed_counter_is_not_zero_idle_usage() {
        let first = Sample {
            user_ns: 10,
            system_ns: 5,
            resident_bytes: 1,
            physical_footprint_bytes: 2,
            package_idle_wakeups: 3,
            interrupt_wakeups: 4,
            direct_children: Some(0),
            identity: ([0; 16], 1),
        };
        let mut after = first;
        after.user_ns += 20;
        after.interrupt_wakeups += 2;
        assert_eq!(
            after.delta(first),
            Some(Delta {
                cpu_ns: 20,
                package_idle_wakeups: 0,
                interrupt_wakeups: 2
            })
        );
        after.identity.1 = 2;
        assert_eq!(after.delta(first), None);
        after = first;
        after.user_ns = 0;
        assert_eq!(after.delta(first), None);
    }
    #[cfg(target_os = "macos")]
    #[test]
    fn native_self_sample_has_real_memory_and_missing_pid_is_error() {
        let current = sample(std::process::id()).unwrap();
        assert!(current.resident_bytes > 0 && current.physical_footprint_bytes > 0);
        assert!(sample(i32::MAX as u32).is_err());
        // SAFETY: `rusage` is a plain C struct of integers; all-zero bytes is a valid value.
        let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
        // SAFETY: `usage` is a live, writable `rusage` and `RUSAGE_SELF` is a valid target; `getrusage` has no other preconditions.
        assert_eq!(unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) }, 0);
        let usage_ns = (usage.ru_utime.tv_sec + usage.ru_stime.tv_sec) as u64 * 1_000_000_000
            + (usage.ru_utime.tv_usec + usage.ru_stime.tv_usec) as u64 * 1_000;
        assert!(
            (current.user_ns + current.system_ns).abs_diff(usage_ns) < 50_000_000,
            "native CPU units disagree with getrusage"
        );
    }
}
