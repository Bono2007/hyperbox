//! `Action::Delete`: a Message leaves Trash and Spam for good.
//!
//! Nothing brings it back, so each step looks before it removes. Only the person's own Trash and
//! Spam lose mail, never a folder of a team or of another person. The last look and the removal
//! happen while the mailbox stays open: a UID names the same message all that time, and a message
//! that another app takes out meanwhile has a new UID elsewhere.

use hyperbox_core::contract::model::FolderRole;
use hyperbox_core::contract::source::Applied;
use hyperbox_core::contract::{Error, Result};
use hyperbox_mime::headers;

use crate::actions::open;
use crate::gmail;
use crate::session::Session;
use crate::sync::{Copies, copies_selected};
use crate::uidset::UidSet;

/// Removes every copy of the Message in Trash and Spam. `Gone` when the id named one of them;
/// `Unchanged` when it names a copy in another folder, which stays.
pub(crate) async fn delete_forever(session: &mut Session, remote_id: &str) -> Result<Applied> {
    if !session.has("UIDPLUS") {
        return Err(Error::Rejected(
            "This mail server cannot delete one message forever. Delete it on the website of the provider.".into(),
        ));
    }
    let folders = session.list().await?;
    let namespaces = session.namespaces().await?;
    let (own, shared): (Vec<_>, Vec<_>) = folders
        .iter()
        .filter(|f| matches!(f.role, Some(FolderRole::Trash | FolderRole::Spam)))
        .partition(|f| namespaces.own(f));
    let bins: Vec<&str> = own.iter().map(|f| f.remote_id.as_str()).collect();
    if session.gmail()
        && let Some(id) = gmail::id(remote_id)
    {
        return gmail::delete_forever(session, id, &bins).await;
    }

    let (home, uid) = match open(session, remote_id, true).await {
        Err(Error::NotFound(_)) => return Ok(Applied::Unknown),
        opened => opened?,
    };
    let in_bin = bins.contains(&home.as_str());
    let answer = session
        .uid_list(
            &uid.to_string(),
            "(UID BODY.PEEK[HEADER.FIELDS (MESSAGE-ID)])",
        )
        .await?;
    let Some(named) = answer.messages.first() else {
        return Ok(Applied::Unknown);
    };
    if named.header.is_none() && !in_bin {
        // Without its Message-ID the copy in the trash stays unseen.
        return Err(retry("The server sent a message that Hyperbox cannot read"));
    }
    let message_id = named.header.as_deref().and_then(headers::message_id);
    let ids: Vec<&str> = message_id.as_deref().into_iter().collect();

    let (mut deleted, mut unsure) = (false, None);
    if !ids.is_empty() {
        for bin in bins.iter().filter(|bin| **bin != home) {
            match copies_to_remove(session, bin, &ids).await? {
                Copies::Found(copies) if copies.is_empty() => {}
                Copies::Found(copies) => {
                    remove(session, &copies.iter().map(|c| c.uid).collect()).await?;
                    deleted = true;
                }
                Copies::Unopened => unsure = Some(retry("The server did not open Trash or Spam")),
                Copies::Refused => {
                    unsure = Some(Error::Rejected(
                        "Hyperbox cannot find this message in the trash of this mail server. Delete it on the website of the provider.".into(),
                    ));
                }
            }
        }
    }
    if !in_bin {
        return match unsure {
            _ if deleted => Ok(Applied::Unchanged),
            Some(error) => Err(error),
            None if shared.iter().any(|f| f.remote_id == home) => Err(Error::Rejected(
                "Hyperbox deletes forever only in your own trash, and this message is in the trash of a shared folder. Delete it on the website of the provider.".into(),
            )),
            None => Ok(Applied::Unchanged),
        };
    }

    // The copy that the id names goes last: after a failure the id still names the Message.
    match open(session, remote_id, true).await {
        Err(Error::NotFound(_)) => return Ok(Applied::Unknown),
        opened => opened?,
    };
    let copies = copies_selected(session, &ids).await?.unwrap_or_default();
    let mut uids: Vec<u32> = copies.iter().map(|c| c.uid).collect();
    if !uids.contains(&uid) {
        // It has no Message-ID, or the server cannot search for one.
        if !session.uid_present(&uid.to_string()).await?.contains(&uid) {
            return Ok(Applied::Unknown);
        }
        uids.push(uid);
    }
    remove(session, &uids.into_iter().collect()).await?;
    Ok(Applied::Gone)
}

/// The messages in `path` with one of the Message-IDs. The mailbox stays open to change it.
async fn copies_to_remove(session: &mut Session, path: &str, ids: &[&str]) -> Result<Copies> {
    if session.try_select(path).await?.is_none() {
        return Ok(Copies::Unopened);
    }
    Ok(match copies_selected(session, ids).await? {
        Some(copies) => Copies::Found(copies),
        None => Copies::Refused,
    })
}

/// [`Session::delete`], and a look that the messages are gone. When it fails, the ones that stay
/// lose the mark `\Deleted` again: another app removes what has the mark.
pub(crate) async fn remove(session: &mut Session, uids: &UidSet) -> Result<()> {
    let removed = delete_and_look(session, uids).await;
    if removed.is_err()
        && session.usable()
        && let Err(e) = session
            .uid_store(uids, "-FLAGS.SILENT", &["\\Deleted"])
            .await
    {
        log::warn!("IMAP: a message that stays keeps the mark \\Deleted: {e}");
    }
    removed
}

async fn delete_and_look(session: &mut Session, uids: &UidSet) -> Result<()> {
    session.delete(uids).await?;
    // Without the right to delete here, a server can answer OK and do nothing (RFC 4314 §4).
    if session.uid_present(&uids.to_string()).await?.is_empty() {
        return Ok(());
    }
    Err(Error::Rejected(
        "This mail server does not let Hyperbox delete mail from this folder. Delete it on the website of the provider.".into(),
    ))
}

pub(crate) fn retry(message: &str) -> Error {
    Error::Server {
        message: message.into(),
        retry_after: None,
    }
}
