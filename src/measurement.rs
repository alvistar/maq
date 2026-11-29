use std::io;

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct JobUsage {
    pub(crate) footprint: u64,
    pub(crate) cpu_seconds: f64,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Pressure {
    pub(crate) noncompressed_pages: u64,
    pub(crate) compressor_pages: u32,
    pub(crate) level: PressureLevel,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum PressureLevel {
    Normal,
    Warning,
    Critical,
    Unknown,
}

impl Pressure {
    #[expect(
        clippy::cast_precision_loss,
        reason = "the numerator sums three 32-bit page counts"
    )]
    pub(crate) fn ratio(self) -> f64 {
        if self.compressor_pages == 0 {
            f64::INFINITY
        } else {
            self.noncompressed_pages as f64 / f64::from(self.compressor_pages)
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct CliffCounters<T = u64> {
    pub(crate) segments: T,
    pub(crate) segment_limit: T,
    pub(crate) compressed_pages: T,
    pub(crate) compressed_page_limit: T,
    pub(crate) swap_total_bytes: T,
    pub(crate) swap_used_bytes: T,
    pub(crate) swap_free_bytes: T,
    pub(crate) vm_disk_free_bytes: T,
}

impl CliffCounters {
    pub(crate) fn delta(self, previous: Self) -> CliffCounters<i128> {
        let delta = |now, before| i128::from(now) - i128::from(before);
        CliffCounters {
            segments: delta(self.segments, previous.segments),
            segment_limit: delta(self.segment_limit, previous.segment_limit),
            compressed_pages: delta(self.compressed_pages, previous.compressed_pages),
            compressed_page_limit: delta(
                self.compressed_page_limit,
                previous.compressed_page_limit,
            ),
            swap_total_bytes: delta(self.swap_total_bytes, previous.swap_total_bytes),
            swap_used_bytes: delta(self.swap_used_bytes, previous.swap_used_bytes),
            swap_free_bytes: delta(self.swap_free_bytes, previous.swap_free_bytes),
            vm_disk_free_bytes: delta(self.vm_disk_free_bytes, previous.vm_disk_free_bytes),
        }
    }
}

pub(crate) trait CounterReader {
    fn pressure(&self) -> io::Result<Pressure>;
    fn job_usage(&self, pgid: i32) -> io::Result<JobUsage>;
    fn cliff(&self) -> io::Result<CliffCounters>;
}
