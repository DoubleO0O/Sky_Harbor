//! GTK 4.24.2 allocates a fresh named accent value whenever it resolves
//! the default icon palette. Reuse the same color in this process only.
use gtk::{gdk, prelude::*};

const ACCENT: &str = "gtk-accent-color";

fn affected(runtime: (u32, u32, u32)) -> bool {
    runtime == (4, 24, 2)
}

fn rule(color: Option<gdk::RGBA>) -> String {
    let Some(c) = color else {
        return String::new();
    };
    let rgba = [c.red(), c.green(), c.blue(), c.alpha()];
    if !rgba.iter().all(|v| (0.0..=1.0).contains(v)) {
        return String::new();
    }
    // RGBA::to_string rounds RGB channels to 8 bits.
    let [r, g, b, a] = rgba;
    format!("@define-color accent_color color(srgb {r} {g} {b} / {a});")
}

fn refresh(settings: &gtk::Settings, provider: &gtk::CssProvider) {
    provider.load_from_string(&rule(settings.property(ACCENT)));
}

pub(super) fn install(display: &gdk::Display) {
    if !affected((
        gtk::major_version(),
        gtk::minor_version(),
        gtk::micro_version(),
    )) {
        return;
    }
    let settings = gtk::Settings::for_display(display);
    if settings
        .find_property(ACCENT)
        .is_none_or(|p| p.value_type() != gdk::RGBA::static_type())
    {
        return;
    }
    let provider = gtk::CssProvider::new();
    refresh(&settings, &provider);
    // Stay directly above the setting, below application and user rules.
    gtk::style_context_add_provider_for_display(
        display,
        &provider,
        gtk::STYLE_PROVIDER_PRIORITY_SETTINGS + 1,
    );
    let weak = provider.downgrade();
    settings.connect_notify_local(Some(ACCENT), move |settings, _| {
        if let Some(provider) = weak.upgrade() {
            refresh(settings, &provider);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scoped_to_the_measured_version_and_valid_srgb() {
        assert!(affected((4, 24, 2)));
        for version in [(4, 12, 0), (4, 24, 1), (4, 24, 3), (4, 26, 0), (5, 24, 2)] {
            assert!(!affected(version));
        }
        assert!(rule(None).is_empty());
        for channel in [-0.01, f32::NAN, f32::INFINITY, 1.5] {
            assert!(rule(Some(gdk::RGBA::new(0.5, channel, 1.0, 0.5))).is_empty());
        }
        assert_eq!(
            rule(Some(gdk::RGBA::new(0.123456, 0.5, 1.0, 0.0))),
            "@define-color accent_color color(srgb 0.123456 0.5 1 / 0);"
        );
    }

    #[test]
    #[ignore = "run alone in a GTK 4.24.2 test process on an isolated display"]
    fn follows_accent_changes_and_respects_user_styles() {
        gtk::init().unwrap();
        assert!(affected((
            gtk::major_version(),
            gtk::minor_version(),
            gtk::micro_version()
        )));
        let display = gdk::Display::default().unwrap();
        let settings = gtk::Settings::for_display(&display);
        let original = settings.property::<Option<gdk::RGBA>>(ACCENT);
        let probe = gtk::CssProvider::new();
        probe.load_from_string(".harbor-test {color: @accent_color;}");
        gtk::style_context_add_provider_for_display(
            &display,
            &probe,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
        let read = || {
            let label = gtk::Label::new(None);
            label.add_css_class("harbor-test");
            label.color()
        };
        let default = read();
        // Without the workaround GTK still reports the right color, so make
        // the settings layer distinguishable before checking our priority.
        let marker = gdk::RGBA::new(0.11, 0.55, 0.63, 0.65);
        let lower = gtk::CssProvider::new();
        lower.load_from_string(&rule(Some(marker)));
        gtk::style_context_add_provider_for_display(
            &display,
            &lower,
            gtk::STYLE_PROVIDER_PRIORITY_SETTINGS,
        );
        assert_eq!(read(), marker);
        install(&display);
        assert_eq!(read(), original.unwrap_or(marker));
        for color in [
            gdk::RGBA::new(0.123456, 0.67, 0.4, 0.44),
            gdk::RGBA::new(0.67, 0.38, 0.12, 0.0),
            gdk::RGBA::new(1.0, 1.0, 1.0, 1.0),
        ] {
            settings.set_property(ACCENT, color);
            assert_eq!(read(), color);
        }
        let user = gtk::CssProvider::new();
        let override_color = gdk::RGBA::new(0.91, 0.21, 0.81, 1.0);
        user.load_from_string(&rule(Some(override_color)));
        gtk::style_context_add_provider_for_display(
            &display,
            &user,
            gtk::STYLE_PROVIDER_PRIORITY_USER,
        );
        assert_eq!(read(), override_color);
        if let Some(color) = original {
            settings.set_property(ACCENT, color);
        } else {
            settings.reset_property(ACCENT);
        }
        assert_eq!(read(), override_color);
        gtk::style_context_remove_provider_for_display(&display, &lower);
        gtk::style_context_remove_provider_for_display(&display, &user);
        assert_eq!(read(), default);
        gtk::style_context_remove_provider_for_display(&display, &probe);
    }
}
