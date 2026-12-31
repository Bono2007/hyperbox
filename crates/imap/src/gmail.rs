//! Gmail's X-GM-EXT-1 identities and labels. A mailbox UID is only a locator.
use std::collections::{BTreeSet, HashMap};

use hyperbox_core::contract::model::FolderRole;
use hyperbox_core::contract::source::{Applied, Change, RemoteFolder};
use hyperbox_core::contract::{Error, Result};

use crate::actions::not_found;
use crate::cursor::State;
use crate::delete;
use crate::marks::Stores;
use crate::session::{Budget, Command, Fetched, Session};
use crate::uidset::UidSet;

/// Most message ids in one search. More would make a line that a server can refuse.
const SEARCHED_IDS: usize = 50;

pub(crate) fn remote_id(id: u64) -> String {
    format!("gm:{id}")
}

pub(crate) fn id(remote: &str) -> Option<u64> {
    remote.strip_prefix("gm:")?.parse().ok()
}

fn system_label(role: FolderRole) -> Option<&'static str> {
    Some(match role {
        FolderRole::Inbox => "\\Inbox",
        FolderRole::Spam => "\\Spam",
        FolderRole::Trash => "\\Trash",
        FolderRole::Starred => "\\Starred",
        FolderRole::Important => "\\Important",
        FolderRole::Drafts => "\\Draft",
        FolderRole::Sent => "\\Sent",
        FolderRole::All | FolderRole::Archive => return None,
    })
}

pub(crate) fn memberships(
    folders: &[RemoteFolder],
    home: &str,
    message: &Fetched,
) -> Result<Vec<String>> {
    let labels = message.gmail_labels.as_ref().ok_or_else(incomplete)?;
    let has = |name: &str| labels.iter().any(|l| l.eq_ignore_ascii_case(name));
    let hidden_from_all = has("\\Trash")
        || has("\\Spam")
        || folders.iter().any(|f| {
            f.remote_id == home && matches!(f.role, Some(FolderRole::Trash | FolderRole::Spam))
        });
    Ok(folders
        .iter()
        .filter(|f| {
            f.remote_id == home
                || match f.role {
                    Some(FolderRole::All) => !hidden_from_all,
                    Some(FolderRole::Drafts) => {
                        has("\\Draft") || has("\\Drafts") || message.flags.is_some_and(|f| f.draft)
                    }
                    Some(FolderRole::Starred) => {
                        has("\\Starred") || message.flags.is_some_and(|f| f.starred)
                    }
                    role => role
                        .and_then(system_label)
                        .map_or_else(|| labels.contains(&f.remote_id), has),
                }
        })
        .map(|f| f.remote_id.clone())
        .collect())
}

pub(crate) fn incomplete() -> Error {
    Error::Server {
        message: "Gmail returned incomplete message metadata".into(),
        retry_after: None,
    }
}

/// SEARCH uses the account-wide ID even after archive, a move or a UIDVALIDITY change.
pub(crate) async fn locate(
    session: &mut Session,
    id: u64,
    write: bool,
) -> Result<Option<(String, u32)>> {
    let (found, unopened) = find(session, id, write).await?;
    if found.is_none() && !unopened.is_empty() {
        return Err(not_searched());
    }
    Ok(found.map(|(path, _, uid)| (path, uid)))
}

/// Those of `ids` that the account does not have any more: All Mail, Trash and Spam are complete
/// together, so all three must open, and none of them has the message. Empty when one of them
/// is hidden from IMAP, `None` when one does not open or names its messages only in part.
pub(crate) async fn missing(
    session: &mut Session,
    ids: &BTreeSet<u64>,
) -> Result<Option<BTreeSet<u64>>> {
    let mut left = ids.clone();
    for role in [FolderRole::All, FolderRole::Trash, FolderRole::Spam] {
        let folders = session.gmail_folders().await?;
        let Some(path) = folders
            .iter()
            .find(|f| f.role == Some(role))
            .map(|f| f.remote_id.clone())
        else {
            return Ok(Some(BTreeSet::new()));
        };
        if session.try_examine(&path).await?.is_none() {
            return Ok(None);
        }
        let Some(found) = uids_of(session, &left).await? else {
            return Ok(None);
        };
        left.retain(|id| !found.contains_key(id));
    }
    Ok(Some(left))
}

/// The UIDs in the open mailbox of those of `ids` that it has. `None` when the server names its
/// messages only in part.
async fn uids_of(session: &mut Session, ids: &BTreeSet<u64>) -> Result<Option<HashMap<u64, u32>>> {
    let asked: Vec<u64> = ids.iter().copied().collect();
    let mut hits = Vec::new();
    for ids in asked.chunks(SEARCHED_IDS) {
        let last = ids.len() - 1;
        let keys = ids.iter().enumerate().map(|(i, id)| match i == last {
            true => format!("X-GM-MSGID {id}"),
            false => format!("OR X-GM-MSGID {id} "),
        });
        let search = Command::search().raw(keys.collect::<String>());
        hits.extend(session.uid_search(search).await?);
    }
    let hits: UidSet = hits.into_iter().collect();
    if hits.is_empty() {
        return Ok(Some(HashMap::new()));
    }
    let answer = session
        .uid_fetch(&hits.to_string(), "(UID X-GM-MSGID)", None, Budget::Listing)
        .await?;
    let named = answer.messages.iter().filter(|m| hits.contains(m.uid));
    let named: HashMap<u32, u64> = named
        .filter_map(|m| m.gmail_id.map(|id| (m.uid, id)))
        .collect();
    let complete = named.len() == hits.iter().count();
    Ok(complete.then(|| named.into_iter().map(|(uid, id)| (id, uid)).collect()))
}

/// Marks many messages: one set in each mailbox that has some of them. Each of `ids` comes with
/// its place in `results`. An error ends it for every message without a result.
pub(crate) async fn mark(
    session: &mut Session,
    mut ids: Vec<(u64, usize)>,
    stores: &Stores,
    results: &mut [Option<Result<Applied>>],
) -> Result<()> {
    let mut folders = session.gmail_folders().await?.to_vec();
    let mut refreshed = false;
    let mut unsearched;
    loop {
        unsearched = false;
        folders.sort_by_key(search_order);
        for folder in &folders {
            if ids.is_empty() {
                return Ok(());
            }
            let Some(mailbox) = session.try_select(&folder.remote_id).await? else {
                unsearched = true;
                continue;
            };
            let asked = ids.iter().map(|(id, _)| *id).collect();
            let found = match uids_of(session, &asked).await {
                Ok(found) => found,
                Err(e) => {
                    session.refused(e).await?;
                    None
                }
            };
            let Some(found) = found else {
                unsearched = true;
                continue;
            };
            let here = ids.extract_if(.., |(id, _)| found.contains_key(id));
            let mut members: Vec<(u32, usize)> = here.map(|(id, at)| (found[&id], at)).collect();
            stores.send(session, mailbox, &mut members, results).await?;
        }
        // As in `find`.
        let previous = session.gmail_folders().await?.to_vec();
        folders = session.list().await?;
        if refreshed || folders == previous {
            break;
        }
        refreshed = true;
    }
    for (_, at) in ids {
        results[at] = Some(Err(match unsearched {
            true => not_searched(),
            false => not_found(),
        }));
    }
    Ok(())
}

/// All Mail has most messages, Trash and Spam have the rest. The other mailboxes count when one
/// of these is hidden from IMAP.
fn search_order(folder: &RemoteFolder) -> u8 {
    match folder.role {
        Some(FolderRole::All) => 0,
        Some(FolderRole::Trash | FolderRole::Spam) => 1,
        _ => 2,
    }
}

fn not_searched() -> Error {
    Error::Server {
        message: "A Gmail mailbox could not be searched".into(),
        retry_after: None,
    }
}

/// The first mailbox that has the message, with its UIDVALIDITY and the UID there, and the
/// mailboxes that did not open before it.
async fn find(
    session: &mut Session,
    id: u64,
    write: bool,
) -> Result<(Option<(String, u32, u32)>, Vec<String>)> {
    let mut folders = session.gmail_folders().await?.to_vec();
    let mut refreshed = false;
    loop {
        folders.sort_by_key(search_order);
        let mut unopened = Vec::new();
        for folder in folders {
            let path = folder.remote_id;
            let opened = if write {
                match session.select(&path).await {
                    Err(Error::Rejected(_)) if session.usable() => None,
                    opened => Some(opened?),
                }
            } else {
                session.try_examine(&path).await?
            };
            let Some(opened) = opened else {
                unopened.push(path);
                continue;
            };
            let hits = session
                .uid_search(Command::search().raw(format!("X-GM-MSGID {id}")))
                .await?;
            if let Some(&uid) = hits.first() {
                return Ok((Some((path, opened.uidvalidity, uid)), unopened));
            }
        }
        // A kept reader session can outlive its folder list. Gmail can expose a
        // message only in a new label when All Mail is hidden from IMAP.
        if !refreshed {
            let previous = session.gmail_folders().await?.to_vec();
            folders = session.list().await?;
            if folders != previous {
                refreshed = true;
                continue;
            }
        }
        return Ok((None, unopened));
    }
}

/// Whether every message of the account is in one of the mailboxes that opened.
fn shows_all_mail(folders: &[RemoteFolder], unopened: &[String]) -> bool {
    [FolderRole::All, FolderRole::Spam, FolderRole::Trash]
        .iter()
        .all(|role| {
            folders
                .iter()
                .any(|f| f.role == Some(*role) && !unopened.contains(&f.remote_id))
        })
}

/// Removes the message from `bins`, the Trash and Spam of the account.
pub(crate) async fn delete_forever(
    session: &mut Session,
    id: u64,
    bins: &[&str],
) -> Result<Applied> {
    let mut deleted = false;
    for bin in bins {
        if session.try_select(bin).await?.is_none() {
            // `locate` says below whether the message can be in this one.
            continue;
        }
        let uids = session
            .uid_search(Command::search().raw(format!("X-GM-MSGID {id}")))
            .await?;
        if !uids.is_empty() {
            delete::remove(session, &uids.into_iter().collect()).await?;
            deleted = true;
        }
    }
    if deleted {
        return Ok(Applied::Gone);
    }
    match locate(session, id, false).await? {
        Some((path, _)) if bins.contains(&path.as_str()) => {
            Err(delete::retry("Gmail did not open Trash or Spam"))
        }
        None if shows_all_mail(session.gmail_folders().await?, &[]) => Ok(Applied::Gone),
        _ => Ok(Applied::Unchanged),
    }
}

/// Reconcile a vanished mailbox UID or a rejected action against the current server labels.
/// `state` is the one of the sync, and it learns where the message is now. A rejected action has
/// none: a message that can be in a mailbox that did not open gives no change then, and the next
/// sync asks again.
pub(crate) async fn recheck(
    session: &mut Session,
    id: u64,
    state: Option<&mut State>,
) -> Result<Vec<Change>> {
    let remote = remote_id(id);
    let (found, unopened) = find(session, id, false).await?;
    let Some((path, uidvalidity, uid)) = found else {
        // A Gmail user can hide All Mail, Spam or Trash from IMAP, and one of them can
        // refuse to open. A message leaving the last visible folder can still exist there.
        if shows_all_mail(session.gmail_folders().await?, &unopened) {
            return Ok(vec![Change::Deleted { remote_id: remote }]);
        }
        let folders = match state {
            Some(state) => unopened
                .into_iter()
                .filter(|path| state.has_gmail(path, id))
                .collect(),
            None if unopened.is_empty() => Vec::new(),
            None => return Ok(Vec::new()),
        };
        return Ok(vec![Change::Folders {
            remote_id: remote,
            folders,
        }]);
    };
    let answer = session
        .uid_fetch(
            &uid.to_string(),
            "(UID FLAGS X-GM-MSGID X-GM-LABELS)",
            None,
            Budget::Listing,
        )
        .await?;
    let message = answer
        .messages
        .iter()
        .find(|m| m.gmail_id == Some(id))
        .ok_or_else(incomplete)?;
    let flags = message.flags.ok_or_else(incomplete)?;
    let folders = memberships(session.gmail_folders().await?, &path, message)?;
    // The mailbox can lose the message again before a scan names it there. Without its UID no
    // later sync would see that.
    if let Some(state) = state {
        state.record_gmail(&path, uidvalidity, uid, id, flags);
    }
    Ok(vec![
        Change::Flags {
            remote_id: remote.clone(),
            flags,
        },
        Change::Folders {
            remote_id: remote,
            folders,
        },
    ])
}

/// All Mail is implicit. Gmail archives by removing the inbox label.
pub(crate) async fn move_labels(
    session: &mut Session,
    id: u64,
    add: &[String],
    remove: &[String],
) -> Result<()> {
    let folders = session.gmail_folders().await?;
    let labels = |paths: &[String], skip: &[String]| -> Result<Vec<String>> {
        let mut labels = Vec::new();
        for path in paths.iter().filter(|p| !skip.contains(p)) {
            let folder = folders
                .iter()
                .find(|f| f.remote_id == *path)
                .ok_or_else(|| Error::Rejected("The Gmail label no longer exists".into()))?;
            if folder.role == Some(FolderRole::All) {
                continue;
            }
            let label = folder.role.and_then(system_label).unwrap_or(path);
            if !labels.iter().any(|l| l == label) {
                labels.push(label.to_owned());
            }
        }
        Ok(labels)
    };
    let adding = labels(add, remove)?;
    let removing = labels(remove, add)?;
    for (change, names) in [("+X-GM-LABELS", adding), ("-X-GM-LABELS", removing)] {
        if names.is_empty() {
            continue;
        }
        // Moving to Trash or Spam can remove the UID from the selected mailbox.
        let (_, uid) = locate(session, id, true)
            .await?
            .ok_or_else(|| Error::NotFound("The Gmail message is gone".into()))?;
        session.store_labels(uid, change, &names).await?;
    }
    Ok(())
}
