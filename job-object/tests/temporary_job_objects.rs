//! Integration tests of [job_object::TemporaryJobObject] against real process trees. They run as
//! any account.

#![cfg(windows)]

mod common;

use common::{
    PING, Processes, child_and_grandchild, gated_cmd, grow_tree_in, release, three_generations,
    wait_until,
};
use job_object::{JobAccounting, OnClose, TemporaryJobObject};
use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::Duration;

#[test]
fn terminating_the_processes_reaches_every_generation_of_the_tree() {
    let job = TemporaryJobObject::new(OnClose::Kill).unwrap();
    let (_root, tree) = grow_tree_in(&job, three_generations());

    job.terminate_processes().unwrap();

    wait_until("every process of the tree to exit", || tree.running() == 0);
    assert_eq!(tree.count(), 3);
    // The job no longer lists them, but still counts them among the processes it ever had.
    assert_eq!(job.process_ids().unwrap(), Vec::<u32>::new());
    assert_eq!(
        job.accounting().unwrap(),
        JobAccounting {
            active_processes: 0,
            total_processes: 3
        }
    );
}

#[test]
fn terminating_the_processes_again_reaches_the_ones_that_joined_since() {
    let job = TemporaryJobObject::new(OnClose::Kill).unwrap();
    let (_first_root, first_tree) = grow_tree_in(&job, child_and_grandchild());
    job.terminate_processes().unwrap();
    wait_until("every process of the first tree to exit", || {
        first_tree.running() == 0
    });

    // A call on a job with no process left succeeds, and the job stays usable.
    job.terminate_processes().unwrap();
    let (_second_root, second_tree) = grow_tree_in(&job, child_and_grandchild());

    job.terminate_processes().unwrap();
    wait_until("every process of the second tree to exit", || {
        second_tree.running() == 0
    });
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

    job.terminate_processes().unwrap();

    wait_until("the orphan to exit", || orphan.running() == 0);
}

#[test]
fn processes_in_the_job_cannot_start_children_once_new_processes_are_blocked() {
    let job = TemporaryJobObject::new(OnClose::Kill).unwrap();
    let mut child = gated_cmd(PING);
    job.assign_process(&child).unwrap();

    job.block_new_processes().unwrap();
    release(&mut child);

    // `cmd` exits as soon as it fails to start `ping`, which would otherwise run for a minute.
    wait_until("cmd to give up starting ping", || {
        child.try_wait().unwrap().is_some()
    });
    assert_eq!(job.accounting().unwrap().total_processes, 1);
}

#[test]
fn terminating_one_job_leaves_another_running() {
    let terminated = TemporaryJobObject::new(OnClose::Kill).unwrap();
    let kept = TemporaryJobObject::new(OnClose::Kill).unwrap();
    let (_terminated_root, terminated_tree) = grow_tree_in(&terminated, child_and_grandchild());
    let (_kept_root, kept_tree) = grow_tree_in(&kept, child_and_grandchild());

    terminated.terminate_processes().unwrap();

    wait_until("every process of the terminated tree to exit", || {
        terminated_tree.running() == 0
    });
    assert_eq!(kept_tree.running(), 2);
    assert_eq!(kept.accounting().unwrap().active_processes, 2);
}

/// `cmd` running a `ping`, with its output discarded.
fn cmd_running_ping() -> Command {
    let mut command = Command::new("cmd");
    command
        .raw_arg(format!("/C {PING}"))
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command
}

#[test]
fn a_spawned_process_runs_in_the_job_together_with_its_children() {
    let job = TemporaryJobObject::new(OnClose::Kill).unwrap();

    let mut root = job.spawn(&mut cmd_running_ping()).unwrap();

    // The child `ping` only exists if the root was resumed, and it joins the job because the root
    // was in it before running anything.
    wait_until("the root and its child to join the job", || {
        job.accounting().unwrap().active_processes == 2
    });
    assert!(job.process_ids().unwrap().contains(&root.id()));
    let tree = Processes::in_job(&job);
    assert_eq!(tree.count(), 2);

    drop(job);
    wait_until("every process of the tree to exit", || tree.running() == 0);
    root.wait().unwrap();
}

#[test]
fn spawning_a_missing_program_fails_without_adding_processes_to_the_job() {
    let job = TemporaryJobObject::new(OnClose::Kill).unwrap();

    let err = job
        .spawn(&mut Command::new("a-program-that-does-not-exist"))
        .unwrap_err();

    assert!(err.to_string().contains("failed to spawn process"), "{err}");
    assert_eq!(job.accounting().unwrap().total_processes, 0);
}

#[test]
fn a_process_that_cannot_join_the_job_is_killed_instead_of_left_suspended() {
    let job = TemporaryJobObject::new(OnClose::Kill).unwrap();
    job.block_new_processes().unwrap();

    let err = job.spawn(&mut cmd_running_ping()).unwrap_err();

    assert!(err.to_string().contains("assigning process"), "{err}");
    assert_eq!(job.accounting().unwrap().total_processes, 0);
}

#[test]
fn a_spawned_process_runs_to_completion_and_reports_its_exit_code() {
    let job = TemporaryJobObject::new(OnClose::Kill).unwrap();

    let mut child = job.spawn(Command::new("cmd").raw_arg("/C exit 7")).unwrap();

    // It only exits if it was resumed.
    assert_eq!(child.wait().unwrap().code(), Some(7));
}

#[test]
fn a_spawned_process_writes_to_the_files_it_inherits_as_its_output() {
    let job = TemporaryJobObject::new(OnClose::Kill).unwrap();
    let path = std::env::temp_dir().join(format!("job-object-spawn-{}.log", std::process::id()));
    let file = std::fs::File::create(&path).unwrap();

    let mut child = job
        .spawn(
            Command::new("cmd")
                .raw_arg("/C echo from-the-job")
                .stdout(file),
        )
        .unwrap();
    let status = child.wait().unwrap();

    let output = std::fs::read_to_string(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    assert!(status.success());
    assert!(output.contains("from-the-job"), "{output}");
}
