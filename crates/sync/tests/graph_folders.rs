//! The folders of an Outlook account in the engine: the real client on the fake Graph.

use std::sync::Arc;
use std::time::Duration;

use hyperbox_conformance::engine::*;
use hyperbox_conformance::gmail::FakeToken;
use hyperbox_conformance::graph_mail::{FakeFolder, FakeGraphMail, INBOX, TOKEN, personal_folders};
use hyperbox_conformance::mail::Fake;
use hyperbox_core::contract::model::{
    Account, CredentialRef, Folder, GrantId, MailBackend, ProfileId, ServiceConfig, SubmitBackend,
};
use hyperbox_core::contract::query::{FolderRef, Query, Term};
use hyperbox_core::contract::session::Session;
use hyperbox_core::folder_path::Paths;
use hyperbox_graph::{GraphMail, MailboxLimit};
use hyperbox_sync::{DEFAULT_POLL, Event};

/// The mailbox of [`personal_folders`] with one email in each "2026", in the Inbox and in the
/// calendar, and an engine that synced it.
async fn synced() -> (Setup, FakeGraphMail) {
    let server = FakeGraphMail::start().await;
    server.state().folders = personal_folders();
    server.state().folder_page = 100;
    let received = jiff::Timestamp::now().to_string();
    for (folder, id) in [
        (INBOX, "in"),
        ("f-travel-2026", "travel"),
        ("f-work-2026", "work"),
        ("f-calendar", "event"),
    ] {
        server.deliver(folder, id, &format!("Mail {id}"), &received);
    }
    let oauth = CredentialRef::OAuth {
        grant: GrantId::Mail,
    };
    let account = Account {
        profile: ProfileId::Microsoft,
        mail: ServiceConfig::new(MailBackend::Graph, oauth.clone()),
        submit: ServiceConfig::new(SubmitBackend::Graph, oauth),
        ..imap_account()
    };
    let t = setup(account, Fake::new(Vec::new())).await;
    let limit = MailboxLimit::new();
    let source = GraphMail::routed(FakeToken::new(TOKEN), &server.uri(), &limit).unwrap();
    t.engine
        .start(t.account, Session::single(Arc::new(source)), DEFAULT_POLL)
        .unwrap();
    until(&t, "the first sync", async || {
        mail_in(&t, "INBOX/Travel/2026").await.len() == 1
            && mail_in(&t, "Work/2026").await.len() == 1
            && t.cursor().await.is_some()
    })
    .await;
    (t, server)
}

/// The server is a real one on this computer, so the time here is real too.
async fn until(t: &Setup, what: &str, ready: impl AsyncFn() -> bool) {
    for _ in 0..400 {
        if ready().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("{what} did not come: {:?}", paths(t).await);
}

async fn folders(t: &Setup) -> Vec<Folder> {
    let account = t.account;
    t.engine.read(move |s| s.folders(account)).await.unwrap()
}

async fn paths(t: &Setup) -> Vec<String> {
    let folders = folders(t).await;
    let all = Paths::new(&folders);
    folders.iter().map(|f| all.of(f)).collect()
}

/// The subjects that a search in the folder with this path finds.
async fn mail_in(t: &Setup, path: &str) -> Vec<String> {
    let query = Query::default().and(Term::In(FolderRef::Name(path.into())));
    let threads = t.threads(query).await;
    threads.into_iter().map(|row| row.subject).collect()
}

#[tokio::test]
async fn a_search_in_a_folder_takes_its_path_and_mail_outside_the_list_is_not_there() {
    let (t, _server) = synced().await;
    assert_eq!(mail_in(&t, "INBOX/Travel/2026").await, ["Mail travel"]);
    assert_eq!(mail_in(&t, "Work/2026").await, ["Mail work"]);
    assert_eq!(
        mail_in(&t, "2026").await.len(),
        2,
        "both have this own name"
    );
    assert_eq!(t.threads(Query::default()).await.len(), 3);
    assert!(!paths(&t).await.contains(&"Calendar".to_string()));
}

#[tokio::test]
async fn a_new_parent_keeps_the_folder_and_its_mail() {
    let (t, server) = synced().await;
    let id = |folders: Vec<Folder>| {
        let mut of = folders
            .into_iter()
            .filter(|f| f.remote_id == "f-travel-2026");
        of.next().unwrap().id
    };
    let before = id(folders(&t).await);
    {
        let mut state = server.state();
        let folder = state.folders.iter_mut().find(|f| f.id == "f-travel-2026");
        folder.unwrap().parent = Some("f-mailspring".into());
    }
    t.engine.wake(t.account);
    until(&t, "the new parent", async || {
        paths(&t).await.contains(&"Mailspring/2026".to_string())
    })
    .await;
    assert_eq!(id(folders(&t).await), before);
    assert_eq!(mail_in(&t, "Mailspring/2026").await, ["Mail travel"]);
}

/// Another program moves a message to the Inbox and deletes its folder with the rest.
#[tokio::test]
async fn a_folder_that_is_deleted_goes_with_its_mail_but_not_what_moved_away() {
    let (mut t, server) = synced().await;
    let received = jiff::Timestamp::now().to_string();
    server.deliver("f-travel-2026", "stays", "Mail stays", &received);
    t.engine.wake(t.account);
    until(&t, "the second message", async || {
        mail_in(&t, "INBOX/Travel/2026").await.len() == 2
    })
    .await;
    t.events();

    server.move_to("travel", INBOX);
    server.delete_folder("f-travel-2026");
    let subjects = async || {
        let rows = t.threads(Query::default()).await.into_iter();
        let mut subjects: Vec<String> = rows.map(|row| row.subject).collect();
        subjects.sort();
        subjects
    };
    let left = ["Mail in", "Mail travel", "Mail work"];
    until(&t, "the end of the folder", async || {
        t.engine.wake(t.account);
        tokio::time::sleep(Duration::from_millis(300)).await;
        subjects().await == left
    })
    .await;
    let new = |e: &Event| matches!(e, Event::NewMail { .. });
    assert!(!t.events().iter().any(new));

    // The folder comes back with its mail.
    let folder = FakeFolder::new("f-travel-2026", "2026", Some("f-travel"));
    server.state().folders.push(folder);
    server.deliver("f-travel-2026", "stays", "Mail stays", &received);
    t.engine.wake(t.account);
    until(&t, "the folder again", async || {
        mail_in(&t, "INBOX/Travel/2026").await == ["Mail stays"]
    })
    .await;
}
