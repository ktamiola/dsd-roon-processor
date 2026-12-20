//! Realtime helpers: CPU pinning, SCHED_FIFO, memory locking.

pub fn mlockall() {
    let r = unsafe { libc::mlockall(libc::MCL_CURRENT | libc::MCL_FUTURE) };
    if r != 0 {
        tracing::warn!("mlockall failed: {}", std::io::Error::last_os_error());
    }
}

pub fn pin_to_core(core: usize) {
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        libc::CPU_ZERO(&mut set);
        libc::CPU_SET(core, &mut set);
        let r = libc::pthread_setaffinity_np(
            libc::pthread_self(),
            std::mem::size_of::<libc::cpu_set_t>(),
            &set,
        );
        if r != 0 {
            tracing::warn!("pin to core {core} failed: {r}");
        }
    }
}

pub fn set_fifo(prio: i32) {
    unsafe {
        let param = libc::sched_param {
            sched_priority: prio,
        };
        let r = libc::pthread_setschedparam(libc::pthread_self(), libc::SCHED_FIFO, &param);
        if r != 0 {
            tracing::warn!(
                "SCHED_FIFO {prio} not granted ({}); running best-effort",
                std::io::Error::from_raw_os_error(r)
            );
        }
    }
}

pub fn setup_thread(name: &str, core: Option<usize>, fifo: Option<i32>) {
    if let Some(c) = core {
        pin_to_core(c);
    }
    if let Some(p) = fifo {
        set_fifo(p);
    }
    tracing::debug!("thread {name} ready (core {core:?}, fifo {fifo:?})");
}
