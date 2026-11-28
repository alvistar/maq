use std::fs::File;
use std::io::{self, Read};
use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Deserializer, de};

pub(crate) const MIB: u64 = 1024 * 1024;
pub(crate) const GIB: u64 = 1024 * MIB;

#[derive(Clone, Copy, Debug)]
pub(crate) enum Budget {
    Percent(u8),
    Bytes(u64),
}

impl Budget {
    pub(crate) fn resolve(self, physical_ram: u64) -> u64 {
        match self {
            Self::Percent(percent) => {
                (physical_ram / 100) * u64::from(percent)
                    + (physical_ram % 100) * u64::from(percent) / 100
            }
            Self::Bytes(bytes) => bytes,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Config {
    #[serde(deserialize_with = "parse_budget")]
    pub(crate) budget: Budget,
    #[serde(deserialize_with = "parse_memory")]
    pub(crate) default_request: u64,
    #[serde(deserialize_with = "parse_duration")]
    pub(crate) head_pass_limit: Duration,
    pub(crate) gate_close_ratio: f64,
    pub(crate) gate_open_ratio: f64,
    #[serde(deserialize_with = "parse_duration")]
    pub(crate) gate_open_calm: Duration,
    #[serde(deserialize_with = "parse_duration")]
    pub(crate) tick: Duration,
    #[serde(deserialize_with = "parse_duration")]
    pub(crate) restart_wait: Duration,
    #[serde(deserialize_with = "parse_duration")]
    pub(crate) freeze_avg_window: Duration,
    #[serde(deserialize_with = "parse_duration")]
    pub(crate) freeze_interval: Duration,
    #[serde(deserialize_with = "parse_duration")]
    pub(crate) resume_interval: Duration,
    #[serde(deserialize_with = "parse_duration")]
    pub(crate) damping_window: Duration,
    #[serde(deserialize_with = "parse_duration")]
    pub(crate) damping_max_calm: Duration,
    pub(crate) cliff_compressor_ratio: f64,
    #[serde(deserialize_with = "parse_memory")]
    pub(crate) cliff_swap_disk_min: u64,
    #[serde(deserialize_with = "parse_memory")]
    pub(crate) cliff_stuck_swap_min: u64,
    #[serde(deserialize_with = "parse_duration")]
    pub(crate) cliff_stuck_swap_for: Duration,
    #[serde(deserialize_with = "parse_duration")]
    pub(crate) cliff_kill_interval: Duration,
    pub(crate) max_attempts: u32,
    pub(crate) nice: u8,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            budget: Budget::Percent(50),
            default_request: 4 * GIB,
            head_pass_limit: Duration::from_mins(10),
            gate_close_ratio: 1.0,
            gate_open_ratio: 1.25,
            gate_open_calm: Duration::from_secs(10),
            tick: Duration::from_secs(1),
            restart_wait: Duration::from_secs(5),
            freeze_avg_window: Duration::from_secs(5),
            freeze_interval: Duration::from_secs(20),
            resume_interval: Duration::from_secs(20),
            damping_window: Duration::from_mins(5),
            damping_max_calm: Duration::from_secs(160),
            cliff_compressor_ratio: 0.90,
            cliff_swap_disk_min: 8 * GIB,
            cliff_stuck_swap_min: 256 * MIB,
            cliff_stuck_swap_for: Duration::from_secs(15),
            cliff_kill_interval: Duration::from_secs(10),
            max_attempts: 2,
            nice: 0,
        }
    }
}

impl Config {
    pub(crate) fn load(path: &Path) -> io::Result<Self> {
        const MAX_CONFIG_BYTES: u64 = 64 * 1024;
        let file = match File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => return Err(error),
        };
        let mut text = String::new();
        file.take(MAX_CONFIG_BYTES + 1).read_to_string(&mut text)?;
        if text.len() as u64 > MAX_CONFIG_BYTES {
            return Err(io::Error::other("config exceeds 64 KiB"));
        }
        Self::parse(&text)
    }

    fn parse(text: &str) -> io::Result<Self> {
        let config: Self = toml::from_str(text).map_err(io::Error::other)?;
        let invalid = if config.tick.is_zero() {
            Some("tick must be positive")
        } else if !config.gate_close_ratio.is_finite() || config.gate_close_ratio <= 0.0 {
            Some("gate_close_ratio must be finite and positive")
        } else if !config.gate_open_ratio.is_finite()
            || config.gate_open_ratio <= config.gate_close_ratio
        {
            Some("gate_open_ratio must be finite and greater than gate_close_ratio")
        } else if !(0.0 < config.cliff_compressor_ratio && config.cliff_compressor_ratio <= 1.0) {
            Some("cliff_compressor_ratio must be in (0, 1]")
        } else if config.max_attempts == 0 {
            Some("max_attempts must be positive")
        } else if config.nice > 19 {
            Some("nice must be between 0 and 19")
        } else {
            None
        };
        invalid.map_or(Ok(config), |message| Err(io::Error::other(message)))
    }
}

fn parse_budget<'de, D: Deserializer<'de>>(input: D) -> Result<Budget, D::Error> {
    let value = String::deserialize(input)?;
    if let Some(percent) = value.strip_suffix('%') {
        return percent
            .parse::<u8>()
            .ok()
            .filter(|n| (1..=100).contains(n))
            .map(Budget::Percent)
            .ok_or_else(|| de::Error::custom("expected a percentage from 1% to 100%"));
    }
    memory_bytes(&value)
        .filter(|&bytes| bytes > 0)
        .map(Budget::Bytes)
        .ok_or_else(|| de::Error::custom("expected a positive budget ending in G or M"))
}

fn memory_bytes(value: &str) -> Option<u64> {
    crate::cli::parse_memory(value.as_ref())
}

fn parse_memory<'de, D: Deserializer<'de>>(input: D) -> Result<u64, D::Error> {
    memory_bytes(&String::deserialize(input)?)
        .ok_or_else(|| de::Error::custom("expected an integer followed by G or M"))
}

fn parse_duration<'de, D: Deserializer<'de>>(input: D) -> Result<Duration, D::Error> {
    let value = String::deserialize(input)?;
    let parse = || {
        let (unit, digits) = value.as_bytes().split_last()?;
        let multiplier = match unit {
            b's' => 1,
            b'm' => 60,
            b'h' => 3600,
            _ => return None,
        };
        if !digits.iter().all(u8::is_ascii_digit) {
            return None;
        }
        let count: u32 = std::str::from_utf8(digits).ok()?.parse().ok()?;
        Some(Duration::from_secs(u64::from(
            count.checked_mul(multiplier)?,
        )))
    };
    parse().ok_or_else(|| {
        de::Error::custom("expected a duration with s, m or h, fitting in 32-bit seconds")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn omitted_keys_and_explicit_spec_defaults_resolve_to_the_same_config() {
        let defaults = r#"
budget = "50%"
default_request = "4G"
head_pass_limit = "10m"
gate_close_ratio = 1.0
gate_open_ratio = 1.25
gate_open_calm = "10s"
tick = "1s"
restart_wait = "5s"
freeze_avg_window = "5s"
freeze_interval = "20s"
resume_interval = "20s"
damping_window = "5m"
damping_max_calm = "160s"
cliff_compressor_ratio = 0.90
cliff_swap_disk_min = "8G"
cliff_stuck_swap_min = "256M"
cliff_stuck_swap_for = "15s"
cliff_kill_interval = "10s"
max_attempts = 2
nice = 0
"#;
        for input in ["", defaults] {
            let parsed = Config::parse(input).expect("valid config");
            assert_eq!(format!("{parsed:?}"), format!("{:?}", Config::default()));
        }
    }
}
