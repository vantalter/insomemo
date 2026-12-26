use crate::config::Config;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

pub const CAPACITY: usize = 200;
/// A layout replaced sooner than this was passed through, as when cycling
/// through input sources, rather than chosen.
pub const SETTLE_TIME: Duration = Duration::from_secs(1);
/// Staying this long in a new context without changing its layout accepts it.
const ACCEPT_TIME: Duration = Duration::from_secs(10);
/// How many of an app's latest new contexts decide its fallback.
const RECENT: usize = 5;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Entry {
    pub layout: String,
    pub used: u64,
}

/// Unknown fields are ignored so a downgrade can read state from a newer build;
/// incompatible formats must bump `version` instead.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct State {
    pub version: u32,
    pub entries: BTreeMap<String, Entry>,
    #[serde(default)]
    pub default_layout: Option<String>,
    /// Explicit "always use this layout" rules; they beat learned layouts and
    /// are never evicted or cleared with the cache.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub pins: BTreeMap<String, String>,
    #[serde(default)]
    pub auto_check_updates: bool,
    /// Per app, the layouts its latest new contexts ended up with, oldest
    /// first; the most common one is the app's fallback. See `leave`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub recent: BTreeMap<String, Vec<String>>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            version: 1,
            entries: BTreeMap::new(),
            default_layout: None,
            pins: BTreeMap::new(),
            auto_check_updates: false,
            recent: BTreeMap::new(),
        }
    }
}

/// How much of the focused context a pin or forget action applies to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    Tab,
    Site,
    App,
}

impl Scope {
    pub const ALL: [Scope; 3] = [Scope::Tab, Scope::Site, Scope::App];

    pub fn id(self) -> &'static str {
        match self {
            Scope::Tab => "tab",
            Scope::Site => "site",
            Scope::App => "app",
        }
    }

    pub fn parse(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|scope| scope.id() == id)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Context {
    pub app: String,
    pub title: String,
    pub key: String,
    pub window_id: String,
    /// Window identities do not survive an app restart, so they are not persisted.
    pub session: bool,
    /// Browser host; its context is the fallback between a page and the app.
    pub site: String,
    pub site_key: Option<String>,
}

/// A manual layout change not yet learned.
struct Choice {
    context: Context,
    layout: String,
    at: Instant,
}

/// A visit to a context that nothing was known about but its app's fallback.
struct NewContext {
    app: String,
    since: Instant,
    chose: bool,
}

pub struct Engine {
    pub config: Config,
    pub state: State,
    pub active: Option<Context>,
    pub current_layout: String,
    pub paused: bool,
    pub dirty: bool,
    pending: Option<String>,
    /// The latest manual change, learned once it settles; see `settle`.
    unsettled: Option<Choice>,
    /// Set while the active context is new; see `leave`.
    new_context: Option<NewContext>,
    /// `observe_focus` saw the context change, and its layout is not applied yet.
    #[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
    restore_due: bool,
    /// Session-only contexts keyed by window identity; bounded like `state.entries`.
    windows: BTreeMap<String, Entry>,
    /// Pins on session-only contexts, which cannot be persisted either.
    window_pins: BTreeMap<String, String>,
    clock: u64,
}

impl Engine {
    pub fn new(config: Config, mut state: State) -> Self {
        // Rebase persisted counters, including malicious/overflowing values.
        let mut order: Vec<_> = state
            .entries
            .iter()
            .map(|(k, v)| (k.clone(), v.used))
            .collect();
        order.sort_by_key(|(_, used)| *used);
        let excess = order.len().saturating_sub(CAPACITY);
        for (key, _) in order.drain(..excess) {
            state.entries.remove(&key);
        }
        for (i, (key, _)) in order.iter().enumerate() {
            state.entries.get_mut(key).unwrap().used = i as u64 + 1;
        }
        let clock = order.len() as u64;
        let mut engine = Self {
            config,
            state,
            active: None,
            current_layout: String::new(),
            paused: false,
            dirty: excess > 0,
            pending: None,
            unsettled: None,
            new_context: None,
            restore_due: false,
            windows: BTreeMap::new(),
            window_pins: BTreeMap::new(),
            clock,
        };
        engine.prune();
        let State {
            entries, recent, ..
        } = &mut engine.state;
        recent.retain(|app, _| entries.contains_key(app));
        for layouts in recent.values_mut() {
            layouts.drain(..layouts.len().saturating_sub(RECENT));
        }
        engine
    }

    #[cfg(test)]
    pub fn focus(&mut self, app: &str, title: &str) -> Option<String> {
        self.focus_window(app, title, "")
    }

    #[cfg(test)]
    pub fn focus_window(&mut self, app: &str, title: &str, window_id: &str) -> Option<String> {
        self.focus_site(app, title, window_id, "")
    }

    pub fn focus_site(
        &mut self,
        app: &str,
        title: &str,
        window_id: &str,
        site: &str,
    ) -> Option<String> {
        if app.is_empty() {
            self.settle();
            self.leave(Instant::now());
            self.active = None;
            self.pending = None;
            return None;
        }
        let title = self.config.clean_title(title);
        let track = self.config.title_tracking_apps.iter().any(|a| a == app);
        let session = track && !window_id.is_empty();
        let key = if session {
            format!(
                "{app}:{}",
                crate::native::title_hash(&format!("window:{window_id}"))
            )
        } else if track && !title.is_empty() {
            let identity = if site.is_empty() {
                title.clone()
            } else {
                serde_json::to_string(&(site, &title)).unwrap()
            };
            format!("{app}:{}", crate::native::title_hash(&identity))
        } else {
            app.to_owned()
        };
        let site_key = (track && !site.is_empty()).then(|| {
            format!(
                "{app}:{}",
                crate::native::title_hash(&format!("site:{site}"))
            )
        });
        self.activate(Context {
            app: app.into(),
            title,
            key,
            window_id: window_id.into(),
            session,
            site: site.into(),
            site_key,
        })
    }

    fn activate(&mut self, context: Context) -> Option<String> {
        let app_id = context.app.clone();
        let app = app_id.as_str();
        let key = context.key.clone();
        let site_key = context.site_key.clone();
        let session = context.session;
        let unchanged = self
            .active
            .as_ref()
            .is_some_and(|c| c.key == key && c.site_key == site_key);
        self.active = Some(context);
        if unchanged {
            return None;
        }
        // Moving on keeps the last choice made in the previous context.
        self.settle();
        self.leave(Instant::now());
        self.pending = None;
        let session_pin = if session {
            self.window_pins.get(&key)
        } else {
            None
        };
        let pinned = session_pin
            .or_else(|| (key != app).then(|| self.state.pins.get(&key)).flatten())
            .or_else(|| self.state.pins.get(site_key.as_ref()?))
            .or_else(|| self.state.pins.get(app))
            .cloned();
        if pinned.is_some() {
            return if self.paused {
                None
            } else {
                self.request(pinned)
            };
        }
        self.clock += 1;
        let exact = if session {
            self.windows.get_mut(&key).map(|e| {
                e.used = self.clock;
                e.layout.clone()
            })
        } else if key != app {
            self.state.entries.get_mut(&key).map(|e| {
                self.dirty = true; // Persist recency on the next save or graceful exit.
                e.used = self.clock;
                e.layout.clone()
            })
        } else {
            None
        };
        let known = exact.is_some()
            || site_key
                .as_ref()
                .is_some_and(|key| self.state.entries.contains_key(key));
        if key != app && !known && !self.paused {
            self.new_context = Some(NewContext {
                app: app.to_owned(),
                since: Instant::now(),
                chose: false,
            });
        }
        let desired = exact
            .or_else(|| {
                let entry = self.state.entries.get_mut(site_key.as_ref()?)?;
                self.dirty = true;
                entry.used = self.clock;
                Some(entry.layout.clone())
            })
            .or_else(|| {
                self.state.entries.get_mut(app).map(|e| {
                    self.dirty = true;
                    e.used = self.clock;
                    e.layout.clone()
                })
            })
            .or_else(|| self.state.default_layout.clone())
            .or_else(|| self.config.default_layout.clone());
        if self.paused {
            return None;
        }
        self.request(desired)
    }

    fn request(&mut self, desired: Option<String>) -> Option<String> {
        let desired = desired.filter(|s| !s.is_empty() && s != &self.current_layout)?;
        self.pending = Some(desired.clone());
        Some(desired)
    }

    /// The native backend confirms a successful selection synchronously. Later
    /// duplicate OS notifications cannot teach an automatic restore as manual.
    pub fn selected(&mut self, layout: &str, success: bool) {
        self.pending = None;
        if success {
            self.current_layout = layout.into();
        }
    }

    pub fn layout_changed(&mut self, layout: &str) -> bool {
        self.layout_changed_at(layout, Instant::now())
    }

    /// Notes a layout change. A manual one is learned later, by `settle`,
    /// unless another replaces it within `SETTLE_TIME`.
    pub fn layout_changed_at(&mut self, layout: &str, now: Instant) -> bool {
        if layout.is_empty() || layout == self.current_layout {
            return false;
        }
        self.current_layout = layout.into();
        if self.pending.as_deref() == Some(layout) {
            self.pending = None;
            return false;
        }
        self.pending = None;
        if self.paused {
            return false;
        }
        let Some(context) = self.active.clone() else {
            return false;
        };
        if let Some(new) = &mut self.new_context {
            new.chose = true;
        }
        if let Some(previous) = self.unsettled.take()
            && now.duration_since(previous.at) >= SETTLE_TIME
        {
            self.learn(previous);
        }
        self.unsettled = Some(Choice {
            context,
            layout: layout.into(),
            at: now,
        });
        true
    }

    /// Learns the latest manual change. Called when focus moves on, before
    /// saving, and before actions that read or change what was learned.
    pub fn settle(&mut self) {
        if let Some(choice) = self.unsettled.take() {
            self.learn(choice);
        }
    }

    /// Ends the visit to a new context. The layout it ends with counts towards
    /// the app's fallback if the user chose one there, or stayed long enough to
    /// accept the one it started with. The most common layout of the latest few
    /// becomes the fallback, so new contexts follow the user's habit; a tie
    /// keeps the fallback there is.
    fn leave(&mut self, now: Instant) {
        let Some(new) = self.new_context.take() else {
            return;
        };
        let accepted = new.chose || now.duration_since(new.since) >= ACCEPT_TIME;
        // Without a fallback there is nothing to accept: a choice makes one.
        let Some(current) = self.state.entries.get(&new.app) else {
            return;
        };
        if !accepted || self.paused || self.current_layout.is_empty() {
            return;
        }
        let current = current.layout.clone();
        let recent = self.state.recent.entry(new.app.clone()).or_default();
        recent.push(self.current_layout.clone());
        recent.drain(..recent.len().saturating_sub(RECENT));
        self.dirty = true;
        let count = |layout: &str| recent.iter().filter(|l| *l == layout).count();
        let mut best = current.as_str();
        for layout in recent.iter() {
            if count(layout) > count(best) {
                best = layout;
            }
        }
        if best != current {
            let best = best.to_owned();
            self.remember(new.app, &best, false);
        }
    }

    fn learn(&mut self, choice: Choice) {
        let Choice {
            context, layout, ..
        } = choice;
        // The first manual choice establishes an app fallback at once; `leave`
        // then keeps it to what the app's new contexts end up with.
        if !self.state.entries.contains_key(&context.app) {
            self.remember(context.app, &layout, false);
        }
        // A site follows its latest choice, so new pages on it start there.
        if let Some(site_key) = context.site_key {
            self.remember(site_key, &layout, false);
        }
        self.remember(context.key, &layout, context.session);
    }

    fn remember(&mut self, key: String, layout: &str, session: bool) {
        self.clock += 1;
        let entry = Entry {
            layout: layout.into(),
            used: self.clock,
        };
        if session {
            self.windows.insert(key, entry);
            evict_least_recent(&mut self.windows);
        } else {
            self.state.entries.insert(key, entry);
            self.dirty = true;
            self.prune();
        }
    }

    fn prune(&mut self) {
        if evict_least_recent(&mut self.state.entries) {
            let State {
                entries, recent, ..
            } = &mut self.state;
            recent.retain(|app, _| entries.contains_key(app));
            self.dirty = true;
        }
    }

    pub fn toggle_pause(&mut self) -> Option<String> {
        self.settle();
        self.new_context = None;
        self.paused = !self.paused;
        self.pending = None;
        if !self.paused {
            return self.restore_context();
        }
        None
    }

    /// Observe a compositor snapshot without switching yet: a manual layout
    /// change in the same batch must be learned before the context is restored.
    #[cfg(any(target_os = "linux", test))]
    pub fn observe_focus(&mut self, app: &str, title: &str) {
        let identity = |engine: &Self| {
            engine
                .active
                .as_ref()
                .map(|c| (c.key.clone(), c.site_key.clone()))
        };
        let before = identity(self);
        let _ = self.focus_site(app, title, "", "");
        self.pending = None;
        let after = identity(self);
        self.restore_due = after.is_some() && after != before;
    }

    /// Applies the layout of a context `observe_focus` saw change, unless the
    /// user chose a layout since: a choice made after the focus change wins,
    /// even over a pin, as it does where focus and layout arrive separately.
    /// Nothing is applied when the context did not change, so a title change
    /// does not undo a layout chosen in the same batch.
    #[cfg(any(target_os = "linux", test))]
    pub fn restore_observed(&mut self) -> Option<String> {
        let due = std::mem::take(&mut self.restore_due);
        if !due || self.unsettled.is_some() {
            return None;
        }
        self.restore_context()
    }

    pub fn restore_context(&mut self) -> Option<String> {
        let context = self.active.take()?;
        // Reuse the normalized identity; cleaning an already-clean title can
        // strip another unread badge or suffix and select a different context.
        self.activate(context)
    }

    pub fn force_default(&mut self, layout: &str) -> Option<String> {
        // The explicit choice replaces a manual change not yet learned.
        self.unsettled = None;
        self.state.default_layout = Some(layout.into());
        // Explicit override for the current context and its application's default.
        if let Some(context) = self.active.clone() {
            // Counts for as many contexts as it takes for a lone one not to undo it.
            self.state
                .recent
                .insert(context.app.clone(), vec![layout.into(); RECENT / 2 + 1]);
            self.new_context = None;
            self.remember(context.app, layout, false);
            if let Some(site_key) = context.site_key {
                self.remember(site_key, layout, false);
            }
            self.remember(context.key, layout, context.session);
        }
        self.dirty = true;
        self.request(Some(layout.into()))
    }

    /// The stored key for `scope` of the focused context, and whether it is session-only.
    fn scope_key(&self, scope: Scope) -> Option<(String, bool)> {
        let context = self.active.as_ref()?;
        match scope {
            Scope::Tab => {
                (context.key != context.app).then(|| (context.key.clone(), context.session))
            }
            Scope::Site => context.site_key.clone().map(|key| (key, false)),
            Scope::App => Some((context.app.clone(), false)),
        }
    }

    /// Scopes available for the focused context, with their pin and whether
    /// a learned layout exists to forget.
    pub fn scopes(&self) -> Vec<(Scope, Option<String>, bool)> {
        Scope::ALL
            .into_iter()
            .filter_map(|scope| {
                let (key, session) = self.scope_key(scope)?;
                let (pins, entries) = if session {
                    (&self.window_pins, &self.windows)
                } else {
                    (&self.state.pins, &self.state.entries)
                };
                Some((scope, pins.get(&key).cloned(), entries.contains_key(&key)))
            })
            .collect()
    }

    pub fn pin_count(&self) -> usize {
        self.state.pins.len() + self.window_pins.len()
    }

    /// Pins the current layout to `scope`, or removes an existing pin there.
    /// Returns whether persistent state changed.
    pub fn toggle_pin(&mut self, scope: Scope) -> bool {
        let Some((key, session)) = self.scope_key(scope) else {
            return false;
        };
        let pins = if session {
            &mut self.window_pins
        } else {
            &mut self.state.pins
        };
        if pins.remove(&key).is_none() {
            if self.current_layout.is_empty() {
                return false;
            }
            pins.insert(key, self.current_layout.clone());
        }
        if !session {
            self.dirty = true;
        }
        !session
    }

    /// Removes the learned layout for `scope`; pins are unaffected.
    /// Returns whether persistent state changed.
    pub fn forget(&mut self, scope: Scope) -> bool {
        self.settle();
        let Some((key, session)) = self.scope_key(scope) else {
            return false;
        };
        if session {
            self.windows.remove(&key);
            return false;
        }
        if scope == Scope::App {
            self.state.recent.remove(&key);
        }
        let removed = self.state.entries.remove(&key).is_some();
        self.dirty |= removed;
        removed
    }

    pub fn clear_pins(&mut self) {
        self.state.pins.clear();
        self.window_pins.clear();
        self.dirty = true;
    }

    pub fn clear(&mut self) {
        self.state.entries.clear();
        self.state.recent.clear();
        self.new_context = None;
        self.windows.clear();
        self.state.default_layout = None;
        self.pending = None;
        self.unsettled = None;
        self.dirty = true;
    }
}

/// Trims `entries` to `CAPACITY`; returns whether anything was evicted.
fn evict_least_recent(entries: &mut BTreeMap<String, Entry>) -> bool {
    let mut evicted = false;
    while entries.len() > CAPACITY {
        let key = entries
            .iter()
            .min_by_key(|(_, v)| v.used)
            .unwrap()
            .0
            .clone();
        entries.remove(&key);
        evicted = true;
    }
    evicted
}

#[cfg(test)]
mod tests {
    use super::*;
    fn engine() -> Engine {
        let config = Config {
            title_tracking_apps: vec!["terminal".into()],
            ..Config::default()
        };
        let mut engine = Engine::new(config, State::default());
        engine.layout_changed("en");
        engine
    }

    #[test]
    fn tabs_restore_without_learning_automatic_changes() {
        let mut e = engine();
        assert_eq!(e.focus("terminal", "one"), None);
        assert!(e.layout_changed("ua"));
        e.focus("terminal", "two");
        assert!(e.layout_changed("en"));
        assert_eq!(e.focus("terminal", "one"), Some("ua".into()));
        assert!(!e.layout_changed("ua"));
        assert_eq!(e.focus("terminal", "two"), Some("en".into()));
        e.selected("en", true);
        assert!(!e.layout_changed("en"));
        assert_eq!(e.state.entries.len(), 3);
    }

    #[test]
    fn native_tabs_with_identical_titles_keep_separate_layouts() {
        let mut e = engine();
        e.focus_window("terminal", "same title", "window-a");
        e.layout_changed("ua");
        e.focus_window("terminal", "same title", "window-b");
        e.layout_changed("en");
        assert_eq!(
            e.focus_window("terminal", "same title", "window-a"),
            Some("ua".into())
        );
        e.selected("ua", true);
        assert_eq!(
            e.focus_window("terminal", "same title", "window-b"),
            Some("en".into())
        );
        assert_eq!(e.active.as_ref().unwrap().title, "same title");
        assert_eq!(e.focus_window("terminal", "new title", "window-b"), None);
        assert_eq!(e.active.as_ref().unwrap().title, "new title");
    }

    #[test]
    fn new_tabs_use_app_fallback_unknown_apps_keep_current() {
        let mut e = engine();
        e.focus("terminal", "one");
        e.layout_changed("ua");
        e.focus("other", "");
        e.layout_changed("en");
        assert_eq!(e.focus("terminal", "new"), Some("ua".into()));
        e.selected("ua", true);
        assert_eq!(e.focus("unknown", ""), None);
    }

    #[test]
    fn pause_freezes_learning_and_resume_restores() {
        let mut e = engine();
        e.focus("terminal", "one");
        e.layout_changed("ua");
        e.toggle_pause();
        assert!(!e.layout_changed("en"));
        assert_eq!(e.toggle_pause(), Some("ua".into()));
    }

    #[test]
    fn failed_restore_does_not_suppress_next_manual_change() {
        let mut e = engine();
        e.focus("app", "");
        e.layout_changed("ua");
        e.focus("other", "");
        e.layout_changed("en");
        assert_eq!(e.focus("app", ""), Some("ua".into()));
        e.selected("ua", false);
        assert!(e.layout_changed("de"));
        e.settle();
        assert_eq!(e.state.entries["app"].layout, "de");
    }

    #[test]
    fn layouts_passed_through_while_cycling_are_not_learned() {
        let mut e = engine();
        let start = Instant::now();
        e.focus("terminal", "one");
        e.layout_changed_at("ru", start);
        e.layout_changed_at("ua", start + Duration::from_millis(300));
        e.focus("terminal", "two");
        assert!(e.state.entries.values().all(|entry| entry.layout == "ua"));
        // The first choice in the app became its fallback, so new tabs use it.
        assert_eq!(e.state.entries["terminal"].layout, "ua");
    }

    #[test]
    fn layouts_kept_for_a_while_are_learned_when_replaced() {
        let mut e = engine();
        let start = Instant::now();
        e.focus("terminal", "one");
        e.layout_changed_at("ua", start);
        e.layout_changed_at("de", start + SETTLE_TIME);
        assert_eq!(e.state.entries["terminal"].layout, "ua");
        // The tab ends on de, so that is what new tabs start with.
        assert_eq!(e.focus("terminal", "two"), None);
        assert_eq!(e.state.entries["terminal"].layout, "de");
    }

    /// Opens a new tab, optionally choosing a layout there, and returns what it
    /// started with.
    fn new_tab(e: &mut Engine, title: &str, choose: Option<&str>) -> String {
        if let Some(layout) = e.focus("terminal", title) {
            e.selected(&layout, true);
        }
        let started = e.current_layout.clone();
        if let Some(layout) = choose {
            e.layout_changed(layout);
        }
        started
    }

    /// As if the user had stayed in the current context for `time`.
    fn stay(e: &mut Engine, time: Duration) {
        e.new_context.as_mut().unwrap().since -= time;
    }

    #[test]
    fn the_fallback_follows_what_new_tabs_end_up_with() {
        let mut e = engine();
        // A fallback saved by an older version, which never changed again.
        let old = Entry {
            layout: "ua".into(),
            used: 1,
        };
        e.state.entries.insert("terminal".into(), old);
        assert_eq!(new_tab(&mut e, "1", Some("en")), "ua");
        assert_eq!(new_tab(&mut e, "2", None), "en");
        stay(&mut e, ACCEPT_TIME);
        // One tab that differs does not change it, nor does a tie.
        assert_eq!(new_tab(&mut e, "3", Some("ua")), "en");
        assert_eq!(new_tab(&mut e, "4", None), "en");
        assert_eq!(new_tab(&mut e, "5", Some("ua")), "en");
        assert_eq!(new_tab(&mut e, "6", None), "en");
        assert_eq!(e.state.recent["terminal"], ["en", "en", "ua", "ua"]);
        // A habit does.
        assert_eq!(new_tab(&mut e, "7", Some("ua")), "en");
        assert_eq!(new_tab(&mut e, "8", None), "ua");
        assert_eq!(e.state.recent["terminal"].len(), RECENT);
    }

    #[test]
    fn passing_through_or_revisiting_a_tab_does_not_count_towards_the_fallback() {
        let mut e = engine();
        new_tab(&mut e, "1", Some("en2"));
        new_tab(&mut e, "2", None); // left at once
        new_tab(&mut e, "1", Some("ua")); // known, so no longer new
        new_tab(&mut e, "3", None);
        assert_eq!(e.state.recent["terminal"], ["en2"]);
        assert_eq!(e.state.entries["terminal"].layout, "en2");
        // An app with no memory does not get one from being looked at.
        e.focus("other", "");
        e.focus("terminal", "3");
        assert!(!e.state.entries.contains_key("other"));
    }

    #[test]
    fn a_forced_default_is_not_undone_by_one_tab_and_forget_clears_the_habit() {
        let mut e = engine();
        new_tab(&mut e, "1", None);
        e.force_default("de");
        e.selected("de", true);
        new_tab(&mut e, "2", Some("ua"));
        assert_eq!(new_tab(&mut e, "3", None), "de");
        assert!(e.forget(Scope::App));
        assert!(e.state.recent.is_empty());
        e.clear();
        assert!(e.state.recent.is_empty());
    }

    #[test]
    fn changes_while_a_system_prompt_is_in_front_are_not_learned() {
        let mut e = engine();
        e.focus("terminal", "one");
        assert!(e.layout_changed("ua"));
        // A password prompt: no context while macOS forces a Latin layout.
        e.focus("", "");
        assert!(!e.layout_changed("en"));
        assert!(!e.layout_changed("ua"));
        assert_eq!(e.focus("terminal", "one"), None);
        assert!(e.state.entries.values().all(|entry| entry.layout == "ua"));
    }

    #[test]
    fn a_manual_choice_in_a_pinned_app_is_not_undone_by_a_title_event() {
        // wayland.rs orders a batch with a title event and a layout change as
        // context-observed, layout, restore-context.
        let mut e = engine();
        e.focus("app", "");
        e.layout_changed("de");
        assert!(e.toggle_pin(Scope::App));
        e.observe_focus("app", "");
        assert!(e.layout_changed("ua"));
        assert_eq!(e.restore_observed(), None);
        assert_eq!(e.current_layout, "ua");
        // The choice is still learned, so removing the pin restores it.
        e.settle();
        assert_eq!(e.state.entries["app"].layout, "ua");
    }

    #[test]
    fn a_manual_choice_after_focusing_a_pinned_app_wins_over_the_pin() {
        let mut e = engine();
        e.focus("b", "");
        e.layout_changed("de");
        assert!(e.toggle_pin(Scope::App));
        e.focus("a", "");
        e.observe_focus("b", "");
        assert!(e.layout_changed("ua"));
        assert_eq!(e.restore_observed(), None);
        assert_eq!(e.current_layout, "ua");
    }

    #[test]
    fn a_focus_change_without_a_layout_choice_is_restored() {
        let mut e = engine();
        e.focus("b", "");
        e.layout_changed("de");
        e.focus("a", "");
        e.selected("en", true);
        e.observe_focus("b", "");
        assert_eq!(e.restore_observed(), Some("de".into()));
        // Applied once: a second restore finds nothing due.
        e.selected("de", true);
        assert_eq!(e.restore_observed(), None);
    }

    #[test]
    fn a_title_event_alone_does_not_reapply_a_pin() {
        let mut e = engine();
        e.focus("app", "");
        e.layout_changed("de");
        assert!(e.toggle_pin(Scope::App));
        // The user later chose Ukrainian in the pinned app, and it settled.
        assert!(e.layout_changed("ua"));
        e.settle();
        e.observe_focus("app", "");
        assert_eq!(e.restore_observed(), None);
        assert_eq!(e.current_layout, "ua");
    }

    #[test]
    fn resuming_from_pause_still_applies_the_context() {
        let mut e = engine();
        e.focus("app", "");
        e.layout_changed("de");
        e.toggle_pause();
        e.selected("en", true);
        assert_eq!(e.toggle_pause(), Some("de".into()));
    }

    #[test]
    fn lru_evicts_least_recently_used_including_defaults() {
        let mut e = engine();
        for i in 0..CAPACITY {
            e.focus(&format!("app{i}"), "");
            e.layout_changed(if i % 2 == 0 { "ua" } else { "en" });
        }
        e.focus("app0", "");
        e.selected("ua", true);
        e.focus("new", "");
        e.layout_changed("de");
        e.settle();
        assert_eq!(e.state.entries.len(), CAPACITY);
        assert!(e.state.entries.contains_key("app0"));
        assert!(!e.state.entries.contains_key("app1"));
    }

    #[test]
    fn title_normalization_is_conservative_and_hash_is_sha256() {
        let mut e = engine();
        e.focus("terminal", " hello\n world ");
        assert_eq!(e.active.as_ref().unwrap().key, "terminal:b94d27b9934d3e08");
        e.layout_changed("ua");
        assert_eq!(e.focus("terminal", "hello world"), None);
        e.focus("terminal", "Hello world");
        assert_ne!(e.active.unwrap().key, "terminal:b94d27b9934d3e08");
    }

    #[test]
    fn clear_removes_defaults_and_entries() {
        let mut e = engine();
        e.focus("app", "");
        e.force_default("ua");
        e.clear();
        assert!(e.state.entries.is_empty());
        assert!(e.state.default_layout.is_none());
        assert!(e.dirty);
    }

    #[test]
    fn resume_keeps_window_identity() {
        let mut e = engine();
        e.focus_window("terminal", "same title", "window-a");
        assert!(e.layout_changed("ua"));
        e.focus_window("terminal", "same title", "window-b");
        assert!(e.layout_changed("en"));
        e.focus_window("terminal", "same title", "window-a");
        e.selected("ua", true);
        e.toggle_pause();
        e.current_layout = "en".into();
        assert_eq!(e.toggle_pause(), Some("ua".into()));
        assert_eq!(e.focus_window("terminal", "same title", "window-a"), None);
    }

    #[test]
    fn window_identities_are_remembered_only_for_the_session() {
        let mut e = engine();
        e.focus_window("terminal", "shell", "window-a");
        assert!(e.layout_changed("ua"));
        e.focus_window("terminal", "shell", "window-b");
        assert!(e.layout_changed("en"));
        assert_eq!(
            e.focus_window("terminal", "shell", "window-a"),
            Some("ua".into())
        );
        // Only the app fallback is persisted; window keys never reach state.json.
        assert_eq!(e.state.entries.keys().collect::<Vec<_>>(), vec!["terminal"]);
        e.clear();
        e.selected("ua", true);
        assert_eq!(e.focus_window("terminal", "shell", "window-b"), None);
    }

    #[test]
    fn state_from_newer_build_loads() {
        let newer = r#"{"version":1,"entries":{},"default_layout":"ua","future_flag":true}"#;
        let state: State = serde_json::from_str(newer).unwrap();
        assert_eq!(state.default_layout.as_deref(), Some("ua"));
    }

    #[test]
    fn empty_titles_keep_site_priority_over_app_pins_and_memory() {
        let mut e = engine();
        e.config.title_tracking_apps.push("browser".into());
        e.focus_site("browser", "Inbox", "", "example.com");
        e.toggle_pin(Scope::App); // English
        e.layout_changed("ua");
        e.toggle_pin(Scope::Site);
        e.focus("other", "");
        e.layout_changed("de");
        assert_eq!(
            e.focus_site("browser", "", "", "example.com"),
            Some("ua".into())
        );
        e.selected("ua", true);
        e.clear_pins();
        // The app fallback and site memory differ even without any pins.
        e.state.entries.get_mut("browser").unwrap().layout = "en".into();
        e.focus("other", "");
        e.selected("de", true);
        assert_eq!(
            e.focus_site("browser", "", "", "example.com"),
            Some("ua".into())
        );
    }

    #[test]
    fn site_pins_are_rechecked_even_when_the_title_key_is_unchanged() {
        let mut e = engine();
        e.config.title_tracking_apps.push("browser".into());
        e.focus_site("browser", "", "", "first.example");
        assert!(e.toggle_pin(Scope::Site));
        e.focus_site("browser", "", "", "second.example");
        e.layout_changed("ua");
        assert!(e.toggle_pin(Scope::Site));
        assert_eq!(
            e.focus_site("browser", "", "", "first.example"),
            Some("en".into())
        );
        e.selected("en", true);
        assert_eq!(
            e.focus_site("browser", "", "", "second.example"),
            Some("ua".into())
        );
    }

    #[test]
    fn identical_titles_on_different_sites_restore_independent_choices() {
        let mut e = engine();
        e.config.title_tracking_apps.push("browser".into());
        e.focus_site("browser", "Inbox", "", "first.example");
        e.layout_changed("ua");
        let first_key = e.active.as_ref().unwrap().key.clone();
        e.focus_site("browser", "Inbox", "", "second.example");
        assert_ne!(e.active.as_ref().unwrap().key, first_key);
        e.layout_changed("de");
        assert_eq!(
            e.focus_site("browser", "Inbox", "", "first.example"),
            Some("ua".into())
        );
        e.selected("ua", true);
        assert_eq!(
            e.focus_site("browser", "Inbox", "", "second.example"),
            Some("de".into())
        );
    }

    #[test]
    fn new_pages_on_a_site_use_its_latest_layout() {
        let mut e = engine();
        e.config.title_tracking_apps.push("browser".into());
        e.focus_site("browser", "Search", "", "google.com");
        assert!(e.layout_changed("ua"));
        e.focus_site("browser", "News", "", "bbc.co.uk");
        assert!(e.layout_changed("de"));
        // An unseen page uses its site's latest choice, not the app fallback (ua).
        assert_eq!(e.focus_site("browser", "Weather", "", "bbc.co.uk"), None);
        assert_eq!(
            e.focus_site("browser", "Docs", "", "google.com"),
            Some("ua".into())
        );
        e.selected("ua", true);
        // A page's own choice still wins over its site's latest choice.
        assert!(e.layout_changed("en"));
        assert_eq!(
            e.focus_site("browser", "Search", "", "google.com"),
            Some("ua".into())
        );
    }

    #[test]
    fn pins_beat_learned_layouts_until_removed() {
        let mut e = engine();
        e.config.title_tracking_apps.push("browser".into());
        e.focus_site("browser", "Search", "", "google.com");
        assert!(e.layout_changed("ua"));
        e.focus_site("browser", "Mail", "", "google.com");
        e.selected("ua", true);
        assert!(e.layout_changed("en"));
        assert!(e.toggle_pin(Scope::App));
        assert_eq!(e.scopes()[2], (Scope::App, Some("en".into()), true));
        // The app pin overrides the learned page and site layouts (ua).
        e.focus_site("browser", "Search", "", "google.com");
        assert_eq!(e.focus_site("browser", "Docs", "", "google.com"), None);
        // Manual changes while pinned do not move the pin.
        assert!(e.layout_changed("ua"));
        assert_eq!(
            e.focus_site("browser", "Mail", "", "google.com"),
            Some("en".into())
        );
        e.selected("en", true);
        // Pins survive Clear Cache and persist; removing one restores learning.
        e.clear();
        let saved: State = serde_json::from_str(&serde_json::to_string(&e.state).unwrap()).unwrap();
        assert_eq!(saved.pins.len(), 1);
        assert!(e.toggle_pin(Scope::App));
        assert_eq!(e.pin_count(), 0);
    }

    #[test]
    fn forget_removes_only_the_chosen_scope() {
        let mut e = engine();
        e.focus("terminal", "build");
        assert!(e.layout_changed("ua"));
        assert!(e.forget(Scope::Tab));
        assert!(!e.forget(Scope::Tab));
        assert!(e.state.entries.contains_key("terminal"));
        // Untracked apps have no tab scope.
        e.focus("editor", "file.rs");
        assert_eq!(e.scopes().len(), 1);
        assert!(!e.toggle_pin(Scope::Tab));
    }

    #[test]
    fn session_tab_pins_are_not_persisted() {
        let mut e = engine();
        e.focus_window("terminal", "shell", "window-a");
        assert!(!e.toggle_pin(Scope::Tab));
        assert_eq!(e.scopes()[0].1, Some("en".into()));
        assert!(e.state.pins.is_empty());
        e.focus_window("terminal", "shell", "window-b");
        e.layout_changed("ua");
        assert_eq!(
            e.focus_window("terminal", "shell", "window-a"),
            Some("en".into())
        );
    }

    #[test]
    fn old_switch_indicator_fields_do_not_block_state_loading() {
        let old = r#"{"version":1,"entries":{},"show_switch_indicator":false,"switch_indicator_position":"bottom-right"}"#;
        let state: State = serde_json::from_str(old).unwrap();
        let saved = serde_json::to_string(&state).unwrap();
        assert!(!saved.contains("switch_indicator"));
    }
}
