import QtQuick
import QtTest
import Hyperbox
import Hyperbox.Ui
import "../../../ui/tests/support"
import "../../../ui/tests/support/reveal.js" as Scroll

// Run by crates/app/tests/qml.rs. Settings › Accounts › a CalDAV account › Calendars: the row
// shows only where the account can choose; the dialog waits for the list, a failure offers to try
// again, a search finds a name without its accents, a click checks a calendar and keeps the
// checked ones that the search hides, Save hands the ids on, and null once every one is checked.
Item {
    id: test
    readonly property bool busy: driver.busy
    width: 760
    height: 900

    function check(ok, what) {
        if (!ok) console.error("FAIL: " + what)
    }
    function findBy(item, match) {
        for (const c of item.children) {
            if (c.visible && match(c)) return c
            const found = findBy(c, match)
            if (found) return found
        }
        return null
    }
    function click(item) {
        check(item !== null, "a control to click")
        if (item) events.mouseClick(item, item.width / 2, item.height / 2, Qt.LeftButton, Qt.NoModifier, -1)
    }
    function row(name) {
        return findBy(chooser.rows.contentItem, c => c.name === name && c.box !== undefined)
    }
    function button(text) {
        return findBy(chooser.contentItem, c => c.variant !== undefined && c.text === text)
    }
    function names() {
        return JSON.stringify(chooser.shown.map(c => c.name))
    }
    function choose() {
        return findBy(page, c => c.objectName === "chooseCalendars")
    }
    TestEvent { id: events }

    readonly property var plain: ({ id: 4, tone: 2, name: "Work", address: "someone@example.com",
        provider: "generic", signIn: "password", server: "imap.example.com · smtp.example.com", addresses: [] })
    readonly property var list: [
        { id: "/cal/mine/", name: "Mine", writable: true, chosen: true },
        { id: "/cal/c/", name: "Cécilia", writable: false, chosen: false },
        { id: "/cal/p/", name: "Pierre", writable: false, chosen: false }
    ]
    property int asked: 0
    property var saved: []

    AccountPage {
        id: page
        anchors.fill: parent
        account: test.plain
        accounts: [test.plain]
        onCalendarsClicked: chooser.start("Work")
    }
    CalendarChooser {
        id: chooser
        onRequested: test.asked += 1
        onChosen: ids => test.saved.push(ids)
    }

    StepDriver {
        id: driver
        windows: [test.Window.window]
        steps: [
            { what: "no row for an account that cannot choose", until: () => page.width > 0,
              then: () => {
                  check(test.choose() === null, "the row shows")
                  page.account = Object.assign({}, test.plain, { calendarPicker: true })
              } },
            { what: "the row shows", until: () => test.choose() !== null,
              then: () => {
                  Scroll.reveal(test.choose())
                  test.click(test.choose())
              } },
            { what: "the dialog asks for the list", until: () => chooser.opened && test.asked === 1,
              then: () => {
                  check(chooser.busy, "Save waits for the list")
                  chooser.found({ error: "offline" })
              } },
            { what: "a failure offers to try again", until: () => test.button("Try again") !== null && !chooser.busy,
              then: () => test.click(test.button("Try again")) },
            { what: "it asks again", until: () => test.asked === 2,
              then: () => chooser.found({ calendars: test.list }) },
            { what: "the calendars show", until: () => test.row("Pierre") !== null,
              then: () => {
                  check(test.row("Mine").on && !test.row("Pierre").on, "the chosen one is checked")
                  chooser.search.text = "cecilia"
              } },
            { what: "a search needs no accents", until: () => test.names() === '["Cécilia"]' && test.row("Cécilia") !== null,
              then: () => test.click(test.row("Cécilia").box) },
            { what: "a click checks it", until: () => test.row("Cécilia").on,
              then: () => test.click(test.button("Save")) },
            { what: "Save hands on both", until: () => test.saved.length === 1,
              then: () => {
                  check(JSON.stringify(test.saved[0]) === '["/cal/mine/","/cal/c/"]', "got " + JSON.stringify(test.saved[0]))
                  check(chooser.opened && chooser.busy, "it stays open until the change is saved")
                  chooser.saving = false
                  chooser.search.text = ""
              } },
            { what: "every calendar again", until: () => chooser.shown.length === 3 && test.row("Pierre") !== null,
              then: () => test.click(test.row("Pierre").box) },
            { what: "all are checked", until: () => chooser.count === 3,
              then: () => test.click(test.button("Save")) },
            { what: "every one is no choice", until: () => test.saved.length === 2,
              then: () => check(test.saved[1] === null, "got " + JSON.stringify(test.saved[1])) }
        ]
    }
}
