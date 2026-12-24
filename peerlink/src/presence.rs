//! Ephemeral presence shared by desktop and Android. The UI drives scheduling
//! while visible. A probe is never an admission check for a real connection.
use crate::{
    Device, EndpointId,
    tunnel::{Availability, ProbeResult},
};
use std::{
    collections::{HashMap, HashSet},
    time::{Duration, Instant},
};

const MAX_IN_FLIGHT: usize = 8;
const FRESH_FOR: Duration = Duration::from_secs(45);
// Includes endpoint initialization and the six second probe. A cancelled
// mobile job or a panic must not keep the entry pending indefinitely.
const IN_FLIGHT_LIMIT: Duration = Duration::from_secs(20);

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceStatus {
    Unknown,
    Checking,
    Available,
    Busy,
    Testing,
    NotPaired,
    Revoked,
    ControllerOnly,
    Unsupported,
    LocalUnavailable,
    Retrying,
    Unreachable,
    Connecting,
    Connected,
    Reconnecting,
}

/// 界面上只显示这几种，具体原因放在设备页（[`DeviceStatus::detail`]）。
/// 安卓端 `DevicePresence.kt` 的分组、文字和颜色与这里一致。按设备列表里的先后排列。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum StatusGroup {
    Connected,
    Online,
    Busy,
    Connecting,
    Checking,
    Offline,
    NeedsPairing,
}

/// 状态的颜色：绿、黄、灰。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusTone {
    Good,
    Attention,
    Muted,
}

impl StatusGroup {
    pub fn label(self) -> &'static str {
        match self {
            Self::Connected => "已连接",
            Self::Online => "在线",
            Self::Busy => "忙碌",
            Self::Connecting => "连接中",
            Self::Checking => "检测中",
            Self::Offline => "离线",
            Self::NeedsPairing => "需重新配对",
        }
    }

    pub fn tone(self) -> StatusTone {
        match self {
            Self::Connected | Self::Online => StatusTone::Good,
            Self::Busy | Self::Connecting | Self::Checking | Self::NeedsPairing => StatusTone::Attention,
            Self::Offline => StatusTone::Muted,
        }
    }
}

impl DeviceStatus {
    pub fn group(self) -> StatusGroup {
        match self {
            Self::Connected => StatusGroup::Connected,
            Self::Available | Self::ControllerOnly => StatusGroup::Online,
            Self::Busy | Self::Testing => StatusGroup::Busy,
            Self::Connecting | Self::Reconnecting => StatusGroup::Connecting,
            Self::Checking | Self::Retrying => StatusGroup::Checking,
            Self::Unreachable | Self::Unknown | Self::Unsupported | Self::LocalUnavailable => StatusGroup::Offline,
            Self::NotPaired | Self::Revoked => StatusGroup::NeedsPairing,
        }
    }

    /// 设备页上补充说明的具体原因；不需要解释的为空。
    pub fn detail(self) -> Option<&'static str> {
        Some(match self {
            Self::Connected | Self::Available | Self::Connecting | Self::Checking => return None,
            Self::ControllerOnly => "对方只能用来控制别的电脑，不能被连接。",
            Self::Busy => "对方正被其他设备控制，暂时接不下新的连接。",
            Self::Testing => "对方正在进行网络测试，测完才能连接。",
            Self::Reconnecting => "网络中断，正在恢复连接。",
            Self::Retrying => "刚才没有回应，正在再查一次。",
            Self::Unreachable => "对方没有回应，可能已关机、断网或没有打开 GG远程。",
            Self::Unknown => "还没有查到对方的状态，仍可以尝试连接。",
            Self::Unsupported => "对方版本较旧，查不到状态，仍可以尝试连接。",
            Self::LocalUnavailable => "本机还没连上信令服务，暂时查不到对方的状态。同一局域网内仍可以连接。",
            Self::NotPaired => "对方没有本机的配对记录。重装或更换设备身份后也可能出现这种情况。",
            Self::Revoked => "对方已取消与本机的配对。本机的设备记录和连接预设已保留。",
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Activity {
    Connecting,
    Connected,
    Reconnecting,
    Testing,
}

#[derive(Clone, Copy, Debug)]
pub struct Ticket {
    pub id: EndpointId,
    serial: u64,
}

#[derive(Default)]
struct Entry {
    paired_at: u64,
    revoked: bool,
    active: Option<Activity>,
    last: Option<(Instant, ProbeResult)>,
    misses: u8,
    pending: Option<(Instant, u64)>,
    requested: bool,
}

impl Entry {
    fn due(&self, now: Instant, selected: bool) -> bool {
        if self.active.is_some() || self.pending.is_some() {
            return false;
        }
        let Some((at, result)) = self.last else { return true };
        let interval = match result {
            ProbeResult::Responded(Availability::Available | Availability::ControllerOnly) => {
                if selected {
                    12
                } else {
                    30
                }
            }
            ProbeResult::Responded(_) => {
                if selected {
                    8
                } else {
                    15
                }
            }
            ProbeResult::NoReply => match self.misses {
                0 | 1 => 5,
                2 => 30,
                3 => 60,
                _ => 120,
            },
            ProbeResult::Unsupported | ProbeResult::NotPaired | ProbeResult::Revoked => 90,
            ProbeResult::LocalUnavailable | ProbeResult::Unknown => {
                if selected {
                    10
                } else {
                    30
                }
            }
        };
        self.requested || now.saturating_duration_since(at) >= Duration::from_secs(interval)
    }

    fn status(&self, now: Instant) -> DeviceStatus {
        use DeviceStatus::*;
        match self.active {
            Some(Activity::Connecting) => return Connecting,
            Some(Activity::Connected) => return Connected,
            Some(Activity::Reconnecting) => return Reconnecting,
            Some(Activity::Testing) => return Testing,
            None => {}
        }
        // The last explicit revocation describes this pairing, not network
        // reachability. A transient outage cannot silently undo it.
        if self.revoked {
            return Revoked;
        }
        let unconfirmed = if self.pending.is_some() { Checking } else { Unknown };
        let Some((at, result)) = self.last else {
            return unconfirmed;
        };
        let expires = match result {
            ProbeResult::Unsupported | ProbeResult::NotPaired => Duration::from_secs(120),
            _ => FRESH_FOR,
        };
        if now.saturating_duration_since(at) >= expires {
            return unconfirmed;
        }
        match result {
            ProbeResult::Responded(Availability::Available) => Available,
            ProbeResult::Responded(Availability::Busy) => Busy,
            ProbeResult::Responded(Availability::Testing) => Testing,
            ProbeResult::Responded(Availability::ControllerOnly) => ControllerOnly,
            ProbeResult::NotPaired => NotPaired,
            ProbeResult::Revoked => Revoked,
            ProbeResult::Unsupported => Unsupported,
            ProbeResult::LocalUnavailable => LocalUnavailable,
            ProbeResult::Unknown => Unknown,
            ProbeResult::NoReply if self.misses < 2 => Retrying,
            ProbeResult::NoReply => Unreachable,
        }
    }
}

#[derive(Default)]
pub struct Presence {
    entries: HashMap<EndpointId, Entry>,
    serial: u64,
    selected: Option<String>,
}

impl Presence {
    /// Keep serials monotonic across unpair, network changes and re-pair.
    pub fn clear(&mut self) {
        self.entries.retain(|_, e| {
            if !e.revoked {
                return false;
            }
            *e = Entry {
                paired_at: e.paired_at,
                revoked: true,
                ..Entry::default()
            };
            true
        });
        self.selected = None;
    }

    pub fn forget(&mut self, id: EndpointId) {
        self.entries.remove(&id);
    }

    pub fn retain_devices(&mut self, devices: &[Device]) {
        let current: HashSet<_> = devices.iter().map(|d| (d.id, d.paired_at_ns)).collect();
        self.entries.retain(|id, e| current.contains(&(*id, e.paired_at)));
    }

    /// Coalesce repeated manual refreshes behind the running check. An active
    /// session invalidates any older check, even when it ends before the reply.
    pub fn schedule(
        &mut self,
        devices: &[Device],
        active: impl Fn(&str) -> Option<Activity>,
        selected: Option<&str>,
        force: bool,
        now: Instant,
    ) -> Vec<Ticket> {
        self.retain_devices(devices);
        let focus_changed = self.selected.as_deref() != selected;
        if focus_changed {
            self.selected = selected.map(str::to_owned);
        }
        let mut due = Vec::new();
        let mut running = 0;
        for device in devices {
            let id = device.id.to_string();
            let entry = self.entries.entry(device.id).or_insert_with(|| Entry {
                paired_at: device.paired_at_ns,
                ..Entry::default()
            });
            let activity = active(&id);
            if entry.active != activity {
                *entry = Entry {
                    paired_at: device.paired_at_ns,
                    active: activity,
                    ..Entry::default()
                };
            }
            if activity.is_some() {
                continue;
            }
            if let Some((start, _)) = entry.pending {
                if now.saturating_duration_since(start) >= IN_FLIGHT_LIMIT {
                    entry.pending = None;
                    entry.requested = true;
                } else {
                    running += 1;
                }
            }
            let focused = selected == Some(id.as_str());
            // Opening a device page can end a long backoff. Rapidly switching
            // between devices must not queue duplicate or continuous probes.
            let focus_refresh = focus_changed
                && focused
                && entry.pending.is_none()
                && entry
                    .last
                    .is_some_and(|(at, _)| now.saturating_duration_since(at) >= Duration::from_secs(5));
            entry.requested |= force || focus_refresh;
            if entry.due(now, focused) {
                due.push((!focused, !entry.requested, entry.last.map(|(at, _)| at), device.id));
            }
        }
        due.sort_unstable();
        let mut tickets = Vec::new();
        for (_, _, _, id) in due.into_iter().take(MAX_IN_FLIGHT.saturating_sub(running)) {
            let entry = self.entries.get_mut(&id).unwrap();
            self.serial = self.serial.wrapping_add(1);
            entry.pending = Some((now, self.serial));
            entry.requested = false;
            tickets.push(Ticket {
                id,
                serial: self.serial,
            });
        }
        tickets
    }

    /// Release only this caller's unfinished work on lifecycle cancellation.
    pub fn cancel(&mut self, tickets: &[Ticket]) {
        for ticket in tickets {
            if let Some(entry) = self.entries.get_mut(&ticket.id)
                && entry.pending.is_some_and(|(_, serial)| serial == ticket.serial)
            {
                entry.pending = None;
                entry.requested = true;
            }
        }
    }

    /// Late, cancelled and out-of-order responses cannot overwrite a session.
    pub fn finish(&mut self, ticket: Ticket, result: ProbeResult, now: Instant) -> bool {
        let Some(entry) = self.entries.get_mut(&ticket.id) else {
            return false;
        };
        let Some((start, serial)) = entry.pending else {
            return false;
        };
        if serial != ticket.serial {
            return false;
        }
        entry.pending = None;
        if now.saturating_duration_since(start) >= IN_FLIGHT_LIMIT {
            entry.requested = true;
            return false;
        }
        match result {
            ProbeResult::Revoked => entry.revoked = true,
            ProbeResult::Responded(_) => entry.revoked = false,
            _ => {}
        }
        entry.misses = if result == ProbeResult::NoReply {
            // A long suspension separates two unrelated network samples.
            if entry
                .last
                .is_some_and(|(at, _)| now.saturating_duration_since(at) <= Duration::from_secs(150))
            {
                entry.misses.saturating_add(1)
            } else {
                1
            }
        } else {
            0
        };
        entry.last = Some((now, result));
        true
    }

    pub fn statuses(&self, now: Instant) -> HashMap<String, DeviceStatus> {
        self.entries
            .iter()
            .map(|(id, entry)| (id.to_string(), entry.status(now)))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use DeviceStatus as State;
    use ProbeResult as Reply;

    fn device(n: u8) -> Device {
        Device {
            name: n.to_string(),
            id: iroh::SecretKey::from_bytes(&[n; 32]).public(),
            controller_id: None,
            known_host_id: None,
            paired_at_ns: 1,
            platform: None, files: false,
        }
    }

    fn at(start: Instant, seconds: u64) -> Instant {
        start + Duration::from_secs(seconds)
    }

    #[test]
    fn only_devices_that_answered_look_online() {
        use StatusTone::*;
        for (status, label, tone) in [
            (State::Available, "在线", Good),
            (State::ControllerOnly, "在线", Good),
            (State::Connected, "已连接", Good),
            (State::Testing, "忙碌", Attention),
            (State::Retrying, "检测中", Attention),
            (State::Revoked, "需重新配对", Attention),
            (State::LocalUnavailable, "离线", Muted),
            (State::Unsupported, "离线", Muted),
        ] {
            assert_eq!((status.group().label(), status.group().tone()), (label, tone), "{status:?}");
        }
        // 归进“离线”和“需重新配对”的都要说得出具体原因
        for status in [State::Unknown, State::Unreachable, State::LocalUnavailable, State::Unsupported, State::NotPaired, State::Revoked] {
            assert!(status.detail().is_some(), "{status:?}");
        }
    }

    #[test]
    fn revocation_survives_network_loss_but_not_repair_or_a_new_confirmation() {
        let mut p = Presence::default();
        let mut devices = [device(8)];
        let id = devices[0].id.to_string();
        let now = Instant::now();
        let first = p.schedule(&devices, |_| None, None, false, now)[0];
        assert!(p.finish(first, Reply::Revoked, now));
        assert_eq!(p.statuses(now)[&id], State::Revoked);
        p.clear();
        let after = at(now, 300);
        let ticket = p.schedule(&devices, |_| None, None, false, after)[0];
        assert!(p.finish(ticket, Reply::LocalUnavailable, after));
        assert_eq!(p.statuses(after)[&id], State::Revoked);
        let verified = p.schedule(&devices, |_| None, None, true, after)[0];
        assert!(p.finish(verified, Reply::Responded(Availability::ControllerOnly), after));
        assert_eq!(p.statuses(after)[&id], State::ControllerOnly);
        let revoked = p.schedule(&devices, |_| None, None, true, after)[0];
        assert!(p.finish(revoked, Reply::Revoked, after));
        let delayed = p.schedule(&devices, |_| None, None, true, after)[0];
        devices[0].paired_at_ns += 1;
        let next = p.schedule(&devices, |_| None, None, false, after)[0];
        assert!(!p.finish(delayed, Reply::Revoked, after));
        assert_eq!(p.statuses(after)[&id], State::Checking);
        assert!(p.finish(next, Reply::Responded(Availability::Available), after));
        assert_eq!(p.statuses(after)[&id], State::Available);
    }

    #[test]
    fn no_reply_is_rechecked_and_local_outages_never_count_as_misses() {
        let start = Instant::now();
        let devices = [device(1)];
        let id = devices[0].id.to_string();
        let mut p = Presence::default();
        let mut check = |seconds, result, expected| {
            let now = at(start, seconds);
            let tickets = p.schedule(&devices, |_| None, None, false, now);
            if let Some(result) = result {
                assert_eq!(tickets.len(), 1);
                assert!(p.finish(tickets[0], result, now));
            } else {
                assert!(tickets.is_empty());
            }
            assert_eq!(p.statuses(now)[&id], expected);
        };
        check(0, Some(Reply::NoReply), State::Retrying);
        check(4, None, State::Retrying);
        check(5, Some(Reply::LocalUnavailable), State::LocalUnavailable);
        check(35, Some(Reply::NoReply), State::Retrying);
        check(40, Some(Reply::NoReply), State::Unreachable);
        check(69, None, State::Unreachable);
        check(70, Some(Reply::Responded(Availability::Available)), State::Available);
        check(100, Some(Reply::Responded(Availability::Busy)), State::Busy);
        check(115, Some(Reply::Responded(Availability::Testing)), State::Testing);
        assert_eq!(p.statuses(at(start, 160))[&id], State::Unknown);
    }

    #[test]
    fn session_changes_and_repair_invalidate_even_late_successes() {
        let now = Instant::now();
        let mut devices = [device(2)];
        let id = devices[0].id.to_string();
        let mut p = Presence::default();
        let old = p.schedule(&devices, |_| None, None, false, now)[0];
        for (activity, expected) in [
            (Activity::Connecting, State::Connecting),
            (Activity::Connected, State::Connected),
            (Activity::Reconnecting, State::Reconnecting),
        ] {
            assert!(p.schedule(&devices, |_| Some(activity), None, true, now).is_empty());
            assert_eq!(p.statuses(now)[&id], expected);
        }
        let after = p.schedule(&devices, |_| None, None, false, now)[0];
        assert!(!p.finish(old, Reply::Responded(Availability::Busy), now));
        assert_eq!(p.statuses(now)[&id], State::Checking);
        devices[0].paired_at_ns += 1;
        let replacement = p.schedule(&devices, |_| None, None, false, now)[0];
        assert!(!p.finish(after, Reply::NotPaired, now));
        assert!(p.finish(replacement, Reply::Unsupported, now));
        assert_eq!(p.statuses(now)[&id], State::Unsupported);
        p.retain_devices(&[]);
        assert!(p.statuses(now).is_empty());
    }

    #[test]
    fn selecting_a_stale_device_bypasses_backoff_and_cancel_does_not_erase_new_results() {
        let start = Instant::now();
        let devices = [device(12)];
        let id = devices[0].id.to_string();
        let mut p = Presence::default();
        for seconds in [0, 5, 35, 95] {
            let now = at(start, seconds);
            let ticket = p.schedule(&devices, |_| None, None, false, now)[0];
            assert!(p.finish(ticket, Reply::NoReply, now));
        }
        let now = at(start, 160);
        assert!(p.schedule(&devices, |_| None, None, false, now).is_empty());
        assert_eq!(p.statuses(now)[&id], State::Unknown);
        let old = p.schedule(&devices, |_| None, Some(&id), false, now);
        assert_eq!(old.len(), 1);
        p.cancel(&old);
        let next = p.schedule(&devices, |_| None, Some(&id), false, now)[0];
        p.cancel(&old);
        assert!(p.finish(next, Reply::Responded(Availability::Available), now));
        assert!(!p.finish(old[0], Reply::NotPaired, now));
        assert_eq!(p.statuses(now)[&id], State::Available);
        assert!(p.schedule(&devices, |_| None, None, false, now).is_empty());
        assert!(p.schedule(&devices, |_| None, Some(&id), false, now).is_empty());
        p.clear();
        let newest = p.schedule(&devices, |_| None, None, false, now)[0];
        assert!(!p.finish(next, Reply::NoReply, now));
        assert!(p.finish(newest, Reply::Responded(Availability::Busy), now));
        assert_eq!(p.statuses(now)[&id], State::Busy);
    }

    #[test]
    fn foreground_work_is_bounded_selected_first_and_manual_refresh_coalesces() {
        let now = Instant::now();
        let devices: Vec<_> = (1..=20).map(device).collect();
        let mut p = Presence::default();
        let selected = devices[19].id.to_string();
        let first = p.schedule(&devices, |_| None, Some(&selected), false, now);
        assert_eq!(first.len(), MAX_IN_FLIGHT);
        assert_eq!(first[0].id, devices[19].id);
        for _ in 0..4 {
            assert!(p.schedule(&devices, |_| None, None, true, now).is_empty());
        }
        assert!(p.finish(first[0], Reply::NotPaired, now));
        let next = p.schedule(&devices, |_| None, Some(&selected), false, now);
        assert_eq!(next.len(), 1);
        assert_eq!(next[0].id, first[0].id);
        assert!(!p.finish(first[0], Reply::NoReply, now));
        // An abandoned task cannot consume a slot permanently.
        let later = at(now, 21);
        assert_eq!(p.schedule(&devices, |_| None, None, false, later).len(), MAX_IN_FLIGHT);
        assert!(!p.finish(next[0], Reply::NoReply, later));
    }
}
