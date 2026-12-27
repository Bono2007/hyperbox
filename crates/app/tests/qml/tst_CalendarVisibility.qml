import QtQuick
import QtTest
import Hyperbox
import Hyperbox.Ui
import "../../../ui/tests/support"

// The check of an account in the calendar panel: it hides and shows the account's calendars, keeps
// the choice of each calendar, and both choices come back after a restart.
Item {
    id: test
    readonly property bool busy: driver.busy
    readonly property date day: new Date(2026, 10, 12, 12)
    readonly property var accounts: ["A", "B"].map((name, i) => ({
        key: "a:" + (i + 1), name: "Account " + name, tone: i + 1,
        calendars: ["Home", "Work"].map((c, n) => ({ name: c + " " + name, key: "c:" + name + n, shade: n + 1 }))
    }))
    property var later: null
    property real savedAt: 0
    TestEvent { id: input }
    CalendarPalette { id: colors }
    CalendarVisibility { id: seen; accounts: test.accounts }
    Component { id: again; CalendarVisibility {} }
    CalendarWeekSidebar {
        id: side
        width: 275; height: 650
        rangeStart: test.day; focusDate: test.day; today: test.day; viewMode: "week"
        busyDays: []; firstDay: 0; scope: ""; paletteData: colors
        accounts: test.accounts
        hiddenCalendars: seen.hidden
        openGroups: ["a:1"]
        onCalendarToggled: key => seen.toggleCalendar(key)
        onAccountToggled: key => seen.toggleAccount(key)
    }
    function find(item, predicate) {
        if (predicate(item)) return item
        for (const child of item.children) {
            const result = find(child, predicate)
            if (result) return result
        }
        return null
    }
    function box(name) { return find(side, i => i.visible && i.shownOn !== undefined && i.text.includes(name)) }
    function click(name) {
        const b = box(name)
        input.mouseClick(b, b.width / 2, b.height / 2, Qt.LeftButton, Qt.NoModifier, -1)
    }
    function hidden(keys) { return JSON.stringify([...seen.hidden].sort()) === JSON.stringify(keys) }
    function check(value, message) { if (!value) driver.fail("calendar visibility: " + message + " " + JSON.stringify(seen.hidden)) }

    // Every sequence of clicks: a click on an account always turns it, and the other account
    // never changes.
    function property() {
        const all = ["c:B0", "c:B1"]
        const steps = [() => seen.toggleAccount("a:2"), () => seen.toggleCalendar("c:B0"),
                       () => seen.toggleCalendar("c:B1"), () => seen.showOnly("c:B0")]
        for (let n = 0; n < 1024; n++) {
            seen.hiddenAccounts = []
            seen.hiddenCalendars = ["c:A1"]
            for (let k = 0, rest = n; k < 5; k++, rest >>= 2) {
                const before = seen.hidden
                const some = all.some(c => !before.includes(c))
                steps[rest & 3]()
                const now = seen.hidden
                const shown = all.filter(c => !now.includes(c))
                const what = "sequence " + n + " step " + k
                if (now.includes("c:A0") || !now.includes("c:A1")) return what + ": the other account changed"
                if (new Set(now).size !== now.length) return what + ": a calendar is hidden twice"
                if ((rest & 3) === 0 && (shown.length > 0) === some) return what + ": the account did not turn"
                const one = ["", "c:B0", "c:B1"][rest & 3]
                if (one && now.includes(one) === before.includes(one)) return what + ": the calendar did not turn"
                if ((rest & 3) === 3 && now.includes("c:B0")) return what + ": the only calendar is hidden"
            }
        }
        return ""
    }

    StepDriver {
        id: driver
        interval: 16
        timeout: 4000
        steps: [
            { what: "each account has a check", until: () => !!test.box("Account A") && !!test.box("Account B") && !!test.box("Work A"),
              then: () => {
                  check(test.box("Account A").checked && !test.box("Account A").mixed, "an account with all its calendars is on")
                  test.click("Work A")
              } },
            { what: "one calendar is off", until: () => test.hidden(["c:A1"]),
              then: () => {
                  check(test.box("Account A").mixed, "an account with some calendars is mixed")
                  test.click("Account A")
              } },
            { what: "the account is off", until: () => test.hidden(["c:A0", "c:A1"]),
              then: () => {
                  check(!test.box("Account A").shownOn && !test.box("Home A").checked, "its checks are off")
                  check(side.openGroups.length === 1, "the check does not close the group")
                  test.click("Account A")
              } },
            { what: "the account is on, with the choice from before", until: () => test.hidden(["c:A1"]),
              then: () => test.click("Account A") },
            { what: "the account is off again", until: () => test.hidden(["c:A0", "c:A1"]),
              then: () => test.click("Work A") },
            { what: "one calendar of an account that is off shows alone", until: () => test.hidden(["c:A0"]),
              then: () => {
                  seen.toggleAccount("a:2")
                  seen.scope = "a:2"
                  check(test.hidden(["c:A0"]), "the account that is chosen shows, off or not")
                  seen.toggleCalendar("c:B1")
                  check(test.hidden(["c:A0", "c:B1"]), "its calendars turn one by one")
                  seen.scope = ""
                  check(test.hidden(["c:A0", "c:B0", "c:B1"]), "it is off again for all accounts")
                  const fault = test.property()
                  check(fault === "", fault)
                  seen.hiddenCalendars = ["c:A1"]
                  seen.hiddenAccounts = ["a:2"]
                  test.savedAt = Date.now()
              } },
            // Settings writes its file 500 ms after a change.
            { what: "the choices are saved", until: () => Date.now() - test.savedAt > 900,
              then: () => {
                  test.later = again.createObject(test)
                  check(JSON.stringify([...test.later.hidden].sort()) === '["c:A1","c:B0","c:B1"]',
                        "the first page after a restart is right: " + JSON.stringify(test.later.hidden))
                  test.later.accounts = test.accounts
                  check(JSON.stringify([...test.later.hidden].sort()) === '["c:A1","c:B0","c:B1"]',
                        "the choices come back after a restart: " + JSON.stringify(test.later.hidden))
                  test.later.toggleAccount("a:2")
                  check(JSON.stringify(test.later.hidden) === '["c:A1"]', "the account comes back on after a restart")
              } },
        ]
    }
}
