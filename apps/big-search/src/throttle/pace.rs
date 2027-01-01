//! How long the indexer rests, from the pressure the kernel reports, what the rest of
//! the machine uses, and the battery.

use super::own_cgroup_dir;
use std::io::Read;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// When the pressure was read and the delay it asks for, shared by the extraction
/// workers.
static PRESSURE: Mutex<Option<(Instant, Duration)>> = Mutex::new(None);

/// The windows of [`yield_for_pressure`], a second long, and of [`backfill_pace`], a
/// batch long.
static YIELD_TRAFFIC: Mutex<TrafficWindow> = Mutex::new(None);
static BATCH_TRAFFIC: Mutex<TrafficWindow> = Mutex::new(None);

/// When the window began, and the traffic until then.
type TrafficWindow = Option<(Instant, DiskTraffic)>;

/// A program that waits for the disk moves more: eight 4 KiB reads a second, which a disk
/// of 30 operations a second still gives it beside the indexer.
const OTHERS_IDLE_BYTES_PER_SECOND: f64 = 32768.0;

#[derive(Clone, Copy, Debug, PartialEq)]
struct Pressure {
    some: f64,
    full: f64,
}

fn parse_pressure(text: &str) -> Option<Pressure> {
    let mut some = None;
    let mut full = None;
    for line in text.lines() {
        let mut fields = line.split_ascii_whitespace();
        let kind = fields.next()?;
        if !matches!(kind, "some" | "full") {
            continue;
        }
        let value = fields
            .find_map(|field| field.strip_prefix("avg10="))?
            .parse::<f64>()
            .ok()?;
        if !value.is_finite() || !(0.0..=100.0).contains(&value) {
            return None;
        }
        let slot = if kind == "some" { &mut some } else { &mut full };
        if slot.replace(value).is_some() {
            return None;
        }
    }
    Some(Pressure {
        some: some?,
        full: full?,
    })
}

fn read_pressure(path: impl AsRef<std::path::Path>) -> Option<Pressure> {
    let mut text = String::new();
    std::fs::File::open(path)
        .ok()?
        .take(4097)
        .read_to_string(&mut text)
        .ok()?;
    if text.len() > 4096 {
        return None;
    }
    parse_pressure(&text)
}

/// Bytes moved to and from the disks since the boot, and those read by this process and
/// the programs it ran and waited for.
#[derive(Clone, Copy)]
struct DiskTraffic {
    read: u64,
    written: u64,
    own_read: u64,
}

impl DiskTraffic {
    fn parse(vmstat: &str, own: &str) -> Option<Self> {
        let counter = |text: &str, name: &str| -> Option<u64> {
            let value = text.lines().find_map(|line| line.strip_prefix(name))?;
            value.trim().parse().ok()
        };
        Some(Self {
            read: counter(vmstat, "pgpgin ")? * 1024,
            written: counter(vmstat, "pgpgout ")? * 1024,
            own_read: counter(own, "read_bytes:")?,
        })
    }

    fn others_since(self, earlier: Self, seconds: f64) -> OthersTraffic {
        let read = self.read.saturating_sub(earlier.read);
        let own_read = self.own_read.saturating_sub(earlier.own_read);
        let written = self.written.saturating_sub(earlier.written);
        OthersTraffic {
            read: read.saturating_sub(own_read) as f64 / seconds,
            written: written as f64 / seconds,
        }
    }
}

/// Bytes a second that other programs move. Every write counts as theirs: the kernel
/// attributes one when a page changes, not when it reaches the disk.
struct OthersTraffic {
    read: f64,
    written: f64,
}

/// Starts a new window and returns the others' traffic in the one that ended; `None` when
/// it is unknown.
fn renew(window: &Mutex<TrafficWindow>) -> Option<OthersTraffic> {
    let vmstat = std::fs::read_to_string("/proc/vmstat").ok()?;
    let own = std::fs::read_to_string("/proc/self/io").ok()?;
    let mut window = window.lock().unwrap_or_else(|poison| poison.into_inner());
    let now = DiskTraffic::parse(&vmstat, &own)?;
    let (at, earlier) = window.replace((Instant::now(), now))?;
    Some(now.others_since(earlier, at.elapsed().as_secs_f64()))
}

/// The machine's I/O pressure while other programs use the disks, for the wait before a
/// file. The limit is an amount and not a share of the traffic, which a program that waits
/// for small reads beside large ones hardly moves.
fn others_io() -> Option<Pressure> {
    let idle = renew(&YIELD_TRAFFIC)
        .is_some_and(|others| others.read + others.written < OTHERS_IDLE_BYTES_PER_SECOND);
    if idle {
        return None;
    }
    read_pressure("/proc/pressure/io")
}

/// The part of the `machine`'s I/O stall that other programs caused during a batch. Writes
/// without reads may be the batch's own, so of those only what exceeds the `own` stall counts.
fn others_stall(others: Option<OthersTraffic>, machine: f64, own: f64) -> f64 {
    match others {
        Some(others) if others.read + others.written < OTHERS_IDLE_BYTES_PER_SECOND => 0.0,
        Some(others) if others.read < OTHERS_IDLE_BYTES_PER_SECOND => (machine - own).max(0.0),
        Some(_) | None => machine,
    }
}

fn pressure_delay(memory: Option<Pressure>, io: Option<Pressure>) -> Duration {
    // The thresholds are a policy. Unknown pressure adds no delay.
    if memory.is_some_and(|p| p.full >= 2.0 || p.some >= 20.0) {
        Duration::from_millis(250)
    } else if io.is_some_and(|p| p.full >= 10.0 || p.some >= 50.0) {
        Duration::from_millis(100)
    } else {
        Duration::ZERO
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Load {
    Calm,
    Moderate,
    Busy,
    Heavy,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Signals {
    /// I/O stall of this service's own tasks (cgroup PSI, `some avg10`).
    own_io: f64,
    /// I/O stall of everything else ([`others_stall`], `some avg10`).
    others_io: f64,
    memory: Option<Pressure>,
    /// CPU the rest of the machine used while the batch ran, in logical CPUs.
    others_cores: f64,
    /// Physical cores this process may run on, and whether some carry two
    /// hardware threads (SMT); see [`topology`].
    cores: f64,
    smt: bool,
    workers: f64,
    on_battery: bool,
}

/// How much this service would be in the way where the unit's CPU weight cannot see it:
/// a shared SMT core, memory, disk and battery.
fn classify_load(signals: Signals) -> Load {
    let Signals {
        own_io,
        others_io,
        memory,
        others_cores,
        cores,
        smt,
        workers,
        on_battery,
    } = signals;
    let free_cores = cores - others_cores;
    if memory.is_some_and(|p| p.full >= 2.0 || p.some >= 20.0)
        || own_io >= 50.0
        || (smt && free_cores <= 0.0)
    {
        Load::Heavy
    } else if on_battery || own_io >= 20.0 || others_io >= 10.0 || (smt && free_cores < workers) {
        Load::Busy
    } else if own_io >= 5.0 || others_io >= 3.0 {
        Load::Moderate
    } else {
        Load::Calm
    }
}

/// Physical cores this process may run on, and whether any carries two hardware
/// threads; read once. A CPU whose topology cannot be read counts as a core of its own.
fn topology() -> (f64, bool) {
    static TOPOLOGY: std::sync::OnceLock<(f64, bool)> = std::sync::OnceLock::new();
    *TOPOLOGY.get_or_init(|| {
        // SAFETY: a zeroed cpu_set_t is a valid empty set; sched_getaffinity
        // writes at most size_of::<cpu_set_t>() bytes into it.
        let mut allowed: libc::cpu_set_t = unsafe { std::mem::zeroed() };
        // SAFETY: pid 0 is this thread; `allowed` is valid for the size passed.
        let read = unsafe {
            libc::sched_getaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &mut allowed)
        } == 0;
        let mut cores = std::collections::HashSet::new();
        let mut logical = 0usize;
        for cpu in 0..libc::CPU_SETSIZE as usize {
            // SAFETY: cpu < CPU_SETSIZE, the bit count of a cpu_set_t.
            if !(read && unsafe { libc::CPU_ISSET(cpu, &allowed) }) {
                continue;
            }
            logical += 1;
            let siblings = std::fs::read_to_string(format!(
                "/sys/devices/system/cpu/cpu{cpu}/topology/thread_siblings_list"
            ))
            .map_or_else(|_| cpu.to_string(), |list| list.trim().to_owned());
            cores.insert(siblings);
        }
        if logical == 0 {
            let cpus = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
            return (cpus as f64, false);
        }
        log::info!(
            "pacing for {} cores, {logical} hardware threads",
            cores.len()
        );
        (cores.len() as f64, logical > cores.len())
    })
}

/// The rest after a batch that took `work`: a duty cycle of 80 %, 50 % or 20 %, and a
/// fixed long rest under real pressure.
fn pause_after(work: Duration, load: Load) -> Duration {
    match load {
        Load::Calm => (work / 4).max(Duration::from_millis(50)),
        Load::Moderate => work.max(Duration::from_secs(1)),
        Load::Busy => (work * 4).max(Duration::from_secs(5)),
        Load::Heavy => Duration::from_secs(30),
    }
}

/// How long to rest after a batch, and the load that decided it. The duty cycle counts
/// only the CPU time in `work`, the wall time of the batch: at idle priority on a busy
/// machine most of it is waiting for a CPU, which disturbs nobody.
pub(crate) fn backfill_pace(work: Duration) -> (Load, Duration) {
    let cgroup = own_cgroup_dir();
    let own_io = cgroup
        .as_ref()
        .and_then(|dir| read_pressure(dir.join("io.pressure")))
        .map_or(0.0, |p| p.some);
    let machine_io = read_pressure("/proc/pressure/io").map_or(0.0, |p| p.some);
    let (cores, smt) = topology();
    let (others_cores, own_cpu) = window_usage(cgroup.as_deref());
    let load = classify_load(Signals {
        own_io,
        others_io: others_stall(renew(&BATCH_TRAFFIC), machine_io, own_io),
        memory: read_pressure("/proc/pressure/memory"),
        others_cores,
        cores,
        smt,
        workers: crate::content::default_workers() as f64,
        on_battery: on_battery(),
    });
    let used = own_cpu.map_or(work, |cpu| cpu.min(work));
    (load, pause_after(used, load))
}

/// The start of the window [`backfill_pace`] judges, with the busy CPU seconds of the
/// whole machine and of this cgroup until then.
static CPU_SAMPLE: Mutex<Option<(Instant, f64, f64)>> = Mutex::new(None);

/// Starts the window [`backfill_pace`] judges. Measured from the previous batch, the
/// first one after a quiet spell would average minutes of idle machine and run at full
/// speed under load.
pub(crate) fn begin_batch_window() {
    renew(&BATCH_TRAFFIC);
    // After a rest longer than the kernel's average, the pressure is the others' whatever
    // they moved in all that time.
    YIELD_TRAFFIC
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .take_if(|(at, _)| at.elapsed() > Duration::from_secs(10));
    let own = own_cgroup_dir();
    if let (Some(busy), Some(own)) = (
        machine_busy_seconds(),
        own.as_deref().and_then(cgroup_cpu_seconds),
    ) {
        *CPU_SAMPLE
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = Some((Instant::now(), busy, own));
    }
}

/// The cores the rest of the machine kept busy during the window, and the CPU time this
/// service used. Zero cores and no time without a window or a readable counter.
fn window_usage(cgroup: Option<&std::path::Path>) -> (f64, Option<Duration>) {
    let (Some(busy), Some(own)) = (machine_busy_seconds(), cgroup.and_then(cgroup_cpu_seconds))
    else {
        return (0.0, None);
    };
    let now = Instant::now();
    let mut sample = CPU_SAMPLE
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let previous = sample.replace((now, busy, own));
    let Some((then, busy_then, own_then)) = previous else {
        return (0.0, None);
    };
    let wall = now.duration_since(then).as_secs_f64();
    let own_used = (own - own_then).max(0.0);
    if wall <= 0.0 {
        return (0.0, None);
    }
    (
        (((busy - busy_then) - own_used) / wall).max(0.0),
        Some(Duration::from_secs_f64(own_used)),
    )
}

/// Busy CPU seconds of the whole machine, from the first line of `/proc/stat`: all but
/// idle and iowait. Guest time is already inside user and nice.
fn machine_busy_seconds() -> Option<f64> {
    let text = std::fs::read_to_string("/proc/stat").ok()?;
    let fields: Vec<u64> = text
        .lines()
        .next()?
        .strip_prefix("cpu ")?
        .split_ascii_whitespace()
        .map(|field| field.parse().ok())
        .collect::<Option<_>>()?;
    let [user, nice, system, _idle, _iowait, irq, softirq, steal, ..] = fields[..] else {
        return None;
    };
    // SAFETY: sysconf has no preconditions.
    let ticks = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    (ticks > 0).then(|| (user + nice + system + irq + softirq + steal) as f64 / ticks as f64)
}

/// CPU time used by everything in `cgroup`, in seconds (`usage_usec`).
fn cgroup_cpu_seconds(cgroup: &std::path::Path) -> Option<f64> {
    let text = std::fs::read_to_string(cgroup.join("cpu.stat")).ok()?;
    let usec: u64 = text
        .lines()
        .find_map(|line| line.strip_prefix("usage_usec "))?
        .trim()
        .parse()
        .ok()?;
    Some(usec as f64 / 1e6)
}

/// Whether the machine has a mains supply and none is plugged in. A desktop without a
/// mains entry is never on battery.
pub(crate) fn on_battery() -> bool {
    let Ok(supplies) = std::fs::read_dir("/sys/class/power_supply") else {
        return false;
    };
    let mut has_mains = false;
    for supply in supplies.flatten() {
        let path = supply.path();
        let read = |name| std::fs::read_to_string(path.join(name)).unwrap_or_default();
        if read("type").trim() != "Mains" {
            continue;
        }
        has_mains = true;
        if read("online").trim() == "1" {
            return false;
        }
    }
    has_mains
}

/// Waits briefly before an extraction while the kernel reports contention. The wait is
/// finite, so indexing always advances.
pub(crate) fn yield_for_pressure() {
    let delay = {
        let mut sample = PRESSURE.lock().unwrap_or_else(|poison| poison.into_inner());
        if sample
            .as_ref()
            .is_none_or(|(at, _)| at.elapsed() >= Duration::from_secs(1))
        {
            *sample = Some((
                Instant::now(),
                pressure_delay(read_pressure("/proc/pressure/memory"), others_io()),
            ));
        }
        sample.as_ref().map_or(Duration::ZERO, |(_, delay)| *delay)
    };
    // The lock is released before the wait.
    if !delay.is_zero() {
        std::thread::sleep(delay);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_ten_second_pressure_averages() {
        let p = parse_pressure("some avg10=21.5 avg60=0 total=999\nfull avg10=2.5 total=123\n")
            .unwrap();
        assert_eq!(
            p,
            Pressure {
                some: 21.5,
                full: 2.5
            }
        );
        assert_eq!(pressure_delay(Some(p), None), Duration::from_millis(250));
    }

    #[test]
    fn own_reads_left_out() {
        // KiB the machine read and wrote, then what this process read.
        let traffic = |read, written, own_read: u64| {
            let vmstat = format!("pgpgin {read}\npgpgout {written}\n");
            let io = format!("read_bytes: {}\n", own_read * 1024);
            DiskTraffic::parse(&vmstat, &io).expect("counters")
        };
        let earlier = traffic(1000, 1000, 100);
        let others = |read, written, own| {
            let others = traffic(read, written, own).others_since(earlier, 2.0);
            [others.read, others.written].map(|bytes| bytes / 1024.0)
        };
        assert_eq!(others(1000, 1000, 100), [0.0, 0.0], "quiet disk");
        assert_eq!(others(1300, 1000, 400), [0.0, 0.0], "own reads");
        assert_eq!(others(1400, 1000, 200), [150.0, 0.0], "others read");
        assert_eq!(others(1300, 1150, 400), [0.0, 75.0], "a write");
    }

    #[test]
    fn stall_blamed_by_traffic() {
        let stall = |read, written| others_stall(Some(OthersTraffic { read, written }), 25.0, 20.0);
        assert_eq!(stall(0.0, 0.0), 0.0, "nobody else");
        assert_eq!(stall(0.0, 2e6), 5.0, "writes, maybe the batch's own");
        assert_eq!(stall(40_000.0, 0.0), 25.0, "a program that reads");
        assert_eq!(others_stall(None, 25.0, 20.0), 25.0, "unknown traffic");
        assert_eq!(
            others_stall(
                Some(OthersTraffic {
                    read: 0.0,
                    written: 2e6
                }),
                10.0,
                20.0
            ),
            0.0,
            "own stall above the machine's"
        );
    }

    #[test]
    fn load_class_follows_signals() {
        let calm = Pressure {
            some: 1.0,
            full: 0.0,
        };
        let contended = Pressure {
            some: 30.0,
            full: 5.0,
        };
        let idle = Signals {
            memory: Some(calm),
            cores: 4.0,
            smt: true,
            workers: 2.0,
            ..Signals::default()
        };
        let with = |others_cores: f64, signals: Signals| Signals {
            others_cores,
            ..signals
        };
        assert_eq!(classify_load(idle), Load::Calm);
        assert_eq!(classify_load(Signals::default()), Load::Calm);
        assert_eq!(
            classify_load(Signals {
                on_battery: true,
                ..idle
            }),
            Load::Busy
        );
        assert_eq!(
            classify_load(Signals {
                memory: Some(contended),
                ..idle
            }),
            Load::Heavy
        );
        assert_eq!(
            classify_load(Signals {
                others_io: 12.0,
                ..idle
            }),
            Load::Busy
        );
        // One busy program leaves three free cores for two workers.
        assert_eq!(classify_load(with(1.0, idle)), Load::Calm);
        // Two and a half leave one and a half: a worker would share a core.
        assert_eq!(classify_load(with(2.5, idle)), Load::Busy);
        // Every core busy: each worker would share one.
        assert_eq!(classify_load(with(4.0, idle)), Load::Heavy);
        // Without SMT, a worker takes no more of a program's CPU than the unit's weight
        // gives it.
        let no_smt = Signals { smt: false, ..idle };
        assert_eq!(classify_load(with(4.0, no_smt)), Load::Calm);
        // One SMT core and one worker: background noise already shares it.
        let one_core = Signals {
            cores: 1.0,
            workers: 1.0,
            ..idle
        };
        assert_eq!(classify_load(with(0.3, one_core)), Load::Busy);
    }

    #[test]
    fn backfill_rest_scales_with_load() {
        let work = Duration::from_secs(2);
        assert_eq!(pause_after(work, Load::Calm), Duration::from_millis(500));
        assert_eq!(pause_after(work, Load::Moderate), work);
        assert_eq!(pause_after(work, Load::Busy), Duration::from_secs(8));
        assert_eq!(pause_after(work, Load::Heavy), Duration::from_secs(30));
        // An empty batch still rests, so the kernel notices the other programs.
        assert_eq!(
            pause_after(Duration::ZERO, Load::Calm),
            Duration::from_millis(50)
        );
    }

    #[test]
    fn rejects_incomplete_duplicate_or_nonfinite_pressure() {
        for text in [
            "",
            "some avg10=0",
            "some avg10=NaN\nfull avg10=1",
            "some avg10=-1\nfull avg10=1",
            "some avg10=101\nfull avg10=1",
            "some avg10=1\nsome avg10=2\nfull avg10=0",
        ] {
            assert!(parse_pressure(text).is_none(), "{text}");
        }
    }

    #[test]
    fn unknown_pressure_keeps_progress_moving() {
        assert_eq!(pressure_delay(None, None), Duration::ZERO);
        assert_eq!(
            pressure_delay(
                None,
                Some(Pressure {
                    some: 50.0,
                    full: 1.0
                })
            ),
            Duration::from_millis(100)
        );
        assert_eq!(
            pressure_delay(
                Some(Pressure {
                    some: 100.0,
                    full: 100.0
                }),
                None
            ),
            Duration::from_millis(250)
        );
    }
}
