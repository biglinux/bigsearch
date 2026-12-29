//! Keeps indexing out of the way of queries and of other programs: the
//! indexer's threads take a lower class and a cgroup of their own, and [`pace`]
//! says how long they wait. Policy, nice and I/O priority belong to a thread,
//! so the query threads keep theirs.

mod pace;

pub(crate) use pace::on_battery;
pub use pace::{Load, backfill_pace, begin_cpu_window, yield_for_pressure};
use std::io::Write as _;

/// `struct sched_attr` as of Linux 5.3 (`SCHED_ATTR_SIZE_VER1`): libc's lacks
/// the utilization clamps.
#[repr(C)]
struct SchedAttr {
    size: u32,
    sched_policy: u32,
    sched_flags: u64,
    sched_nice: i32,
    sched_priority: u32,
    sched_runtime: u64,
    sched_deadline: u64,
    sched_period: u64,
    sched_util_min: u32,
    sched_util_max: u32,
}

/// Highest utilization the indexer may ask the CPU frequency for, out of 1024:
/// half the CPU's own capacity, which under `schedutil` keeps a core just below
/// its base clock: no turbo for background work.
pub(crate) const INDEXER_UTIL_MAX: u32 = 512;

/// Lower the calling thread, and the programs it starts, to background
/// priority. Best-effort: each step stands alone, so a kernel that refuses one
/// still gets the others.
///
/// - The indexer's cgroup ([`prepare_idle_cgroup`]), when the daemon has one:
///   it runs only on CPU time the query threads leave. Against other programs
///   the unit as a whole, indexing included, competes at its own CPU weight.
/// - `SCHED_IDLE`: a normal task of the same cgroup that wakes preempts the
///   thread at once. A thread's policy only counts inside its cgroup, so
///   without the indexer's cgroup it still puts the indexer behind the query
///   threads, and a program sharing a core with the indexer loses a large
///   share of it either way.
/// - The utilization clamp (`INDEXER_UTIL_MAX`), on the thread and on the
///   indexer's cgroup, holds the clock down where the frequency driver follows
///   the scheduler (`schedutil`); drivers that pick frequencies in hardware
///   (`intel_pstate`/`amd-pstate` active) ignore it.
/// - nice 19 for kernels that refuse `SCHED_IDLE`, and idle I/O priority, which
///   the BFQ disk scheduler honors.
pub fn lower_priority() {
    // A test daemon at idle priority gets no CPU on a loaded machine and
    // misses every wait its test sets.
    if crate::settings::test_seam("BIG_SEARCH_KEEP_PRIORITY").is_some() {
        return;
    }
    let attr = SchedAttr {
        size: std::mem::size_of::<SchedAttr>() as u32,
        sched_policy: libc::SCHED_IDLE as u32,
        sched_flags: libc::SCHED_FLAG_UTIL_CLAMP_MAX as u64,
        sched_nice: 19,
        sched_priority: 0,
        sched_runtime: 0,
        sched_deadline: 0,
        sched_period: 0,
        sched_util_min: 0,
        sched_util_max: INDEXER_UTIL_MAX,
    };
    // Every thread meets the same kernel and sandbox: only the first one
    // lowered reports what they refuse.
    let report = !PRIORITY_REPORTED.swap(true, std::sync::atomic::Ordering::Relaxed);
    // SAFETY: setpriority on the calling thread (who = 0).
    if unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, 19) } != 0 && report {
        let error = std::io::Error::last_os_error();
        log::warn!("indexer threads keep their nice value: {error}");
    }
    // ioprio_set(IOPRIO_WHO_PROCESS = 1, who = 0, IOPRIO_CLASS_IDLE = 3 << 13)
    // SAFETY: ioprio_set on the calling thread, with integer arguments only.
    if unsafe { libc::syscall(libc::SYS_ioprio_set, 1, 0, 3i64 << 13) } != 0 && report {
        let error = std::io::Error::last_os_error();
        log::warn!("indexer threads keep their I/O priority: {error}");
    }
    // SAFETY: sched_setattr on the calling thread (pid = 0); `attr` outlives
    // the call, and `attr.size` is the size of the struct.
    if unsafe { libc::syscall(libc::SYS_sched_setattr, 0, &raw const attr, 0) } != 0 {
        let refused = std::io::Error::last_os_error();
        lower_policy_unclamped(&refused, report);
    }
    if let Some(cgroup) = IDLE_CGROUP.get() {
        // SAFETY: gettid has no preconditions.
        let tid = unsafe { libc::gettid() };
        if let Err(e) = std::fs::write(cgroup.dir.join("cgroup.threads"), tid.to_string()) {
            log::warn!("indexer thread stays in the service's cgroup: {e}");
        }
    }
}

/// Set once a thread lowered by [`lower_priority`] has reported what failed.
static PRIORITY_REPORTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// `SCHED_IDLE` without the thread's clamp, after `sched_setattr` was refused
/// with EPERM (the unit's seccomp filter) or EOPNOTSUPP (a kernel without
/// utilization clamping); any other refusal leaves the policy as it is.
fn lower_policy_unclamped(refused: &std::io::Error, report: bool) {
    if !matches!(refused.raw_os_error(), Some(libc::EPERM | libc::EOPNOTSUPP)) {
        if report {
            log::warn!("indexer threads keep their scheduling policy: sched_setattr: {refused}");
        }
        return;
    }
    let idle = libc::sched_param { sched_priority: 0 };
    // SAFETY: sched_setscheduler on the calling thread (pid = 0); `idle`
    // outlives the call.
    if unsafe { libc::sched_setscheduler(0, libc::SCHED_IDLE, &raw const idle) } != 0 {
        if report {
            let error = std::io::Error::last_os_error();
            log::warn!(
                "indexer threads keep their scheduling policy: sched_setattr: {refused}; \
                 sched_setscheduler: {error}"
            );
        }
        return;
    }
    if !report {
        return;
    }
    if IDLE_CGROUP.get().is_some_and(|cgroup| cgroup.clamped) {
        log::info!(
            "indexer threads run SCHED_IDLE under their cgroup's clamp \
             (sched_setattr: {refused})"
        );
    } else {
        log::warn!(
            "indexer threads run SCHED_IDLE with the clock unclamped: no cgroup \
             clamp, and sched_setattr: {refused}"
        );
    }
}

/// Run `start` on a short-lived thread lowered by [`lower_priority`] and
/// return what it returns, so the threads `start` spawns take the indexer's
/// class while the caller keeps its own: an unprivileged thread cannot raise
/// its nice value back once lowered.
///
/// # Errors
///
/// Returns an error when the thread cannot be spawned.
pub fn spawn_lowered<T: Send>(start: impl FnOnce() -> T + Send) -> std::io::Result<T> {
    std::thread::scope(|scope| {
        let starter = std::thread::Builder::new().spawn_scoped(scope, || {
            lower_priority();
            start()
        })?;
        Ok(starter
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic)))
    })
}

/// The cgroup indexing threads join, once [`prepare_idle_cgroup`] made it.
struct IdleCgroup {
    dir: std::path::PathBuf,
    /// Its `cpu.uclamp.max` holds the indexer's clamp.
    clamped: bool,
}

static IDLE_CGROUP: std::sync::OnceLock<IdleCgroup> = std::sync::OnceLock::new();

/// Make the indexer a cgroup of its own that runs only on CPU time the query
/// threads leave. `cpu.idle` ranks a group only against its siblings: against
/// other programs the unit, indexing included, competes at its own CPU weight.
/// Returns how, for the log; `None` leaves every thread where it is.
///
/// Only under systemd delegation: the unit's `Delegate=cpu` and
/// `DelegateSubgroup=main` put the daemon in `<unit>.service/main`, a group
/// systemd creates for nothing else, and hand it that subtree; with
/// `ProtectControlGroups=private` the unit's group is the root of the daemon's
/// own cgroup namespace and the path reads `/main`. Started any other way
/// (from a terminal, a session scope) the daemon's cgroup belongs to someone
/// else and is left alone.
///
/// The layout is cgroup v2's threaded mode, which lets the threads of one
/// process sit in different groups: `main` keeps the process and the query
/// thread at normal weight; `main/index`, threaded, gets `cpu.idle` (Linux
/// 5.15), or the lowest weight on older kernels.
pub fn prepare_idle_cgroup() -> Option<&'static str> {
    let own = delegated_cgroup()?;
    let unit = own.parent()?;
    let index = own.join("index");
    let step = |result: std::io::Result<()>, what: &str| {
        result
            .map_err(|e| log::warn!("indexer cgroup not set up ({what}): {e}"))
            .ok()
    };
    // systemd delegates the unit's group without enabling its controllers below.
    step(
        std::fs::write(unit.join("cgroup.subtree_control"), "+cpu"),
        "enable cpu",
    )?;
    if !index.is_dir() {
        step(std::fs::create_dir(&index), "create")?;
    }
    if std::fs::read_to_string(index.join("cgroup.type"))
        .ok()?
        .trim()
        != "threaded"
    {
        step(
            std::fs::write(index.join("cgroup.type"), "threaded"),
            "make threaded",
        )?;
    }
    step(
        std::fs::write(own.join("cgroup.subtree_control"), "+cpu"),
        "enable cpu below main",
    )?;
    let how = if std::fs::write(index.join("cpu.idle"), "1").is_ok() {
        "idle"
    } else {
        step(
            std::fs::write(index.join("cpu.weight"), "1"),
            "lowest weight",
        )?;
        "lowest weight"
    };
    let clamped = clamp_cgroup(&index);
    IDLE_CGROUP
        .set(IdleCgroup {
            dir: index,
            clamped,
        })
        .ok()?;
    Some(how)
}

/// Give the indexer's cgroup `index` the clamp of every indexer thread, which
/// the service's sandbox refuses a thread of its own (`lower_priority`).
/// Whether it holds; absent on a kernel built without cgroup utilization
/// clamping.
fn clamp_cgroup(index: &std::path::Path) -> bool {
    let percent = f64::from(INDEXER_UTIL_MAX) * 100.0 / 1024.0;
    let written = std::fs::OpenOptions::new()
        .write(true)
        .open(index.join("cpu.uclamp.max"))
        .and_then(|mut file| file.write_all(format!("{percent:.2}").as_bytes()));
    if let Err(e) = &written
        && e.kind() != std::io::ErrorKind::NotFound
    {
        log::warn!("indexer cgroup keeps the clock unclamped: {e}");
    }
    written.is_ok()
}

/// This process's cgroup, when systemd delegated it as `<unit>.service/main`.
fn delegated_cgroup() -> Option<std::path::PathBuf> {
    own_cgroup_dir().filter(|own| is_delegated(own))
}

/// `<unit>.service/main`, or `main` at the root of a cgroup namespace.
fn is_delegated(own: &std::path::Path) -> bool {
    own.file_name().is_some_and(|name| name == "main")
        && own.parent().is_some_and(|unit| {
            unit == std::path::Path::new(CGROUP_ROOT)
                || unit.extension().is_some_and(|kind| kind == "service")
        })
}

/// Return freed heap pages to the kernel. glibc retains them by default, so a
/// resident daemon would keep the indexing-burst peak as RSS forever. Called on
/// the transition to idle after an indexing burst; the idle footprint then
/// reflects the idle working set. Best-effort, glibc-only.
pub fn release_idle_memory() {
    #[cfg(target_env = "gnu")]
    // SAFETY: malloc_trim only releases free arena pages; thread-safe.
    unsafe {
        libc::malloc_trim(0);
    }
}

/// Where systemd mounts the cgroup v2 hierarchy.
pub const CGROUP_ROOT: &str = "/sys/fs/cgroup";

/// This process's cgroup v2 directory, from the `0::` line of `/proc/self/cgroup`.
pub(crate) fn own_cgroup_dir() -> Option<std::path::PathBuf> {
    let text = std::fs::read_to_string("/proc/self/cgroup").ok()?;
    let relative = text.lines().find_map(|line| line.strip_prefix("0::"))?;
    let relative = relative.trim().trim_start_matches('/');
    (!relative.split('/').any(|part| part == ".."))
        .then(|| std::path::Path::new(CGROUP_ROOT).join(relative))
}

/// Ask the kernel to drop the clean pages it holds of `path`. A pass that reads
/// a whole database leaves it resident, and reclaim under the service's memory
/// limit then scans millions of those pages a second without freeing one,
/// which this call frees at once. A file that cannot be opened, or advice the
/// kernel refuses, leaves the cache as it was.
pub(crate) fn release_page_cache(path: &std::path::Path) {
    use std::os::fd::AsRawFd;
    let Ok(file) = std::fs::File::open(path) else {
        return;
    };
    // SAFETY: `file` is open for the whole call; offset and length 0 cover the
    // file, and the advice only drops clean pages: no data changes.
    unsafe {
        libc::posix_fadvise(file.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The daemon writes in this folder: one systemd did not hand it is another
    /// program's.
    #[test]
    fn only_delegated_cgroup_taken() {
        let below = |path: &str| std::path::Path::new(CGROUP_ROOT).join(path);
        for own in ["app.slice/big-search.service/main", "main"] {
            assert!(is_delegated(&below(own)), "{own}");
        }
        for own in [
            "",
            "app.slice/big-search.service",
            "app.slice/app-terminal.scope",
            "app.slice/main",
            "app.slice/big-search.service/other",
        ] {
            assert!(!is_delegated(&below(own)), "{own}");
        }
    }
}
