use aqpbm_core::harness::machine::{MachineDescription, MachineError, MEMORY_TYPE_ENV};

pub mod engines_external;
#[cfg(feature = "planeval")]
pub mod planeval;
pub mod prometheus_api;
pub mod registry;

pub const HARNESS_VERSION: &str = env!("ASAPBENCH_HARNESS_VERSION");

pub fn this_machine() -> Result<MachineDescription, MachineError> {
    MachineDescription::detect(std::env::var(MEMORY_TYPE_ENV).ok().as_deref())
}
