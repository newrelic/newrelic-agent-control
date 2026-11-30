//! Integration tests of the public API against real Job Objects and process trees.
//!
//! Most tests run as any account. The `_with_privilege` ones create permanent jobs, which needs
//! `SeCreatePermanentPrivilege`. Elevated administrators do not hold it, but `SYSTEM` does:
//!
//! ```sh
//! gsudo --system cargo nextest run -p job-object --test job_objects --run-ignored only _with_privilege
//! ```
//!
//! The `_without_privilege` one checks what happens without it, so it needs an account that does
//! not hold it, such as an administrator:
//!
//! ```sh
//! cargo nextest run -p job-object --test job_objects --run-ignored only _without_privilege
//! ```

#![cfg(windows)]

#[path = "job_objects/helpers.rs"]
mod helpers;

use assert_matches::assert_matches;
use helpers::{
    DELETE, PING, Processes, TestJobName, gated_cmd, release, unique_job_name, wait_until,
};
use job_object::{
    JobAccounting, JobHandle, JobName, OnClose, PermanentJobObject, PrivilegeError,
    SE_CREATE_PERMANENT_PRIVILEGE, TemporaryJobObject, enable_privilege,
};
use rstest::rstest;
use std::any::Any;
use std::process::Child;
use std::time::Duration;
use windows::Win32::System::SystemServices::{
    JOB_OBJECT_ASSIGN_PROCESS, JOB_OBJECT_QUERY, JOB_OBJECT_SET_ATTRIBUTES, JOB_OBJECT_TERMINATE,
};
use windows::Win32::System::Threading::CreateEventW;
use windows::core::{HSTRING, Owned};

/// A process tree started by [gated_cmd]: the script of its root, and how many processes it has
/// once grown.
struct Tree {
    script: String,
    size: u32,
}

/// `cmd` running a `ping`: a child and a grandchild.
fn child_and_grandchild() -> Tree {
    Tree {
        script: PING.to_string(),
        size: 2,
    }
}

/// `cmd` running another `cmd` running a `ping`: three generations.
fn three_generations() -> Tree {
    Tree {
        script: format!("cmd /C {PING}"),
        size: 3,
    }
}

/// Starts `tree` in `job`, and waits until all its processes are in it. Returns its root and the
/// processes of the whole tree, the root included.
fn grow_tree_in(job: &JobHandle, tree: Tree) -> (Child, Processes) {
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

#[test]
fn kill_terminates_every_generation_of_the_tree() {
    let job = TemporaryJobObject::new(OnClose::Kill).unwrap();
    let (_root, tree) = grow_tree_in(&job, three_generations());

    job.kill().unwrap();

    wait_until("every process of the tree to exit", || tree.running() == 0);
    assert_eq!(tree.count(), 3);
}

#[test]
fn dropping_a_temporary_job_terminates_its_tree() {
    let job = TemporaryJobObject::new(OnClose::Kill).unwrap();
    let (_root, tree) = grow_tree_in(&job, child_and_grandchild());

    drop(job);

    wait_until("every process of the tree to exit", || tree.running() == 0);
}

#[test]
fn dropping_a_detaching_temporary_job_leaves_its_tree_running() {
    let job = TemporaryJobObject::new(OnClose::Detach).unwrap();
    let (_root, tree) = grow_tree_in(&job, child_and_grandchild());

    drop(job);

    // Nothing terminates the tree, not even late: only the handles of the test reach it now.
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(tree.running(), 2);
}

#[test]
fn an_orphaned_grandchild_stays_in_the_job() {
    let job = TemporaryJobObject::new(OnClose::Kill).unwrap();
    // `start /B` runs `ping` without waiting for it, so `cmd` exits and leaves it orphaned.
    let mut child = gated_cmd(&format!("start /B {PING}"));
    job.assign_process(&child).unwrap();
    release(&mut child);

    wait_until("cmd to exit after starting ping", || {
        child.try_wait().unwrap().is_some()
    });
    wait_until("only the orphan to be left in the job", || {
        job.accounting().unwrap().active_processes == 1
    });

    let accounting = job.accounting().unwrap();
    assert_eq!(
        accounting,
        JobAccounting {
            active_processes: 1,
            total_processes: 2
        }
    );
    let pids = job.process_ids().unwrap();
    assert!(!pids.contains(&child.id()), "{pids:?}");
    let orphan = Processes::in_job(&job);

    job.kill().unwrap();

    wait_until("the orphan to exit", || orphan.running() == 0);
}

#[test]
fn processes_in_the_job_cannot_start_children_beyond_the_limit() {
    let job = TemporaryJobObject::new(OnClose::Kill).unwrap();
    let mut child = gated_cmd(PING);
    job.assign_process(&child).unwrap();

    job.limit_active_processes(1).unwrap();
    release(&mut child);

    // `cmd` exits as soon as it fails to start `ping`, which would otherwise run for a minute.
    wait_until("cmd to give up starting ping", || {
        child.try_wait().unwrap().is_some()
    });
    assert_eq!(job.accounting().unwrap().total_processes, 1);
}

#[test]
fn a_tree_that_keeps_spawning_is_stopped_by_limiting_it_before_killing_it() {
    let job = TemporaryJobObject::new(OnClose::Kill).unwrap();
    let mut child = gated_cmd("for /L %i in (1,1,600) do @ping -n 2 127.0.0.1");
    job.assign_process(&child).unwrap();
    release(&mut child);
    wait_until("the loop to start a few pings", || {
        job.accounting().unwrap().total_processes >= 3
    });

    job.limit_active_processes(0).unwrap();
    job.kill().unwrap();

    // The limit keeps new processes out, so once empty the job stays empty.
    wait_until("the job to have no active process", || {
        job.accounting().unwrap().active_processes == 0
    });
}

#[test]
fn killing_one_job_leaves_another_running() {
    let killed = TemporaryJobObject::new(OnClose::Kill).unwrap();
    let kept = TemporaryJobObject::new(OnClose::Kill).unwrap();
    let (_killed_root, killed_tree) = grow_tree_in(&killed, child_and_grandchild());
    let (_kept_root, kept_tree) = grow_tree_in(&kept, child_and_grandchild());

    killed.kill().unwrap();

    wait_until("every process of the killed tree to exit", || {
        killed_tree.running() == 0
    });
    assert_eq!(kept_tree.running(), 2);
    assert_eq!(kept.accounting().unwrap().active_processes, 2);
}

#[test]
fn opening_a_job_that_does_not_exist_returns_none() {
    let name = unique_job_name("missing");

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
    let name = unique_job_name("no-privilege");

    let err = PermanentJobObject::new(&name).err().unwrap();

    assert!(
        err.to_string().contains("making it permanent"),
        "unexpected error: {err}"
    );
    assert!(
        PermanentJobObject::open(&name, JOB_OBJECT_QUERY)
            .unwrap()
            .is_none()
    );
}

#[test]
#[ignore = "requires SeCreatePermanentPrivilege"]
fn a_tree_outlives_its_job_handles_and_is_adopted_by_name_with_privilege() {
    let name = TestJobName::new("adopted");
    let job = PermanentJobObject::new(&name).unwrap();
    let (_root, tree) = grow_tree_in(&job, three_generations());
    let mut pids = job.process_ids().unwrap();

    // As when Agent Control exits: no handle to the job is left.
    drop(job);
    assert_eq!(tree.running(), 3);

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

    adopted.limit_active_processes(0).unwrap();
    adopted.kill().unwrap();

    wait_until("the job to have no active process", || {
        adopted.accounting().unwrap().active_processes == 0
    });
    // The job stops counting a process slightly before the process has fully exited.
    wait_until("every process of the tree to exit", || tree.running() == 0);
}

#[test]
#[ignore = "requires SeCreatePermanentPrivilege"]
fn a_job_made_temporary_loses_its_name_but_not_its_processes_with_privilege() {
    let name = TestJobName::new("made-temporary");
    let job = PermanentJobObject::new(&name).unwrap();
    let (_root, tree) = grow_tree_in(&job, child_and_grandchild());

    job.make_temporary().unwrap();
    drop(job);

    // The name went away with the last handle, but nothing killed the processes: they are only
    // reachable through the handles of the test.
    assert!(
        PermanentJobObject::open(&name, JOB_OBJECT_QUERY)
            .unwrap()
            .is_none()
    );
    assert_eq!(tree.running(), 2);
}

#[test]
#[ignore = "requires SeCreatePermanentPrivilege"]
fn a_job_can_be_reopened_with_other_access_rights_with_privilege() {
    let name = TestJobName::new("reopened");
    let job = PermanentJobObject::new(&name).unwrap();
    let (_root, tree) = grow_tree_in(&job, child_and_grandchild());
    drop(job);

    let query_only = PermanentJobObject::open(&name, JOB_OBJECT_QUERY)
        .unwrap()
        .unwrap();
    assert!(query_only.kill().is_err());
    assert_eq!(tree.running(), 2);

    // A new handle with the missing right does what the first one could not.
    let terminator = PermanentJobObject::open(&name, JOB_OBJECT_TERMINATE)
        .unwrap()
        .unwrap();
    terminator.kill().unwrap();

    // The first handle keeps its own rights: it still queries the job, and still cannot kill it.
    wait_until("the job to have no active process", || {
        query_only.accounting().unwrap().active_processes == 0
    });
    assert!(query_only.kill().is_err());
}

#[rstest]
#[case::by_a_job("job", squat_with_a_job)]
#[case::by_an_event("event", squat_with_an_event)]
#[ignore = "requires SeCreatePermanentPrivilege"]
fn creating_a_permanent_job_fails_if_its_name_is_taken_with_privilege(
    #[case] squatter: &str,
    #[case] squat: fn(&JobName) -> Box<dyn Any>,
) {
    let name = TestJobName::new(&format!("taken-by-{squatter}"));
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

fn squat_with_a_job(name: &JobName) -> Box<dyn Any> {
    Box::new(PermanentJobObject::new(name).unwrap())
}

fn squat_with_an_event(name: &JobName) -> Box<dyn Any> {
    let event = unsafe { CreateEventW(None, true, false, &HSTRING::from(name.as_ref())) };
    Box::new(unsafe { Owned::new(event.unwrap()) })
}

/// An operation of the public API that needs an access right on an opened job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Operation {
    Query,
    Limit,
    Assign,
    MakeTemporary,
    Kill,
}

#[rstest]
#[case::query(JOB_OBJECT_QUERY, &[Operation::Query])]
#[case::set_attributes_alone(JOB_OBJECT_SET_ATTRIBUTES, &[])]
#[case::set_attributes_and_query(
    JOB_OBJECT_SET_ATTRIBUTES | JOB_OBJECT_QUERY,
    &[Operation::Query, Operation::Limit]
)]
#[case::assign_process(JOB_OBJECT_ASSIGN_PROCESS, &[Operation::Assign])]
#[case::delete(DELETE, &[Operation::MakeTemporary])]
#[case::terminate(JOB_OBJECT_TERMINATE, &[Operation::Kill])]
#[ignore = "requires SeCreatePermanentPrivilege"]
fn an_opened_job_allows_only_the_operations_of_its_access_rights_with_privilege(
    #[case] access: u32,
    #[case] expected: &[Operation],
) {
    let name = TestJobName::new(&format!("access-{access:#x}"));
    let _job = PermanentJobObject::new(&name).unwrap();
    let opened = PermanentJobObject::open(&name, access).unwrap().unwrap();
    let mut process = gated_cmd(PING);
    let cleanup = Processes::of_child(&process);

    let mut allowed = Vec::new();
    if opened.accounting().is_ok() && opened.process_ids().is_ok() {
        allowed.push(Operation::Query);
    }
    if opened.limit_active_processes(10).is_ok() {
        allowed.push(Operation::Limit);
    }
    if opened.assign_process(&process).is_ok() {
        allowed.push(Operation::Assign);
    }
    if opened.make_temporary().is_ok() {
        allowed.push(Operation::MakeTemporary);
    }
    if opened.kill().is_ok() {
        allowed.push(Operation::Kill);
    }

    assert_eq!(allowed, expected);
    drop(cleanup);
    process.wait().unwrap();
}
