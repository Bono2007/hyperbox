import QtQuick
import QtTest
import Hyperbox
import Hyperbox.Ui
import "../../../ui/tests/support"
import "../../../ui/tests/support/reveal.js" as Scroll

// Run by crates/app/tests/qml.rs. Settings › Accounts › an IMAP account › Password: an account
// that must sign in shows the field at once; "Sign in" hands the typed password on, once; a
// refused one says so and can be typed again; a working one empties the field. An account that
// syncs shows "Change password", which opens the field, and Cancel closes it.
Item {
    id: test
    readonly property bool busy: driver.busy
    width: 760
    height: 900

    function check(ok, what) {
        if (!ok) console.error("FAIL: " + what)
    }
    function click(item) {
        check(item.visible && item.enabled, "clickable: " + item.text)
        Scroll.reveal(item)
        events.mouseClick(item, item.width / 2, item.height / 2, Qt.LeftButton, Qt.NoModifier, -1)
    }
    TestEvent { id: events }

    readonly property var imap: ({ id: 4, tone: 2, name: "Work", address: "someone@example.com",
        provider: "generic", signIn: "password", server: "imap.example.com · smtp.example.com", addresses: [] })
    property var sent: []

    AccountPage {
        id: page
        anchors.fill: parent
        account: test.imap
        accounts: [test.imap]
        signInExpired: true
        onChangePassword: password => test.sent.push(password)
    }
    readonly property var password: page.accountPassword

    StepDriver {
        id: driver
        windows: [test.Window.window]
        steps: [
            { what: "an account that must sign in shows the field", until: () => test.password.field.visible,
              then: () => {
                  check(!test.password.changeButton.visible, "no second step to the field")
                  test.click(test.password.submitButton)
                  check(test.sent.length === 0, "an empty password goes nowhere")
                  test.password.field.text = "wrong"
                  test.click(test.password.submitButton)
              } },
            { what: "the password is checked", until: () => test.sent.length === 1 && test.password.checking,
              then: () => {
                  check(test.sent[0] === "wrong", "the typed password goes on")
                  test.password.submit()
                  check(test.sent.length === 1, "it goes once")
                  page.fixAnswered("refused")
              } },
            { what: "a refused password says so", until: () => test.password.field.error === "The server did not accept this password.",
              then: () => {
                  test.password.field.text = "right"
                  check(test.password.field.error === "", "typing clears the error")
                  test.click(test.password.submitButton)
              } },
            { what: "another one is checked", until: () => test.sent.length === 2,
              then: () => {
                  page.signInExpired = false
                  page.fixAnswered("done")
              } },
            { what: "a working password closes the field", until: () => !test.password.field.visible && test.password.changeButton.visible,
              then: () => {
                  check(test.password.field.text === "", "the password does not stay in the field")
                  test.click(test.password.changeButton)
              } },
            { what: "Change password opens the field", until: () => test.password.field.visible && test.password.field.input.activeFocus,
              then: () => {
                  test.password.field.text = "typed"
                  page.account = Object.assign({}, test.imap, { id: 5 })
              } },
            { what: "another account starts empty", until: () => !test.password.field.visible,
              then: () => check(test.password.field.text === "", "the typed password does not follow") }
        ]
    }
}
