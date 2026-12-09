pub mod all_ohis_no_service;
pub mod detached_adoption;
pub mod ebpf_agent;
pub mod fleet_control;
pub mod infra_agent;
pub mod nrdot_agent;
pub mod nri_flex;
pub mod nri_redis;
pub mod ohi_agent;
pub mod package_upgrade;
pub mod proxy;
pub mod remote_config;
pub mod self_update;
pub mod service_lifecycle;
pub mod switch_infra_agent_version;
pub mod uninstall;

const DEFAULT_STATUS_PORT: u16 = 51200;
