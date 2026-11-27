//! Helpers for the Job Object integration tests.

use job_object::{JobName, PermanentJobObject, SE_CREATE_PERMANENT_PRIVILEGE, enable_privilege};
use std::ops::Deref;
use std::os::windows::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{ERROR_SUCCESS, HANDLE, HLOCAL, LocalFree, WAIT_OBJECT_0};
use windows::Win32::Security::Authorization::{
    ConvertSecurityDescriptorToStringSecurityDescriptorW, GetSecurityInfo, SDDL_REVISION_1,
    SE_KERNEL_OBJECT,
};
use windows::Win32::Security::{
    DACL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR,
};
use windows::Win32::System::JobObjects::OpenJobObjectW;
use windows::Win32::System::SystemServices::JOB_OBJECT_TERMINATE;
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE, TerminateProcess, WaitForSingleObject,
};
use windows::core::{HSTRING, Owned, PWSTR};

const TIMEOUT: Duration = Duration::from_secs(10);
const POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Standard right to delete an object, which [PermanentJobObject::make_temporary] needs.
pub const DELETE: u32 = 0x0001_0000;
/// Standard right to read the owner and DACL of an object.
const READ_CONTROL: u32 = 0x0002_0000;

/// A `ping` that runs for about a minute, longer than any test needs a process alive.
pub const PING: &str = "ping -n 60 127.0.0.1";

/// Starts `cmd /C <script>`, which runs `script` only once [release] closes its stdin.
///
/// Until then it waits in `set /p`, a `cmd` builtin, so the tree is a single process and can be
/// assigned to a job before it grows: processes started before the assignment would never join
/// the job. The output of the whole tree is discarded.
pub fn gated_cmd(script: &str) -> Child {
    Command::new("cmd")
        .raw_arg(format!("/C set /p gate= & {script}"))
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("starting cmd")
}

/// Lets a process started by [gated_cmd] run its script.
pub fn release(child: &mut Child) {
    drop(child.stdin.take());
}

pub fn wait_until(what: &str, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + TIMEOUT;
    while !condition() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(POLL_INTERVAL);
    }
}

/// Processes watched through handles opened while they run, so a pid reused once they exit is
/// never mistaken for them. On drop, the ones still running are terminated, so a failing test
/// leaves no process behind.
pub struct Processes(Vec<Owned<HANDLE>>);

impl Processes {
    /// Watches the processes in `pids`, skipping the ones that already exited.
    pub fn watch(pids: &[u32]) -> Self {
        let mut handles = Vec::new();
        for &pid in pids {
            let opened =
                unsafe { OpenProcess(PROCESS_SYNCHRONIZE | PROCESS_TERMINATE, false, pid) };
            if let Ok(handle) = opened {
                // Safety: the handle was just opened and is owned here.
                handles.push(unsafe { Owned::new(handle) });
            }
        }
        Self(handles)
    }

    /// Number of watched processes.
    pub fn count(&self) -> usize {
        self.0.len()
    }

    /// Number of watched processes still running.
    pub fn running(&self) -> usize {
        let mut running = 0;
        for handle in &self.0 {
            if unsafe { WaitForSingleObject(**handle, 0) } != WAIT_OBJECT_0 {
                running += 1;
            }
        }
        running
    }
}

impl Drop for Processes {
    fn drop(&mut self) {
        for handle in &self.0 {
            let _ = unsafe { TerminateProcess(**handle, 1) };
        }
    }
}

/// Name of a permanent job private to a single test: `tag` must be unique among the tests, and
/// the pid tells test processes apart.
///
/// Creating permanent jobs needs `SeCreatePermanentPrivilege`, so it is enabled first. On drop,
/// the job still holding the name is made temporary and killed, so a failing test leaves neither
/// processes nor names behind.
pub struct TestJobName(JobName);

impl TestJobName {
    pub fn new(tag: &str) -> Self {
        enable_privilege(SE_CREATE_PERMANENT_PRIVILEGE).expect(
            "run the root-required tests as an account holding SeCreatePermanentPrivilege, e.g. SYSTEM",
        );
        Self(unique_job_name(tag))
    }
}

impl Deref for TestJobName {
    type Target = JobName;

    fn deref(&self) -> &JobName {
        &self.0
    }
}

impl Drop for TestJobName {
    fn drop(&mut self) {
        if let Ok(Some(job)) = PermanentJobObject::open(&self.0, JOB_OBJECT_TERMINATE | DELETE) {
            let _ = job.make_temporary();
            let _ = job.kill();
        }
    }
}

/// Job name for the test `tag`, unique across test processes.
pub fn unique_job_name(tag: &str) -> JobName {
    let exec_id = format!("{tag}-{}", std::process::id());
    JobName::for_executable("integration-test", &exec_id).unwrap()
}

/// Owner and DACL of the job `name` as SDDL, using the aliases Windows knows, e.g. `SY` for SYSTEM.
pub fn owner_and_dacl(name: &JobName) -> String {
    let handle = unsafe { OpenJobObjectW(READ_CONTROL, false, &HSTRING::from(name.as_ref())) }
        .expect("opening the job to read its security descriptor");
    // Safety: the handle was just opened and is owned here.
    let handle = unsafe { Owned::new(handle) };

    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    let status = unsafe {
        GetSecurityInfo(
            *handle,
            SE_KERNEL_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            None,
            None,
            None,
            None,
            Some(&mut descriptor),
        )
    };
    assert_eq!(status, ERROR_SUCCESS, "reading the security descriptor");

    let mut sddl = PWSTR::null();
    let converted = unsafe {
        ConvertSecurityDescriptorToStringSecurityDescriptorW(
            descriptor,
            SDDL_REVISION_1,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &mut sddl,
            None,
        )
    };
    let text = converted.map(|()| String::from_utf16_lossy(unsafe { sddl.as_wide() }));
    unsafe {
        LocalFree(Some(HLOCAL(sddl.0.cast())));
        LocalFree(Some(HLOCAL(descriptor.0)));
    }
    text.expect("converting the security descriptor to SDDL")
}
