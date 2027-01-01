//! The connection for the changes (docs/adr/0033): they go on while the sync waits for the server,
//! they share the command connection when there is no place for one more, and what they do between
//! the commands of a sync is in the next sync.

use std::sync::Arc;
use std::time::Duration;

use hyperbox_conformance::imap::FakeImap;
use hyperbox_conformance::servers::message;
use hyperbox_core::contract::Result;
use hyperbox_core::contract::model::{FlagChanges, MailSemantics};
use hyperbox_core::contract::source::{Action, Applied, Changes, MailSource, SyncCursor};
use hyperbox_imap::{ImapLimits, ImapSource};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};

use crate::imap::{PLAIN, QRESYNC, World, new_messages, sync_all};
use crate::mail_gone::Stored;
use crate::marks::{DAY1, bulk, fill};
use crate::moves_many::MOVE_ONLY;

/// A source that may have so many connections.
fn with_cap(world: &World, max_connections: u8) -> Arc<ImapSource> {
    let semantics = MailSemantics {
        max_connections,
        ..MailSemantics::folders()
    };
    let no_limits = ImapLimits {
        bytes: None,
        commands: None,
    };
    Arc::new(world.source().with_limits(&semantics, no_limits))
}

async fn inbox(capabilities: &[&str], count: u32) -> World {
    let world = World::new(capabilities).await;
    fill(&mut world.imap.lock(), "INBOX", count);
    world
}

fn star(uid: u32) -> Action {
    Action::SetFlags {
        remote_id: format!("INBOX/101:{uid}"),
        changes: FlagChanges {
            starred: Some(true),
            ..FlagChanges::default()
        },
    }
}

fn archive(uid: u32) -> Action {
    Action::Move {
        remote_id: format!("INBOX/101:{uid}"),
        add: vec!["Archive".into()],
        remove: vec!["INBOX".into()],
    }
}

/// A sync whose next `command` the server has, and does not answer until the release.
async fn waiting_sync(
    imap: &FakeImap,
    source: &Arc<ImapSource>,
    since: Option<SyncCursor>,
    command: &str,
) -> (JoinHandle<Result<Changes>>, oneshot::Sender<()>) {
    let (release, hold) = oneshot::channel();
    imap.lock().pause = Some((command.into(), hold));
    let source = source.clone();
    let sync = tokio::spawn(async move { source.sync(since.as_ref(), 500).await });
    timeout(Duration::from_secs(5), async {
        while imap.lock().pause.is_some() {
            sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("the sync sends the command");
    (sync, release)
}

const SOON: Duration = Duration::from_secs(5);
const A_WHILE: Duration = Duration::from_millis(400);

#[tokio::test]
async fn a_change_does_not_wait_for_the_sync_from_four_connections_on() {
    for (cap, own) in [(1, false), (3, false), (4, true), (8, true)] {
        let world = inbox(PLAIN, 5).await;
        let source = with_cap(&world, cap);
        let (sync, release) = waiting_sync(&world.imap, &source, None, "UID FETCH").await;
        let action = star(2);
        let mut change = std::pin::pin!(source.apply(&action));
        if own {
            let changed = timeout(SOON, &mut change).await;
            assert_eq!(changed.unwrap(), Ok(Applied::Unchanged), "cap {cap}");
            release.send(()).unwrap();
        } else {
            let early = timeout(A_WHILE, &mut change).await;
            assert!(early.is_err(), "cap {cap}");
            release.send(()).unwrap();
            assert_eq!(change.await, Ok(Applied::Unchanged), "cap {cap}");
        }
        let page = sync.await.unwrap().unwrap();
        assert_eq!(new_messages(&page.changes).len(), 5, "cap {cap}");
        let flags = world.imap.lock().flags_of("INBOX", 2);
        assert_eq!(flags, ["\\Flagged"], "cap {cap}");
        assert!(world.imap.lock().most_open <= cap.into(), "cap {cap}");
    }
}

/// The server takes fewer connections than its provider says. The changes and the sync take turns,
/// and the changes do not ask for a connection again each time.
#[tokio::test]
async fn a_refused_connection_makes_the_changes_wait_for_the_sync() {
    let world = inbox(PLAIN, 5).await;
    let source = with_cap(&world, 4);
    world.imap.lock().most_signed_in = Some(1);
    let mut connections = Vec::new();
    for uid in 1..=3 {
        let (sync, release) = waiting_sync(&world.imap, &source, None, "UID FETCH").await;
        let action = star(uid);
        let mut change = std::pin::pin!(source.apply(&action));
        assert!(timeout(A_WHILE, &mut change).await.is_err());
        release.send(()).unwrap();
        assert_eq!(change.await, Ok(Applied::Unchanged));
        sync.await.unwrap().unwrap();
        connections.push(world.imap.lock().connections);
    }
    assert_eq!(connections[0], connections[2], "one try");
}

/// The connection for the changes ends, and the server takes no other one now.
#[tokio::test]
async fn a_connection_that_the_server_refuses_later_loses_no_change() {
    let world = inbox(PLAIN, 5).await;
    let source = with_cap(&world, 4);
    let (sync, release) = waiting_sync(&world.imap, &source, None, "UID FETCH").await;
    source.apply(&star(1)).await.unwrap();
    release.send(()).unwrap();
    sync.await.unwrap().unwrap();
    {
        let mut server = world.imap.lock();
        assert_eq!(server.open, 2);
        server.most_signed_in = Some(1);
        server.fail_next("UID STORE", "* BYE too many connections");
    }
    // The queue sends a change again after a lost connection.
    let first = source.apply(&star(2)).await;
    assert!(first.is_err(), "{first:?}");
    let (sync, release) = waiting_sync(&world.imap, &source, None, "UID FETCH").await;
    let action = star(2);
    let mut change = std::pin::pin!(source.apply(&action));
    assert!(timeout(A_WHILE, &mut change).await.is_err());
    release.send(()).unwrap();
    assert_eq!(change.await, Ok(Applied::Unchanged));
    sync.await.unwrap().unwrap();
    assert_eq!(world.imap.lock().flags_of("INBOX", 2), ["\\Flagged"]);
}

/// A server can refuse a FETCH when another connection took emails of it away. The sync goes on
/// with the others.
#[tokio::test]
async fn a_sync_goes_on_when_another_connection_took_emails_away() {
    let world = inbox(PLAIN, 5).await;
    let source = with_cap(&world, 4);
    let (_, cursor) = sync_all(&source, None, 500).await;
    {
        let mut server = world.imap.lock();
        for n in 6..=8 {
            let raw = message(&format!("{n}@example.com"), "new");
            server.append("INBOX", &raw, DAY1, &[]);
        }
        server.expunge("INBOX", 7);
        server.fail_next("UID FETCH", "NO [EXPUNGEISSUED] Some of them are gone");
    }
    let (calls, _) = sync_all(&source, Some(cursor), 500).await;
    let new: usize = calls.iter().map(|page| new_messages(page).len()).sum();
    assert_eq!(new, 2);
    assert_eq!(world.imap.lock().logged("NOOP").len(), 1);
}

/// What the store has after each page and the next syncs is what the server has: with a move of all
/// emails at each command of a sync. Every second email has a copy that stays.
#[tokio::test]
async fn a_sync_that_a_move_crosses_ends_right_with_the_next_one() {
    const EMAILS: u32 = 20;
    for capabilities in [QRESYNC, PLAIN, MOVE_ONLY] {
        for command in [
            "LIST",
            "STATUS",
            "EXAMINE",
            "SELECT",
            "UID FETCH",
            "UID SEARCH",
        ] {
            for skip in 0..4 {
                let case = format!("{capabilities:?} {command} {skip}");
                let world = inbox(capabilities, EMAILS).await;
                {
                    let mut server = world.imap.lock();
                    server.add_mailbox("Copies", &[], 201);
                    for uid in (2..=EMAILS).step_by(2) {
                        server.copy("INBOX", uid, "Copies");
                    }
                }
                let source = with_cap(&world, 4);
                // The next change gets a connection of its own.
                let (sync, release) = waiting_sync(&world.imap, &source, None, "UID FETCH").await;
                source.apply(&star(1)).await.unwrap();
                release.send(()).unwrap();
                sync.await.unwrap().unwrap();

                let mut stored = Stored::default();
                stored.sync(&source, 500).await;
                let new = message("new@example.com", "new");
                world.imap.lock().append("INBOX", &new, DAY1, &[]);
                let crossed = cross(&world, &source, &mut stored, command, skip).await;
                if !crossed {
                    continue;
                }
                for limit in [7, 500] {
                    stored.sync(&source, limit).await;
                }
                assert_eq!(stored.count("INBOX"), 1, "{case}: {stored:?}");
                assert_eq!(
                    stored.count("Archive"),
                    EMAILS as usize,
                    "{case}: {stored:?}"
                );
                assert_eq!(
                    stored.count("Copies"),
                    EMAILS as usize / 2,
                    "{case}: {stored:?}"
                );
                assert_eq!(
                    stored.messages.len(),
                    EMAILS as usize + 1,
                    "{case}: {stored:?}"
                );
            }
        }
    }
}

/// One sync into `stored`, with a move of all emails to the archive right before the server does
/// `command` for the time after `skip`. `false` when the sync does not send it so often.
async fn cross(
    world: &World,
    source: &Arc<ImapSource>,
    stored: &mut Stored,
    command: &str,
    skip: usize,
) -> bool {
    let since = stored.cursor.clone();
    let (sync, release) = {
        let (release, hold) = oneshot::channel();
        world.imap.lock().pause = Some((command.into(), hold));
        world.imap.lock().pause_after = skip;
        let source = source.clone();
        let sync = tokio::spawn(async move { source.sync(since.as_ref(), 500).await });
        while world.imap.lock().pause.is_some() && !sync.is_finished() {
            sleep(Duration::from_millis(1)).await;
        }
        (sync, release)
    };
    let crossed = world.imap.lock().pause.take().is_none();
    if crossed {
        let actions: Vec<Action> = (1..=20).map(archive).collect();
        let results = bulk(source, &actions).await;
        assert!(results.iter().all(Result::is_ok), "{results:?}");
        release.send(()).unwrap();
    }
    let page = sync.await.unwrap().unwrap();
    stored.apply(page.changes);
    stored.cursor = Some(page.cursor);
    crossed
}

/// The app drops a page that it asked for and asks from the same cursor again, as it does when a
/// group of moves ended meanwhile. The second answer names the new mailboxes too.
#[tokio::test]
async fn a_page_that_is_asked_for_again_still_knows_the_moves_before_it() {
    let world = inbox(QRESYNC, 60).await;
    {
        let mut server = world.imap.lock();
        server.add_mailbox("Copies", &[], 201);
        for uid in 1..=60 {
            server.copy("INBOX", uid, "Copies");
        }
    }
    let source = with_cap(&world, 4);
    let mut stored = Stored::default();
    stored.sync(&source, 500).await;
    let actions: Vec<Action> = (1..=60).map(archive).collect();
    bulk(&source, &actions).await;
    let dropped = source.sync(stored.cursor.as_ref(), 500).await.unwrap();
    assert!(!dropped.more);
    assert!(!stored.page(&source, 500).await);
    assert_eq!(stored.messages.len(), 60, "{stored:?}");
    assert_eq!((stored.count("Archive"), stored.count("INBOX")), (60, 0));
}

/// A mailbox gets another path while the connection for the changes has it open, and a new mailbox
/// takes the old path. The next change finds the email of the new one.
#[tokio::test]
async fn a_rename_closes_the_mailbox_of_the_changes() {
    let world = World::new(QRESYNC).await;
    {
        let mut server = world.imap.lock();
        server.add_mailbox("Work", &[], 300);
        fill(&mut server, "Work", 2);
        fill(&mut server, "INBOX", 1);
    }
    let from_work = |uidvalidity: u32| Action::Move {
        remote_id: format!("Work/{uidvalidity}:1"),
        add: vec!["Archive".into()],
        remove: vec!["Work".into()],
    };
    let source = with_cap(&world, 4);
    let (sync, release) = waiting_sync(&world.imap, &source, None, "UID FETCH").await;
    source.apply(&from_work(300)).await.unwrap();
    release.send(()).unwrap();
    sync.await.unwrap().unwrap();

    world.imap.lock().log.clear();
    let renamed = source.rename_folder("Work", "Job").await.unwrap();
    assert_eq!(renamed.remote_id, "Job");
    {
        // The connection of the sync has Work open too, and some servers refuse the RENAME then.
        let server = world.imap.lock();
        let rename = server.log.iter().position(|c| c.starts_with("RENAME"));
        let before = &server.log[..rename.unwrap()];
        let left = before.iter().filter(|c| c.starts_with("EXAMINE INBOX"));
        assert_eq!(left.count(), 2, "{before:?}");
    }
    {
        let mut server = world.imap.lock();
        server.add_mailbox("Work", &[], 301);
        let raw = message("other@example.com", "one");
        server.append("Work", &raw, DAY1, &[]);
    }
    let moved = source.apply(&from_work(301)).await;
    assert!(matches!(moved, Ok(Applied::Renamed(_))), "{moved:?}");
    let mut server = world.imap.lock();
    assert_eq!(server.uids("Work"), [] as [u32; 0]);
    assert_eq!(
        (server.uids("Job").len(), server.uids("Archive").len()),
        (1, 2)
    );
}
