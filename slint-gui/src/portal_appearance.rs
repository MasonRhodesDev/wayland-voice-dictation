use crate::theme::{ColorScheme, DesktopAppearance, Rgb};
use futures_util::future::join;
use futures_util::stream::{select, StreamExt};
use std::future::Future;
use std::time::Duration;
use tracing::info;
use zbus::zvariant::{OwnedValue, Value};

const PORTAL_SERVICE: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const SETTINGS_INTERFACE: &str = "org.freedesktop.portal.Settings";
const APPEARANCE_NAMESPACE: &str = "org.freedesktop.appearance";
const COLOR_SCHEME_KEY: &str = "color-scheme";
const ACCENT_COLOR_KEY: &str = "accent-color";
const READ_TIMEOUT: Duration = Duration::from_secs(2);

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

enum PortalEvent {
    Setting(zbus::Message),
    NewOwner,
    OwnerGone,
}

async fn follow(on_change: &impl Fn(DesktopAppearance)) -> zbus::Result<()> {
    let connection = zbus::Connection::session().await?;
    let settings =
        zbus::Proxy::new(&connection, PORTAL_SERVICE, PORTAL_PATH, SETTINGS_INTERFACE).await?;
    let changes = settings.receive_signal("SettingChanged").await?.map(PortalEvent::Setting);
    let owners = settings.receive_owner_changed().await?.map(|owner| match owner {
        Some(_) => PortalEvent::NewOwner,
        None => PortalEvent::OwnerGone,
    });
    let mut events = select(changes, owners);

    let mut appearance = with_replies(DesktopAppearance::default(), read_all(&settings).await);
    info!("Desktop appearance: {appearance:?}");
    on_change(appearance);

    while let Some(event) = events.next().await {
        let before = appearance;
        match event {
            PortalEvent::Setting(message) => {
                let Ok((namespace, key, value)) =
                    message.body().deserialize::<(String, String, OwnedValue)>()
                else {
                    continue;
                };
                appearance = with_setting(appearance, &namespace, &key, &value);
            }
            PortalEvent::NewOwner => {
                info!("Desktop appearance portal has a new owner, reading it again");
                appearance = with_replies(appearance, read_all(&settings).await);
            }
            PortalEvent::OwnerGone => continue,
        }
        if appearance != before {
            info!("Desktop appearance changed: {appearance:?}");
            on_change(appearance);
        }
    }
    Ok(())
}

struct Replies {
    scheme: Option<OwnedValue>,
    accent: Option<OwnedValue>,
}

async fn read_all(settings: &zbus::Proxy<'_>) -> Replies {
    let (scheme, accent) = join(
        within(READ_TIMEOUT, read(settings, COLOR_SCHEME_KEY)),
        within(READ_TIMEOUT, read(settings, ACCENT_COLOR_KEY)),
    )
    .await;
    Replies { scheme, accent }
}

async fn within<T>(limit: Duration, reply: impl Future<Output = Option<T>>) -> Option<T> {
    tokio::time::timeout(limit, reply).await.ok().flatten()
}

async fn read(settings: &zbus::Proxy<'_>, key: &str) -> Option<OwnedValue> {
    match settings.call("ReadOne", &(APPEARANCE_NAMESPACE, key)).await {
        Ok(value) => Some(value),
        Err(_) => settings.call("Read", &(APPEARANCE_NAMESPACE, key)).await.ok(),
    }
}

fn with_replies(current: DesktopAppearance, replies: Replies) -> DesktopAppearance {
    DesktopAppearance {
        scheme: replies.scheme.map_or(current.scheme, |value| color_scheme(&value)),
        accent: replies.accent.map_or(current.accent, |value| accent_color(&value)),
    }
}

fn with_setting(
    current: DesktopAppearance,
    namespace: &str,
    key: &str,
    value: &Value<'_>,
) -> DesktopAppearance {
    match (namespace, key) {
        (APPEARANCE_NAMESPACE, COLOR_SCHEME_KEY) => {
            DesktopAppearance { scheme: color_scheme(value), ..current }
        }
        (APPEARANCE_NAMESPACE, ACCENT_COLOR_KEY) => {
            DesktopAppearance { accent: accent_color(value), ..current }
        }
        _ => current,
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

    fn owned(value: Value<'static>) -> OwnedValue {
        OwnedValue::try_from(value).unwrap()
    }

    const LIGHT_BLUE: DesktopAppearance = DesktopAppearance {
        scheme: Some(ColorScheme::Light),
        accent: Some(Rgb { red: 0x33, green: 0x80, blue: 0xe6 }),
    };

    #[test]
    fn a_read_that_got_no_reply_keeps_what_the_overlay_already_shows() {
        let silent = Replies { scheme: None, accent: None };
        assert_eq!(with_replies(LIGHT_BLUE, silent), LIGHT_BLUE);
        assert_eq!(
            with_replies(DesktopAppearance::default(), Replies { scheme: None, accent: None }),
            DesktopAppearance::default()
        );
    }

    #[test]
    fn a_read_that_got_a_reply_replaces_each_answered_key() {
        let dark_only = Replies { scheme: Some(owned(Value::U32(1))), accent: None };
        assert_eq!(
            with_replies(LIGHT_BLUE, dark_only),
            DesktopAppearance { scheme: Some(ColorScheme::Dark), ..LIGHT_BLUE }
        );
        let no_preference_no_accent = Replies {
            scheme: Some(owned(Value::U32(0))),
            accent: Some(owned(Value::from((-1.0, -1.0, -1.0)))),
        };
        assert_eq!(with_replies(LIGHT_BLUE, no_preference_no_accent), DesktopAppearance::default());
    }

    #[test]
    fn a_setting_change_touches_only_its_own_appearance_key() {
        let dark = Value::U32(1);
        assert_eq!(
            with_setting(LIGHT_BLUE, APPEARANCE_NAMESPACE, COLOR_SCHEME_KEY, &dark),
            DesktopAppearance { scheme: Some(ColorScheme::Dark), ..LIGHT_BLUE }
        );
        assert_eq!(
            with_setting(
                LIGHT_BLUE,
                APPEARANCE_NAMESPACE,
                ACCENT_COLOR_KEY,
                &nested(Value::from((-1.0, -1.0, -1.0)))
            ),
            DesktopAppearance { accent: None, ..LIGHT_BLUE }
        );
        assert_eq!(
            with_setting(LIGHT_BLUE, "org.gnome.desktop.interface", COLOR_SCHEME_KEY, &dark),
            LIGHT_BLUE
        );
        assert_eq!(with_setting(LIGHT_BLUE, APPEARANCE_NAMESPACE, "contrast", &dark), LIGHT_BLUE);
    }

    #[test]
    fn a_portal_that_never_replies_gives_up_after_the_limit() {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
        let started = std::time::Instant::now();
        let reply = runtime.block_on(within(
            Duration::from_millis(20),
            std::future::pending::<Option<OwnedValue>>(),
        ));
        assert!(reply.is_none());
        assert!(started.elapsed() < Duration::from_secs(1));
        let answered = runtime.block_on(within(READ_TIMEOUT, async { Some(1u32) }));
        assert_eq!(answered, Some(1));
    }
}
