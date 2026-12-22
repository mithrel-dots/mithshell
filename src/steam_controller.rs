//! Steam Controller batteries. Linux 7.3's hid-steam unregisters the power
//! supply while Steam has its HID client open. In that case only, listen to
//! our own read-only copy of the reports already flowing to Steam.

use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{self, Read},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

use async_channel::Sender;
use rustix::event::{PollFd, PollFlags, Timespec, poll};

use crate::state::BatteryState;

const RESCAN: Duration = Duration::from_secs(5);
// The Puck normally sends a battery report every 3.5 seconds. A missed
// disconnect must not leave the last reading on screen indefinitely.
const REPORT_TTL: Duration = Duration::from_secs(15);

pub(crate) fn is_supply(path: &Path) -> bool {
    // hid-steam uses steam-<serial> (2026) and steam-controller-<serial>-battery (2015).
    let Some(suffix) = path
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_prefix("steam-"))
    else {
        return false;
    };
    if let Some(serial) = suffix
        .strip_prefix("controller-")
        .and_then(|s| s.strip_suffix("-battery"))
    {
        return !serial.is_empty();
    }
    !suffix.is_empty()
        && (!suffix.contains('-')
            || fs::read_link(path.join("device/driver"))
                .is_ok_and(|driver| driver.ends_with("hid-steam")))
}

fn attribute(path: &Path, name: &str) -> Option<String> {
    Some(fs::read_to_string(path.join(name)).ok()?.trim().to_owned())
}

// The kernel's HID device and the client HID device have different instance
// numbers but share HID_PHYS, including the slot number on a multi-pad Puck.
fn physical_id(uevent: &str) -> Option<&str> {
    uevent
        .lines()
        .find_map(|line| line.strip_prefix("HID_PHYS="))
        .filter(|id| !id.is_empty())
}

fn power_supplies(root: &Path) -> BTreeMap<String, BatteryState> {
    let mut batteries = BTreeMap::new();
    let Ok(entries) = fs::read_dir(root) else {
        return batteries;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !is_supply(&path)
            || attribute(&path, "type").as_deref() != Some("Battery")
            || attribute(&path, "present").as_deref() == Some("0")
        {
            continue;
        }
        let Some(percent @ 0..=100) =
            attribute(&path, "capacity").and_then(|p| p.parse::<u8>().ok())
        else {
            continue;
        };
        let status = attribute(&path, "status");
        // Before the first report hid-steam seeds its cache with 100% and 3 V.
        if percent == 100
            && status.as_deref() == Some("Unknown")
            && attribute(&path, "voltage_now").as_deref() == Some("3000000")
        {
            continue;
        }
        let uevent = attribute(&path, "device/uevent").unwrap_or_default();
        let id = physical_id(&uevent)
            .map(str::to_owned)
            .unwrap_or_else(|| entry.file_name().to_string_lossy().into_owned());
        batteries.insert(
            id,
            BatteryState {
                percent,
                status: status.unwrap_or_else(|| "Unknown".into()),
            },
        );
    }
    batteries
}

struct Slot {
    file: File,
    steam_fd: PathBuf,
    reading: Option<(Instant, BatteryState)>,
}

fn same_device(steam_fd: &Path, node: &fs::Metadata) -> bool {
    fs::metadata(steam_fd).is_ok_and(|fd| fd.dev() == node.dev() && fd.ino() == node.ino())
}

impl Slot {
    fn open(node: &Path, steam_fd: PathBuf) -> Option<Self> {
        // Even a read-only *first* open can detach the kernel gamepad. Only
        // open a separate reader if Steam already holds this exact node.
        if !same_device(&steam_fd, &node.metadata().ok()?) {
            return None;
        }
        let file = File::options()
            .read(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
            .open(node)
            .ok()?;
        same_device(&steam_fd, &file.metadata().ok()?).then_some(Self {
            file,
            steam_fd,
            reading: None,
        })
    }

    fn still_shared(&self) -> bool {
        self.file
            .metadata()
            .is_ok_and(|node| same_device(&self.steam_fd, &node))
    }

    fn drain(&mut self) -> io::Result<()> {
        // Bound each pass to one hidraw queue, even on a busy receiver.
        let mut buf = [0; 65];
        for _ in 0..64 {
            match self.file.read(&mut buf) {
                Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                Ok(n) => update_reading(&mut self.reading, &buf[..n], Instant::now()),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
}

fn update_reading(reading: &mut Option<(Instant, BatteryState)>, report: &[u8], now: Instant) {
    // drivers/hid/hid-steam.c: 2026 reports have an ID byte. The original
    // wireless controller sends 64-byte messages with the type at offset 2.
    let battery = match *report {
        [0x43, state, percent @ 0..=100, ..] if report.len() == 15 => {
            let status = match state {
                1 => "Discharging",
                2 => "Charging",
                4 => "Full",
                _ => "Unknown",
            };
            Some((percent, status))
        }
        [1, 0, 4, ..] if report.len() == 64 && report[14] <= 100 => Some((report[14], "Unknown")),
        [0x79, 1] => None,
        [1, 0, 3, _, 1, ..] if report.len() == 64 => None,
        _ => return,
    };
    *reading = battery.map(|(percent, status)| {
        (
            now,
            BatteryState {
                percent,
                status: status.into(),
            },
        )
    });
}

fn controller_slot(uevent: &str) -> Option<&str> {
    // HID_GROUP_STEAM (0103) selects hid-steam's client interface. This
    // excludes the Puck's dock, emulated keyboards and mice, and Steam Deck.
    let alias = uevent
        .lines()
        .find_map(|line| line.strip_prefix("MODALIAS="))?;
    match alias {
        "hid:b0003g0103v000028DEp00001142" // 2015 receiver
        | "hid:b0003g0103v000028DEp00001302" // USB
        | "hid:b0005g0103v000028DEp00001303" // Bluetooth
        | "hid:b0003g0103v000028DEp00001304" // Puck
        | "hid:b0003g0103v000028DEp00001305" => physical_id(uevent), // built-in receiver
        _ => None,
    }
}

fn steam_fds() -> Option<fs::ReadDir> {
    let pid = attribute(&glib::home_dir(), ".steam/steam.pid")?
        .parse::<u32>()
        .ok()?;
    let process = PathBuf::from(format!("/proc/{pid}"));
    if attribute(&process, "comm")? != "steam" {
        return None;
    }
    fs::read_dir(process.join("fd")).ok()
}

fn discover(slots: &mut BTreeMap<String, Slot>, supplies: &BTreeMap<String, BatteryState>) {
    slots.retain(|id, _| !supplies.contains_key(id));
    let Ok(devices) = fs::read_dir("/sys/bus/hid/drivers/hid-steam") else {
        return;
    };
    let mut candidates = BTreeMap::new();
    for device in devices.flatten() {
        let path = device.path();
        if let Ok(nodes) = fs::read_dir(path.join("hidraw"))
            && let Some(uevent) = attribute(&path, "uevent")
            && let Some(id) = controller_slot(&uevent)
            && !supplies.contains_key(id)
            && !slots.contains_key(id)
        {
            for node in nodes.flatten() {
                candidates.insert(Path::new("/dev").join(node.file_name()), id.to_owned());
            }
        }
    }
    // Only check Steam's descriptors when there is a new controller interface.
    if candidates.is_empty() {
        return;
    }
    let Some(fds) = steam_fds() else { return };
    for fd in fds.flatten() {
        if let Ok(node) = fs::read_link(fd.path())
            && let Some(id) = candidates.remove(&node)
            && let Some(slot) = Slot::open(&node, fd.path())
        {
            slots.insert(id, slot);
        }
        if candidates.is_empty() {
            break;
        }
    }
}

fn collect_reports(slots: &mut BTreeMap<String, Slot>, until: Instant) {
    while Instant::now() < until && !slots.is_empty() {
        let mut fds: Vec<_> = slots
            .values()
            .map(|slot| PollFd::new(&slot.file, PollFlags::IN))
            .collect();
        let timeout = Timespec::try_from(until.saturating_duration_since(Instant::now())).unwrap();
        if !matches!(poll(&mut fds, Some(&timeout)), Ok(1..)) {
            break;
        }
        // Batch high-rate input in hidraw's per-reader queue. An idle Puck
        // sleeps in poll, with no timer running at controller input rates.
        thread::sleep(Duration::from_millis(40));
        slots.retain(|_, slot| slot.drain().is_ok());
    }
}

fn snapshot(
    supplies: &BTreeMap<String, BatteryState>,
    slots: &BTreeMap<String, Slot>,
    now: Instant,
) -> Vec<BatteryState> {
    let mut current = supplies.clone();
    for (id, slot) in slots {
        if let Some((at, battery)) = &slot.reading
            && now.duration_since(*at) < REPORT_TTL
        {
            current.entry(id.clone()).or_insert_with(|| battery.clone());
        }
    }
    current.into_values().collect()
}

pub(crate) fn start_listener(sender: Sender<Vec<BatteryState>>) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let mut slots = BTreeMap::new();
        let mut previous = Vec::new();
        while !sender.is_closed() {
            let supplies = power_supplies(Path::new("/sys/class/power_supply"));
            discover(&mut slots, &supplies);
            let rescan = Instant::now() + RESCAN;
            while Instant::now() < rescan && !sender.is_closed() {
                slots.retain(|_, slot| slot.still_shared());
                let current = snapshot(&supplies, &slots, Instant::now());
                if current != previous {
                    if sender.send_blocking(current.clone()).is_err() {
                        return;
                    }
                    previous = current;
                }
                if slots.is_empty() {
                    thread::sleep(rescan.saturating_duration_since(Instant::now()));
                    break;
                }
                collect_reports(
                    &mut slots,
                    rescan.min(Instant::now() + Duration::from_secs(1)),
                );
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::{fd::AsRawFd, unix::net::UnixDatagram};

    fn battery(percent: u8, status: &str) -> BatteryState {
        BatteryState {
            percent,
            status: status.into(),
        }
    }

    #[test]
    fn linux_supplies_are_per_controller_and_disappear_on_disconnect() {
        let root = glib::mkdtemp(std::env::temp_dir().join("mithshell-steam-XXXXXX")).unwrap();
        let add = |name: &str, capacity: &str| {
            let path = root.join(name);
            fs::create_dir(&path).unwrap();
            fs::write(path.join("type"), "Battery\n").unwrap();
            fs::write(path.join("capacity"), capacity).unwrap();
            path
        };
        add("BAT0", "66");
        add("hid-gamepad-battery", "42");
        add("steam-bad", "101");
        add("steam-broken", "-1");
        let initializing = add("steam-NEW", "100");
        fs::write(initializing.join("status"), "Unknown\n").unwrap();
        fs::write(initializing.join("voltage_now"), "3000000\n").unwrap();
        let modern = add("steam-FX1234", "81\n");
        fs::write(modern.join("status"), "Charging\n").unwrap();
        fs::create_dir(modern.join("device")).unwrap();
        fs::write(modern.join("device/uevent"), "HID_PHYS=port/input2\n").unwrap();
        let original = add("steam-controller-AB1234-battery", "0");
        assert_eq!(
            power_supplies(&root),
            BTreeMap::from([
                ("port/input2".into(), battery(81, "Charging")),
                (
                    "steam-controller-AB1234-battery".into(),
                    battery(0, "Unknown")
                ),
            ])
        );
        fs::write(modern.join("present"), "0\n").unwrap();
        fs::remove_dir_all(original).unwrap();
        assert!(power_supplies(&root).is_empty());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn only_valve_controller_clients_are_candidates() {
        let slot = |alias: &str| {
            controller_slot(&format!("HID_PHYS=slot2\nMODALIAS=hid:{alias}\n")).map(str::to_owned)
        };
        for alias in [
            "b0003g0103v000028DEp00001304",
            "b0005g0103v000028DEp00001303",
            "b0003g0103v000028DEp00001142",
        ] {
            assert_eq!(slot(alias).as_deref(), Some("slot2"));
        }
        for alias in [
            "b0003g0001v000028DEp00001304",
            "b0003g0103v000028DEp00001205",
            "b0003g0103v0000FFFFp00001304",
        ] {
            assert_eq!(slot(alias), None);
        }
    }

    #[test]
    fn shared_reader_requires_a_matching_open_node_and_detects_owner_exit() {
        let owner = File::open("/dev/null").unwrap();
        let fd = PathBuf::from(format!("/proc/self/fd/{}", owner.as_raw_fd()));
        assert!(Slot::open(Path::new("/dev/zero"), fd.clone()).is_none());
        let slot = Slot::open(Path::new("/dev/null"), fd).unwrap();
        assert!(slot.still_shared());
        drop(owner);
        assert!(!slot.still_shared());
    }

    #[test]
    fn invalid_or_unrelated_reports_never_publish_or_refresh_a_battery() {
        let now = Instant::now();
        let mut reading = None;
        let mut report = [0; 15];
        for (state, percent, status) in [
            (1, 0, "Discharging"),
            (2, 45, "Charging"),
            (4, 100, "Full"),
            (0, 62, "Unknown"),
        ] {
            report[..3].copy_from_slice(&[0x43, state, percent]);
            update_reading(&mut reading, &report, now);
            assert_eq!(reading, Some((now, battery(percent, status))));
        }
        report[2] = 101;
        for data in [&report[..], &[0x43, 2, 98], &[0x42; 54], &[0x79, 2]] {
            update_reading(&mut reading, data, now + Duration::from_secs(5));
            assert_eq!(reading, Some((now, battery(62, "Unknown"))));
        }
        update_reading(&mut reading, &[0x79, 1], now);
        assert_eq!(reading, None);
    }

    #[test]
    fn receiver_slots_expire_independently_and_disconnect_without_unplugging() {
        let (sender, receiver) = UnixDatagram::pair().unwrap();
        receiver.set_nonblocking(true).unwrap();
        let mut slot = Slot {
            file: std::os::fd::OwnedFd::from(receiver).into(),
            steam_fd: PathBuf::new(),
            reading: None,
        };
        let mut report = [0; 64];
        report[..4].copy_from_slice(&[1, 0, 4, 11]);
        report[14] = 52;
        sender.send(&report).unwrap();
        slot.drain().unwrap();
        let now = slot.reading.as_ref().unwrap().0;
        let mut slots = BTreeMap::from([("slot1".into(), slot)]);
        let supplies = BTreeMap::from([("slot2".into(), battery(81, "Charging"))]);
        assert_eq!(
            snapshot(&supplies, &slots, now),
            [battery(52, "Unknown"), battery(81, "Charging")]
        );
        assert_eq!(
            snapshot(&supplies, &slots, now + REPORT_TTL),
            [battery(81, "Charging")]
        );
        let restored = BTreeMap::from([("slot1".into(), battery(89, "Discharging"))]);
        assert_eq!(
            snapshot(&restored, &slots, now),
            [battery(89, "Discharging")]
        );
        report[..5].copy_from_slice(&[1, 0, 3, 1, 1]);
        sender.send(&report).unwrap();
        slots.get_mut("slot1").unwrap().drain().unwrap();
        assert_eq!(snapshot(&supplies, &slots, now), [battery(81, "Charging")]);
    }
}
