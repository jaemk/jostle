//! The conditions a command can run under: how they are written, what they are called in
//! words, their defaults, and the milder values that the narrowing tries.

use std::fmt;
use std::time::Duration;

/// Which family of calls a delay holds back, and which call of it when it is given alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Call {
    Open,
    Sync,
    Rename,
    Remove,
    Connect,
    Accept,
    Send,
    Recv,
    Close,
    Start,
    Wait,
    Wake,
    Yield,
}

impl Call {
    pub fn name(self) -> &'static str {
        match self {
            Call::Open => "open",
            Call::Sync => "sync",
            Call::Rename => "rename",
            Call::Remove => "remove",
            Call::Connect => "connect",
            Call::Accept => "accept",
            Call::Send => "send",
            Call::Recv => "recv",
            Call::Close => "close",
            Call::Start => "start",
            Call::Wait => "wait",
            Call::Wake => "wake",
            Call::Yield => "yield",
        }
    }

    /// The kinds of call that one condition holds back.
    pub fn of(kind: Kind) -> &'static [Call] {
        match kind {
            Kind::Disk => &[Call::Open, Call::Sync, Call::Rename, Call::Remove],
            Kind::Net => &[
                Call::Connect,
                Call::Accept,
                Call::Send,
                Call::Recv,
                Call::Close,
            ],
            Kind::Threads => &[Call::Start, Call::Wait, Call::Wake, Call::Yield],
            _ => &[],
        }
    }

    fn words(self) -> &'static str {
        match self {
            Call::Open => "opening a file",
            Call::Sync => "syncing a file",
            Call::Rename => "renaming a file",
            Call::Remove => "removing a file",
            Call::Connect => "connecting",
            Call::Accept => "accepting",
            Call::Send => "sending",
            Call::Recv => "receiving",
            Call::Close => "closing a socket",
            Call::Start => "starting a thread or process",
            Call::Wait => "waiting on another thread",
            Call::Wake => "waking another thread",
            Call::Yield => "yielding the CPU",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    Plain,
    Cpu,
    Cores,
    Busy,
    Disk,
    Net,
    Threads,
    Offline,
    Together,
    Zone,
    Clock,
}

impl Kind {
    pub const ALL: [Kind; 11] = [
        Kind::Plain,
        Kind::Cpu,
        Kind::Cores,
        Kind::Busy,
        Kind::Disk,
        Kind::Net,
        Kind::Threads,
        Kind::Offline,
        Kind::Together,
        Kind::Zone,
        Kind::Clock,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Kind::Plain => "plain",
            Kind::Cpu => "cpu",
            Kind::Cores => "cores",
            Kind::Busy => "busy",
            Kind::Disk => "disk",
            Kind::Net => "net",
            Kind::Threads => "threads",
            Kind::Offline => "offline",
            Kind::Together => "together",
            Kind::Zone => "zone",
            Kind::Clock => "clock",
        }
    }

    /// The value that stands for the default, as the table in the README writes it.
    pub fn value_name(self) -> &'static str {
        match self {
            Kind::Cpu => "PERCENT",
            Kind::Cores | Kind::Busy | Kind::Together => "N",
            Kind::Disk | Kind::Net | Kind::Threads => "TIME",
            Kind::Zone => "NAME",
            Kind::Clock => "DATE",
            _ => "",
        }
    }

    pub fn summary(self) -> &'static str {
        match self {
            Kind::Plain => "nothing, as it is",
            Kind::Cpu => "gives it a part of one CPU",
            Kind::Cores => "lets it use only a few CPUs",
            Kind::Busy => "shares one CPU with programs that never rest",
            Kind::Disk => "makes opening, syncing, renaming, and removing files slower",
            Kind::Net => "makes connecting, accepting, sending, and receiving slower",
            Kind::Threads => "holds back threads, processes, and their waking up",
            Kind::Offline => "other machines are unreachable, this one works",
            Kind::Together => "runs copies of it at the same time",
            Kind::Zone => "runs it in another time zone",
            Kind::Clock => "starts the clock at another date and time",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Delay {
    pub time: Duration,
    /// Only this kind of call is held back.
    pub call: Option<Call>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Condition {
    Plain,
    Cpu(u32),
    Cores(u32),
    Busy(u32),
    Disk(Delay),
    Net(Delay),
    Threads(Delay),
    Offline,
    Together(u32),
    Zone(String),
    /// None is the last second of the month.
    Clock(Option<String>),
}

pub const DEFAULT_ZONE: &str = "Pacific/Kiritimati";

impl Condition {
    pub fn kind(&self) -> Kind {
        match self {
            Condition::Plain => Kind::Plain,
            Condition::Cpu(_) => Kind::Cpu,
            Condition::Cores(_) => Kind::Cores,
            Condition::Busy(_) => Kind::Busy,
            Condition::Disk(_) => Kind::Disk,
            Condition::Net(_) => Kind::Net,
            Condition::Threads(_) => Kind::Threads,
            Condition::Offline => Kind::Offline,
            Condition::Together(_) => Kind::Together,
            Condition::Zone(_) => Kind::Zone,
            Condition::Clock(_) => Kind::Clock,
        }
    }

    pub fn default_of(kind: Kind) -> Condition {
        let delay = |ms| Delay {
            time: Duration::from_millis(ms),
            call: None,
        };
        match kind {
            Kind::Plain => Condition::Plain,
            Kind::Cpu => Condition::Cpu(20),
            Kind::Cores => Condition::Cores(1),
            Kind::Busy => Condition::Busy(4),
            Kind::Disk => Condition::Disk(delay(20)),
            Kind::Net => Condition::Net(delay(20)),
            Kind::Threads => Condition::Threads(delay(5)),
            Kind::Offline => Condition::Offline,
            Kind::Together => Condition::Together(4),
            Kind::Zone => Condition::Zone(DEFAULT_ZONE.to_string()),
            Kind::Clock => Condition::Clock(None),
        }
    }

    /// Every condition at its default, except `plain`.
    pub fn defaults() -> Vec<Condition> {
        Kind::ALL[1..]
            .iter()
            .map(|k| Condition::default_of(*k))
            .collect()
    }

    /// `name`, `name=value`, or `name:call=value` for the delays.
    pub fn parse(text: &str) -> Result<Condition, String> {
        let (head, value) = match text.split_once('=') {
            Some((head, value)) => (head, Some(value)),
            None => (text, None),
        };
        let (name, call) = match head.split_once(':') {
            Some((name, call)) => (name, Some(call)),
            None => (head, None),
        };
        let kind = *Kind::ALL.iter().find(|k| k.name() == name).ok_or_else(|| {
            let names: Vec<&str> = Kind::ALL.iter().map(|k| k.name()).collect();
            format!(
                "unknown condition '{name}'. Use one of {} (see `jostle --list`)",
                names.join(", ")
            )
        })?;
        if call.is_some() && !matches!(kind, Kind::Disk | Kind::Net | Kind::Threads) {
            return Err(format!(
                "'{name}' has no kinds of call. Only disk, net, and threads do, as in net:connect=20ms"
            ));
        }
        if value.is_some() && matches!(kind, Kind::Plain | Kind::Offline) {
            return Err(format!("'{name}' takes no value. Write just '{name}'"));
        }
        let default = Condition::default_of(kind);
        let Some(value) = value else {
            return match (kind, call) {
                (Kind::Disk | Kind::Net | Kind::Threads, Some(call)) => {
                    Condition::default_of(kind).with_call(call, text)
                }
                _ => Ok(default),
            };
        };
        match kind {
            Kind::Cpu => {
                let n = number(name, value, 1, 100, "a percentage from 1 to 100")?;
                Ok(Condition::Cpu(n))
            }
            Kind::Cores => Ok(Condition::Cores(number(
                name,
                value,
                1,
                4096,
                "a number of CPUs",
            )?)),
            Kind::Busy => Ok(Condition::Busy(number(
                name,
                value,
                1,
                64,
                "a number of programs from 1 to 64",
            )?)),
            Kind::Together => Ok(Condition::Together(number(
                name,
                value,
                2,
                64,
                "a number of copies from 2 to 64",
            )?)),
            Kind::Disk | Kind::Net | Kind::Threads => {
                let time = parse_time(value).map_err(|e| format!("{name}={value}: {e}"))?;
                let delay = Delay { time, call: None };
                let condition = match kind {
                    Kind::Disk => Condition::Disk(delay),
                    Kind::Net => Condition::Net(delay),
                    _ => Condition::Threads(delay),
                };
                match call {
                    Some(call) => condition.with_call(call, text),
                    None => Ok(condition),
                }
            }
            Kind::Zone => {
                let ok = !value.is_empty()
                    && value
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || "_+-/".contains(c))
                    && !value.contains("..");
                if ok {
                    Ok(Condition::Zone(value.to_string()))
                } else {
                    Err(format!(
                        "zone={value}: write a time zone name such as Asia/Tokyo or UTC"
                    ))
                }
            }
            Kind::Clock => {
                let value = value.trim();
                parse_date(value)
                    .map(|_| Condition::Clock(Some(value.to_string())))
                    .ok_or_else(|| {
                        format!("clock={value}: write a date as 2026-12-31 or 2026-12-31 23:59:59")
                    })
            }
            Kind::Plain | Kind::Offline => unreachable!("checked above"),
        }
    }

    fn with_call(self, call: &str, whole: &str) -> Result<Condition, String> {
        let kind = self.kind();
        let found = Call::of(kind).iter().find(|c| c.name() == call).copied();
        let Some(found) = found else {
            let names: Vec<&str> = Call::of(kind).iter().map(|c| c.name()).collect();
            return Err(format!(
                "'{whole}': {} has no call '{call}'. Use one of {}",
                kind.name(),
                names.join(", ")
            ));
        };
        Ok(match self {
            Condition::Disk(d) => Condition::Disk(Delay {
                call: Some(found),
                ..d
            }),
            Condition::Net(d) => Condition::Net(Delay {
                call: Some(found),
                ..d
            }),
            Condition::Threads(d) => Condition::Threads(Delay {
                call: Some(found),
                ..d
            }),
            other => other,
        })
    }

    pub fn delay(&self) -> Option<&Delay> {
        match self {
            Condition::Disk(d) | Condition::Net(d) | Condition::Threads(d) => Some(d),
            _ => None,
        }
    }

    /// Whether it needs the seccomp filter.
    pub fn needs_filter(&self) -> bool {
        matches!(
            self,
            Condition::Disk(_) | Condition::Net(_) | Condition::Threads(_) | Condition::Offline
        )
    }

    /// Whether it makes the command slower. The others change what it sees.
    pub fn slows(&self) -> bool {
        match self {
            Condition::Plain | Condition::Offline | Condition::Zone(_) | Condition::Clock(_) => {
                false
            }
            Condition::Cpu(_)
            | Condition::Cores(_)
            | Condition::Busy(_)
            | Condition::Disk(_)
            | Condition::Net(_)
            | Condition::Threads(_)
            | Condition::Together(_) => true,
        }
    }

    /// The same condition, in words, for a line of the block.
    pub fn describe(&self) -> String {
        match self {
            Condition::Plain => "as it is".to_string(),
            Condition::Cpu(p) => format!("{p}% of one CPU"),
            Condition::Cores(1) => "only 1 CPU".to_string(),
            Condition::Cores(n) => format!("only {n} CPUs"),
            Condition::Busy(n) => format!("{n} busy programs on its CPU"),
            Condition::Disk(d) => describe_delay("disk", d, "slower"),
            Condition::Net(d) => describe_delay("network", d, "slower"),
            Condition::Threads(d) => {
                let what = match d.call {
                    None => "threads".to_string(),
                    Some(c) => format!("threads ({})", c.name()),
                };
                format!("{what} up to {} late", words_time(d.time))
            }
            Condition::Offline => "no network".to_string(),
            Condition::Together(n) => format!("{n} copies at once"),
            Condition::Zone(z) => format!("time zone {z}"),
            Condition::Clock(None) => "clock at month end".to_string(),
            Condition::Clock(Some(d)) => format!("clock at {d}"),
        }
    }

    /// The finding, as a sentence that starts with "It fails".
    pub fn sentence(&self) -> String {
        match self {
            Condition::Plain => "It fails as it is.".to_string(),
            Condition::Cpu(_) => "It fails when it gets little CPU.".to_string(),
            Condition::Cores(1) => "It fails when it can use only one CPU.".to_string(),
            Condition::Cores(_) => "It fails when it can use only a few CPUs.".to_string(),
            Condition::Busy(_) => "It fails when other programs compete for its CPU.".to_string(),
            Condition::Disk(d) => match d.call {
                None => "It fails when the disk is slow.".to_string(),
                Some(c) => format!("It fails when {} is slow.", c.words()),
            },
            Condition::Net(d) => match d.call {
                None => "It fails when the network is slow.".to_string(),
                Some(c) => format!("It fails when {} is slow.", c.words()),
            },
            Condition::Threads(_) => {
                "It fails when its threads and processes are timed differently.".to_string()
            }
            Condition::Offline => "It fails when there is no network.".to_string(),
            Condition::Together(_) => {
                "It fails when copies of it run at the same time.".to_string()
            }
            Condition::Zone(_) => "It fails in another time zone.".to_string(),
            Condition::Clock(_) => "It fails at another date and time.".to_string(),
        }
    }

    /// How many times slower than a plain run it is expected to be.
    pub fn slowdown(&self, cpus: usize) -> f64 {
        match self {
            Condition::Cpu(p) => 100.0 / f64::from(*p),
            Condition::Cores(n) => (cpus as f64 / f64::from(*n)).max(1.0),
            Condition::Busy(n) => f64::from(*n) + 1.0,
            Condition::Together(n) => f64::from(*n),
            _ => 1.0,
        }
    }

    /// Stronger values of a condition that has a strength, the least strong first.
    pub fn stronger(&self) -> Vec<Condition> {
        match self {
            Condition::Cpu(p) => [10, 5]
                .into_iter()
                .filter(|v| v < p)
                .map(Condition::Cpu)
                .collect(),
            Condition::Busy(n) => [8, 16]
                .into_iter()
                .filter(|v| v > n)
                .map(Condition::Busy)
                .collect(),
            Condition::Disk(d) | Condition::Net(d) | Condition::Threads(d) => {
                (1..=3).map(|k| self.with_time(d.time * (1 << k))).collect()
            }
            _ => Vec::new(),
        }
    }

    /// Milder values of a condition that has a strength, the mildest first.
    pub fn milder(&self) -> Vec<Condition> {
        match self {
            Condition::Cpu(p) => [80, 60, 40, 30, 20]
                .into_iter()
                .filter(|v| v > p)
                .map(Condition::Cpu)
                .collect(),
            Condition::Busy(n) => (1..*n).map(Condition::Busy).collect(),
            Condition::Disk(d) | Condition::Net(d) | Condition::Threads(d) => {
                let mut times: Vec<Duration> = (1..=4)
                    .map(|k| d.time / (1 << k))
                    .filter(|t| *t >= Duration::from_micros(100))
                    .collect();
                times.reverse();
                times.into_iter().map(|time| self.with_time(time)).collect()
            }
            _ => Vec::new(),
        }
    }

    /// The same delay applied to each kind of call alone.
    pub fn alone(&self) -> Vec<Condition> {
        match self.delay() {
            Some(d) if d.call.is_none() => Call::of(self.kind())
                .iter()
                .map(|c| self.with_call_set(*c))
                .collect(),
            _ => Vec::new(),
        }
    }

    fn with_time(&self, time: Duration) -> Condition {
        let mut c = self.clone();
        if let Condition::Disk(d) | Condition::Net(d) | Condition::Threads(d) = &mut c {
            d.time = time;
        }
        c
    }

    fn with_call_set(&self, call: Call) -> Condition {
        let mut c = self.clone();
        if let Condition::Disk(d) | Condition::Net(d) | Condition::Threads(d) = &mut c {
            d.call = Some(call);
        }
        c
    }

    /// A name that is safe in a file name.
    pub fn file_name(&self) -> String {
        self.to_string()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect::<String>()
            .trim_matches('-')
            .to_string()
    }
}

fn describe_delay(what: &str, d: &Delay, how: &str) -> String {
    match d.call {
        None => format!("{what} {} {how}", words_time(d.time)),
        Some(c) => format!("{what} ({}) {} {how}", c.name(), words_time(d.time)),
    }
}

impl fmt::Display for Condition {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let delay = |f: &mut fmt::Formatter<'_>, name: &str, d: &Delay| match d.call {
            None => write!(f, "{name}={}", format_time(d.time)),
            Some(c) => write!(f, "{name}:{}={}", c.name(), format_time(d.time)),
        };
        match self {
            Condition::Plain => write!(f, "plain"),
            Condition::Cpu(p) => write!(f, "cpu={p}"),
            Condition::Cores(n) => write!(f, "cores={n}"),
            Condition::Busy(n) => write!(f, "busy={n}"),
            Condition::Disk(d) => delay(f, "disk", d),
            Condition::Net(d) => delay(f, "net", d),
            Condition::Threads(d) => delay(f, "threads", d),
            Condition::Offline => write!(f, "offline"),
            Condition::Together(n) => write!(f, "together={n}"),
            Condition::Zone(z) => write!(f, "zone={z}"),
            Condition::Clock(None) => write!(f, "clock"),
            Condition::Clock(Some(d)) => write!(f, "clock={d}"),
        }
    }
}

fn number(name: &str, value: &str, low: u32, high: u32, what: &str) -> Result<u32, String> {
    match value.parse::<u32>() {
        Ok(n) if (low..=high).contains(&n) => Ok(n),
        _ => Err(format!("{name}={value}: write {what}")),
    }
}

/// `20ms`, `1.5s`, `2m`, `300us`. A number alone is refused, since the unit would be a guess.
pub fn parse_time(text: &str) -> Result<Duration, String> {
    let text = text.trim();
    let split = text
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(text.len());
    let (number, unit) = text.split_at(split);
    let micros_per_unit = match unit {
        "us" => 1.0,
        "ms" => 1_000.0,
        "s" => 1_000_000.0,
        "m" => 60_000_000.0,
        "h" => 3_600_000_000.0,
        "" => {
            return Err(format!(
                "'{text}' needs a unit, as in {text}ms or {text}s (us, ms, s, m, h)"
            ));
        }
        _ => {
            return Err(format!(
                "'{text}' has an unknown unit. Use us, ms, s, m, or h"
            ));
        }
    };
    let value: f64 = number
        .parse()
        .map_err(|_| format!("'{text}' is not a time. Write a number and a unit, such as 20ms"))?;
    let micros = (value * micros_per_unit).round();
    if !(1.0..=3.6e11).contains(&micros) {
        return Err(format!(
            "'{text}' is out of range. Use a time from 1us to 100h"
        ));
    }
    Ok(Duration::from_micros(micros as u64))
}

/// The form that `parse_time` reads back.
pub fn format_time(d: Duration) -> String {
    let us = d.as_micros();
    if us >= 1_000_000 && us.is_multiple_of(1_000_000) {
        format!("{}s", us / 1_000_000)
    } else if us >= 1_000 {
        trim_decimal(us as f64 / 1_000.0, "ms")
    } else {
        format!("{us}us")
    }
}

/// For prose: `20 ms`, `1.5 s`.
pub fn words_time(d: Duration) -> String {
    let us = d.as_micros();
    if us >= 60_000_000 && us.is_multiple_of(1_000_000) {
        format!("{} min", us / 60_000_000)
    } else if us >= 1_000_000 {
        trim_decimal(us as f64 / 1_000_000.0, " s")
    } else if us >= 1_000 {
        trim_decimal(us as f64 / 1_000.0, " ms")
    } else {
        format!("{us} us")
    }
}

/// A time that has run: `45s`, `3m 05s`, `1h 02m`.
pub fn clock_time(d: Duration) -> String {
    let s = d.as_secs();
    if s >= 3600 {
        format!("{}h {:02}m", s / 3600, s % 3600 / 60)
    } else if s >= 60 {
        format!("{}m {:02}s", s / 60, s % 60)
    } else if d.as_millis() < 10_000 && s < 10 {
        format!("{:.1}s", d.as_secs_f64())
    } else {
        format!("{s}s")
    }
}

/// A time for `--for`, rounded up to one that a person would write: `20m`, `90m`, `4h`.
pub fn round_time(d: Duration) -> String {
    const MINUTES: [u64; 12] = [1, 2, 5, 10, 15, 20, 30, 45, 60, 90, 120, 180];
    let minutes = d.as_secs().div_ceil(60);
    let rounded = MINUTES
        .into_iter()
        .find(|m| *m >= minutes)
        .unwrap_or_else(|| minutes.div_ceil(60) * 60);
    if rounded.is_multiple_of(60) {
        format!("{}h", rounded / 60)
    } else {
        format!("{rounded}m")
    }
}

fn trim_decimal(value: f64, unit: &str) -> String {
    let text = format!("{value:.2}");
    let text = text.trim_end_matches('0').trim_end_matches('.');
    format!("{text}{unit}")
}

/// Days since 1970-01-01 of a civil date (proleptic Gregorian).
pub fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The civil date of a day count since 1970-01-01.
pub fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// The last second of the month that `now` (seconds since the epoch, UTC) is in.
pub fn last_second_of_month(now: i64) -> String {
    let (y, m, _) = civil_from_days(now.div_euclid(86_400));
    let (ny, nm) = if m == 12 { (y + 1, 1) } else { (y, m + 1) };
    let last_day = civil_from_days(days_from_civil(ny, nm, 1) - 1).2;
    format!("{y:04}-{m:02}-{last_day:02} 23:59:59")
}

/// `2026-12-31`, `2026-12-31 23:59:59`, or with a `T`; the result is in the second form.
pub fn parse_date(text: &str) -> Option<String> {
    let (date, time) = match text.split_once([' ', 'T']) {
        Some((d, t)) => (d, t),
        None => (text, "00:00:00"),
    };
    let mut d = date.split('-');
    let (y, m, day) = (d.next()?, d.next()?, d.next()?);
    if d.next().is_some() {
        return None;
    }
    let (y, m, day): (i64, i64, i64) = (y.parse().ok()?, m.parse().ok()?, day.parse().ok()?);
    let mut t = time.split(':');
    let (h, mi, s): (i64, i64, i64) = (
        t.next()?.parse().ok()?,
        t.next()?.parse().ok()?,
        t.next().unwrap_or("0").parse().ok()?,
    );
    let valid_day = (1..=12).contains(&m)
        && (1..=31).contains(&day)
        && civil_from_days(days_from_civil(y, m, day)) == (y, m, day);
    if !(valid_day && (1970..=2100).contains(&y) && h < 24 && mi < 60 && s < 60) {
        return None;
    }
    Some(format!("{y:04}-{m:02}-{day:02} {h:02}:{mi:02}:{s:02}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Condition {
        Condition::parse(text).unwrap()
    }

    #[test]
    fn a_value_that_is_left_out_is_the_default() {
        assert_eq!(parse("cpu"), Condition::Cpu(20));
        assert_eq!(parse("cores"), Condition::Cores(1));
        assert_eq!(parse("busy"), Condition::Busy(4));
        assert_eq!(parse("together"), Condition::Together(4));
        assert_eq!(parse("disk").to_string(), "disk=20ms");
        assert_eq!(parse("net").to_string(), "net=20ms");
        assert_eq!(parse("threads").to_string(), "threads=5ms");
        assert_eq!(parse("zone"), Condition::Zone("Pacific/Kiritimati".into()));
        assert_eq!(parse("clock"), Condition::Clock(None));
        assert_eq!(parse("offline"), Condition::Offline);
        assert_eq!(parse("plain"), Condition::Plain);
    }

    #[test]
    fn conditions_read_back_as_they_are_written() {
        for text in [
            "cpu=35",
            "cores=3",
            "busy=2",
            "disk=1.5ms",
            "net:connect=20ms",
            "disk:sync=2s",
            "threads:wake=300us",
            "together=8",
            "zone=Asia/Tokyo",
            "clock=2026-12-31 23:59:59",
            "offline",
        ] {
            assert_eq!(parse(text).to_string(), text);
        }
    }

    #[test]
    fn wrong_conditions_say_what_to_write() {
        let err = |t: &str| Condition::parse(t).unwrap_err();
        assert!(err("cpux").contains("Use one of"));
        assert!(err("cpu=0").contains("percentage"));
        assert!(err("cpu=abc").contains("percentage"));
        assert!(err("disk=20").contains("needs a unit"));
        assert!(err("disk=20xs").contains("unknown unit"));
        assert!(err("offline=3").contains("takes no value"));
        assert!(err("cpu:connect=3").contains("no kinds of call"));
        assert!(err("net:fly=20ms").contains("Use one of connect"));
        assert!(err("together=1").contains("2 to 64"));
        assert!(err("zone=../etc").contains("time zone name"));
        assert!(err("clock=tomorrow").contains("2026-12-31"));
        assert!(err("clock=2026-02-30").contains("2026-12-31"));
    }

    #[test]
    fn times_parse_and_print() {
        assert_eq!(parse_time("20ms").unwrap(), Duration::from_millis(20));
        assert_eq!(parse_time("1.5s").unwrap(), Duration::from_millis(1500));
        assert_eq!(parse_time("2m").unwrap(), Duration::from_secs(120));
        assert_eq!(parse_time("300us").unwrap(), Duration::from_micros(300));
        assert_eq!(format_time(Duration::from_micros(2500)), "2.5ms");
        assert_eq!(format_time(Duration::from_secs(3)), "3s");
        assert_eq!(words_time(Duration::from_millis(20)), "20 ms");
        assert_eq!(words_time(Duration::from_millis(1500)), "1.5 s");
        assert_eq!(clock_time(Duration::from_secs(185)), "3m 05s");
        assert_eq!(clock_time(Duration::from_millis(2300)), "2.3s");
        assert_eq!(clock_time(Duration::from_secs(45)), "45s");
        assert!(parse_time("0ms").is_err());
        for (secs, text) in [
            (0, "1m"),
            (900, "15m"),
            (901, "20m"),
            (3700, "90m"),
            (15_000, "5h"),
        ] {
            assert_eq!(round_time(Duration::from_secs(secs)), text);
            assert!(parse_time(text).is_ok());
        }
    }

    #[test]
    fn the_last_second_of_the_month() {
        // 2026-12-30 21:00:00 UTC
        assert_eq!(last_second_of_month(1_798_664_400), "2026-12-31 23:59:59");
        // 2028-02-10, a leap year
        let leap = days_from_civil(2028, 2, 10) * 86_400;
        assert_eq!(last_second_of_month(leap), "2028-02-29 23:59:59");
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(
            days_from_civil(2026, 12, 30) * 86_400 + 75_600,
            1_798_664_400
        );
        assert_eq!(parse_date("2026-12-31"), Some("2026-12-31 00:00:00".into()));
        assert_eq!(
            parse_date("2026-12-31T23:59:58"),
            Some("2026-12-31 23:59:58".into())
        );
        assert_eq!(parse_date("2026-13-01"), None);
    }

    #[test]
    fn milder_values_go_from_the_mildest() {
        let values =
            |c: Condition| -> Vec<String> { c.milder().iter().map(|c| c.to_string()).collect() };
        assert_eq!(
            values(Condition::Cpu(20)),
            ["cpu=80", "cpu=60", "cpu=40", "cpu=30"]
        );
        assert_eq!(values(Condition::Cpu(50)), ["cpu=80", "cpu=60"]);
        assert_eq!(values(Condition::Busy(4)), ["busy=1", "busy=2", "busy=3"]);
        assert_eq!(
            values(parse("disk=20ms")),
            ["disk=1.25ms", "disk=2.5ms", "disk=5ms", "disk=10ms"]
        );
        assert!(values(Condition::Offline).is_empty());
        assert!(values(Condition::Cpu(100)).is_empty());
    }

    #[test]
    fn each_kind_of_call_alone() {
        let names: Vec<String> = parse("net=20ms")
            .alone()
            .iter()
            .map(|c| c.to_string())
            .collect();
        assert_eq!(
            names,
            [
                "net:connect=20ms",
                "net:accept=20ms",
                "net:send=20ms",
                "net:recv=20ms",
                "net:close=20ms"
            ]
        );
        assert!(parse("net:connect=20ms").alone().is_empty());
        assert!(Condition::Cpu(20).alone().is_empty());
    }

    #[test]
    fn words_for_each_condition() {
        assert_eq!(Condition::Cpu(20).describe(), "20% of one CPU");
        assert_eq!(Condition::Cores(1).describe(), "only 1 CPU");
        assert_eq!(parse("disk=20ms").describe(), "disk 20 ms slower");
        assert_eq!(
            parse("net:connect=20ms").describe(),
            "network (connect) 20 ms slower"
        );
        assert_eq!(parse("threads=5ms").describe(), "threads up to 5 ms late");
        assert_eq!(Condition::Busy(4).describe(), "4 busy programs on its CPU");
        assert_eq!(
            Condition::Cpu(20).sentence(),
            "It fails when it gets little CPU."
        );
    }

    #[test]
    fn file_names_are_safe() {
        assert_eq!(parse("net:connect=20ms").file_name(), "net-connect-20ms");
        assert_eq!(parse("zone=Asia/Tokyo").file_name(), "zone-Asia-Tokyo");
    }
}
