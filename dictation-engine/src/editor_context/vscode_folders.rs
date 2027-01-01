use std::path::PathBuf;

use serde_json::Value;

const APPS: &[(&str, &str)] = &[
    ("Visual Studio Code", "Code"),
    ("Visual Studio Code - Insiders", "Code - Insiders"),
    ("Code - OSS", "Code - OSS"),
    ("VSCodium", "VSCodium"),
    ("VSCodium - Insiders", "VSCodium - Insiders"),
    ("Cursor", "Cursor"),
];

fn split_app(title: &str) -> Option<(&str, &'static str)> {
    APPS.iter().find_map(|(app, state_dir)| {
        let shown = title.strip_suffix(app)?.strip_suffix(" - ")?;
        Some((shown, *state_dir))
    })
}

pub async fn read(title: &str, pid: Option<u32>) -> Vec<String> {
    let Some(path) = state_file(title) else {
        return Vec::new();
    };
    if keeps_state_elsewhere(pid).await {
        return Vec::new();
    }
    match tokio::fs::read_to_string(path).await {
        Ok(state) => from_state(&state),
        Err(_) => Vec::new(),
    }
}

fn state_file(title: &str) -> Option<PathBuf> {
    let (_, state_dir) = split_app(title)?;
    Some(dirs::config_dir()?.join(state_dir).join("User/globalStorage/storage.json"))
}

async fn keeps_state_elsewhere(pid: Option<u32>) -> bool {
    let Some(pid) = pid else {
        return true;
    };
    match tokio::fs::read(format!("/proc/{pid}/cmdline")).await {
        Ok(command) => String::from_utf8_lossy(&command).contains("--user-data-dir"),
        Err(_) => true,
    }
}

pub fn from_state(state: &str) -> Vec<String> {
    let state: Value = serde_json::from_str(state).unwrap_or_default();
    state["profileAssociations"]["workspaces"]
        .as_object()
        .map(|opened| opened.keys().filter_map(|uri| label(uri)).collect())
        .unwrap_or_default()
}

fn label(uri: &str) -> Option<String> {
    let name = percent_decoded(uri.trim_end_matches('/').rsplit('/').next()?);
    let label = match name.as_str() {
        "workspace.json" => "Untitled",
        name => name.strip_suffix(".code-workspace").unwrap_or(name),
    };
    (!label.is_empty()).then(|| label.to_string())
}

fn percent_decoded(text: &str) -> String {
    let mut bytes = Vec::with_capacity(text.len());
    let mut rest = text.as_bytes();
    while let Some((&first, tail)) = rest.split_first() {
        let escaped = (first == b'%')
            .then(|| tail.get(..2))
            .flatten()
            .and_then(|hex| std::str::from_utf8(hex).ok())
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        bytes.push(escaped.unwrap_or(first));
        rest = if escaped.is_some() { &tail[2..] } else { tail };
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

pub fn file_before_folder<'a>(title: &'a str, folders: &[String]) -> Option<&'a str> {
    let (shown, _) = split_app(title)?;
    let starts_with_folder = |text: &str| {
        folders.iter().filter_map(|folder| text.strip_prefix(folder.as_str())).any(|rest| {
            rest.is_empty() || [" - ", " (", " ["].iter().any(|next| rest.starts_with(next))
        })
    };
    if starts_with_folder(shown) {
        return None;
    }
    shown
        .match_indices(" - ")
        .find(|(at, separator)| starts_with_folder(&shown[at + separator.len()..]))
        .map(|(at, _)| &shown[..at])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_state_names_every_opened_folder_and_workspace() {
        let state = r#"{
            "userDataProfiles": [{"name": "Work", "location": "1a2b"}],
            "profileAssociations": {"workspaces": {
                "file:///src/next.js": "__default__profile__",
                "file:///src/my%20caf%C3%A9/": "1a2b",
                "vscode-remote://ssh-remote%2Bhost/src/parser": "1a2b",
                "file:///src/team.code-workspace": "1a2b",
                "file:///state/Workspaces/17/workspace.json": "1a2b"
            }, "emptyWindows": {}}
        }"#;
        let mut folders = from_state(state);
        folders.sort();
        assert_eq!(folders, ["Untitled", "my caf\u{e9}", "next.js", "parser", "team"]);
    }

    #[test]
    fn a_state_without_folders_names_none() {
        for state in ["", "[]", "{}", r#"{"profileAssociations": {"workspaces": 1}}"#] {
            assert!(from_state(state).is_empty(), "{state}");
        }
    }

    #[test]
    fn a_broken_escape_stays_as_it_is() {
        assert_eq!(percent_decoded("100%"), "100%");
        assert_eq!(percent_decoded("%zz%2"), "%zz%2");
    }

    #[tokio::test]
    async fn no_folder_is_known_without_the_app_name_or_the_process() {
        assert!(read("main.rs - parser", Some(1)).await.is_empty());
        assert!(read("main.rs - parser - Visual Studio Code", None).await.is_empty());
    }
}
