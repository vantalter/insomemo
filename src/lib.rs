mod config;
mod engine;
mod login;
mod native;
#[cfg(any(target_os = "linux", test))]
mod panel;
mod report;
mod storage;
#[cfg(any(target_os = "linux", test))]
mod tray_svg;
mod updates;
#[cfg(any(target_os = "linux", test))]
mod wayland;

use config::Config;
use engine::{Engine, Scope};
use native::{Layout, cstring};
use std::{
    cell::RefCell,
    ffi::{CStr, c_char, c_int},
    path::PathBuf,
};
use storage::Store;

struct App {
    engine: Engine,
    store: Store,
    layouts: Vec<Layout>,
    error: String,
    /// Persistent condition (missing permission) shown when no error is active.
    warning: String,
    save_failed: bool,
    save_error: Option<String>,
    fatal_error: Option<String>,
    login: login::Status,
    /// The `--config` and `--state-dir` options this run was given, which Launch
    /// at Login keeps so the next login uses the same settings and memory.
    startup_args: Vec<String>,
    update_status: updates::Status,
    /// A manual check's result that no notification could show, kept on the
    /// menu's update line until the next check or the native side clears it.
    update_notice: String,
    manual_update_check: bool,
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
    #[cfg(target_os = "linux")]
    static WAYLAND: RefCell<Option<wayland::Backend>> = const { RefCell::new(None) };
}

fn installed_layouts() -> Result<Vec<Layout>, String> {
    #[cfg(target_os = "linux")]
    if let Some(result) = WAYLAND.with(|w| w.borrow_mut().as_mut().map(|b| b.layouts())) {
        return result;
    }
    native::layouts()
}

/// This platform as the bug report form's Platform options name it.
fn platform() -> &'static str {
    #[cfg(target_os = "linux")]
    if let Some(name) = WAYLAND.with(|w| w.borrow().as_ref().map(|b| b.platform())) {
        return name;
    }
    if cfg!(target_os = "macos") {
        "macOS"
    } else {
        "Linux X11"
    }
}

fn select_layout(layout: &str) -> bool {
    #[cfg(target_os = "linux")]
    if let Some(result) = WAYLAND.with(|w| w.borrow_mut().as_mut().map(|b| b.select(layout))) {
        if let Err(e) = &result {
            eprintln!("insomemo: {e}");
        }
        return result.is_ok();
    }
    unsafe { native::native_set_layout(cstring(layout).as_ptr()) != 0 }
}

/// Pin/forget menu contents, labelled here so both trays read the same text.
fn context_token(engine: &Engine) -> Option<String> {
    engine.active.as_ref().map(|context| {
        serde_json::to_string(&(
            &context.app,
            &context.key,
            &context.site_key,
            &engine.current_layout,
        ))
        .unwrap()
    })
}

fn scope_action(engine: &mut Engine, scope: &str, token: &str, pin: bool) -> bool {
    if context_token(engine).as_deref() != Some(token) {
        return false;
    }
    Scope::parse(scope).is_some_and(|scope| {
        if pin {
            engine.toggle_pin(scope)
        } else {
            engine.forget(scope)
        }
    })
}

fn menu_json(
    engine: &Engine,
    layouts: &[Layout],
    login: login::Status,
    update: &updates::Status,
    update_notice: &str,
    config_dir: &std::path::Path,
) -> String {
    let name = |id: &str| {
        layouts
            .iter()
            .find(|l| l.id == id)
            .map_or_else(|| id.to_owned(), |l| l.name.clone())
    };
    let context = engine.active.as_ref();
    let context_token = context_token(engine);
    let scopes: Vec<_> = engine
        .scopes()
        .into_iter()
        .map(|(scope, pin, learned)| {
            let label = match scope {
                Scope::Tab => "This Tab or Window".to_owned(),
                Scope::Site => format!("This Site ({})", context.map_or("", |c| &c.site)),
                Scope::App => format!("This App ({})", context.map_or("", |c| app_name(&c.app))),
            };
            let pin_label = match &pin {
                Some(layout) => format!("{label}: {}", name(layout)),
                None => label.clone(),
            };
            serde_json::json!({
                "id": scope.id(),
                "label": label,
                "pin_label": pin_label,
                "pinned": pin.is_some(),
                "learned": learned,
            })
        })
        .collect();
    let current = if engine.current_layout.is_empty() {
        "Current Layout".to_owned()
    } else {
        name(&engine.current_layout)
    };
    serde_json::json!({
        "context_token": context_token.unwrap_or_default(),
        "pin_title": format!("Always Use {current} In"),
        "pins": engine.pin_count(),
        "login": login.id(),
        "auto_updates": engine.state.auto_check_updates,
        "update_label": match update.detail() {
            label if label.is_empty() => update_notice.to_owned(),
            label => label,
        },
        "update_available": update.can_open(),
        "update_checking": matches!(update, updates::Status::Checking),
        "version": env!("CARGO_PKG_VERSION"),
        "config_dir": config_dir.to_string_lossy(),
        "scopes": scopes,
    })
    .to_string()
}

/// A readable name for an app identifier: the last part of a macOS bundle
/// identifier or of an executable path. Linux window classes pass through.
fn app_name(id: &str) -> &str {
    match id.rsplit_once('/') {
        Some((_, file)) => file,
        None => id.rsplit('.').next().unwrap_or(id),
    }
}

/// The menu is as wide as its longest item, so the title is shortened.
fn context_label(context: &engine::Context) -> String {
    const TITLE: usize = 40;
    let app = app_name(&context.app);
    let mut title: String = context.title.chars().take(TITLE).collect();
    if title.is_empty() {
        return app.to_owned();
    }
    if context.title.chars().nth(TITLE).is_some() {
        title.pop();
        title.push('…');
    }
    format!("{app}: {title}")
}

fn update_tray() {
    APP.with(|slot| {
        let borrow = slot.borrow();
        let Some(app) = borrow.as_ref() else {
            return;
        };
        let engine = &app.engine;
        let context = engine
            .active
            .as_ref()
            .map(context_label)
            .unwrap_or_else(|| "No focused application".into());
        let layouts = serde_json::to_string(&app.layouts).unwrap();
        let config_dir = app.store.path.parent().unwrap_or(&app.store.path);
        let menu = menu_json(
            engine,
            &app.layouts,
            app.login,
            &app.update_status,
            &app.update_notice,
            config_dir,
        );
        let message = if app.error.is_empty() {
            &app.warning
        } else {
            &app.error
        };
        unsafe {
            native::native_update(
                cstring(&context).as_ptr(),
                engine.paused as i32,
                cstring(message).as_ptr(),
                cstring(&layouts).as_ptr(),
                cstring(&menu).as_ptr(),
            );
        }
    });
}

fn flush() {
    APP.with(|slot| {
        let mut borrow = slot.borrow_mut();
        let Some(app) = borrow.as_mut() else {
            return;
        };
        // A manual change still waiting to settle is the latest choice.
        app.engine.settle();
        if app.engine.dirty {
            match app.store.save(&app.engine.state) {
                Ok(()) => {
                    app.engine.dirty = false;
                    if app.save_failed && app.save_error.as_deref() == Some(app.error.as_str()) {
                        app.error.clear();
                    }
                    app.save_failed = false;
                    app.save_error = None;
                }
                Err(e) => {
                    eprintln!("insomemo: {e}");
                    app.error = e.clone();
                    app.save_error = Some(e);
                    app.save_failed = true;
                }
            }
        }
    });
}

fn start_update_check(manual: bool) {
    let should_start = APP.with(|slot| {
        let mut slot = slot.borrow_mut();
        let Some(app) = slot.as_mut() else {
            return false;
        };
        if app.update_status == updates::Status::Checking {
            return false;
        }
        app.update_status = updates::Status::Checking;
        app.update_notice.clear();
        app.manual_update_check = manual;
        true
    });
    if !should_start {
        return;
    }
    update_tray();
    std::thread::spawn(|| {
        let (kind, value) = match updates::fetch() {
            Ok(updates::Status::Current) => ("current", String::new()),
            Ok(updates::Status::Available(version)) => ("available", version),
            Err(error) => ("failed", error),
            _ => ("failed", "Invalid update result".into()),
        };
        unsafe {
            native::native_post_update_result(cstring(kind).as_ptr(), cstring(&value).as_ptr())
        };
    });
}

fn event(kind: &str, first: &str, second: &str) {
    event_with_context(kind, first, second, "", "");
}

fn event_with_context(kind: &str, first: &str, second: &str, window_id: &str, site: &str) {
    if kind == "update-result" {
        let message = APP.with(|slot| {
            if let Some(app) = slot.borrow_mut().as_mut() {
                app.update_status = match first {
                    "current" => updates::Status::Current,
                    "available" => updates::Status::Available(second.to_owned()),
                    _ => updates::Status::Failed(second.to_owned()),
                };
                let message = app
                    .manual_update_check
                    .then(|| app.update_status.manual_message());
                app.manual_update_check = false;
                return message;
            }
            None
        });
        update_tray();
        if let Some(message) = message {
            unsafe { native::native_show_update_result(cstring(&message).as_ptr()) };
        }
        return;
    }
    if kind == "update-notice" {
        // The notification service did not show a result; first is the text to
        // keep in the menu, or empty to remove it.
        APP.with(|slot| {
            if let Some(app) = slot.borrow_mut().as_mut() {
                app.update_notice = first.to_owned();
            }
        });
        update_tray();
        return;
    }
    if kind == "check-updates" || kind == "check-updates-manual" {
        start_update_check(kind == "check-updates-manual");
        return;
    }
    if kind == "open-updates" {
        unsafe { native::native_open_updates_page() };
        return;
    }
    if kind == "report" {
        report::open(&report::url(platform()));
        return;
    }

    if kind == "ended" {
        // The compositor or X server is gone, as at logout. Stopping then is
        // not a failure, so the exit status stays 0.
        eprintln!("insomemo: {first}; stopping");
        event("quit", "", "");
        return;
    }
    if kind == "fatal" {
        // launch() prints the error once, as the reason for the exit.
        APP.with(|slot| {
            if let Some(app) = slot.borrow_mut().as_mut() {
                app.fatal_error = Some(first.to_owned());
                app.error = first.to_owned();
            }
        });
        event("quit", "", "");
        return;
    }
    #[cfg(target_os = "linux")]
    if kind == "appearance" {
        // first: Cinnamon's theme name, "-" outside Cinnamon; second: color-scheme.
        let theme = (first != "-").then_some(first);
        let ink = panel::ink(theme, second.parse().unwrap_or(0));
        unsafe { native::native_set_icon_ink((ink == tray_svg::Ink::Dark) as i32) }
        return;
    }
    #[cfg(target_os = "linux")]
    if kind == "refresh-layout" {
        let result = WAYLAND.with(|w| w.borrow().as_ref().map(|b| b.current_layout()));
        if let Some(result) = result {
            match result {
                Ok(e) => event(&e.0, &e.1, &e.2),
                Err(e) => event("error", &e, ""),
            }
        }
        return;
    }
    #[cfg(target_os = "linux")]
    if kind == "io" || kind == "ready" {
        let events = WAYLAND.with(|w| {
            w.borrow_mut().as_mut().map(|b| {
                if kind == "ready" {
                    b.snapshot()
                } else {
                    b.events()
                }
            })
        });
        if let Some(events) = events {
            match events {
                Ok(events) => {
                    for e in events {
                        event(&e.0, &e.1, &e.2);
                    }
                }
                Err(e) => event("fatal", &e, ""),
            }
        }
        if kind == "io" {
            return;
        }
    }
    if kind == "flush" {
        flush();
        update_tray();
        return;
    }
    if kind == "quit" {
        flush();
        unsafe {
            native::native_stop();
        }
        return;
    }
    if kind == "layouts" || kind == "ready" {
        match installed_layouts() {
            Ok(layouts) => APP.with(|s| {
                if let Some(app) = s.borrow_mut().as_mut() {
                    app.layouts = layouts;
                    // Also refreshed on menu open: System Settings can change it.
                    app.login = login::status();
                }
            }),
            Err(e) => event("error", &e, ""),
        }
    }
    let (desired, save) = APP.with(|slot| {
        let mut borrow = slot.borrow_mut();
        let Some(app) = borrow.as_mut() else {
            return (None, false);
        };
        let engine = &mut app.engine;
        let mut save = false;
        let desired = match kind {
            "context" => engine.focus_site(first, second, window_id, site),
            #[cfg(target_os = "linux")]
            "context-observed" => {
                engine.observe_focus(first, second);
                None
            }
            #[cfg(target_os = "linux")]
            "restore-context" => engine.restore_observed(),
            "layout" => {
                save = engine.layout_changed(first);
                None
            }
            "layout-forced" => {
                // The system's doing, not a choice: followed, not learned.
                engine.selected(first, true);
                None
            }
            "pause" => engine.toggle_pause(),
            "default" => {
                if app.layouts.iter().any(|l| l.id == first) {
                    save = true;
                    engine.force_default(first)
                } else {
                    app.error = "That keyboard layout is no longer installed".into();
                    None
                }
            }
            "clear" => {
                engine.clear();
                save = true;
                None
            }
            "pin" => {
                save = scope_action(engine, first, second, true);
                None
            }
            "forget" => {
                save = scope_action(engine, first, second, false);
                None
            }
            "clear-pins" => {
                engine.clear_pins();
                save = true;
                None
            }
            "auto-updates" => {
                engine.state.auto_check_updates = !engine.state.auto_check_updates;
                engine.dirty = true;
                save = true;
                None
            }
            "login-toggle" => {
                match login::set(matches!(app.login, login::Status::Off), &app.startup_args) {
                    Ok(status) => app.login = status,
                    Err(e) => {
                        eprintln!("insomemo: {e}");
                        app.error = e;
                        app.login = login::status();
                    }
                }
                None
            }
            "warning" => {
                app.warning = first.into();
                None
            }
            "error" => {
                // A condition that persists, such as a missing keyboard, is
                // reported by several queries; print it once.
                if app.error != first {
                    eprintln!("insomemo: {first}");
                }
                app.error = first.into();
                None
            }
            _ => None,
        };
        (desired, save)
    });
    if let Some(layout) = desired {
        let success = select_layout(&layout);
        APP.with(|slot| {
            if let Some(app) = slot.borrow_mut().as_mut() {
                app.engine.selected(&layout, success);
                if success {
                    if !app.save_failed {
                        app.error.clear();
                    }
                    // Only focus-driven restores; menu actions are the user's own switch.
                    let automatic = matches!(kind, "context" | "pause" | "restore-context");
                    if automatic {
                        unsafe { native::native_indicate_switch() }
                    }
                } else {
                    app.error = format!("Cannot select layout {layout}; check installed layouts");
                }
            }
        });
    }
    if save {
        unsafe {
            native::native_schedule_save();
        }
    }
    update_tray();
    if kind == "ready" || kind == "auto-updates" {
        let enabled = APP.with(|slot| {
            slot.borrow()
                .as_ref()
                .is_some_and(|app| app.engine.state.auto_check_updates)
        });
        // Sparkle in the macOS app schedules and runs its own checks.
        let native = unsafe { native::native_set_update_checks(enabled as c_int) } != 0;
        if enabled && !native {
            start_update_check(false);
        }
    }
}

/// # Safety
/// Called on the main thread with non-null, NUL-terminated strings valid for
/// the duration of this callback. Native code must not retain Rust references.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn switcher_event(
    kind: *const c_char,
    first: *const c_char,
    second: *const c_char,
) {
    // Native code guarantees non-null, UTF-8 strings valid for the callback.
    let string = |p| unsafe { CStr::from_ptr(p).to_string_lossy().into_owned() };
    event(&string(kind), &string(first), &string(second));
}

/// # Safety
/// Strings are non-null, NUL-terminated, and valid for this callback on the main thread.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn switcher_context(
    app: *const c_char,
    title: *const c_char,
    window_id: *const c_char,
    site: *const c_char,
) {
    let string = |p| unsafe { CStr::from_ptr(p).to_string_lossy().into_owned() };
    let (app, title) = (string(app), string(title));
    event_with_context("context", &app, &title, &string(window_id), &string(site));
}

/// Prints a line to standard output. A reader that has gone, as when the next
/// command of a pipeline fails to start, ends the output quietly, as it does
/// for other commands; `println!` would panic. Any other failure, such as a
/// full disk behind a redirect, is still an error.
fn out(text: &str) -> Result<(), String> {
    use std::io::Write;
    match writeln!(std::io::stdout(), "{text}") {
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
        result => result.map_err(|e| format!("Cannot write to standard output: {e}")),
    }
}

/// Whether `app` is in `title_tracking_apps`: only then do its titles and
/// sites define contexts, so the native side skips reading a site for other
/// apps. Answers yes when it cannot tell, which only costs that lookup.
///
/// # Safety
/// `app` is a non-null, NUL-terminated string valid for this call on the main thread.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn switcher_tracks(app: *const c_char) -> c_int {
    let app = unsafe { CStr::from_ptr(app) }.to_string_lossy();
    APP.with(|slot| match slot.try_borrow() {
        Ok(slot) => slot.as_ref().is_none_or(|app_state| {
            app_state
                .engine
                .config
                .title_tracking_apps
                .iter()
                .any(|a| *a == app)
        }) as c_int,
        Err(_) => 1,
    })
}

fn run() -> Result<(), String> {
    let config_root = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .ok_or("HOME or XDG_CONFIG_HOME must be set")?;
    let mut dir = config_root.join("insomemo");
    // Keep existing users' learned layouts and the same instance lock. New
    // installations use the new name; explicit --state-dir still takes priority.
    let legacy_dir = config_root.join("input-switcher");
    if !dir.exists() && legacy_dir.is_dir() {
        dir = legacy_dir;
    }
    let mut config_path = None;
    let mut state_dir_arg = None;
    let mut check = false;
    let mut list = false;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--help" | "-h" => {
                out(&format!(
                    "insomemo — context-aware keyboard layout memory\n\nUsage: insomemo [--config PATH] [--state-dir DIR]\n       insomemo --check | --list-layouts | --print-default-config\n\n--check                 Validate configuration and state without starting the daemon\n--list-layouts          Print installed layout IDs as JSON\n--print-default-config  Print the optional config.json template\n--state-dir DIR         Override the private configuration/state directory\n--config PATH           Read configuration from a different JSON file\n--version              Print version\n\nExit status: 0 on success, {EXIT_ALREADY_RUNNING} if another instance owns the state directory, 1 on any other failure.\n\nmacOS: grant Accessibility access for window/tab tracking.\nLinux: X11, Sway, and Hyprland; requires a StatusNotifier tray host."
                ))?;
                return Ok(());
            }
            "--version" | "-V" => {
                out(&format!("insomemo {}", env!("CARGO_PKG_VERSION")))?;
                return Ok(());
            }
            "--print-default-config" => {
                if args.next().is_some() {
                    return Err("--print-default-config takes no additional arguments".into());
                }
                out(&serde_json::to_string_pretty(&Config::default()).unwrap())?;
                return Ok(());
            }
            "--config" => {
                config_path = Some(PathBuf::from(
                    args.next().ok_or("--config requires a path")?,
                ))
            }
            "--state-dir" => {
                let path = PathBuf::from(args.next().ok_or("--state-dir requires a path")?);
                dir = path.clone();
                state_dir_arg = Some(path);
            }
            "--check" => check = true,
            "--list-layouts" => list = true,
            _ => return Err(format!("Unknown argument {arg}; use --help")),
        }
    }
    if check && list {
        return Err("--check and --list-layouts cannot be used together".into());
    }
    // Only options given explicitly: without them, a login finds the same
    // default directory, and its legacy name, as this run did.
    let mut startup_args = Vec::new();
    for (option, path) in [("--config", &config_path), ("--state-dir", &state_dir_arg)] {
        if let Some(path) = path {
            // The login entry starts from another directory.
            let path = std::path::absolute(path).unwrap_or_else(|_| path.clone());
            startup_args.push(option.to_owned());
            startup_args.push(path.to_string_lossy().into_owned());
        }
    }
    let explicit_config = config_path.is_some();
    let config = match Config::load(&config_path.unwrap_or_else(|| dir.join("config.json"))) {
        Ok(config) => config,
        Err(error) if list && !explicit_config => {
            eprintln!("insomemo: {error}; listing layouts using the default keyboard");
            Config::default()
        }
        Err(error) => return Err(error),
    };
    if check {
        let store = Store::open(&dir)?;
        let state = store.load()?;
        out(&format!(
            "Configuration valid; {} saved contexts; state: {}",
            state.entries.len(),
            store.path.display()
        ))?;
        return Ok(());
    }
    #[allow(unused_mut)]
    let mut fd = -1;
    #[cfg(target_os = "linux")]
    if let Some(backend) = wayland::Backend::detect(config.keyboard.clone())? {
        fd = backend.fd();
        WAYLAND.with(|w| *w.borrow_mut() = Some(backend));
    }
    if list {
        out(&serde_json::to_string_pretty(&installed_layouts()?).unwrap())?;
        return Ok(());
    }
    let store = Store::open(&dir)?;
    let state = store.load()?;
    APP.with(|slot| {
        *slot.borrow_mut() = Some(App {
            engine: Engine::new(config, state),
            store,
            layouts: Vec::new(),
            error: String::new(),
            warning: String::new(),
            save_failed: false,
            save_error: None,
            fatal_error: None,
            login: login::Status::Unsupported,
            startup_args,
            update_status: updates::Status::Idle,
            update_notice: String::new(),
            manual_update_check: false,
        })
    });
    #[cfg(target_os = "linux")]
    if let Some(dir) = tray_svg::install() {
        unsafe { native::native_set_icon_theme(cstring(&dir.to_string_lossy()).as_ptr()) }
    }
    let status = unsafe { native::native_run(fd) };
    flush();
    let save_error = APP.with(|slot| {
        slot.borrow()
            .as_ref()
            .filter(|app| app.save_failed)
            .map(|app| app.error.clone())
    });
    if status != 0 {
        return Err(format!("Platform backend stopped with status {status}"));
    }
    if let Some(error) = APP.with(|slot| {
        slot.borrow()
            .as_ref()
            .and_then(|app| app.fatal_error.clone())
    }) {
        return Err(error);
    }
    if let Some(error) = save_error {
        return Err(format!("State could not be saved: {error}"));
    }
    Ok(())
}

/// A Finder launch has no visible stderr, so the bundled app reports failures
/// in an alert. Terminal runs, including the bundle's binary, only print.
#[cfg(target_os = "macos")]
fn alert(error: &str) {
    use std::io::IsTerminal;
    let bundled = std::env::current_exe()
        .is_ok_and(|path| path.to_string_lossy().contains(".app/Contents/MacOS/"));
    if bundled && !std::io::stderr().is_terminal() {
        unsafe { native::native_alert(cstring(error).as_ptr()) }
    }
}

/// The exit status of a copy that finds another one running: sysexits'
/// EX_TEMPFAIL, "not really an error". The systemd units do not restart a copy
/// that exits with it.
const EXIT_ALREADY_RUNNING: i32 = 75;

/// Runs Insomemo and returns the process exit status.
pub fn launch() -> i32 {
    match run() {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("insomemo: {error}");
            #[cfg(target_os = "macos")]
            alert(&error);
            if error == storage::BUSY {
                EXIT_ALREADY_RUNNING
            } else {
                1
            }
        }
    }
}

/// Entry point for the macOS app, which Xcode links as a static library.
#[unsafe(no_mangle)]
pub extern "C" fn insomemo_main() -> c_int {
    launch()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stale_scope_actions_do_not_change_the_new_context() {
        let mut engine = Engine::new(Config::default(), engine::State::default());
        engine.layout_changed("en");
        engine.focus("first", "");
        let old = context_token(&engine).unwrap();
        engine.focus("second", "");
        engine.layout_changed("ua");
        let entries = engine.state.entries.clone();
        assert!(!scope_action(&mut engine, "app", &old, true));
        assert!(!scope_action(&mut engine, "app", &old, false));
        assert!(engine.state.pins.is_empty());
        assert_eq!(engine.state.entries, entries);
        let current = context_token(&engine).unwrap();
        assert!(scope_action(&mut engine, "app", &current, true));
        assert_eq!(
            engine.state.pins.get("second").map(String::as_str),
            Some("ua")
        );
        engine.layout_changed("en");
        assert!(!scope_action(&mut engine, "app", &current, true));
    }

    #[test]
    fn menu_state_gives_settings_the_version_and_config_folder() {
        let engine = Engine::new(Config::default(), engine::State::default());
        let menu = menu_json(
            &engine,
            &[],
            login::Status::Off,
            &updates::Status::Idle,
            "",
            std::path::Path::new("/home/user/.config/insomemo"),
        );
        let menu: serde_json::Value = serde_json::from_str(&menu).unwrap();
        assert_eq!(menu["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(menu["config_dir"], "/home/user/.config/insomemo");
        assert_eq!(menu["login"], "off");
        assert_eq!(menu["auto_updates"], false);
        assert_eq!(menu["update_checking"], false);
    }

    #[test]
    fn an_undelivered_result_fills_only_an_empty_update_line() {
        let engine = Engine::new(Config::default(), engine::State::default());
        let label = |update: &updates::Status, notice: &str| {
            let menu = menu_json(
                &engine,
                &[],
                login::Status::Off,
                update,
                notice,
                std::path::Path::new("/c"),
            );
            let menu: serde_json::Value = serde_json::from_str(&menu).unwrap();
            menu["update_label"].as_str().unwrap().to_owned()
        };
        // "Up to date" has no label of its own, so the notice shows.
        assert_eq!(
            label(&updates::Status::Current, "Insomemo is up to date."),
            "Insomemo is up to date."
        );
        assert_eq!(label(&updates::Status::Current, ""), "");
        // Results with a label keep it.
        assert_eq!(
            label(&updates::Status::Available("v1.0.0".into()), "stale"),
            "Version v1.0.0 available — Open Releases…"
        );
        assert_eq!(
            label(&updates::Status::Checking, "stale"),
            "Checking for updates…"
        );
    }

    #[test]
    fn site_lookups_are_asked_for_only_for_tracked_apps() {
        let ask = |app: &str| unsafe { switcher_tracks(cstring(app).as_ptr()) };
        // Before the app state exists, the lookup is not skipped.
        APP.with(|slot| *slot.borrow_mut() = None);
        assert_eq!(ask("com.apple.mail"), 1);
        let dir = std::env::temp_dir().join(format!("insomemo-tracks-{}", std::process::id()));
        let config = Config {
            title_tracking_apps: vec!["com.google.Chrome".into()],
            ..Config::default()
        };
        APP.with(|slot| {
            *slot.borrow_mut() = Some(App {
                engine: Engine::new(config, engine::State::default()),
                store: Store::open(&dir).unwrap(),
                layouts: Vec::new(),
                error: String::new(),
                warning: String::new(),
                save_failed: false,
                save_error: None,
                fatal_error: None,
                login: login::Status::Unsupported,
                startup_args: Vec::new(),
                update_status: updates::Status::Idle,
                update_notice: String::new(),
                manual_update_check: false,
            })
        });
        assert_eq!(ask("com.google.Chrome"), 1);
        assert_eq!(ask("com.apple.mail"), 0);
        // While Rust is busy, the answer is the safe one.
        APP.with(|slot| {
            let _busy = slot.borrow_mut();
            assert_eq!(ask("com.apple.mail"), 1);
        });
        APP.with(|slot| *slot.borrow_mut() = None);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn context_labels_are_short_and_name_the_app() {
        assert_eq!(app_name("com.apple.Safari"), "Safari");
        assert_eq!(app_name("/opt/tools/editor"), "editor");
        assert_eq!(app_name("Google-chrome"), "Google-chrome");
        let mut context = engine::Context {
            app: "com.apple.Safari".into(),
            title: "vantalter/insomemo: An event-driven, context-aware keyboard layout switcher"
                .into(),
            key: String::new(),
            window_id: String::new(),
            session: false,
            site: String::new(),
            site_key: None,
        };
        assert_eq!(
            context_label(&context),
            "Safari: vantalter/insomemo: An event-driven, co…"
        );
        context.title = "Inbox".into();
        assert_eq!(context_label(&context), "Safari: Inbox");
        context.title.clear();
        assert_eq!(context_label(&context), "Safari");
    }
}
