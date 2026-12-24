/// Resource bounds of one guest instance.
#[derive(Debug, Clone, Copy)]
pub struct SandboxLimits {
    pub fuel: u64,
    pub memory_bytes: usize,
    pub max_response_bytes: usize,
}

impl Default for SandboxLimits {
    fn default() -> Self {
        Self {
            fuel: 5_000_000,
            memory_bytes: 32 * 1024 * 1024,
            max_response_bytes: 64 * 1024,
        }
    }
}
