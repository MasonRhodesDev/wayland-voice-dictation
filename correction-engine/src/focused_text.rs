use anyhow::Result;
use atspi::proxy::accessible::{AccessibleProxy, ObjectRefExt};
use atspi::proxy::proxy_ext::ProxyExt;
use atspi::{
    AccessibilityConnection, MatchType, ObjectMatchRule, ObjectRefOwned, Role, SortOrder, State,
};
use tracing::debug;

const MAX_WALK_NODES: usize = 400;
const MAX_WALK_DEPTH: usize = 40;

pub struct FocusedTextReader {
    conn: AccessibilityConnection,
}

impl FocusedTextReader {
    pub async fn connect() -> Result<Self> {
        Ok(Self { conn: AccessibilityConnection::new().await? })
    }

    pub async fn read(&self, pid: u32, max_chars: usize) -> Result<Option<String>> {
        let conn = self.conn.connection();
        let Some(app) = self.app_for_pid(pid).await? else {
            debug!("focused_text: no accessible application for pid {}", pid);
            return Ok(None);
        };
        let app = app.as_accessible_proxy(conn).await?;
        let Some(focused) = find_focused(conn, &app).await? else {
            debug!("focused_text: no focused object for pid {}", pid);
            return Ok(None);
        };
        let focused = focused.as_accessible_proxy(conn).await?;
        if !readable(focused.get_role().await?) {
            return Ok(None);
        }
        let Ok(text) = focused.proxies().await?.text().await else {
            return Ok(None);
        };
        let count = text.character_count().await?;
        let caret = text.caret_offset().await.unwrap_or(-1);
        let (start, end) = caret_window(count, caret, max_chars);
        if end <= start {
            return Ok(None);
        }
        let content = text.get_text(start, end).await?;
        Ok(Some(content).filter(|s| !s.trim().is_empty()))
    }

    async fn app_for_pid(&self, pid: u32) -> Result<Option<ObjectRefOwned>> {
        let conn = self.conn.connection();
        let root = self.conn.root_accessible_on_registry().await?;
        let dbus = zbus::fdo::DBusProxy::new(conn).await?;
        for app in root.get_children().await? {
            let Some(name) = app.name() else { continue };
            let owner = dbus.get_connection_unix_process_id(name.clone().into()).await;
            if owner.ok() == Some(pid) {
                return Ok(Some(app));
            }
        }
        Ok(None)
    }
}

async fn find_focused(
    conn: &zbus::Connection,
    app: &AccessibleProxy<'_>,
) -> Result<Option<ObjectRefOwned>> {
    if let Ok(collection) = app.proxies().await?.collection().await {
        let rule = ObjectMatchRule::builder().states([State::Focused], MatchType::All).build();
        match collection.get_matches(rule, SortOrder::Canonical, 1, true).await {
            Ok(found) => {
                if let Some(obj) = found.into_iter().next() {
                    return Ok(Some(obj));
                }
            }
            Err(e) => debug!("focused_text: Collection.GetMatches failed: {}", e),
        }
    }
    walk_for_focused(conn, app).await
}

async fn walk_for_focused(
    conn: &zbus::Connection,
    app: &AccessibleProxy<'_>,
) -> Result<Option<ObjectRefOwned>> {
    let windows = app.get_children().await?;
    let mut active = Vec::new();
    for window in &windows {
        let proxy = window.as_accessible_proxy(conn).await?;
        if proxy.get_state().await.is_ok_and(|s| s.contains(State::Active)) {
            active.push(window.clone());
        }
    }
    let mut stack: Vec<(ObjectRefOwned, usize)> =
        if active.is_empty() { windows } else { active }.into_iter().map(|w| (w, 0)).collect();

    let mut visited = 0;
    while let Some((node, depth)) = stack.pop() {
        visited += 1;
        if visited > MAX_WALK_NODES {
            debug!("focused_text: walk budget exhausted");
            break;
        }
        let proxy = node.as_accessible_proxy(conn).await?;
        let Ok(state) = proxy.get_state().await else { continue };
        if state.contains(State::Focused) {
            return Ok(Some(node.clone()));
        }
        if depth >= MAX_WALK_DEPTH || (depth > 0 && !state.contains(State::Showing)) {
            continue;
        }
        if let Ok(children) = proxy.get_children().await {
            stack.extend(children.into_iter().rev().map(|c| (c, depth + 1)));
        }
    }
    Ok(None)
}

fn readable(role: Role) -> bool {
    role != Role::PasswordText
}

fn caret_window(count: i32, caret: i32, max_chars: usize) -> (i32, i32) {
    let max = i32::try_from(max_chars).unwrap_or(i32::MAX);
    if count <= 0 || max <= 0 {
        return (0, 0);
    }
    if count <= max {
        return (0, count);
    }
    let caret = if caret < 0 { count } else { caret.min(count) };
    let start = (caret - max / 2).clamp(0, count - max);
    (start, start + max)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn password_fields_are_never_read() {
        assert!(!readable(Role::PasswordText));
        assert!(readable(Role::Entry));
        assert!(readable(Role::Text));
        assert!(readable(Role::Terminal));
    }

    #[test]
    fn short_text_is_read_whole() {
        assert_eq!(caret_window(50, 10, 100), (0, 50));
    }

    #[test]
    fn long_text_centres_on_caret() {
        assert_eq!(caret_window(1000, 500, 100), (450, 550));
    }

    #[test]
    fn window_is_clamped_to_the_text() {
        assert_eq!(caret_window(1000, 10, 100), (0, 100));
        assert_eq!(caret_window(1000, 990, 100), (900, 1000));
    }

    #[test]
    fn missing_caret_reads_the_end() {
        assert_eq!(caret_window(1000, -1, 100), (900, 1000));
    }

    #[test]
    fn empty_or_zero_budget_reads_nothing() {
        assert_eq!(caret_window(0, 0, 100), (0, 0));
        assert_eq!(caret_window(-1, 0, 100), (0, 0));
        assert_eq!(caret_window(100, 0, 0), (0, 0));
    }
}
