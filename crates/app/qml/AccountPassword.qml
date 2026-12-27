import QtQuick
import QtQuick.Layouts
import Hyperbox.Ui

// The password of an account that signs in with one (Settings › Accounts › account › Password).
// The field shows at once when the server needs the password (`expired`), else after "Change
// password". The owner checks the password that `submitted` gives and hands the result to
// `answered`: done, or why not (refused | offline | failed).
ColumnLayout {
    id: root

    required property real accountId
    property bool expired: false
    // "" | open | checking | refused | offline | failed
    property string step: ""
    readonly property bool checking: step === "checking"
    readonly property bool fieldShown: expired || step !== ""
    readonly property alias field: field
    readonly property alias submitButton: submitButton
    readonly property alias changeButton: changeButton

    signal submitted(string password)

    onAccountIdChanged: close()

    function close() {
        step = ""
        field.text = ""
    }
    function openField() {
        step = "open"
        Qt.callLater(focusField)
    }
    function focusField() {
        field.input.forceActiveFocus(Qt.OtherFocusReason)
    }
    function submit() {
        if (field.text === "" || checking) return
        step = "checking"
        submitted(field.text)
    }
    function answered(state) {
        if (!checking) return
        if (state === "done") {
            close()
            return
        }
        step = state
        Qt.callLater(focusField)
    }

    spacing: 8

    TextField {
        id: field
        visible: root.fieldShown
        Layout.preferredWidth: Theme.px(280)
        label: qsTr("Password")
        hideLabel: true
        placeholderText: qsTr("Password")
        echoMode: TextInput.Password
        readOnly: root.checking
        error: root.step === "refused" ? qsTr("The server did not accept this password.")
            : root.step === "offline" ? qsTr("Hyperbox could not reach the server. Check your connection, then try again.")
            : root.step === "failed" ? qsTr("Hyperbox could not check the password. Try again.") : ""
        onTextChanged: if (["refused", "offline", "failed"].includes(root.step)) root.step = "open"
        Connections {
            target: field.input
            function onAccepted() { root.submit() }
        }
        Keys.onShortcutOverride: event => event.accepted = event.key === Qt.Key_Escape && !root.checking && !root.expired
        Keys.onEscapePressed: event => {
            if (root.checking || root.expired) event.accepted = false
            else root.close()
        }
    }
    RowLayout {
        visible: root.fieldShown
        Layout.alignment: Qt.AlignRight
        spacing: 8
        Button {
            visible: !root.expired && !root.checking
            variant: "ghost"
            text: qsTr("Cancel")
            onClicked: root.close()
        }
        Button {
            id: submitButton
            variant: "primary"
            text: qsTr("Sign in")
            loading: root.checking
            loadingLabel: qsTr("Signing in…")
            onClicked: root.submit()
        }
    }
    Button {
        id: changeButton
        visible: !root.fieldShown
        Layout.alignment: Qt.AlignRight
        text: qsTr("Change password")
        onClicked: root.openField()
    }
}
