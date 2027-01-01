//! The hold: while a guard is on in the settings and Windows reports its condition (a metered
//! connection, Battery saver), no download starts and running ones go back to the queue. A
//! download that fails while Windows reports no connection to its server waits for that one.

use super::*;
#[cfg(test)]
use std::sync::atomic::{AtomicU64, AtomicUsize};
use windows_sys::Win32::{
    NetworkManagement::IpHelper::GetNetworkConnectivityHint,
    Networking::WinSock::{
        NetworkConnectivityCostHintFixed, NetworkConnectivityCostHintVariable,
        NetworkConnectivityLevelHintLocalAccess, NetworkConnectivityLevelHintNone,
        NL_NETWORK_CONNECTIVITY_HINT,
    },
    System::Power::{
        GetSystemPowerStatus, SetThreadExecutionState, ES_CONTINUOUS, ES_SYSTEM_REQUIRED,
        SYSTEM_POWER_STATUS,
    },
};

/// How often the sensors are read again while the guards stay as they are.
pub(super) const HOLD_POLL: Duration = Duration::from_secs(15);

/// How long a server that could not be reached is left alone while Windows reports no connection
/// to it. The report can be wrong (behind some proxies and tunnels), so it is tried again.
const UNREACHABLE_RETRY: Duration = Duration::from_secs(60);

/// How long the computer is kept awake for a server that is out of reach: longer than a router
/// takes to start again. A computer that slept goes on with the download once it is connected.
const AWAKE_OUT_OF_REACH: Duration = Duration::from_secs(15 * 60);

/// How far the connection of the computer goes, and how far a source needs it to go.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Reach {
    /// Lets a test take a server on this computer for one out of reach.
    #[cfg(test)]
    Nothing,
    ThisComputer,
    LocalNetwork,
    Internet,
}

/// What the machine reports, and the request to it to stay awake. The engine asks Windows; tests
/// answer for it.
pub(super) trait Sensors: Send {
    fn connection_is_metered(&mut self) -> bool;
    fn battery_saver_is_on(&mut self) -> bool;
    fn reach(&mut self) -> Reach;
    /// The request belongs to the thread that makes it; the display may still sleep.
    fn keep_awake(&mut self, wanted: bool);
    fn now(&self) -> Instant {
        Instant::now()
    }
}

pub(super) struct WindowsSensors;

impl Sensors for WindowsSensors {
    fn connection_is_metered(&mut self) -> bool {
        connectivity_hint().is_some_and(|hint| hint_is_metered(&hint))
    }

    /// `SystemStatusFlag` is 1 while Battery saver is on, at whatever charge level the user
    /// chose in Windows for it to start.
    fn battery_saver_is_on(&mut self) -> bool {
        let mut status: SYSTEM_POWER_STATUS = unsafe { std::mem::zeroed() };
        let read = unsafe { GetSystemPowerStatus(&mut status) } != 0;
        read && status.SystemStatusFlag == 1
    }

    fn reach(&mut self) -> Reach {
        connectivity_hint().map_or(Reach::Internet, |hint| hint_reach(&hint))
    }

    fn keep_awake(&mut self, wanted: bool) {
        unsafe {
            SetThreadExecutionState(if wanted {
                ES_CONTINUOUS | ES_SYSTEM_REQUIRED
            } else {
                ES_CONTINUOUS
            });
        }
    }
}

fn connectivity_hint() -> Option<NL_NETWORK_CONNECTIVITY_HINT> {
    let mut hint: NL_NETWORK_CONNECTIVITY_HINT = unsafe { std::mem::zeroed() };
    let error = unsafe { GetNetworkConnectivityHint(&mut hint) };
    (error == 0).then_some(hint)
}

/// A level that Windows does not know, or keeps to itself, says nothing against a connection.
fn hint_reach(hint: &NL_NETWORK_CONNECTIVITY_HINT) -> Reach {
    if hint.ConnectivityLevel == NetworkConnectivityLevelHintNone {
        Reach::ThisComputer
    } else if hint.ConnectivityLevel == NetworkConnectivityLevelHintLocalAccess {
        Reach::LocalNetwork
    } else {
        Reach::Internet
    }
}

/// The connection the server of `url` needs, as far as its name or address tells.
fn source_reach(url: &str) -> Reach {
    let Ok(url) = Url::parse(url) else {
        return Reach::Internet;
    };
    let (this_computer, local) = match url.host() {
        Some(url::Host::Domain(name)) => {
            let name = name.trim_end_matches('.').to_ascii_lowercase();
            (
                name == "localhost" || name.ends_with(".localhost"),
                !name.contains('.') || name.ends_with(".local"),
            )
        }
        Some(url::Host::Ipv4(address)) => ipv4_reach(address),
        Some(url::Host::Ipv6(address)) => match address.to_ipv4_mapped() {
            Some(address) => ipv4_reach(address),
            // fc00::/7 are the private addresses and fe80::/10 those of the link.
            None => (
                address.is_loopback(),
                address.segments()[0] & 0xfe00 == 0xfc00
                    || address.segments()[0] & 0xffc0 == 0xfe80,
            ),
        },
        None => (false, false),
    };
    if this_computer {
        Reach::ThisComputer
    } else if local {
        Reach::LocalNetwork
    } else {
        Reach::Internet
    }
}

/// Whether an address is of this computer and whether it is of the local network.
fn ipv4_reach(address: std::net::Ipv4Addr) -> (bool, bool) {
    (
        address.is_loopback(),
        address.is_private() || address.is_link_local(),
    )
}

/// A fixed or variable cost, roaming and a used-up data allowance each mean a metered connection.
fn hint_is_metered(hint: &NL_NETWORK_CONNECTIVITY_HINT) -> bool {
    hint.ConnectivityCost == NetworkConnectivityCostHintFixed
        || hint.ConnectivityCost == NetworkConnectivityCostHintVariable
        || hint.Roaming != 0
        || hint.OverDataLimit != 0
}

/// A sensor is read only for a guard that is on.
pub(super) fn hold_for(settings: &Settings, sensors: &mut dyn Sensors) -> Hold {
    Hold {
        metered: settings.pause_on_metered && sensors.connection_is_metered(),
        battery_saver: settings.pause_on_battery_saver && sensors.battery_saver_is_on(),
        offline: false,
    }
}

/// A server that a download failed to reach while Windows reported no connection to it.
struct OutOfReach {
    /// The connection it needs.
    needed: Reach,
    /// When the first of the downloads that wait for it failed to reach it.
    since: Instant,
    /// When it is tried again all the same.
    retry_at: Instant,
}

impl OutOfReach {
    fn keeps_awake(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.since) < AWAKE_OUT_OF_REACH
    }
}

/// Keeps the last reading between polls.
pub(super) struct HoldMonitor {
    sensors: Box<dyn Sensors>,
    interval: Duration,
    /// Which guards were on at the last reading, and when it was taken.
    read: Option<((bool, bool), Instant)>,
    hold: Hold,
    /// By host, until the connection is back, the server sends something or no download waits for
    /// it any longer.
    unreachable: HashMap<String, OutOfReach>,
}

impl HoldMonitor {
    pub(super) fn new(sensors: Box<dyn Sensors>, interval: Duration) -> Self {
        Self {
            sensors,
            interval,
            read: None,
            hold: Hold::default(),
            unreachable: HashMap::new(),
        }
    }

    /// Whether Windows reports no connection to the server of `url`, which a download just failed
    /// to reach. The downloads from it then wait until the connection is back.
    pub(super) fn out_of_reach(&mut self, url: &str) -> bool {
        let needed = source_reach(url);
        if needed <= self.sensors.reach() {
            return false;
        }
        let now = self.sensors.now();
        let server = self.unreachable.entry(job_host(url)).or_insert(OutOfReach {
            needed,
            since: now,
            retry_at: now,
        });
        server.retry_at = now + UNREACHABLE_RETRY;
        true
    }

    /// Whether a download from `url` waits for the connection to its server.
    pub(super) fn waits(&self, url: &str) -> bool {
        self.server(url)
            .is_some_and(|server| server.retry_at > self.sensors.now())
    }

    fn server(&self, url: &str) -> Option<&OutOfReach> {
        if self.unreachable.is_empty() {
            return None;
        }
        self.unreachable.get(&job_host(url))
    }

    /// Lets the downloads from `url` try the connection now: the user asks for it, or the server
    /// has just sent something.
    pub(super) fn try_again(&mut self, url: &str) {
        if !self.unreachable.is_empty() {
            self.unreachable.remove(&job_host(url));
        }
    }

    /// Forgets the servers that none of the downloads from `urls`, which run or wait, needs: a
    /// failure to reach one of them later begins another outage.
    pub(super) fn keep_waited_for<'a>(&mut self, urls: impl Iterator<Item = &'a str>) {
        if !self.unreachable.is_empty() {
            let hosts = urls.map(job_host).collect::<BTreeSet<_>>();
            self.unreachable.retain(|host, _| hosts.contains(host));
        }
    }

    /// Whether the computer stays awake for a download from `url` that runs. An attempt at a
    /// server that has long been out of reach would keep it awake once a minute, for ever.
    pub(super) fn keeps_awake_for(&self, url: &str) -> bool {
        self.server(url)
            .is_none_or(|server| server.keeps_awake(self.sensors.now()))
    }

    /// Whether the computer stays awake for a server that is waited for.
    pub(super) fn keeps_awake(&self) -> bool {
        let now = self.sensors.now();
        self.unreachable
            .values()
            .any(|server| server.retry_at > now && server.keeps_awake(now))
    }

    /// Asks the computer to stay awake, or lets it sleep again.
    pub(super) fn keep_awake(&mut self, wanted: bool) {
        self.sensors.keep_awake(wanted);
    }

    /// The hold now. The sensors are read at the first call, when `interval` has passed since the
    /// last reading and when a guard was switched on or off since then; the connection only while
    /// a server is out of reach.
    pub(super) fn current(&mut self, settings: &Settings) -> Hold {
        let guards = (settings.pause_on_metered, settings.pause_on_battery_saver);
        let now = self.sensors.now();
        if self.read.is_none_or(|(read_for, at)| {
            read_for != guards || now.saturating_duration_since(at) >= self.interval
        }) {
            self.hold = hold_for(settings, self.sensors.as_mut());
            self.read = Some((guards, now));
            if !self.unreachable.is_empty() {
                let reach = self.sensors.reach();
                self.unreachable.retain(|_, server| server.needed > reach);
            }
        }
        self.hold.offline = self
            .unreachable
            .values()
            .any(|server| server.retry_at > now);
        self.hold
    }
}

/// Sensors a test sets by hand; each read of a sensor is counted.
#[cfg(test)]
#[derive(Clone, Default)]
pub(super) struct FakeSensors {
    pub(super) metered: Arc<AtomicBool>,
    pub(super) battery_saver: Arc<AtomicBool>,
    /// The connection is gone; without it the internet is within reach.
    pub(super) disconnected: Arc<AtomicBool>,
    /// Not even a server on this computer is within reach.
    pub(super) cut_off: Arc<AtomicBool>,
    /// The engine asks the computer to stay awake.
    pub(super) awake: Arc<AtomicBool>,
    /// How many seconds more have passed than the clock says.
    pub(super) passed: Arc<AtomicU64>,
    pub(super) metered_reads: Arc<AtomicUsize>,
    pub(super) battery_saver_reads: Arc<AtomicUsize>,
}

#[cfg(test)]
impl FakeSensors {
    pub(super) fn pass(&self, time: Duration) {
        self.passed.fetch_add(time.as_secs(), Ordering::AcqRel);
    }
}

#[cfg(test)]
impl Sensors for FakeSensors {
    fn connection_is_metered(&mut self) -> bool {
        self.metered_reads.fetch_add(1, Ordering::AcqRel);
        self.metered.load(Ordering::Acquire)
    }

    fn battery_saver_is_on(&mut self) -> bool {
        self.battery_saver_reads.fetch_add(1, Ordering::AcqRel);
        self.battery_saver.load(Ordering::Acquire)
    }

    fn reach(&mut self) -> Reach {
        if self.cut_off.load(Ordering::Acquire) {
            Reach::Nothing
        } else if self.disconnected.load(Ordering::Acquire) {
            Reach::ThisComputer
        } else {
            Reach::Internet
        }
    }

    fn keep_awake(&mut self, wanted: bool) {
        self.awake.store(wanted, Ordering::Release);
    }

    fn now(&self) -> Instant {
        Instant::now() + Duration::from_secs(self.passed.load(Ordering::Acquire))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::Networking::WinSock::{
        NetworkConnectivityCostHintUnknown, NetworkConnectivityCostHintUnrestricted,
        NetworkConnectivityLevelHintConstrainedInternetAccess, NetworkConnectivityLevelHintHidden,
        NetworkConnectivityLevelHintInternetAccess, NetworkConnectivityLevelHintUnknown,
    };

    fn guards(metered: bool, battery_saver: bool) -> Settings {
        Settings {
            pause_on_metered: metered,
            pause_on_battery_saver: battery_saver,
            ..Settings::default()
        }
    }

    fn sensors(metered: bool, battery_saver: bool) -> FakeSensors {
        let sensors = FakeSensors::default();
        sensors.metered.store(metered, Ordering::Release);
        sensors
            .battery_saver
            .store(battery_saver, Ordering::Release);
        sensors
    }

    fn reads(counter: &Arc<AtomicUsize>) -> usize {
        counter.load(Ordering::Acquire)
    }

    #[test]
    fn a_guard_holds_only_while_it_is_on_and_its_condition_is_reported() {
        // (metered guard, battery saver guard, metered, battery saver) -> hold
        for (settings, metered, saver, expected) in [
            ((false, false), true, true, (false, false)),
            ((true, false), true, true, (true, false)),
            ((false, true), true, true, (false, true)),
            ((true, true), true, true, (true, true)),
            ((true, true), false, true, (false, true)),
            ((true, true), true, false, (true, false)),
            ((true, true), false, false, (false, false)),
            ((true, false), false, true, (false, false)),
            ((false, true), true, false, (false, false)),
        ] {
            let hold = hold_for(
                &guards(settings.0, settings.1),
                &mut sensors(metered, saver),
            );
            assert_eq!(
                (hold.metered, hold.battery_saver),
                expected,
                "guards {settings:?}, metered {metered}, battery saver {saver}"
            );
            assert_eq!(hold.is_active(), expected.0 || expected.1);
        }
    }

    #[test]
    fn a_sensor_is_not_read_for_a_guard_that_is_off() {
        let fake = sensors(true, true);
        hold_for(&guards(true, false), &mut fake.clone());
        assert_eq!(
            (reads(&fake.metered_reads), reads(&fake.battery_saver_reads)),
            (1, 0)
        );
        hold_for(&guards(false, true), &mut fake.clone());
        assert_eq!(
            (reads(&fake.metered_reads), reads(&fake.battery_saver_reads)),
            (1, 1)
        );
    }

    #[test]
    fn the_monitor_keeps_its_reading_until_the_interval_passes() {
        let fake = sensors(true, false);
        let mut monitor = HoldMonitor::new(Box::new(fake.clone()), Duration::from_secs(3600));
        let settings = guards(true, false);
        assert!(monitor.current(&settings).metered);

        fake.metered.store(false, Ordering::Release);
        assert!(
            monitor.current(&settings).metered,
            "kept within the interval"
        );
        assert_eq!(reads(&fake.metered_reads), 1);

        let mut monitor = HoldMonitor::new(Box::new(fake.clone()), Duration::ZERO);
        fake.metered.store(true, Ordering::Release);
        assert!(monitor.current(&settings).metered);
        fake.metered.store(false, Ordering::Release);
        assert!(!monitor.current(&settings).metered, "read again once due");
    }

    #[test]
    fn switching_a_guard_on_reads_its_sensor_at_once() {
        let fake = sensors(false, true);
        let mut monitor = HoldMonitor::new(Box::new(fake.clone()), Duration::from_secs(3600));
        assert!(!monitor.current(&guards(false, false)).is_active());
        assert_eq!(reads(&fake.battery_saver_reads), 0);

        assert!(monitor.current(&guards(false, true)).battery_saver);
        assert_eq!(reads(&fake.battery_saver_reads), 1);

        assert!(
            !monitor.current(&guards(false, false)).is_active(),
            "switching the guard off lifts the hold at once"
        );
    }

    fn hint(cost: i32, roaming: u8, over_data_limit: u8) -> NL_NETWORK_CONNECTIVITY_HINT {
        let mut hint: NL_NETWORK_CONNECTIVITY_HINT = unsafe { std::mem::zeroed() };
        hint.ConnectivityCost = cost;
        hint.Roaming = roaming;
        hint.OverDataLimit = over_data_limit;
        hint
    }

    #[test]
    fn only_a_level_that_names_no_internet_keeps_downloads_from_it() {
        for (level, reach) in [
            (NetworkConnectivityLevelHintNone, Reach::ThisComputer),
            (NetworkConnectivityLevelHintLocalAccess, Reach::LocalNetwork),
            (NetworkConnectivityLevelHintInternetAccess, Reach::Internet),
            (
                NetworkConnectivityLevelHintConstrainedInternetAccess,
                Reach::Internet,
            ),
            (NetworkConnectivityLevelHintUnknown, Reach::Internet),
            (NetworkConnectivityLevelHintHidden, Reach::Internet),
        ] {
            let mut hint = hint(NetworkConnectivityCostHintUnknown, 0, 0);
            hint.ConnectivityLevel = level;
            assert_eq!(hint_reach(&hint), reach, "level {level}");
        }
    }

    #[test]
    fn the_name_or_address_of_a_server_tells_the_connection_it_needs() {
        for (host, reach) in [
            ("localhost", Reach::ThisComputer),
            ("127.0.0.1", Reach::ThisComputer),
            ("[::1]", Reach::ThisComputer),
            ("[::ffff:127.0.0.1]", Reach::ThisComputer),
            ("nas", Reach::LocalNetwork),
            ("printer.local", Reach::LocalNetwork),
            ("192.168.1.20", Reach::LocalNetwork),
            ("10.0.0.5", Reach::LocalNetwork),
            ("169.254.3.4", Reach::LocalNetwork),
            ("[fd12::7]", Reach::LocalNetwork),
            ("[fe80::1]", Reach::LocalNetwork),
            ("files.example.com", Reach::Internet),
            ("203.0.113.9", Reach::Internet),
            ("[2001:db8::1]", Reach::Internet),
        ] {
            let url = format!("http://{host}/a.bin");
            assert_eq!(source_reach(&url), reach, "{host}");
        }
    }

    #[test]
    fn a_server_out_of_reach_is_waited_for_until_the_connection_is_back() {
        let fake = FakeSensors::default();
        let mut monitor = HoldMonitor::new(Box::new(fake.clone()), Duration::ZERO);
        let settings = guards(false, false);
        let (near, far) = ("http://127.0.0.1/a.bin", "http://files.example.com/a.bin");
        assert!(!monitor.out_of_reach(far), "the server did not answer");

        fake.disconnected.store(true, Ordering::Release);
        assert!(!monitor.out_of_reach(near));
        assert!(monitor.out_of_reach(far));
        assert!(monitor.current(&settings).offline);
        assert!(monitor.waits("http://files.example.com/other.bin"));
        assert!(!monitor.waits(near));
        assert!(!monitor.waits("http://example.org/a.bin"));
        assert!(!monitor.current(&settings).is_active(), "no guard is on");

        monitor.try_again(far);
        assert!(!monitor.waits(far));
        assert!(monitor.out_of_reach(far));
        fake.disconnected.store(false, Ordering::Release);
        assert!(!monitor.current(&settings).offline);
        assert!(!monitor.waits(far));
    }

    #[test]
    fn a_computer_stays_awake_for_a_server_out_of_reach_only_for_a_while() {
        let fake = FakeSensors::default();
        fake.disconnected.store(true, Ordering::Release);
        let mut monitor = HoldMonitor::new(Box::new(fake.clone()), Duration::ZERO);
        let settings = guards(false, false);
        let far = "http://files.example.com/a.bin";
        // Kept awake for the wait, for an attempt under way and for one at another server.
        let awake = |monitor: &HoldMonitor| {
            (
                monitor.keeps_awake(),
                monitor.keeps_awake_for(far),
                monitor.keeps_awake_for("http://example.org/a.bin"),
            )
        };
        assert!(monitor.out_of_reach(far));
        assert_eq!(awake(&monitor), (true, true, true));
        // The attempts that fail meanwhile are no new beginning.
        fake.pass(Duration::from_secs(14 * 60));
        assert!(monitor.out_of_reach(far));
        assert_eq!(awake(&monitor), (true, true, true));
        fake.pass(Duration::from_secs(2 * 60));
        assert!(monitor.out_of_reach(far));
        assert_eq!(awake(&monitor), (false, false, true));
        assert!(monitor.current(&settings).offline, "it is still waited for");

        // With the server sending, or the connection back, a download keeps the computer awake.
        monitor.try_again(far);
        assert!(monitor.keeps_awake_for(far));
        assert!(monitor.out_of_reach(far));
        fake.pass(Duration::from_secs(16 * 60));
        assert!(!monitor.keeps_awake_for(far));
        fake.disconnected.store(false, Ordering::Release);
        assert!(!monitor.current(&settings).offline);
        assert!(monitor.keeps_awake_for(far));
    }

    #[test]
    fn windows_cost_hints_are_metered_when_the_cost_is_fixed_or_variable_or_a_limit_is_hit() {
        for (hint, metered) in [
            (hint(NetworkConnectivityCostHintUnknown, 0, 0), false),
            (hint(NetworkConnectivityCostHintUnrestricted, 0, 0), false),
            (hint(NetworkConnectivityCostHintFixed, 0, 0), true),
            (hint(NetworkConnectivityCostHintVariable, 0, 0), true),
            (hint(NetworkConnectivityCostHintUnrestricted, 1, 0), true),
            (hint(NetworkConnectivityCostHintUnrestricted, 0, 1), true),
        ] {
            assert_eq!(
                hint_is_metered(&hint),
                metered,
                "cost {} roaming {} over the limit {}",
                hint.ConnectivityCost,
                hint.Roaming,
                hint.OverDataLimit
            );
        }
    }
}
