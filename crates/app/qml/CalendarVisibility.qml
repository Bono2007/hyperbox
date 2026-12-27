import QtQuick
import QtCore
import Hyperbox

// Which calendars the calendar page hides: the ones turned off one by one, and every calendar of an
// account that is off. An account that comes back on has the calendars it had before, and one that is
// chosen as the page's scope shows them while it is. The choices are kept in the settings file.
Item {
    id: root

    // The accounts with a calendar: { key, calendars: [{ key }] }.
    property var accounts: []
    property var hiddenCalendars: []
    property var hiddenAccounts: []
    // The page's scope: "", an account or a calendar.
    property string scope: ""
    // What was hidden at the last quit, until the accounts are here: the first page is right.
    property var hiddenAtStart: []
    readonly property var hidden: !accounts.length ? hiddenAtStart
        : [...new Set(accounts.filter(isOff).reduce((keys, a) => keys.concat(a.calendars.map(c => c.key)), hiddenCalendars))]
    readonly property string hiddenText: JSON.stringify(hidden)

    function isOff(account) {
        return hiddenAccounts.includes(account.key) && scope !== account.key && !account.calendars.some(c => c.key === scope)
    }

    function ownerOf(key) { return accounts.find(a => a.calendars.some(c => c.key === key)) }
    function without(list, keys) { return list.filter(k => !keys.includes(k)) }
    function set(calendars, offAccounts) {
        hiddenCalendars = calendars
        hiddenAccounts = offAccounts
    }

    function toggleAccount(key) {
        const keys = accounts.find(a => a.key === key)?.calendars.map(c => c.key) ?? []
        if (keys.some(k => !hidden.includes(k))) return set(hiddenCalendars, [...hiddenAccounts, key])
        // Each calendar was off by itself: the account comes back with all of them.
        const none = keys.every(k => hiddenCalendars.includes(k))
        set(none ? without(hiddenCalendars, keys) : hiddenCalendars, without(hiddenAccounts, [key]))
    }
    function toggleCalendar(key) {
        const owner = ownerOf(key)
        if (owner && isOff(owner)) return only(owner, key)
        set(hiddenCalendars.includes(key) ? without(hiddenCalendars, [key]) : [...hiddenCalendars, key], hiddenAccounts)
    }
    // Shows only this calendar of its account; when it is already the only one, all of them again.
    function showOnly(key) {
        const owner = ownerOf(key)
        if (!owner) return
        const keys = owner.calendars.map(c => c.key)
        const alone = !hidden.includes(key) && keys.every(k => k === key || hidden.includes(k))
        if (alone) set(without(hiddenCalendars, keys), hiddenAccounts)
        else only(owner, key)
    }
    function only(owner, key) {
        const keys = owner.calendars.map(c => c.key)
        set([...without(hiddenCalendars, keys), ...keys.filter(k => k !== key)], isOff(owner) ? without(hiddenAccounts, [owner.key]) : hiddenAccounts)
    }

    Settings {
        location: AppInfo.settingsFile
        category: "calendar"
        property string hiddenCalendars: "[]"
        property string hiddenAccounts: "[]"
        property string hidden: "[]"
        Component.onCompleted: {
            try {
                root.hiddenCalendars = JSON.parse(hiddenCalendars)
                root.hiddenAccounts = JSON.parse(hiddenAccounts)
                root.hiddenAtStart = JSON.parse(hidden)
            } catch (e) {}
            root.hiddenCalendarsChanged.connect(() => hiddenCalendars = JSON.stringify(root.hiddenCalendars))
            root.hiddenAccountsChanged.connect(() => hiddenAccounts = JSON.stringify(root.hiddenAccounts))
            root.hiddenTextChanged.connect(() => { if (root.accounts.length && !root.scope) hidden = root.hiddenText })
        }
    }
}
