//! Local wall-clock schedules. A single window timer services all tabs.
//! No history is written to the workspace and no worker is kept alive.
use crate::config::{Config, Pane};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use windows_sys::Win32::{Foundation::SYSTEMTIME, System::SystemInformation::GetLocalTime};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Schedule {
    pub time: String,
    /// ISO weekdays, Monday = 1. An empty list means every day.
    #[serde(default)]
    pub weekdays: Vec<u8>,
}

impl Schedule {
    fn minute(&self) -> Option<u16> {
        let &[
            a @ b'0'..=b'2',
            b @ b'0'..=b'9',
            b':',
            c @ b'0'..=b'5',
            d @ b'0'..=b'9',
        ] = self.time.as_bytes()
        else {
            return None;
        };
        let hour = (a - b'0') * 10 + (b - b'0');
        let min = (c - b'0') * 10 + (d - b'0');
        (hour < 24).then_some(u16::from(hour) * 60 + u16::from(min))
    }

    pub fn validate(&self) -> Result<(), String> {
        self.minute()
            .ok_or("时间请用 24 小时制 HH:MM，范围 00:00～23:59")?;
        self.days().map(|_| ())
    }

    fn days(&self) -> Result<u8, String> {
        if self.weekdays.is_empty() {
            return Ok(0x7f);
        }
        let mut days = 0u8;
        for &day in &self.weekdays {
            if !(1..=7).contains(&day) || days & (1 << (day - 1)) != 0 {
                return Err("星期请使用 1（周一）到 7（周日），不能重复".into());
            }
            days |= 1 << (day - 1);
        }
        Ok(days)
    }

    pub fn description(&self) -> String {
        if self.weekdays.is_empty() {
            return format!("每天 {}", self.time);
        }
        let days = ["一", "二", "三", "四", "五", "六", "日"];
        let names = (1..=7u8)
            .filter(|d| self.weekdays.contains(d))
            .map(|d| days[usize::from(d - 1)])
            .collect::<Vec<_>>()
            .join("、");
        format!("每周{names} {}", self.time)
    }
}

impl Pane {
    pub fn validate_schedules(&self) -> Result<(), String> {
        if let Some(start) = &self.schedule {
            start.validate().map_err(|e| format!("定时启动 · {e}"))?;
        }
        if let Some(stop) = &self.stop_schedule {
            stop.validate().map_err(|e| format!("定时停止 · {e}"))?;
            if let Some(start) = &self.schedule
                && start.time == stop.time
                && start.days()? & stop.days()? != 0
            {
                return Err("定时计划冲突，同一天的启动和停止时间不能相同。".into());
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
pub(crate) struct LocalMinute {
    date: u32,
    weekday: u8,
    minute: u16,
    elapsed_ms: u32,
}

impl LocalMinute {
    pub fn now() -> Self {
        let mut st = SYSTEMTIME::default();
        // SAFETY: GetLocalTime initializes the entire writable SYSTEMTIME.
        unsafe { GetLocalTime(&mut st) };
        Self::from_local(st)
    }

    fn from_local(st: SYSTEMTIME) -> Self {
        Self {
            date: u32::from(st.wYear) * 10000 + u32::from(st.wMonth) * 100 + u32::from(st.wDay),
            weekday: ((st.wDayOfWeek + 6) % 7 + 1) as u8,
            minute: st.wHour * 60 + st.wMinute,
            elapsed_ms: u32::from(st.wSecond.min(59)) * 1000 + u32::from(st.wMilliseconds),
        }
    }
}

#[derive(Default)]
pub(crate) struct Calendar {
    entries: HashMap<String, Plans>,
    last_checked: Option<(u32, u16)>,
}

#[derive(Default)]
struct Plans {
    start: Option<Slot>,
    stop: Option<Slot>,
}

// Own only the IDs. The controller reserves the current command by ID, and
// stopping never resolves an executable name or a PID outside the pane.
#[derive(Default, Debug, PartialEq)]
pub(crate) struct Due {
    pub starts: Vec<String>,
    pub stops: Vec<String>,
}

struct Slot {
    at: u16,
    days: u8,
    last_date: Option<u32>,
}

impl Slot {
    fn arm(rule: Option<&Schedule>, previous: Option<Self>, now: LocalMinute) -> Option<Self> {
        let rule = rule?;
        let at = rule.minute()?;
        let days = rule.days().ok()?;
        Some(
            previous
                .filter(|slot| slot.at == at && slot.days == days)
                .unwrap_or(Self {
                    at,
                    days,
                    // Never act retroactively on opening a workspace or enabling
                    // a new rule during its own minute.
                    last_date: (at == now.minute).then_some(now.date),
                }),
        )
    }

    fn due(&mut self, now: LocalMinute, next: &mut u16) -> bool {
        if self.days & (1 << (now.weekday - 1)) == 0 || self.last_date == Some(now.date) {
            return false;
        }
        if self.at == now.minute {
            // Consume the event even on an idle stop, busy start or failure.
            self.last_date = Some(now.date);
            return true;
        }
        if self.at > now.minute {
            *next = (*next).min(self.at - now.minute);
        }
        false
    }
}

impl Calendar {
    pub fn configure(&mut self, cfg: &Config, now: LocalMinute) {
        let mut old = std::mem::take(&mut self.entries);
        for tab in &cfg.tabs {
            for (i, pane) in tab.panes.iter().enumerate() {
                // Collapsing a pane prevents starts, but leaves running jobs
                // intact. A stop deadline must keep following the job's ID.
                let start = pane.schedule.as_ref().filter(|_| i < tab.layout);
                let stop = pane.stop_schedule.as_ref();
                if pane.script.is_empty() || (start.is_none() && stop.is_none()) {
                    continue;
                }
                let prev = old.remove(&pane.id).unwrap_or_default();
                let plans = Plans {
                    start: Slot::arm(start, prev.start, now),
                    stop: Slot::arm(stop, prev.stop, now),
                };
                self.entries.insert(pane.id.clone(), plans);
            }
        }
    }

    pub fn armed(&self) -> bool {
        !self.entries.is_empty()
    }

    pub fn new_minute(&self) -> bool {
        self.armed() && {
            let now = LocalMinute::now();
            self.last_checked != Some((now.date, now.minute))
        }
    }

    /// Only the current local minute may fire. Re-read the clock at least
    /// on the hour, so a long timer cannot drift across time-zone transitions.
    pub fn tick(&mut self, cfg: &Config, now: LocalMinute) -> (Due, Option<u32>) {
        self.last_checked = Some((now.date, now.minute));
        let mut due = Due::default();
        if !self.armed() {
            return (due, None);
        }
        let mut next = 60 - now.minute % 60;
        // Retain configured tab/pane order when several jobs are due together.
        for pane in cfg.panes() {
            if pane.schedule.is_none() && pane.stop_schedule.is_none() {
                continue;
            }
            let Some(p) = self.entries.get_mut(&pane.id) else {
                continue;
            };
            if p.stop.as_mut().is_some_and(|s| s.due(now, &mut next)) {
                due.stops.push(pane.id.clone());
            }
            if p.start.as_mut().is_some_and(|s| s.due(now, &mut next)) {
                due.starts.push(pane.id.clone());
            }
        }
        (due, Some(u32::from(next) * 60_000 - now.elapsed_ms))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Tab;

    fn local(date: u32, weekday: u8, h: u16, m: u16) -> LocalMinute {
        LocalMinute {
            date,
            weekday,
            minute: h * 60 + m,
            elapsed_ms: 0,
        }
    }
    fn rule(time: &str, days: &[u8]) -> Schedule {
        Schedule {
            time: time.into(),
            weekdays: days.into(),
        }
    }
    fn task(pane: &mut Pane, time: &str, days: &[u8]) {
        pane.name.clone_from(&pane.id);
        pane.script = "sample.py".into();
        pane.schedule = Some(rule(time, days));
    }
    fn ids(c: &mut Calendar, cfg: &Config, t: LocalMinute) -> Vec<String> {
        c.tick(cfg, t).0.starts
    }

    #[test]
    fn strict_local_format_and_weekdays() {
        assert_eq!(rule("00:00", &[]).minute(), Some(0));
        assert_eq!(rule("23:59", &[]).minute(), Some(1439));
        for bad in [
            "", "2:00", "02:2", "00:60", "24:00", "12:00:00", " 12:00", "12：30", "-1:20", "12:3x",
        ] {
            assert!(rule(bad, &[]).validate().is_err(), "{bad}");
        }
        for days in [&[0][..], &[8], &[1, 7, 1], &[255]] {
            assert!(rule("09:10", days).validate().is_err());
        }
        assert_eq!(
            rule("08:45", &[7, 1, 3]).description(),
            "每周一、三、日 08:45"
        );
        assert_eq!(rule("08:45", &[]).description(), "每天 08:45");
        // A typo in the filter must not turn a weekly task into a daily one.
        assert!(serde_json::from_str::<Schedule>(r#"{"time":"09:00","weekday":[1]}"#).is_err());
        assert!(serde_json::from_str::<Schedule>(r#"{"weekdays":[2]}"#).is_err());
        assert!(serde_json::from_str::<Schedule>(r#"{"time":"10:20","weekdays":["1"]}"#).is_err());
        let p: Pane = serde_json::from_str(r#"{"id":"job","schedule":{"time":"17:30"}}"#).unwrap();
        assert_eq!(p.schedule, Some(rule("17:30", &[])));
        assert!(!p.auto_start && !p.gated());
        let old: Pane = serde_json::from_str(r#"{"id":"job"}"#).unwrap();
        assert!(old.same_task(&p));
        assert!(
            !serde_json::to_value(old)
                .unwrap()
                .as_object()
                .unwrap()
                .contains_key("schedule")
        );
        let mut cfg = Config::default();
        cfg.tabs[0].panes[3].schedule = Some(rule("25:12", &[]));
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn stop_rule_is_optional_and_independent_of_start_preferences() {
        let old: Pane = serde_json::from_str(r#"{"id":"job","auto_start":true}"#).unwrap();
        let mut job = old.clone();
        assert!(
            !serde_json::to_value(&old)
                .unwrap()
                .as_object()
                .unwrap()
                .contains_key("stop_schedule")
        );
        job.stop_schedule = Some(rule("16:00", &[1, 5]));
        job.validate_options().unwrap();
        assert!(job.same_task(&old) && !job.gated() && job.schedule.is_none());
        let round: Pane = serde_json::from_value(serde_json::to_value(&job).unwrap()).unwrap();
        assert_eq!(job, round);
        for invalid in [
            rule("24:00", &[]),
            rule("09:00", &[1, 1]),
            rule("08:60", &[7]),
        ] {
            job.stop_schedule = Some(invalid);
            assert!(job.validate_options().unwrap_err().contains("定时停止"));
        }
        assert!(
            serde_json::from_str::<Pane>(r#"{"stop_schedule":{"time":"12:30","weekday":4}}"#)
                .is_err()
        );
    }

    #[test]
    fn same_minute_only_conflicts_on_shared_weekdays() {
        let mut cfg = Config::default();
        task(&mut cfg.tabs[0].panes[0], "09:00", &[1, 3]);
        let mut check = |start: &[u8], stop: &[u8]| {
            let p = &mut cfg.tabs[0].panes[0];
            p.schedule = Some(rule("09:00", start));
            p.stop_schedule = Some(rule("09:00", stop));
            cfg.validate()
        };
        for (a, b) in [
            (&[][..], &[][..]),
            (&[], &[2]),
            (&[1], &[]),
            (&[1, 3], &[3, 5]),
        ] {
            assert!(check(a, b).unwrap_err().contains("冲突"));
        }
        check(&[1, 3], &[2, 7]).unwrap();
        let mut c = Calendar::default();
        c.configure(&cfg, local(20270104, 1, 8, 59));
        let due = c.tick(&cfg, local(20270104, 1, 9, 0)).0;
        assert_eq!(due.starts, ["workspace-0"]);
        assert!(due.stops.is_empty());
        let due = c.tick(&cfg, local(20270105, 2, 9, 0)).0;
        assert_eq!(due.stops, ["workspace-0"]);
        assert!(due.starts.is_empty());
    }

    #[test]
    fn overnight_stop_follows_id_through_collapsing_and_reordering() {
        let mut cfg = Config::default();
        let p = &mut cfg.tabs[0].panes[0];
        task(p, "23:59", &[7]);
        p.stop_schedule = Some(rule("00:00", &[1]));
        cfg.validate().unwrap();
        let mut c = Calendar::default();
        c.configure(&cfg, local(20270103, 7, 23, 58));
        let before = local(20270103, 7, 23, 59);
        assert_eq!(ids(&mut c, &cfg, before), ["workspace-0"]);
        cfg.tabs[0].panes.swap(0, 3);
        cfg.tabs[0].layout = 1;
        c.configure(&cfg, before);
        let midnight = local(20270104, 1, 0, 0);
        assert_eq!(c.tick(&cfg, midnight).0.stops, ["workspace-0"]);
        assert_eq!(c.tick(&cfg, midnight).0, Due::default());
        assert!(ids(&mut c, &cfg, local(20270110, 7, 23, 59)).is_empty());
        assert_eq!(
            c.tick(&cfg, local(20270111, 1, 0, 0)).0.stops,
            ["workspace-0"]
        );
    }

    #[test]
    fn start_and_stop_use_independent_deadlines_and_share_one_timer() {
        let mut cfg = Config::default();
        task(&mut cfg.tabs[0].panes[0], "08:10", &[]);
        cfg.tabs[0].panes[0].stop_schedule = Some(rule("08:24", &[]));
        task(&mut cfg.tabs[0].panes[1], "08:24", &[]);
        let mut c = Calendar::default();
        c.configure(&cfg, local(20270104, 1, 8, 9));
        let (first, wait) = c.tick(&cfg, local(20270104, 1, 8, 10));
        assert_eq!(first.starts, ["workspace-0"]);
        assert_eq!(wait, Some(14 * 60_000));
        let now = local(20270104, 1, 8, 24);
        cfg.tabs[0].panes[0].schedule = None;
        c.configure(&cfg, now);
        let (second, wait) = c.tick(&cfg, now);
        assert_eq!(second.stops, ["workspace-0"]);
        assert_eq!(second.starts, ["workspace-1"]);
        assert_eq!(wait, Some(36 * 60_000));
        c.configure(&cfg, now);
        assert_eq!(c.tick(&cfg, now).0, Due::default());
        assert_eq!(c.tick(&cfg, local(20270105, 2, 8, 25)).0, Due::default());
        cfg.tabs[0].panes[1].schedule = None;
        cfg.tabs[0].panes[0].stop_schedule = None;
        c.configure(&cfg, now);
        assert_eq!(c.tick(&cfg, now), (Due::default(), None));
        cfg.tabs[0].panes[0].stop_schedule = Some(rule("08:24", &[]));
        c.configure(&cfg, now);
        assert_eq!(c.tick(&cfg, now).0, Due::default());
        assert_eq!(
            c.tick(&cfg, local(20270105, 2, 8, 24)).0.stops,
            ["workspace-0"]
        );
    }

    #[test]
    fn native_sunday_and_midnight() {
        let now = LocalMinute::from_local(SYSTEMTIME {
            wYear: 2027,
            wMonth: 1,
            wDay: 3,
            wDayOfWeek: 0,
            wHour: 23,
            wMinute: 59,
            wSecond: 59,
            wMilliseconds: 975,
        });
        assert_eq!((now.weekday, now.date, now.minute), (7, 20270103, 1439));
        let mut cfg = Config::default();
        let mut c = Calendar::default();
        c.configure(&cfg, now);
        assert_eq!(c.tick(&cfg, now), (Due::default(), None));
        task(&mut cfg.tabs[0].panes[0], "00:00", &[1, 3, 5]);
        task(&mut cfg.tabs[0].panes[1], "00:00", &[7]);
        task(&mut cfg.tabs[0].panes[2], "00:00", &[]);
        c.configure(&cfg, now);
        assert_eq!(c.tick(&cfg, now).1, Some(25));
        let monday = local(20270104, 1, 0, 0);
        assert_eq!(ids(&mut c, &cfg, monday), ["workspace-0", "workspace-2"]);
        assert!(ids(&mut c, &cfg, monday).is_empty());
        assert_eq!(ids(&mut c, &cfg, local(20270105, 2, 0, 0)), ["workspace-2"]);
        assert_eq!(
            ids(&mut c, &cfg, local(20270110, 7, 0, 0)),
            ["workspace-1", "workspace-2"]
        );
    }

    #[test]
    fn tray_independent_of_selection_and_respects_layout_and_edits() {
        let mut cfg = Config::default();
        cfg.tabs.push(Tab::empty("b".into(), "后台".into(), 1));
        task(&mut cfg.tabs[0].panes[2], "12:34", &[]);
        task(&mut cfg.tabs[0].panes[3], "12:34", &[]);
        task(&mut cfg.tabs[1].panes[0], "12:34", &[]);
        cfg.tabs[1].panes[0].start_delay_secs = 3;
        cfg.tabs[1].panes[0].depends_on = "workspace-2".into();
        cfg.tabs[1].panes[1].schedule = Some(rule("12:34", &[]));
        cfg.validate().unwrap();
        assert_eq!(cfg.automatic().count(), 0);
        let before = local(20270104, 1, 12, 30);
        let due = local(20270104, 1, 12, 34);
        let mut c = Calendar::default();
        c.configure(&cfg, before);
        assert_eq!(c.tick(&cfg, before).1, Some(240000));
        cfg.tabs[0].panes.swap(0, 2);
        c.configure(&cfg, due);
        let (tasks, _) = c.tick(&cfg, due);
        assert_eq!(tasks.starts.len(), 2);
        assert_eq!(tasks.starts[0], "workspace-2");
        assert_eq!(tasks.starts[1], "b-0");
        assert!(
            cfg.panes()
                .find(|p| p.id == tasks.starts[1])
                .unwrap()
                .gated()
        );
        cfg.active = "b".into();
        cfg.tabs[0].layout = 4;
        cfg.tabs[1].layout = 2;
        cfg.tabs.reverse();
        c.configure(&cfg, due);
        assert!(ids(&mut c, &cfg, due).is_empty());
        assert_eq!(
            ids(&mut c, &cfg, local(20270105, 2, 12, 34)),
            ["b-0", "workspace-2", "workspace-3"]
        );
        for t in &mut cfg.tabs {
            for p in &mut t.panes {
                p.schedule = None;
            }
        }
        c.configure(&cfg, due);
        assert!(!c.armed());
    }

    #[test]
    fn no_catchup_or_repeat_on_clock_change_and_delayed_messages() {
        let mut cfg = Config::default();
        task(&mut cfg.tabs[0].panes[0], "01:30", &[]);
        let mut c = Calendar::default();
        let first = local(20270104, 1, 1, 30);
        c.configure(&cfg, first);
        assert!(ids(&mut c, &cfg, first).is_empty());
        assert!(ids(&mut c, &cfg, local(20270105, 2, 1, 31)).is_empty());
        let now = local(20270106, 3, 1, 30);
        assert_eq!(ids(&mut c, &cfg, now), ["workspace-0"]);
        assert!(ids(&mut c, &cfg, local(20270106, 3, 1, 10)).is_empty());
        assert!(ids(&mut c, &cfg, now).is_empty());
        cfg.tabs[0].panes[0].schedule = Some(rule("02:05", &[3]));
        c.configure(&cfg, now);
        assert_eq!(c.tick(&cfg, now).1, Some(30 * 60_000));
        assert_eq!(c.tick(&cfg, local(20270106, 3, 2, 0)).1, Some(300000));
        assert_eq!(ids(&mut c, &cfg, local(20270106, 3, 2, 5)), ["workspace-0"]);
    }
}
