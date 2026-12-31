//! One Account's mail loop. Each round sends the queued jobs, in slices (`local_work`), then
//! (when a sync is due) asks the source what the server offers (`connect`) and syncs, then loads
//! a page of older mail when the app asked; a long sync stops between pages for one slice
//! (`syncing.rs`). A round stops at the first error, and the error kind decides what happens next
//! (contract `Error`). While the loop waits after a good round, it downloads the bodies of recent
//! mail (`bodies.rs`). While the mail service is blocked (contract v14d), the loop waits for
//! [`Engine::retry_service`](crate::Engine::retry_service).
//!
//! The Outbox is not part of this loop: it has its own task beside it (`outbox_lane.rs`).

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use hyperbox_core::contract::model::{AccountId, FolderRole};
use hyperbox_core::contract::source::{
    Action, Applied, DeltaKind, MailCapabilities, MailSource, MailSubmission, Priority,
};
use hyperbox_core::contract::{Blocked, Error, Result};
use hyperbox_core::groups::stops_account;
use tokio::sync::{Notify, broadcast};
use tokio::time::Instant;

use crate::bodies::InFlight;
use crate::clock::{Backoff, Clock};
use crate::db::{Db, State};
use crate::edits::{AfterMove, Resolution};
use crate::jobs::{self, Job, Queued, Taken};
use crate::pace::Pace;
use crate::{AccountState, Event, Service, SyncPhase};

/// The longest the loop sleeps without a look at the clock: monotonic time stops while the
/// computer is suspended, wall time (the Outbox send times) does not.
pub(crate) const MAX_SLEEP: Duration = Duration::from_secs(60);

/// A slice starts no group of jobs after this many, or after this time. A Folder that opens and a
/// search on the server wait for the slice: the count keeps the wait short on a fast server, the
/// time on a slow one.
const SLICE_GROUPS: usize = 20;
const SLICE_TIME: Duration = Duration::from_secs(2);
/// A larger group is a large job ([`Priority::Bulk`]).
const SMALL_GROUP: usize = 20;
/// The ends of this many jobs are saved under one lock: the lists of all Accounts wait for it.
const SAVED_TOGETHER: usize = 100;

/// What a batch of local work knows from slice to slice.
#[derive(Default)]
pub(crate) struct Batch {
    /// The last job ended with a server error (`end_group`).
    server_failed: bool,
    /// The next job goes alone: the last group had a server error of one job.
    alone: bool,
    /// The last change that the server refused, and that the person heard of.
    refused: Option<Action>,
    /// A server draft did not go up: only the last slice tries the drafts again.
    draft_failed: bool,
    /// Messages came back to the lists in this slice, because their permanent delete does not
    /// happen.
    deletes_refused: bool,
}

/// The last state of each running Account, for the app after a restart or a lagged receiver.
pub type States = Arc<Mutex<HashMap<AccountId, AccountState>>>;

/// How the app reaches a running loop.
#[derive(Default)]
pub struct Signals {
    pub phase: tokio::sync::watch::Sender<Option<SyncPhase>>,
    /// One piece of mail work at a time: a slice of the local work, a page of a sync, a Folder
    /// that opens or a search on the server. The first in the line is the next one, so whoever
    /// has more to do asks again and never keeps it.
    pub page_gate: Arc<tokio::sync::Mutex<()>>,
    selected: tokio::sync::watch::Sender<Option<(String, Instant)>>,
    pub foreground_waiting: Notify,
    pub ready_folder: tokio::sync::watch::Sender<Option<(String, Instant)>>,
    /// Sync now ("check now", or after sign-in).
    pub wake: Notify,
    pub calendar_wake: Notify,
    pub calendar_online: Notify,
    /// A new calendar change is queued: send it without a refresh.
    pub calendar_kick: Notify,
    /// New local work of the mail loop (an action, a draft, the Sent copy): do it now, without
    /// a sync.
    pub kick: Notify,
    /// The Outbox changed, or what it waited for is there: look at it now (`outbox_lane.rs`).
    pub outbox: Notify,
    /// An Outbox Message waits for the end of a sync, which then sets `outbox`.
    pub outbox_waits_for_sync: AtomicBool,
    /// Set with `kick`, so a long sync can see the kick between pages.
    pub kicked: AtomicBool,
    /// The app wants a page of older mail (contract v8 `MailSource::older`).
    pub older: AtomicBool,
}

impl Signals {
    pub fn active_folder(&self) -> Option<(String, Instant)> {
        self.selected.borrow().clone()
    }

    pub fn folder_changes(&self) -> tokio::sync::watch::Receiver<Option<(String, Instant)>> {
        self.selected.subscribe()
    }

    pub fn select(&self, folder: Option<String>) {
        if self.selected.send_if_modified(|selected| {
            if selected.as_ref().map(|(name, _)| name) == folder.as_ref() {
                return false;
            }
            self.ready_folder.send_replace(None);
            *selected = folder.map(|name| (name, Instant::now()));
            true
        }) {
            self.kick();
        }
    }

    pub fn kick(&self) {
        self.kicked.store(true, Ordering::SeqCst);
        self.kick.notify_one();
    }

    pub fn take_kick(&self) -> bool {
        self.kicked.swap(false, Ordering::SeqCst)
    }

    pub fn ask_older(&self) {
        self.older.store(true, Ordering::SeqCst);
        self.kick();
    }

    pub fn take_older(&self) -> bool {
        self.older.swap(false, Ordering::SeqCst)
    }
}

/// What the mail loop and the Outbox lane say of the Account, and what the app heard last.
#[derive(Default)]
pub(crate) struct Reported {
    mail: Option<AccountState>,
    /// Why the Outbox does not leave: `Offline`, `SignInNeeded` or `Failed`, also while the mail
    /// still syncs.
    send: Option<AccountState>,
    shown: Option<AccountState>,
}

/// The time between syncs while a push stream says every change: a day, which no stream lasts.
const STREAMED: Duration = Duration::from_secs(24 * 60 * 60);

pub struct Worker {
    pub account: AccountId,
    pub source: Arc<dyn MailSource>,
    pub submit: Arc<dyn MailSubmission>,
    pub db: Db,
    pub events: broadcast::Sender<Event>,
    pub states: States,
    pub(crate) reported: Mutex<Reported>,
    pub clock: Clock,
    pub signals: Arc<Signals>,
    pub poll: Duration,
    /// The last answer of [`MailSource::connect`] (contract v14b). A failed connect keeps it.
    /// The Folder watch follows its `push` (contract v14c).
    pub capabilities: tokio::sync::watch::Sender<Option<MailCapabilities>>,
    /// The poll of `semantics` when the source can only diff (`DeltaKind::FullDiff`).
    pub full_diff_poll: Mutex<Option<Duration>>,
    /// An account-wide push stream is open (`PushKind::EventSource`): it says every change, so
    /// no timed sync runs while it lasts (`watching.rs`).
    pub streaming: AtomicBool,
    /// That stream also says the calendar's changes (`CALENDAR_PUSH`): no timed calendar
    /// refresh runs while it lasts.
    pub calendar_streamed: AtomicBool,
    pub in_flight: InFlight,
    /// The calendar provider asked the queued changes to wait (`Retry-After`) until this wall
    /// time (Unix milliseconds). It outlives one calendar loop: a new calendar source keeps it.
    pub calendar_throttle: AtomicI64,
    /// When each Account last synced (the reply watches, [`crate::replies`]).
    pub(crate) synced: Arc<crate::replies::Synced>,
    /// The engine's parses of the newest sends: what a send leaves for its server copy
    /// (`sending.rs`) comes from them, without a second parse of the same Message.
    pub(crate) previews: Arc<crate::previews::Previews>,
    /// The blocked services (contract v14d), until [`Worker::unblock`]. Kept in memory only:
    /// a new start tries each service once (docs/adr/0006, contract v14d).
    pub blocked: Mutex<HashMap<Service, (Blocked, Option<String>)>>,
    /// The server answered the last sync request (true before the first; `connect` and each
    /// page set it). While it did not, the server may fail as a whole, so a job's server error
    /// does not count (`flush_queue`).
    pub sync_works: AtomicBool,
    /// `flush_queue` of this round stopped at a server error that did not count: a sync that
    /// works after it shows that the server works, and the job's next error counts.
    pub(crate) jobs_wait_for_sync: AtomicBool,
    /// A queued job waits because the keyring did not give the sign-in (`flush_queue`).
    pub(crate) jobs_wait_for_keyring: AtomicBool,
    /// The first error of the permanent deletes that do not happen, until no job is ready: the
    /// person confirmed them with one question, so all of them give one message (`flush_queue`).
    pub(crate) refused: Mutex<Option<Error>>,
    /// How many equal changes go out together.
    pub(crate) pace: Mutex<Pace>,
    /// How many Folders the last sync could not open: only a change of it goes to the log.
    pub(crate) unopened: AtomicUsize,
}

impl Worker {
    /// The state of the mail alone. The app sees `SignInNeeded` also for a refused send.
    pub(crate) fn state(&self) -> Option<AccountState> {
        self.lock_reported().mail.clone()
    }

    fn lock_reported(&self) -> std::sync::MutexGuard<'_, Reported> {
        self.reported.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Records a blocked service and tells the app. False when `error` is not `Blocked`.
    pub(crate) fn block(&self, service: Service, error: &Error) -> bool {
        let Error::Blocked { reason, help } = error else {
            return false;
        };
        log::warn!("account {}: {service:?} blocked: {reason}", self.account.0);
        self.lock_blocked().insert(service, (*reason, help.clone()));
        self.emit(Event::ServiceBlocked {
            account: self.account,
            service,
            reason: *reason,
            help: help.clone(),
        });
        true
    }

    pub(crate) fn unblock(&self, service: Service) {
        self.lock_blocked().remove(&service);
    }

    pub(crate) fn blocked_as(&self, service: Service) -> Option<(Blocked, Option<String>)> {
        self.lock_blocked().get(&service).cloned()
    }

    pub(crate) fn is_blocked(&self, service: Service) -> bool {
        self.lock_blocked().contains_key(&service)
    }

    pub(crate) fn blocked_services(&self) -> HashMap<Service, (Blocked, Option<String>)> {
        self.lock_blocked().clone()
    }

    fn lock_blocked(
        &self,
    ) -> std::sync::MutexGuard<'_, HashMap<Service, (Blocked, Option<String>)>> {
        self.blocked.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub async fn run(self: Arc<Self>) {
        let mut backoff = Backoff::default();
        let mut sync_at = Instant::now();
        loop {
            if let Some((reason, help)) = self.blocked_as(Service::Mail) {
                self.report(AccountState::Blocked { reason, help });
                self.signals.wake.notified().await;
                // After `retry_service` the mail syncs at once.
                sync_at = Instant::now();
                continue;
            }
            let sync_due = Instant::now() >= sync_at;
            // A retry after a failure keeps the failure state until it works: no flicker.
            let before = self.state();
            let failed = matches!(
                before,
                Some(AccountState::Offline(_) | AccountState::Failed(_))
            );
            if sync_due && !failed {
                self.report(AccountState::Syncing);
            }
            // After a failure nothing runs before the next try, unless the app wakes or kicks
            // the loop; after success, the next sync or the next local work.
            let mut idle = false;
            let deadline = match self.round(sync_due).await {
                Ok(()) => {
                    backoff.reset();
                    if sync_due {
                        // The server answers again: a send need not wait for its own back-off.
                        if failed || before == Some(AccountState::SignInNeeded) {
                            self.signals.outbox.notify_one();
                        }
                        sync_at = Instant::now() + self.poll();
                        self.report(AccountState::Idle);
                    }
                    idle = true;
                    self.deadline(sync_at).await
                }
                Err(e @ Error::Blocked { .. }) => {
                    self.block(Service::Mail, &e);
                    continue;
                }
                Err(Error::Auth(reason)) => {
                    log::info!("account {}: sign-in needed: {reason}", self.account.0);
                    self.report(AccountState::SignInNeeded);
                    self.signals.wake.notified().await;
                    sync_at = Instant::now();
                    continue;
                }
                Err(e) if e.is_transient() => {
                    let retry_after = match e {
                        Error::Server { retry_after, .. } => retry_after,
                        _ => None,
                    };
                    sync_at = Instant::now() + backoff.next(retry_after);
                    log::warn!("account {}: offline, retrying: {e}", self.account.0);
                    self.report(AccountState::Offline(e));
                    sync_at
                }
                Err(e) => {
                    log::warn!("account {}: sync failed: {e}", self.account.0);
                    sync_at = Instant::now() + self.poll();
                    self.report(AccountState::Failed(e));
                    sync_at
                }
            };
            // The background bodies use the wait; a wake or a kick stops them at once.
            let wait = async {
                if idle {
                    let _ = tokio::time::timeout_at(deadline, self.backfill()).await;
                }
                tokio::time::sleep_until(deadline).await;
            };
            tokio::select! {
                () = wait => {}
                () = self.signals.wake.notified() => sync_at = Instant::now(),
                () = self.signals.kick.notified() => {}
            }
        }
    }

    /// A failed job does not stop the sync, so new mail still comes; the
    /// first error is returned after it. A job that only its own Message fails gives no error
    /// here (`flush_queue`): the account shows working, and the job shows in
    /// [`Engine::failed_actions`](crate::Engine::failed_actions) when it fails for good. A
    /// refused sign-in or a blocked mail service stops everything.
    async fn round(&self, sync_due: bool) -> Result<()> {
        self.jobs_wait_for_sync.store(false, Ordering::SeqCst);
        // Connect before the jobs then: a keyring that is still locked asks the person once in
        // this round, not for the job and again for the sync.
        if sync_due
            && self.jobs_wait_for_keyring.swap(false, Ordering::SeqCst)
            && let Err(e @ Error::Storage(_)) = self.connect().await
        {
            self.jobs_wait_for_keyring.store(true, Ordering::SeqCst);
            self.sync_works.store(false, Ordering::SeqCst);
            return Err(e);
        }
        let local = self.local_work().await;
        if matches!(local, Err(Error::Auth(_) | Error::Blocked { .. })) {
            return local;
        }
        if !sync_due {
            self.older_work().await;
            return local;
        }
        if let Err(e) = &local {
            log::warn!("account {}: actions: {e}", self.account.0);
        }
        let started = self.clock.now_ms();
        let synced = match self.connect().await {
            Ok(()) => self.sync().await,
            Err(e) => {
                self.sync_works.store(false, Ordering::SeqCst);
                Err(e)
            }
        };
        self.set_phase(None);
        if synced.is_ok() {
            // Also when an action failed: the store has what the server had.
            self.synced.set(self.account, started);
            if (self.signals.outbox_waits_for_sync).swap(false, Ordering::SeqCst) {
                self.signals.outbox.notify_one();
            }
            self.older_work().await;
        }
        let local = match local {
            Err(Error::Server { .. })
                if synced.is_ok() && self.jobs_wait_for_sync.load(Ordering::SeqCst) =>
            {
                Ok(())
            }
            other => other,
        };
        local.and(synced)
    }

    /// Asks the source what the server offers, once per sync round, and keeps the answer.
    async fn connect(&self) -> Result<()> {
        let capabilities = self.source.connect().await?;
        let full_diff_poll = if capabilities.delta == DeltaKind::FullDiff {
            let account = self.account;
            let semantics = self
                .db
                .call(move |s| Ok(crate::local::account(s.store.as_ref(), account)?.semantics))
                .await?;
            Some(semantics.poll)
        } else {
            None
        };
        *self
            .full_diff_poll
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = full_diff_poll;
        self.capabilities.send_if_modified(|kept| {
            let changed = kept.as_ref() != Some(&capabilities);
            *kept = Some(capabilities);
            changed
        });
        Ok(())
    }

    /// The time between calendar refreshes: none while the stream says the calendar's changes,
    /// else the source's own `poll`.
    pub(crate) fn calendar_poll(&self, poll: Duration) -> Duration {
        if self.streaming.load(Ordering::SeqCst) && self.calendar_streamed.load(Ordering::SeqCst) {
            return STREAMED;
        }
        poll
    }

    /// The time between syncs: none while an account-wide push stream is open (a day stands
    /// for never: the stream wakes each sync, and its end wakes the loop again); the
    /// profile's own poll when the server can only diff; else the app's.
    pub(crate) fn poll(&self) -> Duration {
        if self.streaming.load(Ordering::SeqCst) {
            return STREAMED;
        }
        self.full_diff_poll
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .unwrap_or(self.poll)
    }

    /// A batch of local work: the queued jobs, in slices until no job may go. A large change is many slices, and what the person does meanwhile
    /// waits for one of them.
    async fn local_work(&self) -> Result<()> {
        let mut batch = Batch::default();
        while self.slice(&mut batch).await? {}
        Ok(())
    }

    /// One slice of the local work. `true` when it stopped at a limit: more jobs can be ready.
    pub(crate) async fn slice(&self, batch: &mut Batch) -> Result<bool> {
        self.signals.take_kick();
        let _guard = self.signals.page_gate.lock().await;
        self.retire_drafts().await?;
        let more = self.flush_queue(batch).await?;
        if more && batch.draft_failed {
            return Ok(more);
        }
        match self.flush_drafts().await {
            // Perhaps the server cannot take this one draft: the jobs that wait do not stop for
            // it. When it is the connection, the next job says so.
            Err(
                e @ (Error::Offline(_)
                | Error::Server {
                    retry_after: None, ..
                }),
            ) if more => {
                log::warn!("account {}: a server draft waits: {e}", self.account.0);
                batch.draft_failed = true;
            }
            result => result?,
        }
        Ok(more)
    }

    /// The server drafts of other clients whose local editor was sent or discarded, when a stop
    /// came before their Trash job was queued (`drafts::trash_retired`).
    async fn retire_drafts(&self) -> Result<()> {
        for account in self.db.call(crate::drafts::trash_retired).await? {
            self.emit(Event::ThreadsChanged { account });
        }
        Ok(())
    }

    /// The next sync, or the next local work when it is sooner.
    async fn deadline(&self, sync_at: Instant) -> Instant {
        let next = sync_at.min(Instant::now() + MAX_SLEEP);
        match self.next_local_work().await {
            Ok(Some(ms)) => next.min(self.clock.instant(ms)),
            Ok(None) => next,
            Err(e) => {
                log::warn!("account {}: the next actions: {e}", self.account.0);
                next
            }
        }
    }

    /// The next due server draft or queued job, while the mail service is not blocked.
    pub(crate) async fn next_local_work(&self) -> Result<Option<i64>> {
        let account = self.account;
        if self.is_blocked(Service::Mail) {
            return Ok(None);
        }
        let drafts = self.mirrors_drafts() == Some(true);
        self.db
            .call(move |s| {
                let jobs = s.queue.next_job_due(account)?;
                let drafts = if drafts {
                    s.queue.next_draft_due(account)?
                } else {
                    None
                };
                Ok(drafts.into_iter().chain(jobs).min())
            })
            .await
    }

    /// The mail loop's state.
    fn report(&self, new: AccountState) {
        let mut reported = self.lock_reported();
        reported.mail = Some(new);
        self.show(&mut reported);
    }

    /// Why the Outbox does not leave; `None` when it does.
    pub(crate) fn report_send(&self, stopped: Option<AccountState>) {
        let mut reported = self.lock_reported();
        reported.send = stopped;
        self.show(&mut reported);
    }

    /// The person may have signed in: a refused sign-in of a send no longer shows. An Outbox
    /// that is offline stays so until a send works.
    pub(crate) fn forget_refused_send(&self) {
        let mut reported = self.lock_reported();
        reported.send.take_if(|s| *s == AccountState::SignInNeeded);
        self.show(&mut reported);
    }

    /// Tells the app the Account's state when it changed.
    fn show(&self, reported: &mut Reported) {
        // What the person must do comes first, then what the mail says when it does not work.
        let state = match (&reported.mail, &reported.send) {
            (mail @ Some(AccountState::Blocked { .. }), _) => mail,
            (_, send @ Some(AccountState::SignInNeeded)) => send,
            (None | Some(AccountState::Idle | AccountState::Syncing), send @ Some(_)) => send,
            (mail, _) => mail,
        }
        .clone();
        if reported.shown == state {
            return;
        }
        reported.shown = state.clone();
        let mut states = self.states.lock().unwrap_or_else(PoisonError::into_inner);
        match state {
            Some(state) => {
                states.insert(self.account, state.clone());
                drop(states);
                self.emit(Event::Account {
                    account: self.account,
                    state,
                });
            }
            // A send failed before the first report of the mail loop.
            None => drop(states.remove(&self.account)),
        }
    }

    pub(crate) fn set_phase(&self, phase: Option<SyncPhase>) {
        if self.signals.phase.send_replace(phase) != phase {
            self.emit(Event::SyncActivityChanged {
                account: self.account,
            });
        }
    }

    pub(crate) fn emit(&self, event: Event) {
        // No receiver is not an error: the app may not listen yet.
        let _ = self.events.send(event);
    }

    /// Sends the queued jobs of a slice (`send_jobs`). The permanent deletes that do not happen
    /// give one message, when no more job is ready.
    async fn flush_queue(&self, batch: &mut Batch) -> Result<bool> {
        let account = self.account;
        let sent = self.send_jobs(batch).await;
        if std::mem::take(&mut batch.deletes_refused) {
            self.emit(Event::ThreadsChanged { account });
        }
        if !matches!(sent, Ok(true)) {
            let refused = self.refused().take();
            if let Some(error) = refused {
                self.emit(Event::DeleteRefused { account, error });
            }
        }
        sent
    }

    fn refused(&self) -> MutexGuard<'_, Option<Error>> {
        self.refused.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn pace(&self) -> MutexGuard<'_, Pace> {
        self.pace.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Sends the queued jobs that may go, in order (`jobs.rs`), up to the limits of a slice:
    /// `true` when it stopped at one. Jobs with the same change go in one group, as large as the
    /// server is fast (`pace.rs`). A job that waits for its time, is held or failed may not go, so
    /// it never makes one more slice.
    async fn send_jobs(&self, batch: &mut Batch) -> Result<bool> {
        let account = self.account;
        self.end_cut_jobs(batch).await;
        let started = Instant::now();
        for sent in 0..SLICE_GROUPS {
            let left = SLICE_TIME.saturating_sub(started.elapsed());
            if sent > 0 && left.is_zero() {
                break;
            }
            let limit = self.pace().limit(left);
            let most = if batch.alone { 1 } else { limit };
            let claimed = Instant::now();
            let now = self.clock.now_ms();
            let group = self
                .db
                .call(move |s| s.queue.claim_group(account, now, most))
                .await?;
            if group.is_empty() {
                return Ok(false);
            }
            let size = group.len();
            let asked = Instant::now();
            let results = self.ask_server(&group).await;
            let server = asked.elapsed();
            let failed = results.iter().flatten().count() < size;
            let ended = self.end_group(batch, group, results, now).await;
            (self.pace()).learn(limit, size, failed, server, claimed.elapsed());
            ended?;
        }
        Ok(true)
    }

    /// The server's answer for each job of a group. A Sent copy and a `Moved` marker are alone.
    async fn ask_server(&self, group: &[Queued]) -> Vec<Result<Applied>> {
        let mut actions = Vec::with_capacity(group.len());
        for queued in group {
            match &queued.job {
                Job::Apply(action) => actions.push(action.clone()),
                Job::Append { folder, flags } => {
                    let copy = self.source.append(folder, &queued.raw, *flags).await;
                    return vec![copy.map(|()| Applied::Unchanged)];
                }
                Job::Moved { .. } => return vec![Ok(Applied::Unchanged)],
            }
        }
        let priority = if actions.len() > SMALL_GROUP {
            Priority::Bulk
        } else {
            Priority::Now
        };
        self.source.apply_all(&actions, priority).await
    }

    /// Saves what the server answered to a group. What an error does:
    /// - offline, sign-in, blocked, or a server that asked to wait (`retry_after`): the
    ///   account waits, not the job. The batch stops here and the job keeps its count.
    /// - a local failure (the keyring did not give the sign-in): the server never saw the job,
    ///   so it waits in the same way.
    /// - another server error while the account works, of one job: the job's own problem (one
    ///   Message the server cannot change). It counts, the job waits, and the batch goes on with
    ///   the jobs of other Messages; it is not the account's error, so a sync that works shows the
    ///   account working. The next job goes alone, to show if the server works.
    /// - the same of more jobs of the group: one error of the server. It counts for none of them,
    ///   and the next group is smaller, so a Message that makes the server fail is alone in the
    ///   end.
    /// - a second group that only has such errors, also in the next slice, stops the batch as the
    ///   server's error: the server fails as a whole, and the next jobs must not each spend a try
    ///   on it.
    /// - a server error while the last sync did not work: perhaps the server's, as a whole. It
    ///   does not count, so an outage does not use up the jobs' tries, and the batch stops with
    ///   the error: the account waits. When the sync of the same round works, the round drops
    ///   this error (`round`), and the job's next error counts.
    /// - any other error: the job is dropped and reported.
    ///
    /// A job without a result (a fault of the source) gets a server error.
    async fn end_group(
        &self,
        batch: &mut Batch,
        group: Vec<Queued>,
        results: Vec<Result<Applied>>,
        now: i64,
    ) -> Result<()> {
        let sync_works = self.sync_works.load(Ordering::SeqCst);
        let size = group.len();
        let missing = std::iter::repeat_with(|| {
            Err(Error::Server {
                message: "The server gave no answer for this change.".into(),
                retry_after: None,
            })
        });
        let mut done = Vec::new();
        let mut refused = Vec::new();
        let mut failed: Vec<(Queued, Error)> = Vec::new();
        let mut waits = Vec::new();
        let mut stop = None;
        let mut failed_last = false;
        for (queued, result) in group.into_iter().zip(results.into_iter().chain(missing)) {
            failed_last = false;
            match result {
                Ok(applied) => done.push((queued, applied)),
                Err(error) if stops_account(&error) => {
                    waits.push(queued.id);
                    stop.get_or_insert(error);
                }
                Err(error @ Error::Server { .. }) => {
                    failed_last = true;
                    failed.push((queued, error));
                }
                Err(error) => refused.push((queued, error)),
            }
        }
        if failed.len() > 1 {
            self.pace().halve(size);
        }

        let saved = self.end_done(done).await;
        let dropped = self.drop_refused(batch, refused).await;
        let counted = if sync_works {
            self.end_failed(batch, failed, size, failed_last, now).await
        } else {
            if let Some((_, error)) = failed.first() {
                stop.get_or_insert(error.clone());
            }
            waits.extend(failed.iter().map(|(queued, _)| queued.id));
            Ok(())
        };
        let stopped = match stop {
            Some(error) => self.wait_for_account(waits, error, now).await,
            None => Ok(()),
        };
        saved.and(dropped).and(stopped).and(counted)
    }

    /// The jobs of a group of `size` that the server failed while the account works. `last`: the
    /// last job of the group is one of them.
    async fn end_failed(
        &self,
        batch: &mut Batch,
        mut failed: Vec<(Queued, Error)>,
        size: usize,
        last: bool,
        now: i64,
    ) -> Result<()> {
        let count = failed.len();
        let again = batch.server_failed && count == size;
        batch.server_failed = last;
        batch.alone = count == 1;
        let Some((queued, error)) = failed.pop() else {
            return Ok(());
        };
        let account = self.account;
        log::warn!(
            "account {}: {count} of {size} changes wait: {error}",
            account.0
        );
        if count == 1 {
            self.count_error(batch, &queued, error.clone(), now).await?;
        } else {
            let mut ids: Vec<i64> = failed.iter().map(|(queued, _)| queued.id).collect();
            ids.push(queued.id);
            // The smaller groups go at once, unless the batch stops here.
            let next_at = if again { after_server_error(now) } else { 0 };
            let kept = error.clone();
            self.db
                .call(move |s| s.queue.retry_jobs(&ids, next_at, &kept))
                .await?;
        }
        if again { Err(error) } else { Ok(()) }
    }

    /// The server failed this one job: it counts.
    async fn count_error(
        &self,
        batch: &mut Batch,
        queued: &Queued,
        error: Error,
        now: i64,
    ) -> Result<()> {
        let (account, id) = (self.account, queued.id);
        let counted = error.clone();
        let failed = self
            .db
            .call(move |s| s.queue.count_failure(id, now, &counted))
            .await?;
        if failed {
            let stuck = self
                .db
                .call(move |s| refuse_stuck_deletes(s, account))
                .await?;
            batch.deletes_refused |= stuck.is_some();
            self.report_failure(&queued.job, error);
        }
        Ok(())
    }

    /// Jobs that wait for the account go back, without a count. Gives the account's error.
    async fn wait_for_account(&self, ids: Vec<i64>, error: Error, now: i64) -> Result<()> {
        if matches!(error, Error::Storage(_)) {
            self.jobs_wait_for_keyring.store(true, Ordering::SeqCst);
        }
        // A server error waits (also when it does not count), so a long sync that
        // sends local work between its pages does not send it after each page.
        let next_at = match &error {
            Error::Server {
                retry_after: Some(secs),
                ..
            } => now.saturating_add(i64::try_from(secs.saturating_mul(1000)).unwrap_or(i64::MAX)),
            Error::Server { .. } => {
                self.jobs_wait_for_sync.store(true, Ordering::SeqCst);
                after_server_error(now)
            }
            _ => 0,
        };
        let kept = error.clone();
        self.db
            .call(move |s| s.queue.retry_jobs(&ids, next_at, &kept))
            .await?;
        Err(error)
    }

    /// The jobs that the server did. All of them are noted before the first save, so a disk that
    /// takes no more lets none of them go out again.
    async fn end_done(&self, done: Vec<(Queued, Applied)>) -> Result<()> {
        if done.is_empty() {
            return Ok(());
        }
        let account = self.account;
        let ids: Vec<i64> = done.iter().map(|(queued, _)| queued.id).collect();
        self.db.note(move |s| note_taken(s, account, done)).await?;
        self.save_taken(&ids).await
    }

    /// Saves the ends of noted jobs in parts, so that a short call gets the lock between them. The
    /// app hears of them once. The first error stops it.
    async fn save_taken(&self, ids: &[i64]) -> Result<()> {
        let mut ended = (false, false);
        let mut result = Ok(());
        for part in ids.chunks(SAVED_TOGETHER) {
            let part = part.to_vec();
            match self.db.call(move |s| end_jobs(s, &part)).await {
                Ok((sync, changed)) => {
                    ended.0 |= sync;
                    ended.1 |= changed;
                }
                Err(error) => {
                    result = Err(error);
                    break;
                }
            }
        }
        self.job_ended(ended);
        result
    }

    /// The jobs that the server refused for good: their Messages go back. The person hears once of
    /// the same change in a batch.
    async fn drop_refused(&self, batch: &mut Batch, refused: Vec<(Queued, Error)>) -> Result<()> {
        let Some((first, error)) = refused.first() else {
            return Ok(());
        };
        let account = self.account;
        log::warn!(
            "account {}: {} changes failed: {error}",
            account.0,
            refused.len()
        );
        let delete = is_delete(&first.job);
        let told = match (&batch.refused, &first.job) {
            (Some(before), Job::Apply(action)) => jobs::same_change(before, action),
            _ => false,
        };
        if delete || !told {
            self.report_failure(&first.job, error.clone());
        }
        if let Job::Apply(action) = &first.job {
            batch.refused = Some(action.clone());
        }
        let mut reconcile = false;
        let mut result = Ok(());
        let jobs: Vec<Queued> = refused.into_iter().map(|(queued, _)| queued).collect();
        for part in jobs.chunks(SAVED_TOGETHER) {
            let part = part.to_vec();
            match self.db.call(move |s| refuse_jobs(s, account, &part)).await {
                Ok(ask) => reconcile |= ask,
                Err(error) => {
                    result = Err(error);
                    break;
                }
            }
        }
        if delete {
            batch.deletes_refused = true;
        } else {
            self.emit(Event::ThreadsChanged { account });
        }
        if reconcile {
            self.signals.wake.notify_one();
        }
        result
    }
}

impl Worker {
    fn job_ended(&self, (sync, changed): (bool, bool)) {
        if changed {
            let account = self.account;
            self.emit(Event::ThreadsChanged { account });
        }
        if sync {
            self.signals.wake.notify_one();
        }
    }

    /// The person hears that a job does not happen.
    fn report_failure(&self, job: &Job, error: Error) {
        if is_delete(job) {
            self.refused().get_or_insert(error);
        } else {
            let account = self.account;
            self.emit(Event::ActionFailed { account, error });
        }
    }

    /// The jobs that are `sending` before a slice, when nothing is on its way: saves the end of the
    /// ones that the server took, and counts the others. An error here stops no other job.
    async fn end_cut_jobs(&self, batch: &mut Batch) {
        let account = self.account;
        let now = self.clock.now_ms();
        let taken = self.db.call(move |s| Ok(s.queue.taken(account))).await;
        for part in taken.unwrap_or_default().chunks(SAVED_TOGETHER) {
            let Err(first) = self.save_taken(part).await else {
                continue;
            };
            log::warn!("account {}: the end of a change: {first}", account.0);
            // Perhaps only one of them cannot be saved.
            let mut saved = false;
            for id in part {
                saved |= self.save_taken(&[*id]).await.is_ok();
            }
            if !saved {
                break;
            }
        }
        let error = Error::Server {
            message: "Hyperbox could not save what the server answered.".into(),
            retry_after: None,
        };
        let cut = error.clone();
        match (self.db)
            .call(move |s| s.queue.count_cut_jobs(account, now, &cut))
            .await
        {
            Ok(failed) => {
                for _ in 0..failed {
                    let error = error.clone();
                    self.emit(Event::ActionFailed { account, error });
                }
            }
            Err(e) => log::warn!("account {}: the changes that were cut: {e}", account.0),
        }
        match (self.db)
            .call(move |s| refuse_stuck_deletes(s, account))
            .await
        {
            Ok(Some(error)) => {
                self.refused().get_or_insert(error);
                batch.deletes_refused = true;
            }
            Ok(None) => {}
            Err(e) => log::warn!("account {}: the permanent deletes: {e}", account.0),
        }
    }
}

fn is_delete(job: &Job) -> bool {
    matches!(job, Job::Apply(Action::Delete { .. }))
}

/// Gives back the Messages whose permanent delete can no longer go out: it failed for good, or a
/// job before it did. Returns the first error, when there was one.
fn refuse_stuck_deletes(s: &mut State, account: AccountId) -> Result<Option<Error>> {
    let mut first = None;
    for (job, error) in s.queue.stuck_deletes(account)? {
        s.queue
            .settle_action(s.store.as_mut(), account, &job, Resolution::Rejected)?;
        first.get_or_insert(error);
    }
    Ok(first)
}

fn after_server_error(now: i64) -> i64 {
    now + jobs::wait_after(1).as_millis() as i64
}

/// The Messages of jobs with one change go back to what the server has. Returns whether a sync has
/// to ask the server for one.
fn refuse_jobs(s: &mut State, account: AccountId, jobs: &[Queued]) -> Result<bool> {
    if let [job] = jobs {
        let store = s.store.as_mut();
        return (s.queue).settle_action(store, account, job, Resolution::Rejected);
    }
    let ended = jobs.iter().map(|job| (job, Resolution::Rejected)).collect();
    s.queue.settle_actions(s.store.as_mut(), account, ended)
}

/// The server did these jobs, which make one change. A move that gave the Message a new
/// `remote_id` renames it in the store and in the later jobs; one that kept it notes it as seen for
/// a full sync in progress. A move or trash whose new id the source cannot tell holds the later
/// jobs with the Message-ID header. A permanent delete whose id is gone is held in the same way,
/// and goes on with the id that a sync finds.
fn note_taken(s: &mut State, account: AccountId, done: Vec<(Queued, Applied)>) {
    let mut place = None;
    for (mut queued, applied) in done {
        let after = match &queued.job {
            Job::Apply(action @ (Action::Move { remote_id, .. } | Action::Trash { remote_id })) => {
                match applied {
                    Applied::Renamed(new) if new != *remote_id => {
                        Some(AfterMove::Rename { new, target: None })
                    }
                    // A server that no longer has the Message says nothing of where it went.
                    Applied::Unknown | Applied::Gone => {
                        // The server took it, so an error of the store does not send it again.
                        let folder = place.get_or_insert_with(|| {
                            destination(s, account, action).unwrap_or_else(|e| {
                                log::warn!("account {}: a moved message: {e}", account.0);
                                None
                            })
                        });
                        Some(AfterMove::Hold {
                            header: queued.header.clone(),
                            folder: folder.clone(),
                        })
                    }
                    Applied::Renamed(_) | Applied::Unchanged => None,
                }
            }
            Job::Apply(Action::Delete { .. }) => match applied {
                Applied::Gone => Some(AfterMove::Gone),
                Applied::Unchanged => None,
                Applied::Unknown | Applied::Renamed(_) => Some(AfterMove::Hold {
                    header: queued.header.clone(),
                    folder: None,
                }),
            },
            _ => None,
        };
        queued.raw = Vec::new();
        let taken = Taken {
            account,
            job: queued,
            after,
        };
        s.queue.taken.insert(taken.job.id, taken);
    }
}

/// Saves the ends of noted jobs of one Account. When that fails, the queue keeps them in memory,
/// and the next batch tries again. Returns whether the loop has to sync at once, to find a Message
/// or the copies that a trash left, and whether the store changed.
fn end_jobs(s: &mut State, ids: &[i64]) -> Result<(bool, bool)> {
    let (mut sync, mut changed) = (false, false);
    let noted: Vec<Taken> = ids
        .iter()
        .filter_map(|id| s.queue.taken.get(id).cloned())
        .collect();
    let mut open = Vec::new();
    for taken in &noted {
        let held = matches!(taken.after, Some(AfterMove::Hold { .. }));
        let renamed = matches!(taken.after, Some(AfterMove::Rename { .. }));
        if !s.queue.has_job(taken.job.id)? {
            // An earlier try saved it and failed after that.
            sync |= held || (is_delete(&taken.job.job) && taken.after.is_none());
            changed |= renamed;
        } else if let Job::Apply(Action::Delete { remote_id }) = &taken.job.job {
            let (ask, back) = s.queue.settle_delete(
                s.store.as_mut(),
                taken.account,
                &taken.job,
                remote_id,
                Resolution::Accepted(taken.after.clone()),
            )?;
            sync |= ask;
            changed |= back;
        } else {
            sync |= held;
            changed |= renamed;
            open.push((&taken.job, Resolution::Accepted(taken.after.clone())));
        }
    }
    if let Some(account) = noted.first().map(|taken| taken.account)
        && !open.is_empty()
    {
        sync |= (s.queue).settle_actions(s.store.as_mut(), account, open)?;
    }
    for id in ids {
        s.queue.taken.remove(id);
    }
    Ok((sync, changed))
}

/// Where a move or trash put the Message: the Folder it was added to, or the Trash Folder.
fn destination(s: &State, account: AccountId, action: &Action) -> Result<Option<String>> {
    Ok(match action {
        Action::Move { add, .. } => add.first().cloned(),
        Action::Trash { .. } => s
            .store
            .folders(account)?
            .into_iter()
            .find(|f| f.role == Some(FolderRole::Trash))
            .map(|f| f.remote_id),
        Action::SetFlags { .. } | Action::Delete { .. } => None,
    })
}
