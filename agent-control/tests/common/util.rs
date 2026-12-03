/// Returns the name of the current test by reading the test thread's name.
///
/// The Rust test harness names each test's thread after its full module path
/// (e.g. `on_host::scenarios::ac_self_update::test_agent_control_self_update_with_oci_registry`).
/// This gives a stable, unique-per-test identifier that is safe to use when
/// concurrent tests need to distinguish their own artifacts from one another.
pub(crate) fn current_test_id() -> String {
    std::thread::current()
        .name()
        .expect("thread name is expected to avoid collisions")
        .to_string()
}

/// An agent id that no other test is using, so tests that create resources named after the agent
/// (like cgroups) can run in parallel. It is built from the time at which it is created, so it is
/// also different on every run.
pub(crate) fn unique_agent_id() -> String {
    let nanoseconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("the system time is after the Unix epoch")
        .as_nanos();
    format!("t{nanoseconds:x}")
}

/// Gives a new Agent Control time to adopt the processes a previous one left running.
///
/// Without this wait, removing a sub-agent leaves its process running: Agent Control is not
/// supervising it yet and never will, so its cgroup is never removed. Remove this wait when
/// removing a sub-agent also cleans the resources of its executables.
pub(crate) fn wait_for_adoption() {
    std::thread::sleep(std::time::Duration::from_secs(15));
}
