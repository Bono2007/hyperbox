import QtQuick
import QtQuick.Layouts
import QtQuick.Templates as T
import Hyperbox.Ui

// Settings › Accounts › a CalDAV account › Calendars › "Choose…": every calendar on the server
// with a check box, the chosen ones first, and a search by name (accents do not matter). The
// owner asks for the list on `requested()`, gives the answer to `found(answer)`
// (MailService.serverCalendarsFound), and saves on `chosen(ids)`: null for every calendar.
Dialog {
    id: root

    property string accountName
    property var calendars: []
    // The checked calendars, by id.
    property var checkedIds: ({})
    // "" | offline | auth | failed
    property string error
    property bool loading: false
    property bool saving: false

    signal requested()
    signal chosen(var ids)

    readonly property int count: calendars.filter(c => checkedIds[c.id]).length
    readonly property var shown: {
        const wanted = plain(search.text.trim())
        return wanted === "" ? calendars : calendars.filter(c => plain(c.name).includes(wanted))
    }
    readonly property alias search: search
    readonly property alias rows: rows

    function plain(text) {
        return text.normalize("NFD").replace(/[\u0300-\u036f]/g, "").toLowerCase()
    }
    function load() {
        calendars = []
        checkedIds = {}
        error = ""
        saving = false
        loading = true
        requested()
    }
    function start(name) {
        accountName = name
        search.text = ""
        load()
        open()
    }
    function found(answer) {
        if (!loading) return
        loading = false
        error = answer.error ?? ""
        const list = answer.calendars ?? []
        const checked = {}
        for (const c of list) if (c.chosen) checked[c.id] = true
        checkedIds = checked
        calendars = list
    }
    function toggle(id) {
        if (saving) return
        checkedIds = Object.assign({}, checkedIds, { [id]: !checkedIds[id] })
    }

    title: qsTr("Choose calendars")
    body: qsTr("Hyperbox syncs the checked calendars of %1. The others stay on the server.").arg(accountName)
    cardWidth: 480
    enterConfirms: false
    closeOnConfirm: false
    busy: loading || saving
    busyText: loading ? qsTr("Loading…") : qsTr("Saving…")
    confirmText: error !== "" ? qsTr("Try again") : qsTr("Save")
    onOpened: search.input.forceActiveFocus()
    onAccepted: {
        if (error !== "") {
            load()
            return
        }
        saving = true
        chosen(count === calendars.length ? null : calendars.filter(c => checkedIds[c.id]).map(c => c.id))
    }

    fields: [
        SearchField {
            id: search
            Layout.fillWidth: true
            placeholderText: qsTr("Search calendars")
        },
        // One height in every state, so the dialog does not jump.
        Item {
            Layout.fillWidth: true
            Layout.preferredHeight: Theme.px(Math.max(108, Math.min(324, (root.parent?.height ?? 720) - 300)))

            ListView {
                id: rows
                anchors.fill: parent
                clip: true
                boundsBehavior: Flickable.StopAtBounds
                // Tab reaches the rows out of view too.
                cacheBuffer: 10000
                model: root.shown
                Accessible.role: Accessible.List
                Accessible.name: root.title
                delegate: ImportRow {
                    id: row
                    required property var modelData
                    required property int index
                    readonly property bool focused: box.activeFocus
                    width: ListView.view.width
                    name: modelData.name
                    meta: modelData.writable ? "" : qsTr("Read only")
                    on: root.checkedIds[modelData.id] === true
                    onToggled: root.toggle(modelData.id)
                    onFocusedChanged: if (focused) rows.positionViewAtIndex(index, ListView.Contain)
                }
                WheelScroller { id: scroller; flickable: rows }
                T.ScrollBar.vertical: ScrollBar { scrolling: scroller.scrolling }
            }
            Label {
                objectName: "calendarChooserState"
                anchors.centerIn: parent
                width: parent.width
                horizontalAlignment: Text.AlignHCenter
                wrapMode: Text.WordWrap
                style: Theme.text.row
                color: Theme.fgMuted
                visible: text !== ""
                text: root.loading ? qsTr("Loading…")
                    : root.error === "offline" ? qsTr("Hyperbox could not reach the server. Check your connection, then try again.")
                    : root.error === "auth" ? qsTr("The server did not accept the password of this account.")
                    : root.error !== "" ? qsTr("Hyperbox could not read the calendars. Try again.")
                    : root.calendars.length === 0 ? qsTr("The server has no calendars for this account.")
                    : root.shown.length === 0 ? qsTr("No calendar matches your search.") : ""
            }
        },
        Label {
            style: Theme.text.caption
            color: Theme.fgMuted
            opacity: root.calendars.length > 0 ? 1 : 0
            text: qsTr("%1 of %2 checked").arg(root.count).arg(root.calendars.length)
        }
    ]
}
