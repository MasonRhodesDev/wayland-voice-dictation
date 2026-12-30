use anyhow::Result;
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
        let output = tokio::process::Command::new("hyprctl")
            .args(["dispatch", "focuswindow", &format!("address:{}", self.address)])
            .output()
            .await?;

        if !output.status.success() {
            let reason = [output.stdout, output.stderr].concat();
            anyhow::bail!(
                "hyprctl focuswindow failed with {}: {}",
                output.status,
                String::from_utf8_lossy(&reason).trim()
            );
        }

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

#[cfg(test)]
mod tests {
    use super::*;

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
}
