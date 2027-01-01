//! The moves in an account where the id of a folder is its path (IMAP): the folder, the ones inside
//! and their mail get new ids (`paths.rs`).
//!
//! While a row waits, the store has the old ids and the new place. The ids change only when the
//! server was seen with the new paths, so each request is followed by a look at its list. The
//! caller holds the locks of the reads and of the changes from before the request until the ids are
//! saved (with one lane, no change runs beside the reads).

use std::sync::Arc;
use std::sync::atomic::Ordering;

use hyperbox_core::contract::model::{AccountId, MailBackend};
use hyperbox_core::contract::{Error, Result};
use hyperbox_core::new_folder::Change;

use super::{Claim, FolderMove, Kind, not_finished};
use crate::account::Worker;
use crate::db::State;
use crate::paths::{FolderPaths, Pair, Progress};

/// Whether the ids of the folders are their paths.
pub(super) fn has_paths(s: &State, account: AccountId) -> Result<bool> {
    let account = crate::local::account(s.store.as_ref(), account)?;
    Ok(matches!(account.mail.backend, MailBackend::Imap(_)))
}

/// The move that went out and did not end: the server can have all, half or nothing of it.
pub(crate) fn sent_by_path(s: &State, account: AccountId) -> Result<Option<FolderMove>> {
    if !has_paths(s, account)? {
        return Ok(None);
    }
    let rows = s.queue.folder_moves(account)?.into_iter();
    let mut sent = rows.filter(|row| row.sent).map(FolderMove::request);
    Ok(sent.find(|row| row.kind == Kind::Move))
}

/// An error that says nothing about this one folder.
fn stops_the_account(error: &Error) -> bool {
    matches!(
        error,
        Error::Offline(_) | Error::Auth(_) | Error::Blocked { .. } | Error::Storage(_)
    )
}

impl Worker {
    /// The moves that may go, for the lane of the changes: it holds no lock yet.
    pub(crate) async fn send_moves_by_path(&self) -> Result<()> {
        let account = self.account;
        let next = self.db.call(move |s| super::next_due(s, account)).await?;
        if next.is_none_or(|at| at > self.clock.now_ms()) {
            return Ok(());
        }
        let _reads = self.signals.reads.lock().await;
        self.sure_of_paths().await?;
        let _changes = self.changes_soon().await;
        self.send_folder_moves().await
    }

    /// After a stop or a lost answer: what the server did of the move that went out gets its new
    /// ids before anything else names them. A move that did not begin goes out in its turn.
    pub(crate) async fn find_sent_move(&self, paths: &Arc<dyn FolderPaths>) -> Result<()> {
        let account = self.account;
        let sent = self.db.call(move |s| sent_by_path(s, account)).await?;
        if let Some(sent) = sent
            && !self.moved_by(paths, &sent).await?.is_empty()
        {
            // The rest of it too: the subscriptions, and what is left at the old place. An error
            // of the server makes only the move wait, as the store has its paths then.
            let claim = Claim {
                row: sent,
                steps: true,
            };
            self.send_move(claim).await?;
        }
        self.paths_unsure.store(false, Ordering::SeqCst);
        Ok(())
    }

    /// The request, and the new ids of each folder that the server has in the new place. `None`:
    /// the move is done and saved. Else the error, and whether the server did a part of it.
    pub(super) async fn move_path(
        &self,
        paths: &Arc<dyn FolderPaths>,
        sent: &FolderMove,
    ) -> Result<Option<(Error, bool)>> {
        let (id, parent) = (&sent.remote_id, sent.parent.as_deref());
        // From before the request: whoever comes after a stop of this call looks first.
        self.paths_unsure.store(true, Ordering::SeqCst);
        let mut again = false;
        let (answer, moved, arrived) = loop {
            let answer = match self.source.move_folder(id, parent).await {
                Ok(folder) if folder.parent == sent.parent => Ok(()),
                Ok(_) => Err(not_finished()),
                Err(error) if stops_the_account(&error) => {
                    // A first request that can have reached the server gives no error.
                    let unsure = again || sent.sent;
                    self.paths_unsure.store(unsure, Ordering::SeqCst);
                    return Ok(Some((error, again)));
                }
                Err(error) => Err(error),
            };
            let moved = self.moved_by(paths, sent).await?;
            let arrived = moved.iter().any(|(old, _)| old == id);
            if answer.is_ok() || !arrived || again {
                break (answer, moved, arrived);
            }
            // The folder is there and the end is not, for example its subscription. Only the old
            // id says what is left, so once more before the new one is saved.
            again = true;
        };
        let began = !moved.is_empty();
        let done = answer.is_ok() || arrived;
        if done || began {
            let progress = Progress {
                moved,
                named: None,
                ends: true,
                arrived: done.then(|| sent.clone()),
            };
            self.save_plan(paths, |_| Ok(progress)).await?;
        }
        self.paths_unsure.store(false, Ordering::SeqCst);
        Ok(match answer {
            Err(error) if !done => Some((error, began)),
            _ => None,
        })
    }

    async fn moved_by(&self, paths: &Arc<dyn FolderPaths>, sent: &FolderMove) -> Result<Vec<Pair>> {
        let change = Change::Parent(sent.parent.as_deref());
        match self.moved_paths(paths, &sent.remote_id, change).await {
            // No folder can have such a place, so none is there.
            Err(Error::NotFound(_) | Error::Rejected(_) | Error::Invalid(_)) => Ok(Vec::new()),
            moved => moved,
        }
    }
}
