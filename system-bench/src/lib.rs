use aqpbm_core::harness::machine::{MachineDescription, MachineError};

pub mod engines_external;
#[cfg(feature = "planeval")]
pub mod planeval;
pub mod prometheus_api;
pub mod registry;
pub mod score_answers;
pub mod workload_series;

pub const HARNESS_VERSION: &str = env!("ASAPBENCH_HARNESS_VERSION");

pub fn this_machine(memory_type: Option<&str>) -> Result<MachineDescription, MachineError> {
    MachineDescription::detect(memory_type)
}
