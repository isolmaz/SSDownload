//! The file types and sites of the browser takeover in the Settings window.

use super::super::*;
use super::{command, settings_kind, with_dialog};

/// Runs `body` on the fields of the advanced Settings window.
fn on_settings(body: impl FnOnce(&HiddenSettings) + Send) {
    with_dialog(
        || settings_kind(UiMode::Advanced),
        settings_width(),
        settings_logical_height(modern(), false) + SETTINGS_FRAME,
        |dialog| {
            let DialogKind::Settings(f) = dialog.kind() else {
                unreachable!()
            };
            unsafe { set_text(f.dir, &std::env::temp_dir().to_string_lossy()) };
            body(&HiddenSettings {
                fields: f,
                restore: &|| command(dialog, S_TAKEOVER_DEFAULT),
            });
        },
    );
}

struct HiddenSettings<'a> {
    fields: &'a SettingsFields,
    /// Presses the button that brings the default file types back.
    restore: &'a dyn Fn(),
}

impl HiddenSettings<'_> {
    /// What Save would store now.
    unsafe fn current(&self) -> Settings {
        collect_settings(self.fields).unwrap_or_else(|(error, _)| panic!("{error}"))
    }

    /// What Save would store with these lists, or the field it refuses.
    unsafe fn saved(&self, types: &str, sites: &str) -> std::result::Result<Settings, HWND> {
        set_text(self.fields.takeover_types, types);
        set_text(self.fields.takeover_sites, sites);
        collect_settings(self.fields).map_err(|(error, field)| {
            assert!(!error.is_empty());
            field
        })
    }
}

#[test]
fn the_takeover_lists_are_read_as_people_write_them() {
    on_settings(|window| unsafe {
        let saved = window
            .saved(
                " .TS, *.zip;zip  mkv ",
                "*.Bank.example, b\u{fc}cher.example [::1]",
            )
            .unwrap();
        assert_eq!(saved.takeover_extensions, ["ts", "zip", "mkv"]);
        assert_eq!(
            saved.takeover_excluded_hosts,
            ["bank.example", "b\u{fc}cher.example", "[::1]"]
        );
        assert!(window
            .saved("zip", "")
            .unwrap()
            .takeover_excluded_hosts
            .is_empty());
    });
}

#[test]
fn an_unchanged_settings_window_keeps_the_default_types_and_its_button_brings_them_back() {
    on_settings(|window| unsafe {
        let defaults = Settings::default().takeover_extensions;
        let untouched = window.current();
        assert_eq!(untouched.takeover_extensions, defaults);
        assert!(untouched.takeover_excluded_hosts.is_empty());

        assert_eq!(window.saved("ts", "").unwrap().takeover_extensions, ["ts"]);
        (window.restore)();
        assert_eq!(window.current().takeover_extensions, defaults);
    });
}

#[test]
fn a_wrong_entry_is_refused_at_its_own_field() {
    on_settings(|window| unsafe {
        let (types, sites) = (window.fields.takeover_types, window.fields.takeover_sites);
        for (typed_types, typed_sites, field) in [
            ("", "", types),
            ("zip tar.gz", "", types),
            ("zip", "https://bank.example/account", sites),
            ("zip", "bank.example:443", sites),
        ] {
            let refused = window.saved(typed_types, typed_sites).err();
            assert_eq!(refused, Some(field), "{typed_types:?} {typed_sites:?}");
        }
    });
}
