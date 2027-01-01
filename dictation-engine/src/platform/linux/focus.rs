use anyhow::Result;
use std::future::Future;
use std::time::Duration;
use tracing::debug;

pub struct FocusTarget {
    address: String,
    class: String,
    title: String,
    pid: Option<u32>,
    area: Option<String>,
}

impl FocusTarget {
    pub const REPORTS_TITLE: bool = true;

    pub async fn capture() -> Option<Self> {
        let output = tokio::process::Command::new("hyprctl")
            .args(["activewindow", "-j"])
            .output()
            .await
            .ok()?;

        if !output.status.success() {
            return None;
        }

        let target = Self::from_active_window(&String::from_utf8(output.stdout).ok()?)?;
        debug!(
            "Captured window: class={}, address={}, pid={:?}",
            target.class, target.address, target.pid
        );
        Some(target)
    }

    pub(crate) fn from_active_window(json: &str) -> Option<Self> {
        let value: serde_json::Value = serde_json::from_str(json).ok()?;

        let address = value["address"].as_str()?.to_string();
        let class = value["class"].as_str()?.to_string();
        let title = value["title"].as_str().unwrap_or_default().to_string();
        let pid =
            value["pid"].as_u64().and_then(|pid| u32::try_from(pid).ok()).filter(|&pid| pid != 0);

        let area = window_area(&value["at"], &value["size"]);

        Some(Self { address, class, title, pid, area })
    }

    pub async fn refocus(&self) -> Result<()> {
        focus_window(&self.address, hyprctl_dispatch).await?;
        tokio::time::sleep(Duration::from_millis(50)).await;
        Ok(())
    }

    pub fn is_same_window(&self, other: &Self) -> bool {
        self.address == other.address && self.pid == other.pid
    }

    pub fn class(&self) -> &str {
        &self.class
    }

    pub fn title(&self) -> &str {
        &self.title
    }

    pub fn pid(&self) -> Option<u32> {
        self.pid
    }

    pub fn area(&self) -> Option<&str> {
        self.area.as_deref()
    }
}

fn window_area(at: &serde_json::Value, size: &serde_json::Value) -> Option<String> {
    let (x, y) = (at[0].as_i64()?, at[1].as_i64()?);
    let (width, height) = (size[0].as_u64()?, size[1].as_u64()?);
    (width > 0 && height > 0).then(|| format!("{x},{y} {width}x{height}"))
}

const UNKNOWN_DISPATCHER_REPLY: &str = "Invalid dispatcher";

async fn focus_window<Reply>(address: &str, dispatch: impl Fn(String) -> Reply) -> Result<()>
where
    Reply: Future<Output = Result<String>>,
{
    let mut reply = dispatch(format!("hl.dsp.focus({{ window = \"address:{address}\" }})")).await?;
    if reply == UNKNOWN_DISPATCHER_REPLY {
        reply = dispatch(format!("focuswindow address:{address}")).await?;
    }
    anyhow::ensure!(reply == "ok", "hyprctl could not focus the window: {reply}");
    Ok(())
}

async fn hyprctl_dispatch(call: String) -> Result<String> {
    let output = tokio::process::Command::new("hyprctl").args(["dispatch", &call]).output().await?;
    let reply = [output.stdout, output.stderr].concat();
    Ok(String::from_utf8_lossy(&reply).trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[test]
    fn the_focused_window_carries_the_pid_of_its_process() {
        let target = FocusTarget::from_active_window(
            r#"{"address": "0x55d0c0ffee00", "class": "firefox", "title": "Mozilla Firefox", "pid": 4242}"#,
        )
        .unwrap();

        assert_eq!(target.class(), "firefox");
        assert_eq!(target.title(), "Mozilla Firefox");
        assert_eq!(target.pid(), Some(4242));
    }

    #[test]
    fn the_area_covers_the_window_on_any_monitor() {
        let area =
            |json: &str| FocusTarget::from_active_window(json).unwrap().area().map(str::to_string);
        assert_eq!(
            area(r#"{"address": "0x1", "class": "code", "at": [-1920, 40], "size": [1280, 720]}"#)
                .as_deref(),
            Some("-1920,40 1280x720")
        );
        assert_eq!(
            area(r#"{"address": "0x1", "class": "code", "at": [0, 0], "size": [0, 0]}"#),
            None
        );
        assert_eq!(area(r#"{"address": "0x1", "class": "code"}"#), None);
    }

    #[test]
    fn another_window_of_the_same_app_is_not_the_same_window() {
        let window = |address: &str, pid: u32| {
            FocusTarget::from_active_window(&format!(
                r#"{{"address": "{address}", "class": "kitty", "pid": {pid}}}"#
            ))
            .unwrap()
        };
        assert!(window("0x1", 10).is_same_window(&window("0x1", 10)));
        assert!(!window("0x1", 10).is_same_window(&window("0x2", 10)));
        assert!(!window("0x1", 10).is_same_window(&window("0x1", 11)));
    }

    #[test]
    fn a_window_without_a_process_id_is_still_a_focus_target() {
        for pid in ["-1", "0", "null"] {
            let json =
                format!(r#"{{"address": "0x55d0c0ffee00", "class": "steam", "pid": {pid}}}"#);
            let target = FocusTarget::from_active_window(&json).unwrap();

            assert_eq!(target.class(), "steam");
            assert_eq!(target.title(), "");
            assert_eq!(target.pid(), None);
        }
    }

    const LUA_CALL: &str = r#"hl.dsp.focus({ window = "address:0x1" })"#;
    const LEGACY_CALL: &str = "focuswindow address:0x1";

    async fn focused_through(replies: &[(&str, &str)]) -> (Result<()>, Vec<String>) {
        let calls = RefCell::new(Vec::new());
        let result = focus_window("0x1", |call| {
            let known = replies.iter().find(|(expected, _)| *expected == call);
            let reply = known.map_or("unexpected call", |(_, reply)| reply).to_string();
            calls.borrow_mut().push(call);
            async { Ok(reply) }
        })
        .await;
        (result, calls.into_inner())
    }

    #[tokio::test]
    async fn a_lua_config_gets_only_the_lua_form() {
        let (result, calls) = focused_through(&[(LUA_CALL, "ok")]).await;
        result.unwrap();
        assert_eq!(calls, [LUA_CALL]);
    }

    #[tokio::test]
    async fn a_legacy_config_gets_the_legacy_form_after_it_rejects_the_lua_one() {
        let (result, calls) =
            focused_through(&[(LUA_CALL, "Invalid dispatcher"), (LEGACY_CALL, "ok")]).await;
        result.unwrap();
        assert_eq!(calls, [LUA_CALL, LEGACY_CALL]);
    }

    #[tokio::test]
    async fn a_window_that_is_gone_is_an_error_with_the_reply_of_hyprland() {
        let lua = "warning: =[C]:-1: hl.focus: window not found";
        let (result, calls) = focused_through(&[(LUA_CALL, lua)]).await;
        assert!(result.unwrap_err().to_string().contains(lua));
        assert_eq!(calls, [LUA_CALL]);

        let legacy = "No such window found";
        let (result, _) =
            focused_through(&[(LUA_CALL, "Invalid dispatcher"), (LEGACY_CALL, legacy)]).await;
        assert!(result.unwrap_err().to_string().contains(legacy));
    }
}
