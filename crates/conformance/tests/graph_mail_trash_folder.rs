//! A Folder of `GraphMail` that goes to Deleted Items on the fake Graph mail service.

use hyperbox_conformance::gmail::FakeToken;
use hyperbox_conformance::graph_mail::{FakeFolder, FakeGraphMail, Seen, TOKEN, personal_folders};
use hyperbox_core::contract::model::FolderRole;
use hyperbox_core::contract::source::{MailSource, RemoteFolder};
use hyperbox_core::contract::{Error, Result};
use hyperbox_graph::{GraphMail, MailboxLimit};

struct World {
    fake: FakeGraphMail,
    mail: GraphMail,
    trash: String,
}

/// "Work" with "Plans" inside.
async fn world() -> World {
    let fake = FakeGraphMail::start().await;
    let mut folders = personal_folders();
    folders.push(FakeFolder::new("f-plans", "Plans", Some("f-work")));
    fake.state().folders = folders;
    let token = FakeToken::new(TOKEN);
    let mail = GraphMail::routed(token, &fake.uri(), &MailboxLimit::new()).unwrap();
    let listed = mail.folders().await.unwrap();
    let trash = listed.iter().find(|f| f.role == Some(FolderRole::Trash));
    let trash = trash.unwrap().remote_id.clone();
    World { fake, mail, trash }
}

impl World {
    fn add(&self, id: &str, name: &str, parent: Option<&str>) {
        let folder = FakeFolder::new(id, name, parent);
        self.fake.state().folders.push(folder);
    }

    /// The name and the parent of a folder on the server.
    fn server(&self, id: &str) -> (String, Option<String>) {
        let state = self.fake.state();
        let folder = state.folders.iter().find(|f| f.id == id).unwrap();
        (folder.name.clone(), folder.parent.clone())
    }

    fn requests(&self) -> (usize, usize) {
        let state = self.fake.state();
        let count = |is: &dyn Fn(&Seen) -> bool| state.seen.iter().filter(|s| is(s)).count();
        (
            count(&|s| s.path.ends_with("/move")),
            count(&|s| s.method == "PATCH"),
        )
    }

    /// The answer, after a check that the next list has the same row.
    async fn trash(&self, id: &str) -> Result<RemoteFolder> {
        let done = self.mail.trash_folder(id).await?.unwrap();
        let listed = self.mail.folders().await.unwrap();
        let row = listed.iter().find(|f| f.remote_id == done.remote_id);
        assert_eq!(row, Some(&done));
        Ok(done)
    }
}

#[tokio::test]
async fn a_folder_goes_to_deleted_items_in_one_request() {
    let world = world().await;
    let done = world.trash("f-work").await.unwrap();
    assert_eq!(done.parent.as_ref(), Some(&world.trash));
    assert_eq!(world.server("f-work").1, Some(world.trash.clone()));
    assert_eq!(world.server("f-plans").1.as_deref(), Some("f-work"));
    assert_eq!(world.requests(), (1, 0));
    // It is there already, and so is the one inside it.
    for id in ["f-work", "f-plans"] {
        world.trash(id).await.unwrap();
    }
    assert_eq!(world.requests(), (1, 0));
}

#[tokio::test]
async fn the_answer_has_the_new_id() {
    let world = world().await;
    world.fake.state().new_ids_for_moves = true;
    let done = world.trash("f-work").await.unwrap();
    assert_eq!(done.remote_id, "f-work-moved");
}

#[tokio::test]
async fn a_taken_name_gets_a_number() {
    let world = world().await;
    let old = world.server("f-work").0;
    world.add("f-old", &old.to_uppercase(), Some(&world.trash));
    let done = world.trash("f-work").await.unwrap();
    assert_eq!(done.name, format!("{old} 2"));
    assert_eq!(world.server("f-work").0, done.name);
    assert_eq!(world.requests(), (1, 1));
}

#[tokio::test]
async fn a_refusal_gives_the_name_back() {
    let world = world().await;
    let old = world.server("f-work");
    world.add("f-old", &old.0, Some(&world.trash));
    world.fake.state().move_answers.push_back(403);
    let refused = world.trash("f-work").await;
    assert!(matches!(refused, Err(Error::Rejected(_))), "{refused:?}");
    assert_eq!(world.server("f-work"), old);
    assert_eq!(world.requests(), (1, 2));
    let gone = world.trash("gone").await;
    assert!(matches!(gone, Err(Error::NotFound(_))), "{gone:?}");
    let special = world.trash(&world.trash).await;
    assert!(matches!(special, Err(Error::Rejected(_))), "{special:?}");
}

#[tokio::test]
async fn a_lost_answer_looks_at_the_folder() {
    let world = world().await;
    world.fake.state().new_ids_for_moves = true;
    world.fake.state().lost_writes = 1;
    let done = world.trash("f-work").await.unwrap();
    assert_eq!(done.remote_id, "f-work-moved");
    assert_eq!(world.requests(), (1, 0));
}
