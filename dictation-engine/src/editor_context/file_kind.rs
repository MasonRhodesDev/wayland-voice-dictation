use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileKind {
    Code,
    Prose,
}

const CODE_EXTENSIONS: &[&str] = &[
    "astro", "bash", "bat", "c", "cc", "cfg", "clj", "cmake", "conf", "cpp", "cs", "css", "cxx",
    "dart", "elm", "erl", "ex", "exs", "fish", "fs", "gd", "glsl", "go", "gradle", "graphql",
    "groovy", "h", "hcl", "hh", "hpp", "hrl", "hs", "htm", "html", "hxx", "ini", "ipynb", "java",
    "jl", "js", "json", "jsonc", "jsx", "kt", "kts", "less", "lua", "m", "mjs", "ml", "mli", "mm",
    "nim", "nix", "nu", "php", "pl", "pm", "proto", "ps1", "py", "pyi", "r", "rb", "rs", "sass",
    "scala", "scss", "sh", "slint", "sol", "sql", "svelte", "swift", "tcl", "tf", "toml", "ts",
    "tsx", "vim", "vue", "wgsl", "xml", "yaml", "yml", "zig", "zsh",
];

const PROSE_EXTENSIONS: &[&str] = &[
    "adoc", "asciidoc", "markdown", "md", "mdx", "norg", "org", "rst", "tex", "text", "txt", "typ",
];

const CODE_NAMES: &[&str] = &["cmakelists.txt", "dockerfile", "justfile", "makefile"];

const PROSE_NAMES: &[&str] = &["commit_editmsg"];

pub fn file_name(word: &str) -> Option<(String, FileKind)> {
    let word = word.trim_matches(|c: char| !c.is_alphanumeric() && c != '_');
    let name = word.rsplit(['/', '\\']).next()?.to_lowercase();
    let kind = if CODE_NAMES.contains(&name.as_str()) {
        FileKind::Code
    } else if PROSE_NAMES.contains(&name.as_str()) {
        FileKind::Prose
    } else {
        let extension = Path::new(&name).extension()?.to_str()?;
        if CODE_EXTENSIONS.contains(&extension) {
            FileKind::Code
        } else if PROSE_EXTENSIONS.contains(&extension) {
            FileKind::Prose
        } else {
            return None;
        }
    };
    Some((name, kind))
}

pub fn from_title(class: &str, title: &str) -> Option<FileKind> {
    let mut names = title.split_whitespace().filter_map(file_name).map(|(_, kind)| kind);
    if puts_the_project_first(class) {
        names.next_back()
    } else {
        names.next()
    }
}

fn puts_the_project_first(class: &str) -> bool {
    class.to_ascii_lowercase().split('.').any(|part| part == "zed")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn editor_titles_name_the_open_file() {
        for (class, title, want) in [
            ("code", "main.rs - parser - Visual Studio Code", Some(FileKind::Code)),
            ("code", "\u{25cf} notes.md - parser - Visual Studio Code", Some(FileKind::Prose)),
            ("code", "README.md - next.js - Visual Studio Code", Some(FileKind::Prose)),
            ("dev.zed.Zed", "next.js \u{2014} README.md", Some(FileKind::Prose)),
            ("dev.zed.Zed", "parser \u{2014} main.rs", Some(FileKind::Code)),
            ("neovide", "main.rs + (~/src/parser) - Nvim", Some(FileKind::Code)),
            ("sublime_text", "~/src/my notes.txt (parser) - Sublime Text", Some(FileKind::Prose)),
            ("code", "Makefile - parser - Visual Studio Code", Some(FileKind::Code)),
            ("code", "CMakeLists.txt - parser - Visual Studio Code", Some(FileKind::Code)),
            ("code", "COMMIT_EDITMSG - parser - Visual Studio Code", Some(FileKind::Prose)),
            ("code", "Untitled-1 - parser - Visual Studio Code", None),
            ("code", "Welcome - Visual Studio Code", None),
            ("code", "photo.png - parser - Visual Studio Code", None),
            ("code", "", None),
        ] {
            assert_eq!(from_title(class, title), want, "{title}");
        }
    }

    #[test]
    fn a_version_or_a_bare_extension_is_not_a_file() {
        for word in ["1.5", "rs", ".rs", "e.g.", "...", "\u{2014}"] {
            assert_eq!(file_name(word), None, "{word}");
        }
    }
}
