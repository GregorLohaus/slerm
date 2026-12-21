use crate::{
    config::{self, Action, Config},
    input,
    layout::{Axis, Direction, Layout, PaneId, Tab},
    pane::{self, Pane},
    plugin_api::{Event, Operation, PaneState, PanelPlacement, State, TabState, WidgetState},
    plugins::{self, Host},
    takeover::{self, Peer, Server},
    theme::{self, Theme},
};
use anyhow::{Context, Result, ensure};
use egui::{CornerRadius, Rect, Stroke, vec2};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    os::unix::net::UnixStream,
    path::PathBuf,
};

/// A pane pinned to a corner of the workspace on every tab, above everything in
/// it. It belongs to no tab.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Widget {
    pane: PaneId,
    focus: WidgetFocus,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum WidgetFocus {
    Hidden,
    Shown,
    /// Shown, and taking the keyboard instead of the tab's active pane.
    Focused,
}

pub struct App {
    config: Config,
    theme: Theme,
    config_path: PathBuf,
    panes: BTreeMap<PaneId, Pane>,
    tabs: Vec<Tab>,
    widget: Option<Widget>,
    current: usize,
    next_id: u64,
    error: Option<String>,
    suppressed: HashSet<egui::Key>,
    plugins: Host,
    /// Lets other windows take this one's tabs.
    server: Option<Server>,
    /// The windows to choose from when there are several to take tabs from.
    picker: Option<Vec<Peer>>,
}

/// Width kept free at the left of the tab bar for the macOS traffic lights,
/// which float over the content once the titlebar is hidden.
const TITLEBAR_INSET: f32 = 70.0;
/// Height the tab bar needs so the traffic lights fit inside it.
const TITLEBAR_HEIGHT: f32 = 28.0;

/// With the titlebar hidden the tab bar takes its place, so let the empty space
/// beside the tabs drag the window and double-click to zoom, like a titlebar.
fn drag_window(ui: &mut egui::Ui) {
    let used = ui.min_rect();
    let free = Rect::from_min_max(
        egui::pos2(used.right(), used.top()),
        egui::pos2(ui.max_rect().right(), used.bottom()),
    );
    if free.width() <= 0.0 {
        return;
    }
    let response = ui.interact(
        free,
        ui.id().with("titlebar drag"),
        egui::Sense::click_and_drag(),
    );
    if response.double_clicked() {
        let maximized = ui.input(|i| i.viewport().maximized.unwrap_or(false));
        ui.ctx()
            .send_viewport_cmd(egui::ViewportCommand::Maximized(!maximized));
    } else if response.drag_started_by(egui::PointerButton::Primary) {
        ui.ctx().send_viewport_cmd(egui::ViewportCommand::StartDrag);
    }
}

pub fn fonts(config: &Config) -> Result<egui::FontDefinitions> {
    crate::fonts::load(config)
}

impl App {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        config: Config,
        config_path: PathBuf,
    ) -> Result<Self> {
        let theme = config.theme()?;
        cc.egui_ctx.set_visuals(theme.visuals());
        cc.egui_ctx.set_fonts(fonts(&config)?);
        let pane = Pane::new(&config, &theme, &cc.egui_ctx, None)?;
        let config_dir = config_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(std::path::Path::new("."));
        let (plugins, mut errors) =
            Host::start(&config.plugins, config_dir, &config.env, &cc.egui_ctx);
        let server = Server::start(&takeover::dir(), &cc.egui_ctx)
            .inspect_err(|e| errors.push(format!("Other windows cannot take these tabs: {e:#}")))
            .ok();
        Ok(Self {
            config,
            theme,
            config_path,
            panes: BTreeMap::from([(1, pane)]),
            tabs: vec![Tab::new(1, 1)],
            widget: None,
            current: 0,
            next_id: 2,
            error: (!errors.is_empty()).then(|| errors.join("\n")),
            suppressed: HashSet::new(),
            plugins,
            server,
            picker: None,
        })
    }

    fn spawn(&mut self, ctx: &egui::Context) -> Result<PaneId> {
        ensure!(
            self.panes.len() < self.config.multiplexer.max_panes,
            "Pane limit reached"
        );
        // A new pane starts where the pane it was spawned from currently sits.
        let cwd = self
            .tabs
            .get(self.current)
            .and_then(|tab| self.panes.get(&self.focused_widget().unwrap_or(tab.active)))
            .and_then(Pane::cwd);
        let pane = Pane::new(&self.config, &self.theme, ctx, cwd.as_deref())?;
        let id = self.next_id;
        self.next_id += 1;
        self.panes.insert(id, pane);
        Ok(id)
    }

    fn tab_label(&self, index: usize) -> String {
        let pane = &self.panes[&self.tabs[index].active];
        let title = pane.terminal.title().unwrap_or("");
        let title: String = title.chars().take(28).collect();
        let title = if title.is_empty() { "shell" } else { &title };
        format!("{}: {title}", index + 1)
    }

    fn focused_widget(&self) -> Option<PaneId> {
        self.widget
            .filter(|widget| widget.focus == WidgetFocus::Focused)
            .map(|widget| widget.pane)
    }

    /// The pane that takes the keyboard: the focused widget, or else the current
    /// tab's active pane, which may be a hidden floating pane.
    fn active_pane(&self) -> PaneId {
        self.focused_widget()
            .unwrap_or(self.tabs[self.current].active)
    }

    fn active_visible(&self) -> bool {
        let tab = &self.tabs[self.current];
        self.focused_widget().is_some() || tab.is_visible(tab.active)
    }

    /// Hand the keyboard back to the current tab, leaving the widget on screen.
    fn blur_widget(&mut self) {
        if let Some(widget) = &mut self.widget
            && widget.focus == WidgetFocus::Focused
        {
            widget.focus = WidgetFocus::Shown;
        }
    }

    /// Show `pane` as the widget and give it the keyboard.
    fn focus_widget(&mut self, pane: PaneId, ctx: &egui::Context) {
        self.widget = Some(Widget {
            pane,
            focus: WidgetFocus::Focused,
        });
        ctx.memory_mut(|memory| memory.request_focus(egui::Id::new("keys")));
        ctx.request_repaint();
    }

    /// Move the widget, if any, into the current tab as a tiled pane.
    fn dock_widget(&mut self) {
        if let Some(widget) = self.widget.take() {
            self.tabs[self.current].tile(widget.pane, Axis::Horizontal);
        }
    }

    /// Give every tab to another window, and close this one.
    fn hand_over(&mut self, mut stream: UnixStream, ctx: &egui::Context) -> Result<()> {
        for pane in self.panes.values_mut() {
            pane.stop();
        }
        if let Err(error) = self.send_tabs(&mut stream, ctx) {
            for pane in self.panes.values_mut() {
                if let Err(e) = pane.resume() {
                    pane.error = Some(e.to_string());
                }
            }
            return Err(error);
        }
        for pane in std::mem::take(&mut self.panes).into_values() {
            pane.release();
        }
        self.tabs.clear();
        self.widget = None;
        self.server = None;
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        Ok(())
    }

    fn send_tabs(&mut self, stream: &mut UnixStream, ctx: &egui::Context) -> Result<()> {
        let mut placed = vec![];
        for tab in &self.tabs {
            for id in &tab.floats {
                let key = float_id(tab.id, *id).with("placement");
                let rect = self.panes[id].last_rect;
                let manual = ctx
                    .data(|data| data.get_temp::<FloatPlacement>(key))
                    .is_some_and(|placement| placement.manual);
                if manual && rect.is_positive() && rect.is_finite() {
                    let (min, size) = (rect.min, rect.size());
                    placed.push((*id, [min.x, min.y, size.x, size.y]));
                }
            }
        }
        // Tabs are only lent for this, so that nothing is lost if it fails.
        let window = takeover::Window {
            tabs: std::mem::take(&mut self.tabs),
            current: self.current,
            widget: self
                .widget
                .map(|widget| (widget.pane, widget.focus != WidgetFocus::Hidden)),
            placed,
            panes: self.panes.keys().copied().collect(),
        };
        let offered = takeover::offer(stream, &window);
        self.tabs = window.tabs;
        offered?;
        for pane in self.panes.values_mut() {
            takeover::send_session(stream, &pane.suspend()?)?;
        }
        takeover::finish(stream)
    }

    /// Add every tab of another window after this one's, which closes that window.
    fn take_tabs(&mut self, peer: &Peer, ctx: &egui::Context) -> Result<()> {
        let (mut stream, window) = takeover::request(peer)?;
        let count = self.panes.len() + window.panes.len();
        ensure!(
            count <= self.config.multiplexer.max_panes,
            "Taking those tabs needs max_panes to be at least {count}"
        );
        // Until it is accepted, failing anywhere leaves everything where it was.
        let mut ids = HashMap::new();
        let mut panes = vec![];
        let mut next_id = self.next_id;
        let mut new_id = || {
            next_id += 1;
            next_id - 1
        };
        for old in window.panes {
            let session = takeover::receive_session(&mut stream)?;
            let id = new_id();
            ids.insert(old, id);
            panes.push((id, Pane::restore(session, &self.config, &self.theme, ctx)?));
        }
        let renamed = |id: PaneId| ids.get(&id).copied();
        let mut tabs = window
            .tabs
            .into_iter()
            .map(|tab| tab.rename(new_id(), &renamed))
            .collect::<Option<Vec<_>>>()
            .context("The other window sent tabs without their panes")?;
        ensure!(!tabs.is_empty(), "The other window has no tabs");
        let current = self.tabs.len() + window.current.min(tabs.len() - 1);
        let widget = match window.widget {
            Some((id, shown)) => Some((renamed(id).context("The widget is missing")?, shown)),
            None => None,
        };
        if let Some((id, _)) = widget
            && self.widget.is_some()
        {
            // There is room for one widget, so theirs becomes a tab.
            tabs.push(Tab::new(new_id(), id));
        }
        takeover::accept(&mut stream)?;

        self.next_id = next_id;
        for (id, mut pane) in panes {
            if let Err(e) = pane.resume() {
                pane.error = Some(e.to_string());
            }
            self.panes.insert(id, pane);
        }
        self.blur_widget();
        if let Some((pane, shown)) = widget
            && self.widget.is_none()
        {
            let focus = if shown {
                WidgetFocus::Shown
            } else {
                WidgetFocus::Hidden
            };
            self.widget = Some(Widget { pane, focus });
        }
        for tab in &tabs {
            for (old, [x, y, width, height]) in &window.placed {
                if let Some(id) = ids.get(old).filter(|id| tab.floats.contains(id)) {
                    let placement = FloatPlacement {
                        manual: true,
                        taken: Some(Rect::from_min_size(
                            egui::pos2(*x, *y),
                            vec2(*width, *height),
                        )),
                        ..Default::default()
                    };
                    let key = float_id(tab.id, *id).with("placement");
                    ctx.data_mut(|data| data.insert_temp(key, placement));
                }
            }
        }
        self.tabs.extend(tabs);
        self.current = current;
        ctx.memory_mut(|memory| memory.request_focus(egui::Id::new("keys")));
        ctx.request_repaint();
        Ok(())
    }

    /// Choose which window to take tabs from. Keeps the keyboard from the panes.
    fn show_picker(&mut self, ctx: &egui::Context) {
        let Some(peers) = &self.picker else {
            return;
        };
        let mut picked = None;
        let shown = egui::Modal::new(egui::Id::new("take tabs")).show(ctx, |ui| {
            ui.label("Take every tab from which window? It closes; its programs keep running.");
            for (index, peer) in peers.iter().enumerate() {
                let label = format!("{}   {}", index + 1, peer.tabs.join("   "));
                let button = egui::Button::new(label).truncate();
                let key = egui::Key::from_name(&(index + 1).to_string());
                if ui.add(button).clicked()
                    || key.is_some_and(|key| ui.input(|i| i.key_pressed(key)))
                {
                    picked = Some(index);
                }
            }
            ui.button("Cancel").clicked()
        });
        let cancelled = shown.inner || shown.should_close();
        if let Some(index) = picked {
            let peer = self.picker.take().unwrap().swap_remove(index);
            if let Err(e) = self.take_tabs(&peer, ctx) {
                self.error = Some(format!("{e:#}"));
            }
        } else if cancelled {
            self.picker = None;
        }
    }

    /// Switches theme for this session. Every open pane is retinted, since a
    /// terminal keeps its palette rather than asking for it each frame.
    fn set_theme(&mut self, name: &str, ctx: &egui::Context) -> Result<()> {
        let previous = std::mem::replace(&mut self.config.theme, name.to_owned());
        self.theme = self.config.theme().inspect_err(|_| {
            self.config.theme = previous;
        })?;
        for pane in self.panes.values_mut() {
            pane::apply_config(&mut pane.terminal, &self.config, &self.theme)?;
        }
        ctx.set_visuals(self.theme.visuals());
        Ok(())
    }

    /// Plugin panels in navigation order. Visible floating panes keep focus to
    /// themselves, as they do for tiled panes.
    fn navigable_panels(&self) -> Vec<Target> {
        let tab = &self.tabs[self.current];
        if tab.floats_visible && !tab.floats.is_empty() {
            return vec![];
        }
        let mut panels = vec![];
        for (index, plugin) in self.plugins.runtimes.iter().enumerate() {
            let mut ids: Vec<_> = plugin.panels.keys().cloned().collect();
            ids.sort();
            panels.extend(ids.into_iter().map(|id| Target::Panel(index, id)));
        }
        panels
    }

    fn panel(&self, index: usize, id: &str) -> Option<&crate::plugin_api::Panel> {
        self.plugins.runtimes.get(index)?.panels.get(id)
    }

    /// The panel whose list or text field had keyboard focus in the last frame.
    fn focused_panel(&self) -> Option<Target> {
        self.navigable_panels().into_iter().find(|target| {
            let Target::Panel(index, id) = target else {
                return false;
            };
            self.panel(*index, id)
                .is_some_and(|panel| panel.focused.is_some() || panel.editing.is_some())
        })
    }

    fn rect(&self, target: &Target) -> Option<Rect> {
        match target {
            Target::Pane(id) => self.panes.get(id).map(|pane| pane.last_rect),
            Target::Panel(index, id) => {
                let panel = self.panel(*index, id)?;
                // Floating panels overlap the panes, so only docked ones have a direction.
                panel
                    .placement
                    .is_some_and(|placement| !matches!(placement, PanelPlacement::Floating))
                    .then_some(panel.rect?)
            }
        }
    }

    fn focus(&mut self, target: Target, ctx: &egui::Context) {
        match target {
            Target::Pane(id) => {
                self.blur_widget();
                self.tabs[self.current].active = id;
                ctx.memory_mut(|memory| memory.request_focus(egui::Id::new("keys")));
            }
            Target::Panel(index, id) => {
                if let Some(panel) = self.plugins.runtimes[index].panels.get_mut(&id) {
                    panel.focus_request = Some(None);
                }
            }
        }
        ctx.request_repaint();
    }

    fn focus_direction(&mut self, direction: Direction, ctx: &egui::Context) {
        let panels = self.navigable_panels();
        let from = self.focused_panel();
        let tab = &mut self.tabs[self.current];
        if from.is_none() {
            let rects = self
                .panes
                .iter()
                .map(|(id, pane)| (*id, pane.last_rect))
                .collect::<Vec<_>>();
            if tab.focus_direction(direction, &rects) {
                return;
            }
        }
        // Past the outermost pane, or from a panel, panels join the panes.
        let source = from.clone().unwrap_or(Target::Pane(tab.active));
        let mut targets = vec![];
        if from.is_some() {
            let ids = if tab.zoomed {
                vec![tab.active]
            } else {
                tab.navigation_ids()
            };
            targets.extend(ids.into_iter().map(Target::Pane));
        }
        targets.extend(
            panels
                .into_iter()
                .filter(|panel| Some(panel) != from.as_ref()),
        );
        let (targets, rects): (Vec<_>, Vec<_>) = targets
            .into_iter()
            .filter_map(|target| Some((self.rect(&target)?, target)))
            .map(|(rect, target)| (target, rect))
            .unzip();
        if let Some(source) = self.rect(&source)
            && let Some(index) = crate::layout::nearest(direction, source, &rects)
        {
            self.focus(targets[index].clone(), ctx);
        }
    }

    /// Next or previous pane, then the plugin panels, wrapping around.
    fn cycle_focus(&mut self, backwards: bool, ctx: &egui::Context) {
        let panels = self.navigable_panels();
        if panels.is_empty() {
            self.tabs[self.current].cycle(backwards);
            return;
        }
        let current = self
            .focused_panel()
            .unwrap_or(Target::Pane(self.tabs[self.current].active));
        let mut targets: Vec<_> = self.tabs[self.current]
            .navigation_ids()
            .into_iter()
            .map(Target::Pane)
            .collect();
        targets.extend(panels);
        let next = match targets.iter().position(|target| *target == current) {
            Some(pos) => (pos + if backwards { targets.len() - 1 } else { 1 }) % targets.len(),
            None => 0,
        };
        self.focus(targets[next].clone(), ctx);
    }

    fn action(&mut self, action: Action, ctx: &egui::Context) -> Result<()> {
        let active = self.active_pane();
        match action {
            Action::NewPane => {
                let tab = &self.tabs[self.current];
                let action = if tab.floats_visible && !tab.floats.is_empty() {
                    Action::NewFloating
                } else {
                    let rect = self.panes[&tab.active].last_rect;
                    if rect.is_positive() && rect.height() > rect.width() {
                        Action::SplitDown
                    } else {
                        Action::SplitRight
                    }
                };
                self.action(action, ctx)?;
            }
            Action::SplitRight | Action::SplitDown => {
                let id = self.spawn(ctx)?;
                self.blur_widget();
                let axis = if action == Action::SplitRight {
                    Axis::Horizontal
                } else {
                    Axis::Vertical
                };
                self.tabs[self.current].tile(id, axis);
            }
            Action::NewFloating => {
                let id = self.spawn(ctx)?;
                self.blur_widget();
                let tab = &mut self.tabs[self.current];
                tab.floats.push(id);
                tab.active = id;
                tab.floats_visible = true;
                tab.zoomed = false;
            }
            // With the widget focused: floating docks it, zooming does nothing, and
            // moving focus returns to the tab.
            Action::ToggleFloating if self.focused_widget().is_some() => self.dock_widget(),
            Action::ZoomPane if self.focused_widget().is_some() => {}
            Action::FocusLeft
            | Action::FocusDown
            | Action::FocusUp
            | Action::FocusRight
            | Action::NextPane
            | Action::PreviousPane
                if self.focused_widget().is_some() && self.focused_panel().is_none() =>
            {
                self.blur_widget()
            }
            Action::ToggleFloating => {
                let tab = &mut self.tabs[self.current];
                let was_floating = tab.floats.contains(&active);
                tab.detach(active);
                if was_floating {
                    if let Some(root) = &mut tab.root {
                        root.split(root.first(), active, Axis::Horizontal);
                    } else {
                        tab.root = Some(Layout::Pane(active));
                    }
                } else {
                    tab.floats.push(active);
                    tab.floats_visible = true;
                }
            }
            Action::ToggleFloats => {
                if self.tabs[self.current].floats.is_empty() {
                    self.action(Action::NewFloating, ctx)?;
                } else {
                    self.blur_widget();
                    self.tabs[self.current].toggle_floats();
                }
            }
            Action::ToggleWidget => match &mut self.widget {
                // Showing it leaves the keyboard alone: it is mostly there to be read.
                Some(widget) => {
                    widget.focus = if widget.focus == WidgetFocus::Hidden {
                        WidgetFocus::Shown
                    } else {
                        WidgetFocus::Hidden
                    }
                }
                None => {
                    let id = self.spawn(ctx)?;
                    self.focus_widget(id, ctx);
                }
            },
            Action::FocusWidget => {
                if self.focused_widget().is_some() {
                    self.blur_widget();
                } else {
                    let id = match self.widget {
                        Some(widget) => widget.pane,
                        None => self.spawn(ctx)?,
                    };
                    self.focus_widget(id, ctx);
                }
            }
            Action::TakeTabs => {
                let mut peers = takeover::others(&takeover::dir())?;
                match peers.len() {
                    0 => anyhow::bail!("There is no other window to take tabs from"),
                    1 => self.take_tabs(&peers.remove(0), ctx)?,
                    _ => self.picker = Some(peers),
                }
            }
            Action::PinWidget => {
                if self.focused_widget().is_some() {
                    self.dock_widget();
                } else {
                    if self.widget.is_some() {
                        // The previous widget takes the pane's place in the tab.
                        self.dock_widget();
                    } else if self.tabs[self.current].ids() == [active] {
                        // Do not leave the tab empty.
                        let id = self.spawn(ctx)?;
                        self.tabs[self.current].tile(id, Axis::Horizontal);
                    }
                    self.detach(active, self.panes[&active].last_rect);
                    self.focus_widget(active, ctx);
                }
            }
            Action::FocusLeft | Action::FocusDown | Action::FocusUp | Action::FocusRight => {
                let direction = match action {
                    Action::FocusLeft => Direction::Left,
                    Action::FocusDown => Direction::Down,
                    Action::FocusUp => Direction::Up,
                    _ => Direction::Right,
                };
                self.focus_direction(direction, ctx);
            }
            Action::NextPane | Action::PreviousPane => {
                self.cycle_focus(action == Action::PreviousPane, ctx)
            }
            Action::ClosePane => self.close(active, ctx),
            Action::ZoomPane => {
                let tab = &mut self.tabs[self.current];
                if tab.is_visible(tab.active) {
                    tab.zoomed = !tab.zoomed;
                }
            }
            Action::NewTab => {
                let id = self.spawn(ctx)?;
                self.blur_widget();
                self.tabs.push(Tab::new(id, id));
                self.current = self.tabs.len() - 1;
            }
            Action::NextTab => {
                self.blur_widget();
                self.current = (self.current + 1) % self.tabs.len()
            }
            Action::PreviousTab => {
                self.blur_widget();
                self.current = (self.current + self.tabs.len() - 1) % self.tabs.len()
            }
            Action::ReloadConfig => {
                let config = Config::load(&self.config_path)?;
                let fonts = fonts(&config)?;
                self.theme = config.theme()?;
                for pane in self.panes.values_mut() {
                    pane::apply_config(&mut pane.terminal, &config, &self.theme)?;
                }
                ctx.set_fonts(fonts);
                ctx.set_visuals(self.theme.visuals());
                self.config = config;
            }
            Action::Copy => {
                if let Some(text) = self.panes[&active].copy()? {
                    ctx.copy_text(text);
                }
            }
            Action::Paste => ctx.send_viewport_cmd(egui::ViewportCommand::RequestPaste),
            Action::OpenScrollback => {
                self.panes.get_mut(&active).unwrap().open_scrollback(
                    &self.config,
                    &self.theme,
                    ctx,
                )?;
            }
        }
        Ok(())
    }

    fn close(&mut self, id: PaneId, ctx: &egui::Context) {
        let closed_rect = self
            .panes
            .remove(&id)
            .map_or(Rect::NOTHING, |pane| pane.last_rect);
        if self.widget.is_some_and(|widget| widget.pane == id) {
            self.widget = None;
            return;
        }
        self.detach(id, closed_rect);
        self.tabs.retain(|t| !t.ids().is_empty());
        self.current = self.current.min(self.tabs.len().saturating_sub(1));
        if self.tabs.is_empty() {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }

    /// Take a pane that was at `rect` out of its tab, moving focus to the nearest
    /// one left. This can leave the tab empty.
    fn detach(&mut self, id: PaneId, rect: Rect) {
        let closed_rect = Some(rect).filter(|rect| rect.is_positive() && rect.is_finite());
        for tab in &mut self.tabs {
            if !tab.ids().contains(&id) {
                continue;
            }
            let previous_order = tab.navigation_ids();
            let closed_index = previous_order.iter().position(|pane| *pane == id);
            tab.detach(id);
            if tab.root.is_none() {
                tab.floats_visible = true;
            }
            if tab.active == id {
                let nearest = tab
                    .navigation_ids()
                    .into_iter()
                    .map(|candidate| {
                        let rect = self.panes[&candidate].last_rect;
                        let distance = closed_rect
                            .filter(|_| rect.is_positive() && rect.is_finite())
                            .map_or(f32::INFINITY, |source| {
                                source.center().distance_sq(rect.center())
                            });
                        let order_distance = closed_index
                            .zip(previous_order.iter().position(|pane| *pane == candidate))
                            .map_or(usize::MAX, |(closed, next)| closed.abs_diff(next));
                        (candidate, distance, order_distance)
                    })
                    .min_by(|a, b| {
                        a.1.total_cmp(&b.1)
                            .then_with(|| a.2.cmp(&b.2))
                            .then_with(|| a.0.cmp(&b.0))
                    });
                if let Some((next, _, _)) = nearest {
                    tab.active = next;
                }
            }
        }
    }

    fn pane_state(&self, id: PaneId, floating: bool) -> PaneState {
        let pane = &self.panes[&id];
        PaneState {
            id,
            floating,
            title: pane.terminal.title().unwrap_or("").into(),
            exited: pane.dead,
            cwd: pane.cwd().and_then(|path| path.to_str().map(str::to_owned)),
            program: pane.pty.program(),
        }
    }

    fn plugin_state(&self) -> State {
        State {
            widget: self.widget.map(|widget| WidgetState {
                pane: self.pane_state(widget.pane, false),
                visible: widget.focus != WidgetFocus::Hidden,
                focused: widget.focus == WidgetFocus::Focused,
            }),
            active_tab: self.tabs.get(self.current).map(|tab| tab.id),
            tabs: self
                .tabs
                .iter()
                .map(|tab| TabState {
                    id: tab.id,
                    active_pane: tab.active,
                    floats_visible: tab.floats_visible,
                    zoomed: tab.zoomed,
                    panes: tab
                        .ids()
                        .iter()
                        .map(|id| self.pane_state(*id, tab.floats.contains(id)))
                        .collect(),
                })
                .collect(),
        }
    }

    fn plugin_request(
        &mut self,
        index: usize,
        operation: Operation,
        ctx: &egui::Context,
    ) -> Result<serde_json::Value> {
        use serde_json::json;
        match operation {
            Operation::GetState {} => return Ok(serde_json::to_value(self.plugin_state())?),
            Operation::OpenTerminal { program, args, cwd } => {
                ensure!(!self.tabs.is_empty(), "no active tab");
                ensure!(
                    self.panes.len() < self.config.multiplexer.max_panes,
                    "Pane limit reached"
                );
                ensure!(
                    !program.is_empty() && !program.contains('\0'),
                    "invalid program"
                );
                ensure!(
                    args.len() <= 256 && args.iter().all(|arg| !arg.contains('\0')),
                    "invalid program arguments"
                );
                let cwd = std::path::Path::new(&cwd);
                ensure!(
                    cwd.is_absolute() && cwd.is_dir(),
                    "working directory must be an existing absolute directory"
                );
                let mut config = self.config.clone();
                config.shell = std::iter::once(program).chain(args).collect();
                let pane = Pane::new(&config, &self.theme, ctx, Some(cwd))?;
                let id = self.next_id;
                self.next_id += 1;
                self.panes.insert(id, pane);
                self.blur_widget();
                let tab = &mut self.tabs[self.current];
                tab.tile(id, Axis::Horizontal);
                tab.floats_visible = false;
                ctx.memory_mut(|memory| memory.request_focus(egui::Id::new("keys")));
                return Ok(json!(crate::plugin_api::PaneState {
                    id,
                    title: String::new(),
                    floating: false,
                    exited: false,
                    cwd: cwd.to_str().map(str::to_owned),
                    program: None,
                }));
            }
            Operation::Execute { action } => {
                ensure!(!self.tabs.is_empty(), "no active tab");
                self.action(action, ctx)?;
            }
            Operation::FocusPane { pane }
                if self.widget.is_some_and(|widget| widget.pane == pane) =>
            {
                self.focus_widget(pane, ctx)
            }
            Operation::FocusPane { pane } => {
                let index = self
                    .tabs
                    .iter()
                    .position(|tab| tab.ids().contains(&pane))
                    .ok_or_else(|| anyhow::anyhow!("unknown pane {pane}"))?;
                self.blur_widget();
                self.current = index;
                let tab = &mut self.tabs[index];
                tab.active = pane;
                tab.floats_visible = tab.floats.contains(&pane);
            }
            Operation::FocusTab { tab } => {
                self.current = self
                    .tabs
                    .iter()
                    .position(|candidate| candidate.id == tab)
                    .ok_or_else(|| anyhow::anyhow!("unknown tab {tab}"))?;
                self.blur_widget();
            }
            Operation::ReadTerminal { pane } => {
                use libghostty_vt::fmt::{Formatter, FormatterOptions};
                let pane = self
                    .panes
                    .get(&pane)
                    .ok_or_else(|| anyhow::anyhow!("unknown pane {pane}"))?;
                let bytes = Formatter::new(
                    &pane.terminal,
                    FormatterOptions::new().with_trim(true).with_unwrap(true),
                )?
                .format_alloc(None)?;
                return Ok(json!(last_lines(
                    &String::from_utf8_lossy(&bytes),
                    128 * 1024
                )));
            }
            Operation::WriteTerminal { pane, text } => {
                self.panes
                    .get_mut(&pane)
                    .ok_or_else(|| anyhow::anyhow!("unknown pane {pane}"))?
                    .send(text.into_bytes())?;
            }
            Operation::RegisterCommand { command } => {
                ensure!(plugins::valid_id(&command.id), "invalid command id");
                ensure!(
                    !command.title.trim().is_empty() && command.title.len() <= 200,
                    "invalid command title"
                );
                let commands = &mut self.plugins.runtimes[index].commands;
                ensure!(
                    commands.contains_key(&command.id) || commands.len() < 64,
                    "command limit reached"
                );
                commands.insert(command.id.clone(), command);
            }
            Operation::UnregisterCommand { command } => {
                self.plugins.runtimes[index].commands.remove(&command);
            }
            Operation::SetPanel { mut panel } => {
                panel.validate()?;
                let panels = &mut self.plugins.runtimes[index].panels;
                ensure!(
                    panels.contains_key(&panel.id) || panels.len() < 8,
                    "panel limit reached"
                );
                if let Some(previous) = panels.remove(&panel.id) {
                    panel.keep_state(previous);
                } else {
                    panel.expand_new_branches(None);
                }
                panels.insert(panel.id.clone(), panel);
            }
            Operation::RemovePanel { panel } => {
                self.plugins.runtimes[index].panels.remove(&panel);
            }
            Operation::FocusPanel { panel, control } => {
                let panel = self.plugins.runtimes[index]
                    .panels
                    .get_mut(&panel)
                    .ok_or_else(|| anyhow::anyhow!("unknown panel {panel}"))?;
                if let Some(control) = &control {
                    let mut found = false;
                    crate::plugin_ui::walk(&panel.elements, &mut |element| {
                        found |= crate::plugin_ui::control_id(element) == Some(control);
                    });
                    ensure!(found, "unknown control {control}");
                }
                panel.focus_request = Some(control);
                ctx.request_repaint();
            }
            Operation::Navigate { panel, control, to } => {
                let plugin = &mut self.plugins.runtimes[index];
                let panel = plugin
                    .panels
                    .get_mut(&panel)
                    .ok_or_else(|| anyhow::anyhow!("unknown panel {panel}"))?;
                for data in crate::plugin_ui::navigate(panel, &control, to)? {
                    plugin.send(Event::Ui { data })?;
                }
                ctx.request_repaint();
            }
            Operation::ReportError { message } => {
                self.error = Some(format!(
                    "Plugin {}: {message}",
                    self.plugins.runtimes[index].id
                ));
            }
        }
        Ok(serde_json::Value::Null)
    }

    fn poll_plugins(&mut self, ctx: &egui::Context) {
        use serde_json::json;
        if self.plugins.runtimes.is_empty() {
            return;
        }
        for index in 0..self.plugins.runtimes.len() {
            // Bound work per frame even when a plugin continuously sends requests.
            for count in 0..32 {
                let Some(request) = self.plugins.runtimes[index].poll() else {
                    break;
                };
                let response = match request {
                    Ok(request) => {
                        let response = match self.plugin_request(index, request.operation, ctx) {
                            Ok(result) => json!({"result": result}),
                            Err(error) => json!({"error": error.to_string()}),
                        };
                        request
                            .reply
                            .try_send(response)
                            .map_err(|e| anyhow::anyhow!(e.to_string()))
                    }
                    Err(error) => Err(anyhow::anyhow!(error)),
                };
                if let Err(e) = response {
                    let plugin = &mut self.plugins.runtimes[index];
                    self.error = Some(format!("Plugin {}: {e}", plugin.id));
                    plugin.stop();
                    break;
                }
                if count == 31 {
                    ctx.request_repaint();
                }
            }
        }
        // Directory changes need polling even when the shell emits no OSC 7.
        // Bound OS process-directory lookups rather than doing them each frame.
        let now = std::time::Instant::now();
        if let Some(next) = self.plugins.next_state_poll
            && now < next
        {
            ctx.request_repaint_after(next - now);
            return;
        }
        self.plugins.next_state_poll = Some(now + std::time::Duration::from_millis(250));
        ctx.request_repaint_after(std::time::Duration::from_millis(250));
        let state = self.plugin_state();
        let serialized = serde_json::to_value(&state).unwrap();
        for plugin in &mut self.plugins.runtimes {
            if plugin.is_running() && plugin.last_state.as_ref() != Some(&serialized) {
                if let Err(e) = plugin.send(Event::State {
                    state: state.clone(),
                }) {
                    self.error = Some(format!("Plugin {}: {e}", plugin.id));
                    plugin.stop();
                } else {
                    plugin.last_state = Some(serialized.clone());
                }
            }
        }
    }

    /// Handle key bindings, and with `forward`, send other keys to the active pane.
    fn keyboard(&mut self, ctx: &egui::Context, forward: bool) -> Result<()> {
        let events = ctx.input(|i| i.events.clone());
        let modifiers = ctx.input(|i| i.modifiers);
        let mut terminal_events = vec![];
        let mut suppress_text = false;
        for event in events {
            if let egui::Event::Key {
                key,
                pressed,
                repeat,
                modifiers,
                ..
            } = &event
            {
                suppress_text = false;
                if !pressed && self.suppressed.remove(key) {
                    continue;
                }
                let binding = self.config.keys.iter().find_map(|(s, b)| {
                    let shortcut = config::shortcut(s).ok()?;
                    let m = shortcut.modifiers;
                    (shortcut.logical_key == *key
                        && m.ctrl == modifiers.ctrl
                        && m.shift == modifiers.shift
                        && m.alt == modifiers.alt
                        && m.mac_cmd == modifiers.mac_cmd)
                        .then(|| b.clone())
                });
                if *pressed && let Some(binding) = binding {
                    self.flush_keys(&mut terminal_events)?;
                    self.suppressed.insert(*key);
                    suppress_text = true;
                    if !repeat {
                        match binding {
                            config::Binding::Action(action) => self.action(action, ctx)?,
                            config::Binding::Plugin { plugin, command } => {
                                self.plugins.invoke_named(&plugin, &command)?
                            }
                        }
                    }
                    if self.tabs.is_empty() {
                        return Ok(());
                    }
                    continue;
                }
            }
            if !forward {
                continue;
            }
            if suppress_text && matches!(event, egui::Event::Text(_)) {
                continue;
            }
            let active = self.active_pane();
            if !self.active_visible() {
                continue;
            }
            match event {
                egui::Event::Paste(text) => {
                    self.flush_keys(&mut terminal_events)?;
                    self.panes.get_mut(&active).unwrap().paste(&text)?;
                }
                egui::Event::Copy => {
                    self.flush_keys(&mut terminal_events)?;
                    if modifiers.shift || modifiers.mac_cmd {
                        self.action(Action::Copy, ctx)?;
                    } else {
                        self.panes.get_mut(&active).unwrap().send(vec![3])?;
                    }
                }
                egui::Event::Cut => {
                    self.flush_keys(&mut terminal_events)?;
                    self.panes.get_mut(&active).unwrap().send(vec![24])?;
                }
                other => terminal_events.push(other),
            }
        }
        self.flush_keys(&mut terminal_events)
    }

    fn flush_keys(&mut self, events: &mut Vec<egui::Event>) -> Result<()> {
        if events.is_empty() {
            return Ok(());
        }
        let active = self.active_pane();
        if !self.active_visible() {
            events.clear();
            return Ok(());
        }
        let pane = self.panes.get_mut(&active).unwrap();
        let encoded = input::encode(&pane.terminal, events)?;
        pane.send(encoded)?;
        events.clear();
        Ok(())
    }
}

impl eframe::App for App {
    #[cfg(target_os = "macos")]
    fn raw_input_hook(&mut self, ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        // Winit's file drags carry no position and the drag sends no cursor
        // moves, so egui would still see the pointer where it last left the
        // window. Ask AppKit where the drag is, so the highlight follows it and
        // the drop lands on the pane under it.
        let hovering = !raw_input.hovered_files.is_empty();
        if (hovering || !raw_input.dropped_files.is_empty())
            && let Some(pos) = crate::macos::cursor_position()
        {
            raw_input
                .events
                .push(egui::Event::PointerMoved(pos / ctx.zoom_factor()));
        }
        if hovering {
            ctx.request_repaint_after(std::time::Duration::from_millis(16));
        }
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        #[cfg(target_os = "macos")]
        {
            static ICON: std::sync::Once = std::sync::Once::new();
            ICON.call_once(|| {
                if let Err(e) = crate::macos::apply_icon() {
                    self.error = Some(format!("{e:#}"));
                }
            });
        }
        #[cfg(target_os = "macos")]
        if let Some(error) = crate::macos::take_error() {
            self.error = Some(error);
        }
        if self.tabs.is_empty() {
            return;
        }
        for pane in self.panes.values_mut() {
            pane.drain(ctx);
            if let Some(text) = pane.take_clipboard_write()
                && self.config.clipboard_write
            {
                ctx.copy_text(text);
            }
        }
        self.poll_plugins(ctx);
        if self.tabs.is_empty() {
            return;
        }
        if let Some(server) = &self.server {
            server.describe(
                (0..self.tabs.len())
                    .map(|index| self.tab_label(index))
                    .collect(),
            );
            if let Some(stream) = server.poll() {
                match self.hand_over(stream, ctx) {
                    Ok(()) => return,
                    Err(e) => self.error = Some(format!("{e:#}")),
                }
            }
        }
        // Native plugin text fields must receive typing without forwarding it to the PTY.
        let editing_ui = ctx.memory(|m| m.focused().is_some_and(|id| id != egui::Id::new("keys")));
        // Bindings still work while a plugin list has focus, but not while typing.
        let typing = self
            .plugins
            .runtimes
            .iter()
            .any(|plugin| plugin.panels.values().any(|panel| panel.editing.is_some()));
        let picking = self.picker.is_some();
        self.show_picker(ctx);
        if !editing_ui && !picking {
            grab_keys(ctx);
        }
        if (!editing_ui || !typing)
            && !picking
            && let Err(e) = self.keyboard(ctx, !editing_ui)
        {
            self.error = Some(e.to_string());
        }
        if self.tabs.is_empty() {
            return;
        }
        let mut action = None;
        let mut picked = None;
        let mut plugin_command = None;
        // Set when a click lands in the tab, taking the keyboard from the widget.
        let mut focus_tab = false;
        egui::TopBottomPanel::top("tabs").show(ctx, |ui| {
            ui.horizontal_wrapped(|ui| {
                if cfg!(target_os = "macos") {
                    ui.add_space(TITLEBAR_INSET);
                    ui.set_min_height(TITLEBAR_HEIGHT);
                }
                for index in 0..self.tabs.len() {
                    let label = self.tab_label(index);
                    if ui.selectable_label(self.current == index, label).clicked() {
                        self.current = index;
                        focus_tab = true;
                    }
                }
                if ui.button("+").on_hover_text("New tab").clicked() {
                    action = Some(Action::NewTab);
                }
                ui.menu_button("Pane", |ui| {
                    for (label, a) in [
                        ("New pane", Action::NewPane),
                        ("Split right", Action::SplitRight),
                        ("Split down", Action::SplitDown),
                        ("New floating pane", Action::NewFloating),
                        ("Float / dock", Action::ToggleFloating),
                        ("Show / hide floating panes", Action::ToggleFloats),
                        ("Show / hide widget", Action::ToggleWidget),
                        ("Focus / leave widget", Action::FocusWidget),
                        ("Pin as widget / dock", Action::PinWidget),
                        ("Zoom / restore", Action::ZoomPane),
                        ("Next pane", Action::NextPane),
                        ("Close pane", Action::ClosePane),
                        ("Open scrollback in editor", Action::OpenScrollback),
                        ("Take tabs from another window", Action::TakeTabs),
                    ] {
                        if ui.button(label).clicked() {
                            action = Some(a);
                            ui.close();
                        }
                    }
                });
                if self.plugins.runtimes.iter().any(|p| !p.commands.is_empty()) {
                    ui.menu_button("Plugins", |ui| {
                        for (index, plugin) in self.plugins.runtimes.iter().enumerate() {
                            ui.menu_button(&plugin.id, |ui| {
                                for command in plugin.commands.values() {
                                    let bound = config::Binding::Plugin {
                                        plugin: plugin.id.clone(),
                                        command: command.id.clone(),
                                    };
                                    let key = self.config.keys.iter().find(|(_, b)| **b == bound);
                                    let mut button = egui::Button::new(&command.title);
                                    if let Some((key, _)) = key {
                                        button = button.shortcut_text(key);
                                    }
                                    if ui.add(button).clicked() {
                                        plugin_command = Some((index, command.id.clone()));
                                        ui.close();
                                    }
                                }
                            });
                        }
                    });
                }
                ui.menu_button("Settings", |ui| {
                    if ui.button("Reload config").clicked() {
                        action = Some(Action::ReloadConfig);
                        ui.close();
                    }
                    ui.menu_button("Theme", |ui| {
                        ui.label("Applies now; set `theme` in the config to keep it.");
                        egui::ScrollArea::vertical()
                            .max_height(420.0)
                            .show(ui, |ui| {
                                for name in theme::names() {
                                    let current = self.config.theme == name;
                                    if ui.selectable_label(current, name).clicked() && !current {
                                        picked = Some(name);
                                        ui.close();
                                    }
                                }
                            });
                    });
                });
            });
            if cfg!(target_os = "macos") {
                drag_window(ui);
            }
        });
        if let Some(error) = self.error.clone() {
            egui::TopBottomPanel::bottom("error").show(ctx, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.colored_label(theme::color(self.theme.ansi[9]), error);
                    if ui.button("Dismiss").clicked() {
                        self.error = None;
                    }
                });
            });
        }
        for error in self.plugins.show_panels(ctx) {
            self.error = Some(error);
        }
        let bg = theme::color(self.theme.background);
        let widget_focused = self.focused_widget().is_some();
        let tab = &mut self.tabs[self.current];
        let mut tiled = vec![];
        let mut workspace = Rect::NOTHING;
        egui::CentralPanel::default()
            .frame(egui::Frame::NONE.fill(bg))
            .show(ctx, |ui| {
                workspace = ui.max_rect();
                if tab.zoomed {
                    tiled.push((tab.active, workspace));
                } else if let Some(root) = &mut tab.root {
                    root.arrange(ui, workspace, &mut tiled, 1);
                }
                for (id, rect) in &tiled {
                    let pane = self.panes.get_mut(id).unwrap();
                    let active = tab.active == *id && !widget_focused;
                    if !tab.zoomed {
                        pane.last_rect = *rect;
                    }
                    let chrome = Chrome {
                        active,
                        title: self.config.multiplexer.title_bars,
                    };
                    if show_pane(ui, *id, pane, *rect, &self.config, &self.theme, chrome) {
                        tab.active = *id;
                        focus_tab = true;
                    }
                }
            });
        if tab.floats_visible && !tab.zoomed {
            for (index, id) in tab.floats.clone().into_iter().enumerate() {
                let pane = self.panes.get_mut(&id).unwrap();
                let window_id = float_id(tab.id, id);
                let active = tab.active == id && !widget_focused;
                let window = egui::Window::new(pane_title(id, pane))
                    .id(window_id)
                    .title_bar(false)
                    // A floating pane moves by its title bar; without one it stays put.
                    .movable(self.config.multiplexer.title_bars)
                    .constrain_to(workspace)
                    .min_size(vec2(160.0, 100.0))
                    .frame(egui::Frame::NONE.fill(bg));
                let result = position_float(
                    ctx,
                    window,
                    window_id,
                    index,
                    workspace,
                    &self.config.multiplexer,
                )
                .show(ctx, |ui| {
                    let rect = ui.available_rect_before_wrap();
                    ui.allocate_rect(rect, egui::Sense::hover());
                    pane.last_rect = rect;
                    let chrome = Chrome {
                        active,
                        title: self.config.multiplexer.title_bars,
                    };
                    if show_pane(ui, id, pane, rect, &self.config, &self.theme, chrome) {
                        tab.active = id;
                        focus_tab = true;
                    }
                });
                if let Some(result) = result {
                    remember_float_interaction(ctx, window_id, &result.response);
                    if result.response.contains_pointer() && ctx.input(|i| i.pointer.any_pressed())
                    {
                        tab.active = id;
                        focus_tab = true;
                    }
                }
                if active {
                    ctx.move_to_top(egui::LayerId::new(egui::Order::Middle, window_id));
                }
            }
        }
        if focus_tab {
            self.blur_widget();
        }
        if let Some(widget) = &mut self.widget
            && widget.focus != WidgetFocus::Hidden
        {
            let id = widget.pane;
            let pane = self.panes.get_mut(&id).unwrap();
            let rect = widget_rect(workspace, &self.config.multiplexer);
            let chrome = Chrome {
                active: widget.focus == WidgetFocus::Focused,
                title: self.config.multiplexer.title_bars,
            };
            // Floating panes are in the middle layer, so this stays above them
            // whichever was used last.
            egui::Area::new(egui::Id::new(("widget", id)))
                .order(egui::Order::Foreground)
                .fixed_pos(rect.min)
                .show(ctx, |ui| {
                    let (rect, _) = ui.allocate_exact_size(rect.size(), egui::Sense::hover());
                    ui.painter()
                        .rect_filled(rect, self.config.multiplexer.corner_radius, bg);
                    pane.last_rect = rect;
                    if show_pane(ui, id, pane, rect, &self.config, &self.theme, chrome) {
                        widget.focus = WidgetFocus::Focused;
                    }
                });
        }
        let active = self.active_pane();
        let active_visible = self.active_visible();
        if let Some((index, command)) = plugin_command
            && let Err(e) = self.plugins.invoke(index, &command)
        {
            self.error = Some(e.to_string());
        }
        for (id, pane) in &mut self.panes {
            if let Err(e) = pane
                .focus(*id == active && active_visible && !editing_ui && ctx.input(|i| i.focused))
            {
                pane.error = Some(e.to_string());
            }
        }
        if let Some(name) = picked
            && let Err(e) = self.set_theme(name, ctx)
        {
            self.error = Some(e.to_string());
        }
        if !self.tabs.is_empty()
            && let Some(action) = action
            && let Err(e) = self.action(action, ctx)
        {
            self.error = Some(e.to_string());
        }
    }
}

/// The end of `text`, up to `limit` bytes, starting with a whole line if it can.
fn last_lines(text: &str, limit: usize) -> &str {
    let Some(mut start) = text.len().checked_sub(limit) else {
        return text;
    };
    // Looking from one byte back also finds a line that starts exactly there.
    if let Some(newline) = text.as_bytes()[start.saturating_sub(1)..]
        .iter()
        .position(|byte| *byte == b'\n')
        && start > 0
    {
        start += newline;
    }
    &text[text.ceil_char_boundary(start)..]
}

/// Something that keyboard focus can move to.
#[derive(Clone, Debug, PartialEq)]
enum Target {
    Pane(PaneId),
    /// A plugin panel, by runtime index and panel ID.
    Panel(usize, String),
}

/// Parks keyboard focus on a widget that never exists, with every navigation key
/// filtered out. Otherwise egui spends Tab, the arrows and Escape on moving focus
/// between the tab bar and the menu buttons instead of leaving them for the shell.
fn grab_keys(ctx: &egui::Context) {
    let id = egui::Id::new("keys");
    // Registers the id for this pass so egui's dead-mans-switch keeps the focus.
    ctx.check_for_id_clash(id, Rect::NOTHING, "key sink");
    ctx.memory_mut(|m| {
        if m.focused() != Some(id) {
            m.request_focus(id);
        }
        // Only applies once the sink has held focus for a full frame.
        m.set_focus_lock_filter(
            id,
            egui::EventFilter {
                tab: true,
                horizontal_arrows: true,
                vertical_arrows: true,
                escape: true,
            },
        );
    });
}

/// How a pane is drawn.
#[derive(Clone, Copy)]
struct Chrome {
    active: bool,
    title: bool,
}

fn show_pane(
    ui: &mut egui::Ui,
    id: PaneId,
    pane: &mut Pane,
    rect: Rect,
    config: &Config,
    theme: &Theme,
    Chrome { active, title }: Chrome,
) -> bool {
    // Corner rounding shared by a pane's border and its title bar.
    let corner = config.multiplexer.corner_radius;
    let accent = theme::color(theme.accent);
    let height = if title {
        25.0_f32.min(rect.height())
    } else {
        0.0
    };
    let title_rect = Rect::from_min_size(rect.min, vec2(rect.width(), height));
    if title {
        // The title bar only rounds off the top of the pane, unless the pane is
        // so short that the bar is all there is of it.
        let bottom = if title_rect.height() < rect.height() {
            0
        } else {
            corner
        };
        ui.painter().rect_filled(
            title_rect,
            CornerRadius {
                nw: corner,
                ne: corner,
                sw: bottom,
                se: bottom,
            },
            theme::color(if active {
                theme.chrome_active_bg
            } else {
                theme.chrome_bg
            }),
        );
        ui.painter()
            .with_clip_rect(title_rect.shrink(3.0).intersect(ui.clip_rect()))
            .text(
                title_rect.min + vec2(7.0, 4.0),
                egui::Align2::LEFT_TOP,
                pane_title(id, pane),
                egui::FontId::proportional(13.0),
                if active {
                    accent
                } else {
                    theme::color(theme.chrome_fg)
                },
            );
    }
    // Click-only leaves dragging to the floating window's existing move handler.
    let header = ui.interact(
        title_rect,
        ui.id().with(("title", id)),
        egui::Sense::click(),
    );
    let mut focused =
        header.clicked() || (header.contains_pointer() && ui.input(|i| i.pointer.any_pressed()));
    let content = Rect::from_min_max(egui::pos2(rect.left(), title_rect.bottom()), rect.max);
    // The pane rectangle is already allocated; a layout scope would grow its parent.
    let mut content_ui = ui.new_child(egui::UiBuilder::new().id_salt(id).max_rect(content));
    content_ui.set_clip_rect(content.intersect(ui.clip_rect()));
    match pane.show(&mut content_ui, content, config, theme, active) {
        Ok(clicked) => focused |= clicked,
        Err(e) => pane.error = Some(e.to_string()),
    }
    // Layer-aware hit testing prevents a tile behind a floating pane from
    // consuming the drop. Some backends omit the pointer during native drags;
    // in that case the active, visible pane receives it.
    let drop_target =
        ui.rect_contains_pointer(rect) || (active && ui.input(|i| i.pointer.hover_pos().is_none()));
    let hovering_files = drop_target && ui.input(|i| !i.raw.hovered_files.is_empty());
    if drop_target {
        let files = ui.input_mut(|i| std::mem::take(&mut i.raw.dropped_files));
        match input::dropped_file_paths(&files) {
            Ok(Some(text)) => match pane.paste(&text) {
                Ok(()) => focused = true,
                Err(e) => pane.error = Some(e.to_string()),
            },
            Ok(None) => {}
            Err(e) => pane.error = Some(e.to_string()),
        }
    }
    ui.painter().rect_stroke(
        rect,
        corner,
        Stroke::new(
            if hovering_files {
                2.0
            } else {
                theme::BORDER_WIDTH
            },
            if active || hovering_files {
                accent
            } else {
                theme::color(theme.border)
            },
        ),
        egui::StrokeKind::Inside,
    );
    focused
}

/// Where a floating pane opens, from its place in the tab's float list rather than
/// its pane id: the first one is centred and every later one steps down and right
/// from it, so the same slot always lands in the same spot. The cascade wraps
/// every six panes, with each new stack shifted slightly to the right.
fn float_placement(
    workspace: Rect,
    index: usize,
    config: &config::Multiplexer,
) -> (egui::Pos2, egui::Vec2) {
    // The fractions are of the workspace, so on a large display they hand a scratch
    // terminal far more room than it needs; the maximums keep it in hand.
    let size = (workspace.size() * vec2(config.floating_width, config.floating_height))
        .min(vec2(config.floating_max_width, config.floating_max_height))
        .max(vec2(160.0, 100.0))
        .min(workspace.size());
    (workspace.center() - size / 2.0 + float_offset(index), size)
}

/// The widget's place: its configured size in its corner, just clear of the edges.
fn widget_rect(workspace: Rect, config: &config::Multiplexer) -> Rect {
    use config::Corner;
    let inner = workspace.shrink(12.0_f32.min(workspace.size().min_elem() / 4.0));
    let size = vec2(config.widget_width, config.widget_height).min(inner.size());
    let align = match config.widget_corner {
        Corner::TopLeft => egui::Align2::LEFT_TOP,
        Corner::TopRight => egui::Align2::RIGHT_TOP,
        Corner::BottomLeft => egui::Align2::LEFT_BOTTOM,
        Corner::BottomRight => egui::Align2::RIGHT_BOTTOM,
    };
    align.align_size_within_rect(size, inner)
}

fn float_offset(index: usize) -> egui::Vec2 {
    let step = (index % 6) as f32 * 28.0;
    let stack = (index / 6) as f32 * 12.0;
    vec2(step + stack, step)
}

fn float_id(tab: u64, pane: PaneId) -> egui::Id {
    egui::Id::new(("float", tab, pane))
}

#[derive(Clone, Copy, Default)]
struct FloatPlacement {
    configured_size: Option<egui::Vec2>,
    manual: bool,
    /// Where the user had placed it in the window it was taken from.
    taken: Option<Rect>,
}

/// Opt out of automatic placement independently of the input that moved the pane.
/// Future movement commands should call this before changing its geometry.
fn mark_float_manual(ctx: &egui::Context, window_id: egui::Id) {
    ctx.data_mut(|data| {
        data.get_temp_mut_or_default::<FloatPlacement>(window_id.with("placement"))
            .manual = true;
    });
}

fn remember_float_interaction(ctx: &egui::Context, window_id: egui::Id, response: &egui::Response) {
    let placement = ctx.data_mut(|data| {
        data.get_temp::<FloatPlacement>(window_id.with("placement"))
            .unwrap_or_default()
    });
    // Edge resizing has its own response, so the area's dragged flag only covers
    // movement. Compare sizes during a drag to also preserve a manual resize.
    let resized = placement.configured_size.is_some_and(|size| {
        (response.rect.size() - size).abs().max_elem() > 1.0
            && ctx.input(|i| i.pointer.any_down() && i.pointer.is_decidedly_dragging())
    });
    // egui can report a drag as soon as the pointer is pressed, before it moves.
    let moved = response.dragged()
        && response
            .total_drag_delta()
            .is_some_and(|delta| delta != egui::Vec2::ZERO);
    if moved || resized {
        mark_float_manual(ctx, window_id);
    }
}

/// Follow configured geometry until the pane is explicitly moved or resized.
fn position_float<'a>(
    ctx: &egui::Context,
    window: egui::Window<'a>,
    window_id: egui::Id,
    index: usize,
    workspace: Rect,
    config: &config::Multiplexer,
) -> egui::Window<'a> {
    let (pos, size) = float_placement(workspace, index, config);
    let (manual, size_changed, taken) = ctx.data_mut(|data| {
        let placement = data.get_temp_mut_or_default::<FloatPlacement>(window_id.with("placement"));
        let size_changed = placement.configured_size != Some(size);
        placement.configured_size = Some(size);
        (placement.manual, size_changed, placement.taken)
    });
    let initial = taken.unwrap_or(Rect::from_min_size(pos, size));
    let mut window = window
        .default_pos(initial.min)
        .default_size(initial.size())
        .min_size(vec2(160.0, 100.0).min(workspace.size()));
    if !manual {
        window = window.current_pos(pos);
        if size_changed {
            // default_size alone does not update egui's remembered size. Clamp
            // for this frame, then restore normal resize limits on the next one.
            window = window.fixed_size(size).resizable(true);
        }
    }
    window
}

fn pane_title(id: PaneId, pane: &Pane) -> String {
    let title = pane.terminal.title().unwrap_or("");
    format!(
        "{id}  {}{}",
        if title.is_empty() { "shell" } else { title },
        if pane.dead { " [exited]" } else { "" }
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pump_plugins(app: &mut App, ctx: &egui::Context, done: impl Fn(&App) -> bool) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
        loop {
            for pane in app.panes.values_mut() {
                pane.drain(ctx);
            }
            app.poll_plugins(ctx);
            assert!(app.error.is_none(), "plugin error: {:?}", app.error);
            if done(app) {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "plugin timed out");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    #[test]
    fn pane_navigation_reaches_plugin_panels() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        let path = std::env::temp_dir().join(format!("slerm-panels-{}.js", std::process::id()));
        std::fs::write(&path, r#"
            __slerm.activate({
                async activate(api) {
                    for (const placement of ["left", "right", "floating"]) {
                        await api.setPanel({panel:{id:placement, title:placement, placement, elements:[]}});
                    }
                    await api.registerCommand({command:{id:'ready', title:'Ready'}});
                }
            }, 1);
        "#).unwrap();
        let (host, errors) = Host::start(
            &[config::Plugin {
                id: "test".into(),
                path: path.clone(),
            }],
            std::path::Path::new("."),
            &Default::default(),
            &ctx,
        );
        std::fs::remove_file(path).unwrap();
        assert!(errors.is_empty(), "{errors:?}");
        app.plugins = host;
        pump_plugins(&mut app, &ctx, |app| {
            app.plugins.runtimes[0].commands.contains_key("ready")
        });
        let second = app.spawn(&ctx).unwrap();
        app.tabs[0]
            .root
            .as_mut()
            .unwrap()
            .split(1, second, Axis::Horizontal);
        let rect = |x: f32, width: f32| Rect::from_min_size(egui::pos2(x, 0.0), vec2(width, 100.0));
        app.panes.get_mut(&1).unwrap().last_rect = rect(100.0, 100.0);
        app.panes.get_mut(&second).unwrap().last_rect = rect(200.0, 100.0);
        let panels = &mut app.plugins.runtimes[0].panels;
        panels.get_mut("left").unwrap().rect = Some(rect(0.0, 100.0));
        panels.get_mut("right").unwrap().rect = Some(rect(300.0, 100.0));
        panels.get_mut("floating").unwrap().rect = Some(rect(150.0, 100.0));
        let requested = |app: &App| {
            let mut ids: Vec<_> = app.plugins.runtimes[0]
                .panels
                .iter()
                .filter(|(_, panel)| panel.focus_request.is_some())
                .map(|(id, _)| id.clone())
                .collect();
            ids.sort();
            ids
        };
        // Stand in for a frame: the requested panel takes focus, the others lose it.
        let settle = |app: &mut App| {
            for panel in app.plugins.runtimes[0].panels.values_mut() {
                panel.focused = panel.focus_request.take().map(|_| "list".into());
            }
        };

        // Panes come first; the floating panel has no direction.
        app.tabs[0].active = second;
        app.action(Action::FocusLeft, &ctx).unwrap();
        assert_eq!(app.tabs[0].active, 1);
        assert!(requested(&app).is_empty());
        app.action(Action::FocusLeft, &ctx).unwrap();
        assert_eq!(requested(&app), ["left"]);
        settle(&mut app);
        app.action(Action::FocusLeft, &ctx).unwrap();
        assert!(requested(&app).is_empty(), "no wrapping");
        app.action(Action::FocusRight, &ctx).unwrap();
        assert!(requested(&app).is_empty());
        assert_eq!(app.tabs[0].active, 1);
        settle(&mut app);
        app.tabs[0].active = second;
        app.action(Action::FocusRight, &ctx).unwrap();
        assert_eq!(requested(&app), ["right"]);
        settle(&mut app);

        // Cycling visits the panes, then every panel, sorted by ID.
        app.action(Action::NextPane, &ctx).unwrap();
        assert!(requested(&app).is_empty());
        assert_eq!(app.tabs[0].active, 1);
        settle(&mut app);
        app.action(Action::PreviousPane, &ctx).unwrap();
        assert_eq!(requested(&app), ["right"]);
        settle(&mut app);
        app.action(Action::PreviousPane, &ctx).unwrap();
        assert_eq!(requested(&app), ["left"]);
        settle(&mut app);
        app.action(Action::PreviousPane, &ctx).unwrap();
        assert_eq!(requested(&app), ["floating"]);
        settle(&mut app);
        app.action(Action::PreviousPane, &ctx).unwrap();
        assert!(requested(&app).is_empty());
        assert_eq!(app.tabs[0].active, second);

        // Visible floating panes keep navigation to themselves.
        app.action(Action::NewFloating, &ctx).unwrap();
        app.action(Action::NextPane, &ctx).unwrap();
        assert!(requested(&app).is_empty());
    }

    #[test]
    fn embedded_plugin_controls_panes_and_native_ui() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        let path = std::env::temp_dir().join(format!("slerm-plugin-{}.js", std::process::id()));
        std::fs::write(&path, r#"
            __slerm.activate({
                async activate(api) {
                    let rejected = false;
                    try { await api.focusPane({pane:999}); } catch (_) { rejected = true; }
                    if (!rejected) throw Error('missing validation');
                    await api.execute({action:'new_floating'});
                    const state = await api.getState();
                    if (state.tabs[0].panes.length !== 2) throw Error('wrong state');
                    await api.writeTerminal({pane:state.tabs[0].activePane, text:'echo SDK_INPUT\r'});
                    if (typeof await api.readTerminal({pane:1}) !== 'string') throw Error('wrong terminal result');
                    await api.setPanel({panel:{id:'test', title:'Tools', elements:[
                        {type:'button', id:'done', label:'Done'},
                        {type:'input', id:'name', label:'Name', value:'Slerm'}
                    ]}});
                    await api.registerCommand({command:{id:'ready',title:'Ready'}});
                },
                async onEvent(event, api) {
                    if (event.event === 'command') await api.execute({action:'new_tab'});
                    if (event.event === 'ui') {
                        await api.removePanel({panel:event.data.panel});
                        await api.registerCommand({command:{id:'passed',title:'Passed'}});
                    }
                }
            }, 1);
        "#).unwrap();
        let (host, errors) = Host::start(
            &[config::Plugin {
                id: "test".into(),
                path: path.clone(),
            }],
            std::path::Path::new("."),
            &Default::default(),
            &ctx,
        );
        std::fs::remove_file(path).unwrap();
        assert!(errors.is_empty(), "{errors:?}");
        app.plugins = host;
        pump_plugins(&mut app, &ctx, |app| {
            app.plugins.runtimes[0].commands.contains_key("ready")
        });
        assert_eq!(app.tabs[0].floats.len(), 1);
        assert_eq!(app.plugins.runtimes[0].panels.len(), 1);
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            assert!(app.plugins.show_panels(ctx).is_empty());
        });
        app.plugins.invoke(0, "ready").unwrap();
        pump_plugins(&mut app, &ctx, |app| app.tabs.len() == 2);
        app.plugins.runtimes[0]
            .send(Event::Ui {
                data: crate::plugin_api::UIEvent::Click {
                    panel: "test".into(),
                    control: "done".into(),
                },
            })
            .unwrap();
        pump_plugins(&mut app, &ctx, |app| {
            app.plugins.runtimes[0].commands.contains_key("passed")
        });
        assert!(app.plugins.runtimes[0].panels.is_empty());
    }

    #[test]
    fn plugins_use_timers_and_slow_calls_without_blocking_events() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        let path = std::env::temp_dir().join(format!("slerm-async-{}.js", std::process::id()));
        std::fs::write(&path, r#"
            const command = (api, id, title) => api.registerCommand({command:{id, title: String(title)}});
            __slerm.activate({
                async activate(api) {
                    let ticks = 0;
                    const interval = setInterval(async () => {
                        if (++ticks === 3) { clearInterval(interval); await command(api, 'ticked', ticks); }
                    }, 10);
                    setTimeout((a, b) => command(api, 'timeout', a + b), 20, 'x', 'y');
                    clearTimeout(setTimeout(() => command(api, 'cleared', ''), 0));
                    __slerm.system.run({program:'/bin/sh', args:['-c', 'sleep 1; echo slow'], cwd:'/'})
                        .then(out => command(api, 'slow', out.stdout.trim()));
                    const home = await __slerm.system.env({name:'HOME'});
                    const rejected = await __slerm.system.fetch({url:'file:///etc/hosts'}).then(() => false, () => true);
                    await command(api, 'ready', rejected && typeof home === 'string');
                },
                async onEvent(event, api) {
                    if (event.event === 'command' && event.command === 'ready') await command(api, 'fast', 'fast');
                }
            }, 1);
        "#).unwrap();
        let (host, errors) = Host::start(
            &[config::Plugin {
                id: "test".into(),
                path: path.clone(),
            }],
            std::path::Path::new("."),
            &Default::default(),
            &ctx,
        );
        std::fs::remove_file(path).unwrap();
        assert!(errors.is_empty(), "{errors:?}");
        app.plugins = host;
        let title = |app: &App, id: &str| {
            app.plugins.runtimes[0]
                .commands
                .get(id)
                .map(|command| command.title.clone())
        };
        pump_plugins(&mut app, &ctx, |app| title(app, "ready").is_some());
        assert_eq!(title(&app, "ready").as_deref(), Some("true"));
        // A key binding runs the command while the process is still sleeping.
        app.plugins.invoke_named("test", "ready").unwrap();
        assert!(app.plugins.invoke_named("test", "missing").is_err());
        assert!(app.plugins.invoke_named("other", "ready").is_err());
        pump_plugins(&mut app, &ctx, |app| title(app, "fast").is_some());
        assert!(title(&app, "slow").is_none());
        pump_plugins(&mut app, &ctx, |app| {
            ["slow", "ticked", "timeout"]
                .iter()
                .all(|id| title(app, id).is_some())
        });
        assert_eq!(title(&app, "slow").as_deref(), Some("slow"));
        assert_eq!(title(&app, "ticked").as_deref(), Some("3"));
        assert_eq!(title(&app, "timeout").as_deref(), Some("xy"));
        assert!(title(&app, "cleared").is_none());
    }

    #[test]
    #[ignore = "build the example first: npm run example --prefix sdk"]
    fn bundled_typescript_example_runs_in_boa() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        let (host, errors) = Host::start(
            &[config::Plugin {
                id: "panes".into(),
                path: "sdk/dist/panes.js".into(),
            }],
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")),
            &Default::default(),
            &ctx,
        );
        assert!(errors.is_empty(), "{errors:?}");
        app.plugins = host;
        pump_plugins(&mut app, &ctx, |app| {
            app.plugins.runtimes[0]
                .commands
                .contains_key("toggle-panes")
        });
        app.plugins.invoke_named("panes", "toggle-panes").unwrap();
        pump_plugins(&mut app, &ctx, |app| {
            app.plugins.runtimes[0].panels.contains_key("panes")
        });
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            assert!(app.plugins.show_panels(ctx).is_empty());
        });
        for data in [
            crate::plugin_api::UIEvent::Change {
                panel: "panes".into(),
                control: "action".into(),
                value: "new_floating".into(),
            },
            crate::plugin_api::UIEvent::Click {
                panel: "panes".into(),
                control: "run".into(),
            },
        ] {
            app.plugins.runtimes[0].send(Event::Ui { data }).unwrap();
        }
        pump_plugins(&mut app, &ctx, |app| app.tabs[0].floats.len() == 1);

        // The file tree reads the real filesystem through Boa and renders natively.
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        let pane = Pane::new(
            &app.config,
            &app.theme,
            &ctx,
            Some(std::path::Path::new(env!("CARGO_MANIFEST_DIR"))),
        )
        .unwrap();
        app.panes.insert(1, pane);
        let (host, errors) = Host::start(
            &[config::Plugin {
                id: "files".into(),
                path: "sdk/dist/filetree.js".into(),
            }],
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")),
            &Default::default(),
            &ctx,
        );
        assert!(errors.is_empty(), "{errors:?}");
        app.plugins = host;
        let root = env!("CARGO_MANIFEST_DIR");
        let has_node = |app: &App, id: &str| {
            app.plugins.runtimes[0]
                .panels
                .get("files")
                .is_some_and(|panel| {
                    let mut found = false;
                    crate::plugin_ui::visit_trees(&panel.elements, &mut |_, nodes| {
                        let mut stack: Vec<_> = nodes.iter().collect();
                        while let Some(node) = stack.pop() {
                            found |= node.id == id;
                            stack.extend(node.children.iter().flatten());
                        }
                    });
                    found
                })
        };
        let src = format!("{root}/src");
        pump_plugins(&mut app, &ctx, |app| {
            app.plugins.runtimes[0]
                .commands
                .contains_key("toggle-files")
        });
        app.plugins.invoke_named("files", "toggle-files").unwrap();
        pump_plugins(&mut app, &ctx, |app| has_node(app, &src));
        // The toggle also focuses the tree.
        pump_plugins(&mut app, &ctx, |app| {
            app.plugins.runtimes[0].panels["files"].focus_request == Some(Some("tree".into()))
        });
        app.plugins.runtimes[0]
            .send(Event::Ui {
                data: crate::plugin_api::UIEvent::Toggle {
                    panel: "files".into(),
                    control: "tree".into(),
                    item: src.clone(),
                    expanded: true,
                },
            })
            .unwrap();
        pump_plugins(&mut app, &ctx, |app| {
            has_node(app, &format!("{src}/plugin_ui.rs"))
        });
        assert!(app.error.is_none(), "{:?}", app.error);
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            assert!(app.plugins.show_panels(ctx).is_empty());
        });
    }

    fn test_app(ctx: &egui::Context) -> App {
        let config = Config {
            shell: vec!["/bin/sh".into()],
            ..Default::default()
        };
        let theme = config.theme().unwrap();
        let pane = Pane::new(&config, &theme, ctx, None).unwrap();
        App {
            config,
            theme,
            config_path: PathBuf::new(),
            panes: BTreeMap::from([(1, pane)]),
            tabs: vec![Tab::new(1, 1)],
            widget: None,
            current: 0,
            next_id: 2,
            error: None,
            suppressed: HashSet::new(),
            plugins: Host::default(),
            server: None,
            picker: None,
        }
    }

    #[test]
    fn clipboard_preserves_unicode_graphemes_and_soft_wraps() {
        use libghostty_vt::{
            selection::Selection,
            terminal::{Point, PointCoordinate},
        };
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        for (cols, text, last_row) in [
            (
                80,
                "✓ ✔ ☑ \u{f00c} \u{f42e} \u{f012c} café e\u{301} 界 👩\u{200d}💻",
                0,
            ),
            (10, "one ✓ two 界 three", 1),
            (80, "first ✓\r\nsecond 界", 1),
        ] {
            let pane = app.panes.get_mut(&1).unwrap();
            assert!(pane.copy().unwrap().is_none());
            pane.terminal.resize(cols, 4, 8, 16).unwrap();
            pane.terminal.vt_write(b"\x1b[2J\x1b[H");
            // Split inside UTF-8 characters just as PTY reads can do.
            for bytes in text.as_bytes().chunks(2) {
                pane.terminal.vt_write(bytes);
            }
            let a = pane
                .terminal
                .grid_ref(Point::Viewport(PointCoordinate { x: 0, y: 0 }))
                .unwrap();
            let b = pane
                .terminal
                .grid_ref(Point::Viewport(PointCoordinate {
                    x: cols - 1,
                    y: last_row,
                }))
                .unwrap();
            pane.terminal
                .set_selection(Some(&Selection::new(a, b, false)))
                .unwrap();
            let output = ctx.run(egui::RawInput::default(), |ctx| {
                app.action(Action::Copy, ctx).unwrap()
            });
            let copies: Vec<_> = output
                .platform_output
                .commands
                .into_iter()
                .filter_map(|command| {
                    if let egui::OutputCommand::CopyText(text) = command {
                        Some(text)
                    } else {
                        None
                    }
                })
                .collect();
            assert_eq!(copies, vec![text.replace("\r\n", "\n")]);
            app.panes
                .get_mut(&1)
                .unwrap()
                .terminal
                .set_selection(None)
                .unwrap();
        }
    }

    #[test]
    fn selection_starts_at_mouse_down_before_drag_threshold() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        app.panes.get_mut(&1).unwrap().terminal.vt_write(b"abcdef");
        let rect = Rect::from_min_size(egui::pos2(0.0, 0.0), vec2(400.0, 200.0));
        let mut cell = vec2(8.0, 16.0);
        let mut run = |events| {
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(rect),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        cell = crate::render::cell_size(
                            ui.painter(),
                            &egui::FontId::monospace(app.config.font_size),
                        );
                        app.panes
                            .get_mut(&1)
                            .unwrap()
                            .show(ui, rect, &app.config, &app.theme, true)
                            .unwrap();
                    });
                },
            );
            cell
        };
        let cell = run(vec![]);
        let start = rect.min + vec2(6.0 + cell.x * 0.5, 6.0 + cell.y * 0.5);
        let end = start + vec2(cell.x * 3.0, 0.0);
        run(vec![
            egui::Event::PointerMoved(start),
            egui::Event::PointerButton {
                pos: start,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
        ]);
        run(vec![egui::Event::PointerMoved(end)]);
        run(vec![egui::Event::PointerButton {
            pos: end,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        }]);
        assert_eq!(app.panes[&1].copy().unwrap().as_deref(), Some("abcd"));
    }

    #[test]
    fn file_drops_target_the_visible_pane_once() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        let second = Pane::new(&app.config, &app.theme, &ctx, None).unwrap();
        app.panes.insert(2, second);
        let screen = Rect::from_min_size(egui::Pos2::ZERO, vec2(600.0, 400.0));
        let mut float = Rect::NOTHING;
        let mut run = |events, dropped_files| {
            let mut focused = Vec::new();
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    dropped_files,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        if show_pane(
                            ui,
                            1,
                            app.panes.get_mut(&1).unwrap(),
                            screen,
                            &app.config,
                            &app.theme,
                            Chrome {
                                active: true,
                                title: true,
                            },
                        ) {
                            focused.push(1);
                        }
                    });
                    egui::Area::new(egui::Id::new("drop test float"))
                        .fixed_pos(egui::pos2(100.0, 80.0))
                        .order(egui::Order::Foreground)
                        .show(ctx, |ui| {
                            float = ui.allocate_space(vec2(250.0, 200.0)).1;
                            if show_pane(
                                ui,
                                2,
                                app.panes.get_mut(&2).unwrap(),
                                float,
                                &app.config,
                                &app.theme,
                                Chrome {
                                    active: false,
                                    title: true,
                                },
                            ) {
                                focused.push(2);
                            }
                        });
                },
            );
            (focused, float)
        };
        for _ in 0..3 {
            run(vec![], vec![]);
        }
        let (_, float) = run(vec![], vec![]);
        for (pointer, expected) in [
            (egui::Event::PointerMoved(float.center()), 2),
            (egui::Event::PointerMoved(egui::pos2(20.0, 50.0)), 1),
            (egui::Event::PointerGone, 1),
        ] {
            let (focused, _) = run(
                vec![pointer],
                vec![egui::DroppedFile {
                    path: Some("/tmp/a ✓ file".into()),
                    ..Default::default()
                }],
            );
            assert_eq!(focused, vec![expected]);
            assert!(run(vec![], vec![]).0.is_empty(), "drop must not repeat");
        }
        assert!(app.panes.values().all(|pane| pane.error.is_none()));
    }

    #[test]
    fn floating_pane_size_stays_constant_across_frames() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        let mut sizes = vec![];
        for frame in 0..20 {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(1000.0, 800.0))),
                time: Some(frame as f64 / 60.0),
                ..Default::default()
            };
            let _ = ctx.run(input, |ctx| {
                let window = egui::Window::new("float")
                    .title_bar(false)
                    .default_size(vec2(400.0, 240.0))
                    .frame(egui::Frame::NONE)
                    .show(ctx, |ui| {
                        let rect = ui.available_rect_before_wrap();
                        ui.allocate_rect(rect, egui::Sense::hover());
                        show_pane(
                            ui,
                            1,
                            app.panes.get_mut(&1).unwrap(),
                            rect,
                            &app.config,
                            &app.theme,
                            Chrome {
                                active: true,
                                title: true,
                            },
                        );
                    })
                    .unwrap();
                if frame >= 2 {
                    sizes.push(window.response.rect.size());
                }
            });
        }
        assert!(
            sizes.iter().all(|size| *size == sizes[0]),
            "floating pane grew: {sizes:?}"
        );
    }

    #[test]
    fn removing_floats_repositions_survivors_in_cycle_order() {
        let ctx = egui::Context::default();
        let config = config::Multiplexer::default();
        let workspace = Rect::from_min_size(egui::Pos2::ZERO, vec2(1600.0, 1200.0));
        let mut tab = Tab::new(1, 1);
        tab.floats = vec![2, 3, 4, 5];
        tab.floats_visible = true;
        let render = |tab: &Tab, moved: Option<PaneId>, workspace: Rect| {
            let mut positions = BTreeMap::new();
            // Allow egui's initial sizing pass to settle.
            for _ in 0..3 {
                let _ = ctx.run(
                    egui::RawInput {
                        screen_rect: Some(workspace),
                        ..Default::default()
                    },
                    |ctx| {
                        for (index, &id) in tab.floats.iter().enumerate() {
                            let window_id = egui::Id::new(("float", tab.id, id));
                            let mut window = egui::Window::new(id.to_string())
                                .id(window_id)
                                .title_bar(false)
                                .frame(egui::Frame::NONE);
                            if moved == Some(id) {
                                mark_float_manual(ctx, window_id);
                                window = window.current_pos(egui::pos2(100.0, 100.0));
                            }
                            let response =
                                position_float(ctx, window, window_id, index, workspace, &config)
                                    .show(ctx, |ui| {
                                        ui.allocate_rect(
                                            ui.available_rect_before_wrap(),
                                            egui::Sense::hover(),
                                        );
                                    })
                                    .unwrap();
                            remember_float_interaction(ctx, window_id, &response.response);
                            positions.insert(id, response.response.rect.min);
                        }
                    },
                );
            }
            positions
        };
        render(&tab, Some(2), workspace);
        render(&tab, Some(5), workspace);
        assert_eq!(render(&tab, None, workspace)[&2], egui::pos2(100.0, 100.0));
        // Workspace changes preserve manual panes while recentering the rest.
        let resized = Rect::from_min_size(egui::Pos2::ZERO, vec2(1800.0, 1400.0));
        let positions = render(&tab, None, resized);
        for (index, &id) in tab.floats.iter().enumerate() {
            let expected = if id == 2 || id == 5 {
                egui::pos2(100.0, 100.0)
            } else {
                float_placement(resized, index, &config).0
            };
            assert_eq!(positions[&id], expected);
        }
        render(&tab, None, workspace);
        render(&tab, Some(2), workspace);
        // Remove the middle pane, then the first, then append a new float.
        for (removed, added) in [(3, None), (2, None), (4, Some(6))] {
            tab.detach(removed);
            if let Some(id) = added {
                tab.floats.push(id);
            }
            let positions = render(&tab, None, workspace);
            tab.active = tab.floats[0];
            for index in 0..tab.floats.len() {
                let expected = if tab.active == 2 || tab.active == 5 {
                    egui::pos2(100.0, 100.0)
                } else {
                    float_placement(workspace, index, &config).0
                };
                assert_eq!(positions[&tab.active], expected);
                tab.cycle(false);
            }
            assert_eq!(tab.active, tab.floats[0]);
        }
    }

    fn render_float(
        ctx: &egui::Context,
        workspace: Rect,
        config: &config::Multiplexer,
        events: Vec<egui::Event>,
    ) -> Rect {
        let window_id = egui::Id::new("test float");
        let mut rect = Rect::NOTHING;
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(workspace),
                events,
                ..Default::default()
            },
            |ctx| {
                let window = egui::Window::new("float")
                    .id(window_id)
                    .title_bar(false)
                    .constrain_to(workspace)
                    .min_size(vec2(160.0, 100.0))
                    .frame(egui::Frame::NONE);
                let response = position_float(ctx, window, window_id, 0, workspace, config)
                    .show(ctx, |ui| {
                        let rect = ui.available_rect_before_wrap();
                        ui.allocate_rect(rect, egui::Sense::hover());
                        let header = Rect::from_min_size(rect.min, vec2(rect.width(), 24.0));
                        ui.interact(header, ui.id().with("header"), egui::Sense::click());
                        let content = Rect::from_min_max(header.left_bottom(), rect.max);
                        ui.interact(
                            content,
                            ui.id().with("content"),
                            egui::Sense::click_and_drag(),
                        );
                    })
                    .unwrap();
                remember_float_interaction(ctx, window_id, &response.response);
                rect = response.response.rect;
            },
        );
        rect
    }

    #[test]
    fn automatic_floats_follow_workspace_and_config_changes() {
        let ctx = egui::Context::default();
        let mut config = config::Multiplexer::default();
        for (width, height, fraction, maximum) in [
            (1000.0, 800.0, 0.65, 960.0),
            (800.0, 600.0, 0.65, 960.0),
            (1800.0, 1400.0, 0.65, 960.0),
            (1800.0, 1400.0, 0.4, 960.0),
            (1800.0, 1400.0, 0.4, 500.0),
            (200.0, 150.0, 0.4, 500.0),
            (100.0, 80.0, 0.4, 500.0),
            (1000.0, 800.0, 0.65, 960.0),
        ] {
            config.floating_width = fraction;
            config.floating_height = fraction;
            config.floating_max_width = maximum;
            config.floating_max_height = maximum;
            let workspace = Rect::from_min_size(egui::pos2(0.0, 30.0), vec2(width, height));
            let (pos, size) = float_placement(workspace, 0, &config);
            for _ in 0..3 {
                render_float(&ctx, workspace, &config, vec![]);
            }
            let rect = render_float(&ctx, workspace, &config, vec![]);
            assert!((rect.min - pos).abs().max_elem() < 0.1, "{rect:?}");
            assert!((rect.size() - size).abs().max_elem() < 0.1, "{rect:?}");
        }
    }

    #[test]
    fn manual_float_geometry_survives_workspace_config_and_visibility_changes() {
        for gesture in ["move", "resize", "select", "click"] {
            let ctx = egui::Context::default();
            let window_id = egui::Id::new("test float");
            let mut config = config::Multiplexer::default();
            let workspace = Rect::from_min_size(egui::Pos2::ZERO, vec2(1000.0, 800.0));
            for _ in 0..3 {
                render_float(&ctx, workspace, &config, vec![]);
            }
            let before = render_float(&ctx, workspace, &config, vec![]);
            let start = match gesture {
                "resize" => before.right_bottom() + vec2(2.0, 2.0),
                "select" => before.center(),
                _ => before.center_top() + vec2(0.0, 12.0),
            };
            let end = if gesture == "click" {
                start
            } else {
                start + vec2(50.0, 40.0)
            };
            let button = |pos, pressed| egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::default(),
            };
            render_float(
                &ctx,
                workspace,
                &config,
                vec![egui::Event::PointerMoved(start)],
            );
            render_float(&ctx, workspace, &config, vec![button(start, true)]);
            if gesture != "click" {
                render_float(
                    &ctx,
                    workspace,
                    &config,
                    vec![egui::Event::PointerMoved(end)],
                );
            }
            render_float(&ctx, workspace, &config, vec![button(end, false)]);
            let after = render_float(&ctx, workspace, &config, vec![]);
            let manual = matches!(gesture, "move" | "resize");
            assert_eq!(
                ctx.data_mut(|data| data
                    .get_temp::<FloatPlacement>(window_id.with("placement"))
                    .unwrap()
                    .manual),
                manual,
                "{gesture}"
            );
            match gesture {
                "move" => {
                    assert_eq!(after.min, before.min + vec2(50.0, 40.0));
                    assert_eq!(after.size(), before.size());
                }
                "resize" => assert_ne!(after.size(), before.size()),
                _ => assert_eq!(after, before),
            }
            // Hidden and zoomed floats both skip rendering their window.
            let _ = ctx.run(egui::RawInput::default(), |_| {});
            config.floating_width = 0.4;
            config.floating_height = 0.4;
            let workspace = Rect::from_min_size(egui::Pos2::ZERO, vec2(1200.0, 1000.0));
            for _ in 0..3 {
                render_float(&ctx, workspace, &config, vec![]);
            }
            let restored = render_float(&ctx, workspace, &config, vec![]);
            let (pos, size) = float_placement(workspace, 0, &config);
            assert_eq!(
                restored,
                if manual {
                    after
                } else {
                    Rect::from_min_size(pos, size)
                },
                "{gesture}"
            );
        }
    }

    #[test]
    fn floats_open_centered_then_cascade_and_stay_within_the_maximums() {
        let config = config::Multiplexer::default();
        let workspace = Rect::from_min_size(egui::pos2(0.0, 30.0), vec2(3000.0, 1800.0));
        let (first, size) = float_placement(workspace, 0, &config);
        assert_eq!(
            size,
            vec2(config.floating_max_width, config.floating_max_height),
            "a large workspace must not hand out a proportionally large float"
        );
        assert_eq!(
            first + size / 2.0,
            workspace.center(),
            "the first is centered"
        );

        let (second, _) = float_placement(workspace, 1, &config);
        assert!(
            second.x > first.x && second.y > first.y,
            "later floats step off it"
        );
        // Each group of six restarts the cascade slightly to the right.
        assert_eq!(
            float_placement(workspace, 6, &config).0,
            first + vec2(12.0, 0.0)
        );
        assert_eq!(
            float_placement(workspace, 7, &config).0,
            second + vec2(12.0, 0.0)
        );
        assert_eq!(
            float_placement(workspace, 12, &config).0,
            first + vec2(24.0, 0.0)
        );

        // A small workspace keeps the fractions instead of the maximums.
        let small = Rect::from_min_size(egui::Pos2::ZERO, vec2(800.0, 600.0));
        let (pos, size) = float_placement(small, 0, &config);
        assert_eq!(
            size,
            small.size() * vec2(config.floating_width, config.floating_height)
        );
        assert_eq!(pos + size / 2.0, small.center());
    }

    #[test]
    fn toggle_creates_first_float_then_reuses_it_and_close_removes_focus() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        app.action(Action::ToggleFloats, &ctx).unwrap();
        assert_eq!(app.tabs[0].floats, vec![2]);
        assert_eq!(app.tabs[0].active, 2);
        assert!(app.tabs[0].floats_visible);
        app.action(Action::ToggleFloats, &ctx).unwrap();
        assert!(!app.tabs[0].floats_visible);
        assert_eq!(app.tabs[0].active, 1);
        app.action(Action::ToggleFloats, &ctx).unwrap();
        assert_eq!(app.panes.len(), 2);
        assert_eq!(app.tabs[0].active, 2);
        app.action(Action::ClosePane, &ctx).unwrap();
        assert_eq!(app.tabs[0].active, 1);
        assert!(!app.panes.contains_key(&2));
        app.action(Action::ToggleFloats, &ctx).unwrap();
        assert_eq!(app.tabs[0].floats, vec![3]);
        assert!(app.tabs[0].floats_visible);
    }

    fn widget(pane: PaneId, focus: WidgetFocus) -> Option<Widget> {
        Some(Widget { pane, focus })
    }

    #[test]
    fn widget_opens_once_and_keeps_focus_apart_from_tabs() {
        use WidgetFocus::*;
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        app.action(Action::ToggleWidget, &ctx).unwrap();
        assert_eq!(app.widget, widget(2, Focused));
        assert_eq!(app.tabs[0].ids(), [1], "the widget is in no tab");
        assert_eq!(app.active_pane(), 2);
        // It stays through new and switched tabs, which take the focus back.
        app.action(Action::NewTab, &ctx).unwrap();
        assert_eq!(app.widget, widget(2, Shown));
        assert_eq!(app.active_pane(), 3);
        app.action(Action::FocusWidget, &ctx).unwrap();
        assert_eq!(app.active_pane(), 2);
        app.action(Action::NextTab, &ctx).unwrap();
        assert_eq!((app.active_pane(), app.current), (1, 0));

        // Hiding keeps the pane; showing it again does not steal the keyboard.
        app.action(Action::ToggleWidget, &ctx).unwrap();
        assert_eq!(app.widget, widget(2, Hidden));
        app.action(Action::ToggleWidget, &ctx).unwrap();
        assert_eq!(app.widget, widget(2, Shown));
        assert_eq!(app.panes.len(), 3);

        // Moving focus, or splitting, returns to the tab rather than the widget.
        for (action, active) in [
            (Action::FocusWidget, 1),
            (Action::FocusLeft, 1),
            (Action::NextPane, 1),
            (Action::SplitRight, 4),
            (Action::NewFloating, 5),
        ] {
            app.focus_widget(2, &ctx);
            app.action(action, &ctx).unwrap();
            assert_eq!(app.active_pane(), active, "{action:?}");
            assert_eq!(app.widget, widget(2, Shown), "{action:?}");
        }
        assert_eq!(app.tabs[0].ids(), [1, 4, 5]);

        // Closing acts on the widget only while it has focus.
        app.action(Action::ClosePane, &ctx).unwrap();
        assert_eq!(app.widget, widget(2, Shown));
        app.focus_widget(2, &ctx);
        app.action(Action::ZoomPane, &ctx).unwrap();
        assert!(!app.tabs[0].zoomed);
        app.action(Action::ClosePane, &ctx).unwrap();
        assert_eq!(app.widget, None);
        assert!(!app.panes.contains_key(&2));
        assert_eq!(app.tabs[0].ids(), [1, 4]);
    }

    #[test]
    fn pinning_moves_panes_between_the_widget_and_the_tab() {
        use WidgetFocus::*;
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        // The only pane leaves a fresh one behind.
        app.action(Action::PinWidget, &ctx).unwrap();
        assert_eq!(app.widget, widget(1, Focused));
        assert_eq!(app.tabs[0].ids(), [2]);
        assert_eq!(app.tabs[0].active, 2);
        // Again docks it.
        app.action(Action::PinWidget, &ctx).unwrap();
        assert_eq!(app.widget, None);
        assert_eq!(app.tabs[0].ids(), [2, 1]);
        assert_eq!(app.active_pane(), 1);

        // Pinning another pane swaps the previous widget into its place, even
        // from a tab with nothing else in it.
        app.action(Action::PinWidget, &ctx).unwrap();
        assert_eq!(app.active_pane(), 1);
        app.action(Action::FocusWidget, &ctx).unwrap();
        app.action(Action::PinWidget, &ctx).unwrap();
        assert_eq!(app.widget, widget(2, Focused));
        assert_eq!(app.tabs[0].ids(), [1]);
        assert_eq!(app.tabs[0].active, 1);

        // Floating panes pin too, and the float command docks the widget.
        app.action(Action::NewFloating, &ctx).unwrap();
        app.action(Action::PinWidget, &ctx).unwrap();
        assert_eq!(app.widget, widget(3, Focused));
        assert!(app.tabs[0].floats.is_empty());
        app.action(Action::ToggleFloating, &ctx).unwrap();
        assert_eq!(app.widget, None);
        assert!(app.tabs[0].ids().contains(&3));

        // At the pane limit nothing can replace an only pane, so it stays.
        app.action(Action::NewTab, &ctx).unwrap();
        app.config.multiplexer.max_panes = app.panes.len();
        let only = app.active_pane();
        assert!(app.action(Action::PinWidget, &ctx).is_err());
        assert_eq!(app.tabs[1].ids(), [only]);
        assert_eq!(app.widget, None);
    }

    #[test]
    fn widget_sits_in_its_corner_and_fits_the_workspace() {
        use config::Corner::*;
        let mut config = config::Multiplexer::default();
        let workspace = Rect::from_min_size(egui::pos2(10.0, 30.0), vec2(1000.0, 800.0));
        let inner = workspace.shrink(12.0);
        for (corner, at) in [
            (TopLeft, egui::Align2::LEFT_TOP),
            (TopRight, egui::Align2::RIGHT_TOP),
            (BottomLeft, egui::Align2::LEFT_BOTTOM),
            (BottomRight, egui::Align2::RIGHT_BOTTOM),
        ] {
            config.widget_corner = corner;
            let rect = widget_rect(workspace, &config);
            assert_eq!(rect.size(), vec2(400.0, 240.0));
            assert_eq!(at.pos_in_rect(&rect), at.pos_in_rect(&inner), "{corner:?}");
            for size in [vec2(200.0, 150.0), vec2(20.0, 4.0), vec2(0.0, 0.0)] {
                let small = Rect::from_min_size(workspace.min, size);
                let rect = widget_rect(small, &config);
                assert!(small.contains_rect(rect) && !rect.is_negative(), "{rect:?}");
            }
        }
    }

    #[test]
    fn widget_is_drawn_above_every_tab_and_takes_clicks_and_typing() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        let screen = Rect::from_min_size(egui::Pos2::ZERO, vec2(1000.0, 800.0));
        let frame = |app: &mut App, events: Vec<egui::Event>| {
            let input = egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            };
            let mut frame = eframe::Frame::_new_kittest();
            let _ = ctx.run(input, |ctx| eframe::App::update(app, ctx, &mut frame));
        };
        let click = |app: &mut App, pos| {
            frame(app, vec![egui::Event::PointerMoved(pos)]);
            for pressed in [true, false] {
                let button = egui::PointerButton::Primary;
                let modifiers = egui::Modifiers::default();
                frame(
                    app,
                    vec![egui::Event::PointerButton {
                        pos,
                        button,
                        pressed,
                        modifiers,
                    }],
                );
            }
        };
        app.action(Action::ToggleWidget, &ctx).unwrap();
        frame(&mut app, vec![]);
        frame(&mut app, vec![]);
        let rect = app.panes[&2].last_rect;
        assert_eq!(rect.size(), vec2(400.0, 240.0));
        let top = |pos| ctx.layer_id_at(pos).unwrap().id;
        let id = egui::Id::new(("widget", 2_u64));

        // A float large enough to reach under the widget, used after it.
        app.config.multiplexer.floating_width = 0.95;
        app.config.multiplexer.floating_height = 0.95;
        for action in [
            Action::NewFloating,
            Action::ZoomPane,
            Action::NewTab,
            Action::PreviousTab,
        ] {
            app.action(action, &ctx).unwrap();
            for _ in 0..3 {
                frame(&mut app, vec![]);
            }
            assert_eq!(app.panes[&2].last_rect, rect, "{action:?}");
            assert_eq!(top(rect.center()), id, "{action:?}");
        }

        let outside = egui::pos2(100.0, 500.0);
        for _ in 0..2 {
            let tab_active = app.tabs[app.current].active;
            click(&mut app, rect.center());
            assert_eq!(app.active_pane(), 2);
            assert_eq!(app.tabs[app.current].active, tab_active);
            click(&mut app, outside);
            assert_ne!(app.active_pane(), 2);
        }

        // Typing goes to whichever of the two has focus.
        click(&mut app, rect.center());
        frame(&mut app, vec![egui::Event::Paste("widget-typing".into())]);
        let text = |app: &App, id| {
            use libghostty_vt::fmt::{Formatter, FormatterOptions};
            let options = FormatterOptions::new().with_trim(true);
            let bytes = Formatter::new(&app.panes[&id].terminal, options)
                .unwrap()
                .format_alloc(None)
                .unwrap();
            String::from_utf8_lossy(&bytes).into_owned()
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
        while !text(&app, 2).contains("widget-typing") {
            assert!(std::time::Instant::now() < deadline, "{}", text(&app, 2));
            std::thread::sleep(std::time::Duration::from_millis(5));
            frame(&mut app, vec![]);
        }
        for id in app.panes.keys().filter(|id| **id != 2) {
            assert!(!text(&app, *id).contains("widget-typing"));
        }

        // Hidden, it neither shows nor takes input.
        app.action(Action::ToggleWidget, &ctx).unwrap();
        frame(&mut app, vec![]);
        frame(&mut app, vec![]);
        assert_ne!(top(rect.center()), id);
        click(&mut app, rect.center());
        assert_ne!(app.active_pane(), 2);
    }

    fn text(pane: &Pane) -> String {
        use libghostty_vt::fmt::{Formatter, FormatterOptions};
        let options = FormatterOptions::new().with_trim(true).with_unwrap(true);
        let bytes = Formatter::new(&pane.terminal, options)
            .unwrap()
            .format_alloc(None)
            .unwrap();
        String::from_utf8_lossy(&bytes).into_owned()
    }

    fn wait_for(app: &mut App, ctx: &egui::Context, id: PaneId, expected: &str) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !text(&app.panes[&id]).contains(expected) {
            for pane in app.panes.values_mut() {
                pane.drain(ctx);
                assert_eq!(pane.error, None);
            }
            let shown = text(&app.panes[&id]);
            assert!(
                std::time::Instant::now() < deadline,
                "pane {id} never showed {expected:?}: {shown}"
            );
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }

    fn type_into(app: &mut App, id: PaneId, line: &str) {
        let pane = app.panes.get_mut(&id).unwrap();
        pane.send(format!("{line}\r").into_bytes()).unwrap();
    }

    fn alive(pid: i32) -> bool {
        // SAFETY: getsid only reads process state.
        unsafe { libc::getsid(pid) == pid }
    }

    /// Runs a window on its own thread, as windows are separate processes. Returns
    /// how to reach it, and what `hand_over` came to along with `after`'s result.
    fn other_window<T: Send + 'static, U: Send + 'static>(
        name: &str,
        prepare: impl FnOnce(&mut App, &egui::Context) -> T + Send + 'static,
        after: impl FnOnce(&mut App, &egui::Context, Result<()>) -> U + Send + 'static,
    ) -> (Peer, T, std::thread::JoinHandle<U>) {
        let dir = std::env::temp_dir().join(format!("slerm-{name}-{}", std::process::id()));
        let (ready, prepared) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            let ctx = egui::Context::default();
            let mut app = test_app(&ctx);
            let result = prepare(&mut app, &ctx);
            let server = Server::start(&dir, &ctx).unwrap();
            ready.send((server.peer(), result)).unwrap();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            app.server = Some(server);
            let stream = loop {
                if let Some(stream) = app.server.as_ref().unwrap().poll() {
                    break stream;
                }
                assert!(std::time::Instant::now() < deadline, "nobody asked");
                for pane in app.panes.values_mut() {
                    pane.drain(&ctx);
                }
                std::thread::sleep(std::time::Duration::from_millis(1));
            };
            let outcome = app.hand_over(stream, &ctx);
            let result = after(&mut app, &ctx, outcome);
            drop(app);
            std::fs::remove_dir(&dir).unwrap();
            result
        });
        let (peer, result) = prepared.recv().unwrap();
        (peer, result, thread)
    }

    #[test]
    fn taking_tabs_keeps_programs_layout_and_output() {
        let (peer, pids, source) = other_window(
            "take",
            |app, ctx| {
                // Tab one: a shell beside a program that never stops printing, and
                // a floating pane the user has placed. Tab two: an editor over
                // scrollback. Then a widget.
                app.config.scrollback = 25_000;
                app.config.scrollback_editor =
                    Some("/bin/sh -c 'printf EDITOR_READY; read answer' editor".into());
                type_into(app, 1, "kept=value; echo first-$kept");
                wait_for(app, ctx, 1, "first-value");
                app.action(Action::SplitDown, ctx).unwrap();
                let count =
                    "i=0; while [ $i -lt 20000 ]; do echo n$i; i=$((i+1)); done; echo finished";
                type_into(app, 2, count);
                wait_for(app, ctx, 2, "n100");
                app.action(Action::NewFloating, ctx).unwrap();
                mark_float_manual(ctx, float_id(1, 3));
                app.panes.get_mut(&3).unwrap().last_rect =
                    Rect::from_min_size(egui::pos2(40.0, 50.0), vec2(300.0, 200.0));
                app.action(Action::ToggleWidget, ctx).unwrap();
                app.action(Action::NewTab, ctx).unwrap();
                type_into(app, 5, "under=neath; echo tab-two");
                wait_for(app, ctx, 5, "tab-two");
                app.action(Action::OpenScrollback, ctx).unwrap();
                wait_for(app, ctx, 5, "EDITOR_READY");
                app.panes
                    .iter()
                    .map(|(id, pane)| (*id, pane.pty.pid().unwrap()))
                    .collect::<Vec<_>>()
            },
            |app, _, outcome| {
                outcome.unwrap();
                assert!(app.tabs.is_empty() && app.panes.is_empty());
            },
        );
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        app.config.scrollback = 25_000;
        app.action(Action::NewTab, &ctx).unwrap();
        app.take_tabs(&peer, &ctx).unwrap();
        source.join().unwrap();

        // Their tabs follow ours, and theirs that was current still is.
        let tabs: Vec<_> = app.tabs.iter().map(Tab::ids).collect();
        assert_eq!(tabs, [vec![1], vec![2], vec![3, 4, 5], vec![7]]);
        assert_eq!((app.current, app.active_pane()), (3, 7));
        assert_eq!(app.tabs[2].floats, [5]);
        assert!(matches!(
            app.tabs[2].root,
            Some(Layout::Split {
                axis: Axis::Vertical,
                ..
            })
        ));
        assert_eq!(app.widget, widget(6, WidgetFocus::Shown));
        let placement = ctx
            .data(|data| {
                data.get_temp::<FloatPlacement>(float_id(app.tabs[2].id, 5).with("placement"))
            })
            .unwrap();
        assert!(placement.manual);
        assert_eq!(
            placement.taken.unwrap(),
            Rect::from_min_size(egui::pos2(40.0, 50.0), vec2(300.0, 200.0))
        );
        let mut unique = HashSet::new();
        assert!(app.tabs.iter().all(|tab| unique.insert(tab.id)));

        // The same processes, with their output so far.
        for ((_, pid), id) in pids.iter().zip(3..) {
            assert_eq!(app.panes[&id].pty.pid(), Some(*pid));
            assert!(alive(*pid));
        }
        assert!(text(&app.panes[&3]).contains("first-value"));
        type_into(&mut app, 3, "echo again-$kept");
        wait_for(&mut app, &ctx, 3, "again-value");
        // Nothing printed around the move is lost, repeated or garbled.
        wait_for(&mut app, &ctx, 4, "\nfinished");
        let shown = text(&app.panes[&4]);
        let numbers: Vec<_> = shown
            .lines()
            .filter_map(|line| line.strip_prefix('n')?.parse::<u32>().ok())
            .collect();
        assert!(numbers.iter().copied().eq(0..20000), "{}", numbers.len());
        // Leaving the editor returns to the shell it covered.
        type_into(&mut app, 7, "done");
        wait_for(&mut app, &ctx, 7, "tab-two");
        type_into(&mut app, 7, "echo be$under");
        wait_for(&mut app, &ctx, 7, "beneath");

        // They are now this window's to end, and to see end.
        app.close(3, &ctx);
        assert!(!alive(pids[0].1));
        type_into(&mut app, 4, "exit");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !app.panes[&4].dead {
            assert!(std::time::Instant::now() < deadline, "exit went unnoticed");
            std::thread::sleep(std::time::Duration::from_millis(5));
            app.panes.get_mut(&4).unwrap().drain(&ctx);
        }
    }

    #[test]
    fn a_failed_takeover_leaves_both_windows_as_they_were() {
        for failure in ["limit", "disconnect"] {
            let (peer, pid, source) = other_window(
                failure,
                |app, ctx| {
                    app.action(Action::NewTab, ctx).unwrap();
                    type_into(app, 1, "kept=value; echo before-$kept");
                    wait_for(app, ctx, 1, "before-value");
                    app.panes[&1].pty.pid().unwrap()
                },
                |app, ctx, outcome| {
                    assert!(outcome.is_err());
                    assert_eq!(app.tabs.len(), 2);
                    assert!(text(&app.panes[&1]).contains("before-value"));
                    type_into(app, 1, "echo after-$kept");
                    wait_for(app, ctx, 1, "after-value");
                },
            );
            let ctx = egui::Context::default();
            let mut app = test_app(&ctx);
            if failure == "limit" {
                app.config.multiplexer.max_panes = 2;
                let error = app.take_tabs(&peer, &ctx).unwrap_err().to_string();
                assert!(error.contains("at least 3"), "{error}");
            } else {
                // Give up with one pane rebuilt, which must not end its shell.
                let (mut stream, _) = takeover::request(&peer).unwrap();
                let session = takeover::receive_session(&mut stream).unwrap();
                drop(Pane::restore(session, &app.config, &app.theme, &ctx).unwrap());
                assert!(alive(pid));
            }
            assert_eq!((app.tabs.len(), app.panes.len()), (1, 1));
            source.join().unwrap();
        }
    }

    #[test]
    fn taking_tabs_with_a_widget_already_open_keeps_both() {
        let (peer, (), source) = other_window(
            "widgets",
            |app, ctx| app.action(Action::ToggleWidget, ctx).unwrap(),
            |_, _, outcome| outcome.unwrap(),
        );
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        app.action(Action::ToggleWidget, &ctx).unwrap();
        app.take_tabs(&peer, &ctx).unwrap();
        source.join().unwrap();
        assert_eq!(app.widget, widget(2, WidgetFocus::Shown));
        let tabs: Vec<_> = app.tabs.iter().map(Tab::ids).collect();
        assert_eq!(tabs, [[1], [3], [4]]);
        assert_eq!(app.active_pane(), 3);
    }

    #[test]
    fn long_terminal_snapshots_keep_their_last_whole_lines() {
        for (text, limit, expected) in [
            ("one\ntwo\nsix", 20, "one\ntwo\nsix"),
            ("one\ntwo\nsix", 11, "one\ntwo\nsix"),
            ("one\ntwo\nsix", 10, "two\nsix"),
            ("one\ntwo\nsix", 7, "two\nsix"),
            ("one\ntwo\nsix", 6, "six"),
            ("one\ntwo\nsix", 2, "ix"),
            ("a界", 3, "界"),
            ("a界", 2, ""),
            ("", 2, ""),
        ] {
            assert_eq!(last_lines(text, limit), expected, "{text:?} {limit}");
        }
    }

    #[test]
    fn new_pane_floats_only_when_existing_floats_are_visible() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        app.action(Action::NewPane, &ctx).unwrap();
        assert!(app.tabs[0].floats.is_empty());
        assert_eq!(app.tabs[0].active, 2);

        app.action(Action::ToggleFloats, &ctx).unwrap();
        assert_eq!(app.tabs[0].floats, vec![3]);
        app.action(Action::NewPane, &ctx).unwrap();
        assert_eq!(app.tabs[0].floats, vec![3, 4]);

        app.action(Action::ToggleFloats, &ctx).unwrap();
        app.action(Action::NewPane, &ctx).unwrap();
        assert_eq!(app.tabs[0].floats, vec![3, 4]);
        assert_eq!(app.tabs[0].active, 5);
        assert!(!app.tabs[0].floats_visible);

        app.action(Action::ToggleFloats, &ctx).unwrap();
        app.action(Action::ClosePane, &ctx).unwrap();
        app.action(Action::ClosePane, &ctx).unwrap();
        assert!(app.tabs[0].floats.is_empty());
        assert!(!app.tabs[0].floats_visible);
        app.action(Action::NewPane, &ctx).unwrap();
        assert!(app.tabs[0].floats.is_empty());
        assert_eq!(app.tabs[0].active, 6);

        app.action(Action::ToggleFloats, &ctx).unwrap();
        assert_eq!(app.tabs[0].floats, vec![7]);
        app.action(Action::ToggleFloating, &ctx).unwrap();
        assert!(!app.tabs[0].floats_visible);
        app.action(Action::NewPane, &ctx).unwrap();
        assert!(app.tabs[0].floats.is_empty());
        assert_eq!(app.tabs[0].active, 8);
    }

    #[test]
    fn closing_float_focuses_another_float_before_tiles() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        app.action(Action::NewFloating, &ctx).unwrap();
        app.action(Action::NewFloating, &ctx).unwrap();
        app.action(Action::ClosePane, &ctx).unwrap();
        assert_eq!(app.tabs[0].active, 2);
        app.action(Action::NewFloating, &ctx).unwrap();
        app.close(1, &ctx);
        app.action(Action::ToggleFloats, &ctx).unwrap();
        app.action(Action::ClosePane, &ctx).unwrap();
        assert_eq!(app.tabs[0].active, 2);
        assert!(app.tabs[0].floats_visible);
    }

    #[test]
    fn closing_tile_selects_nearest_visible_pane_and_preserves_other_focus() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        for _ in 0..3 {
            app.action(Action::SplitDown, &ctx).unwrap();
        }
        app.action(Action::NewFloating, &ctx).unwrap();
        app.action(Action::ToggleFloats, &ctx).unwrap();
        app.tabs[0].active = 4;
        // Pane 2 is closest, despite being neither the first nor the previous
        // pane in traversal order. The hidden float overlaps the closing pane.
        for (id, y) in [(1, 0.0), (2, 200.0), (3, 100.0), (4, 300.0), (5, 300.0)] {
            app.panes.get_mut(&id).unwrap().last_rect =
                Rect::from_min_size(egui::pos2(0.0, y), vec2(100.0, 100.0));
        }
        app.action(Action::ClosePane, &ctx).unwrap();
        assert_eq!(app.tabs[0].active, 2);
        assert!(!app.tabs[0].floats_visible);
        app.close(1, &ctx);
        assert_eq!(app.tabs[0].active, 2);
        app.action(Action::ClosePane, &ctx).unwrap();
        assert_eq!(app.tabs[0].active, 3);
        app.action(Action::ClosePane, &ctx).unwrap();
        assert_eq!(app.tabs[0].active, 5);
        assert!(app.tabs[0].floats_visible);
    }

    #[test]
    fn closing_unrendered_tile_selects_adjacent_pane() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        for _ in 0..3 {
            app.action(Action::SplitDown, &ctx).unwrap();
        }
        app.action(Action::ClosePane, &ctx).unwrap();
        assert_eq!(app.tabs[0].active, 3);
        app.action(Action::ClosePane, &ctx).unwrap();
        assert_eq!(app.tabs[0].active, 2);
    }

    #[test]
    fn closing_float_selects_nearest_float_not_first_or_nearer_tile() {
        let ctx = egui::Context::default();
        let mut app = test_app(&ctx);
        for _ in 0..3 {
            app.action(Action::NewFloating, &ctx).unwrap();
        }
        for (id, x, y) in [
            (1, 200.0, 200.0),
            (2, 0.0, 0.0),
            (3, 180.0, 180.0),
            (4, 200.0, 200.0),
        ] {
            app.panes.get_mut(&id).unwrap().last_rect =
                Rect::from_min_size(egui::pos2(x, y), vec2(100.0, 100.0));
        }
        app.action(Action::ClosePane, &ctx).unwrap();
        assert_eq!(app.tabs[0].active, 3);
        app.action(Action::ClosePane, &ctx).unwrap();
        assert_eq!(app.tabs[0].active, 2);
        app.action(Action::ClosePane, &ctx).unwrap();
        assert_eq!(app.tabs[0].active, 1);
    }
}
