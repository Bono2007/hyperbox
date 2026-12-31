//! The steps that undo the person's last actions, for the Undo of their toasts. They live in memory
//! only: after a restart there is no Undo.

use std::collections::VecDeque;
use std::sync::{Mutex, PoisonError};

use hyperbox_core::contract::Result;
use hyperbox_sync::Engine;

use crate::commands::{self, Undo};

/// How many actions keep their steps: only the newest toast shows, so more is a safe margin.
const KEPT: usize = 20;

#[derive(Default)]
pub struct UndoLog(Mutex<Actions>);

#[derive(Default)]
struct Actions {
    /// The number of the last action.
    last: i32,
    /// Oldest first.
    steps: VecDeque<(i32, Vec<Undo>)>,
}

impl UndoLog {
    /// Keeps the steps of one action, on any number of Threads, and gives its number for
    /// [`UndoLog::undo`]. 0 when there is nothing to undo.
    pub fn keep(&self, steps: Vec<Undo>) -> i32 {
        if steps.is_empty() {
            return 0;
        }
        let mut actions = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        actions.last += 1;
        let number = actions.last;
        actions.steps.push_back((number, steps));
        if actions.steps.len() > KEPT {
            actions.steps.pop_front();
        }
        number
    }

    /// Undoes the action, once: a second call does nothing. A step that fails does not stop the
    /// others, and the first error comes back.
    pub async fn undo(&self, engine: &Engine, number: i32) -> Result<()> {
        commands::undo_each(engine, self.take(number)).await
    }

    fn take(&self, number: i32) -> Vec<Undo> {
        let mut actions = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let at = actions.steps.iter().position(|(n, _)| *n == number);
        at.and_then(|i| actions.steps.remove(i))
            .map(|(_, steps)| steps)
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use hyperbox_conformance::engine::*;
    use hyperbox_conformance::mail::*;
    use hyperbox_core::contract::Error;
    use hyperbox_core::contract::model::{Flags, FolderId, ThreadId};
    use hyperbox_core::contract::source::Change;

    use super::*;

    /// Threads of one Message each, all in the Inbox.
    async fn inbox(count: u32) -> (Setup, Vec<ThreadId>) {
        let fake = Fake::new(imap_folders());
        let messages = (1..=count).map(|n| new(n, &["INBOX"], Flags::default(), None));
        fake.page(messages.collect(), "c1", false);
        let t = setup(imap_account(), fake).await;
        t.start();
        run_for(1).await;
        let mut threads = Vec::new();
        for n in 1..=count {
            threads.push(t.find_remote(&format!("m{n}")).await.0);
        }
        (t, threads)
    }

    async fn moved(t: &Setup, log: &UndoLog, threads: &[ThreadId], to: FolderId) -> i32 {
        let moves = threads.iter().map(|&thread| (thread, to, None)).collect();
        log.keep(commands::move_threads(&t.engine, moves).await.undo)
    }

    /// How many of the Threads are in the Folder.
    async fn inside(t: &Setup, threads: &[ThreadId], folder: FolderId) -> usize {
        let mut n = 0;
        for &thread in threads {
            let messages = t.engine.read(move |s| s.thread(thread)).await.unwrap();
            n += usize::from(messages.iter().all(|(m, _)| m.folders == [folder]));
        }
        n
    }

    fn step(thread: i64) -> Vec<Undo> {
        vec![Undo::Archive { thread }]
    }

    #[test]
    fn the_steps_are_there_once_and_the_oldest_ones_go() {
        let log = UndoLog::default();
        assert_eq!(log.keep(Vec::new()), 0, "nothing to undo");
        assert_eq!(log.take(0), []);
        let numbers: Vec<i32> = (0..=KEPT as i64).map(|n| log.keep(step(n))).collect();
        assert_eq!(log.take(numbers[0]), [], "the oldest action");
        assert_eq!(log.take(numbers[1]), step(1));
        assert_eq!(log.take(numbers[1]), [], "used");
        assert_eq!(log.take(numbers[KEPT]), step(KEPT as i64));
    }

    #[tokio::test(start_paused = true)]
    async fn each_action_has_its_own_undo() {
        let (t, threads) = inbox(3).await;
        let (home, travel) = (t.folder_id("INBOX").await, t.folder_id("Travel").await);
        let log = UndoLog::default();
        let first = moved(&t, &log, &threads[..2], travel).await;
        let second = moved(&t, &log, &threads[2..], travel).await;
        assert_eq!(inside(&t, &threads, travel).await, 3);

        log.undo(&t.engine, first).await.unwrap();
        assert_eq!(inside(&t, &threads[..2], home).await, 2);
        assert_eq!(inside(&t, &threads[2..], travel).await, 1);
        log.undo(&t.engine, second).await.unwrap();
        assert_eq!(inside(&t, &threads, home).await, 3);

        // A second Undo leaves what the person did since.
        moved(&t, &log, &threads, travel).await;
        log.undo(&t.engine, first).await.unwrap();
        assert_eq!(inside(&t, &threads, travel).await, 3);
    }

    #[tokio::test(start_paused = true)]
    async fn a_thread_that_cannot_come_back_does_not_stop_the_others() {
        let (t, threads) = inbox(3).await;
        let (home, travel) = (t.folder_id("INBOX").await, t.folder_id("Travel").await);
        let log = UndoLog::default();
        let number = moved(&t, &log, &threads, travel).await;
        run_for(5).await;
        let deleted = Change::Deleted {
            remote_id: "m2".into(),
        };
        t.fake.page(vec![deleted], "c2", false);
        t.engine.wake(t.account);
        run_for(5).await;

        let undone = log.undo(&t.engine, number).await;
        assert!(matches!(undone, Err(Error::NotFound(_))), "{undone:?}");
        assert_eq!(inside(&t, &[threads[0], threads[2]], home).await, 2);
    }

    /// The steps are in memory only: the new start has none, and its mail stays where it is.
    #[tokio::test(start_paused = true)]
    async fn no_undo_after_a_restart() {
        let (t, threads) = inbox(1).await;
        let travel = t.folder_id("Travel").await;
        let number = moved(&t, &UndoLog::default(), &threads, travel).await;
        let restarted = UndoLog::default();
        restarted.undo(&t.engine, number).await.unwrap();
        assert_eq!(inside(&t, &threads, travel).await, 1);
    }
}
