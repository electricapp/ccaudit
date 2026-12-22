//! One keymap for the TUI and the generated web bundle, so a `[keys]`
//! rebind moves a key in both. Crossterm-free so the `web` feature can
//! use it; `ui.rs` adapts crossterm events into [`Key`].

use std::collections::BTreeMap;
use std::fmt;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Name {
    Char(char),
    Tab,
    Enter,
    Esc,
    Up,
    Down,
    Left,
    Right,
    PageUp,
    PageDown,
    Home,
    End,
    Backspace,
}

/// A key not spelled as its own character: config spelling, DOM
/// `event.key`, key.
type Named = (&'static str, &'static str, Name);

const NAMED: &[Named] = &[
    ("tab", "Tab", Name::Tab),
    ("enter", "Enter", Name::Enter),
    ("esc", "Escape", Name::Esc),
    ("space", " ", Name::Char(' ')),
    ("up", "ArrowUp", Name::Up),
    ("down", "ArrowDown", Name::Down),
    ("left", "ArrowLeft", Name::Left),
    ("right", "ArrowRight", Name::Right),
    ("pgup", "PageUp", Name::PageUp),
    ("pgdn", "PageDown", Name::PageDown),
    ("home", "Home", Name::Home),
    ("end", "End", Name::End),
    ("backspace", "Backspace", Name::Backspace),
];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Key {
    pub name: Name,
    pub ctrl: bool,
}

impl Key {
    /// Exits from anywhere, text input included.
    pub const EXIT: Self = Self {
        name: Name::Char('c'),
        ctrl: true,
    };

    pub const fn plain(name: Name) -> Self {
        Self { name, ctrl: false }
    }
    pub const fn ch(c: char) -> Self {
        Self::plain(Name::Char(c))
    }

    /// Parses a key spec: `j`, `?`, `tab`, `ctrl-k`.
    pub fn parse(spec: &str) -> Option<Self> {
        let (ctrl, rest) = match spec.strip_prefix("ctrl-") {
            Some(rest) => (true, rest),
            None => (false, spec),
        };
        if let Some((.., name)) = NAMED.iter().find(|(spec, ..)| *spec == rest) {
            return Some(Self { name: *name, ctrl });
        }
        let mut chars = rest.chars();
        let (Some(c), None) = (chars.next(), chars.next()) else {
            return None;
        };
        // A terminal sends ctrl-i and ctrl-m as tab and enter, and every
        // other chord as its lowercase letter.
        let c = if ctrl { c.to_ascii_lowercase() } else { c };
        (!ctrl || !matches!(c, 'i' | 'm')).then_some(Self {
            name: Name::Char(c),
            ctrl,
        })
    }

    /// What `nk()` in `app.js` calls this key.
    fn dom(self) -> String {
        self.spell(|(_, dom, _)| dom)
    }

    fn spell(self, column: fn(&Named) -> &'static str) -> String {
        let ctrl = if self.ctrl { "ctrl-" } else { "" };
        match (NAMED.iter().find(|n| n.2 == self.name), self.name) {
            (Some(named), _) => format!("{ctrl}{}", column(named)),
            (None, Name::Char(c)) => format!("{ctrl}{c}"),
            (None, _) => String::new(),
        }
    }
}

/// The config spelling, as [`Key::parse`] reads it.
impl fmt::Display for Key {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.spell(|(spec, ..)| spec))
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Action {
    Down,
    Up,
    Top,
    Bottom,
    PageDown,
    PageUp,
    Open,
    Back,
    Quit,
    Search,
    Reset,
    Resume,
    Dashboard,
    Detail,
    Web,
    Help,
    Palette,
}

/// Keys that mean the same thing whatever `[keys]` says.
const fn fixed(key: Key) -> Option<Action> {
    if key.ctrl {
        return None;
    }
    match key.name {
        Name::Down => Some(Action::Down),
        Name::Up => Some(Action::Up),
        Name::PageDown => Some(Action::PageDown),
        Name::PageUp => Some(Action::PageUp),
        Name::Right | Name::Enter => Some(Action::Open),
        Name::Left => Some(Action::Back),
        Name::Esc => Some(Action::Quit),
        _ => None,
    }
}

pub struct Binding {
    pub action: Action,
    /// Name under `[keys]` in the config file.
    pub id: &'static str,
    pub default: Key,
    /// Palette label, and the `?` text where the action stands alone.
    pub what: &'static str,
    /// False where the bundle has no equivalent.
    pub in_web: bool,
}

pub const BINDINGS: &[Binding] = &[
    Binding {
        action: Action::Down,
        id: "down",
        default: Key::ch('j'),
        what: "move down",
        in_web: true,
    },
    Binding {
        action: Action::Up,
        id: "up",
        default: Key::ch('k'),
        what: "move up",
        in_web: true,
    },
    Binding {
        action: Action::Top,
        id: "top",
        default: Key::ch('g'),
        what: "first row / top",
        in_web: true,
    },
    Binding {
        action: Action::Bottom,
        id: "bottom",
        default: Key::ch('G'),
        what: "last row / bottom",
        in_web: true,
    },
    Binding {
        action: Action::Open,
        id: "open",
        default: Key::ch('l'),
        what: "open the selected row",
        in_web: true,
    },
    Binding {
        action: Action::Back,
        id: "back",
        default: Key::ch('h'),
        what: "back",
        in_web: true,
    },
    Binding {
        action: Action::Quit,
        id: "quit",
        default: Key::ch('q'),
        what: "quit",
        in_web: true,
    },
    Binding {
        action: Action::Search,
        id: "search",
        default: Key::ch('/'),
        what: "filter the list",
        in_web: true,
    },
    Binding {
        action: Action::Reset,
        id: "reset",
        default: Key::ch('r'),
        what: "reset filters and dashboard scope",
        in_web: true,
    },
    Binding {
        action: Action::Resume,
        id: "resume",
        default: Key::ch('c'),
        what: "resume the session",
        in_web: true,
    },
    Binding {
        action: Action::Dashboard,
        id: "dashboard",
        default: Key::ch('d'),
        what: "toggle the dashboard",
        in_web: true,
    },
    Binding {
        action: Action::Detail,
        id: "detail",
        default: Key::plain(Name::Tab),
        what: "expand session detail",
        in_web: false,
    },
    Binding {
        action: Action::Web,
        id: "web",
        default: Key::ch('o'),
        what: "regenerate the web bundle and open it",
        in_web: false,
    },
    Binding {
        action: Action::Help,
        id: "help",
        default: Key::ch('?'),
        what: "key reference",
        in_web: true,
    },
    Binding {
        action: Action::Palette,
        id: "palette",
        default: Key::ch(':'),
        what: "command palette",
        in_web: true,
    },
];

/// A cell in the `?` overlay: a rebindable action's current key, or a
/// fixed key.
pub enum K {
    A(Action),
    Lit(&'static str),
}

pub struct HelpRow {
    pub group: &'static str,
    pub keys: &'static [K],
    pub what: &'static str,
    /// Whether the web `?` lists the same keys.
    pub in_web: bool,
}

pub const HELP: &[HelpRow] = &[
    HelpRow {
        group: "Navigate",
        keys: &[
            K::A(Action::Down),
            K::A(Action::Up),
            K::Lit("↑"),
            K::Lit("↓"),
        ],
        what: "move the selection, or scroll",
        in_web: true,
    },
    HelpRow {
        group: "",
        keys: &[K::A(Action::Top), K::A(Action::Bottom)],
        what: "first / last row, or top / bottom",
        in_web: true,
    },
    HelpRow {
        group: "",
        keys: &[K::A(Action::Open), K::Lit("→"), K::Lit("enter")],
        what: "open the selected row",
        in_web: true,
    },
    HelpRow {
        group: "",
        keys: &[
            K::A(Action::Back),
            K::Lit("←"),
            K::A(Action::Quit),
            K::Lit("esc"),
        ],
        what: "back",
        in_web: true,
    },
    HelpRow {
        group: "",
        keys: &[K::Lit("PgDn"), K::Lit("PgUp")],
        what: "page",
        in_web: true,
    },
    HelpRow {
        group: "Find",
        keys: &[K::A(Action::Search)],
        what: "filter the list",
        in_web: true,
    },
    HelpRow {
        group: "",
        keys: &[K::A(Action::Reset)],
        what: "reset filters and dashboard scope",
        in_web: true,
    },
    HelpRow {
        group: "Act",
        keys: &[K::A(Action::Resume)],
        what: "resume the session",
        in_web: true,
    },
    HelpRow {
        group: "",
        keys: &[K::A(Action::Detail)],
        what: "expand session detail",
        in_web: false,
    },
    HelpRow {
        group: "",
        keys: &[K::A(Action::Dashboard)],
        what: "toggle the dashboard for what's on screen",
        in_web: true,
    },
    HelpRow {
        group: "",
        keys: &[K::A(Action::Web)],
        what: "regenerate the web bundle and open it",
        in_web: false,
    },
    HelpRow {
        group: "",
        keys: &[K::A(Action::Palette)],
        what: "command palette",
        in_web: true,
    },
    HelpRow {
        group: "",
        keys: &[K::A(Action::Help)],
        what: "this list",
        in_web: true,
    },
    HelpRow {
        group: "",
        keys: &[K::A(Action::Quit), K::Lit("ctrl-c")],
        what: "quit",
        in_web: false,
    },
];

/// The key bound to each of [`BINDINGS`], in the same order.
pub struct Keymap {
    keys: Vec<Key>,
}

impl Default for Keymap {
    fn default() -> Self {
        Self::new(&BTreeMap::new()).0
    }
}

impl Keymap {
    /// Defaults with `[keys]` applied, plus a warning per entry that
    /// can't take effect.
    pub fn new(overrides: &BTreeMap<String, String>) -> (Self, Vec<String>) {
        let mut warnings = Vec::new();
        let mut keys: Vec<Key> = Vec::with_capacity(BINDINGS.len());
        for b in BINDINGS {
            let bindable =
                |k: &Key| *k != Key::EXIT && fixed(*k).is_none_or(|meant| meant == b.action);
            let key = overrides.get(b.id).map_or(b.default, |spec| {
                Key::parse(spec).filter(bindable).unwrap_or_else(|| {
                    warnings.push(format!(
                        "keys.{}: `{spec}` can't be bound, using `{}`",
                        b.id, b.default
                    ));
                    b.default
                })
            });
            if let Some((first, _)) = BINDINGS.iter().zip(&keys).find(|(_, k)| **k == key) {
                warnings.push(format!(
                    "keys.{} and keys.{} are both bound to `{key}`; the first wins",
                    first.id, b.id
                ));
            }
            keys.push(key);
        }
        for name in overrides.keys() {
            if !BINDINGS.iter().any(|b| b.id == name) {
                warnings.push(format!("keys.{name}: no such action"));
            }
        }
        (Self { keys }, warnings)
    }

    fn bound(&self) -> impl Iterator<Item = (&'static Binding, Key)> {
        BINDINGS.iter().zip(self.keys.iter().copied())
    }

    /// First binding wins, so a duplicate never shadows an earlier action.
    pub fn action(&self, key: Key) -> Option<Action> {
        fixed(key).or_else(|| self.bound().find(|(_, k)| *k == key).map(|(b, _)| b.action))
    }

    /// Display form of whatever is bound to `action`.
    pub fn key_for(&self, action: Action) -> String {
        self.bound()
            .find(|(b, _)| b.action == action)
            .map(|(_, k)| k.to_string())
            .unwrap_or_default()
    }

    /// One `?` row as (group, keys, description, `in_web`).
    pub fn help(&self) -> Vec<(&'static str, String, &'static str, bool)> {
        HELP.iter()
            .map(|row| {
                let keys = row
                    .keys
                    .iter()
                    .map(|k| match k {
                        K::A(a) => self.key_for(*a),
                        K::Lit(s) => (*s).to_string(),
                    })
                    .collect::<Vec<_>>()
                    .join(" / ");
                (row.group, keys, row.what, row.in_web)
            })
            .collect()
    }

    /// Every action the palette can run, as (key, label, action).
    pub fn palette_entries(&self) -> impl Iterator<Item = (Key, &'static str, Action)> {
        self.bound()
            .filter(|(b, _)| b.action != Action::Palette)
            .map(|(b, k)| (k, b.what, b.action))
    }

    /// User key -> the default key `app.js` is written against, both as
    /// DOM names. A default its action moved off maps to "", so it stops
    /// firing.
    pub fn web_rebind(&self) -> BTreeMap<String, String> {
        let live = |b: &Binding, k: Key| b.in_web && self.action(k) == Some(b.action);
        let retired = BINDINGS
            .iter()
            .filter(|b| b.in_web && !live(b, b.default))
            .map(|b| (b.default.dom(), String::new()));
        let moved = self
            .bound()
            .filter(|(b, k)| *k != b.default && live(b, *k))
            .map(|(b, k)| (k.dom(), b.default.dom()));
        // Moves last: they may land on a key another action retired.
        retired.chain(moved).collect()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn over(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect()
    }

    fn web(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        Keymap::new(&over(pairs)).0.web_rebind()
    }

    #[test]
    fn every_named_key_and_default_reads_back_as_itself() {
        let named = NAMED.iter().map(|n| Key::plain(n.2));
        for key in BINDINGS.iter().map(|b| b.default).chain(named) {
            assert_eq!(Key::parse(&key.to_string()), Some(key));
        }
    }

    #[test]
    fn the_config_schema_lists_every_action() {
        let schema = include_str!("../ccaudit.schema.json");
        let schema: serde_json::Value = serde_json::from_str(schema).unwrap();
        let ids: Vec<&str> = BINDINGS.iter().map(|b| b.id).collect();
        let listed = schema.pointer("/properties/keys/propertyNames/enum");
        assert_eq!(listed, Some(&serde_json::json!(ids)));
    }

    #[test]
    fn defaults_are_unique_and_resolve() {
        let (km, warnings) = Keymap::new(&BTreeMap::new());
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(km.action(Key::ch('j')), Some(Action::Down));
        assert_eq!(km.action(Key::ch('?')), Some(Action::Help));
        assert_eq!(km.action(Key::plain(Name::Tab)), Some(Action::Detail));
    }

    #[test]
    fn an_override_moves_the_action_and_frees_the_old_key() {
        let (km, warnings) = Keymap::new(&over(&[("down", "n")]));
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(km.action(Key::ch('n')), Some(Action::Down));
        assert_eq!(km.action(Key::ch('j')), None);
        assert_eq!(km.key_for(Action::Down), "n");
    }

    #[test]
    fn ctrl_chords_do_not_swallow_the_bare_letter() {
        // Uppercase, because terminals only ever report the lowercase one.
        let (km, warnings) = Keymap::new(&over(&[("palette", "ctrl-K")]));
        assert!(warnings.is_empty(), "{warnings:?}");
        let chord = Key {
            name: Name::Char('k'),
            ctrl: true,
        };
        assert_eq!(km.action(chord), Some(Action::Palette));
        assert_eq!(km.action(Key::ch('k')), Some(Action::Up));
    }

    #[test]
    fn a_key_that_cannot_be_bound_warns_and_keeps_the_default() {
        for spec in ["nope", "", "enter", "pgdn", "esc", "ctrl-c", "ctrl-i"] {
            let (km, warnings) = Keymap::new(&over(&[("dashboard", spec)]));
            assert_eq!(km.key_for(Action::Dashboard), "d", "{spec}");
            assert!(
                warnings.iter().any(|w| w.contains("keys.dashboard")),
                "{spec}: {warnings:?}"
            );
        }
    }

    #[test]
    fn a_fixed_key_may_restate_its_own_action() {
        let (km, warnings) = Keymap::new(&over(&[("open", "enter")]));
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(km.key_for(Action::Open), "enter");
    }

    #[test]
    fn an_unknown_action_name_warns() {
        let (_, warnings) = Keymap::new(&over(&[("dwon", "n")]));
        assert!(
            warnings.iter().any(|w| w.contains("no such action")),
            "{warnings:?}"
        );
    }

    #[test]
    fn a_collision_warns_and_leaves_the_first_action_reachable() {
        for pair in [
            [("down", "x"), ("up", "x")],
            [("down", " "), ("up", "space")],
        ] {
            let (km, warnings) = Keymap::new(&over(&pair));
            assert!(
                warnings.iter().any(|w| w.contains("both bound")),
                "{warnings:?}"
            );
            let key = Key::parse(pair[0].1).unwrap();
            assert_eq!(km.action(key), Some(Action::Down));
        }
    }

    #[test]
    fn help_rows_render_the_live_keys() {
        let (km, _) = Keymap::new(&over(&[("down", "n")]));
        assert_eq!(km.help().first().expect("help rows").1, "n / k / ↑ / ↓");
    }

    #[test]
    fn every_help_row_resolves_to_a_non_empty_key_list() {
        let km = Keymap::default();
        for (group, keys, what, _) in km.help() {
            assert!(!keys.is_empty(), "empty keys for {group}/{what}");
            assert!(!keys.contains("//"), "unresolved action in `{keys}`");
        }
    }

    #[test]
    fn web_rebind_maps_the_new_key_and_retires_the_old() {
        assert_eq!(web(&[("down", "n")]), over(&[("n", "j"), ("j", "")]));
        assert_eq!(web(&[("down", "end")]), over(&[("End", "j"), ("j", "")]));
        assert_eq!(
            web(&[("down", "k"), ("up", "j")]),
            over(&[("j", "k"), ("k", "j")])
        );
    }

    #[test]
    fn web_and_tui_agree_on_which_duplicate_wins() {
        assert_eq!(
            web(&[("down", "x"), ("up", "x")]),
            over(&[("x", "j"), ("j", ""), ("k", "")])
        );
    }

    #[test]
    fn web_rebind_ignores_defaults_and_tui_only_actions() {
        assert_eq!(web(&[]), BTreeMap::new());
        assert_eq!(web(&[("web", "W")]), BTreeMap::new());
    }
}
