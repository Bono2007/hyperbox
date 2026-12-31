//! The mail actions on a Thread, without Qt: the UI's bridge objects and the agents' tools both
//! call these, so an action takes one path (the store first, then the sync engine's queue; offline
//! it waits in the queue). Each returns the steps that undo exactly what it changed.

use std::collections::{HashMap, HashSet};

use hyperbox_core::contract::model::{
    FlagChanges, FolderId, FolderRole, MessageId, MessageMeta, ThreadId, ThreadRow,
};
use hyperbox_core::contract::{Error, Result};
use hyperbox_sync::{Engine, Mark, Moved};
use serde::{Deserialize, Serialize};

/// A Message with its read mark and its star before an action. `None`: the action did not change
/// it. An older version saved both.
type FlagsBefore = (i64, Option<bool>, Option<bool>);

/// One step that undoes an action. A list of them runs newest first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Undo {
    /// The marks that the action changed, as they were.
    Flags {
        messages: Vec<FlagsBefore>,
    },
    Archive {
        thread: i64,
    },
    Unarchive {
        thread: i64,
    },
    /// The Folders that the Thread's Messages got or lost.
    Folders {
        thread: i64,
        add: Vec<i64>,
        remove: Vec<i64>,
    },
    /// Out of the Folder `to`: each Message that moved, with the Folders it left and got.
    Moved {
        to: i64,
        messages: Vec<(i64, Vec<i64>, Vec<i64>)>,
    },
    /// Out of the trash: each Message with the Folders it was in.
    Restore {
        messages: Vec<(i64, Vec<i64>)>,
    },
}

/// A mark for whole Threads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ThreadMark {
    /// Every Message.
    Read,
    /// The newest Message.
    Unread,
    /// The newest Message.
    Star,
    /// Every Message with a star.
    Unstar,
}

impl ThreadMark {
    fn changes(self) -> FlagChanges {
        let (seen, starred) = match self {
            Self::Read => (Some(true), None),
            Self::Unread => (Some(false), None),
            Self::Star => (None, Some(true)),
            Self::Unstar => (None, Some(false)),
        };
        FlagChanges {
            seen,
            starred,
            answered: None,
        }
    }

    /// Whether the row of a Thread says that no Message of it can change.
    fn done(self, row: &ThreadRow) -> bool {
        match self {
            Self::Read => !row.unread,
            Self::Unstar => !row.starred,
            Self::Unread | Self::Star => false,
        }
    }

    /// The Messages of a Thread, oldest first, that change.
    fn targets(self, messages: Vec<MessageMeta>) -> Vec<MessageMeta> {
        let skip = match self {
            Self::Read | Self::Unstar => 0,
            Self::Unread | Self::Star => messages.len().saturating_sub(1),
        };
        let changes = |m: &MessageMeta| match self {
            Self::Read => !m.flags.seen,
            Self::Unread => m.flags.seen,
            Self::Star => !m.flags.starred,
            Self::Unstar => m.flags.starred,
        };
        messages.into_iter().skip(skip).filter(changes).collect()
    }
}

/// What [`mark_threads`] did: how many Threads changed, the steps that undo them all, and why the
/// rest did not change.
#[derive(Debug, Default)]
pub struct MarkedThreads {
    pub changed: usize,
    pub undo: Vec<Undo>,
    pub error: Option<Error>,
}

/// How many Threads or Messages one read takes. A read loads the text of each Message too, and
/// the engine does nothing else during it.
pub const READ_SLICE: usize = 200;

/// Marks the Threads in one change. A Thread that is gone is left out; `Error::NotFound` when none
/// is left.
pub async fn mark_threads(
    engine: &Engine,
    threads: Vec<ThreadId>,
    mark: ThreadMark,
) -> Result<MarkedThreads> {
    let ids = threads.clone();
    let rows = engine.read(move |store| store.thread_rows(&ids)).await?;
    if rows.is_empty() && !threads.is_empty() {
        return Err(Error::NotFound("This thread is gone.".into()));
    }
    let open: HashSet<ThreadId> = rows
        .iter()
        .filter(|row| !mark.done(row))
        .map(|row| row.id)
        .collect();
    let threads: Vec<ThreadId> = threads.into_iter().filter(|t| open.contains(t)).collect();

    let mut marks = Vec::new();
    let mut thread_of = HashMap::new();
    for slice in threads.chunks(READ_SLICE) {
        let slice = slice.to_vec();
        let read = engine.read(move |store| {
            let mut found = Vec::new();
            for thread in slice {
                match store.thread(thread) {
                    Ok(messages) => {
                        let messages = messages.into_iter().map(|(meta, _)| meta).collect();
                        let targets = mark.targets(messages).into_iter();
                        found.extend(targets.map(|m| (thread, Mark::new(m, mark.changes()))));
                    }
                    Err(Error::NotFound(_)) => {}
                    Err(e) => return Err(e),
                }
            }
            Ok(found)
        });
        for (thread, message) in read.await? {
            thread_of.insert(message.message, thread);
            marks.push(message);
        }
    }
    if marks.is_empty() {
        return Ok(MarkedThreads::default());
    }
    let marked = engine.mark(marks).await?;
    let changed: HashSet<_> = marked.messages.iter().map(|m| thread_of.get(m)).collect();
    // The mark was the other one before: only a Message with the other one changed.
    let FlagChanges { seen, starred, .. } = mark.changes();
    let before = |id: &MessageId| (id.0, seen.map(|on| !on), starred.map(|on| !on));
    let messages: Vec<_> = marked.messages.iter().map(before).collect();
    Ok(MarkedThreads {
        changed: changed.len(),
        undo: if messages.is_empty() {
            Vec::new()
        } else {
            vec![Undo::Flags { messages }]
        },
        error: marked.error,
    })
}

/// [`mark_threads`] for one Thread.
pub async fn mark_thread(engine: &Engine, thread: ThreadId, mark: ThreadMark) -> Result<Vec<Undo>> {
    let marked = mark_threads(engine, vec![thread], mark).await?;
    marked.error.map_or(Ok(marked.undo), Err)
}

/// Gives each Message its marks back. One that is gone is left out; `Error::NotFound` when none is
/// left.
async fn undo_marks(engine: &Engine, messages: Vec<FlagsBefore>) -> Result<()> {
    let mut marks = Vec::new();
    for slice in messages.chunks(READ_SLICE) {
        let slice = slice.to_vec();
        let read = engine.read(move |store| {
            let mut found = Vec::new();
            for (id, seen, starred) in slice {
                let changes = FlagChanges {
                    seen,
                    starred,
                    answered: None,
                };
                match store.message(MessageId(id)) {
                    Ok((_, meta, _)) => found.push(Mark::new(meta, changes)),
                    Err(Error::NotFound(_)) => {}
                    Err(e) => return Err(e),
                }
            }
            Ok(found)
        });
        marks.extend(read.await?);
    }
    if marks.is_empty() {
        return Err(Error::NotFound("These messages are gone.".into()));
    }
    engine.mark(marks).await?.error.map_or(Ok(()), Err)
}

pub async fn archive(engine: &Engine, thread: ThreadId) -> Result<Vec<Undo>> {
    engine.archive(thread).await?;
    Ok(vec![Undo::Unarchive { thread: thread.0 }])
}

pub async fn unarchive(engine: &Engine, thread: ThreadId) -> Result<Vec<Undo>> {
    engine.unarchive(thread).await?;
    Ok(vec![Undo::Archive { thread: thread.0 }])
}

/// Moves the Thread to the Folder `to`, out of `from`. Without `from` the engine finds what each
/// Message leaves. No step when nothing changed.
pub async fn move_thread(
    engine: &Engine,
    thread: ThreadId,
    to: FolderId,
    from: Option<FolderId>,
) -> Result<Vec<Undo>> {
    let ids = |folders: Vec<FolderId>| folders.into_iter().map(|f| f.0).collect();
    let messages: Vec<_> = engine
        .move_thread(thread, to, from)
        .await?
        .into_iter()
        .map(|m| (m.message.0, ids(m.left), ids(m.got)))
        .collect();
    Ok(if messages.is_empty() {
        Vec::new()
    } else {
        vec![Undo::Moved { to: to.0, messages }]
    })
}

/// What [`move_threads`] did: the Threads that changed, in the order of the moves, the steps that
/// undo them all, and the first error.
#[derive(Debug, Default)]
pub struct MovedThreads {
    pub threads: Vec<ThreadId>,
    pub undo: Vec<Undo>,
    pub error: Option<Error>,
}

/// [`move_thread`] for each: one that cannot move does not stop the next ones.
pub async fn move_threads(
    engine: &Engine,
    moves: Vec<(ThreadId, FolderId, Option<FolderId>)>,
) -> MovedThreads {
    let mut done = MovedThreads::default();
    for (thread, to, from) in moves {
        match move_thread(engine, thread, to, from).await {
            Ok(undo) if undo.is_empty() => {}
            Ok(undo) => {
                done.threads.push(thread);
                done.undo.extend(undo);
            }
            Err(e) => done.error = done.error.or(Some(e)),
        }
    }
    done
}

/// Adds the Folders `add` to the Thread's Messages and takes `remove` away. The undo gives each
/// back only where the move changed it.
pub async fn move_to(
    engine: &Engine,
    thread: ThreadId,
    add: Vec<FolderId>,
    remove: Vec<FolderId>,
) -> Result<Vec<Undo>> {
    let before = folders_of(engine, thread).await?;
    let added: Vec<i64> = add
        .iter()
        .filter(|f| !before.iter().all(|m| m.contains(f)))
        .map(|f| f.0)
        .collect();
    let removed: Vec<i64> = remove
        .iter()
        .filter(|f| before.iter().any(|m| m.contains(f)))
        .map(|f| f.0)
        .collect();
    engine.move_to(thread, add, remove).await?;
    Ok(vec![Undo::Folders {
        thread: thread.0,
        add: removed,
        remove: added,
    }])
}

/// To the trash; the undo puts each Message back in the Folders it was in. A Message that was in
/// the trash before stays there.
pub async fn trash(engine: &Engine, thread: ThreadId) -> Result<Vec<Undo>> {
    let messages = engine
        .read(move |store| {
            let messages = store.thread(thread)?;
            let Some((first, _)) = messages.first() else {
                return Err(Error::NotFound("This thread is gone.".into()));
            };
            let trash = store
                .folders(first.account)?
                .into_iter()
                .find(|f| f.role == Some(FolderRole::Trash))
                .map(|f| f.id);
            Ok(messages
                .into_iter()
                .filter(|(m, _)| trash.is_none_or(|t| !m.folders.contains(&t)))
                .map(|(m, _)| (m.id.0, m.folders.iter().map(|f| f.0).collect()))
                .collect::<Vec<_>>())
        })
        .await?;
    engine.trash(thread).await?;
    Ok(if messages.is_empty() {
        Vec::new()
    } else {
        vec![Undo::Restore { messages }]
    })
}

/// Runs undo steps, newest first; stops at the first error.
pub async fn undo(engine: &Engine, steps: Vec<Undo>) -> Result<()> {
    for step in steps.into_iter().rev() {
        match step {
            Undo::Flags { messages } => undo_marks(engine, messages).await?,
            Undo::Archive { thread } => engine.archive(ThreadId(thread)).await?,
            Undo::Unarchive { thread } => engine.unarchive(ThreadId(thread)).await?,
            Undo::Folders {
                thread,
                add,
                remove,
            } => {
                engine
                    .move_to(
                        ThreadId(thread),
                        add.into_iter().map(FolderId).collect(),
                        remove.into_iter().map(FolderId).collect(),
                    )
                    .await?
            }
            Undo::Moved { to, messages } => {
                let ids = |folders: Vec<i64>| folders.into_iter().map(FolderId).collect();
                let messages = messages
                    .into_iter()
                    .map(|(id, left, got)| Moved {
                        message: MessageId(id),
                        left: ids(left),
                        got: ids(got),
                    })
                    .collect();
                engine.move_back(FolderId(to), messages).await?;
            }
            Undo::Restore { messages } => {
                let messages = messages
                    .into_iter()
                    .map(|(id, folders)| {
                        let folders = folders.into_iter().map(FolderId).collect();
                        (MessageId(id), folders)
                    })
                    .collect();
                engine.restore(messages).await?;
            }
        }
    }
    Ok(())
}

/// [`undo`] for the steps of one action on many Threads: a step that fails does not stop the
/// others. The first error comes back at the end.
pub async fn undo_each(engine: &Engine, steps: Vec<Undo>) -> Result<()> {
    let mut result = Ok(());
    for step in steps.into_iter().rev() {
        result = result.and(undo(engine, vec![step]).await);
    }
    result
}

/// Each Message's Folders.
async fn folders_of(engine: &Engine, thread: ThreadId) -> Result<Vec<Vec<FolderId>>> {
    engine
        .read(move |store| {
            Ok(store
                .thread(thread)?
                .into_iter()
                .map(|(m, _)| m.folders)
                .collect())
        })
        .await
}

#[cfg(test)]
mod tests {
    use hyperbox_conformance::engine::*;
    use hyperbox_conformance::mail::*;
    use hyperbox_core::contract::model::{Account, Flags};

    use super::*;

    /// One Thread with a Message in each of `mail`.
    async fn thread(account: Account, mail: &[&[&str]]) -> (Setup, ThreadId) {
        let fake = Fake::new(imap_folders());
        let messages = (1..).zip(mail);
        let messages = messages.map(|(n, folders)| new(n, folders, Flags::default(), Some("t")));
        fake.page(messages.collect(), "c1", false);
        let t = setup(account, fake).await;
        t.start();
        run_for(1).await;
        let (thread, _) = t.find_remote("m1").await;
        (t, thread)
    }

    async fn sorted_folders(engine: &Engine, thread: ThreadId) -> Vec<Vec<FolderId>> {
        let mut messages = folders_of(engine, thread).await.unwrap();
        messages.iter_mut().for_each(|folders| folders.sort());
        messages
    }

    /// The steps are saved as text between a change and its undo.
    fn saved(steps: Vec<Undo>) -> Vec<Undo> {
        serde_json::from_str(&serde_json::to_string(&steps).unwrap()).unwrap()
    }

    #[tokio::test(start_paused = true)]
    async fn a_saved_move_gives_each_message_its_own_folders_back() {
        for account in [imap_account(), gmail_account()] {
            let mail: [&[&str]; 3] = [&["INBOX"], &["Archive"], &["Sent"]];
            let (t, thread) = thread(account, &mail).await;
            let travel = t.folder_id("Travel").await;
            let before = sorted_folders(&t.engine, thread).await;

            let steps = move_thread(&t.engine, thread, travel, None).await.unwrap();
            assert_ne!(sorted_folders(&t.engine, thread).await, before);
            undo(&t.engine, saved(steps)).await.unwrap();
            assert_eq!(sorted_folders(&t.engine, thread).await, before);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_move_that_changes_nothing_has_no_step() {
        let (t, thread) = thread(imap_account(), &[&["Travel"]]).await;
        let travel = t.folder_id("Travel").await;
        let steps = move_thread(&t.engine, thread, travel, None).await.unwrap();
        assert_eq!(steps, []);
    }

    #[tokio::test(start_paused = true)]
    async fn a_thread_that_cannot_move_does_not_stop_the_next_ones() {
        let (t, thread) = thread(imap_account(), &[&["INBOX"]]).await;
        let travel = t.folder_id("Travel").await;
        let moves = vec![
            (ThreadId(99), travel, None),
            (thread, FolderId(99), None),
            (thread, travel, None),
            // It is in Travel now.
            (thread, travel, None),
        ];
        let moved = move_threads(&t.engine, moves).await;
        assert_eq!(moved.threads, [thread]);
        assert_eq!(moved.undo.len(), 1);
        let error = moved.error;
        assert!(matches!(error, Some(Error::NotFound(_))), "{error:?}");
    }

    /// A move of an older version saved the Folders of the whole Thread.
    #[tokio::test(start_paused = true)]
    async fn a_step_that_an_older_version_saved_still_runs() {
        let (t, thread) = thread(gmail_account(), &[&["Travel"]]).await;
        let (inbox, travel) = (t.folder_id("INBOX").await, t.folder_id("Travel").await);
        let (id, add, remove) = (thread.0, inbox.0, travel.0);
        let step =
            format!(r#"[{{"op":"folders","thread":{id},"add":[{add}],"remove":[{remove}]}}]"#);
        let steps = serde_json::from_str(&step).unwrap();
        undo(&t.engine, steps).await.unwrap();
        assert_eq!(sorted_folders(&t.engine, thread).await, [[inbox]]);
    }

    /// The read mark and the star of each Message of the Thread, oldest first.
    async fn marks(engine: &Engine, thread: ThreadId) -> Vec<(bool, bool)> {
        let messages = engine
            .read(move |store| store.thread(thread))
            .await
            .unwrap();
        let marks = messages
            .iter()
            .map(|(m, _)| (m.flags.seen, m.flags.starred));
        marks.collect()
    }

    #[tokio::test(start_paused = true)]
    async fn a_mark_changes_only_the_messages_that_need_it_and_its_undo_too() {
        const NEW: (bool, bool) = (false, false);
        const READ: (bool, bool) = (true, false);
        const STARRED: (bool, bool) = (true, true);
        let (t, thread) = thread(imap_account(), &[&["INBOX"], &["INBOX"], &["Sent"]]).await;
        let mut steps = Vec::new();
        for (mark, after) in [
            (ThreadMark::Read, [READ, READ, READ]),
            (ThreadMark::Star, [READ, READ, STARRED]),
            (ThreadMark::Unread, [READ, READ, (false, true)]),
            (ThreadMark::Unstar, [READ, READ, NEW]),
        ] {
            let before = marks(&t.engine, thread).await;
            let marked = mark_threads(&t.engine, vec![thread], mark).await.unwrap();
            assert_eq!(marks(&t.engine, thread).await, after, "{mark:?}");
            assert_eq!(marked.changed, 1, "threads, not messages");
            steps.push((marked.undo, before));
        }
        for (steps, before) in steps.into_iter().rev() {
            undo(&t.engine, saved(steps)).await.unwrap();
            assert_eq!(marks(&t.engine, thread).await, before);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn one_undo_gives_many_threads_their_mark_back_and_keeps_a_newer_star() {
        let fake = Fake::new(imap_folders());
        fake.page((1..=4).map(inbox).collect(), "c1", false);
        let t = setup(imap_account(), fake).await;
        t.start();
        run_for(1).await;
        let mut threads = Vec::new();
        for n in 1..=4 {
            threads.push(t.find(n).await.0);
        }
        mark_thread(&t.engine, threads[3], ThreadMark::Read)
            .await
            .unwrap();

        // The last one is read already, and one is gone.
        let mut ids = threads.clone();
        ids.push(ThreadId(99));
        let marked = mark_threads(&t.engine, ids.clone(), ThreadMark::Read)
            .await
            .unwrap();
        assert_eq!(marked.changed, 3);
        assert_eq!(marked.error, None);
        assert_eq!(marked.undo.len(), 1, "one step for all of them");
        for &thread in &threads {
            assert_eq!(marks(&t.engine, thread).await, [(true, false)]);
        }
        let again = mark_threads(&t.engine, ids, ThreadMark::Read)
            .await
            .unwrap();
        assert_eq!((again.changed, again.undo), (0, vec![]));

        mark_thread(&t.engine, threads[0], ThreadMark::Star)
            .await
            .unwrap();
        undo(&t.engine, saved(marked.undo)).await.unwrap();
        assert_eq!(marks(&t.engine, threads[0]).await, [(false, true)]);
        assert_eq!(marks(&t.engine, threads[1]).await, [(false, false)]);
        assert_eq!(marks(&t.engine, threads[3]).await, [(true, false)]);

        let gone = mark_threads(&t.engine, vec![ThreadId(99)], ThreadMark::Star).await;
        assert!(matches!(gone, Err(Error::NotFound(_))));
    }

    /// An older version saved the read mark and the star of a Message, also the one that the
    /// action did not change.
    #[tokio::test(start_paused = true)]
    async fn marks_that_an_older_version_saved_come_back() {
        let (t, thread) = thread(imap_account(), &[&["INBOX"]]).await;
        let message = t.message_id(1).await.0;
        let step = format!(r#"[{{"op":"flags","messages":[[{message},true,true]]}}]"#);
        undo(&t.engine, serde_json::from_str(&step).unwrap())
            .await
            .unwrap();
        assert_eq!(marks(&t.engine, thread).await, [(true, true)]);
    }
}
