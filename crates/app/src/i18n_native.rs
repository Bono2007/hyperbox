//! The fork's additions to the translation packs: the words that Rust makes, and the system's
//! language when the settings name none.

#[cxx_qt::bridge]
mod ffi {
    unsafe extern "C++" {
        include!("i18n_native.h");
        /// `text` from the pack's `Native` context, or as it is.
        fn hyperbox_app_translate(text: &str) -> String;
        /// The system's languages, best first, as BCP 47 tags (`fr-FR`, `fr`, `en-US`).
        fn hyperbox_app_ui_languages() -> Vec<String>;
    }
}

/// A word that Rust makes, in the chosen language; English with no pack. Add each word to
/// `nativeWords` in `cpp/i18n_native.cpp`, where `tools/i18n.py update` finds it.
pub fn tr(text: &str) -> String {
    ffi::hyperbox_app_translate(text)
}

/// The pack of the system's first language that has one, or an empty string for English.
pub(super) fn system_language(packs: &[(&str, &[u8])]) -> String {
    let has = |name: &str| packs.iter().any(|(pack, _)| *pack == name);
    pick(&ffi::hyperbox_app_ui_languages(), has).unwrap_or_default()
}

/// The first wanted language with a pack: its exact name (`pt-BR` → `pt_BR`), else its language
/// alone (`fr-CA` → `fr`). English is the source, so it ends the search.
fn pick(wanted: &[String], has: impl Fn(&str) -> bool) -> Option<String> {
    for tag in wanted {
        let name = tag.replace('-', "_");
        let language = name.split('_').next().unwrap_or_default().to_owned();
        if language == "en" {
            return None;
        }
        if let Some(found) = [name, language].into_iter().find(|n| has(n)) {
            return Some(found);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn picked(tags: &[&str], packs: &[&str]) -> Option<String> {
        let tags: Vec<String> = tags.iter().map(|t| (*t).to_owned()).collect();
        pick(&tags, |name| packs.contains(&name))
    }

    #[test]
    fn a_word_with_no_pack_stays_english() {
        for word in ["Inbox", "to %1", "Syncing…", ""] {
            assert_eq!(tr(word), word);
        }
    }

    #[test]
    fn the_first_language_with_a_pack_wins() {
        assert_eq!(picked(&["fr-FR"], &["es", "fr"]), Some("fr".into()));
        assert_eq!(picked(&["de-DE", "fr-CA"], &["fr"]), Some("fr".into()));
        assert_eq!(picked(&["pt-BR"], &["pt", "pt_BR"]), Some("pt_BR".into()));
        assert_eq!(picked(&["de", "it"], &["fr"]), None);
        assert_eq!(picked(&["", "fr"], &["fr"]), Some("fr".into()));
    }

    #[test]
    fn english_before_a_pack_keeps_english() {
        assert_eq!(picked(&["en-US", "fr"], &["fr"]), None);
        assert_eq!(picked(&["fr", "en-US"], &["fr"]), Some("fr".into()));
    }
}
