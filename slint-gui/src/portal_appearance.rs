use crate::theme::{ColorScheme, DesktopAppearance, Rgb};
use futures_util::StreamExt;
use tracing::info;
use zbus::zvariant::{OwnedValue, Value};

const PORTAL_SERVICE: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const SETTINGS_INTERFACE: &str = "org.freedesktop.portal.Settings";
const APPEARANCE_NAMESPACE: &str = "org.freedesktop.appearance";
const COLOR_SCHEME_KEY: &str = "color-scheme";
const ACCENT_COLOR_KEY: &str = "accent-color";

pub(crate) fn spawn_listener(
    runtime: &tokio::runtime::Handle,
    on_change: impl Fn(DesktopAppearance) + Send + Sync + 'static,
) {
    runtime.spawn(async move {
        if let Err(e) = follow(&on_change).await {
            info!("Desktop appearance portal unavailable ({e}), the overlay keeps its colors");
        }
    });
}

async fn follow(on_change: &impl Fn(DesktopAppearance)) -> zbus::Result<()> {
    let connection = zbus::Connection::session().await?;
    let settings =
        zbus::Proxy::new(&connection, PORTAL_SERVICE, PORTAL_PATH, SETTINGS_INTERFACE).await?;
    let mut changes = settings.receive_signal("SettingChanged").await?;

    let mut appearance = DesktopAppearance {
        scheme: read(&settings, COLOR_SCHEME_KEY).await.and_then(|v| color_scheme(&v)),
        accent: read(&settings, ACCENT_COLOR_KEY).await.and_then(|v| accent_color(&v)),
    };
    info!("Desktop appearance: {appearance:?}");
    on_change(appearance);

    while let Some(message) = changes.next().await {
        let Ok((namespace, key, value)) =
            message.body().deserialize::<(String, String, OwnedValue)>()
        else {
            continue;
        };
        if namespace != APPEARANCE_NAMESPACE {
            continue;
        }
        let before = appearance;
        match key.as_str() {
            COLOR_SCHEME_KEY => appearance.scheme = color_scheme(&value),
            ACCENT_COLOR_KEY => appearance.accent = accent_color(&value),
            _ => continue,
        }
        if appearance != before {
            info!("Desktop appearance changed: {appearance:?}");
            on_change(appearance);
        }
    }
    Ok(())
}

async fn read(settings: &zbus::Proxy<'_>, key: &str) -> Option<OwnedValue> {
    match settings.call("ReadOne", &(APPEARANCE_NAMESPACE, key)).await {
        Ok(value) => Some(value),
        Err(_) => settings.call("Read", &(APPEARANCE_NAMESPACE, key)).await.ok(),
    }
}

fn innermost<'v, 'a>(value: &'v Value<'a>) -> &'v Value<'a> {
    match value {
        Value::Value(inner) => innermost(inner),
        other => other,
    }
}

fn color_scheme(value: &Value<'_>) -> Option<ColorScheme> {
    match innermost(value) {
        Value::U32(scheme) => ColorScheme::from_portal(*scheme),
        _ => None,
    }
}

fn accent_color(value: &Value<'_>) -> Option<Rgb> {
    let Value::Structure(rgb) = innermost(value) else {
        return None;
    };
    match rgb.fields() {
        [Value::F64(red), Value::F64(green), Value::F64(blue)] => {
            Rgb::from_unit(*red, *green, *blue)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nested(value: Value<'static>) -> Value<'static> {
        Value::Value(Box::new(Value::Value(Box::new(value))))
    }

    #[test]
    fn color_scheme_reads_from_read_one_and_the_older_nested_read() {
        assert_eq!(color_scheme(&Value::U32(1)), Some(ColorScheme::Dark));
        assert_eq!(color_scheme(&nested(Value::U32(2))), Some(ColorScheme::Light));
        assert_eq!(color_scheme(&Value::U32(0)), None);
        assert_eq!(color_scheme(&Value::I32(1)), None);
        assert_eq!(color_scheme(&Value::from("dark")), None);
    }

    #[test]
    fn accent_color_is_three_unit_doubles() {
        let blue = Rgb { red: 0x33, green: 0x80, blue: 0xe6 };
        assert_eq!(accent_color(&Value::from((0.2, 0.5, 0.9))), Some(blue));
        assert_eq!(accent_color(&nested(Value::from((0.2, 0.5, 0.9)))), Some(blue));
        assert_eq!(accent_color(&Value::from((-1.0, -1.0, -1.0))), None);
        assert_eq!(accent_color(&Value::from((0.2, 0.5))), None);
        assert_eq!(accent_color(&Value::U32(1)), None);
    }
}
