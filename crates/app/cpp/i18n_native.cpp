#include "i18n_native.h"

#include <QtCore/QCoreApplication>
#include <QtCore/QLocale>

namespace {

// The words that Rust makes (`crate::i18n::native::tr`): lupdate reads them here, as it reads no Rust.
[[maybe_unused]] const char *const nativeWords[] = {
    QT_TRANSLATE_NOOP("Native", "Inbox"),
    QT_TRANSLATE_NOOP("Native", "Starred"),
    QT_TRANSLATE_NOOP("Native", "Sent"),
    QT_TRANSLATE_NOOP("Native", "Drafts"),
    QT_TRANSLATE_NOOP("Native", "Archive"),
    QT_TRANSLATE_NOOP("Native", "Spam"),
    QT_TRANSLATE_NOOP("Native", "Trash"),
    QT_TRANSLATE_NOOP("Native", "You"),
    QT_TRANSLATE_NOOP("Native", "you"),
    QT_TRANSLATE_NOOP("Native", "to %1"),
    QT_TRANSLATE_NOOP("Native", "Synced just now"),
    QT_TRANSLATE_NOOP("Native", "Syncing…"),
    QT_TRANSLATE_NOOP("Native", "Offline"),
    QT_TRANSLATE_NOOP("Native", "Sync failed"),
    QT_TRANSLATE_NOOP("Native", "Sign-in needed"),
    QT_TRANSLATE_NOOP("Native", "Waiting for the server"),
    QT_TRANSLATE_NOOP("Native", "%1 asked Hyperbox to wait."),
    QT_TRANSLATE_NOOP("Native", "%1 is busy."),
    QT_TRANSLATE_NOOP("Native", "Offline. Changes will sync when you reconnect."),
    QT_TRANSLATE_NOOP("Native", "Sign in to %1 again."),
    QT_TRANSLATE_NOOP("Native", "%1 could not sync."),
};

}

rust::String hyperbox_app_translate(rust::Str text)
{
    const QByteArray source(text.data(), qsizetype(text.size()));
    return rust::String(QCoreApplication::translate("Native", source.constData()).toStdString());
}

rust::Vec<rust::String> hyperbox_app_ui_languages()
{
    rust::Vec<rust::String> languages;
    for (const QString &language : QLocale::system().uiLanguages())
        languages.push_back(rust::String(language.toStdString()));
    return languages;
}
