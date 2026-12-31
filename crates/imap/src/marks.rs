//! `Action::SetFlags` for many Messages: one `UID STORE` for a set of UIDs in each mailbox.
//!
//! A mark goes first to the copy that the `remote_id` names, then to the person's other own
//! copies of the Message, so that another mail app shows the same in each folder. The state of
//! the last sync knows the copies, so they cost no search. A Message that this state does not
//! have (the first marks after a start go out before the first sync) keeps its mark for the
//! copies here until the next sync. The copies of a team or of another person stay as they are.

use std::collections::HashMap;

use hyperbox_core::contract::model::FlagChanges;
use hyperbox_core::contract::source::{Applied, SyncCursor};
use hyperbox_core::contract::{Error, Result};
use hyperbox_core::groups::split;
use tokio::sync::Mutex;

use crate::actions::{not_found, open_mailbox};
use crate::cursor::{Loc, State, parse_remote_id};
use crate::gmail;
use crate::session::{Mailbox, Session};
use crate::uidset::{UidSet, chunks};

/// UIDs of one mailbox, each with the place of its Message in the list of the marks.
type Members = Vec<(u32, usize)>;

/// What `marks` needs of the state of the last sync, which is much larger.
struct KnownCopies {
    mailboxes: Vec<KnownMailbox>,
    /// The copy that names a Message, and another copy of it. Sorted.
    copies: Vec<(Loc, Loc)>,
}

struct KnownMailbox {
    id: u32,
    path: String,
    uidvalidity: u32,
    uids: UidSet,
}

impl KnownCopies {
    fn new(state: &State) -> Self {
        let mut copies: Vec<(Loc, Loc)> = Vec::new();
        let mut mailboxes = Vec::new();
        for f in &state.folders {
            let locs = f.aliases.keys().map(|&uid| Loc { folder: f.id, uid });
            copies.extend(locs.map(|loc| (state.canonical(loc), loc)));
            mailboxes.push(KnownMailbox {
                id: f.id,
                path: f.path.clone(),
                uidvalidity: f.uidvalidity,
                uids: f.known.keys().copied().collect(),
            });
        }
        copies.sort_unstable();
        Self { mailboxes, copies }
    }

    /// The other copies of a Message. `None` when the state does not have it.
    fn others(&self, remote_id: &str) -> Option<impl Iterator<Item = (&KnownMailbox, u32)>> {
        let (path, uidvalidity, uid) = parse_remote_id(remote_id)?;
        let mailbox = (self.mailboxes.iter())
            .find(|m| m.path == path && m.uidvalidity == uidvalidity)
            .filter(|m| m.uids.contains(uid))?;
        let folder = mailbox.id;
        let own = Loc { folder, uid };
        let first = self.copies.partition_point(|(named, _)| *named < own);
        let copies = self.copies[first..].iter();
        let copies = copies.take_while(move |(named, _)| *named == own);
        Some(copies.filter_map(|(_, copy)| {
            let mailbox = self.mailboxes.iter().find(|m| m.id == copy.folder)?;
            Some((mailbox, copy.uid))
        }))
    }
}

/// The copies of the Messages, and the marks that wait to know them.
#[derive(Default)]
pub(crate) struct CopyMarks {
    /// The newest state, read only when a mark needs it.
    unread: Option<SyncCursor>,
    known: Option<KnownCopies>,
    waiting: HashMap<String, FlagChanges>,
}

impl CopyMarks {
    pub(crate) fn learn(&mut self, cursor: &SyncCursor) {
        self.unread = Some(cursor.clone());
    }

    fn read(&mut self) {
        if let Some(state) = self.unread.take().as_ref().and_then(State::decode) {
            self.known = Some(KnownCopies::new(&state));
        }
    }

    /// The other copies of a Message for its mark, or none when the mark waits.
    fn others(
        &mut self,
        remote_id: &str,
        change: FlagChanges,
    ) -> impl Iterator<Item = (&KnownMailbox, u32)> {
        let copies = (self.known.as_ref()).and_then(|known| known.others(remote_id));
        // A mark that waits already must not come after this one.
        if copies.is_none() || self.waiting.contains_key(remote_id) {
            let waiting = self.waiting.entry(remote_id.to_owned()).or_default();
            waiting.seen = change.seen.or(waiting.seen);
            waiting.starred = change.starred.or(waiting.starred);
            waiting.answered = change.answered.or(waiting.answered);
            return None.into_iter().flatten();
        }
        copies.into_iter().flatten()
    }

    /// After a sync: the marks that waited for its state. After a `complete` sync, a Message
    /// that the state does not have is gone.
    pub(crate) async fn send_waiting(
        &mut self,
        session: &mut Session,
        complete: bool,
    ) -> Result<()> {
        if self.waiting.is_empty() {
            return Ok(());
        }
        self.read();
        let mut changes: Vec<(FlagChanges, Places)> = Vec::new();
        let mut sent = Vec::new();
        for (remote_id, change) in &self.waiting {
            let Some(copies) = (self.known.as_ref()).and_then(|known| known.others(remote_id))
            else {
                continue;
            };
            let places = entry(&mut changes, *change);
            for (mailbox, uid) in copies {
                places.add(&mailbox.path, mailbox.uidvalidity, uid, sent.len());
            }
            sent.push(remote_id.clone());
        }
        let mut results = vec![None; sent.len()];
        for (change, places) in changes {
            mark_copies(session, places, &Stores::new(change), &mut results).await?;
        }
        for remote_id in sent {
            self.waiting.remove(&remote_id);
        }
        if complete {
            self.waiting.clear();
        }
        Ok(())
    }
}

/// The value of `key`, in the order of the first use.
fn entry<K: PartialEq, V: Default>(list: &mut Vec<(K, V)>, key: K) -> &mut V {
    let at = list.iter().position(|(k, _)| *k == key);
    let at = at.unwrap_or_else(|| {
        list.push((key, V::default()));
        list.len() - 1
    });
    &mut list[at].1
}

/// Messages by mailbox and UIDVALIDITY.
#[derive(Default)]
struct Places(HashMap<String, Vec<(u32, Members)>>);

impl Places {
    fn add(&mut self, path: &str, uidvalidity: u32, uid: u32, at: usize) {
        if !self.0.contains_key(path) {
            self.0.insert(path.to_owned(), Vec::new());
        }
        let generations = self.0.get_mut(path).expect("added above");
        entry(generations, uidvalidity).push((uid, at));
    }

    /// In the order of the paths.
    fn into_list(self) -> Vec<(String, u32, Members)> {
        let mut list: Vec<_> = self.0.into_iter().collect();
        list.sort_unstable_by(|(a, _), (b, _)| a.cmp(b));
        let list = list.into_iter().flat_map(|(path, generations)| {
            let place = move |(uidvalidity, members)| (path.clone(), uidvalidity, members);
            generations.into_iter().map(place)
        });
        list.collect()
    }
}

/// The commands of a flag change. Only the flags that changed, so a change made elsewhere stays.
pub(crate) struct Stores(Vec<(&'static str, Vec<&'static str>)>);

impl Stores {
    fn new(changes: FlagChanges) -> Self {
        let flags = [
            (changes.seen, "\\Seen"),
            (changes.starred, "\\Flagged"),
            (changes.answered, "\\Answered"),
        ];
        let stores = [("+FLAGS.SILENT", true), ("-FLAGS.SILENT", false)].map(|(verb, on)| {
            let flags = flags.iter().filter(|(change, _)| *change == Some(on));
            (verb, flags.map(|(_, flag)| *flag).collect::<Vec<_>>())
        });
        Self(stores.into_iter().filter(|(_, f)| !f.is_empty()).collect())
    }

    /// Changes the `members` of the open `mailbox` and puts one result for each in `results`. A
    /// UID that is gone is no error. An error that is not about this mailbox ends it: the
    /// members that are left have no result.
    pub(crate) async fn send(
        &self,
        session: &mut Session,
        mailbox: Mailbox,
        members: &mut Members,
        results: &mut [Option<Result<Applied>>],
    ) -> Result<()> {
        members.sort_unstable();
        let uids: Vec<u32> = members.iter().map(|(uid, _)| *uid).collect();
        let mut members = members.iter().map(|(_, at)| *at);
        // The session, and the error that is not about this mailbox.
        let shared = Mutex::new((session, None));
        for part in chunks(&uids) {
            let send = async |uids: &[u32]| {
                let (session, stop) = &mut *shared.lock().await;
                let set: UidSet = uids.iter().copied().collect();
                for (verb, flags) in &self.0 {
                    let Err(error) = session.uid_store(&set, verb, flags).await else {
                        continue;
                    };
                    return Err(match session.refused(error).await {
                        Ok(refusal) => refusal,
                        Err(error) => {
                            // Not `Rejected`: the message is not what the server refuses.
                            let error = match error {
                                Error::Rejected(message) => Error::Server {
                                    message,
                                    retry_after: None,
                                },
                                error => error,
                            };
                            *stop = Some(error.clone());
                            error
                        }
                    });
                }
                Ok(vec![Applied::Unchanged; uids.len()])
            };
            let answers = if mailbox.read_only {
                // It refuses each message.
                match send(part).await {
                    Ok(applied) => applied.into_iter().map(Ok).collect(),
                    Err(error) => vec![Err(error); part.len()],
                }
            } else {
                split(part, send).await
            };
            for (answer, at) in answers.into_iter().zip(members.by_ref()) {
                results[at] = Some(answer);
            }
            if let Some(stop) = shared.lock().await.1.take() {
                return Err(stop);
            }
        }
        Ok(())
    }
}

/// Sets the flags of many Messages: one result for each mark, in the same order. After an error
/// of the account or of the connection, a Message without a mark, or with a copy that has none,
/// gets this error: the queue sends it again.
pub(crate) async fn mark(
    session: &mut Session,
    copies: &mut CopyMarks,
    marks: &[(&str, FlagChanges)],
) -> Vec<Result<Applied>> {
    if !session.gmail() {
        copies.read();
    }
    let mut changes: Vec<(FlagChanges, Vec<usize>)> = Vec::new();
    for (at, (_, change)) in marks.iter().enumerate() {
        entry(&mut changes, *change).push(at);
    }
    let mut results = vec![None; marks.len()];
    let mut stop = None;
    for (change, members) in changes {
        if let Err(e) = mark_equal(session, copies, marks, change, &members, &mut results).await {
            stop = Some(e);
            break;
        }
    }
    results
        .into_iter()
        .map(|result| result.or_else(|| stop.clone().map(Err)))
        .map(|result| result.expect("only a stop leaves a mark out"))
        .collect()
}

/// [`mark`] for one change. `members` are places in `marks`.
async fn mark_equal(
    session: &mut Session,
    copies: &mut CopyMarks,
    marks: &[(&str, FlagChanges)],
    change: FlagChanges,
    members: &[usize],
    results: &mut [Option<Result<Applied>>],
) -> Result<()> {
    if change == FlagChanges::default() {
        for &at in members {
            results[at] = Some(Ok(Applied::Unchanged));
        }
        return Ok(());
    }
    let stores = Stores::new(change);
    let (mut labeled, mut places) = (Vec::new(), Places::default());
    for &at in members {
        let remote_id = marks[at].0;
        if session.gmail()
            && let Some(id) = gmail::id(remote_id)
        {
            labeled.push((id, at));
        } else if let Some((path, uidvalidity, uid)) = parse_remote_id(remote_id) {
            places.add(path, uidvalidity, uid, at);
        } else {
            results[at] = Some(Err(not_found()));
        }
    }
    if !labeled.is_empty() {
        gmail::mark(session, labeled, &stores, results).await?;
    }
    let named = mark_named(session, places, &stores, results).await;
    if session.gmail() {
        // One copy has the flags for all labels.
        return named;
    }

    let mut places = Places::default();
    for &at in members {
        if results[at] == Some(Ok(Applied::Unchanged)) {
            for (mailbox, uid) in copies.others(marks[at].0, change) {
                places.add(&mailbox.path, mailbox.uidvalidity, uid, at);
            }
        }
    }
    match named {
        Ok(()) => mark_copies(session, places, &stores, results).await,
        Err(stop) => {
            for (.., members) in places.into_list() {
                fail(&members, &stop, results);
            }
            Err(stop)
        }
    }
}

/// Marks the copies that the ids name.
async fn mark_named(
    session: &mut Session,
    places: Places,
    stores: &Stores,
    results: &mut [Option<Result<Applied>>],
) -> Result<()> {
    for (path, uidvalidity, mut members) in places.into_list() {
        match open_mailbox(session, &path, uidvalidity, true).await {
            Ok(mailbox) => {
                stores.send(session, mailbox, &mut members, results).await?;
            }
            // Only this mailbox is gone, closed or busy.
            Err(
                error @ (Error::NotFound(_)
                | Error::Rejected(_)
                | Error::Server {
                    retry_after: None, ..
                }),
            ) if session.usable() => fail(&members, &error, results),
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// Marks the person's own mailboxes of `places`. A mailbox that is gone, that does not open or
/// that refuses changes no result: the copy that the id names has the mark. After any other
/// error, each Message that can have a copy without the mark gets it as its result.
async fn mark_copies(
    session: &mut Session,
    places: Places,
    stores: &Stores,
    results: &mut [Option<Result<Applied>>],
) -> Result<()> {
    let mut places = places.into_list();
    if places.is_empty() {
        return Ok(());
    }
    let marked = async {
        let folders = match session.list().await {
            Ok(folders) => folders,
            Err(e) => {
                session.refused(e).await?;
                return Ok(());
            }
        };
        let namespaces = session.namespaces().await?;
        let own = |path: &str| {
            let folder = folders.iter().find(|f| f.remote_id == path);
            folder.is_some_and(|f| namespaces.own(f))
        };
        places.retain(|(path, ..)| own(path));
        while let Some((path, uidvalidity, members)) = places.last_mut() {
            if let Some(mailbox) = session.try_select(path).await?
                && mailbox.uidvalidity == *uidvalidity
            {
                let mut answers = vec![None; results.len()];
                stores.send(session, mailbox, members, &mut answers).await?;
            }
            places.pop();
        }
        Ok(())
    }
    .await;
    if let Err(stop) = &marked {
        for (.., members) in &places {
            fail(members, stop, results);
        }
    }
    marked
}

fn fail(members: &Members, error: &Error, results: &mut [Option<Result<Applied>>]) {
    for (_, at) in members {
        results[*at] = Some(Err(error.clone()));
    }
}
