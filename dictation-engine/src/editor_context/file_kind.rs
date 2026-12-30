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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TitleFile {
    Open(Option<FileKind>),
    NotShown,
}

#[derive(Clone, Copy)]
enum TitleLayout {
    FileProjectApp,
    ProjectFile,
    PathProjectApp,
    FileFolderApp,
}

const TITLE_LAYOUTS: &[(TitleLayout, &[&str])] = &[
    (
        TitleLayout::FileProjectApp,
        &["code", "code-oss", "code-url-handler", "codium", "vscodium", "cursor"],
    ),
    (TitleLayout::ProjectFile, &["dev.zed.zed", "zed"]),
    (TitleLayout::PathProjectApp, &["sublime_text"]),
    (TitleLayout::FileFolderApp, &["neovide", "nvim-qt"]),
];

impl TitleLayout {
    fn of(class: &str) -> Option<Self> {
        let class = class.to_ascii_lowercase();
        TITLE_LAYOUTS
            .iter()
            .find(|(_, classes)| classes.contains(&class.as_str()))
            .map(|(layout, _)| *layout)
    }

    fn open_file(self, title: &str) -> Option<&str> {
        match self {
            TitleLayout::FileProjectApp => {
                let parts: Vec<&str> = title.split(" - ").collect();
                (parts.len() >= 3).then(|| parts[0])
            }
            TitleLayout::ProjectFile => title.split_once(" \u{2014} ").map(|(_, file)| file),
            TitleLayout::PathProjectApp => {
                let (path, _) = title.rsplit_once(" - ")?;
                without_detail(path).rsplit_once('/').map(|(_, file)| file)
            }
            TitleLayout::FileFolderApp => title.split_once(" (").map(|(file, _)| file),
        }
    }
}

fn without_detail(name: &str) -> &str {
    name.split(" (").next().unwrap_or(name)
}

pub fn from_title(class: &str, title: &str) -> TitleFile {
    let Some(shown) = TitleLayout::of(class).and_then(|layout| layout.open_file(title)) else {
        return TitleFile::NotShown;
    };
    let name = without_detail(shown).trim_matches(|c: char| !c.is_alphanumeric() && c != '_');
    if name.contains(char::is_whitespace) {
        return TitleFile::Open(None);
    }
    TitleFile::Open(file_name(name).map(|(_, kind)| kind))
}

#[cfg(test)]
mod tests {
    use super::*;

    const CODE: TitleFile = TitleFile::Open(Some(FileKind::Code));
    const PROSE: TitleFile = TitleFile::Open(Some(FileKind::Prose));
    const OTHER: TitleFile = TitleFile::Open(None);

    #[test]
    fn editor_titles_name_the_open_file() {
        for (class, title, want) in [
            ("code", "main.rs - parser - Visual Studio Code", CODE),
            ("Code", "\u{25cf} notes.md - parser - Visual Studio Code", PROSE),
            ("code", "main.rs (Working Tree) - parser - Visual Studio Code", CODE),
            ("code", "README.md - next.js - Visual Studio Code", PROSE),
            ("code", "Makefile - parser - Visual Studio Code", CODE),
            ("code", "CMakeLists.txt - parser - Visual Studio Code", CODE),
            ("code", "COMMIT_EDITMSG - parser - Visual Studio Code", PROSE),
            ("dev.zed.Zed", "next.js \u{2014} README.md", PROSE),
            ("dev.zed.Zed", "parser \u{2014} main.rs", CODE),
            ("neovide", "main.rs + (~/src/parser) - Nvim", CODE),
            ("sublime_text", "~/src/parser/main.rs \u{2022} (parser) - Sublime Text", CODE),
            ("sublime_text", "~/src/notes.txt - Sublime Text", PROSE),
        ] {
            assert_eq!(from_title(class, title), want, "{title}");
        }
    }

    #[test]
    fn a_project_name_never_stands_in_for_a_file_of_unknown_kind() {
        for (class, title) in [
            ("code", "LICENSE - next.js - Visual Studio Code"),
            ("code", "Untitled-1 - vue.js - Visual Studio Code"),
            ("code", "Welcome - three.js - Visual Studio Code"),
            ("code", "photo.png - parser.rs - Visual Studio Code"),
            ("dev.zed.Zed", "next.js \u{2014} LICENSE"),
            ("dev.zed.Zed", "parser \u{2014} Rename it in main.rs"),
            ("sublime_text", "~/src/next.js/LICENSE (next.js) - Sublime Text"),
            ("neovide", "LICENSE (~/src/next.js) - Nvim"),
        ] {
            assert_eq!(from_title(class, title), OTHER, "{title}");
        }
    }

    #[test]
    fn a_title_that_does_not_place_the_file_shows_none() {
        for (class, title) in [
            ("code", ""),
            ("code", "Visual Studio Code"),
            ("code", "next.js - Visual Studio Code"),
            ("dev.zed.Zed", "next.js"),
            ("sublime_text", "next.js - Sublime Text"),
            ("sublime_text", "untitled (next.js) - Sublime Text"),
            ("neovide", "Neovide"),
            ("obsidian", "Learning Node.js - Vault - Obsidian v1.5.3"),
        ] {
            assert_eq!(from_title(class, title), TitleFile::NotShown, "{title}");
        }
    }

    #[test]
    fn a_version_or_a_bare_extension_is_not_a_file() {
        for word in ["1.5", "rs", ".rs", "e.g.", "...", "\u{2014}"] {
            assert_eq!(file_name(word), None, "{word}");
        }
    }
}
