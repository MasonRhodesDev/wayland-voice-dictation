use dictation_config::{AppearanceConfig, FOLLOW_DESKTOP};
use slint_interpreter::{Color, ComponentDefinition, ComponentInstance, Value, ValueType};
use tracing::warn;

pub(crate) const COLOR_SCHEME_PROPERTY: &str = "color-scheme";
pub(crate) const ACCENT_COLOR_PROPERTY: &str = "accent-color";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ColorScheme {
    #[default]
    Dark,
    Light,
}

impl ColorScheme {
    fn as_str(self) -> &'static str {
        match self {
            ColorScheme::Dark => "dark",
            ColorScheme::Light => "light",
        }
    }

    #[cfg(any(target_os = "linux", test))]
    pub(crate) fn from_portal(value: u32) -> Option<Self> {
        match value {
            1 => Some(ColorScheme::Dark),
            2 => Some(ColorScheme::Light),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rgb {
    pub red: u8,
    pub green: u8,
    pub blue: u8,
}

impl Rgb {
    pub(crate) fn from_unit(red: f64, green: f64, blue: f64) -> Option<Self> {
        let channel = |c: f64| (0.0..=1.0).contains(&c).then(|| (c * 255.0).round() as u8);
        Some(Self { red: channel(red)?, green: channel(green)?, blue: channel(blue)? })
    }

    fn parse_hex(text: &str) -> Option<Self> {
        let hex = text.strip_prefix('#')?;
        if hex.len() != 6 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let channel = |at: usize| u8::from_str_radix(&hex[at..at + 2], 16).ok();
        Some(Self { red: channel(0)?, green: channel(2)?, blue: channel(4)? })
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DesktopAppearance {
    pub scheme: Option<ColorScheme>,
    pub accent: Option<Rgb>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum SchemeChoice {
    #[default]
    Desktop,
    Fixed(ColorScheme),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum AccentChoice {
    #[default]
    Desktop,
    Foreground,
    Fixed(Rgb),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AppearancePreference {
    scheme: SchemeChoice,
    accent: AccentChoice,
}

impl AppearancePreference {
    pub fn from_config(config: &AppearanceConfig) -> Self {
        let scheme_text = config.color_scheme.trim().to_ascii_lowercase();
        let scheme = match scheme_text.as_str() {
            "" | FOLLOW_DESKTOP => SchemeChoice::Desktop,
            "dark" => SchemeChoice::Fixed(ColorScheme::Dark),
            "light" => SchemeChoice::Fixed(ColorScheme::Light),
            unknown => {
                warn!("Unknown appearance.color_scheme '{unknown}', following the desktop");
                SchemeChoice::Desktop
            }
        };

        let accent_text = config.accent_color.trim();
        let accent = match accent_text.to_ascii_lowercase().as_str() {
            "" | FOLLOW_DESKTOP => AccentChoice::Desktop,
            "none" => AccentChoice::Foreground,
            _ => match Rgb::parse_hex(accent_text) {
                Some(rgb) => AccentChoice::Fixed(rgb),
                None => {
                    warn!(
                        "appearance.accent_color '{accent_text}' is not auto, none or #rrggbb, \
                         following the desktop"
                    );
                    AccentChoice::Desktop
                }
            },
        };

        Self { scheme, accent }
    }

    pub(crate) fn resolve(&self, desktop: DesktopAppearance) -> Theme {
        Theme {
            scheme: match self.scheme {
                SchemeChoice::Desktop => desktop.scheme.unwrap_or_default(),
                SchemeChoice::Fixed(scheme) => scheme,
            },
            accent: match self.accent {
                AccentChoice::Desktop => desktop.accent,
                AccentChoice::Foreground => None,
                AccentChoice::Fixed(rgb) => Some(rgb),
            },
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Theme {
    scheme: ColorScheme,
    accent: Option<Rgb>,
}

impl Theme {
    fn accent_color(&self) -> Color {
        match self.accent {
            Some(Rgb { red, green, blue }) => Color::from_rgb_u8(red, green, blue),
            None => Color::from_argb_u8(0, 0, 0, 0),
        }
    }

    fn properties(&self) -> [(&'static str, Value); 2] {
        [
            (COLOR_SCHEME_PROPERTY, Value::String(self.scheme.as_str().into())),
            (ACCENT_COLOR_PROPERTY, Value::from(self.accent_color())),
        ]
    }

    pub(crate) fn apply(&self, component: &ComponentInstance) {
        for (name, value) in self.properties() {
            if let Err(e) = component.set_property(name, value) {
                warn!("Failed to set the overlay {name}: {e}");
            }
        }
    }
}

pub(crate) fn declares_theme(definition: &ComponentDefinition) -> bool {
    let declared = |wanted: &str, kind: ValueType| {
        definition.properties().any(|(name, ty)| name.replace('_', "-") == wanted && ty == kind)
    };
    declared(COLOR_SCHEME_PROPERTY, ValueType::String)
        && declared(ACCENT_COLOR_PROPERTY, ValueType::Brush)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn preference(color_scheme: &str, accent_color: &str) -> AppearancePreference {
        AppearancePreference::from_config(&AppearanceConfig {
            color_scheme: color_scheme.to_string(),
            accent_color: accent_color.to_string(),
        })
    }

    const BLUE: Rgb = Rgb { red: 0x35, green: 0x84, blue: 0xe4 };

    #[test]
    fn with_nothing_from_the_desktop_the_overlay_keeps_todays_dark_colors() {
        let theme = AppearancePreference::default().resolve(DesktopAppearance::default());
        assert_eq!(theme, Theme { scheme: ColorScheme::Dark, accent: None });
        assert_eq!(theme.accent_color().alpha(), 0);
        assert_eq!(
            AppearancePreference::from_config(&AppearanceConfig::default()),
            preference("", "")
        );
    }

    #[test]
    fn auto_follows_the_desktop_scheme_and_accent() {
        let desktop = DesktopAppearance { scheme: Some(ColorScheme::Light), accent: Some(BLUE) };
        assert_eq!(
            preference("auto", "auto").resolve(desktop),
            Theme { scheme: ColorScheme::Light, accent: Some(BLUE) }
        );
    }

    #[test]
    fn config_overrides_the_desktop() {
        let desktop = DesktopAppearance { scheme: Some(ColorScheme::Light), accent: Some(BLUE) };
        assert_eq!(
            preference("Dark", "none").resolve(desktop),
            Theme { scheme: ColorScheme::Dark, accent: None }
        );
        assert_eq!(
            preference("light", " #FF8000 ").resolve(DesktopAppearance::default()),
            Theme {
                scheme: ColorScheme::Light,
                accent: Some(Rgb { red: 0xff, green: 0x80, blue: 0x00 })
            }
        );
    }

    #[test]
    fn unreadable_config_values_follow_the_desktop() {
        for (scheme, accent) in
            [("purple", "blue"), ("auto", "#12345"), ("auto", "#12345g"), ("", "#ééé")]
        {
            assert_eq!(
                preference(scheme, accent),
                AppearancePreference::default(),
                "{scheme} {accent}"
            );
        }
    }

    #[test]
    fn portal_values_outside_the_spec_mean_no_preference() {
        assert_eq!(ColorScheme::from_portal(0), None);
        assert_eq!(ColorScheme::from_portal(1), Some(ColorScheme::Dark));
        assert_eq!(ColorScheme::from_portal(2), Some(ColorScheme::Light));
        assert_eq!(ColorScheme::from_portal(3), None);
        assert_eq!(Rgb::from_unit(1.0, 0.5, 0.0), Some(Rgb { red: 255, green: 128, blue: 0 }));
        assert_eq!(Rgb::from_unit(-1.0, 0.5, 0.0), None);
        assert_eq!(Rgb::from_unit(0.2, 1.5, 0.0), None);
        assert_eq!(Rgb::from_unit(0.2, 0.5, f64::NAN), None);
    }

    #[test]
    fn the_theme_reaches_the_ui_as_a_scheme_name_and_a_solid_or_clear_accent() {
        let light = Theme { scheme: ColorScheme::Light, accent: Some(BLUE) };
        let [(scheme_name, scheme), (accent_name, accent)] = light.properties();
        assert_eq!((scheme_name, scheme), (COLOR_SCHEME_PROPERTY, Value::String("light".into())));
        assert_eq!(accent_name, ACCENT_COLOR_PROPERTY);
        assert_eq!(accent, Value::from(Color::from_rgb_u8(0x35, 0x84, 0xe4)));

        let [(_, scheme), _] = Theme::default().properties();
        assert_eq!(scheme, Value::String("dark".into()));
    }
}
