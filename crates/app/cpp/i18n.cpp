#include "i18n.h"

#include <QtCore/QCoreApplication>
#include <QtCore/QLocale>
#include <QtCore/QSettings>
#include <QtCore/QTranslator>

#include <limits>
#include <memory>

namespace {

// The words that Rust makes (`crate::i18n::tr`): lupdate reads them here, as it reads no Rust.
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

// The app owns each translator, so it lives until the app ends.
bool install(std::unique_ptr<QTranslator> translator)
{
    auto *app = QCoreApplication::instance();
    if (!app || !QCoreApplication::installTranslator(translator.get()))
        return false;
    translator.release()->setParent(app);
    return true;
}

}

bool hyperbox_app_install_translation(rust::Slice<const std::uint8_t> data)
{
    if (data.size() > std::size_t(std::numeric_limits<int>::max()))
        return false;
    auto translator = std::make_unique<QTranslator>();
    if (!translator->load(data.data(), int(data.size())))
        return false;
    return install(std::move(translator));
}

bool hyperbox_app_install_translation_file(const QString &path)
{
    auto translator = std::make_unique<QTranslator>();
    if (!translator->load(path))
        return false;
    return install(std::move(translator));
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

rust::String hyperbox_app_language_setting(const QString &settingsFile)
{
    const QSettings settings(settingsFile, QSettings::IniFormat);
    return rust::String(settings.value(QStringLiteral("general/language")).toString().toStdString());
}

void hyperbox_app_set_default_locale(const QString &tag)
{
    QLocale::setDefault(QLocale(tag));
}
