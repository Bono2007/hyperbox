//! The sync side of an Account's loop: `folders`, then `sync` page by page into the store.

use std::collections::{HashMap, HashSet};

use hyperbox_core::contract::model::{
    AccountId, Flags, FolderId, FolderRole, MailBackend, MessageBody, MessageId, MessageMeta,
    Timestamp,
};
use hyperbox_core::contract::source::{Action, Change, SyncCursor};
use hyperbox_core::contract::store::Store;
use hyperbox_core::contract::{Error, Result};

use crate::account::{Batch, Worker};
use crate::{Event, OutboxId, SyncedCopy};

use crate::codes;
use crate::db::State;
use crate::delta;
use crate::departed;
use crate::jobs::Marker;
use crate::leftovers;
use crate::outcomes::Landed;
use crate::queue::Older;

/// Changes asked for per `MailSource::sync` call.
const PAGE: usize = 50;
/// Messages asked for per `MailSource::older` call: 50 more for a list at its end (as Geary).
const OLDER_PAGE: usize = 50;
const DAY: i64 = 24 * 60 * 60;
/// Messages deleted per store call at the end of a full sync.
pub(crate) const SWEEP_CHUNK: usize = 500;

impl hyperbox_core::contract::source::StoredMessages for Worker {
    fn existing<'a>(
        &'a self,
        ids: &'a [String],
    ) -> hyperbox_core::contract::BoxFuture<'a, Result<HashSet<String>>> {
        Box::pin(async move {
            if ids.is_empty() {
                return Ok(HashSet::new());
            }
            let ids = ids.to_vec();
            let account = self.account;
            self.db
                .call(move |s| {
                    Ok(s.store
                        .existing_remote_ids(account, &ids)?
                        .into_iter()
                        .collect())
                })
                .await
        })
    }
}

impl Worker {
    /// Syncs until the server has no more changes.
    ///
    /// A full sync starts from `None` (a first sync, or after `CursorExpired`) and goes on only
    /// from its own cursor in the queue file, also after a restart, never from the Account's
    /// older cursor. It counts its progress and, when it reaches its end, removes the stored
    /// Messages it did not see.
    ///
    /// Between two pages, one slice of the due jobs goes first
    /// (`Worker::slice`); the rest waits for the next pages and the round after them. Its errors
    /// do not stop the sync: the first one is returned after it.
    ///
    /// At the end of the run, first the holds made before the run are decided (`decide`), then
    /// a full sync sweeps: the sweep never runs between a hold and its decision.
    ///
    /// The Messages to ask for (`recheck`) go first when no answer means a full sync, else last:
    /// the pages answer for most of them.
    pub(crate) async fn sync(&self) -> Result<()> {
        let account = self.account;
        let setup = self.signals.page_gate.lock().await;
        if self
            .db
            .call(move |s| s.queue.needs_reconciliation(account))
            .await?
        {
            // No page has named a closed Folder yet.
            self.recheck(&[]).await?;
        }
        let (stored, resumed, markers, known) = self
            .db
            .call(move |s| {
                s.queue.start_reconciliation(account)?;
                // The holds made before this run: it saw the server after their moves.
                let markers = s.queue.markers(account)?;
                // Only to tell new Messages from known ones, and only when a hold waits.
                let known: HashSet<String> = if markers.is_empty() {
                    HashSet::new()
                } else {
                    s.store.remote_ids(account)?.into_iter().collect()
                };
                Ok((
                    s.store.cursor(account)?,
                    s.queue.full_sync(account)?,
                    markers,
                    known,
                ))
            })
            .await?;
        let collect = !markers.is_empty();
        let mut found: Vec<Found> = Vec::new();
        let mut full = match (resumed, stored) {
            (Some(_), _) => true,
            (None, Some(_)) => false,
            (None, None) => {
                self.db
                    .call(move |s| s.queue.begin_full_sync(account))
                    .await?;
                true
            }
        };
        self.set_phase(Some(crate::SyncPhase::Folders));
        let mut folders = self.refresh_folders().await?;
        drop(setup);
        self.set_phase(Some(if full {
            crate::SyncPhase::Headers
        } else {
            crate::SyncPhase::Changes
        }));
        // For the progress only: a failure leaves it out.
        let total = if full {
            self.source.sync_total().await.unwrap_or_else(|e| {
                log::info!("account {}: no sync total: {e}", account.0);
                None
            })
        } else {
            None
        };
        let mut restarted = false;
        let mut deferred = None;
        loop {
            let guard = self.signals.page_gate.lock().await;
            // A foreground IMAP page may have learned new UID aliases between background pages.
            let cursor = self.db.call(move |s| current_cursor(s, account)).await?;
            // An explicit open can interrupt a slow read. The checkpoint has not advanced.
            let page = tokio::select! {
                biased;
                () = self.signals.foreground_waiting.notified() => continue,
                page = self.source.sync(cursor.as_ref(), PAGE) => page,
            };
            let page = match page {
                // At most once per call, so a server that keeps refusing cannot loop.
                Err(Error::CursorExpired(reason)) if cursor.is_some() && !restarted => {
                    log::info!("account {}: full sync: {reason}", account.0);
                    self.db
                        .call(move |s| s.queue.begin_full_sync(account))
                        .await?;
                    (full, restarted) = (true, true);
                    self.set_phase(Some(crate::SyncPhase::Headers));
                    continue;
                }
                page => {
                    (self.sync_works).store(page.is_ok(), std::sync::atomic::Ordering::SeqCst);
                    page?
                }
            };
            // A partial page must advance its checkpoint. Retain the last durable page
            // and retry with backoff instead of spinning or sweeping an incomplete scan.
            if page.more && cursor.as_ref() == Some(&page.cursor) {
                return Err(Error::Server {
                    message: "The server repeated a sync page. Retrying shortly.".into(),
                    retry_after: None,
                });
            }
            if names_unknown_folders(&page.changes, &folders) {
                folders = self.refresh_folders().await?;
            }
            let unopened = folder_ids(&page.unopened, &folders);
            let map = folders.clone();
            let read = if full { Read::History } else { Read::Changes };
            let now = self.clock.mail_now_ms();
            let mut steps = tokio::task::spawn_blocking(move || {
                parse_page(account, page.changes, &map, read, now)
            })
            .await
            .map_err(|e| Error::Storage(format!("a parse task stopped: {e}")))?;
            steps.unopened = unopened.clone();
            let next = page.cursor.clone();
            let mut saved = self
                .db
                .call(move |s| save(s, account, steps, Some(&next), full, collect))
                .await?;
            found.extend(
                std::mem::take(&mut saved.found)
                    .into_iter()
                    .filter(|f| !known.contains(&f.remote_id)),
            );
            if saved.changed {
                self.emit(Event::ThreadsChanged { account });
            }
            if saved.calendar {
                self.signals.calendar_kick.notify_one();
            }
            report_arrivals(&self.events, account, saved.arrivals);
            self.report_copies(saved.copies);
            if let Some(messages) = saved.progress {
                self.emit(Event::SyncProgress {
                    account,
                    messages,
                    total,
                });
            }
            if !page.more {
                let count = unopened.len();
                if (self.unopened).swap(count, std::sync::atomic::Ordering::SeqCst) != count {
                    log::info!("account {}: folders that did not open: {count}", account.0);
                }
                self.decide(markers, found, &unopened).await?;
                if full {
                    self.sweep(&unopened).await?;
                }
                // The store has what the pages said, so an error only waits for the next sync.
                if let Err(e) = self.recheck(&unopened).await {
                    log::warn!("account {}: the state of changed messages: {e}", account.0);
                }
                if let Err(e) = self.leftovers(&unopened).await {
                    log::warn!("account {}: old mail in Trash and Spam: {e}", account.0);
                }
                if let Err(e) = self.remove_departed(&unopened).await {
                    log::warn!("account {}: mail of folders that are gone: {e}", account.0);
                }
                return deferred.map_or(Ok(()), Err);
            }
            drop(guard);
            let due = self
                .next_local_work()
                .await?
                .is_some_and(|ms| ms <= self.clock.now_ms());
            if (self.signals.take_kick() || due)
                && let Err(e) = self.slice(&mut Batch::default()).await
            {
                log::warn!("account {}: actions: {e}", account.0);
                deferred.get_or_insert(e);
            }
        }
    }

    /// Asks the server for the Messages whose state a finished job left open
    /// (`Queue::settle_action`), and saves it. The server cannot tell about the `unopened`
    /// Folders, so a Message stays in them.
    async fn recheck(&self, unopened: &[FolderId]) -> Result<()> {
        let account = self.account;
        let rechecks = self.db.call(move |s| s.queue.rechecks(account)).await?;
        for ids in rechecks.chunks(PAGE) {
            let changes = self.source.recheck_actions(ids).await?;
            if changes.is_empty() {
                continue;
            }
            let map = self.folders_for(&changes).await?;
            let now = self.clock.mail_now_ms();
            let mut steps = parse_page(account, changes, &map, Read::History, now);
            steps.unopened = unopened.to_vec();
            let saved = self
                .db
                .call(move |s| save(s, account, steps, None, false, false))
                .await?;
            if saved.changed {
                self.emit(Event::ThreadsChanged { account });
            }
            self.report_copies(saved.copies);
        }
        Ok(())
    }

    /// Removes the mail that an older Hyperbox left in Trash and Spam (`crate::leftovers`). The
    /// Account is done when the server answered for all of it.
    async fn leftovers(&self, unopened: &[FolderId]) -> Result<()> {
        let account = self.account;
        let unopened = unopened.to_vec();
        let folders = self
            .db
            .call(move |s| leftovers::unchecked(s, account, &unopened))
            .await?;
        let Some(folders) = folders else {
            return Ok(());
        };
        let mut failed = None;
        for folder in folders {
            let ids = self
                .db
                .call(move |s| s.store.folder_head(account, &folder, u32::MAX))
                .await?;
            // In chunks, so app reads do not wait for one long store call.
            for ids in ids.chunks(SWEEP_CHUNK) {
                let ids = ids.to_vec();
                let ids = self
                    .db
                    .call(move |s| leftovers::asked(s, account, ids))
                    .await?;
                if ids.is_empty() {
                    continue;
                }
                let changes = match self.source.recheck_members(&ids).await {
                    Ok(changes) => changes,
                    // The other Folder can still answer.
                    Err(e) => {
                        failed.get_or_insert(e);
                        break;
                    }
                };
                let now = self.clock.mail_now_ms();
                let saved = self
                    .db
                    .call(move |s| {
                        let gone = leftovers::gone(s, account, changes)?;
                        let page = parse_page(account, gone, &HashMap::new(), Read::History, now);
                        save(s, account, page, None, false, false)
                    })
                    .await?;
                if saved.changed {
                    self.emit(Event::ThreadsChanged { account });
                }
            }
        }
        match failed {
            Some(e) => Err(e),
            None => {
                self.db
                    .call(move |s| s.queue.set_leftovers_checked(account))
                    .await
            }
        }
    }

    /// The end of a full sync: removes the stored Messages it did not see (a changed IMAP
    /// UIDVALIDITY renames every Message), except Messages with jobs not done yet and mail in
    /// the `unopened` Folders. In chunks, so app reads do not wait for one long store call.
    ///
    /// A full sync of a window of days (contract v8) did not list older mail, so only Messages
    /// dated a day inside the window can go: a Date header can be up to a day after the
    /// server's time (`hyperbox-mime`), and older mail from `older` pages stays.
    async fn sweep(&self, unopened: &[FolderId]) -> Result<()> {
        let account = self.account;
        let since = self
            .source
            .sync_window()
            .map(|days| self.clock.now_ms() / 1000 - i64::from(days) * DAY + DAY);
        let unseen = self
            .db
            .call(move |s| {
                let seen = s.queue.seen(account)?;
                let mut ids = match since {
                    Some(since) => s.store.remote_ids_since(account, since)?,
                    None => s.store.remote_ids(account)?,
                };
                ids.retain(|id| !seen.contains(id));
                Ok(ids)
            })
            .await?;
        let mut removed = false;
        for chunk in unseen.chunks(SWEEP_CHUNK) {
            let (chunk, unopened) = (chunk.to_vec(), unopened.to_vec());
            removed |= self
                .db
                .call(move |s| sweep_chunk(s, account, &chunk, &unopened))
                .await?;
        }
        self.db
            .call(move |s| s.queue.end_full_sync(account))
            .await?;
        if removed {
            self.emit(Event::ThreadsChanged { account });
        }
        Ok(())
    }

    /// Decides the holds made before this run. A held Message's jobs go on with the one
    /// Message that is new in this run, has its Message-ID and is in the move's destination
    /// Folder; their changes are put on that Message in the store too. With none or several,
    /// the jobs are dropped and reported. A hold waits while its destination does not open.
    ///
    /// A permanent delete goes on in the same way with the one Message that the pages kept out
    /// of the store for it. With none, the server has no such Message any more: that is what the
    /// person asked for, so nothing is reported.
    async fn decide(
        &self,
        markers: Vec<Marker>,
        found: Vec<Found>,
        unopened: &[FolderId],
    ) -> Result<()> {
        if markers.is_empty() {
            return Ok(());
        }
        let account = self.account;
        let unopened = unopened.to_vec();
        let (released, dropped) = self
            .db
            .call(move |s| {
                let places = delta::Places::new(&s.store.folders(account)?);
                let alike = s.queue.alike(account, &markers)?;
                let (mut released, mut dropped) = (false, 0);
                for marker in &markers {
                    let place = s.queue.place_of_delete(account, &marker.remote_id)?;
                    let looked_in = place.as_ref().or(marker.folder.as_ref());
                    let destination = looked_in.and_then(|f| places.ids.get(f));
                    if destination.is_some_and(|d| unopened.contains(d)) {
                        continue;
                    }
                    if let Some(place) = &place {
                        let found = match &marker.header {
                            Some(header) if destination.is_some() => {
                                Some(s.queue.candidates(&alike, header, place)?)
                            }
                            _ => None,
                        };
                        if let Some([one]) = found.as_deref()
                            && !s.queue.has_rival(&alike, marker)?
                        {
                            s.queue.release(account, marker, one)?;
                            released = true;
                            continue;
                        }
                        let jobs = s.queue.drop_held(account, marker)?;
                        let gone = found.is_some_and(|found| found.is_empty());
                        let after = jobs.iter().rev();
                        dropped += after
                            .take_while(|job| !(gone && matches!(job, Action::Delete { .. })))
                            .count();
                        continue;
                    }
                    let matches: Vec<&Found> = found
                        .iter()
                        .filter(|f| {
                            marker.header.as_ref() == Some(&f.header)
                                && destination.is_some_and(|d| f.folders.contains(d))
                        })
                        .collect();
                    let [one] = matches[..] else {
                        dropped += s.queue.drop_held(account, marker)?.len();
                        continue;
                    };
                    let jobs = s.queue.release(account, marker, &one.remote_id)?;
                    released |= !jobs.is_empty();
                    s.queue.observe_flags(account, &one.remote_id, one.flags)?;
                    s.queue
                        .observe_folders(account, &one.remote_id, &one.folders)?;
                    let flags = delta::flags_after(one.flags, &jobs);
                    let on = delta::folders_after(one.folders.clone(), &jobs, &places);
                    for done in [
                        s.store.set_flags(account, &one.remote_id, flags),
                        s.store.set_message_folders(account, &one.remote_id, &on),
                    ] {
                        match done {
                            Ok(()) | Err(Error::NotFound(_)) => {}
                            Err(e) => return Err(e),
                        }
                    }
                }
                Ok((released, dropped))
            })
            .await?;
        if released {
            self.emit(Event::ThreadsChanged { account });
            self.signals.kick();
        }
        if dropped > 0 {
            log::warn!(
                "account {}: {dropped} actions for a moved message were not sent",
                account.0
            );
            self.emit(Event::ActionFailed {
                account,
                error: Error::Rejected(
                    "Hyperbox could not apply your changes to a message that the server moved. \
                     The message shows the server's state again after the next sync."
                        .into(),
                ),
            });
        }
        Ok(())
    }

    /// Loads one page of older mail when the app asked for it (contract v8). It waits while a
    /// full sync runs (the list is not complete yet). A failure that a retry can fix asks again
    /// at the next round; the app hears of every page and every other failure.
    pub(crate) async fn older_work(&self) {
        if !self.signals.take_older() {
            return;
        }
        let account = self.account;
        let outcome = match self.older_page().await {
            Ok(None) => {
                self.signals
                    .older
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                return;
            }
            Ok(Some(more)) => Ok(more),
            Err(e) if e.is_transient() || matches!(e, Error::Auth(_)) => {
                log::info!("account {}: older mail waits: {e}", account.0);
                self.signals
                    .older
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                Err(e)
            }
            Err(e) => {
                log::warn!("account {}: older mail: {e}", account.0);
                Err(e)
            }
        };
        self.emit(Event::Older { account, outcome });
    }

    /// One foreground window. Save headers before publishing the new IMAP identity map.
    pub(crate) async fn foreground_page(
        &self,
        folder: &str,
        from: Option<&SyncCursor>,
    ) -> Result<Option<SyncCursor>> {
        let mut selection = self.signals.folder_changes();
        let opening = selection.borrow_and_update().clone();
        if opening.as_ref().is_none_or(|(name, _)| name != folder) {
            return Ok(None);
        }
        let acquire = self.signals.page_gate.clone().lock_owned();
        tokio::pin!(acquire);
        // Join the fair lock queue before asking the background read to yield.
        let guard = tokio::select! {
            biased;
            guard = &mut acquire => guard,
            () = std::future::ready(()) => {
                self.signals.foreground_waiting.notify_one();
                tokio::select! {
                    _ = selection.changed() => return Ok(None),
                    guard = acquire => guard,
                }
            }
        };
        let account = self.account;
        match self.state() {
            Some(crate::AccountState::Offline(e) | crate::AccountState::Failed(e)) => {
                return Err(e);
            }
            Some(crate::AccountState::SignInNeeded) => {
                return Err(Error::Auth("Sign in to refresh this folder.".into()));
            }
            Some(crate::AccountState::Blocked { reason, help }) => {
                return Err(Error::Blocked { reason, help });
            }
            _ => {}
        }
        let current = self.db.call(move |s| current_cursor(s, account)).await?;
        let request = |from| {
            self.source
                .folder_page_cached(folder, from, OLDER_PAGE, current.as_ref(), self)
        };
        let read = async {
            match request(from).await {
                Err(Error::CursorExpired(_)) if from.is_some() => request(None).await,
                result => result,
            }
        };
        let (mut page, replacement) = tokio::select! {
            biased;
            _ = selection.changed() => return Ok(None),
            result = read => result?,
        };
        if replacement.is_none()
            && !page
                .changes
                .iter()
                .all(|c| matches!(c, Change::Summary(_) | Change::New(_)))
        {
            return Err(Error::Invalid(
                "A folder page contained a change outside its window.".into(),
            ));
        }
        if from.is_none() && replacement.is_none() {
            let id = folder.to_owned();
            let limit = if page.more {
                page.changes.len().clamp(1, OLDER_PAGE)
            } else {
                OLDER_PAGE
            };
            let cached = self
                .db
                .call(move |s| s.store.folder_head(account, &id, limit as u32))
                .await?;
            let present: HashSet<_> = page
                .changes
                .iter()
                .filter_map(|change| match change {
                    Change::New(m) => Some(m.remote_id.as_str()),
                    Change::Summary(m) => Some(m.remote_id.as_str()),
                    _ => None,
                })
                .collect();
            let absent: Vec<_> = cached
                .into_iter()
                .filter(|id| !present.contains(id.as_str()))
                .collect();
            if !absent.is_empty() {
                let confirmed = tokio::select! {
                    biased;
                    _ = selection.changed() => return Ok(None),
                    result = self.source.recheck_members(&absent) => result?,
                };
                page.changes.extend(confirmed);
            }
        }
        let folders = self.folders_for(&page.changes).await?;
        let unopened = folder_ids(&page.unopened, &folders);
        let read = if from.is_none() {
            Read::Head
        } else {
            Read::History
        };
        let now = self.clock.mail_now_ms();
        let mut steps = tokio::task::spawn_blocking(move || {
            parse_page(account, page.changes, &folders, read, now)
        })
        .await
        .map_err(|e| Error::Storage(format!("a parse task stopped: {e}")))?;
        steps.unopened = unopened;
        let check_history = from.is_none() && replacement.is_none() && current.is_some();
        let events = self.events.clone();
        let (changed, copies) = self
            .db
            .call(move |s| {
                // A folder switch may cancel the IDLE observer while this blocking write runs.
                // Keep the gate until both the messages and their identity map are durable.
                let _guard = guard;
                let saved = save_folder(s, account, steps, current.is_none(), replacement)?;
                report_arrivals(&events, account, saved.arrivals);
                Ok((saved.changed, saved.copies))
            })
            .await?;
        if changed {
            self.emit(Event::ThreadsChanged { account });
        }
        self.report_copies(copies);
        // Gmail membership removals arrive through history. Catch them on warm opens as well.
        if check_history && self.state() == Some(crate::AccountState::Idle) {
            self.signals.wake.notify_one();
        }
        let active = selection.borrow();
        if from.is_none() && *active == opening {
            let opened = opening;
            self.signals.ready_folder.send_if_modified(|ready| {
                if *ready == opened {
                    return false;
                }
                *ready = opened;
                true
            });
        }
        Ok(page.more.then_some(page.cursor))
    }

    /// One page of older mail into the store. `None` while a full sync runs; else whether more
    /// older mail is on the server.
    async fn older_page(&self) -> Result<Option<bool>> {
        let _guard = self.signals.page_gate.lock().await;
        let account = self.account;
        let (syncing, from) = self
            .db
            .call(move |s| {
                let syncing =
                    s.queue.full_sync(account)?.is_some() || s.store.cursor(account)?.is_none();
                Ok((syncing, s.queue.older(account)?))
            })
            .await?;
        let from = match from {
            _ if syncing => return Ok(None),
            Older::Done => return Ok(Some(false)),
            Older::From(from) => from,
        };
        let page = match self.source.older(from.as_ref(), OLDER_PAGE).await {
            Err(Error::CursorExpired(reason)) if from.is_some() => {
                log::info!("account {}: older mail from the start: {reason}", account.0);
                self.source.older(None, OLDER_PAGE).await?
            }
            page => page?,
        };
        let folders = self.folders_for(&page.changes).await?;
        let now = self.clock.mail_now_ms();
        let steps = tokio::task::spawn_blocking(move || {
            parse_page(account, page.changes, &folders, Read::History, now)
        })
        .await
        .map_err(|e| Error::Storage(format!("a parse task stopped: {e}")))?;
        let (cursor, more) = (page.cursor, page.more);
        let saved = self
            .db
            .call(move |s| {
                let saved = save(s, account, steps, None, false, false)?;
                s.queue.set_older(account, &cursor, !more)?;
                Ok(saved)
            })
            .await?;
        if saved.changed {
            self.emit(Event::ThreadsChanged { account });
        }
        self.report_copies(saved.copies);
        Ok(Some(more))
    }

    /// The Folders from the store, or from the server when `changes` name one the store does
    /// not have; remote id → local id.
    async fn folders_for(&self, changes: &[Change]) -> Result<HashMap<String, FolderId>> {
        let account = self.account;
        let stored: HashMap<String, FolderId> = self
            .db
            .call(move |s| s.store.folders(account))
            .await?
            .into_iter()
            .map(|f| (f.remote_id, f.id))
            .collect();
        if names_unknown_folders(changes, &stored) {
            return self.refresh_folders().await;
        }
        Ok(stored)
    }

    pub(crate) async fn search_page(
        &self,
        query: &hyperbox_core::contract::query::Query,
        limit: usize,
    ) -> Result<(Vec<hyperbox_core::contract::model::ThreadId>, bool)> {
        let account = self.account;
        // Join the foreground queue before asking a background network read to yield.
        let acquire = self.signals.page_gate.clone().lock_owned();
        tokio::pin!(acquire);
        let guard = tokio::select! {
            biased;
            guard = &mut acquire => guard,
            () = std::future::ready(()) => {
                self.signals.foreground_waiting.notify_one();
                acquire.await
            }
        };
        // Check after acquiring the gate. Two readers opening the same search share
        // the first successful download, even when both saw a miss before queuing.
        let key = query.clone();
        let (cached, folders) = self
            .db
            .call(move |s| {
                Ok((
                    s.store.cached_search(account, &key)?,
                    s.store.folders(account)?,
                ))
            })
            .await?;
        let Some(asked) = crate::search::by_folder_path(query, &folders) else {
            return Ok((Vec::new(), false));
        };
        if let Some(page) = &cached
            && crate::search::fresh(page, &self.clock)
            && (page.limit >= limit || !page.more)
        {
            let more = page.more || page.remote_ids.len() > limit;
            let ids = page
                .remote_ids
                .iter()
                .take(limit)
                .cloned()
                .collect::<Vec<_>>();
            let hits = self
                .db
                .call(move |s| s.store.threads_for_remote(account, &ids))
                .await?;
            return Ok((hits, more));
        }
        match self.state() {
            Some(crate::AccountState::Offline(e) | crate::AccountState::Failed(e)) => {
                return Err(e);
            }
            Some(crate::AccountState::SignInNeeded) => {
                return Err(Error::Auth("Sign in to search this account.".into()));
            }
            Some(crate::AccountState::Blocked { reason, help }) => {
                return Err(Error::Blocked { reason, help });
            }
            _ => {}
        }
        let current = self.db.call(move |s| current_cursor(s, account)).await?;
        let page = self
            .source
            .search(&asked, limit, current.as_ref(), self)
            .await?;
        let parsed = if page.messages.is_empty() {
            ParsedPage::default()
        } else {
            let changes = page
                .messages
                .into_iter()
                .map(Change::Summary)
                .collect::<Vec<_>>();
            let folders = self.folders_for(&changes).await?;
            let now = self.clock.mail_now_ms();
            tokio::task::spawn_blocking(move || {
                parse_page(account, changes, &folders, Read::History, now)
            })
            .await
            .map_err(|e| Error::Storage(format!("a parse task stopped: {e}")))?
        };
        let key = query.clone();
        let more = page.more;
        let result = hyperbox_core::contract::store::CachedSearch {
            remote_ids: page.remote_ids,
            fetched_at: self.clock.now_ms() / 1000,
            limit,
            more,
        };
        let (changed, copies, hits) = self
            .db
            .call(move |s| {
                let _guard = guard;
                let (changed, copies) = if !parsed.steps.is_empty() || page.identity_state.is_some()
                {
                    let saved =
                        save_folder(s, account, parsed, current.is_none(), page.identity_state)?;
                    (saved.changed, saved.copies)
                } else {
                    (false, Vec::new())
                };
                // A foreground search can see mail outside an active backfill's window.
                // Reused hits carry no summary step but still belong to the account.
                if !result.remote_ids.is_empty() && s.queue.full_sync(account)?.is_some() {
                    s.queue
                        .protect_seen(account, result.remote_ids.iter().map(String::as_str))?;
                }
                let hits = s.store.threads_for_remote(account, &result.remote_ids)?;
                s.store.save_search(account, &key, &result)?;
                Ok((changed, copies, hits))
            })
            .await?;
        if changed {
            self.emit(Event::ThreadsChanged { account });
        }
        self.report_copies(copies);
        Ok((hits, more))
    }

    /// The server's Folders into the store; returns remote id → local id.
    async fn refresh_folders(&self) -> Result<HashMap<String, FolderId>> {
        let account = self.account;
        let remote = self.source.folders().await?;
        let (saved, changed) = self
            .db
            .call(move |s| {
                let before = s.store.folders(account)?;
                departed::note(s, account, &before, &remote)?;
                let saved = s.store.set_folders(account, &remote)?;
                let mut by_id = saved.clone();
                by_id.sort_by_key(|f| f.id.0);
                let changed = before != by_id;
                Ok((saved, changed))
            })
            .await?;
        if changed {
            self.emit(Event::ThreadsChanged { account });
        }
        Ok(saved.into_iter().map(|f| (f.remote_id, f.id)).collect())
    }
}

fn report_arrivals(
    events: &tokio::sync::broadcast::Sender<Event>,
    account: AccountId,
    messages: Vec<(MessageId, Option<Timestamp>)>,
) {
    if !messages.is_empty() {
        let _ = events.send(Event::NewMail { account, messages });
    }
}

impl Worker {
    /// After the store call of a page: the server's copies of sent Messages that it saved.
    pub(crate) fn report_copies(&self, copies: Vec<(OutboxId, SyncedCopy)>) {
        for (outbox, copy) in copies {
            self.emit(Event::SentCopy {
                account: self.account,
                outbox,
                message: copy.message,
                thread: copy.thread,
            });
        }
    }
}

fn save_folder(
    s: &mut State,
    account: AccountId,
    mut page: ParsedPage,
    first: bool,
    replacement: Option<SyncCursor>,
) -> Result<Saved> {
    // A foreground open can win the race with the first background sync.
    let mut full = s.queue.full_sync(account)?.is_some();
    if first && !full {
        s.queue.begin_full_sync(account)?;
        full = true;
    }
    if full {
        page.arrivals.clear();
        s.queue.protect_seen(
            account,
            page.steps.iter().filter_map(|step| match step {
                Step::Save(m) => Some(m.0.remote_id.as_str()),
                Step::Skipped(id) | Step::Folders(id, _) | Step::Flags(id, _) => Some(id.as_str()),
                Step::Delete(..) => None,
            }),
        )?;
    }
    let saved = save(s, account, page, None, false, false)?;
    if let Some(cursor) = replacement {
        if full {
            s.queue.add_seen(account, [], &cursor)?;
        }
        s.store.set_cursor(account, &cursor)?;
    }
    Ok(saved)
}

fn current_cursor(s: &State, account: AccountId) -> Result<Option<SyncCursor>> {
    match s.queue.full_sync(account)? {
        Some(cursor) => Ok(cursor),
        None => s.store.cursor(account),
    }
}

/// A server change, parsed and mapped to local Folder ids.
enum Step {
    Save(Box<(MessageMeta, MessageBody)>),
    /// A new Message that cannot be parsed: logged, not saved, but seen by a full sync.
    Skipped(String),
    Flags(String, Flags),
    Folders(String, Vec<FolderId>),
    /// Gone from every Folder that opened. The Folders are the closed ones that still have it.
    Delete(String, Vec<FolderId>),
}

fn names_unknown_folders(changes: &[Change], known: &HashMap<String, FolderId>) -> bool {
    changes.iter().any(|c| match c {
        Change::New(m) => m.folders.iter().any(|f| !known.contains_key(f)),
        Change::Summary(m) => m.folders.iter().any(|f| !known.contains_key(f)),
        Change::Folders { folders, .. } => folders.iter().any(|f| !known.contains_key(f)),
        _ => false,
    })
}

/// The ids of the Folders with these names that the store has.
fn folder_ids(names: &[String], folders: &HashMap<String, FolderId>) -> Vec<FolderId> {
    names
        .iter()
        .filter_map(|name| folders.get(name).copied())
        .collect()
}

#[derive(Clone, Copy)]
enum Read {
    /// Account deltas can contain raw deliveries as well as provider-marked summaries.
    Changes,
    /// Only the provider knows whether an item in the current folder head actually arrived.
    Head,
    History,
}

#[derive(Default)]
struct ParsedPage {
    steps: Vec<Step>,
    arrivals: HashMap<String, Option<Timestamp>>,
    /// The iMIP parts of the new Messages.
    invitations: Vec<crate::invitations::Mail>,
    /// The Folders that did not open: `save` keeps the Messages that the store has there.
    unopened: Vec<FolderId>,
}

/// Parses new Messages. One that cannot be parsed is skipped and logged; the batch goes on.
fn parse_page(
    account: AccountId,
    changes: Vec<Change>,
    folders: &HashMap<String, FolderId>,
    read: Read,
    now_ms: i64,
) -> ParsedPage {
    let ids = |names: &[String]| folder_ids(names, folders);
    let mut arrivals = HashMap::new();
    let mut invitations = Vec::new();
    let steps = changes
        .into_iter()
        .map(|change| match change {
            Change::New(m) => {
                if matches!(read, Read::Changes) {
                    arrivals.insert(m.remote_id.clone(), m.received);
                }
                match hyperbox_mime::parse(&m.raw, account, &m.remote_id, m.received) {
                    Ok((mut meta, body)) => {
                        let id = meta.message_id.as_deref();
                        invitations.extend(crate::invitations::Mail::of(
                            &m.raw,
                            id,
                            &meta.from.email,
                            &m.remote_id,
                        ));
                        meta.flags = m.flags;
                        meta.provider_thread = m.provider_thread;
                        meta.folders = ids(&m.folders);
                        meta.code = codes::code(&meta, &body, now_ms);
                        Step::Save(Box::new((meta, body)))
                    }
                    Err(e) => {
                        log::warn!("account {}: skipped a message: {e}", account.0);
                        Step::Skipped(m.remote_id)
                    }
                }
            }
            // The headers parse like a whole message; the server gives the snippet and size.
            Change::Summary(m) => {
                if m.arrived && !matches!(read, Read::History) {
                    arrivals.insert(m.remote_id.clone(), m.received);
                }
                match hyperbox_mime::parse(&m.headers, account, &m.remote_id, m.received) {
                    Ok((mut meta, _)) => {
                        meta.flags = m.flags;
                        meta.provider_thread = m.provider_thread;
                        meta.folders = ids(&m.folders);
                        meta.snippet = m.snippet;
                        meta.size = m.size;
                        meta.attachments = Vec::new();
                        let body = MessageBody {
                            missing: true,
                            ..MessageBody::default()
                        };
                        Step::Save(Box::new((meta, body)))
                    }
                    Err(e) => {
                        log::warn!("account {}: skipped a message: {e}", account.0);
                        Step::Skipped(m.remote_id)
                    }
                }
            }
            Change::Flags { remote_id, flags } => Step::Flags(remote_id, flags),
            Change::Folders { remote_id, folders } => Step::Folders(remote_id, ids(&folders)),
            Change::Deleted { remote_id } => Step::Delete(remote_id, Vec::new()),
        })
        .collect();
    ParsedPage {
        steps,
        arrivals,
        invitations,
        unopened: Vec::new(),
    }
}

/// A Message with a Message-ID saved by this run: a candidate for a held Message.
struct Found {
    header: String,
    remote_id: String,
    folders: Vec<FolderId>,
    flags: Flags,
}

#[derive(Default)]
struct Saved {
    changed: bool,
    arrivals: Vec<(MessageId, Option<Timestamp>)>,
    /// The Messages saved, when the run looks for held Messages.
    found: Vec<Found>,
    /// Messages saved so far by a full sync.
    progress: Option<u64>,
    /// An invitation queued a change of the account's calendar.
    calendar: bool,
    /// The server's copies of Messages this run sent, by Outbox row (`copies`).
    copies: Vec<(OutboxId, SyncedCopy)>,
}

/// Saves one page in order, new Messages in batches, then the cursor (after its batch:
/// at-least-once, and upserts repeat safely). A page of older mail has no sync cursor.
///
/// A Message with jobs the server has not done yet gets the server's state with those jobs
/// put on top (`delta`), so the sync neither undoes a local change nor loses a server change
/// to something else. With `collect`, it returns the saved Messages for the hold decision.
///
/// A Message that the person deleted for good stays out of the store while its delete waits, and
/// so does one that is perhaps the same Message under a new id (`deletes`).
fn save(
    s: &mut State,
    account: AccountId,
    mut page: ParsedPage,
    cursor: Option<&SyncCursor>,
    full: bool,
    collect: bool,
) -> Result<Saved> {
    // After a move to Graph (`moving.rs`) or a hold, before the jobs and the batch read the ids.
    let rekeyed = {
        let messages: Vec<(&str, &str, &[FolderId])> = page
            .steps
            .iter()
            .filter_map(|step| match step {
                Step::Save(m) => {
                    m.0.message_id
                        .as_deref()
                        .map(|header| (m.0.remote_id.as_str(), header, m.0.folders.as_slice()))
                }
                _ => None,
            })
            .collect();
        rekey_held(s, account, &messages)?;
        crate::moving::rekey_left(s, account, &messages)?
    };
    keep_unopened(s, account, &mut page)?;
    // The queue can hold thousands of changes, so the page reads only those of its Messages.
    let (remotes, headers) = named(&page.steps);
    let pending = s.queue.pending_actions(account, &remotes)?;
    let rechecks = s.queue.rechecks_of(account, &remotes)?;
    let mut observed = Vec::new();
    let folder_list = s.store.folders(account)?;
    let inbox = folder_list
        .iter()
        .find(|f| f.role == Some(FolderRole::Inbox))
        .map(|f| f.id);
    let sent = folder_list
        .iter()
        .find(|f| f.role == Some(FolderRole::Sent))
        .map(|f| f.id);
    let drafts = folder_list
        .iter()
        .find(|f| f.role == Some(FolderRole::Drafts))
        .map(|f| f.id);
    // Only an Account that sent Messages in the last day looks for their copies.
    let sought = s.queue.outcomes.looks_for(account);
    let mut landed: Vec<MessageId> = Vec::new();
    let places = delta::Places::new(&folder_list);
    let on_top =
        |remote_id: &str| -> &[Action] { pending.get(remote_id).map_or(&[], Vec::as_slice) };
    let looked_for: &[&str] = if crate::edits::keeps_copies(s.store.as_ref(), account)? {
        &headers
    } else {
        &[]
    };
    let mut waiting = s.queue.waiting_deletes(account, &remotes, looked_for)?;
    let mut show = false;

    let store = s.store.as_mut();
    let mut saved = Saved {
        changed: rekeyed,
        ..Saved::default()
    };
    let mut seen = Vec::new();
    let mut count = 0;
    let mut batch = Vec::new();
    let mut candidates = page.arrivals;
    if !candidates.is_empty() {
        let ids = candidates.keys().cloned().collect::<Vec<_>>();
        for known in store.existing_remote_ids(account, &ids)? {
            candidates.remove(&known);
        }
    }
    let mut upsert =
        |store: &mut dyn Store, batch: &mut Vec<(MessageMeta, MessageBody)>| -> Result<u64> {
            if batch.is_empty() {
                return Ok(0);
            }
            let ids = store.upsert_messages(batch)?;
            let count = batch.len() as u64;
            for ((meta, _), id) in batch.drain(..).zip(ids) {
                if sought.as_ref().is_some_and(|sought| {
                    sought.wants(meta.message_id.as_deref(), meta.in_reply_to.as_deref())
                }) {
                    landed.push(id);
                }
                if let Some(received) = candidates.remove(&meta.remote_id)
                    && inbox.is_some_and(|folder| meta.folders.contains(&folder))
                    && !meta.flags.seen
                {
                    saved.arrivals.push((id, received));
                }
            }
            Ok(count)
        };
    for step in page.steps {
        let done = match step {
            Step::Save(m) => {
                let (mut meta, body) = *m;
                if rechecks.contains(&meta.remote_id) {
                    observed.push((meta.remote_id.clone(), None));
                }
                let jobs = on_top(&meta.remote_id);
                if !jobs.is_empty() {
                    s.queue
                        .observe_flags(account, &meta.remote_id, meta.flags)?;
                    s.queue
                        .observe_folders(account, &meta.remote_id, &meta.folders)?;
                }
                let deleted = waiting.waits(&meta.remote_id);
                if deleted {
                    waiting.refresh(&s.queue.conn, &meta, &body)?;
                }
                meta.flags = delta::flags_after(meta.flags, jobs);
                meta.folders = delta::folders_after(meta.folders, jobs, &places);
                if full {
                    seen.push((meta.remote_id.clone(), true));
                }
                if deleted {
                    count += upsert(store, &mut batch)?;
                    if store.message_state(account, &meta.remote_id)?.is_none() {
                        continue;
                    }
                    if meta.folders.is_empty() {
                        store.delete_message(account, &meta.remote_id)?;
                        saved.changed = true;
                        continue;
                    }
                }
                let mut place = None;
                if let Some(name) = waiting.place_of(&meta, &places) {
                    place = Some(name.to_owned());
                    count += upsert(store, &mut batch)?;
                    if !waiting.found(&meta.remote_id)
                        && store.message_state(account, &meta.remote_id)?.is_some()
                    {
                        place = None;
                    }
                }
                if place.is_none()
                    && collect
                    && let Some(header) = &meta.message_id
                {
                    saved.found.push(Found {
                        header: header.clone(),
                        remote_id: meta.remote_id.clone(),
                        folders: meta.folders.clone(),
                        flags: meta.flags,
                    });
                }
                let body = crate::sent_bodies::fill(&s.queue.conn, account, sent, &mut meta, body)?;
                crate::sent_bodies::apply_parts(&s.queue.conn, account, sent, &mut meta, &body)?;
                if let Some(place) = place {
                    waiting.keep(&s.queue.conn, &place, &meta, &body)?;
                    continue;
                }
                if waiting.found(&meta.remote_id) {
                    waiting.release(&s.queue.conn, account, &meta.remote_id)?;
                }
                batch.push((meta, body));
                continue;
            }
            Step::Skipped(remote_id) => {
                if full {
                    seen.push((remote_id, false));
                }
                continue;
            }
            Step::Flags(remote_id, flags) if waiting.found(&remote_id) => {
                show |= waiting.change(&s.queue.conn, account, &remote_id, &places, |meta| {
                    meta.flags = flags;
                })?;
                continue;
            }
            Step::Folders(remote_id, folders) | Step::Delete(remote_id, folders)
                if waiting.found(&remote_id) && !folders.is_empty() =>
            {
                show |= waiting.change(&s.queue.conn, account, &remote_id, &places, |meta| {
                    meta.folders = folders;
                })?;
                continue;
            }
            Step::Flags(remote_id, flags) => {
                count += upsert(store, &mut batch)?;
                if !on_top(&remote_id).is_empty() || rechecks.contains(&remote_id) {
                    s.queue.observe_flags(account, &remote_id, flags)?;
                }
                if rechecks.contains(&remote_id) {
                    observed.push((remote_id.clone(), Some("flags")));
                }
                let flags = delta::flags_after(flags, on_top(&remote_id));
                store.set_flags(account, &remote_id, flags)
            }
            Step::Folders(remote_id, folders) => {
                count += upsert(store, &mut batch)?;
                if !on_top(&remote_id).is_empty() || rechecks.contains(&remote_id) {
                    s.queue.observe_folders(account, &remote_id, &folders)?;
                }
                if rechecks.contains(&remote_id) {
                    observed.push((remote_id.clone(), Some("folders")));
                }
                let folders = delta::folders_after(folders, on_top(&remote_id), &places);
                if folders.is_empty() && waiting.waits(&remote_id) {
                    store.delete_message(account, &remote_id)
                } else {
                    store.set_message_folders(account, &remote_id, &folders)
                }
            }
            Step::Delete(remote_id, kept) => {
                count += upsert(store, &mut batch)?;
                if rechecks.contains(&remote_id) {
                    observed.push((remote_id.clone(), None));
                }
                if kept.is_empty() {
                    if waiting.waits(&remote_id) || waiting.found(&remote_id) {
                        waiting.lose(&s.queue.conn, account, &remote_id)?;
                    }
                    store.delete_message(account, &remote_id)
                } else {
                    let jobs = on_top(&remote_id);
                    if !jobs.is_empty() {
                        s.queue.observe_folders(account, &remote_id, &kept)?;
                    }
                    let folders = delta::folders_after(kept, jobs, &places);
                    if folders.is_empty() && waiting.waits(&remote_id) {
                        store.delete_message(account, &remote_id)
                    } else {
                        store.set_message_folders(account, &remote_id, &folders)
                    }
                }
            }
        };
        match done {
            Ok(()) => saved.changed = true,
            // A change for a Message the store does not have.
            Err(Error::NotFound(_)) => {}
            Err(e) => return Err(e),
        }
    }
    count += upsert(store, &mut batch)?;
    s.queue.deletes_pending |= show;
    saved.changed |= count > 0;
    saved.copies = copies(s, account, landed, sent, drafts);
    for (remote, kind) in observed {
        s.queue.observed(account, &remote, kind)?;
    }
    // Before the cursor: a failure here reads the page again.
    if !page.invitations.is_empty() {
        let record = crate::local::account(s.store.as_ref(), account)?;
        let trusted = crate::invitations::trusted_server(&record);
        let now = crate::invitations::wall_ms();
        for mail in &page.invitations {
            saved.calendar |=
                crate::invitations::receive(s, account, &record.address, trusted, mail, now)?;
        }
    }
    let Some(cursor) = cursor else {
        return Ok(saved);
    };
    if full {
        saved.progress = Some(s.queue.add_seen(
            account,
            seen.iter().map(|(id, parsed)| (id.as_str(), *parsed)),
            cursor,
        )?);
    }
    s.store.set_cursor(account, cursor)?;
    Ok(saved)
}

/// The ids of the Messages that `steps` change, and the Message-ID headers of the new ones.
fn named(steps: &[Step]) -> (Vec<&str>, Vec<&str>) {
    let mut headers = Vec::new();
    let remotes = steps
        .iter()
        .map(|step| match step {
            Step::Save(m) => {
                headers.extend(m.0.message_id.as_deref());
                m.0.remote_id.as_str()
            }
            Step::Skipped(id) | Step::Flags(id, _) | Step::Folders(id, _) | Step::Delete(id, _) => {
                id
            }
        })
        .collect();
    (remotes, headers)
}

/// Before a page saves `messages` (their id, Message-ID and Folders), each held Message takes its
/// new id when the page has it: the only Message that the store does not have yet with this
/// Message-ID in the move's destination. The row keeps its [`MessageId`], so an Undo still finds
/// it. The held jobs wait for the end of the run (`Worker::decide`), which sees every page.
fn rekey_held(
    s: &mut State,
    account: AccountId,
    messages: &[(&str, &str, &[FolderId])],
) -> Result<()> {
    let headers: Vec<&str> = messages.iter().map(|m| m.1).collect();
    let markers = s.queue.markers_of(account, &headers)?;
    if markers.is_empty() {
        return Ok(());
    }
    let ids: Vec<String> = messages.iter().map(|m| m.0.to_owned()).collect();
    let stored = s.store.existing_remote_ids(account, &ids)?;
    let folders = s.store.folders(account)?;
    for marker in markers {
        // The row of a Message that the person deleted is its copy in another Folder.
        if s.queue
            .place_of_delete(account, &marker.remote_id)?
            .is_some()
        {
            continue;
        }
        let destination = folders
            .iter()
            .find(|f| marker.folder.as_ref() == Some(&f.remote_id));
        let mut moved = messages.iter().filter(|(id, header, on)| {
            marker.header.as_deref() == Some(header)
                && destination.is_some_and(|f| on.contains(&f.id))
                && !stored.iter().any(|known| known == id)
        });
        let (Some((new, ..)), None) = (moved.next(), moved.next()) else {
            continue;
        };
        match s.store.rename_message(account, &marker.remote_id, new) {
            Ok(()) | Err(Error::NotFound(_)) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Adds to each change the closed Folders that have the Message: an IMAP page cannot tell about
/// them. The other servers name every Folder of a Message, and so does Gmail over IMAP.
///
/// A deleted Message leaves a closed Folder that the page gives to the same email under another
/// id: another copy names the Message now, and the email would be in that Folder two times.
fn keep_unopened(s: &State, account: AccountId, page: &mut ParsedPage) -> Result<()> {
    if page.unopened.is_empty() {
        return Ok(());
    }
    let profile = crate::local::account(s.store.as_ref(), account)?;
    if profile.semantics.no_folder || !matches!(profile.mail.backend, MailBackend::Imap(_)) {
        return Ok(());
    }
    let header = |remote_id: &str| -> Result<Option<String>> {
        let stored = crate::local::by_remote_id(s.store.as_ref(), account, remote_id)?;
        Ok(stored.and_then(|meta| meta.message_id))
    };
    // What the page itself says, before the loop below adds to it.
    let mut named = HashSet::new();
    for step in &page.steps {
        let (email, folders) = match step {
            Step::Save(m) => (m.0.message_id.clone(), &m.0.folders),
            Step::Folders(id, on) if on.iter().any(|f| page.unopened.contains(f)) => {
                (header(id)?, on)
            }
            _ => continue,
        };
        named.extend(folders.iter().map(|f| (*f, email.clone())));
    }
    for step in &mut page.steps {
        let deleted = matches!(step, Step::Delete(..));
        let (remote_id, folders) = match step {
            Step::Save(m) => {
                let meta = &mut m.0;
                (&meta.remote_id, &mut meta.folders)
            }
            Step::Folders(remote_id, folders) | Step::Delete(remote_id, folders) => {
                (&*remote_id, folders)
            }
            Step::Skipped(_) | Step::Flags(..) => continue,
        };
        let mut closed = server_folders(s, account, remote_id)?;
        closed.retain(|f| page.unopened.contains(f) && !folders.contains(f));
        if deleted
            && !closed.is_empty()
            && let Some(email) = header(remote_id)?
        {
            closed.retain(|f| !named.contains(&(*f, Some(email.clone()))));
        }
        folders.extend(closed);
    }
    Ok(())
}

/// The Folders of a stored Message as the server last gave them, under the waiting changes.
fn server_folders(s: &State, account: AccountId, remote_id: &str) -> Result<Vec<FolderId>> {
    if let Some(folders) = s.queue.base_folders(account, remote_id)? {
        return Ok(folders);
    }
    let state = s.store.message_state(account, remote_id)?;
    Ok(state.map(|(_, folders)| folders).unwrap_or_default())
}

/// Names the server's copy of each Message the Account sent among `landed`, the Messages a page
/// saved, as the store has them once the whole page is in. Only reads the store: a read that
/// fails is logged and costs only that name.
fn copies(
    s: &mut State,
    account: AccountId,
    mut landed: Vec<MessageId>,
    sent: Option<FolderId>,
    drafts: Option<FolderId>,
) -> Vec<(OutboxId, SyncedCopy)> {
    if landed.is_empty() {
        return Vec::new();
    }
    landed.sort();
    landed.dedup();
    let store = &s.store;
    let found: Vec<Landed> = landed
        .into_iter()
        .filter_map(|id| match store.message(id) {
            Ok((thread, meta, body)) => Some(Landed {
                id,
                thread,
                draft: meta.flags.draft || drafts.is_some_and(|f| meta.folders.contains(&f)),
                in_sent: sent.is_some_and(|f| meta.folders.contains(&f)),
                message_id: meta.message_id,
                in_reply_to: meta.in_reply_to,
                from: meta.from.email,
                subject: meta.subject,
                date: meta.date,
                body_missing: body.missing,
            }),
            // A later change of the page deleted it.
            Err(Error::NotFound(_)) => None,
            Err(e) => {
                log::warn!("account {}: a saved message did not read: {e}", account.0);
                None
            }
        })
        .collect();
    note_copies(s, account, &found)
}

/// [`Outcomes::note_copies`](crate::outcomes::Outcomes::note_copies) with the Account's own
/// addresses.
pub(crate) fn note_copies(
    s: &mut State,
    account: AccountId,
    found: &[Landed],
) -> Vec<(OutboxId, SyncedCopy)> {
    let State { store, queue } = s;
    let mut own: Option<HashSet<String>> = None;
    queue.outcomes.note_copies(account, found, |address| {
        own.get_or_insert_with(|| own_addresses(store.as_ref(), account))
            .contains(&address.to_lowercase())
    })
}

/// The Account's address and identities, in lower case.
fn own_addresses(store: &dyn Store, account: AccountId) -> HashSet<String> {
    match crate::local::account(store, account) {
        Ok(record) => std::iter::once(record.address)
            .chain(record.identities.into_iter().map(|i| i.address.email))
            .map(|a| a.to_lowercase())
            .collect(),
        Err(e) => {
            log::warn!("account {}: its addresses did not read: {e}", account.0);
            HashSet::new()
        }
    }
}

/// Deletes these stored Messages, except the ones that got a job since the list was made. A
/// Message in one of the `unopened` Folders stays there. Returns whether it removed any.
pub(crate) fn sweep_chunk(
    s: &mut State,
    account: AccountId,
    remote_ids: &[String],
    unopened: &[FolderId],
) -> Result<bool> {
    let pending: HashSet<String> = s.queue.pending(account, remote_ids)?;
    let asked = s.queue.rechecks_of(account, remote_ids)?;
    let profile = crate::local::account(s.store.as_ref(), account)?;
    // Labels over IMAP: each label is a mailbox, and the server can hide some of them or
    // refuse to open them. The Gmail API lists every Message, so its scan is complete.
    let labels_over_imap =
        profile.semantics.no_folder && matches!(profile.mail.backend, MailBackend::Imap(_));
    let partial_gmail = if labels_over_imap {
        let folders = s.store.folders(account)?;
        [FolderRole::All, FolderRole::Spam, FolderRole::Trash]
            .iter()
            .any(|role| {
                !folders
                    .iter()
                    .any(|f| f.role == Some(*role) && !unopened.contains(&f.id))
            })
    } else {
        false
    };
    // These three have every Gmail Message, so a closed label has nothing more to say.
    let all_read = unopened.is_empty() || (labels_over_imap && !partial_gmail);
    let mut removed = false;
    for remote_id in remote_ids.iter().filter(|id| !pending.contains(*id)) {
        let known = if all_read {
            Vec::new()
        } else {
            server_folders(s, account, remote_id)?
        };
        let kept: Vec<FolderId> = known
            .iter()
            .filter(|f| unopened.contains(f))
            .copied()
            .collect();
        if !kept.is_empty() && kept == known {
            continue;
        }
        // Gmail can hide mailboxes from IMAP. A scan of the visible mailboxes can
        // clear those memberships, but cannot prove that the message was deleted.
        let result = if partial_gmail || !kept.is_empty() {
            s.store.set_message_folders(account, remote_id, &kept)
        } else {
            // The server has no answer for it any more, so no sync has to ask (`recheck`).
            if asked.contains(remote_id) {
                s.queue.observed(account, remote_id, None)?;
            }
            s.store.delete_message(account, remote_id)
        };
        match result {
            Ok(()) => removed = true,
            Err(Error::NotFound(_)) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(removed)
}

#[cfg(test)]
mod tests;
