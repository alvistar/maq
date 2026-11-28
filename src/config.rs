use std::time::Duration;

pub(crate) const MIB: u64 = 1024 * 1024;
pub(crate) const GIB: u64 = 1024 * MIB;

#[derive(Clone, Copy, Debug)]
pub(crate) enum Budget {
    Percent(u8),
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "the config file will support absolute budgets")
    )]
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

#[derive(Debug)]
#[expect(
    dead_code,
    reason = "later daemon tickets consume the remaining spec defaults"
)]
pub(crate) struct Config {
    pub(crate) budget: Budget,
    pub(crate) default_request: u64,
    pub(crate) head_pass_limit: Duration,
    pub(crate) gate_close_ratio: f64,
    pub(crate) gate_open_ratio: f64,
    pub(crate) gate_open_calm: Duration,
    pub(crate) tick: Duration,
    pub(crate) restart_wait: Duration,
    pub(crate) freeze_avg_window: Duration,
    pub(crate) freeze_interval: Duration,
    pub(crate) resume_interval: Duration,
    pub(crate) damping_window: Duration,
    pub(crate) damping_max_calm: Duration,
    pub(crate) cliff_compressor_ratio: f64,
    pub(crate) cliff_swap_disk_min: u64,
    pub(crate) cliff_stuck_swap_min: u64,
    pub(crate) cliff_stuck_swap_for: Duration,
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
