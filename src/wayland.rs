//! Compositor IPC only: subscriptions wake GLib's fd source; no polling or shell.
#![cfg_attr(not(target_os = "linux"), allow(dead_code))]
use crate::native::Layout;
use serde_json::{Value, json};
use std::{
    io::{Read, Write},
    os::{fd::AsRawFd, unix::net::UnixStream},
    path::PathBuf,
    time::Duration,
};

pub type Event = (String, String, String);
const LIMIT: usize = 4 * 1024 * 1024;

enum Protocol {
    Sway,
    Hyprland,
}
pub struct Backend {
    protocol: Protocol,
    commands: PathBuf,
    stream: UnixStream,
    buffer: Vec<u8>,
    keyboard: Option<String>,
}

fn connection(path: &std::path::Path) -> Result<UnixStream, String> {
    let socket = UnixStream::connect(path).map_err(|e| format!("{}: {e}", path.display()))?;
    socket
        .set_read_timeout(Some(Duration::from_secs(2)))
        .map_err(|e| e.to_string())?;
    socket
        .set_write_timeout(Some(Duration::from_secs(2)))
        .map_err(|e| e.to_string())?;
    Ok(socket)
}

fn sway_send(stream: &mut UnixStream, kind: u32, payload: &str) -> Result<(), String> {
    let mut packet = b"i3-ipc".to_vec();
    packet.extend((payload.len() as u32).to_ne_bytes());
    packet.extend(kind.to_ne_bytes());
    packet.extend(payload.as_bytes());
    stream.write_all(&packet).map_err(|e| e.to_string())
}

fn sway_reply(stream: &mut UnixStream) -> Result<Value, String> {
    let mut header = [0; 14];
    stream.read_exact(&mut header).map_err(|e| e.to_string())?;
    let size = frame_size(&header)?;
    let mut bytes = vec![0; size];
    stream.read_exact(&mut bytes).map_err(|e| e.to_string())?;
    serde_json::from_slice(&bytes).map_err(|e| e.to_string())
}

fn frame_size(header: &[u8]) -> Result<usize, String> {
    if header.len() < 14 || &header[..6] != b"i3-ipc" {
        return Err("Invalid Sway IPC header".into());
    }
    let size = u32::from_ne_bytes(header[6..10].try_into().unwrap()) as usize;
    if size > LIMIT {
        return Err("Sway IPC message exceeds 4 MiB".into());
    }
    Ok(size)
}

fn focused(node: &Value) -> Option<&Value> {
    if node["focused"].as_bool() == Some(true) {
        return Some(node);
    }
    for field in ["nodes", "floating_nodes"] {
        if let Some(children) = node[field].as_array() {
            for child in children {
                if let Some(found) = focused(child) {
                    return Some(found);
                }
            }
        }
    }
    None
}
fn text(value: &Value, key: &str) -> String {
    value[key].as_str().unwrap_or("").into()
}
fn layout(name: &str) -> Layout {
    let lower = name.to_lowercase();
    let code = if lower.contains("ukrain") {
        "UA".into()
    } else if lower.contains("english") {
        "EN".into()
    } else {
        name.chars()
            .filter(|c| c.is_alphabetic())
            .take(2)
            .collect::<String>()
            .to_uppercase()
    };
    Layout {
        id: format!("xkb:{name}"),
        name: name.into(),
        code,
    }
}

impl Backend {
    pub fn detect(keyboard: Option<String>) -> Result<Option<Self>, String> {
        if let Some(path) = std::env::var_os("SWAYSOCK") {
            let commands = PathBuf::from(path);
            let mut stream = connection(&commands)?;
            sway_send(
                &mut stream,
                2,
                r#"["window","input","workspace","shutdown"]"#,
            )?;
            if sway_reply(&mut stream)?["success"] != true {
                return Err("Sway refused event subscription".into());
            }
            stream.set_nonblocking(true).map_err(|e| e.to_string())?;
            return Ok(Some(Self {
                protocol: Protocol::Sway,
                commands,
                stream,
                buffer: vec![],
                keyboard,
            }));
        }
        if let Some(signature) = std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE") {
            let runtime =
                std::env::var_os("XDG_RUNTIME_DIR").ok_or("Hyprland requires XDG_RUNTIME_DIR")?;
            let root = PathBuf::from(runtime).join("hypr").join(signature);
            let stream = connection(&root.join(".socket2.sock"))?;
            stream.set_nonblocking(true).map_err(|e| e.to_string())?;
            return Ok(Some(Self {
                protocol: Protocol::Hyprland,
                commands: root.join(".socket.sock"),
                stream,
                buffer: vec![],
                keyboard,
            }));
        }
        if std::env::var_os("WAYLAND_DISPLAY").is_some()
            || std::env::var("XDG_SESSION_TYPE").as_deref() == Ok("wayland")
        {
            return Err("This Wayland compositor is not supported. Use Sway or Hyprland. GNOME/KDE require a compositor extension; XWayland cannot observe native Wayland windows.".into());
        }
        Ok(None)
    }

    /// The bug report form's name for this compositor.
    pub fn platform(&self) -> &'static str {
        match self.protocol {
            Protocol::Sway => "Linux Sway",
            Protocol::Hyprland => "Linux Hyprland",
        }
    }

    pub fn fd(&self) -> i32 {
        self.stream.as_raw_fd()
    }
    fn request(&self, kind: u32, payload: &str) -> Result<Value, String> {
        let mut stream = connection(&self.commands)?;
        match self.protocol {
            Protocol::Sway => {
                sway_send(&mut stream, kind, payload)?;
                sway_reply(&mut stream)
            }
            Protocol::Hyprland => {
                stream
                    .write_all(payload.as_bytes())
                    .map_err(|e| e.to_string())?;
                let mut bytes = Vec::new();
                stream
                    .take((LIMIT + 1) as u64)
                    .read_to_end(&mut bytes)
                    .map_err(|e| e.to_string())?;
                if bytes.len() > LIMIT {
                    return Err("Hyprland IPC message exceeds 4 MiB".into());
                }
                if bytes == b"ok" {
                    return Ok(json!({"success": true}));
                }
                serde_json::from_slice(&bytes).map_err(|e| format!("Invalid Hyprland reply: {e}"))
            }
        }
    }

    fn keyboard(&self) -> Result<Value, String> {
        let value = match self.protocol {
            Protocol::Sway => self.request(100, "")?,
            Protocol::Hyprland => self.request(0, "j/devices")?["keyboards"].clone(),
        };
        let all = value
            .as_array()
            .ok_or("Compositor returned no keyboard list")?;
        let keyboards: Vec<_> = all
            .iter()
            .filter(|v| matches!(self.protocol, Protocol::Hyprland) || v["type"] == "keyboard")
            .collect();
        let key = match self.protocol {
            Protocol::Sway => "identifier",
            Protocol::Hyprland => "name",
        };
        select_keyboard(&keyboards, key, self.keyboard.as_deref())
    }

    fn keyboard_layouts(&self, keyboard: &Value) -> Result<Vec<Layout>, String> {
        match self.protocol {
            Protocol::Sway => keyboard["xkb_layout_names"]
                .as_array()
                .ok_or_else(|| "Sway did not expose keyboard layouts".into())
                .map(|names| names.iter().filter_map(Value::as_str).map(layout).collect()),
            Protocol::Hyprland => hypr_layouts(keyboard),
        }
    }

    pub fn layouts(&mut self) -> Result<Vec<Layout>, String> {
        self.keyboard_layouts(&self.keyboard()?)
    }

    pub fn select(&mut self, id: &str) -> Result<(), String> {
        let keyboard = self.keyboard()?;
        let layouts = self.keyboard_layouts(&keyboard)?;
        let index = layouts
            .iter()
            .position(|l| l.id == id)
            .ok_or("Saved layout is no longer configured")?;
        match self.protocol {
            Protocol::Sway => {
                let name =
                    serde_json::to_string(&keyboard["identifier"]).map_err(|e| e.to_string())?;
                let response =
                    self.request(0, &format!("input {name} xkb_switch_layout {index}"))?;
                if !response
                    .as_array()
                    .is_some_and(|r| !r.is_empty() && r.iter().all(|v| v["success"] == true))
                {
                    return Err(format!("Sway rejected layout selection: {response}"));
                }
            }
            Protocol::Hyprland => {
                let name = text(&keyboard, "name");
                if !name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "-_.:".contains(c))
                {
                    return Err("Unsupported keyboard name in Hyprland IPC".into());
                }
                if self.request(0, &format!("/switchxkblayout {name} {index}"))?["success"] != true
                {
                    return Err("Hyprland rejected layout selection".into());
                }
            }
        }
        Ok(())
    }

    fn context(&self) -> Result<Event, String> {
        let (app, title) = match self.protocol {
            Protocol::Sway => {
                let tree = self.request(4, "")?;
                let node = focused(&tree).cloned().unwrap_or(Value::Null);
                let app = node["app_id"]
                    .as_str()
                    .or_else(|| node["window_properties"]["class"].as_str())
                    .unwrap_or("")
                    .to_owned();
                (app, text(&node, "name"))
            }
            Protocol::Hyprland => {
                let window = self.request(0, "j/activewindow")?;
                (text(&window, "class"), text(&window, "title"))
            }
        };
        Ok(("context".into(), app, title))
    }

    pub fn current_layout(&self) -> Result<Event, String> {
        let keyboard = self.keyboard()?;
        let name = match self.protocol {
            Protocol::Sway => text(&keyboard, "xkb_active_layout_name"),
            Protocol::Hyprland => text(&keyboard, "active_keymap"),
        };
        if name.is_empty() {
            return Err("Compositor did not expose the active keyboard layout".into());
        }
        Ok(("layout".into(), layout(&name).id, String::new()))
    }

    pub fn snapshot(&mut self) -> Result<Vec<Event>, String> {
        let mut events = vec![reported(self.current_layout())];
        append_context(&mut events, self.context());
        Ok(events)
    }

    pub fn events(&mut self) -> Result<Vec<Event>, String> {
        let mut chunk = [0; 8192];
        loop {
            match self.stream.read(&mut chunk) {
                // The compositor went away, as at logout: the session is over.
                Ok(0) => return Ok(vec![ended("The compositor closed its connection")]),
                Ok(n) => self.buffer.extend_from_slice(&chunk[..n]),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e.to_string()),
            }
            if self.buffer.len() > LIMIT {
                return Err("Compositor event buffer exceeds 4 MiB".into());
            }
        }
        // false = focus notification, true = input notification. Retain their
        // ordering even though we query the compositor's latest state once.
        let mut changes = Vec::new();
        let mut layouts = false;
        match self.protocol {
            Protocol::Sway => {
                while self.buffer.len() >= 14 {
                    let size = frame_size(&self.buffer[..14])?;
                    if self.buffer.len() < 14 + size {
                        break;
                    }
                    let kind =
                        u32::from_ne_bytes(self.buffer[10..14].try_into().unwrap()) & 0x7fff_ffff;
                    let data: Value = serde_json::from_slice(&self.buffer[14..14 + size])
                        .map_err(|e| e.to_string())?;
                    match kind {
                        0 | 3 => changes.push(false),
                        21 => {
                            changes.push(true);
                            layouts |= data["change"] != "xkb_layout";
                        }
                        6 => return Ok(vec![ended("Sway is shutting down")]),
                        _ => (),
                    }
                    self.buffer.drain(..14 + size);
                }
            }
            Protocol::Hyprland => {
                while let Some(end) = self.buffer.iter().position(|c| *c == b'\n') {
                    let line = String::from_utf8_lossy(&self.buffer[..end]);
                    let kind = line.split_once(">>").map(|(kind, _)| kind).unwrap_or("");
                    match kind {
                        "activewindow" | "activewindowv2" | "windowtitle" | "windowtitlev2"
                        | "workspace" => changes.push(false),
                        "activelayout" => changes.push(true),
                        "configreloaded" => {
                            changes.push(true);
                            layouts = true;
                        }
                        _ => (),
                    }
                    self.buffer.drain(..=end);
                }
            }
        }
        let mut events = Vec::new();
        if layouts {
            events.push(("layouts".into(), String::new(), String::new()));
        }
        let first_focus = changes.iter().position(|input| !input);
        let last_focus = changes.iter().rposition(|input| !input);
        let last_input = changes.iter().rposition(|input| *input);
        if let Some(first_focus) = first_focus {
            let context = self.context();
            if let Some(last_input) = last_input {
                // Read before any restore changes the OS layout. Reading after
                // restore loses a user's choice or learns it in the wrong app.
                let current = self.current_layout();
                match (context, current) {
                    (Ok(mut context), Ok(layout)) if last_input > last_focus.unwrap() => {
                        context.0 = "context-observed".into();
                        events.extend([
                            context,
                            layout,
                            ("restore-context".into(), String::new(), String::new()),
                        ]);
                    }
                    (Ok(context), Ok(layout)) => {
                        if last_input >= first_focus {
                            // Several windows crossed this batch. Without a
                            // historical context snapshot the choice is ambiguous.
                            events.push(empty_context());
                        }
                        events.extend([layout, context]);
                    }
                    (context, current) => {
                        // Do not learn against an old context when either query
                        // failed; a later successful focus query restores tracking.
                        events.push(empty_context());
                        if let Err(error) = context {
                            events.push(("error".into(), error, String::new()));
                        }
                        events.push(reported(current));
                    }
                }
            } else {
                append_context(&mut events, context);
            }
        } else if last_input.is_some() {
            events.push(("refresh-layout".into(), String::new(), String::new()));
        }
        Ok(events)
    }
}

/// The end of the session: Insomemo stops, and it is not a failure.
fn ended(reason: &str) -> Event {
    ("ended".into(), reason.into(), String::new())
}

/// The keyboard to track: the one named in the configuration, or else the
/// compositor's main keyboard or its first.
fn select_keyboard(
    keyboards: &[&Value],
    key: &str,
    configured: Option<&str>,
) -> Result<Value, String> {
    let selected = match configured {
        Some(name) => keyboards.iter().find(|v| v[key].as_str() == Some(name)),
        None => keyboards
            .iter()
            .find(|v| v["main"] == true)
            .or_else(|| keyboards.first()),
    };
    match (selected, configured) {
        (Some(keyboard), _) => Ok((*keyboard).clone()),
        (None, Some(name)) => Err(format!(
            "No keyboard named {name:?}; check the keyboard config field"
        )),
        (None, None) => Err("No keyboard found".into()),
    }
}

fn empty_context() -> Event {
    ("context".into(), String::new(), String::new())
}

fn append_context(events: &mut Vec<Event>, context: Result<Event, String>) {
    if context.is_err() {
        events.push(empty_context());
    }
    events.push(reported(context));
}

/// Turns a failed compositor query into a tray error instead of a fatal one.
fn reported(result: Result<Event, String>) -> Event {
    result.unwrap_or_else(|e| ("error".into(), e, String::new()))
}

#[cfg(target_os = "linux")]
fn hypr_layouts(keyboard: &Value) -> Result<Vec<Layout>, String> {
    use crate::native::cstring;
    use std::ffi::{CStr, c_char};
    unsafe extern "C" {
        fn native_xkb_names(layouts: *const c_char, variants: *const c_char) -> *mut c_char;
        fn native_free(value: *mut c_char);
    }
    unsafe {
        let ptr = native_xkb_names(
            cstring(&text(keyboard, "layout")).as_ptr(),
            cstring(&text(keyboard, "variant")).as_ptr(),
        );
        if ptr.is_null() {
            return Err("Cannot compile Hyprland XKB layout names".into());
        }
        let names: Result<Vec<String>, _> = serde_json::from_slice(CStr::from_ptr(ptr).to_bytes());
        native_free(ptr);
        Ok(names
            .map_err(|e| e.to_string())?
            .iter()
            .map(|s| layout(s))
            .collect())
    }
}
#[cfg(not(target_os = "linux"))]
fn hypr_layouts(_: &Value) -> Result<Vec<Layout>, String> {
    Err("Only available on Linux".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::Config,
        engine::{Engine, Entry, State},
    };
    use std::{
        os::unix::net::UnixListener,
        sync::atomic::{AtomicUsize, Ordering},
    };

    fn test_engine() -> Engine {
        let mut state = State::default();
        state.entries.insert(
            "second".into(),
            Entry {
                layout: "xkb:German".into(),
                used: 1,
            },
        );
        let mut engine = Engine::new(Config::default(), state);
        engine.layout_changed("xkb:English (US)");
        engine.focus("first", "First");
        engine
    }

    fn apply(engine: &mut Engine, events: Vec<Event>) {
        for (kind, first, second) in events {
            let desired = match kind.as_str() {
                "context" => engine.focus(&first, &second),
                "context-observed" => {
                    engine.observe_focus(&first, &second);
                    None
                }
                "restore-context" => engine.restore_observed(),
                "layout" => {
                    engine.layout_changed(&first);
                    None
                }
                "error" => None,
                other => panic!("unexpected event {other}"),
            };
            if let Some(layout) = desired {
                engine.selected(&layout, true);
            }
        }
        engine.settle();
    }

    #[test]
    fn keyboard_errors_say_whether_one_was_configured() {
        let main = json!({"name": "kbd", "main": true});
        let other = json!({"name": "other"});
        let both = [&other, &main];
        assert_eq!(select_keyboard(&both, "name", None).unwrap(), main);
        assert_eq!(
            select_keyboard(&both, "name", Some("other")).unwrap(),
            other
        );
        assert_eq!(
            select_keyboard(&[], "name", None).unwrap_err(),
            "No keyboard found"
        );
        let missing = select_keyboard(&both, "name", Some("usb")).unwrap_err();
        assert!(
            missing.contains("\"usb\"") && missing.contains("keyboard config"),
            "{missing}"
        );
    }

    fn sway_backend() -> (Backend, std::os::unix::net::UnixStream) {
        let (ours, theirs) = std::os::unix::net::UnixStream::pair().unwrap();
        ours.set_nonblocking(true).unwrap();
        let backend = Backend {
            protocol: Protocol::Sway,
            commands: std::path::PathBuf::from("/nonexistent"),
            stream: ours,
            buffer: vec![],
            keyboard: None,
        };
        (backend, theirs)
    }

    #[test]
    fn a_closed_compositor_connection_ends_the_session_instead_of_failing() {
        let (mut backend, theirs) = sway_backend();
        drop(theirs);
        let events = backend.events().unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].0, "ended");
    }

    #[test]
    fn sways_shutdown_event_ends_the_session() {
        let (mut backend, mut theirs) = sway_backend();
        // Event 6 with the event bit set, as Sway sends it.
        theirs
            .write_all(&packet(0x8000_0006, &json!({"change": "exit"})))
            .unwrap();
        let events = backend.events().unwrap();
        assert_eq!(events, vec![ended("Sway is shutting down")]);
    }

    fn packet(kind: u32, payload: &Value) -> Vec<u8> {
        let payload = payload.to_string();
        let mut packet = b"i3-ipc".to_vec();
        packet.extend((payload.len() as u32).to_ne_bytes());
        packet.extend(kind.to_ne_bytes());
        packet.extend(payload.as_bytes());
        packet
    }

    // A real command socket supplies the final compositor snapshot, while the
    // subscription carries notifications in the specified order (true = input).
    fn batch(sway: bool, changes: &[bool], current: &str, context_error: bool) -> Vec<Event> {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "im-review-{}-{}.sock",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let listener = UnixListener::bind(&path).unwrap();
        let context = if sway {
            json!({"focused":true,"app_id":"second","name":"Second"})
        } else {
            json!({"class":"second","title":"Second"})
        };
        let keyboard = if sway {
            json!([{"type":"keyboard","identifier":"kbd","xkb_active_layout_name":current}])
        } else {
            json!({"keyboards":[{"name":"kbd","main":true,"active_keymap":current}]})
        };
        let server = std::thread::spawn(move || {
            for (index, response) in [context, keyboard].into_iter().enumerate() {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                if sway {
                    let mut header = [0; 14];
                    stream.read_exact(&mut header).unwrap();
                    let mut body = vec![0; frame_size(&header).unwrap()];
                    stream.read_exact(&mut body).unwrap();
                } else {
                    let expected = if index == 0 {
                        "j/activewindow"
                    } else {
                        "j/devices"
                    };
                    let mut bytes = vec![0; expected.len()];
                    stream.read_exact(&mut bytes).unwrap();
                    assert_eq!(bytes, expected.as_bytes());
                }
                if index == 0 && context_error {
                    continue;
                }
                let bytes = if sway {
                    packet(0, &response)
                } else {
                    response.to_string().into_bytes()
                };
                stream.write_all(&bytes).unwrap();
            }
        });
        let (reader, mut writer) = UnixStream::pair().unwrap();
        reader.set_nonblocking(true).unwrap();
        let mut backend = Backend {
            protocol: if sway {
                Protocol::Sway
            } else {
                Protocol::Hyprland
            },
            commands: path.clone(),
            stream: reader,
            buffer: vec![],
            keyboard: None,
        };
        for input in changes {
            if sway {
                let payload = if *input {
                    json!({"change":"xkb_layout"})
                } else {
                    json!({"change":"focus"})
                };
                writer
                    .write_all(&packet(0x8000_0000 | if *input { 21 } else { 3 }, &payload))
                    .unwrap();
            } else {
                writer
                    .write_all(if *input {
                        b"activelayout>>kbd,Ukrainian\n"
                    } else {
                        b"activewindow>>second,Second\n"
                    })
                    .unwrap();
            }
        }
        let events = backend.events().unwrap();
        server.join().unwrap();
        std::fs::remove_file(path).unwrap();
        events
    }

    #[test]
    fn manual_choice_before_focus_is_learned_before_restoring_the_new_window() {
        for sway in [true, false] {
            let mut engine = test_engine();
            apply(&mut engine, batch(sway, &[true, false], "Ukrainian", false));
            assert_eq!(engine.state.entries["first"].layout, "xkb:Ukrainian");
            assert_eq!(engine.state.entries["second"].layout, "xkb:German");
            assert_eq!(engine.current_layout, "xkb:German");
        }
    }

    #[test]
    fn manual_choice_after_focus_is_learned_without_an_intervening_restore() {
        for sway in [true, false] {
            let mut engine = test_engine();
            apply(&mut engine, batch(sway, &[false, true], "Ukrainian", false));
            assert!(!engine.state.entries.contains_key("first"));
            assert_eq!(engine.state.entries["second"].layout, "xkb:Ukrainian");
            assert_eq!(engine.current_layout, "xkb:Ukrainian");
        }
    }

    #[test]
    fn automatic_acknowledgements_and_ambiguous_batches_do_not_teach_a_choice() {
        for sway in [true, false] {
            for changes in [&[true, false][..], &[false, true], &[false, true, false]] {
                let mut engine = test_engine();
                apply(&mut engine, batch(sway, changes, "English (US)", false));
                assert!(!engine.state.entries.contains_key("first"));
                assert_eq!(engine.state.entries["second"].layout, "xkb:German");
                assert_eq!(engine.current_layout, "xkb:German");
            }
            let mut engine = test_engine();
            apply(
                &mut engine,
                batch(sway, &[false, true, false], "Ukrainian", false),
            );
            assert!(!engine.state.entries.contains_key("first"));
            assert_eq!(engine.state.entries["second"].layout, "xkb:German");
        }
    }

    #[test]
    fn paused_batches_only_synchronize_the_current_layout() {
        for sway in [true, false] {
            let mut engine = test_engine();
            engine.toggle_pause();
            apply(&mut engine, batch(sway, &[false, true], "Ukrainian", false));
            assert!(engine.paused);
            assert_eq!(engine.current_layout, "xkb:Ukrainian");
            assert!(!engine.state.entries.contains_key("first"));
            assert_eq!(engine.state.entries["second"].layout, "xkb:German");
        }
    }

    #[test]
    fn failed_focus_query_blocks_learning_in_the_same_batch() {
        for sway in [true, false] {
            let mut engine = test_engine();
            apply(&mut engine, batch(sway, &[false, true], "Ukrainian", true));
            assert!(engine.active.is_none());
            assert!(!engine.state.entries.contains_key("first"));
            assert_eq!(engine.state.entries["second"].layout, "xkb:German");
        }
    }

    #[test]
    fn focused_window_in_floating_tree() {
        let tree = json!({"nodes": [{"focused":false}], "floating_nodes": [{"nodes": [{"focused":true,"app_id":"terminal"}]}]});
        assert_eq!(focused(&tree).unwrap()["app_id"], "terminal");
    }
    #[test]
    fn ipc_frames_are_bounded_and_native_endian() {
        let mut packet = b"i3-ipc".to_vec();
        packet.extend(42_u32.to_ne_bytes());
        packet.extend(0_u32.to_ne_bytes());
        assert_eq!(frame_size(&packet).unwrap(), 42);
        packet[6..10].copy_from_slice(&u32::MAX.to_ne_bytes());
        assert!(frame_size(&packet).is_err());
        assert!(frame_size(b"garbage").is_err());
    }
    #[test]
    fn stable_layout_ids_survive_reordering() {
        assert_eq!(layout("Ukrainian").id, "xkb:Ukrainian");
        assert_eq!(layout("Ukrainian").code, "UA");
        assert_eq!(layout("English (US)").code, "EN");
    }

    #[test]
    fn fragmented_sway_events_wait_for_full_frame_and_defer_layout_read() {
        let (reader, mut writer) = UnixStream::pair().unwrap();
        reader.set_nonblocking(true).unwrap();
        let mut backend = Backend {
            protocol: Protocol::Sway,
            commands: PathBuf::new(),
            stream: reader,
            buffer: Vec::new(),
            keyboard: None,
        };
        let payload = r#"{"change":"xkb_layout"}"#;
        let mut packet = b"i3-ipc".to_vec();
        packet.extend((payload.len() as u32).to_ne_bytes());
        packet.extend((0x8000_0000_u32 | 21).to_ne_bytes());
        packet.extend(payload.as_bytes());
        writer.write_all(&packet[..17]).unwrap();
        assert!(backend.events().unwrap().is_empty());
        writer.write_all(&packet[17..]).unwrap();
        let events = backend.events().unwrap();
        assert_eq!(
            events,
            vec![("refresh-layout".into(), String::new(), String::new())]
        );
        assert!(backend.buffer.is_empty());
    }

    #[test]
    fn hyprland_subscription_buffers_partial_lines() {
        let (reader, mut writer) = UnixStream::pair().unwrap();
        reader.set_nonblocking(true).unwrap();
        let mut backend = Backend {
            protocol: Protocol::Hyprland,
            commands: PathBuf::new(),
            stream: reader,
            buffer: Vec::new(),
            keyboard: None,
        };
        writer.write_all(b"activelayout>>keyboard,Ukrain").unwrap();
        assert!(backend.events().unwrap().is_empty());
        writer.write_all(b"ian\n").unwrap();
        assert_eq!(backend.events().unwrap()[0].0, "refresh-layout");
    }

    #[test]
    fn failed_context_query_is_reported_not_fatal() {
        let (reader, mut writer) = UnixStream::pair().unwrap();
        reader.set_nonblocking(true).unwrap();
        let mut backend = Backend {
            protocol: Protocol::Hyprland,
            commands: PathBuf::from("/nonexistent/insomemo.sock"),
            stream: reader,
            buffer: Vec::new(),
            keyboard: None,
        };
        writer.write_all(b"activewindow>>kitty,shell\n").unwrap();
        let events = backend.events().unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0], empty_context());
        assert_eq!(events[1].0, "error");
        let mut engine = test_engine();
        apply(&mut engine, events);
        assert!(engine.active.is_none());
        assert!(!engine.layout_changed("xkb:Ukrainian"));
        engine.settle();
        assert!(!engine.state.entries.contains_key("first"));
    }
}
