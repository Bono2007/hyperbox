//! Which calendars of a CalDAV home the Account syncs ("Choose calendars"): a home can also hold
//! the calendars a whole organization shares. The choice is the list `only` of the calendar's
//! `discovered`; without it the Account syncs every calendar, new ones too.
use super::Service;
use hyperbox_caldav::is_chosen;
use hyperbox_core::contract::{
    Error, Result,
    calendar::CalendarRange,
    model::{Account, AccountId, CalendarBackend},
};
use serde_json::{Value, json};

pub(crate) fn can_choose(account: &Account) -> bool {
    (account.calendar.as_ref()).is_some_and(|c| matches!(c.backend, CalendarBackend::CalDav { .. }))
}

fn with_choice(account: &mut Account, only: Option<&[String]>) {
    let Some(calendar) = &mut account.calendar else {
        return;
    };
    if !calendar.discovered.is_object() {
        calendar.discovered = json!({});
    }
    match only {
        Some(only) => calendar.discovered["only"] = json!(only),
        None => {
            if let Some(discovered) = calendar.discovered.as_object_mut() {
                discovered.remove("only");
            }
        }
    }
}

impl Service {
    fn choosing(&self, id: AccountId) -> Result<Account> {
        let account = self
            .account(id)
            .ok_or_else(|| Error::NotFound("This account was removed.".into()))?;
        if !can_choose(&account) {
            return Err(Error::Invalid(
                "This account has no calendars to choose.".into(),
            ));
        }
        Ok(account)
    }

    /// Every calendar on the server, as JSON `[{ id, name, writable, chosen }]`: the chosen ones
    /// first, then A to Z.
    pub(crate) async fn server_calendars(&self, id: AccountId) -> Result<Value> {
        let account = self.choosing(id)?;
        let discovered = (account.calendar.as_ref()).map_or(Value::Null, |c| c.discovered.clone());
        let mut all = account;
        with_choice(&mut all, None);
        let source = self
            .backends
            .calendar(&all)
            .ok_or_else(|| Error::Invalid("Hyperbox cannot read this calendar.".into()))?;
        let mut found: Vec<_> = source
            .calendars()
            .await?
            .into_iter()
            .map(|c| (is_chosen(&discovered, &c.remote_id), c))
            .collect();
        found.sort_by_cached_key(|(chosen, c)| (!chosen, c.name.to_lowercase()));
        Ok(found
            .into_iter()
            .map(|(chosen, c)| {
                json!({ "id": c.remote_id, "name": c.name, "writable": c.writable, "chosen": chosen })
            })
            .collect())
    }

    /// Syncs only the calendars `only`, or every one with `None`, from now on. The others leave
    /// this computer with the next sync, and stay on the server; one with a change that is not
    /// sent yet stays until it is.
    pub(crate) async fn choose_calendars(
        &self,
        id: AccountId,
        only: Option<Vec<String>>,
    ) -> Result<()> {
        let _change = self.account_changes.lock().await;
        let mut account = self.choosing(id)?;
        with_choice(&mut account, only.as_deref());
        let source = self.backends.calendar(&account);
        self.save_accounts(vec![account]).await?;
        // The loop of the earlier choice stops first, and a new generation drops the list that
        // its unfinished sync saved: the next one would go on with that list.
        let _ = self.engine.set_calendar_source(id, None);
        let unread = CalendarRange {
            start_ms: 0,
            end_ms: 1,
            start_date: "1970-01-01".into(),
            end_date: "1970-01-02".into(),
        };
        let dropped = self
            .calendar_write(move |store| store.begin_calendar_sync(id, unread))
            .await;
        if let Err(e) = self.engine.set_calendar_source(id, source) {
            log::warn!("the calendar does not sync until the next start: {e}");
        }
        dropped.map(drop)
    }
}
