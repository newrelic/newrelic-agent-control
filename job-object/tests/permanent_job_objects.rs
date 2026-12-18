//! Integration tests of [job_object::PermanentJobObject] against real process trees.
//!
//! Most tests run as any account. The `_with_privilege` ones create permanent jobs, which needs
//! `SeCreatePermanentPrivilege`. Elevated administrators do not hold it, but `SYSTEM` does:
//!
//! ```sh
//! gsudo --system cargo nextest run -p job-object --test permanent_job_objects --run-ignored only _with_privilege
//! ```
//!
//! The `_without_privilege` one checks what happens without it, so it needs an account that does
//! not hold it, such as an administrator:
//!
//! ```sh
//! cargo nextest run -p job-object --test permanent_job_objects --run-ignored only _without_privilege
//! ```

#![cfg(windows)]

mod common;

use assert_matches::assert_matches;
use common::{
    PING, Processes, REMOVE_ACCESS, TIMEOUT, TestJobName, assert_still_running,
    child_and_grandchild, ensure_job_directory, gated_cmd, grow_tree_in, three_generations,
    unique_job_name, wait_until,
};
use job_object::{
    DELETE, JobName, PermanentJobObject, PrivilegeError, SE_CREATE_PERMANENT_PRIVILEGE,
    enable_privilege, list_job_names, resume_main_thread, spawn_suspended,
};
use rstest::rstest;
use std::any::Any;
use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};
use windows::Win32::System::JobObjects::CreateJobObjectW;
use windows::Win32::System::SystemServices::{
    JOB_OBJECT_ASSIGN_PROCESS, JOB_OBJECT_QUERY, JOB_OBJECT_SET_ATTRIBUTES, JOB_OBJECT_TERMINATE,
};
use windows::Win32::System::Threading::CreateEventW;
use windows::core::{HSTRING, Owned};

#[test]
fn opening_a_job_that_does_not_exist_returns_none() {
    let name = unique_job_name();

    assert!(
        PermanentJobObject::open(&name, JOB_OBJECT_QUERY)
            .unwrap()
            .is_none()
    );
}

#[test]
#[ignore = "requires an account without SeCreatePermanentPrivilege"]
fn creating_a_permanent_job_without_privilege_fails_and_leaves_no_name() {
    assert_matches!(
        enable_privilege(SE_CREATE_PERMANENT_PRIVILEGE),
        Err(PrivilegeError::NotHeld(_))
    );
    let name = unique_job_name();

    // Without the privilege, making the job directory permanent fails if this creates it, and
    // opening it fails if `SYSTEM` already did.
    assert!(PermanentJobObject::new(&name).is_err());
    assert!(
        PermanentJobObject::open(&name, JOB_OBJECT_QUERY)
            .unwrap()
            .is_none()
    );
}

#[test]
#[ignore = "requires SeCreatePermanentPrivilege"]
fn a_tree_outlives_its_job_handles_and_is_adopted_by_name_with_privilege() {
    let name = TestJobName::new();
    let job = PermanentJobObject::new(&name).unwrap();
    let (_root, tree) = grow_tree_in(&job, three_generations());
    let mut pids = job.process_ids().unwrap();

    // As when Agent Control exits: no handle to the job is left.
    drop(job);
    assert_still_running(&tree, 3);

    // As when Agent Control starts again: the job is found by name, with the same processes.
    let adopted = PermanentJobObject::open(
        &name,
        JOB_OBJECT_QUERY | JOB_OBJECT_SET_ATTRIBUTES | JOB_OBJECT_TERMINATE,
    )
    .unwrap()
    .expect("the job should keep its name");
    let mut adopted_pids = adopted.process_ids().unwrap();
    pids.sort();
    adopted_pids.sort();
    assert_eq!(adopted_pids, pids);

    adopted.block_new_processes().unwrap();
    adopted.terminate_processes().unwrap();

    wait_until("the job to have no active process", || {
        adopted.accounting().unwrap().active_processes == 0
    });
    // The job stops counting a process slightly before the process has fully exited.
    wait_until("every process of the tree to exit", || tree.running() == 0);
}

#[test]
#[ignore = "requires SeCreatePermanentPrivilege"]
fn open_or_create_creates_the_job_once_and_then_reuses_it_with_privilege() {
    let name = TestJobName::new();
    assert!(
        PermanentJobObject::open(&name, JOB_OBJECT_QUERY)
            .unwrap()
            .is_none()
    );

    let created = PermanentJobObject::open_or_create(&name).unwrap();
    let (_root, tree) = grow_tree_in(&created, child_and_grandchild());
    let mut pids = created.process_ids().unwrap();
    drop(created);

    // Where `new` would fail because the name is taken, the existing job is reused, with the
    // rights to manage it.
    let reused = PermanentJobObject::open_or_create(&name).unwrap();
    let mut reused_pids = reused.process_ids().unwrap();
    pids.sort();
    reused_pids.sort();
    assert_eq!(reused_pids, pids);
    reused.terminate_processes().unwrap();
    wait_until("every process of the tree to exit", || tree.running() == 0);
}

#[test]
#[ignore = "requires SeCreatePermanentPrivilege"]
fn removing_a_job_terminates_its_processes_and_frees_its_name_with_privilege() {
    let name = TestJobName::new();
    let job = PermanentJobObject::new(&name).unwrap();
    let (_root, tree) = grow_tree_in(&job, child_and_grandchild());

    job.terminate_processes_and_remove(TIMEOUT).unwrap();

    wait_until("every process of the tree to exit", || tree.running() == 0);
    assert!(
        PermanentJobObject::open(&name, JOB_OBJECT_QUERY)
            .unwrap()
            .is_none()
    );

    // The freed name can be claimed again, by a job unrelated to the removed one.
    let recreated = PermanentJobObject::new(&name).unwrap();
    assert_eq!(recreated.accounting().unwrap().active_processes, 0);

    // Removing blocked new processes in the removed job only, the recreated one accepts them.
    let (_new_root, new_tree) = grow_tree_in(&recreated, child_and_grandchild());
    assert_eq!(new_tree.running(), 2);
    recreated.terminate_processes().unwrap();
    wait_until("every process of the new tree to exit", || {
        new_tree.running() == 0
    });
}

#[test]
#[ignore = "requires SeCreatePermanentPrivilege"]
fn a_job_that_fails_to_be_removed_keeps_its_name_and_processes_with_privilege() {
    let name = TestJobName::new();
    let job = PermanentJobObject::new(&name).unwrap();
    let (_root, tree) = grow_tree_in(&job, child_and_grandchild());
    // It can block new processes and make the job temporary, but not terminate its processes.
    let cannot_terminate = PermanentJobObject::open(&name, REMOVE_ACCESS & !JOB_OBJECT_TERMINATE)
        .unwrap()
        .unwrap();

    assert!(
        cannot_terminate
            .terminate_processes_and_remove(TIMEOUT)
            .is_err()
    );

    // It failed before making the job temporary, so the job can still be found and removed.
    drop(job);
    assert!(
        PermanentJobObject::open(&name, JOB_OBJECT_QUERY)
            .unwrap()
            .is_some()
    );
    assert_still_running(&tree, 2);
}

#[test]
#[ignore = "requires SeCreatePermanentPrivilege"]
fn a_job_can_be_reopened_with_other_access_rights_with_privilege() {
    let name = TestJobName::new();
    let job = PermanentJobObject::new(&name).unwrap();
    let (_root, tree) = grow_tree_in(&job, child_and_grandchild());
    drop(job);

    let query_only = PermanentJobObject::open(&name, JOB_OBJECT_QUERY)
        .unwrap()
        .unwrap();
    assert!(query_only.terminate_processes().is_err());
    assert_eq!(tree.running(), 2);

    // A new handle with the missing right does what the first one could not.
    let terminator = PermanentJobObject::open(&name, JOB_OBJECT_TERMINATE)
        .unwrap()
        .unwrap();
    terminator.terminate_processes().unwrap();

    // The first handle keeps its own rights: it still queries the job, and still cannot terminate
    // its processes.
    wait_until("the job to have no active process", || {
        query_only.accounting().unwrap().active_processes == 0
    });
    assert!(query_only.terminate_processes().is_err());
}

#[test]
#[ignore = "requires SeCreatePermanentPrivilege"]
fn opening_a_name_taken_by_another_kind_of_object_fails_with_privilege() {
    let name = unique_job_name();
    let _squatter = squat_with_an_event(&name);

    assert!(PermanentJobObject::open(&name, JOB_OBJECT_QUERY).is_err());
}

#[test]
#[ignore = "requires SeCreatePermanentPrivilege"]
fn opening_a_job_secured_otherwise_fails_with_privilege() {
    let name = unique_job_name();
    ensure_job_directory();
    // As another process could create it: with the default security of its account, which sets
    // another owner or DACL depending on the account. It is temporary, so it goes away with the
    // handle.
    let job = unsafe { CreateJobObjectW(None, &win32_name(&name)) };
    // Safety: the handle was just created and is owned here.
    let _job = unsafe { Owned::new(job.unwrap()) };

    let err = PermanentJobObject::open(&name, JOB_OBJECT_QUERY)
        .err()
        .expect("a job secured otherwise should be rejected");

    // The default owner of the jobs of an account like `SYSTEM` is not the account itself.
    assert!(err.to_string().contains("is untrusted"), "{err}");
}

#[rstest]
#[case::by_a_job(squat_with_a_job)]
#[case::by_an_event(squat_with_an_event)]
#[ignore = "requires SeCreatePermanentPrivilege"]
fn creating_a_permanent_job_fails_if_its_name_is_taken_with_privilege(
    #[case] squat: fn(&JobName) -> Box<dyn Any>,
) {
    let name = TestJobName::new();
    let _squatter = squat(&name);

    let err = PermanentJobObject::new(&name).err().unwrap();

    assert_eq!(
        err.to_string(),
        format!(
            "creating permanent JobObject {}: name already exists",
            *name
        )
    );
}

#[test]
#[ignore = "requires SeCreatePermanentPrivilege"]
fn creating_a_permanent_job_over_an_existing_one_leaves_it_untouched_with_privilege() {
    let name = TestJobName::new();
    let existing = PermanentJobObject::new(&name).unwrap();
    let (_root, tree) = grow_tree_in(&existing, child_and_grandchild());
    let mut pids = existing.process_ids().unwrap();

    assert!(PermanentJobObject::new(&name).is_err());

    // The failed creation only closed its own handle to the existing job, which is still permanent
    // and keeps its processes once the original handle is closed too.
    drop(existing);
    assert_still_running(&tree, 2);
    let reopened = PermanentJobObject::open(&name, JOB_OBJECT_QUERY)
        .unwrap()
        .expect("the job should keep its name");
    let mut reopened_pids = reopened.process_ids().unwrap();
    pids.sort();
    reopened_pids.sort();
    assert_eq!(reopened_pids, pids);
}

#[test]
#[ignore = "requires SeCreatePermanentPrivilege"]
fn a_spawned_process_is_resumed_and_counted_by_its_permanent_job_with_privilege() {
    let name = TestJobName::new();
    let (job, mut child) = PermanentJobObject::new_with_spawned_process(
        &name,
        Command::new("cmd").raw_arg("/C exit 7"),
    )
    .unwrap();

    // A suspended process runs none of its code, so it could neither exit by itself nor with the
    // code of its own command: getting 7 means it was resumed.
    assert_eq!(child.wait().unwrap().code(), Some(7));
    // The job counts the processes it ever had, so it shows the process joined it, even though
    // it already exited.
    drop(job);
    let reopened = PermanentJobObject::open(&name, JOB_OBJECT_QUERY)
        .unwrap()
        .expect("the job should keep its name");
    assert_eq!(reopened.accounting().unwrap().total_processes, 1);
}

#[test]
#[ignore = "requires SeCreatePermanentPrivilege"]
fn a_job_named_after_the_pid_of_its_process_is_found_by_name_with_privilege() {
    // The process must exist before the job, since its pid is part of the job name.
    let mut process = spawn_suspended(
        Command::new("ping")
            .args(["-n", "60", "127.0.0.1"])
            .stdout(Stdio::null()),
    )
    .unwrap();
    let _cleanup = Processes::of_child(&process);
    let name = TestJobName::with_suffix(&format!("pid-{}", process.id()));
    assert!(
        name.to_string()
            .ends_with(&format!("-pid-{}", process.id()))
    );

    let job = PermanentJobObject::new(&name).unwrap();
    job.assign_process(&process).unwrap();
    resume_main_thread(&process).unwrap();
    drop(job);

    let reopened = PermanentJobObject::open(&name, REMOVE_ACCESS)
        .unwrap()
        .expect("the job should keep its name");
    assert_eq!(reopened.process_ids().unwrap(), vec![process.id()]);
    assert!(is_listed(&name));

    reopened.terminate_processes_and_remove(TIMEOUT).unwrap();
    process.wait().unwrap();
    assert!(!is_listed(&name));
}

#[test]
#[ignore = "requires SeCreatePermanentPrivilege"]
fn listing_finds_permanent_jobs_after_their_handles_are_closed_with_privilege() {
    let first = TestJobName::new();
    let second = TestJobName::new();
    // Create permanent jobs and close the handles; the jobs remain until their names are dropped.
    drop(PermanentJobObject::new(&first).unwrap());
    drop(PermanentJobObject::new(&second).unwrap());

    assert!(is_listed(&first));
    assert!(is_listed(&second));
}

#[test]
#[ignore = "requires SeCreatePermanentPrivilege"]
fn a_listed_job_can_be_opened_and_removed_with_privilege() {
    let name = TestJobName::new();
    let job = PermanentJobObject::new(&name).unwrap();
    let (_root, tree) = grow_tree_in(&job, child_and_grandchild());
    drop(job);

    let listed = list_job_names()
        .unwrap()
        .into_iter()
        .find(|n| n == &*name)
        .expect("the job should be listed");
    PermanentJobObject::open(&listed, REMOVE_ACCESS)
        .unwrap()
        .unwrap()
        .terminate_processes_and_remove(TIMEOUT)
        .unwrap();

    wait_until("every process of the tree to exit", || tree.running() == 0);
    assert!(!is_listed(&name));
}

#[test]
#[ignore = "requires SeCreatePermanentPrivilege"]
fn listing_ignores_objects_in_the_job_directory_that_are_not_jobs_with_privilege() {
    let name = unique_job_name();
    let _squatter = squat_with_an_event(&name);

    assert!(!is_listed(&name));
}

/// Whether the listing includes `name`. Tests check for their own names instead of comparing the whole
/// list: the job directory is shared by every process of the account, so jobs of other tests
/// running in parallel, or of Agent Control itself, are listed too.
fn is_listed(name: &JobName) -> bool {
    list_job_names().unwrap().contains(name)
}

fn squat_with_a_job(name: &JobName) -> Box<dyn Any> {
    Box::new(PermanentJobObject::new(name).unwrap())
}

/// The `Global\` alias of the NT path of `name`, for the Win32 functions that create the other
/// kinds of objects squatting a name.
fn win32_name(name: &JobName) -> HSTRING {
    HSTRING::from(format!(r"Global\_nr-ac\{}", name.as_ref()))
}

fn squat_with_an_event(name: &JobName) -> Box<dyn Any> {
    ensure_job_directory();
    let event = unsafe { CreateEventW(None, true, false, &win32_name(name)) };
    Box::new(unsafe { Owned::new(event.unwrap()) })
}

/// An operation of the public API that needs an access right on an opened job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Operation {
    Query,
    Assign,
    Block,
    Terminate,
    Remove,
}

#[rstest]
#[case::query(JOB_OBJECT_QUERY, &[Operation::Query])]
#[case::set_attributes_alone(JOB_OBJECT_SET_ATTRIBUTES, &[])]
#[case::set_attributes_and_query(
    JOB_OBJECT_SET_ATTRIBUTES | JOB_OBJECT_QUERY,
    &[Operation::Query, Operation::Block]
)]
#[case::assign_process(JOB_OBJECT_ASSIGN_PROCESS, &[Operation::Assign])]
#[case::terminate(JOB_OBJECT_TERMINATE, &[Operation::Terminate])]
#[case::delete_alone(DELETE, &[])]
#[case::every_right_remove_needs(
    REMOVE_ACCESS,
    &[Operation::Query, Operation::Block, Operation::Terminate, Operation::Remove]
)]
#[ignore = "requires SeCreatePermanentPrivilege"]
fn an_opened_job_allows_only_the_operations_of_its_access_rights_with_privilege(
    #[case] access: u32,
    #[case] expected: &[Operation],
) {
    let name = TestJobName::new();
    PermanentJobObject::new(&name).unwrap();
    let opened = PermanentJobObject::open(&name, access).unwrap().unwrap();
    let mut process = gated_cmd(PING);
    let cleanup = Processes::of_child(&process);

    let mut allowed = Vec::new();
    if opened.accounting().is_ok() && opened.process_ids().is_ok() {
        allowed.push(Operation::Query);
    }
    if opened.assign_process(&process).is_ok() {
        allowed.push(Operation::Assign);
    }
    // After the assignment, which a block would prevent.
    if opened.block_new_processes().is_ok() {
        allowed.push(Operation::Block);
    }
    if opened.terminate_processes().is_ok() {
        allowed.push(Operation::Terminate);
    }
    // Last, since it consumes the handle.
    if opened.terminate_processes_and_remove(TIMEOUT).is_ok() {
        allowed.push(Operation::Remove);
    }

    assert_eq!(allowed, expected);

    drop(cleanup);
    process.wait().unwrap();
}
