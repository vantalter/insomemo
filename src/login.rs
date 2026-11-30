//! Launch at Login. The operating system owns this setting, so it is read back
//! from there rather than stored in `state.json`.
#![cfg_attr(not(target_os = "linux"), allow(dead_code))]
use std::path::Path;
#[cfg(target_os = "linux")]
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// Not available here (macOS 12, or the binary was started outside its app bundle).
    Unsupported,
    Off,
    On,
    /// macOS registered the login item but the user must approve it in System Settings.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    NeedsApproval,
}

impl Status {
    pub fn id(self) -> &'static str {
        match self {
            Status::Unsupported => "unsupported",
            Status::Off => "off",
            Status::On => "on",
            Status::NeedsApproval => "approval",
        }
    }
}

#[cfg(target_os = "macos")]
fn native(action: i32) -> Status {
    match unsafe { crate::native::native_login_item(action) } {
        0 => Status::Off,
        1 => Status::On,
        2 => Status::NeedsApproval,
        _ => Status::Unsupported,
    }
}

#[cfg(target_os = "macos")]
pub fn status() -> Status {
    native(-1)
}

/// Turns launch at login on or off. Asking for it while approval is pending
/// opens System Settings on macOS, where the login item starts the app bundle
/// without options, so `_args` does not apply.
#[cfg(target_os = "macos")]
pub fn set(enabled: bool, _args: &[String]) -> Result<Status, String> {
    let status = native(enabled as i32);
    match (enabled, status) {
        (true, Status::Off) => Err("macOS did not add Insomemo to Login Items".into()),
        (false, Status::On) => Err("macOS did not remove Insomemo from Login Items".into()),
        _ => Ok(status),
    }
}

/// XDG autostart entry, honoured by GNOME, KDE, Xfce, and other desktops that
/// implement the specification.
#[cfg(target_os = "linux")]
fn desktop_file() -> Option<PathBuf> {
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
    Some(config.join("autostart").join("insomemo.desktop"))
}

#[cfg(target_os = "linux")]
pub fn status() -> Status {
    match desktop_file() {
        Some(path) if path.exists() => match std::fs::read_to_string(&path) {
            Ok(contents)
                if contents.lines().any(|line| {
                    matches!(
                        line.trim(),
                        "Hidden=true" | "X-GNOME-Autostart-enabled=false"
                    )
                }) =>
            {
                Status::Off
            }
            Ok(_) => Status::On,
            Err(_) => Status::Off,
        },
        Some(_) => Status::Off,
        None => Status::Unsupported,
    }
}

/// Turns launch at login on or off. The entry starts this executable with
/// `args`, so a login uses the same `--config` and `--state-dir` as this run.
#[cfg(target_os = "linux")]
pub fn set(enabled: bool, args: &[String]) -> Result<Status, String> {
    let path = desktop_file().ok_or("HOME or XDG_CONFIG_HOME must be set")?;
    let executable = std::env::current_exe().map_err(|e| e.to_string())?;
    if enabled {
        enable(&path, &executable, args)?;
    } else {
        remove_entry(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    }
    Ok(status())
}

/// Writes the autostart entry, unless a word of its command line cannot be kept.
fn enable(path: &Path, executable: &Path, args: &[String]) -> Result<(), String> {
    let words =
        std::iter::once(executable.to_string_lossy().into_owned()).chain(args.iter().cloned());
    for word in words {
        // A line break would end the Exec line and start another key, and
        // launchers differ on other control characters, so such a path is
        // refused up front rather than left as an entry that cannot start.
        if word.chars().any(char::is_control) {
            return Err(format!(
                "Launch at Login cannot keep a path with a control character, such as a line break: {word:?}"
            ));
        }
    }
    write_entry(path, executable, args).map_err(|e| format!("{}: {e}", path.display()))
}

fn write_entry(path: &Path, executable: &Path, args: &[String]) -> std::io::Result<()> {
    std::fs::create_dir_all(path.parent().unwrap())?;
    std::fs::write(path, entry(executable, args))
}

fn remove_entry(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

/// One word of the `Exec` line, quoted per the Desktop Entry specification so
/// paths with spaces or reserved characters survive.
fn quote(word: &str) -> String {
    let mut quoted = String::from('"');
    for c in word.chars() {
        if c == '%' {
            quoted.push('%'); // Escape desktop-entry field codes, even inside quotes.
        }
        if matches!(c, '"' | '`' | '$' | '\\') {
            quoted.push('\\');
        }
        quoted.push(c);
    }
    quoted.push('"');
    quoted
}

/// A desktop entry that starts this executable with `args`.
fn entry(executable: &Path, args: &[String]) -> String {
    let words = std::iter::once(executable.to_string_lossy().into_owned())
        .chain(args.iter().cloned())
        .map(|word| quote(&word))
        .collect::<Vec<_>>();
    // Desktop files escape backslashes once more at the string level.
    let exec = words.join(" ").replace('\\', "\\\\");
    format!(
        "[Desktop Entry]\nType=Application\nName=Insomemo\nComment=Remember keyboard layouts for apps and window titles\nExec={exec}\nIcon=input-keyboard\nTerminal=false\nX-GNOME-Autostart-enabled=true\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exec_line_quotes_reserved_characters() {
        let text = entry(Path::new("/home/a b/$bin/in\"so"), &[]);
        assert!(
            text.contains("Exec=\"/home/a b/\\\\$bin/in\\\\\"so\"\n"),
            "{text}"
        );
        assert!(text.starts_with("[Desktop Entry]\n"));
    }

    #[test]
    fn exec_line_escapes_percent_field_codes() {
        let text = entry(Path::new("/home/user/100%/insomemo%f"), &[]);
        assert!(text.contains("Exec=\"/home/user/100%%/insomemo%%f\"\n"));
    }

    #[test]
    fn exec_line_keeps_the_options_a_run_was_given() {
        let args = [
            "--config".to_owned(),
            "/home/a b/config.json".to_owned(),
            "--state-dir".to_owned(),
            "/data/100%/state".to_owned(),
        ];
        let text = entry(Path::new("/usr/bin/insomemo"), &args);
        assert!(
            text.contains(
                "Exec=\"/usr/bin/insomemo\" \"--config\" \"/home/a b/config.json\" \
                 \"--state-dir\" \"/data/100%%/state\"\n"
            ),
            "{text}"
        );
    }

    #[test]
    fn without_options_the_exec_line_is_just_the_executable() {
        let text = entry(Path::new("/usr/bin/insomemo"), &[]);
        assert!(text.contains("Exec=\"/usr/bin/insomemo\"\n"), "{text}");
    }

    #[test]
    fn a_path_with_a_control_character_is_refused_before_anything_is_written() {
        let dir =
            std::env::temp_dir().join(format!("insomemo-login-refuse-{}", std::process::id()));
        let path = dir.join("autostart").join("insomemo.desktop");
        let exe = Path::new("/usr/bin/insomemo");
        for args in [
            vec!["--state-dir".to_owned(), "/tmp/a\nName=Injected".to_owned()],
            vec!["--config".to_owned(), "/tmp/a\rb".to_owned()],
            vec!["--config".to_owned(), "/tmp/a\tb".to_owned()],
        ] {
            let error = enable(&path, exe, &args).unwrap_err();
            assert!(error.contains("control character"), "{error}");
        }
        // The executable's own path is checked too.
        let error = enable(&path, Path::new("/tmp/in\nso"), &[]).unwrap_err();
        assert!(error.contains("control character"), "{error}");
        assert!(!dir.exists(), "a refused entry must not create anything");
    }

    #[test]
    fn unusual_but_plain_paths_are_kept() {
        let dir = std::env::temp_dir().join(format!("insomemo-login-plain-{}", std::process::id()));
        let path = dir.join("autostart").join("insomemo.desktop");
        let args = [
            "--state-dir".to_owned(),
            "/home/ünï cödé/日本語 dir/100%/$x".to_owned(),
        ];
        enable(&path, Path::new("/usr/bin/insomemo"), &args).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(
            text.lines()
                .filter(|line| line.starts_with("Exec="))
                .count(),
            1
        );
        assert!(text.contains("日本語 dir"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn entry_round_trip() {
        let dir = std::env::temp_dir().join(format!("insomemo-login-{}", std::process::id()));
        let path = dir.join("autostart").join("insomemo.desktop");
        write_entry(&path, Path::new("/usr/bin/insomemo"), &[]).unwrap();
        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .contains("Exec=\"/usr/bin/insomemo\"")
        );
        remove_entry(&path).unwrap();
        remove_entry(&path).unwrap();
        assert!(!path.exists());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
