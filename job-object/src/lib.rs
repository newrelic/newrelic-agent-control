//! Windows Job Object wrapper for terminating a process and its descendants as a group, plus the
//! permanent named Job Objects that keep tracking their processes after this process exits and the
//! token privilege handling needed to create them.
//!
//! The crate is empty on non-windows targets.

#![cfg(windows)]
#![deny(missing_docs)]

mod job_handle;
mod permanent;
mod privileges;
mod temporary;

pub use job_handle::{
    JobAccounting, JobHandle, JobObjectError, resume_main_thread, spawn_suspended,
};
pub use permanent::{
    DELETE, InvalidJobName, InvalidJobNamePrefix, JobName, JobNamePrefix, PermanentJobObject,
    list_job_names, open_or_create_job_directory,
};
pub use privileges::{PrivilegeError, SE_CREATE_PERMANENT_PRIVILEGE, enable_privilege};
pub use temporary::TemporaryJobObject;
