/// Byte progress for a long disk operation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Progress {
    pub bytes_done: u64,
    pub bytes_total: u64,
    pub phase: String,
}

impl Progress {
    pub fn new(bytes_done: u64, bytes_total: u64, phase: impl Into<String>) -> Self {
        Self {
            bytes_done,
            bytes_total,
            phase: phase.into(),
        }
    }

    /// Fraction in `0.0..=1.0`.
    pub fn fraction(&self) -> f32 {
        if self.bytes_total == 0 {
            return 0.0;
        }
        let ratio = self.bytes_done as f64 / self.bytes_total as f64;
        ratio.clamp(0.0, 1.0) as f32
    }
}
