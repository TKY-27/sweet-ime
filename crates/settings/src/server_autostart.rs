//! Per-user login startup for the optional bundled conversion server.

use std::io;
use std::path::{Path, PathBuf};

use sweet_ui::eframe::egui;
use sweet_ui::{card, toggle};

#[derive(Default)]
pub struct ServerAutostart {
    error: Option<String>,
}

impl ServerAutostart {
    pub fn show(&mut self, ui: &mut egui::Ui) {
        let available = server_path()
            .and_then(|path| path.try_exists())
            .unwrap_or(false);
        let setting = startup_file().and_then(|path| path.try_exists());
        let mut enabled = matches!(&setting, Ok(true));
        card(
            ui,
            "HTTP サーバーを使う",
            "ログイン時に起動します。SKK などから 127.0.0.1:3000 で変換できます。変更は再ログイン後に反映されます。",
            |ui| {
                if ui
                    .add_enabled_ui((available || enabled) && setting.is_ok(), |ui| {
                        toggle(ui, &mut enabled).changed()
                    })
                    .inner
                {
                    self.error = set_enabled(enabled).err().map(|err| err.to_string());
                }
            },
        );
        let error = self
            .error
            .clone()
            .or_else(|| setting.err().map(|err| err.to_string()));
        if let Some(error) = error {
            ui.label(format!("自動起動の設定を確認できませんでした。{error}"));
        } else if !available {
            ui.label("同梱の sweet-server が見つかりません。");
        }
    }
}

fn startup_file() -> io::Result<PathBuf> {
    let unavailable = || io::Error::new(io::ErrorKind::NotFound, "設定フォルダーが見つかりません");
    #[cfg(windows)]
    let path = sweet_engine::paths::config_dir().map(|dir| dir.join("server-autostart"));
    #[cfg(target_os = "linux")]
    let path = sweet_engine::paths::config_dir().and_then(|dir| {
        dir.parent()
            .map(|config| config.join("autostart/sweet-ime-server.desktop"))
    });
    #[cfg(target_os = "macos")]
    let path = std::env::var_os("HOME").map(|home| {
        PathBuf::from(home).join("Library/LaunchAgents/io.github.sweetime.server.plist")
    });
    path.ok_or_else(unavailable)
}

fn server_path() -> io::Result<PathBuf> {
    let settings = std::env::current_exe()?;
    let name = if cfg!(windows) {
        "sweet-server.exe"
    } else {
        "sweet-server"
    };
    Ok(settings.with_file_name(name))
}

fn set_enabled(enabled: bool) -> io::Result<()> {
    let path = startup_file()?;
    if enabled {
        let server = server_path()?;
        if !server.is_file() {
            return Err(io::Error::new(io::ErrorKind::NotFound, "sweet-server"));
        }
        let contents = registration(&server)?;
        sweet_engine::user_file::write(&path, &contents)
    } else {
        match std::fs::remove_file(path) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            result => result,
        }
    }
}

#[cfg(windows)]
fn registration(_server: &Path) -> io::Result<String> {
    // The installer already registers the settings app to run at sign-in.
    Ok(String::new())
}

#[cfg(windows)]
pub fn start_at_sign_in() -> io::Result<()> {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    if startup_file()?.try_exists()? {
        Command::new(server_path()?)
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
    }
    Ok(())
}

#[cfg(unix)]
fn path_text(path: &Path) -> io::Result<&str> {
    path.to_str()
        .filter(|value| !value.chars().any(char::is_control))
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "実行ファイルのパスを登録できません",
            )
        })
}

#[cfg(target_os = "linux")]
fn registration(server: &Path) -> io::Result<String> {
    // Prefer a profile link to the same binary so Nix updates keep the login entry.
    let server = profile_path(server).unwrap_or_else(|| server.to_path_buf());
    let path = path_text(&server)?;
    let try_exec = path.replace('\\', "\\\\");
    // Each reserved character in a quoted Exec argument has a quoting and
    // a Desktop Entry escape layer. Percent signs are field codes.
    let mut exec = String::with_capacity(path.len());
    for ch in path.chars() {
        match ch {
            '\\' => exec.push_str("\\\\\\\\"),
            '"' | '`' | '$' => {
                exec.push_str("\\\\");
                exec.push(ch);
            }
            '%' => exec.push_str("%%"),
            _ => exec.push(ch),
        }
    }
    Ok(format!(
        "[Desktop Entry]\nType=Application\nName=Sweet IME HTTP Server\nTryExec={try_exec}\nExec=\"{exec}\"\n"
    ))
}

#[cfg(target_os = "linux")]
fn profile_path(server: &Path) -> Option<PathBuf> {
    let expected = server.canonicalize().ok()?;
    let system = std::iter::once(PathBuf::from("/run/current-system/sw/bin"));
    let user = std::env::var_os("USER").map(|name| {
        PathBuf::from("/etc/profiles/per-user")
            .join(name)
            .join("bin")
    });
    let home = std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".nix-profile/bin"));
    system
        .chain(user)
        .chain(home)
        .map(|dir| dir.join("sweet-server"))
        .find(|path| path.canonicalize().is_ok_and(|actual| actual == expected))
}

#[cfg(target_os = "macos")]
fn registration(server: &Path) -> io::Result<String> {
    let exec = path_text(server)?
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    Ok(format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "https://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>io.github.sweetime.server</string>
  <key>ProgramArguments</key><array><string>{exec}</string></array>
  <key>RunAtLoad</key><true/>
  <key>LimitLoadToSessionType</key><string>Aqua</string>
</dict>
</plist>
"#
    ))
}
