#pragma once

#include "rust/cxx.h"

// The fork's additions to the translation packs (`crate::i18n::native`). GUI thread, after the
// QGuiApplication exists.

// `text` in the installed pack's `Native` context, or as it is.
rust::String hyperbox_app_translate(rust::Str text);

// The system's languages, best first, as BCP 47 tags (`fr-FR`, `fr`, `en-US`).
rust::Vec<rust::String> hyperbox_app_ui_languages();
