use serde::Deserialize;
use std::collections::HashMap;
use std::sync::OnceLock;

const EN: &str = include_str!("../../public/_locales/en/messages.json");
const ES: &str = include_str!("../../public/_locales/es/messages.json");
const DESKTOP_EN: &str = include_str!("../ui/locales/en.json");
const DESKTOP_ES: &str = include_str!("../ui/locales/es.json");

type Catalog = HashMap<String, String>;

#[derive(Deserialize)]
struct Message {
    message: String,
}

fn merge(sources: &[&str]) -> Catalog {
    sources
        .iter()
        .flat_map(|source| {
            serde_json::from_str::<HashMap<String, Message>>(source)
                .expect("the locale files are valid")
        })
        .map(|(key, Message { message })| (key, message))
        .collect()
}

// Like ui/browser.ts: a language without a key falls back to English, and the desktop app's own lines win over the extension's.
fn catalog(spanish: bool) -> &'static Catalog {
    static ENGLISH: OnceLock<Catalog> = OnceLock::new();
    static SPANISH: OnceLock<Catalog> = OnceLock::new();
    match spanish {
        true => SPANISH.get_or_init(|| merge(&[EN, DESKTOP_EN, ES, DESKTOP_ES])),
        false => ENGLISH.get_or_init(|| merge(&[EN, DESKTOP_EN])),
    }
}

pub fn message_for(locale: &str, key: &str) -> String {
    catalog(locale.to_ascii_lowercase().starts_with("es"))
        .get(key)
        .cloned()
        .unwrap_or_default()
}

pub fn message(key: &str) -> String {
    message_for(
        &sys_locale::get_locale().unwrap_or_else(|| "en".into()),
        key,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const DESKTOP_KEYS: [&str; 8] = [
        "commandPick",
        "commandSelection",
        "commandVisible",
        "commandPage",
        "commandToggle",
        "libraryTitle",
        "quit",
        "screen",
    ];

    #[test]
    fn every_desktop_line_is_translated() {
        assert!(["en-US", "es-AR"].iter().all(|locale| {
            DESKTOP_KEYS
                .iter()
                .all(|key| !message_for(locale, key).is_empty())
        }));
    }

    #[test]
    fn desktop_lines_win_over_the_extension() {
        assert_eq!(message_for("en-US", "commandPage"), "Capture a window");
        assert_eq!(message_for("es-AR", "commandPage"), "Capturar una ventana");
        assert_eq!(message_for("en-US", "quit"), "Quit Pointshot");
        assert_eq!(message_for("es-AR", "quit"), "Salir de Pointshot");
    }

    #[test]
    fn the_language_ignores_region_and_case() {
        assert_eq!(message_for("es-AR", "libraryTitle"), "Biblioteca");
        assert_eq!(message_for("ES", "libraryTitle"), "Biblioteca");
        assert_eq!(message_for("fr-FR", "libraryTitle"), "Library");
    }
}
