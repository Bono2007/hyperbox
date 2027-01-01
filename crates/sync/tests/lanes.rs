//! The lane of the reads and the lane of the changes (docs/adr/0033): which source has both, what
//! the one does while the other waits for its server, and how they stop.

use std::sync::Arc;
use std::time::Duration;

use hyperbox_conformance::engine::*;
use hyperbox_conformance::lanes::{History, Lane, Watched};
use hyperbox_conformance::mail::*;
use hyperbox_conformance::store::file_store;
use hyperbox_core::contract::Error;
use hyperbox_core::contract::model::{Account, Flags, MessageMeta};
use hyperbox_core::contract::query::{Query, parse_search};
use hyperbox_core::contract::session::Session;
use hyperbox_core::contract::source::{Change, Changes, SyncCursor};
use hyperbox_core::contract::store::Store;
use hyperbox_sync::{AccountState, DEFAULT_POLL, DEFAULT_UNDO_WINDOW, Engine};
use rusqlite::Connection;
use tempfile::TempDir;
use tokio::time::Instant;

const HOUR: Duration = Duration::from_secs(3600);

/// The accounts whose server tells from a log what changed: a page is saved during a change.
fn apis() -> [Account; 3] {
    [gmail_account(), outlook_account(), fastmail_account()]
}

/// Every account with both lanes. Over IMAP a page is saved after the group of changes that runs.
fn two_lanes() -> impl Iterator<Item = Account> {
    let imap = [imap_account(), google_imap_account()];
    apis().into_iter().chain(imap)
}

/// An IMAP account that may have so many connections.
fn imap_with(connections: u8) -> Account {
    let mut account = imap_account();
    account.semantics.max_connections = connections;
    account
}

/// A started account with the emails 1 to 10, after its first sync.
async fn started(account: Account) -> (Setup, Arc<Watched>) {
    started_in(account, &tempfile::tempdir().unwrap()).await
}

async fn started_in(account: Account, files: &TempDir) -> (Setup, Arc<Watched>) {
    let fake = Fake::new(imap_folders());
    fake.page((1..=10).map(inbox).collect(), "c1", false);
    let store = file_store(files);
    let t = setup_on(account, fake, store).await;
    let asked = Watched::new(t.fake.clone());
    start(&t, asked.clone());
    run_for(5).await;
    assert_eq!(t.threads(Query::default()).await.len(), 10);
    (t, asked)
}

fn start(t: &Setup, mail: Arc<Watched>) {
    let session = Session {
        mail,
        submit: t.fake.clone(),
        calendar: None,
    };
    t.engine.start(t.account, session, DEFAULT_POLL).unwrap();
}

async fn is_here(t: &Setup, row: &str) -> bool {
    let stored = stored(&t.engine, t.account).await;
    stored.iter().any(|s| s == row)
}

/// Once, and not in the Inbox: Gmail has no folder for it.
async fn is_archived(t: &Setup, n: u32) -> bool {
    let stored = stored(&t.engine, t.account).await;
    let of_it = |s: &&String| s.starts_with(&format!("m{n}:"));
    let rows: Vec<_> = stored.iter().filter(of_it).collect();
    rows.len() == 1 && !rows[0].contains("INBOX")
}

/// An IMAP account has two lanes when it may have a connection for the changes. Else it does one
/// thing at a time.
#[tokio::test(start_paused = true)]
async fn an_account_has_two_lanes_when_its_connections_allow_it() {
    let one = [1, 3].map(|connections| (imap_with(connections), false));
    let more = two_lanes().chain([imap_with(8)]).map(|a| (a, true));
    for (account, two) in one.into_iter().chain(more) {
        let (t, asked) = started(account.clone()).await;
        t.fake.script().sync_delay = Some(Duration::from_secs(2));
        t.fake.script().apply_delay = Some(Duration::from_secs(1));
        for n in 1..=10 {
            let (thread, _) = t.find(n).await;
            t.engine.archive(thread).await.unwrap();
            t.engine.wake(t.account);
            tokio::time::sleep(Duration::from_millis(700)).await;
        }
        run_for(60).await;
        assert_eq!(t.fake.script().applied.len(), 10);
        assert_eq!(asked.together() > Duration::ZERO, two, "{account:?}");
        assert_eq!((asked.most(Lane::Read), asked.most(Lane::Change)), (1, 1));
    }
}

/// One change that needs an hour: new mail and an opened folder come meanwhile.
#[tokio::test(start_paused = true)]
async fn reads_do_not_wait_for_a_slow_change() {
    for account in apis() {
        let (t, _) = started(account).await;
        t.fake.script().apply_delay = Some(HOUR);
        let (thread, _) = t.find(1).await;
        t.engine.archive(thread).await.unwrap();
        run_for(1).await;

        t.fake.page(vec![inbox(11)], "c2", false);
        t.engine.wake(t.account);
        run_for(1).await;
        assert!(is_here(&t, "m11: INBOX").await, "new mail");

        t.fake.script().folder_pages.push_back(Ok(Changes {
            changes: vec![new(12, &["Travel"], Flags::default(), None)],
            cursor: SyncCursor("end".into()),
            more: false,
            unopened: Vec::new(),
        }));
        t.engine.select_folder(t.account, Some("Travel".into()));
        let asked = Instant::now();
        let page = t.engine.folder_page(t.account, "Travel".into(), None);
        page.await.unwrap();
        assert!(asked.elapsed() < Duration::from_secs(1));
        assert!(is_here(&t, "m12: Travel").await, "the opened folder");
        assert!(t.fake.script().applied.is_empty(), "the change still waits");
        assert!(is_archived(&t, 1).await);
    }
}

/// The same over IMAP: the page waits for the group of changes at the server, and not for the
/// ones after it.
#[tokio::test(start_paused = true)]
async fn an_imap_page_is_saved_after_one_group_of_changes() {
    for account in [imap_account(), google_imap_account()] {
        let (t, _) = started(account).await;
        t.fake.script().apply_delay = Some(Duration::from_secs(20));
        for n in 1..=10 {
            let (thread, _) = t.find(n).await;
            t.engine.archive(thread).await.unwrap();
        }
        run_for(1).await;
        t.fake.page(vec![inbox(11)], "c2", false);
        t.engine.wake(t.account);
        run_for(5).await;
        assert!(
            !is_here(&t, "m11: INBOX").await,
            "a change is at the server"
        );
        run_for(35).await;
        assert!(is_here(&t, "m11: INBOX").await, "new mail");
        let applied = t.fake.script().applied.len();
        assert!((1..=3).contains(&applied), "{applied} changes before it");
        run_for(300).await;
        for n in 1..=10 {
            assert!(is_archived(&t, n).await, "{n}");
        }
    }
}

/// The last sync was long, as the first one of an account is. New mail does not wait as long again
/// while the changes go on.
#[tokio::test(start_paused = true)]
async fn new_mail_over_imap_comes_soon_after_a_long_sync_while_changes_go_on() {
    let (t, _) = started(imap_account()).await;
    t.fake.script().sync_delay = Some(Duration::from_secs(600));
    t.engine.wake(t.account);
    run_for(602).await;
    t.fake.script().sync_delay = None;
    t.fake.script().apply_delay = Some(Duration::from_secs(3));
    for n in 1..=10 {
        let (thread, _) = t.find(n).await;
        t.engine.archive(thread).await.unwrap();
    }
    run_for(4).await;
    t.fake.page(vec![inbox(11)], "c2", false);
    t.engine.wake(t.account);
    run_for(5).await;
    assert!(is_here(&t, "m11: INBOX").await, "new mail");
    let applied = t.fake.script().applied.len();
    assert!(applied < 10, "the changes ended first");
}

/// The move of an email ends while a page is on its way, and the server does not tell the new id.
/// The page has the email in the folder that it left and in the other one: Hyperbox asks once
/// more, and shows it one time.
#[tokio::test(start_paused = true)]
async fn a_page_that_crossed_a_move_without_a_new_id_is_asked_for_again() {
    for (ids, asks) in [(Ids::Copyuid, 1), (Ids::Unknown, 2)] {
        let (t, _) = started(imap_account()).await;
        t.fake.script().ids = ids;
        t.fake.script().sync_delay = Some(Duration::from_secs(60));
        let before = t.fake.calls("sync").len();
        t.engine.wake(t.account);
        run_for(1).await;
        let (thread, _) = t.find(1).await;
        t.engine.archive(thread).await.unwrap();
        run_for(1).await;
        assert_eq!(t.fake.script().applied.len(), 1);
        t.fake.script().sync_delay = None;
        run_for(59).await;
        assert!(t.fake.calls("sync").len() >= before + asks, "{ids:?}");
        let stored = stored(&t.engine, t.account).await;
        assert_eq!(stored, t.fake.listing(), "{ids:?}");
        assert_eq!(stored.len(), 10);
    }
}

/// A page waits for the group of changes that the server did and did not answer yet. The page has
/// the moved email with its new id, which the store learns only from this answer. Then no other
/// group begins before the page is saved.
#[tokio::test(start_paused = true)]
async fn no_change_crosses_the_save_of_an_imap_page() {
    let (t, _) = started(imap_account()).await;
    let rows_of = async |n: u32| {
        let (account, name) = (t.account, format!("msg-{n}@mail.example.com"));
        let read = move |s: &dyn Store| {
            let mut rows = 0;
            let ids = s.remote_ids(account)?;
            for thread in s.threads_for_remote(account, &ids)? {
                let mail = s.thread(thread)?;
                let is_it = |m: &MessageMeta| m.message_id.as_ref() == Some(&name);
                rows += mail.iter().filter(|(m, _)| is_it(m)).count();
            }
            Ok(rows)
        };
        t.engine.read(read).await.unwrap()
    };
    t.fake.script().ids = Ids::Copyuid;
    t.fake.script().sync_delay = Some(Duration::from_secs(10));
    t.engine.wake(t.account);
    run_for(1).await;
    let (first, _) = t.find(1).await;
    let (second, _) = t.find(2).await;
    t.fake.script().answer_delay = Some(Duration::from_secs(30));
    t.engine.archive(first).await.unwrap();
    run_for(1).await;
    let listing = t.fake.listing();
    let moved = listing.iter().find(|m| !m.contains("INBOX")).unwrap();
    let (id, place) = moved.split_once(": ").unwrap();
    assert_ne!(id, "m1", "the server did the move");

    // The page looked into the Inbox before the move and into the other folder after it. The list
    // of a folder that is new holds up its save.
    let Change::Summary(mut copy) = t.fake.summary(1, 0) else {
        unreachable!()
    };
    (copy.remote_id, copy.folders) = (id.into(), vec![place.into()]);
    let plans = new(20, &["Plans"], Flags::default(), None);
    t.fake.page(vec![Change::Summary(copy), plans], "c2", false);
    t.fake.script().folders.push(folder("Plans", "Plans", None));
    t.fake.script().folders_delay = Some(Duration::from_secs(20));
    run_for(18).await;
    assert_eq!(
        (rows_of(1).await, rows_of(20).await),
        (1, 0),
        "no answer yet"
    );

    t.engine.archive(second).await.unwrap();
    run_for(20).await;
    assert_eq!(rows_of(20).await, 0, "the page waits for its folder");
    assert_eq!(t.fake.script().applied.len(), 1, "a group before the save");

    run_for(60).await;
    assert_eq!((rows_of(1).await, rows_of(20).await), (1, 1));
    assert_eq!(t.fake.script().applied.len(), 2);
    assert_eq!(rows_of(2).await, 1);
    assert!(!is_here(&t, "m2: INBOX").await);
}

/// An email moves while the server looks for it, and the answer has the id that it had before. The
/// search still finds it.
#[tokio::test(start_paused = true)]
async fn a_search_finds_an_email_that_moves_meanwhile() {
    let (t, _) = started(imap_account()).await;
    t.fake.script().ids = Ids::Copyuid;
    let found = |n: u32, id: &str| {
        let Change::Summary(mut hit) = t.fake.summary(n, 0) else {
            unreachable!()
        };
        hit.remote_id = id.into();
        hit
    };
    t.fake.script().search_page = vec![found(1, "m1"), found(2, "m2")];
    t.fake.script().search_delay = Some(Duration::from_secs(5));
    let query = parse_search("Subject").unwrap();
    let (thread, _) = t.find(1).await;
    let (other, _) = t.find(2).await;
    let search = t.engine.search_remote(t.account, &query, 10);
    let moves = async {
        run_for(1).await;
        t.engine.archive(thread).await.unwrap();
        run_for(1).await;
        let listing = t.fake.listing();
        let new = listing.iter().find(|m| !m.contains("INBOX")).unwrap();
        let id = new.split_once(':').unwrap().0;
        assert_ne!(id, "m1");
        t.fake.script().search_page[0] = found(1, id);
    };
    let (found, ()) = tokio::join!(search, moves);
    assert_eq!(found.unwrap().0, [other, thread]);
    assert_eq!(t.fake.calls("search").len(), 2);
}

/// One page that needs an hour: a click goes to the server meanwhile, and the page, which is from
/// before it, does not take it back.
#[tokio::test(start_paused = true)]
async fn a_change_does_not_wait_for_a_slow_read_and_the_read_does_not_undo_it() {
    for account in two_lanes() {
        let (t, _) = started(account).await;
        t.fake.script().sync_delay = Some(HOUR);
        t.fake.page(vec![inbox(1), inbox(11)], "c2", false);
        t.engine.wake(t.account);
        run_for(1).await;
        let (thread, _) = t.find(1).await;
        t.engine.archive(thread).await.unwrap();
        run_for(1).await;
        assert_eq!(t.fake.script().applied.len(), 1);
        t.fake.script().sync_delay = None;
        run_for(3600).await;
        assert!(is_here(&t, "m11: INBOX").await, "the page came");
        assert!(is_archived(&t, 1).await);
    }
}

/// The app closes, and the account goes, without a wait for what is at the server. After a start
/// the change goes again.
#[tokio::test(start_paused = true)]
async fn a_stop_does_not_wait_for_either_lane() {
    for account in two_lanes() {
        for remove in [false, true] {
            let files = tempfile::tempdir().unwrap();
            let (mut t, asked) = started_in(account.clone(), &files).await;
            {
                let mut script = t.fake.script();
                script.sync_delay = Some(HOUR);
                script.apply_delay = Some(HOUR);
            }
            let (thread, _) = t.find(1).await;
            t.engine.archive(thread).await.unwrap();
            t.engine.wake(t.account);
            run_for(1).await;
            assert!(asked.together() > Duration::ZERO, "both are at the server");
            let stopped = Instant::now();
            if remove {
                t.engine.remove_account(t.account).await.unwrap();
            } else {
                t.engine.shutdown().await;
            }
            assert!(stopped.elapsed() < Duration::from_secs(1));
            run_for(7200).await;
            assert!(t.fake.script().applied.is_empty());
            if remove {
                assert!(stored(&t.engine, t.account).await.is_empty());
                continue;
            }
            t.fake.script().sync_delay = None;
            t.fake.script().apply_delay = None;
            let queue = t.dir.path().join("queue.sqlite3");
            let engine = Engine::open(file_store(&files), queue, DEFAULT_UNDO_WINDOW).await;
            t.engine = engine.unwrap();
            start(&t, asked);
            run_for(5).await;
            assert_eq!(t.fake.script().applied.len(), 1);
            assert!(is_archived(&t, 1).await);
            let state = t.engine.account_state(t.account);
            assert_eq!(state, Some(AccountState::Idle));
        }
    }
}

/// The list of the folders is from before a hide that the server did meanwhile.
#[tokio::test(start_paused = true)]
async fn a_folder_list_from_before_a_hide_does_not_show_the_folder() {
    for account in [gmail_account(), fastmail_account(), imap_account()] {
        let (t, _) = started(account).await;
        t.fake.script().folders_delay = Some(Duration::from_secs(10));
        t.engine.wake(t.account);
        run_for(2).await;
        let travel = t.folder_id("Travel").await;
        let hidden = t.engine.set_hidden(t.account, vec![travel], true);
        assert_eq!(hidden.await.unwrap(), [travel]);
        run_for(2).await;
        assert_eq!(t.fake.script().hides, [("Travel".into(), true)]);
        for _ in 0..30 {
            let account = t.account;
            let folders = t.engine.read(move |s| s.folders(account)).await.unwrap();
            assert!(folders.iter().find(|f| f.id == travel).unwrap().hidden);
            run_for(1).await;
        }
    }
}

async fn parent_of(t: &Setup, remote_id: &str) -> Option<String> {
    let account = t.account;
    let all = t.engine.read(move |s| s.folders(account)).await.unwrap();
    let parent = all
        .iter()
        .find(|f| f.remote_id == remote_id)
        .unwrap()
        .parent;
    let parent = all.iter().find(|f| Some(f.id) == parent)?;
    Some(parent.remote_id.clone())
}

/// The list of the folders is from before a move that the server did meanwhile, also when the
/// list takes longer than the time in which a late one is expected.
#[tokio::test(start_paused = true)]
async fn a_folder_list_from_before_a_move_keeps_the_new_place() {
    for account in apis() {
        for list in [10, 180] {
            let (t, _) = started(account.clone()).await;
            t.fake.script().folders.push(folder("Work", "Work", None));
            t.engine.wake(t.account);
            run_for(2).await;
            let (travel, work) = (t.folder_id("Travel").await, t.folder_id("Work").await);

            t.fake.script().folders_delay = Some(Duration::from_secs(list));
            t.engine.wake(t.account);
            run_for(2).await;
            let moved = t.engine.move_folder(t.account, travel, Some(work));
            moved.await.unwrap();
            run_for(2).await;
            assert_eq!(t.fake.script().folder_moves.len(), 1, "during the list");
            t.fake.script().folders_delay = None;
            for _ in 0..list + 20 {
                assert_eq!(
                    parent_of(&t, "Travel").await.as_deref(),
                    Some("Work"),
                    "{list} s"
                );
                run_for(1).await;
            }
            assert_eq!(t.fake.script().folder_moves.len(), 1);
        }
    }
}

/// The name waits for the move that the lane of the changes sends, and does not send it again.
#[tokio::test(start_paused = true)]
async fn a_rename_waits_for_the_move_at_the_server() {
    for account in apis() {
        let (t, asked) = started(account).await;
        t.fake.script().folders.push(folder("Work", "Work", None));
        t.engine.wake(t.account);
        run_for(2).await;
        let (travel, work) = (t.folder_id("Travel").await, t.folder_id("Work").await);
        t.fake.script().apply_delay = Some(Duration::from_secs(30));
        let moved = t.engine.move_folder(t.account, travel, Some(work));
        moved.await.unwrap();
        run_for(1).await;
        t.fake.page(vec![inbox(11)], "c2", false);
        t.engine.wake(t.account);
        let renamed = t.engine.rename_folder(t.account, travel, "Trips");
        let reads = async {
            run_for(1).await;
            assert!(is_here(&t, "m11: INBOX").await, "new mail");
            assert!(t.fake.script().folder_moves.is_empty(), "the move waits");
            assert!(t.fake.script().folder_renames.is_empty(), "and the name");
        };
        let (renamed, ()) = tokio::join!(renamed, reads);
        assert_eq!(renamed.unwrap().name, "Trips");
        run_for(60).await;
        assert_eq!(t.fake.script().folder_moves.len(), 1);
        assert_eq!(t.fake.script().folder_renames.len(), 1);
        assert_eq!(asked.most(Lane::Change), 1);
        assert_eq!(parent_of(&t, "Travel").await.as_deref(), Some("Work"));
    }
}

/// A rename that was cut off ends in the next rounds, one try in each, and does not wait for the
/// change that is at the server.
#[tokio::test(start_paused = true)]
async fn a_rename_ends_while_a_change_waits_for_its_server() {
    for account in apis() {
        let (t, _) = started(account).await;
        let (thread, _) = t.find(1).await;
        t.fake.script().apply_delay = Some(HOUR);
        t.engine
            .move_thread(thread, t.folder_id("Travel").await, None)
            .await
            .unwrap();
        run_for(1).await;
        let broken = Error::Server {
            message: "try again".into(),
            retry_after: None,
        };
        t.fake.script().apply_delay = None;
        t.fake.script().rename_answers = [Ok(false), Err(broken), Ok(true)].into();

        let travel = t.folder_id("Travel").await;
        t.engine
            .rename_folder(t.account, travel, "Trips")
            .await
            .unwrap();
        run_for(1).await;
        assert_eq!(t.fake.script().folder_renames.len(), 2, "the first round");
        t.fake.page(vec![inbox(11)], "c2", false);
        t.engine.wake(t.account);
        run_for(1).await;
        assert_eq!(t.fake.script().folder_renames.len(), 3, "the next round");
        assert!(is_here(&t, "m11: INBOX").await, "new mail");
        assert!(t.fake.script().applied.is_empty(), "the change still waits");

        run_for(3600).await;
        assert_eq!(t.fake.script().applied.len(), 1);
        assert_eq!(t.fake.script().folder_renames.len(), 3);
        let account = t.account;
        let folders = t.engine.read(move |s| s.folders(account)).await.unwrap();
        assert_eq!(
            folders.iter().find(|f| f.id == travel).unwrap().name,
            "Trips"
        );
        assert!(is_here(&t, "m1: Travel").await, "the move");
    }
}

/// A full scan spares the email whose change is at the server. When the server then says that it has
/// no such email, nobody else would say so again. Not for Gmail over IMAP: without All Mail, a scan
/// cannot prove that an email is gone.
#[tokio::test(start_paused = true)]
async fn a_full_scan_beside_a_change_keeps_no_email_that_is_gone() {
    for account in apis().into_iter().chain([imap_account()]) {
        let (t, _) = started(account).await;
        {
            let mut script = t.fake.script();
            script.server.remove("m1");
            let way = 1..2;
            let mut history = History::new(&script.server, 50, way, 1);
            history.expired = true;
            script.history = Some(history);
            script.apply_delay = Some(Duration::from_secs(10));
        }
        let (thread, _) = t.find(1).await;
        t.engine.archive(thread).await.unwrap();
        run_for(1).await;
        t.engine.wake(t.account);
        run_for(15).await;
        t.engine.wake(t.account);
        run_for(5).await;
        let stored = stored(&t.engine, t.account).await;
        assert!(!stored.iter().any(|s| s.starts_with("m1:")), "{stored:?}");
        assert_eq!(stored.len(), 9);
    }
}

/// The server refuses a delete, and the copy of the email is not readable: a full sync brings it
/// back. The second page of another full sync was on its way. With its cursor, the new one would begin
/// in the middle, and its end would remove every email before that.
#[tokio::test(start_paused = true)]
async fn a_full_sync_that_starts_during_a_page_begins_at_the_start() {
    for account in two_lanes() {
        let (t, _) = started(account).await;
        let history = History::new(&t.fake.script().server, 3, 1..2, 1);
        t.fake.script().history = Some(history);
        let trashed = new(9, &["Trash"], Flags::default(), None);
        t.fake.seed(&[trashed]);
        t.engine.wake(t.account);
        run_for(2).await;
        let (_, message) = t.find(9).await;
        {
            let mut script = t.fake.script();
            script.history.as_mut().unwrap().expired = true;
            script.apply_delay = Some(Duration::from_secs(25));
            let no = Error::Rejected("no".into());
            script.apply_errors.insert("m9".into(), no);
            script.sync_delay = Some(Duration::from_secs(10));
        }
        let deleted = t.engine.delete_forever(vec![message.id]).await;
        assert_eq!(deleted.unwrap(), 1);
        let queue = Connection::open(t.dir.path().join("queue.sqlite3")).unwrap();
        queue
            .execute("UPDATE deletes SET message = '?'", [])
            .unwrap();
        t.engine.wake(t.account);
        run_for(200).await;
        let stored = stored(&t.engine, t.account).await;
        assert_eq!(stored.len(), 10, "{stored:?}");
    }
}
