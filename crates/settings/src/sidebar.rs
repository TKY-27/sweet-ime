//! Whether the settings app's sidebar shows only icons, kept per user in
//! `settings-app.txt` next to `config.txt`. It is not an IME option, so
//! changing it does not rewrite `config.txt`.

use std::io;
use std::path::PathBuf;

fn file() -> Option<PathBuf> {
    sweet_engine::paths::config_dir().map(|dir| dir.join("settings-app.txt"))
}

fn parse(text: &str) -> bool {
    text.lines().any(|line| {
        let line = line.split('#').next().unwrap_or_default();
        let mut parts = line.splitn(2, '=').map(str::trim);
        parts.next() == Some("sidebar") && parts.next() == Some("compact")
    })
}

/// True when the sidebar was last left showing only icons.
pub fn load_compact() -> bool {
    file()
        .and_then(|path| sweet_engine::user_file::read(&path).ok())
        .is_some_and(|text| parse(&text))
}

pub fn save_compact(compact: bool) -> io::Result<()> {
    let path = file()
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "設定フォルダーが見つかりません"))?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let text = if compact {
        "sidebar = compact\n"
    } else {
        "sidebar = full\n"
    };
    sweet_engine::user_file::write(&path, text)
}

#[cfg(test)]
mod tests {
    use super::parse;

    #[test]
    fn reads_the_sidebar_mode() {
        assert!(parse("sidebar = compact\n"));
        assert!(parse("# note\nsidebar=compact # icons only\n"));
        assert!(!parse("sidebar = full\n"));
        assert!(!parse(""));
        assert!(!parse("other = compact\n"));
    }
}
