//! How much memory messages may take, by default in proportion to the device's
//!
//! What is queued for a client that is slow, or offline for long, has to end
//! somewhere, and a limit that suits a gateway is more than all the memory of a
//! small device. There, the kernel first drops the pages of programs, which it
//! then reads from the flash again and again: the whole device comes to a halt
//! long before anything is killed. So what is not configured depends on the RAM.

use crate::config::BrokerConfig;
use crate::config::MQTT_MAX_PAYLOAD;
use std::path::Path;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tracing::info;
use tracing::warn;

const KIB: u64 = 1024;
const MIB: u64 = 1024 * KIB;

/// What is assumed where the RAM is not known: systems other than Linux, none
/// of which are small
const UNKNOWN_RAM: u64 = 8 * 1024 * MIB;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Limits {
    /// Bytes queued for an MQTT session; `usize::MAX` for no limit
    pub session: usize,
    /// Bytes queued for all MQTT sessions; `usize::MAX` for no limit
    pub sessions: usize,
    /// Bytes waiting to be sent to a NATS client
    pub pending: usize,
    /// Bytes queued for JetStream beyond which publishers wait
    pub storing: usize,
    /// Bytes of new records that each journal keeps in RAM
    pub recent: u64,
    /// The most that a connection reads at a time
    pub read: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Limits::for_ram(UNKNOWN_RAM)
    }
}

impl Limits {
    fn for_ram(ram: u64) -> Limits {
        let session = (ram / 64).clamp(256 * KIB, 16 * MIB);
        Limits {
            session: session as usize,
            sessions: size((ram / 32).max(512 * KIB)),
            pending: (ram / 64).clamp(512 * KIB, 16 * MIB) as usize,
            storing: (ram / 64).clamp(256 * KIB, 4 * MIB) as usize,
            recent: (ram / 64).clamp(256 * KIB, 4 * MIB),
            read: (session / 64).clamp(4 * KIB, 64 * KIB) as usize,
        }
    }

    /// The limits of this device, and those that are configured
    pub fn new(config: &BrokerConfig) -> Limits {
        let ram = ram();
        let limits = Limits::for_ram(ram.unwrap_or(UNKNOWN_RAM)).configured(config);
        if let (Some(ram), true) = (ram, config.mqtt.is_some()) {
            limits.report(ram);
        }
        limits
    }

    fn configured(mut self, config: &BrokerConfig) -> Limits {
        self.pending = config.max_pending.unwrap_or(self.pending);
        if let Some(mqtt) = &config.mqtt {
            if let Some(session) = mqtt.max_queued_bytes {
                self.session = session;
                // A session may have what it was given. No limit for one is not
                // meant to take the last one away
                if session != usize::MAX {
                    self.sessions = self.sessions.max(session);
                }
            }
            self.sessions = mqtt.max_total_queued_bytes.unwrap_or(self.sessions);
        }
        self
    }

    fn report(&self, ram: u64) {
        let show = |bytes: usize| match bytes {
            usize::MAX => "none".to_string(),
            bytes => format!("{bytes} bytes"),
        };
        info!(
            "Limits of the MQTT queues: {} for a session, {} for all of them, with {} MiB of memory",
            show(self.session),
            show(self.sessions),
            ram / MIB
        );
        // They take about three times as much
        if self.sessions as u64 > ram / 8 {
            warn!(
                "The messages queued for MQTT sessions may take more memory than there is: \
                 lower max_queued_bytes or max_total_queued_bytes"
            );
        }
    }
}

/// The largest MQTT packet to accept, unless configured: a client that sends a
/// larger one would take most of the memory with it
#[cfg(feature = "service")]
pub(crate) fn max_packet_size() -> usize {
    packet_size_for(ram().unwrap_or(UNKNOWN_RAM))
}

#[cfg_attr(not(feature = "service"), allow(dead_code))]
fn packet_size_for(ram: u64) -> usize {
    size(ram / 8).clamp(MIB as usize, MQTT_MAX_PAYLOAD)
}

fn size(bytes: u64) -> usize {
    usize::try_from(bytes).unwrap_or(usize::MAX)
}

/// The memory that the broker can use: that of the device, or of its container
/// or service if that has less. `None` where it is not known.
fn ram() -> Option<u64> {
    let device = total(&std::fs::read_to_string("/proc/meminfo").ok()?)?;
    let cgroup = std::fs::read_to_string("/proc/self/cgroup")
        .ok()
        .and_then(|groups| cgroup_limit(&groups, Path::new("/sys/fs/cgroup")));
    Some(cgroup.map_or(device, |limit| limit.min(device)))
}

/// `MemTotal` of /proc/meminfo, in bytes
fn total(meminfo: &str) -> Option<u64> {
    let line = meminfo.lines().find_map(|l| l.strip_prefix("MemTotal:"))?;
    let kib: u64 = line.split_whitespace().next()?.parse().ok()?;
    Some(kib * KIB).filter(|bytes| *bytes > 0)
}

/// The lowest memory limit of the control group in /proc/self/cgroup and those
/// around it
fn cgroup_limit(groups: &str, root: &Path) -> Option<u64> {
    let limits = groups.lines().flat_map(|line| {
        let mut parts = line.splitn(3, ':').skip(1);
        let controllers = parts.next().unwrap_or_default();
        let group = parts.next().unwrap_or_default().trim_start_matches('/');
        let (root, file) = match controllers {
            "" => (root.to_owned(), "memory.max"),
            _ if controllers.split(',').any(|c| c == "memory") => {
                (root.join("memory"), "memory.limit_in_bytes")
            }
            _ => return Vec::new(),
        };
        let within = root.join(group);
        within
            .ancestors()
            .take_while(|dir| dir.starts_with(&root))
            // "max", or a huge number with version 1, is no limit
            .filter_map(|dir| {
                std::fs::read_to_string(dir.join(file))
                    .ok()?
                    .trim()
                    .parse()
                    .ok()
            })
            .collect::<Vec<u64>>()
    });
    limits.min()
}

/// What the queues of all MQTT sessions hold together, give or take a
/// [step](Budget::step) for each
pub(crate) struct Budget {
    limit: usize,
    used: AtomicUsize,
}

impl Budget {
    pub fn new(limit: usize) -> Budget {
        Budget {
            limit,
            used: AtomicUsize::new(0),
        }
    }

    /// Whether there is room for `size` more bytes, for a session that has
    /// `queued` already.
    ///
    /// Sessions whose clients are offline leave a quarter to the others. And
    /// a connected client can always have a few messages waiting: it goes on,
    /// if slower, whatever is queued for others.
    #[inline]
    pub fn has_room(&self, online: bool, queued: usize, size: usize) -> bool {
        if self.limit == usize::MAX {
            return true;
        }
        let limit = match online {
            true if queued == 0 || queued.saturating_add(size) <= self.reserve() => return true,
            true => self.limit,
            false => self.limit - self.limit / 4,
        };
        match self.used.load(Ordering::Relaxed) {
            0 => true,
            used => used.saturating_add(size) <= limit,
        }
    }

    fn reserve(&self) -> usize {
        (self.limit / 32).min(64 * KIB as usize)
    }

    /// By how much a session has to change what it takes before that is
    /// counted. All connections share the counter: changing it with each
    /// message took a third of the throughput on four cores.
    fn step(&self) -> usize {
        (self.limit / 256).clamp(1, 64 * KIB as usize)
    }

    /// What was counted as `old` bytes takes `new` now
    fn change(&self, old: usize, new: usize) {
        // Wraps around where it shrinks, as intended
        self.used
            .fetch_add(new.wrapping_sub(old), Ordering::Relaxed);
    }

    #[cfg(test)]
    pub fn used(&self) -> usize {
        self.used.load(Ordering::Relaxed)
    }
}

/// What one session takes of a [Budget], given back when it is dropped
pub(crate) struct Share {
    budget: Arc<Budget>,
    counted: AtomicUsize,
    /// See [Budget::step]
    step: usize,
}

impl Share {
    pub fn new(budget: Arc<Budget>) -> Share {
        Share {
            step: budget.step(),
            budget,
            counted: AtomicUsize::new(0),
        }
    }

    pub fn budget(&self) -> &Budget {
        &self.budget
    }

    /// The session takes so many bytes now
    #[inline]
    pub fn set(&self, bytes: usize) {
        let counted = self.counted.load(Ordering::Relaxed);
        // A session with an empty queue takes nothing, or many of them would
        // add up
        let emptied = bytes == 0 && counted > 0;
        if emptied || bytes.abs_diff(counted) >= self.step {
            let before = self.counted.swap(bytes, Ordering::Relaxed);
            self.budget.change(before, bytes);
        }
    }
}

impl Drop for Share {
    fn drop(&mut self) {
        self.set(0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KIB: usize = 1024;
    const MIB: usize = 1024 * KIB;

    fn for_mib(ram: u64) -> Limits {
        Limits::for_ram(ram * super::MIB)
    }

    #[test]
    fn the_defaults_follow_the_ram() {
        // A Luckfox Pico, of whose 64 MiB Linux gets 33
        let limits = for_mib(33);
        assert_eq!(limits.session, 528 * KIB);
        assert_eq!(limits.sessions, 1056 * KIB);
        assert_eq!(limits.pending, 528 * KIB);
        assert_eq!(limits.read, 8448);
        assert_eq!(packet_size_for(33 * super::MIB), 4224 * KIB);

        assert_eq!(for_mib(256).session, 4 * MIB);
        assert_eq!(for_mib(256).sessions, 8 * MIB);

        let large = Limits {
            session: 16 * MIB,
            sessions: 32 * MIB,
            pending: 16 * MIB,
            storing: 4 * MIB,
            recent: 4 * super::MIB,
            read: 64 * KIB,
        };
        assert_eq!(for_mib(1024), large);
        // From there on, only the sum grows
        let sessions = 256 * MIB;
        assert_eq!(for_mib(8192), Limits { sessions, ..large });
        assert_eq!(packet_size_for(4096 * super::MIB), MQTT_MAX_PAYLOAD);
    }

    #[test]
    fn there_is_a_least_however_little_ram_there_is() {
        let limits = for_mib(1);
        assert_eq!(limits.session, 256 * KIB);
        assert_eq!(limits.sessions, 512 * KIB);
        assert_eq!(limits.read, 4 * KIB);
        assert_eq!(packet_size_for(super::MIB), MIB);
    }

    #[test]
    fn what_is_configured_goes_first() {
        let limits = |mqtt: &str| {
            let config: BrokerConfig = format!("max_pending: 1MB\nmqtt {{ {mqtt} }}")
                .parse()
                .unwrap();
            let limits = for_mib(64).configured(&config);
            assert_eq!(limits.pending, MIB);
            (limits.session, limits.sessions)
        };
        assert_eq!(limits(""), (MIB, 2 * MIB));
        assert_eq!(limits("max_queued_bytes: 5000"), (5000, 2 * MIB));
        // One session may have what it was given
        assert_eq!(limits("max_queued_bytes: 9000000"), (9_000_000, 9_000_000));
        assert_eq!(limits("max_queued_bytes: 0"), (usize::MAX, 2 * MIB));
        assert_eq!(limits("max_total_queued_bytes: 7000"), (MIB, 7000));
        assert_eq!(limits("max_total_queued_bytes: 0"), (MIB, usize::MAX));
    }

    #[test]
    fn reads_the_ram_of_the_device() {
        let meminfo = "MemTotal:          33820 kB\nMemFree:            1532 kB\n";
        assert_eq!(total(meminfo), Some(33820 * 1024));
        assert_eq!(total("MemFree: 1 kB\n"), None);
        assert_eq!(total("MemTotal: much\n"), None);
    }

    #[test]
    fn a_container_or_service_may_have_less() {
        let dir = tempfile::tempdir().unwrap();
        let write = |path: &str, text: &str| {
            let path = dir.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        write("system.slice/memory.max", "50000000\n");
        write("system.slice/tedge.service/memory.max", "max\n");
        write("user.slice/memory.max", "max\n");
        write("memory/box/memory.limit_in_bytes", "30000000\n");
        write("memory/memory.limit_in_bytes", "9223372036854771712\n");
        let limit = |groups| cgroup_limit(groups, dir.path());
        assert_eq!(limit("0::/system.slice/tedge.service\n"), Some(50_000_000));
        assert_eq!(limit("0::/system.slice\n"), Some(50_000_000));
        assert_eq!(limit("0::/user.slice\n"), None);
        assert_eq!(limit("0::/\n"), None);
        let old = "3:cpu,cpuacct:/box\n2:memory:/box/inner\n0::/\n";
        assert_eq!(limit(old), Some(30_000_000));
        assert_eq!(limit("rubbish"), None);
    }

    #[test]
    fn offline_sessions_leave_room_for_the_others() {
        let budget = Budget::new(1000);
        // One message always fits
        assert!(budget.has_room(false, 0, 5000));
        budget.change(0, 700);
        assert!(budget.has_room(false, 0, 50));
        assert!(!budget.has_room(false, 0, 51));
        assert!(budget.has_room(true, 100, 300));
        assert!(!budget.has_room(true, 100, 301));
        budget.change(0, 300);
        // A connected client goes on, with a little
        assert!(budget.has_room(true, 0, 5000));
        assert!(budget.has_room(true, 21, 10));
        assert!(!budget.has_room(true, 22, 10));
        budget.change(300, 100);
        assert_eq!(budget.used(), 800);
        budget.change(800, 0);
        assert_eq!(budget.used(), 0);
    }

    #[test]
    fn a_session_counts_what_it_takes_in_steps() {
        let budget = Arc::new(Budget::new(256 * 100));
        let (one, other) = (Share::new(budget.clone()), Share::new(budget.clone()));
        one.set(99);
        assert_eq!(budget.used(), 0);
        one.set(150);
        other.set(1000);
        assert_eq!(budget.used(), 1150);
        one.set(51);
        assert_eq!(budget.used(), 1150);
        // Nothing is left of an empty queue
        one.set(0);
        assert_eq!(budget.used(), 1000);
        drop(other);
        assert_eq!(budget.used(), 0);
    }
}
