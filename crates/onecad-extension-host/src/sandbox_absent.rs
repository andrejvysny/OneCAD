//! Stands in for the guest runtime when the `sandbox` feature is off.
use crate::{api, HostError, Result, SandboxLimits};

pub(crate) struct Sandbox;

impl Sandbox {
    /// Succeeds so that the registry opens: an empty catalog needs no runtime.
    pub fn new(_limits: SandboxLimits) -> Result<Self> {
        Ok(Self)
    }

    pub fn validate(&self, _bytes: &[u8]) -> Result<()> {
        Err(unavailable())
    }

    pub fn execute(
        &self,
        _bytes: &[u8],
        _command: &str,
        _context: &api::CommandContext,
    ) -> Result<api::CommandExecution> {
        Err(unavailable())
    }
}

/// Not `HostError::Sandbox`: the registry would record that as a failure of the
/// package and disable it, although the package is sound.
fn unavailable() -> HostError {
    HostError::Unavailable("this device does not run extensions".into())
}
