use crate::theme::{self, Theme};
use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

pub const EXAMPLE: &str = include_str!("../config.example.toml");

#[derive(Clone, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub shell: Vec<String>,
    pub working_directory: Option<PathBuf>,
    pub font_size: f32,
    pub font_path: Option<PathBuf>,
    pub font_family: Option<String>,
    pub font_bold_path: Option<PathBuf>,
    pub font_italic_path: Option<PathBuf>,
    pub font_bold_italic_path: Option<PathBuf>,
    pub font_fallbacks: Vec<String>,
    /// Lines of history to keep per pane, at least.
    pub scrollback: usize,
    pub scrollback_editor: Option<String>,
    pub window_width: f32,
    pub window_height: f32,
    pub theme: String,
    /// Shorthand for the `[colors]` entries of the same name.
    pub background: Option<String>,
    pub foreground: Option<String>,
    pub accent: Option<String>,
    /// Colors overriding the theme, keyed by the names in `theme::FIELDS`.
    pub colors: BTreeMap<String, String>,
    /// Let programs set the clipboard with OSC 52, for example over SSH.
    pub clipboard_write: bool,
    pub kitty: Kitty,
    pub multiplexer: Multiplexer,
    pub keys: BTreeMap<String, Binding>,
    /// Environment for panes and plugin processes. `$NAME` and `${NAME}` expand
    /// from Slerm's own environment when the config loads; `$$` is a literal `$`.
    pub env: BTreeMap<String, String>,
    pub plugins: Vec<Plugin>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Plugin {
    pub id: String,
    /// JavaScript bundle path, relative to the config file.
    pub path: PathBuf,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Kitty {
    pub image_storage_mb: u64,
    pub allow_file: bool,
    pub allow_temp_file: bool,
    pub allow_shared_memory: bool,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Multiplexer {
    pub max_panes: usize,
    pub floating_width: f32,
    pub floating_height: f32,
    pub floating_max_width: f32,
    pub floating_max_height: f32,
    /// Corner radius of pane borders in points; 0 for square corners.
    pub corner_radius: u8,
    /// Title bars on panes. Floating panes move by theirs, so without them
    /// floats stay where they open.
    pub title_bars: bool,
    /// Where the widget pane sits, on every tab.
    pub widget_corner: Corner,
    /// Widget size in points, shrunk to fit a smaller workspace.
    pub widget_width: f32,
    pub widget_height: f32,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Corner {
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

/// What a `[keys]` entry runs: a built-in action, or `plugin:<id>/<command>`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Binding {
    Action(Action),
    Plugin { plugin: String, command: String },
}

impl From<Action> for Binding {
    fn from(action: Action) -> Self {
        Self::Action(action)
    }
}

impl<'de> Deserialize<'de> for Binding {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::Error;
        let text = String::deserialize(deserializer)?;
        let Some(target) = text.strip_prefix("plugin:") else {
            let text = serde::de::value::StrDeserializer::<D::Error>::new(&text);
            return Action::deserialize(text).map(Self::Action);
        };
        let (plugin, command) = target
            .split_once('/')
            .filter(|(plugin, command)| {
                crate::plugins::valid_id(plugin) && crate::plugins::valid_id(command)
            })
            .ok_or_else(|| {
                D::Error::custom(format!("expected plugin:<id>/<command>, got {text}"))
            })?;
        Ok(Self::Plugin {
            plugin: plugin.into(),
            command: command.into(),
        })
    }
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, ts_rs::TS)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    SplitRight,
    SplitDown,
    NewFloating,
    NewPane,
    ToggleFloating,
    ToggleFloats,
    ToggleWidget,
    FocusWidget,
    PinWidget,
    TakeTabs,
    NextPane,
    PreviousPane,
    FocusLeft,
    FocusDown,
    FocusUp,
    FocusRight,
    ClosePane,
    ZoomPane,
    NewTab,
    NextTab,
    PreviousTab,
    ReloadConfig,
    Copy,
    Paste,
    OpenScrollback,
}

impl Default for Kitty {
    fn default() -> Self {
        Self {
            image_storage_mb: 64,
            allow_file: true,
            allow_temp_file: true,
            allow_shared_memory: true,
        }
    }
}
impl Default for Multiplexer {
    fn default() -> Self {
        Self {
            max_panes: 32,
            floating_width: 0.65,
            floating_height: 0.65,
            // The fractions alone make a float fill half of a large display, which is
            // far more than a scratch terminal needs, so cap them in points too.
            floating_max_width: 960.0,
            floating_max_height: 640.0,
            corner_radius: crate::theme::CORNER_RADIUS,
            title_bars: true,
            widget_corner: Corner::TopRight,
            widget_width: 400.0,
            widget_height: 240.0,
        }
    }
}
impl Default for Config {
    fn default() -> Self {
        Self {
            shell: vec![std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".into())],
            working_directory: None,
            font_size: 16.0,
            font_path: None,
            font_family: None,
            font_bold_path: None,
            font_italic_path: None,
            font_bold_italic_path: None,
            font_fallbacks: Vec::new(),
            scrollback: 10000,
            scrollback_editor: None,
            window_width: 1100.0,
            window_height: 720.0,
            theme: theme::DEFAULT_NAME.into(),
            background: None,
            foreground: None,
            accent: None,
            colors: BTreeMap::new(),
            clipboard_write: true,
            kitty: Kitty::default(),
            multiplexer: Multiplexer::default(),
            plugins: Vec::new(),
            env: BTreeMap::new(),
            keys: [
                ("Alt+F", Action::ToggleFloats),
                ("Alt+W", Action::ToggleWidget),
                ("Alt+Shift+W", Action::FocusWidget),
                ("Alt+M", Action::NewPane),
                ("Alt+H", Action::FocusLeft),
                ("Alt+J", Action::FocusDown),
                ("Alt+K", Action::FocusUp),
                ("Alt+L", Action::FocusRight),
                ("Alt+A", Action::NewTab),
                ("Alt+Shift+H", Action::PreviousTab),
                ("Alt+Shift+L", Action::NextTab),
                ("Alt+X", Action::ClosePane),
                ("Alt+S", Action::OpenScrollback),
                ("Ctrl+Shift+Z", Action::ZoomPane),
                ("Ctrl+Shift+R", Action::ReloadConfig),
                ("Ctrl+Shift+C", Action::Copy),
                ("Ctrl+Shift+V", Action::Paste),
            ]
            .into_iter()
            .map(|(k, v)| (k.into(), v.into()))
            .collect(),
        }
    }
}

impl Config {
    pub fn path() -> Result<PathBuf> {
        if let Some(dir) = std::env::var_os("XDG_CONFIG_HOME").filter(|p| !p.is_empty()) {
            return Ok(PathBuf::from(dir).join("slerm/config.toml"));
        }
        Ok(
            PathBuf::from(std::env::var_os("HOME").context("HOME is not set")?)
                .join(".config/slerm/config.toml"),
        )
    }

    pub fn load(path: &Path) -> Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(text) => {
                Self::parse(&text).with_context(|| format!("Invalid config: {}", path.display()))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e).with_context(|| format!("Cannot read {}", path.display())),
        }
    }

    pub fn parse(text: &str) -> Result<Self> {
        let mut config: Self = toml::from_str(text)?;
        for (name, value) in &mut config.env {
            ensure!(
                !name.is_empty() && !name.contains(['=', '\0']),
                "invalid environment variable name: {name:?}"
            );
            *value = expand(value, |name| std::env::var(name).ok())
                .with_context(|| format!("env.{name}"))?;
            ensure!(!value.contains('\0'), "env.{name} contains a NUL byte");
        }
        let mut plugin_ids = std::collections::HashSet::new();
        for plugin in &config.plugins {
            ensure!(
                crate::plugins::valid_id(&plugin.id) && plugin_ids.insert(&plugin.id),
                "plugin ids must be unique and contain only letters, digits, '.', '-' or '_'"
            );
            ensure!(
                !plugin.path.as_os_str().is_empty(),
                "plugin {} needs a bundle path",
                plugin.id
            );
        }
        ensure!(
            config.font_path.is_none() || config.font_family.is_none(),
            "set either font_family or font_path, not both"
        );
        ensure!(
            config
                .font_family
                .iter()
                .chain(&config.font_fallbacks)
                .all(|name| !name.trim().is_empty()),
            "font family names must not be empty"
        );
        ensure!(
            !config.shell.is_empty() && !config.shell[0].is_empty(),
            "shell must contain an executable"
        );
        if let Some(editor) = &config.scrollback_editor {
            let command =
                shell_words::split(editor).context("Invalid scrollback_editor command")?;
            ensure!(
                !command.is_empty() && !command[0].is_empty(),
                "scrollback_editor must contain an executable"
            );
        }
        ensure!(
            (8.0..=48.0).contains(&config.font_size),
            "font_size must be 8..48"
        );
        ensure!(
            (320.0..=16384.0).contains(&config.window_width)
                && (200.0..=16384.0).contains(&config.window_height),
            "invalid window dimensions"
        );
        ensure!(
            config.scrollback <= 1_000_000,
            "scrollback must be <= 1000000 lines"
        );
        ensure!(
            (1..=1024).contains(&config.kitty.image_storage_mb),
            "image_storage_mb must be 1..1024"
        );
        ensure!(
            (1..=128).contains(&config.multiplexer.max_panes),
            "max_panes must be 1..128"
        );
        for fraction in [
            config.multiplexer.floating_width,
            config.multiplexer.floating_height,
        ] {
            ensure!(
                (0.2..=0.95).contains(&fraction),
                "floating dimensions must be fractions in 0.2..0.95"
            );
        }
        for points in [
            config.multiplexer.floating_max_width,
            config.multiplexer.floating_max_height,
        ] {
            ensure!(
                (160.0..=16384.0).contains(&points),
                "floating maximums must be 160..16384 points"
            );
        }
        for points in [
            config.multiplexer.widget_width,
            config.multiplexer.widget_height,
        ] {
            ensure!(
                (80.0..=16384.0).contains(&points),
                "widget dimensions must be 80..16384 points"
            );
        }
        config.theme()?;
        for (key, binding) in &config.keys {
            shortcut(key)?;
            // Commands register at runtime, but a plugin ID typo shows up now.
            if let Binding::Plugin { plugin, .. } = binding {
                ensure!(
                    config.plugins.iter().any(|p| &p.id == plugin),
                    "{key} is bound to unknown plugin {plugin}"
                );
            }
        }
        Ok(config)
    }

    /// The configured theme with the `[colors]` overrides applied. Validated by
    /// `parse`, so a config that loaded is a config whose theme resolves.
    pub fn theme(&self) -> Result<Theme> {
        let mut theme = theme::find(&self.theme)
            .with_context(|| format!("unknown theme: {} (try --list-themes)", self.theme))?;
        let shorthand = [
            ("background", &self.background),
            ("foreground", &self.foreground),
            ("accent", &self.accent),
        ];
        let named = shorthand
            .iter()
            .filter_map(|(name, value)| Some((*name, value.as_ref()?)))
            .chain(self.colors.iter().map(|(k, v)| (k.as_str(), v)));
        for (name, value) in named {
            theme.set(name, packed(value)?)?;
        }
        Ok(theme)
    }
}

/// Expand `$NAME`, `${NAME}`, and `$$`. Unset variables expand to nothing, as in a shell.
fn expand(text: &str, lookup: impl Fn(&str) -> Option<String>) -> Result<String> {
    let mut out = String::new();
    let mut rest = text;
    while let Some(index) = rest.find('$') {
        out.push_str(&rest[..index]);
        rest = &rest[index + 1..];
        let name = if let Some(braced) = rest.strip_prefix('{') {
            let end = braced.find('}').context("unclosed ${")?;
            rest = &braced[end + 1..];
            &braced[..end]
        } else if let Some(after) = rest.strip_prefix('$') {
            out.push('$');
            rest = after;
            continue;
        } else {
            let end = rest
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .unwrap_or(rest.len());
            let name = &rest[..end];
            rest = &rest[end..];
            name
        };
        ensure!(!name.is_empty(), "expected a variable name after $");
        out.push_str(&lookup(name).unwrap_or_default());
    }
    out.push_str(rest);
    Ok(out)
}

/// A `#RRGGBB` string as the packed integer a theme stores.
pub fn packed(text: &str) -> Result<theme::Rgb> {
    let color = rgb(text)?;
    Ok((color.r as u32) << 16 | (color.g as u32) << 8 | color.b as u32)
}

pub fn rgb(text: &str) -> Result<libghostty_vt::style::RgbColor> {
    ensure!(
        text.len() == 7
            && text.starts_with('#')
            && text[1..].bytes().all(|c| c.is_ascii_hexdigit()),
        "color must be #RRGGBB: {text}"
    );
    let value = u32::from_str_radix(&text[1..], 16)?;
    Ok(libghostty_vt::style::RgbColor {
        r: (value >> 16) as u8,
        g: (value >> 8) as u8,
        b: value as u8,
    })
}

pub fn shortcut(text: &str) -> Result<egui::KeyboardShortcut> {
    let mut mods = egui::Modifiers::NONE;
    let parts: Vec<_> = text.split('+').collect();
    for part in &parts[..parts.len() - 1] {
        match *part {
            "Ctrl" => mods.ctrl = true,
            "Shift" => mods.shift = true,
            "Alt" => mods.alt = true,
            "Super" => {
                mods.mac_cmd = true;
                mods.command = true;
            }
            _ => bail!("unknown modifier in {text}"),
        }
    }
    let key = egui::Key::from_name(parts[parts.len() - 1])
        .with_context(|| format!("unknown key in {text}"))?;
    Ok(egui::KeyboardShortcut::new(mods, key))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn validates_example_and_rejects_bad_values() {
        let example = Config::parse(EXAMPLE).unwrap();
        assert_eq!(example.keys, Config::default().keys);
        for text in [
            "font_size = nan",
            "font_family = ''",
            "font_fallbacks = [' ']",
            "font_family = 'Test'\nfont_path = '/font.ttf'",
            "shell = []",
            "scrollback_editor = ''",
            "scrollback_editor = ' '",
            "scrollback_editor = \"''\"",
            "scrollback_editor = \"'\"",
            "background = '#xx0000'",
            "font_sze = 16",
            "[keys]\n'Hyper+Q' = 'close_pane'",
            "[keys]\n'Alt+B' = 'plugin:files'",
            "[keys]\n'Alt+B' = 'plugin:files/show files'",
            "[keys]\n'Alt+B' = 'plugin:missing/show-files'",
            "[multiplexer]\nfloating_width = 2",
            "[multiplexer]\ncorner_radius = -1",
            "[multiplexer]\nwidget_corner = 'center'",
            "[multiplexer]\nwidget_width = 10",
        ] {
            assert!(Config::parse(text).is_err(), "accepted {text}");
        }
    }

    #[test]
    fn expands_environment_values() {
        let lookup = |name: &str| (name == "PATH").then(|| "/usr/bin:/bin".to_owned());
        for (text, expanded) in [
            ("/opt/bin:$PATH", "/opt/bin:/usr/bin:/bin"),
            ("${PATH}/x", "/usr/bin:/bin/x"),
            ("$UNSET-a", "-a"),
            ("cost $$5", "cost $5"),
            ("plain", "plain"),
        ] {
            assert_eq!(expand(text, lookup).unwrap(), expanded, "{text}");
        }
        for text in ["${PATH", "$", "a $ b", "${}"] {
            assert!(expand(text, lookup).is_err(), "{text}");
        }
        let config = Config::parse("[env]\nSLERM_TEST = 'x:$$'\nEDITOR = 'hx'").unwrap();
        assert_eq!(config.env["SLERM_TEST"], "x:$");
        assert!(Config::parse("[env]\n'A=B' = 'x'").is_err());
    }

    #[test]
    fn binds_keys_to_plugin_commands() {
        let config = Config::parse(
            "[[plugins]]\nid = 'files'\npath = 'files.js'\n[keys]\n'Super+B' = 'plugin:files/show-files'\n'Alt+X' = 'close_pane'",
        )
        .unwrap();
        assert_eq!(
            config.keys["Super+B"],
            Binding::Plugin {
                plugin: "files".into(),
                command: "show-files".into()
            }
        );
        assert_eq!(config.keys["Alt+X"], Action::ClosePane.into());
    }

    #[test]
    fn default_shortcuts_match_pane_and_tab_actions() {
        let config = Config::default();
        for (binding, action) in [
            ("Alt+F", Action::ToggleFloats),
            ("Alt+W", Action::ToggleWidget),
            ("Alt+Shift+W", Action::FocusWidget),
            ("Alt+M", Action::NewPane),
            ("Alt+H", Action::FocusLeft),
            ("Alt+J", Action::FocusDown),
            ("Alt+K", Action::FocusUp),
            ("Alt+L", Action::FocusRight),
            ("Alt+A", Action::NewTab),
            ("Alt+Shift+H", Action::PreviousTab),
            ("Alt+Shift+L", Action::NextTab),
            ("Alt+X", Action::ClosePane),
            ("Alt+S", Action::OpenScrollback),
        ] {
            assert_eq!(config.keys.get(binding), Some(&action.into()));
            assert!(shortcut(binding).unwrap().modifiers.alt);
        }
    }
}
