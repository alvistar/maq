use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;

use confique::{Config as _, Layer as _};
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

/// A named set of the thresholds that decide how close to the red zone maq lets the Mac go.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Profile {
    Cautious,
    #[default]
    Balanced,
    Packed,
}

struct Thresholds {
    budget_percent: u8,
    gate_close_ratio: f64,
    gate_close_window: u32,
    freeze_ratio: f64,
    freeze_avg_window: u32,
}

impl Profile {
    const fn thresholds(self) -> Thresholds {
        match self {
            Self::Cautious => Thresholds {
                budget_percent: 50,
                gate_close_ratio: 1.0,
                gate_close_window: 1,
                freeze_ratio: 1.0,
                freeze_avg_window: 5,
            },
            Self::Balanced => Thresholds {
                budget_percent: 75,
                gate_close_ratio: 1.0,
                gate_close_window: 5,
                freeze_ratio: 0.67,
                freeze_avg_window: 2,
            },
            Self::Packed => Thresholds {
                budget_percent: 90,
                gate_close_ratio: 0.8,
                gate_close_window: 3,
                freeze_ratio: 0.6,
                freeze_avg_window: 1,
            },
        }
    }
}

/// The daemon's settings: each key's default is here, the profile fills the keys it names, and
/// `config.toml` wins over both.
#[derive(Clone, Debug, confique::Config)]
#[config(layer_attr(serde(deny_unknown_fields)))]
pub(crate) struct Config {
    #[config(default = "balanced")]
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "the profile acts through the keys it fills")
    )]
    pub(crate) profile: Profile,
    #[config(deserialize_with = parse_budget)]
    pub(crate) budget: Budget,
    #[config(default = "4G", deserialize_with = parse_memory)]
    pub(crate) default_request: u64,
    #[config(default = "10m", deserialize_with = parse_duration)]
    pub(crate) head_pass_limit: Duration,
    pub(crate) gate_close_ratio: f64,
    #[config(deserialize_with = parse_duration)]
    pub(crate) gate_close_window: Duration,
    pub(crate) freeze_ratio: f64,
    #[config(default = 1.25)]
    pub(crate) gate_open_ratio: f64,
    #[config(default = "10s", deserialize_with = parse_duration)]
    pub(crate) gate_open_calm: Duration,
    #[config(default = "1s", deserialize_with = parse_duration)]
    pub(crate) tick: Duration,
    #[config(default = "5s", deserialize_with = parse_duration)]
    pub(crate) restart_wait: Duration,
    #[config(deserialize_with = parse_duration)]
    pub(crate) freeze_avg_window: Duration,
    #[config(default = "20s", deserialize_with = parse_duration)]
    pub(crate) freeze_interval: Duration,
    #[config(default = "20s", deserialize_with = parse_duration)]
    pub(crate) resume_interval: Duration,
    #[config(default = "5m", deserialize_with = parse_duration)]
    pub(crate) damping_window: Duration,
    #[config(default = "160s", deserialize_with = parse_duration)]
    pub(crate) damping_max_calm: Duration,
    #[config(default = 0.90)]
    pub(crate) cliff_compressor_ratio: f64,
    #[config(default = "8G", deserialize_with = parse_memory)]
    pub(crate) cliff_swap_disk_min: u64,
    #[config(default = "256M", deserialize_with = parse_memory)]
    pub(crate) cliff_stuck_swap_min: u64,
    #[config(default = "15s", deserialize_with = parse_duration)]
    pub(crate) cliff_stuck_swap_for: Duration,
    #[config(default = "10s", deserialize_with = parse_duration)]
    pub(crate) cliff_kill_interval: Duration,
    #[config(default = 2)]
    pub(crate) max_attempts: u32,
    #[config(default = 0)]
    pub(crate) nice: u8,
    /// The daemon's log, absolute or under `~/`; `maq service install` writes it into the plist.
    #[config(default = "~/Library/Logs/maq/daemon.log", deserialize_with = parse_log_file)]
    pub(crate) log_file: PathBuf,
    #[config(default = "20M", deserialize_with = parse_memory)]
    pub(crate) log_max_size: u64,
    #[config(default = "30s", deserialize_with = parse_duration)]
    pub(crate) log_ring: Duration,
    #[config(default = "60s", deserialize_with = parse_duration)]
    pub(crate) log_snapshot_interval: Duration,
    #[config(default = 0.5)]
    pub(crate) log_arm_compressor_ratio: f64,
}

/// Built once: the client reads `tick` from it on every send and signal.
static DEFAULT: LazyLock<Config> =
    LazyLock::new(|| Config::parse("", None).expect("the defaults are a valid config"));

impl Default for Config {
    fn default() -> Self {
        DEFAULT.clone()
    }
}

impl Config {
    /// The layer of the keys a profile sets; the config file wins over it.
    fn profile_layer(profile: Profile) -> ConfigLayer {
        let thresholds = profile.thresholds();
        ConfigLayer {
            budget: Some(Budget::Percent(thresholds.budget_percent)),
            gate_close_ratio: Some(thresholds.gate_close_ratio),
            gate_close_window: Some(Duration::from_secs(u64::from(thresholds.gate_close_window))),
            freeze_ratio: Some(thresholds.freeze_ratio),
            freeze_avg_window: Some(Duration::from_secs(u64::from(thresholds.freeze_avg_window))),
            ..ConfigLayer::empty()
        }
    }
}

impl Config {
    /// The log file with `~/` expanded: launchd expands neither `~` nor `$HOME`.
    pub(crate) fn log_path(&self, home: &Path) -> PathBuf {
        expand_log_file(&self.log_file, home)
    }

    /// `profile` and `log_file` come from the command line; they win over the config's keys.
    pub(crate) fn load(
        path: &Path,
        profile: Option<Profile>,
        log_file: Option<PathBuf>,
    ) -> io::Result<Self> {
        const MAX_CONFIG_BYTES: u64 = 64 * 1024;
        let file = match File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Self::parse_with("", profile, log_file);
            }
            Err(error) => return Err(error),
        };
        let mut text = String::new();
        file.take(MAX_CONFIG_BYTES + 1).read_to_string(&mut text)?;
        if text.len() as u64 > MAX_CONFIG_BYTES {
            return Err(io::Error::other("config exceeds 64 KiB"));
        }
        Self::parse_with(&text, profile, log_file)
    }

    /// The thresholds every brake test before the profiles was written against.
    #[cfg(test)]
    pub(crate) fn cautious() -> Self {
        Self::parse("", Some(Profile::Cautious)).expect("cautious profile")
    }

    /// Layers, highest first: the command line's profile, the file, the profile's keys, the
    /// defaults. The file is read on its own first, because its `profile` picks the third layer.
    fn parse(text: &str, profile: Option<Profile>) -> io::Result<Self> {
        Self::parse_with(text, profile, None)
    }

    fn parse_with(
        text: &str,
        profile: Option<Profile>,
        log_file: Option<PathBuf>,
    ) -> io::Result<Self> {
        let file: ConfigLayer = toml::from_str(text).map_err(io::Error::other)?;
        let profile = profile.or(file.profile).unwrap_or_default();
        let config = Self::builder()
            .layer(ConfigLayer {
                profile: Some(profile),
                log_file,
                ..ConfigLayer::empty()
            })
            .layer(file)
            .layer(Self::profile_layer(profile))
            .load()
            .map_err(|error| io::Error::other(format!("{error:#}")))?;
        let invalid = if config.tick.is_zero() {
            Some("tick must be positive")
        } else if config.gate_close_window.is_zero() || config.freeze_avg_window.is_zero() {
            Some("gate_close_window and freeze_avg_window must be positive")
        } else if !config.gate_close_ratio.is_finite() || config.gate_close_ratio <= 0.0 {
            Some("gate_close_ratio must be finite and positive")
        } else if !config.gate_open_ratio.is_finite()
            || config.gate_open_ratio <= config.gate_close_ratio
        {
            Some("gate_open_ratio must be finite and greater than gate_close_ratio")
        } else if !config.freeze_ratio.is_finite()
            || config.freeze_ratio <= 0.0
            || config.freeze_ratio >= config.gate_open_ratio
        {
            Some("freeze_ratio must be finite, positive and below gate_open_ratio")
        } else if !(0.0 < config.cliff_compressor_ratio && config.cliff_compressor_ratio <= 1.0) {
            Some("cliff_compressor_ratio must be in (0, 1]")
        } else if config.max_attempts == 0 {
            Some("max_attempts must be positive")
        } else if config.nice > 19 {
            Some("nice must be between 0 and 19")
        } else if config.log_max_size < MIB {
            Some("log_max_size must be at least 1M")
        } else if config.log_ring < config.tick || config.log_ring > MAX_LOG_RING {
            Some("log_ring must be at least one tick and at most 10m")
        } else if config.log_snapshot_interval < config.tick {
            Some("log_snapshot_interval must be at least one tick")
        } else if !(0.0 < config.log_arm_compressor_ratio && config.log_arm_compressor_ratio <= 1.0)
        {
            Some("log_arm_compressor_ratio must be in (0, 1]")
        } else {
            None
        };
        invalid.map_or(Ok(config), |message| Err(io::Error::other(message)))
    }
}

/// The ring is held in memory, one sample per tick.
const MAX_LOG_RING: Duration = Duration::from_mins(10);

/// A log path as written: absolute, or `~/` followed by a path under the home directory.
pub(crate) fn log_file_form(value: &str) -> Result<PathBuf, &'static str> {
    let under_home = value
        .strip_prefix("~/")
        .is_some_and(|rest| !rest.is_empty());
    let names_a_file = !value.ends_with('/') && Path::new(value).file_name().is_some();
    if (under_home || value.starts_with('/')) && names_a_file {
        Ok(PathBuf::from(value))
    } else {
        Err("expected a file path, absolute or starting with ~/")
    }
}

fn expand_log_file(path: &Path, home: &Path) -> PathBuf {
    path.strip_prefix("~")
        .map_or_else(|_| path.to_path_buf(), |rest| home.join(rest))
}

fn parse_log_file<'de, D: Deserializer<'de>>(input: D) -> Result<PathBuf, D::Error> {
    log_file_form(&String::deserialize(input)?).map_err(de::Error::custom)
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
budget = "75%"
default_request = "4G"
head_pass_limit = "10m"
profile = "balanced"
gate_close_ratio = 1.0
gate_close_window = "5s"
freeze_ratio = 0.67
gate_open_ratio = 1.25
gate_open_calm = "10s"
tick = "1s"
restart_wait = "5s"
freeze_avg_window = "2s"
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
log_file = "~/Library/Logs/maq/daemon.log"
log_max_size = "20M"
log_ring = "30s"
log_snapshot_interval = "60s"
log_arm_compressor_ratio = 0.5
"#;
        for input in ["", defaults] {
            let parsed = Config::parse(input, None).expect("valid config");
            assert_eq!(format!("{parsed:?}"), format!("{:?}", Config::default()));
        }
    }

    fn thresholds(config: &Config) -> (u64, f64, Duration, f64, Duration) {
        (
            config.budget.resolve(100),
            config.gate_close_ratio,
            config.gate_close_window,
            config.freeze_ratio,
            config.freeze_avg_window,
        )
    }

    #[test]
    fn the_default_profile_is_balanced_and_brakes_below_the_admission_gate() {
        let config = Config::parse("", None).expect("valid config");
        assert_eq!(config.profile, Profile::Balanced);
        assert_eq!(
            thresholds(&config),
            (
                75,
                1.0,
                Duration::from_secs(5),
                0.67,
                Duration::from_secs(2)
            )
        );
    }

    #[test]
    fn each_profile_sets_its_thresholds() {
        for (name, expected) in [
            (
                "cautious",
                (50, 1.0, Duration::from_secs(1), 1.0, Duration::from_secs(5)),
            ),
            (
                "balanced",
                (
                    75,
                    1.0,
                    Duration::from_secs(5),
                    0.67,
                    Duration::from_secs(2),
                ),
            ),
            (
                "packed",
                (90, 0.8, Duration::from_secs(3), 0.6, Duration::from_secs(1)),
            ),
        ] {
            let config = Config::parse(&format!("profile = \"{name}\""), None).expect(name);
            assert_eq!(thresholds(&config), expected, "{name}");
        }
    }

    #[test]
    fn an_explicit_key_overrides_the_profile_value() {
        let config = Config::parse(
            "profile = \"packed\"\nfreeze_ratio = 0.55\nbudget = \"24G\"",
            None,
        )
        .expect("valid");
        assert_eq!(
            thresholds(&config),
            (
                24 * GIB,
                0.8,
                Duration::from_secs(3),
                0.55,
                Duration::from_secs(1)
            )
        );
    }

    #[test]
    fn the_command_line_profile_overrides_the_config_key() {
        let config =
            Config::parse("profile = \"packed\"", Some(Profile::Cautious)).expect("valid config");
        assert_eq!(config.profile, Profile::Cautious);
        assert_eq!(
            thresholds(&config),
            (50, 1.0, Duration::from_secs(1), 1.0, Duration::from_secs(5))
        );
    }

    #[test]
    fn an_unknown_profile_fails_startup() {
        assert!(Config::parse("profile = \"turbo\"", None).is_err());
        assert!(Config::parse("profile = 3", None).is_err());
    }

    #[test]
    fn a_bad_profile_key_fails_even_when_the_command_line_names_one() {
        assert!(Config::parse("profile = \"turbo\"", Some(Profile::Cautious)).is_err());
    }

    #[test]
    fn the_log_settings_default_to_the_policy_of_issue_18() {
        let config = Config::parse("", None).expect("valid config");
        assert_eq!(
            config.log_file,
            PathBuf::from("~/Library/Logs/maq/daemon.log")
        );
        assert_eq!(config.log_max_size, 20 * MIB);
        assert_eq!(config.log_ring, Duration::from_secs(30));
        assert_eq!(config.log_snapshot_interval, Duration::from_secs(60));
        assert!((config.log_arm_compressor_ratio - 0.5).abs() < f64::EPSILON);
    }

    #[test]
    fn the_log_file_is_absolute_or_under_home() {
        let home = Path::new("/Users/someone");
        for (written, resolved) in [
            ("/var/log/maq.log", "/var/log/maq.log"),
            ("~/logs/maq.log", "/Users/someone/logs/maq.log"),
        ] {
            let config = Config::parse(&format!("log_file = \"{written}\""), None).expect(written);
            assert_eq!(config.log_path(home), PathBuf::from(resolved));
        }
        for invalid in [
            "maq.log",
            "logs/maq.log",
            "~someone/maq.log",
            "~",
            "",
            "/",
            "~/",
            "~//",
            "/tmp/",
            "/tmp/..",
        ] {
            assert!(
                Config::parse(&format!("log_file = \"{invalid}\""), None).is_err(),
                "{invalid}"
            );
        }
    }

    #[test]
    fn out_of_range_log_settings_fail_startup() {
        for invalid in [
            "log_max_size = \"512K\"",
            "log_max_size = \"0M\"",
            "log_ring = \"0s\"",
            "tick = \"2s\"\nlog_ring = \"1s\"",
            "log_ring = \"11m\"",
            "log_snapshot_interval = \"0s\"",
            "log_arm_compressor_ratio = 0.0",
            "log_arm_compressor_ratio = 1.5",
        ] {
            assert!(Config::parse(invalid, None).is_err(), "{invalid}");
        }
        for valid in [
            "log_max_size = \"1M\"",
            "log_ring = \"10m\"",
            "log_arm_compressor_ratio = 1.0",
        ] {
            Config::parse(valid, None).expect(valid);
        }
    }

    #[test]
    fn a_freeze_ratio_at_or_above_the_resume_ratio_fails_startup() {
        assert!(Config::parse("freeze_ratio = 1.25", None).is_err());
        assert!(Config::parse("freeze_ratio = 0.0", None).is_err());
    }

    #[test]
    fn a_bad_key_or_value_names_its_line_and_column() {
        for (text, line) in [
            (
                "profile = \"packed\"\n\nbudget = \"24X\"",
                "line 3, column 10",
            ),
            ("tick = \"1s\"\nfreeze_rate = 0.5", "line 2, column 1"),
            ("profile = 3", "line 1, column 11"),
        ] {
            let error = Config::parse(text, None).expect_err(text).to_string();
            assert!(error.contains(line), "{text}: {error}");
        }
    }
}
