//! The thread-count tests (drop.rs, torrent.rs) count `/proc/self/task` right after joining: Linux can still list a
//! joined thread for a moment.

#![cfg(target_os = "linux")]

mod common;

use std::path::PathBuf;

#[test]
fn a_joined_thread_leaves_the_task_list_once_reaped() {
    let (mut listed_at_join, runs) = (0, 20_000);
    for _ in 0..runs {
        // The thread's own entry, `/proc/<pid>/task/<tid>`.
        let task: PathBuf = std::thread::spawn(|| {
            PathBuf::from("/proc").join(std::fs::read_link("/proc/thread-self").expect("procfs"))
        })
        .join()
        .expect("joined");
        listed_at_join += usize::from(task.exists());
        assert!(
            common::after_reaping(|| !task.exists()),
            "{task:?} is still listed a second after its thread was joined"
        );
    }
    eprintln!("listed right after join: {listed_at_join} of {runs}");
}
