//! Helpers for the Job Object integration tests. Each test binary uses only some of them.

#![allow(dead_code)]

use job_object::{
    DELETE, JobHandle, JobName, PermanentJobObject, SE_CREATE_PERMANENT_PRIVILEGE, enable_privilege,
};
use std::ops::Deref;
use std::os::windows::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{HANDLE, WAIT_OBJECT_0};
use windows::Win32::System::SystemServices::{
    JOB_OBJECT_QUERY, JOB_OBJECT_SET_ATTRIBUTES, JOB_OBJECT_TERMINATE,
};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE, TerminateProcess, WaitForSingleObject,
};
use windows::core::Owned;

pub const TIMEOUT: Duration = Duration::from_secs(10);
const POLL_INTERVAL: Duration = Duration::from_millis(50);

/// How long a process being terminated can take to exit.
const EXIT_DELAY: Duration = Duration::from_secs(1);

/// The rights [PermanentJobObject::terminate_processes_and_remove] needs.
pub const REMOVE_ACCESS: u32 =
    JOB_OBJECT_QUERY | JOB_OBJECT_SET_ATTRIBUTES | JOB_OBJECT_TERMINATE | DELETE;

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

/// Asserts that `expected` of the `processes` are still running after an operation that must not
/// terminate them. Termination is asynchronous, so it first waits for [EXIT_DELAY]: checking right
/// away would also count processes that are being terminated.
pub fn assert_still_running(processes: &Processes, expected: usize) {
    std::thread::sleep(EXIT_DELAY);
    assert_eq!(processes.running(), expected);
}

/// Processes watched through handles opened while they run, so a pid reused once they exit is
/// never mistaken for them. On drop, the ones still running are terminated, so a failing test
/// leaves no process behind.
pub struct Processes(Vec<Owned<HANDLE>>);

impl Processes {
    /// Watches the processes currently in `job`.
    ///
    /// Each one is opened by pid and kept only if the job still lists it afterwards. An open handle
    /// keeps its pid from being reused, so a listed pid is the process that was opened. A process
    /// that exited before being opened, and whose pid went to an unrelated process, is not in the
    /// job, so it is never watched, nor terminated on drop.
    pub fn in_job(job: &JobHandle) -> Self {
        let opened = open_processes(&job.process_ids().unwrap());
        let still_in_job = job.process_ids().unwrap();
        let mut watched = Vec::new();
        for (pid, handle) in opened {
            if still_in_job.contains(&pid) {
                watched.push(handle);
            }
        }
        Self(watched)
    }

    /// Watches `child`, whose own handle keeps its pid from being reused.
    pub fn of_child(child: &Child) -> Self {
        let mut watched = Vec::new();
        for (_, handle) in open_processes(&[child.id()]) {
            watched.push(handle);
        }
        Self(watched)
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

/// Opens the processes in `pids` to wait for and terminate them, skipping the ones that already
/// exited.
fn open_processes(pids: &[u32]) -> Vec<(u32, Owned<HANDLE>)> {
    let mut opened = Vec::new();
    for &pid in pids {
        let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE | PROCESS_TERMINATE, false, pid) };
        if let Ok(handle) = handle {
            // Safety: the handle was just opened and is owned here.
            opened.push((pid, unsafe { Owned::new(handle) }));
        }
    }
    opened
}

impl Drop for Processes {
    fn drop(&mut self) {
        for handle in &self.0 {
            let _ = unsafe { TerminateProcess(**handle, 1) };
        }
    }
}

/// Name of a permanent job private to a single test, with the pid its object name ends with:
/// `tag` must be unique among the tests, and the pid of the test process tells test processes
/// apart.
///
/// Creating permanent jobs needs `SeCreatePermanentPrivilege`, so it is enabled first. On drop,
/// the job still holding the name is removed, so a failing test leaves neither processes nor
/// names behind.
pub struct TestJobName {
    name: JobName,
    pid: u32,
}

impl TestJobName {
    pub fn new() -> Self {
        Self::with_pid(unique_job_name(), std::process::id())
    }

    /// The name of the job of the process `pid`, e.g. the one [PermanentJobObject::new_with_spawned_process]
    /// started with `name`, see [unique_job_name].
    pub fn with_pid(name: JobName, pid: u32) -> Self {
        enable_permanent_privilege();
        Self { name, pid }
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }
}

pub fn enable_permanent_privilege() {
    enable_privilege(SE_CREATE_PERMANENT_PRIVILEGE).expect(
        "run the `_with_privilege` tests as an account holding SeCreatePermanentPrivilege, e.g. SYSTEM",
    );
}

impl Deref for TestJobName {
    type Target = JobName;

    fn deref(&self) -> &JobName {
        &self.name
    }
}

impl Drop for TestJobName {
    fn drop(&mut self) {
        if let Ok(Some(job)) = PermanentJobObject::open(&self.name, self.pid, REMOVE_ACCESS) {
            let _ = job.terminate_processes_and_remove(TIMEOUT);
        }
    }
}

/// Job name unique to each call, to the running test, or the case of a parametrized test. It is
/// built from the name of the test thread, which libtest sets to the test path, and a counter, so
/// a test can ask for several. Pair it with the pid of the test process, so processes running the
/// same test do not share the object name.
pub fn unique_job_name() -> JobName {
    let thread = std::thread::current();
    let test = thread
        .name()
        .expect("job names are built from the thread of the running test")
        .replace("::", "-")
        .replace(
            |c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'),
            "_",
        );
    // Counter needed because more than one job can created from the same test
    static CALLS: AtomicU32 = AtomicU32::new(0);
    let call = CALLS.fetch_add(1, Ordering::Relaxed);
    JobName::try_from(format!("integration-test-{test}-{call}")).unwrap()
}

/// Creates the job directory if it does not exist, for the tests that create objects in it without
/// [PermanentJobObject::new], which is what creates it. It needs `SeCreatePermanentPrivilege`.
pub fn ensure_job_directory() {
    let name = TestJobName::new();
    PermanentJobObject::new(&name, name.pid()).unwrap();
}

/// A process tree started by [gated_cmd]: the script of its root, and how many processes it has
/// once grown.
pub struct Tree {
    pub script: String,
    pub size: u32,
}

/// `cmd` running a `ping`: a child and a grandchild.
pub fn child_and_grandchild() -> Tree {
    Tree {
        script: PING.to_string(),
        size: 2,
    }
}

/// `cmd` running another `cmd` running a `ping`: three generations.
pub fn three_generations() -> Tree {
    Tree {
        script: format!("cmd /C {PING}"),
        size: 3,
    }
}

/// Starts `tree` in `job`, and waits until all its processes are in it. Returns its root and the
/// processes of the whole tree, the root included.
pub fn grow_tree_in(job: &JobHandle, tree: Tree) -> (Child, Processes) {
    let mut root = gated_cmd(&tree.script);
    job.assign_process(&root).unwrap();
    release(&mut root);
    wait_until("the whole tree to join the job", || {
        job.accounting().unwrap().active_processes == tree.size
    });
    let pids = job.process_ids().unwrap();
    assert!(pids.contains(&root.id()), "{pids:?}");
    (root, Processes::in_job(job))
}
