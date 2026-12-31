import QtQuick
import QtTest
import Hyperbox
import Hyperbox.Ui
import "../../../ui/tests/support"

// Run by crates/app/tests/qml.rs. The signature block goes with the keys, on the mail engine with
// real clicks and keys. In a new message a click on the block gives it the focus and Delete removes
// it; the text stays, and the toast's Undo puts it back. Select all shows the
// block selected: Backspace then removes the text and the block, also with no text, but not after
// another key or a click. Backspace in the text alone never removes it. In a reply the same keys
// remove its block, and the open thread stays.
Item {
    id: test
    readonly property bool busy: driver.busy

    readonly property var compose: shell.compose
    readonly property var sheet: compose.sheet
    readonly property var toast: compose.toast
    readonly property var reply: compose.replyEditor
    readonly property var gmail: JSON.parse(MailService.accountsJson).find(a => a.address === "sam@example.com") ?? null
    property int updates: 0
    property real opened: -1
    property int threads: 0

    function check(ok, what) {
        if (!ok) console.error("FAIL: " + what)
    }
    function key(k, modifiers) {
        events.keyClick(k, modifiers ?? Qt.NoModifier, -1)
    }
    function click(item) {
        events.mouseClick(item, item.width / 2, item.height / 2, Qt.LeftButton, Qt.NoModifier, -1)
    }
    function text(editor) {
        return editor.getText(0, editor.length).replace(/[\u2028\u2029]/g, "\n")
    }
    function shows(host) { return !!host.signatureItem && host.signatureItem.preview.ready && host.signatureItem.height > 16 }
    TestEvent { id: events }

    Connections {
        target: MailService
        function onAccountUpdated(account, error) {
            test.check(error === "", "the account saved: " + error)
            test.updates += 1
        }
    }

    Item {
        width: 1280
        height: 800
        AppShell { id: shell; anchors.fill: parent }
    }
    QtObject {
        id: fakeWindow
        signal closing(var close)
        function close() {}
    }
    Component.onCompleted: shell.compose.window = fakeWindow

    StepDriver {
        id: driver
        timeout: 4000
        steps: [
            { what: "the first thread opens", until: () => shell.thread && shell.thread.subject === "Flight change for Friday" && test.gmail,
              then: () => {
                  test.opened = shell.currentThread
                  test.threads = shell.threads.threadCount
                  MailService.saveSignature(test.gmail.id, "sam@example.com", JSON.stringify({ html: "<p>Sam</p>", forNew: true, forReplies: true, aboveQuote: true }))
              } },
            { what: "the account has its signature", until: () => test.updates === 1,
              then: () => key(Qt.Key_C) },
            { what: "a new message shows the block", until: () => sheet.opened && shows(sheet),
              then: () => {
                  sheet.bodyEditor.forceActiveFocus()
                  sheet.bodyEditor.insert(0, "See you")
                  key(Qt.Key_Backspace)
                  check(text(sheet.bodyEditor) === "See yo" && sheet.signatureItem !== null, "Backspace in the text is the text's: " + text(sheet.bodyEditor))
                  click(sheet.signatureItem)
              } },
            { what: "a click gives the block the focus and shows its bar", until: () => sheet.signatureItem.activeFocus && sheet.signatureItem.barShown,
              then: () => key(Qt.Key_Delete) },
            { what: "Delete removes the block", until: () => !sheet.signatureItem && toast.visible,
              then: () => {
                  check(toast.message === "Signature removed" && toast.action === "Undo", "a toast with Undo: " + toast.message)
                  check(compose.sheetState.signatureOff, "this message keeps no signature")
                  check(text(sheet.bodyEditor) === "See yo", "the text stays: " + text(sheet.bodyEditor))
                  check(sheet.bodyEditor.activeFocus, "the text has the focus")
                  toast.actionClicked()
              } },
            { what: "Undo puts it back", until: () => shows(sheet),
              then: () => {
                  sheet.bodyEditor.forceActiveFocus()
                  key(Qt.Key_A, Qt.ControlModifier)
                  check(sheet.bodyEditor.selectedText === "See yo" && sheet.signatureItem.selected, "Select all selects the text and the block")
                  key(Qt.Key_Right)
                  check(!sheet.signatureItem.selected, "another key ends it")
                  key(Qt.Key_A, Qt.ControlModifier)
                  events.mouseClick(sheet.bodyEditor, 4, 4, Qt.LeftButton, Qt.NoModifier, -1)
                  check(!sheet.signatureItem.selected, "a click in the text ends it")
                  key(Qt.Key_A, Qt.ControlModifier)
                  key(Qt.Key_X)
                  check(text(sheet.bodyEditor) === "x" && sheet.signatureItem !== null, "a letter replaces the text alone: " + text(sheet.bodyEditor))
                  key(Qt.Key_A, Qt.ControlModifier)
                  key(Qt.Key_Backspace)
              } },
            { what: "Select all, then Backspace, removes the text and the block", until: () => !sheet.signatureItem && text(sheet.bodyEditor) === "" && toast.visible,
              then: () => {
                  check(sheet.bodyEditor.activeFocus, "the text keeps the focus")
                  toast.actionClicked()
              } },
            { what: "Undo puts it back again", until: () => shows(sheet),
              then: () => {
                  sheet.bodyEditor.forceActiveFocus()
                  key(Qt.Key_Backspace)
                  check(sheet.signatureItem !== null, "Backspace in an empty text leaves the block")
                  key(Qt.Key_A, Qt.ControlModifier)
                  check(sheet.signatureItem.selected, "with no text, Select all selects the block")
                  key(Qt.Key_Delete)
              } },
            { what: "with no text, Select all and Delete remove the block", until: () => !sheet.signatureItem,
              then: () => sheet.close() },
            { what: "the sheet closes", until: () => !sheet.visible,
              then: () => toast.dismiss() },
            { what: "the toast closes", until: () => !toast.visible,
              then: () => key(Qt.Key_R) },
            { what: "a reply shows the block", until: () => compose.replying && reply.editor.activeFocus && shows(reply),
              then: () => {
                  reply.editor.insert(0, "Sure.")
                  click(reply.signatureItem)
              } },
            { what: "a click gives the reply's block the focus", until: () => reply.signatureItem.activeFocus,
              then: () => key(Qt.Key_Delete) },
            { what: "Delete removes the reply's block", until: () => !reply.signatureItem && toast.visible,
              then: () => {
                  check(text(reply.editor) === "Sure." && reply.editor.activeFocus, "the reply keeps its text and the focus: " + text(reply.editor))
                  check(shell.currentThread === test.opened && shell.threads.threadCount === test.threads, "the thread stays")
                  toast.actionClicked()
              } },
            { what: "Undo puts the reply's block back", until: () => shows(reply),
              then: () => {
                  reply.editor.forceActiveFocus()
                  key(Qt.Key_A, Qt.ControlModifier)
                  key(Qt.Key_Backspace)
              } },
            { what: "Select all, then Backspace, empties the reply", until: () => !reply.signatureItem && text(reply.editor) === "",
              then: () => {
                  check(compose.replying && shell.currentThread === test.opened, "the reply and its thread stay open")
                  toast.dismiss()
                  key(Qt.Key_Escape)
              } },
            { what: "the reply closes", until: () => !compose.replying }
        ]
    }
}
