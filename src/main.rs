//! Super Simple RandR, a wlr-randr wrapper built on Rune.
//!
//! Layout: a header, a picker for the connected displays, the display map (each enabled output
//! drawn where the compositor puts it — press to select, drag to move, edges snap), and under it
//! the settings for the selected display: everything `wlr-randr` manages (enable, mode, custom
//! mode, orientation, scale, adaptive sync, position).
//!
//! Editing only stages a draft; nothing reaches the compositor until OK or Apply runs every
//! staged change as one `wlr-randr` invocation, so all outputs land as a single configuration.
//! A successful apply then asks for ten seconds to keep it, and restores the snapshot if the
//! countdown runs out. Nothing is saved: on NixOS the declarative configuration owns what
//! restarts restore. All `wlr-randr` work runs on background threads and lands through an event
//! pipe that `poll` drains on the UI thread.
mod desktop;
mod randr;

use randr::{Change, Output, Transform, parse_mode_text};
use rune::edit::TextEdit;
use rune::tok::{self, Theme, type_};
use rune::{
    AppSpec, Cx, Drag, El, ImageCache, KeyEvent, Phase, ScrollSpec, SurfaceFit, TextStyle, Tx,
    Waker, col, el, oklch, row, text,
};
use rune_kit::{
    Button, ButtonVariant, ControlSize, Dialog, Divider, Kit, PaletteSeed, ScrollBar, Select,
    SelectAppearance, Switch, TextInput, root,
};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

/// The app's accent: teal #008080, in OKLCH.
fn teal() -> rune::Color {
    oklch(0.543, 0.093, 194.77)
}
/// The app id the desktop knows (Wayland app_id), matching the .desktop entry.
const APP_ID: &str = "io.github.MiPSR.SuperSimpleRandR";
const HEADER_HEIGHT: f32 = 52.0;
/// The bottom bar's height, matching the reference app's footer.
const FOOTER_HEIGHT: f32 = 56.0;
const MAP_HEIGHT: f32 = 176.0;
/// The smallest a display's card draws, whatever the map's scale.
const MIN_CARD_W: f32 = 52.0;
const MIN_CARD_H: f32 = 40.0;
/// Padding inside the map canvas, in points.
const MAP_PAD: f32 = 14.0;
/// Seconds between silent re-reads of the compositor's state.
const WATCH_INTERVAL: f64 = 3.0;
/// How long to wait after a change before reading the compositor's state back,
/// so the query sees what was just applied.
const SETTLE: Duration = Duration::from_millis(250);
/// How long an applied configuration has to be kept before it restores itself.
const KEEP_SECONDS: u32 = 10;
/// The mode list's custom-mode entry.
const CUSTOM: &str = "Custom…";
/// What the footer says while nothing is staged.
const FOOTNOTE: &str = "Session-only changes · Nothing is saved. Configure your compositor declaratively in NixOS for persistent settings.";
/// Common scale factors; the current one joins when it is not among them.
const SCALE_STEPS: [f64; 11] = [0.5, 0.75, 1.0, 1.25, 1.5, 1.75, 2.0, 2.25, 2.5, 2.75, 3.0];

/// Which select is open. One at a time, app-wide.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Field {
    Display,
    Mode,
    Transform,
    Scale,
}

enum Panel {
    /// Turning off the last lit displays; asked for at Apply time, when it would happen.
    ConfirmOff {
        /// The displays that would go dark, as one label.
        names: String,
        /// The footer button that asked, resumed when confirmed.
        after: AfterApply,
    },
    /// The ten-second keep-or-revert countdown over a fresh apply.
    Keep,
    Error(String),
}

/// One display's staged settings: what Apply would send, held until then.
///
/// `custom` is `Some` only while a custom mode typed by hand waits to be applied — `wlr-randr`
/// never prints custom dimensions, so a read-back cannot tell us what is running.
#[derive(Clone, Debug, PartialEq)]
struct Draft {
    enabled: bool,
    mode: Option<randr::Mode>,
    custom: Option<(i32, i32, Option<f64>)>,
    transform: Transform,
    scale: f64,
    position: Option<(i32, i32)>,
    adaptive_sync: Option<bool>,
}

impl Draft {
    /// The draft that changes nothing: the applied state itself.
    fn of(output: &Output) -> Self {
        Self {
            enabled: output.enabled,
            mode: output.current_mode(),
            custom: None,
            transform: output.transform,
            scale: output.scale,
            position: output.position,
            adaptive_sync: output.adaptive_sync,
        }
    }

    /// The `wlr-randr` changes that take `applied` to this draft; empty when it already matches.
    fn changes_against(&self, applied: &Output) -> Vec<Change> {
        let mut changes = Vec::new();
        if self.enabled != applied.enabled {
            // Turning a display on lets the compositor pick its preferred mode and position;
            // the read-back reports both, and the controls for them are locked while it is off.
            changes.push(if self.enabled {
                Change::On
            } else {
                Change::Off
            });
            return changes;
        }
        if !self.enabled {
            return changes;
        }
        if let Some((width, height, refresh)) = self.custom {
            changes.push(Change::CustomMode {
                width,
                height,
                refresh,
            });
        } else if self.mode != applied.current_mode() {
            changes.push(match self.mode {
                Some(mode) => Change::Mode(mode),
                // The draft lost its mode while the compositor still reports one.
                None => Change::Preferred,
            });
        }
        if self.transform != applied.transform {
            changes.push(Change::Transform(self.transform));
        }
        if self.scale != applied.scale {
            changes.push(Change::Scale(self.scale));
        }
        if let (Some(want), Some(have)) = (self.adaptive_sync, applied.adaptive_sync)
            && want != have
        {
            changes.push(Change::AdaptiveSync(want));
        }
        if self.position != applied.position
            && let Some((x, y)) = self.position
        {
            changes.push(Change::Position { x, y });
        }
        changes
    }
}

/// The countdown over a freshly applied configuration, and what restores it.
struct Keep {
    /// The frame clock the countdown ends at; `poll` sets it on its first tick.
    deadline: Option<f64>,
    /// Whole seconds left, recomputed by `poll` for the dialog to draw.
    remaining: u32,
    /// The configuration read before the apply.
    snapshot: Vec<Output>,
}

/// Which footer button a busy operation belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AfterApply {
    /// Apply and leave the window open (Apply).
    Stay,
    /// Apply and close once the configuration is kept (OK).
    Close,
}

/// A display drag in progress on the map.
struct DragState {
    output: String,
    start: (i32, i32),
    current: (i32, i32),
    moved: bool,
}

/// Work results from background threads, delivered to `poll` through a pipe.
enum UiEvent {
    Loaded {
        attempt: u64,
        result: Result<Vec<Output>, String>,
        silent: bool,
    },
    Applied {
        attempt: u64,
        batch: Vec<(String, Vec<Change>)>,
        result: Result<(), String>,
        fresh: Result<Vec<Output>, String>,
        /// The configuration read before the apply, restored if the countdown runs out.
        snapshot: Vec<Output>,
    },
    Reverted {
        attempt: u64,
        result: Result<(), String>,
        fresh: Result<Vec<Output>, String>,
    },
    Appearance(bool),
    Theme(bool),
}

/// A cloneable handle for background threads: an event pipe plus the app's waker.
#[derive(Clone)]
struct Pipe {
    tx: mpsc::Sender<UiEvent>,
    wake: Arc<Mutex<Option<Waker>>>,
}

impl Pipe {
    fn send(&self, event: UiEvent) {
        let woke = self.tx.send(event).is_ok();
        if woke && let Some(wake) = self.wake.lock().unwrap_or_else(|e| e.into_inner()).clone() {
            wake();
        }
    }

    fn set_waker(&self, waker: Waker) {
        *self.wake.lock().unwrap_or_else(|e| e.into_inner()) = Some(waker);
    }
}

struct State {
    icon_cache: Option<Arc<ImageCache>>,
    /// The compositor's outputs; `None` while the first query runs.
    outputs: Option<Vec<Output>>,
    /// Staged settings per display name; the compositor knows nothing of these until Apply.
    pending: HashMap<String, Draft>,
    selected: Option<String>,
    load_error: Option<String>,
    status: String,
    /// The batch currently running, or `None`.
    busy: Option<Vec<(String, Vec<Change>)>>,
    open: Option<Field>,
    dialog: Option<Panel>,
    /// The keep countdown; `Some` exactly while [`Panel::Keep`] is up.
    keep: Option<Keep>,
    /// Whether a successful apply closes the window once it is kept (OK).
    after_apply: Option<AfterApply>,
    dark: bool,
    custom_open: bool,
    custom: TextEdit,
    scale_input: TextEdit,
    pos_x: TextEdit,
    pos_y: TextEdit,
    drag: Option<DragState>,
    /// The map canvas's laid-out size, reported by `El::on_layout`.
    map_size: [f32; 2],
    /// Event pipe for background threads, and the receiving end `poll` drains.
    events: Pipe,
    event_rx: Arc<Mutex<mpsc::Receiver<UiEvent>>>,
    /// Fence for load/apply results: an event from an older generation is dropped.
    attempt: u64,
    reload_pending: bool,
    watch_due: Option<f64>,
    /// A snapshot scene installed fixture data; background loads are ignored.
    demo: bool,
}

impl Default for State {
    fn default() -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            icon_cache: None,
            outputs: None,
            pending: HashMap::new(),
            selected: None,
            load_error: None,
            status: String::new(),
            busy: None,
            open: None,
            dialog: None,
            keep: None,
            after_apply: None,
            dark: true,
            custom_open: false,
            custom: TextEdit::new(""),
            scale_input: TextEdit::new("1"),
            pos_x: TextEdit::new(""),
            pos_y: TextEdit::new(""),
            drag: None,
            map_size: [600.0, MAP_HEIGHT],
            events: Pipe {
                tx,
                wake: Arc::new(Mutex::new(None)),
            },
            event_rx: Arc::new(Mutex::new(rx)),
            attempt: 0,
            reload_pending: false,
            watch_due: None,
            demo: false,
        }
    }
}

impl State {
    /// Whether the app may take an edit or start work: nothing running, nothing modal, and no
    /// countdown waiting to decide whether the last apply stays.
    fn available(&self) -> bool {
        self.busy.is_none() && self.dialog.is_none() && self.keep.is_none()
    }

    fn output(&self, name: &str) -> Option<&Output> {
        self.outputs.as_ref()?.iter().find(|o| o.name == name)
    }

    fn selected_output(&self) -> Option<&Output> {
        self.output(self.selected.as_deref()?)
    }

    /// The selected display's draft: its staged settings, or the applied state when nothing has
    /// been staged for it yet.
    fn current_draft(&self) -> Option<Draft> {
        let output = self.selected_output()?;
        Some(
            self.pending
                .get(&output.name)
                .cloned()
                .unwrap_or_else(|| Draft::of(output)),
        )
    }

    /// Every display's staged changes that differ from what the compositor runs, in the order the
    /// outputs are listed.
    fn staged(&self) -> Vec<(String, Vec<Change>)> {
        let Some(outputs) = &self.outputs else {
            return Vec::new();
        };
        outputs
            .iter()
            .filter_map(|output| {
                let draft = self.pending.get(&output.name)?;
                let changes = draft.changes_against(output);
                (!changes.is_empty()).then(|| (output.name.clone(), changes))
            })
            .collect()
    }

    fn dirty(&self) -> bool {
        !self.staged().is_empty()
    }

    /// Whether anything staged differs from what the compositor runs for `name`.
    fn has_pending(&self, name: &str) -> bool {
        let Some(applied) = self.output(name) else {
            return false;
        };
        self.pending
            .get(name)
            .is_some_and(|draft| !draft.changes_against(applied).is_empty())
    }

    /// How many outputs are on; for guarding the last one off.
    fn enabled_count(&self) -> usize {
        self.outputs
            .as_ref()
            .map(|o| o.iter().filter(|o| o.enabled).count())
            .unwrap_or(0)
    }

    /// The outputs as the map draws them: the applied layout with any staged position in it, so a
    /// drag that has not been applied still lands where it was dropped.
    fn effective_outputs(&self) -> Vec<Output> {
        let Some(outputs) = &self.outputs else {
            return Vec::new();
        };
        let mut list = outputs.clone();
        for output in &mut list {
            if let Some(draft) = self.pending.get(&output.name)
                && let Some(position) = draft.position
            {
                output.position = Some(position);
            }
        }
        list
    }
}

/// The palette the kit derives its semantic tokens from: Rune's default
/// background and text for the appearance, with the app's teal accent.
fn kit_of(s: &State) -> Kit {
    let t = theme_of(s);
    let accent = teal();
    let mut k = Kit::from_palette(PaletteSeed {
        bg: t.bg,
        fg: t.text,
        accent,
    });
    // The primary (submit) button carries the accent instead of a contrast fill.
    k.c.bg_icon_button_contrast = accent;
    k.c.submit_fg = rune::Color::WHITE;
    k.c.submit_icon = rune::Color::WHITE;
    k.c.submit_hover = rune::Color::WHITE.alpha(0.12);
    k.c.contrast_pressed = rune::Color::WHITE.alpha(0.20);
    k
}

fn theme_of(s: &State) -> Theme {
    tok::theme(s.dark)
}

fn setup(s: &mut State, waker: Waker) {
    s.icon_cache = Some(Arc::new(ImageCache::new(waker.clone())));
    s.events.set_waker(waker);
    start_load(s, false);
    let events = s.events.clone();
    std::thread::spawn(move || {
        let dark = desktop::dark();
        events.send(UiEvent::Appearance(dark));
    });
    let events = s.events.clone();
    std::thread::spawn(move || {
        desktop::watch_dark(move |dark| events.send(UiEvent::Theme(dark)));
    });
}

fn poll(s: &mut State, now: f64, tx: &mut Tx) -> bool {
    let mut changed = false;
    loop {
        let event = s
            .event_rx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .try_recv()
            .ok();
        let Some(event) = event else { break };
        changed |= apply_event(s, event, tx);
    }
    // The keep countdown: wake once a second so the dialog's counter ticks, and restore the
    // snapshot when it runs out.
    if s.keep.is_some() {
        let deadline = match s.keep.as_ref().and_then(|k| k.deadline) {
            Some(deadline) => deadline,
            None => {
                let remaining = s.keep.as_ref().map_or(KEEP_SECONDS, |k| k.remaining) as f64;
                let deadline = now + remaining;
                if let Some(keep) = s.keep.as_mut() {
                    keep.deadline = Some(deadline);
                }
                deadline
            }
        };
        if now >= deadline {
            changed |= start_revert(s);
        } else {
            let left = (deadline - now).ceil() as u32;
            if let Some(keep) = s.keep.as_mut()
                && keep.remaining != left
            {
                keep.remaining = left;
                changed = true;
            }
            tx.wake_at(deadline.min(now + 1.0));
        }
    }
    // Periodic silent re-read of the compositor's state, for changes made
    // outside this app. Staged edits wait: a reload would have nothing to say
    // about them, and re-seeding the fields from the compositor would drop them.
    match s.watch_due {
        None => {
            let due = now + WATCH_INTERVAL;
            s.watch_due = Some(due);
            tx.wake_at(due);
        }
        Some(due) if now >= due => {
            let next = now + WATCH_INTERVAL;
            s.watch_due = Some(next);
            tx.wake_at(next);
            if s.demo || s.outputs.is_none() {
                // A snapshot scene owns its data; nothing to watch yet.
            } else if s.available() && s.drag.is_none() && s.open.is_none() && !s.dirty() {
                changed |= start_load(s, true);
            } else {
                s.reload_pending = true;
            }
        }
        _ => {}
    }
    if s.reload_pending
        && s.available()
        && s.drag.is_none()
        && s.open.is_none()
        && !s.dirty()
        && s.outputs.is_some()
        && !s.demo
    {
        s.reload_pending = false;
        changed |= start_load(s, true);
    }
    changed
}

/// Every key the focused control passes on, plus every key while nothing has
/// focus. Counts as user interaction; never takes a key.
fn on_key(s: &mut State, _event: &KeyEvent, _tx: &mut Tx) -> bool {
    interact(s);
    false
}

fn apply_event(s: &mut State, event: UiEvent, _tx: &mut Tx) -> bool {
    match event {
        UiEvent::Loaded {
            attempt,
            result,
            silent,
        } if attempt == s.attempt => {
            if s.demo {
                // A snapshot scene owns its fixture data; ignore real loads.
                return false;
            }
            apply_loaded(s, result, silent)
        }
        UiEvent::Loaded { .. } => false,
        UiEvent::Applied {
            attempt,
            batch,
            result,
            fresh,
            snapshot,
        } if attempt == s.attempt => {
            s.busy = None;
            match result {
                Ok(()) => begin_keep(s, &batch, snapshot),
                Err(error) => {
                    // The drafts stay: whatever the compositor rejected is still staged.
                    s.after_apply = None;
                    s.status = "Failed".into();
                    s.dialog = Some(Panel::Error(error));
                }
            }
            match fresh {
                Ok(outputs) => {
                    install(s, outputs, true);
                    s.load_error = None;
                }
                Err(error) => {
                    s.status = "Change finished, but refreshing display state failed".into();
                    s.load_error = Some(error);
                }
            }
            true
        }
        UiEvent::Applied { .. } => false,
        UiEvent::Reverted {
            attempt,
            result,
            fresh,
        } if attempt == s.attempt => {
            s.busy = None;
            s.keep = None;
            s.after_apply = None;
            s.pending.clear();
            s.dialog = match result {
                Ok(()) => {
                    s.status = "Reverted to the previous settings".into();
                    None
                }
                Err(error) => {
                    s.status = "Revert failed".into();
                    Some(Panel::Error(error))
                }
            };
            match fresh {
                Ok(outputs) => {
                    install(s, outputs, true);
                    s.load_error = None;
                }
                Err(error) => {
                    s.status = "Reverted, but refreshing display state failed".into();
                    s.load_error = Some(error);
                }
            }
            true
        }
        UiEvent::Reverted { .. } => false,
        UiEvent::Appearance(dark) => {
            if s.demo {
                return false;
            }
            if s.dark != dark {
                s.dark = dark;
                return true;
            }
            false
        }
        UiEvent::Theme(dark) => {
            if s.demo {
                return false;
            }
            if s.dark != dark {
                s.dark = dark;
                return true;
            }
            false
        }
    }
}

fn apply_loaded(s: &mut State, result: Result<Vec<Output>, String>, silent: bool) -> bool {
    match result {
        Ok(outputs) => {
            // Pending position typing survives a silent reload.
            install(s, outputs, !silent);
            s.load_error = None;
            if !silent {
                s.status.clear();
            }
            true
        }
        Err(error) => {
            if silent {
                s.status = "Reload failed".into();
            } else {
                s.status = "Load failed".into();
                s.load_error = Some(error);
            }
            true
        }
    }
}

/// Installs freshly read outputs, keeping the selection when it still exists.
/// `refresh_inputs` refills the position and custom-mode fields from the data.
fn install(s: &mut State, outputs: Vec<Output>, refresh_inputs: bool) {
    let previous_selection = s.selected.clone();
    let old_position = s.selected_output().and_then(|o| o.position);
    let untouched_position = old_position
        .is_some_and(|(x, y)| s.pos_x.text == x.to_string() && s.pos_y.text == y.to_string());
    if let Some(selected) = &s.selected
        && outputs.iter().any(|o| &o.name == selected)
    {
        // The selection survives.
    } else {
        s.selected = outputs
            .iter()
            .find(|o| o.enabled)
            .or_else(|| outputs.first())
            .map(|o| o.name.clone());
    }
    // Staged settings for displays that disappeared go with them; the rest are kept, so a
    // refresh never throws away edits that have not been applied.
    s.pending
        .retain(|name, _| outputs.iter().any(|o| &o.name == name));
    s.outputs = Some(outputs);
    if refresh_inputs || previous_selection != s.selected {
        rebuild_inputs(s);
    } else if untouched_position && let Some((x, y)) = s.selected_output().and_then(|o| o.position)
    {
        s.pos_x = TextEdit::new(x.to_string());
        s.pos_y = TextEdit::new(y.to_string());
    }
}

/// The settings fields track the selected display's draft: what is staged for it, or — when
/// nothing is — what the compositor runs.
fn rebuild_inputs(s: &mut State) {
    let Some(draft) = s.current_draft() else {
        return;
    };
    let (x, y) = draft.position.unwrap_or((0, 0));
    s.pos_x = TextEdit::new(x.to_string());
    s.pos_y = TextEdit::new(y.to_string());
    s.scale_input = TextEdit::new(randr::format_scale(draft.scale));
    s.custom = TextEdit::new(match draft.custom {
        Some((width, height, Some(hz))) => format!("{width}x{height}@{hz}"),
        Some((width, height, None)) => format!("{width}x{height}"),
        // `wlr-randr` never prints the dimensions of a custom mode that is already running.
        None => String::new(),
    });
    let applied_custom = s.selected_output().is_some_and(|o| o.is_custom());
    s.custom_open = applied_custom || draft.custom.is_some();
}

fn start_load(s: &mut State, silent: bool) -> bool {
    s.attempt += 1;
    let attempt = s.attempt;
    let pipe = s.events.clone();
    if !silent {
        s.status.clear();
    }
    std::thread::spawn(move || {
        let result = randr::query();
        pipe.send(UiEvent::Loaded {
            attempt,
            result,
            silent,
        });
    });
    true
}

/// One line naming every display and change in `batch`, for the status line.
fn describe_batch(batch: &[(String, Vec<Change>)]) -> String {
    batch
        .iter()
        .map(|(name, changes)| {
            let parts: Vec<_> = changes.iter().map(Change::describe).collect();
            format!("{name}: {}", parts.join(", "))
        })
        .collect::<Vec<_>>()
        .join("; ")
}

/// The displays `batch` would turn off when they are the last ones still lit, as one label for
/// the confirmation; `None` when some display would stay on.
fn last_display_off(s: &State, batch: &[(String, Vec<Change>)]) -> Option<String> {
    let mut lit = s.enabled_count() as i64;
    let mut off = Vec::new();
    for (name, changes) in batch {
        if changes.iter().any(|c| matches!(c, Change::Off))
            && s.output(name).is_some_and(|o| o.enabled)
        {
            lit -= 1;
            off.push(name.clone());
        }
    }
    (!off.is_empty() && lit <= 0).then(|| off.join(", "))
}

/// Runs every staged change as one `wlr-randr` invocation, then reads the compositor's state
/// back once it has had a moment to settle. On success the snapshot taken here becomes what the
/// keep countdown restores.
fn start_apply(s: &mut State, batch: Vec<(String, Vec<Change>)>, after: AfterApply) -> bool {
    if batch.is_empty() || !s.available() {
        return false;
    }
    let snapshot = s.outputs.clone().unwrap_or_default();
    s.attempt += 1;
    let attempt = s.attempt;
    s.busy = Some(batch.clone());
    s.after_apply = Some(after);
    s.status = format!("Applying: {}", describe_batch(&batch));
    if s.demo {
        // A snapshot scene never runs `wlr-randr`; it takes the staged edits as applied and
        // moves its own outputs along, so the countdown has something real to undo.
        s.busy = None;
        let mut fresh = s.outputs.clone().unwrap_or_default();
        apply_batch_locally(&mut fresh, &batch);
        begin_keep(s, &batch, snapshot);
        install(s, fresh, true);
        return true;
    }
    let pipe = s.events.clone();
    let argv = randr::command_batch(&batch);
    std::thread::spawn(move || {
        let result = randr::exec(&argv[1..]).map(|_| ());
        std::thread::sleep(SETTLE);
        let fresh = randr::query();
        pipe.send(UiEvent::Applied {
            attempt,
            batch,
            result,
            fresh,
            snapshot,
        });
    });
    true
}

/// The configuration is running: drop the drafts, open the keep countdown over the snapshot the
/// apply was made against.
fn begin_keep(s: &mut State, batch: &[(String, Vec<Change>)], snapshot: Vec<Output>) {
    s.pending.clear();
    s.status = format!("Applied: {}", describe_batch(batch));
    s.keep = Some(Keep {
        deadline: None,
        remaining: KEEP_SECONDS,
        snapshot,
    });
    s.dialog = Some(Panel::Keep);
}

/// The next user interaction clears the status line.
fn interact(s: &mut State) {
    s.status.clear();
}

/// Stages `edit` on the selected display's draft, seeding it from the applied state the first
/// time anything is staged for that display. Nothing here reaches the compositor.
fn stage<F: FnOnce(&mut Draft)>(s: &mut State, edit: F) -> bool {
    let Some(name) = s.selected.clone() else {
        return false;
    };
    let Some(applied) = s.output(&name).cloned() else {
        return false;
    };
    edit(s.pending.entry(name).or_insert_with(|| Draft::of(&applied)));
    true
}

/// Everything staged, in one run; asks first when that run would leave no display lit.
fn apply_after(s: &mut State, after: AfterApply) {
    interact(s);
    if !s.available() {
        return;
    }
    let batch = s.staged();
    if batch.is_empty() {
        return;
    }
    if let Some(names) = last_display_off(s, &batch) {
        s.dialog = Some(Panel::ConfirmOff { names, after });
        return;
    }
    start_apply(s, batch, after);
}

fn ok_pressed(s: &mut State, tx: &mut Tx) {
    interact(s);
    if !s.available() {
        return;
    }
    if s.dirty() {
        apply_after(s, AfterApply::Close);
    } else {
        tx.close_window();
    }
}

fn cancel_pressed(s: &mut State, tx: &mut Tx) {
    interact(s);
    if s.available() {
        tx.close_window();
    }
}

/// The header's Revert: throw away everything staged, change nothing.
fn discard_pressed(s: &mut State) {
    interact(s);
    if !s.available() || !s.dirty() {
        return;
    }
    s.pending.clear();
    rebuild_inputs(s);
    s.status = "Changes discarded".into();
}

/// The keep countdown's acceptance: the configuration stays, and OK's window closes.
fn keep_pressed(s: &mut State, tx: &mut Tx) {
    interact(s);
    let close = s.after_apply.take() == Some(AfterApply::Close);
    s.keep = None;
    s.dialog = None;
    s.status = "Kept".into();
    if close {
        tx.close_window();
    }
}

/// Restores the configuration read before the last apply: the countdown expiring, Revert now,
/// or Escape on the keep dialog.
fn start_revert(s: &mut State) -> bool {
    let Some(keep) = s.keep.take() else {
        return false;
    };
    s.dialog = None;
    s.after_apply = None;
    s.pending.clear();
    let batch = randr::restore(&s.outputs.clone().unwrap_or_default(), &keep.snapshot);
    if batch.is_empty() {
        s.status = "Nothing to revert".into();
        return true;
    }
    s.attempt += 1;
    let attempt = s.attempt;
    s.busy = Some(batch.clone());
    s.status = "Reverting…".into();
    if s.demo {
        let mut fresh = s.outputs.clone().unwrap_or_default();
        apply_batch_locally(&mut fresh, &batch);
        s.busy = None;
        install(s, fresh, true);
        s.status = "Reverted to the previous settings".into();
        return true;
    }
    let pipe = s.events.clone();
    let argv = randr::command_batch(&batch);
    std::thread::spawn(move || {
        let result = randr::exec(&argv[1..]).map(|_| ());
        std::thread::sleep(SETTLE);
        let fresh = randr::query();
        pipe.send(UiEvent::Reverted {
            attempt,
            result,
            fresh,
        });
    });
    true
}

/// What `wlr-randr` would have done to `outputs`, for a snapshot scene that never runs it.
fn apply_batch_locally(outputs: &mut [Output], batch: &[(String, Vec<Change>)]) {
    for (name, changes) in batch {
        let Some(output) = outputs.iter_mut().find(|o| &o.name == name) else {
            continue;
        };
        for change in changes {
            match change {
                Change::On => {
                    output.enabled = true;
                    set_current_mode(output, output.modes.iter().position(|m| m.preferred));
                    if output.position.is_none() {
                        output.position = Some((0, 0));
                    }
                }
                Change::Off => {
                    output.enabled = false;
                    output.position = None;
                    for mode in &mut output.modes {
                        mode.current = false;
                    }
                }
                Change::Preferred => {
                    set_current_mode(output, output.modes.iter().position(|m| m.preferred));
                }
                Change::Mode(mode) => {
                    set_current_mode(output, output.modes.iter().position(|m| m == mode));
                }
                // Custom dimensions never come back from `wlr-randr`, so the scene can only
                // show that no listed mode is current.
                Change::CustomMode { .. } => set_current_mode(output, None),
                Change::Position { x, y } => output.position = Some((*x, *y)),
                Change::Transform(transform) => output.transform = *transform,
                Change::Scale(scale) => output.scale = *scale,
                Change::AdaptiveSync(value) => output.adaptive_sync = Some(*value),
            }
        }
    }
}

/// Marks the mode at `index` the only current one; `None` leaves every listed mode unmarked.
fn set_current_mode(output: &mut Output, index: Option<usize>) {
    for (i, mode) in output.modes.iter_mut().enumerate() {
        mode.current = Some(i) == index;
    }
}

fn select_output(s: &mut State, name: &str) {
    if s.selected.as_deref() == Some(name) {
        return;
    }
    s.selected = Some(name.to_string());
    s.open = None;
    rebuild_inputs(s);
}

fn retry_load(s: &mut State) {
    interact(s);
    s.load_error = None;
    s.outputs = None;
    // Nothing to diff against, so the old drafts must not resurface after the reload.
    s.pending.clear();
    start_load(s, false);
}

fn toggle_field(s: &mut State, field: Field) {
    interact(s);
    s.open = (s.open != Some(field)).then_some(field);
}

fn close_field(s: &mut State, field: Field) {
    if s.open == Some(field) {
        s.open = None;
    }
}

/// The Enabled switch: stages on or off. Turning off the last lit display is asked for at Apply
/// time, when the screen would actually go dark.
fn toggle_enabled(s: &mut State) {
    interact(s);
    if !s.available() {
        return;
    }
    stage(s, |draft| draft.enabled = !draft.enabled);
}

fn choose_mode(s: &mut State, label: &str) {
    s.open = None;
    interact(s);
    if !s.available() {
        return;
    }
    let Some(output) = s.selected_output().cloned() else {
        return;
    };
    if label == CUSTOM {
        s.custom_open = true;
        return;
    }
    let Some(mode) = output.modes.iter().copied().find(|m| m.label() == label) else {
        // The list changed under a stale menu; the next reload re-renders it.
        return;
    };
    s.custom_open = false;
    stage(s, |draft| {
        draft.mode = Some(mode);
        draft.custom = None;
    });
}

fn choose_transform(s: &mut State, label: &str) {
    s.open = None;
    interact(s);
    if !s.available() {
        return;
    }
    let Some(transform) = Transform::from_label(label) else {
        return;
    };
    stage(s, |draft| draft.transform = transform);
}

fn choose_scale(s: &mut State, label: &str) {
    s.open = None;
    interact(s);
    if !s.available() {
        return;
    }
    let Ok(scale) = label.parse::<f64>() else {
        return;
    };
    if !scale.is_finite() || scale <= 0.0 {
        return;
    }
    stage(s, |draft| draft.scale = scale);
}

/// One dropdown entry: the display's label with its state, so an off display is one of the
/// connected screens rather than a list of its own.
fn picker_label(output: &Output) -> String {
    format!(
        "{} ({})",
        output.label(),
        if output.enabled { "on" } else { "off" }
    )
}

fn choose_display(s: &mut State, label: &str) {
    s.open = None;
    interact(s);
    let Some(outputs) = s.outputs.clone() else {
        return;
    };
    let Some(output) = outputs.iter().find(|o| picker_label(o) == label) else {
        return;
    };
    select_output(s, &output.name);
}

fn preferred_pressed(s: &mut State) {
    interact(s);
    if !s.available() {
        return;
    }
    let Some(output) = s.selected_output().cloned() else {
        return;
    };
    let Some(mode) = output.modes.iter().copied().find(|m| m.preferred) else {
        return;
    };
    s.custom_open = false;
    stage(s, |draft| {
        draft.mode = Some(mode);
        draft.custom = None;
    });
}

fn custom_pressed(s: &mut State) {
    interact(s);
    if !s.available() {
        return;
    }
    let Some((width, height, refresh)) = parse_mode_text(&s.custom.text) else {
        s.status = "Invalid custom mode — try 1920x1080 or 1920x1080@60".into();
        return;
    };
    s.custom_open = true;
    stage(s, |draft| {
        draft.mode = None;
        draft.custom = Some((width, height, refresh));
    });
}

fn position_pressed(s: &mut State) {
    interact(s);
    if !s.available() {
        return;
    }
    let Some(output) = s.selected_output().cloned() else {
        return;
    };
    let (Ok(x), Ok(y)) = (
        s.pos_x.text.trim().parse::<i32>(),
        s.pos_y.text.trim().parse::<i32>(),
    ) else {
        s.status = "Invalid position".into();
        return;
    };
    let enabled = s
        .current_draft()
        .map_or(output.enabled, |draft| draft.enabled);
    if !enabled {
        s.status = "Turn the display on first".into();
        return;
    }
    stage(s, |draft| draft.position = Some((x, y)));
}

fn adaptive_sync_toggled(s: &mut State) {
    interact(s);
    if !s.available() {
        return;
    }
    let Some(current) = s.current_draft().and_then(|draft| draft.adaptive_sync) else {
        return;
    };
    stage(s, |draft| draft.adaptive_sync = Some(!current));
}

/// The confirmation for turning off the last lit display: now that it is confirmed, run the
/// batch that asked for it.
fn confirm_off(s: &mut State, after: AfterApply) {
    interact(s);
    let Some(Panel::ConfirmOff { .. }) = s.dialog.take() else {
        return;
    };
    let batch = s.staged();
    start_apply(s, batch, after);
}

/// Where the compositor's logical coordinates land in the map canvas.
struct MapLayout {
    scale: f64,
    /// Logical coordinates to canvas points: `x * scale + offset_x`.
    offset_x: f64,
    offset_y: f64,
}

impl MapLayout {
    fn point(&self, x: i32, y: i32) -> (f32, f32) {
        (
            (x as f64 * self.scale + self.offset_x) as f32,
            (y as f64 * self.scale + self.offset_y) as f32,
        )
    }
}

/// Scales the enabled outputs' logical rectangles into `map` points, centered.
fn map_layout(outputs: &[Output], map: [f32; 2]) -> MapLayout {
    let rects: Vec<_> = outputs
        .iter()
        .filter(|o| o.enabled && o.position.is_some())
        .map(|o| {
            let (x, y) = o.position.unwrap_or((0, 0));
            let (w, h) = o.logical();
            (x as f64, y as f64, w, h)
        })
        .collect();
    let Some(first) = rects.first().copied() else {
        return MapLayout {
            scale: 0.0,
            offset_x: 0.0,
            offset_y: 0.0,
        };
    };
    let mut min_x = first.0;
    let mut min_y = first.1;
    let mut max_x = first.0 + first.2;
    let mut max_y = first.1 + first.3;
    for &(x, y, w, h) in &rects {
        min_x = min_x.min(x);
        min_y = min_y.min(y);
        max_x = max_x.max(x + w);
        max_y = max_y.max(y + h);
    }
    let bounds_w = (max_x - min_x).max(1.0);
    let bounds_h = (max_y - min_y).max(1.0);
    let inner_w = (map[0] - 2.0 * MAP_PAD).max(1.0) as f64;
    let inner_h = (map[1] - 2.0 * MAP_PAD).max(1.0) as f64;
    let scale = (inner_w / bounds_w).min(inner_h / bounds_h);
    MapLayout {
        scale,
        offset_x: (map[0] as f64 - bounds_w * scale) / 2.0 - min_x * scale,
        offset_y: (map[1] as f64 - bounds_h * scale) / 2.0 - min_y * scale,
    }
}

/// One display drag on the map: Down selects and anchors, Move snaps, Up stages the settled
/// position for Apply.
fn drag_monitor(s: &mut State, name: &str, d: &Drag, _tx: &mut Tx) {
    if !s.available() {
        s.drag = None;
        return;
    }
    match d.phase {
        Phase::Down => {
            select_output(s, name);
            let position = s
                .effective_outputs()
                .into_iter()
                .find(|o| o.name == name)
                .and_then(|o| o.position);
            if let Some(start) = position {
                s.drag = Some(DragState {
                    output: name.to_string(),
                    start,
                    current: start,
                    moved: false,
                });
            }
        }
        Phase::Move => {
            let outputs = s.effective_outputs();
            let layout = map_layout(&outputs, s.map_size);
            if layout.scale <= 0.0 {
                return;
            }
            let (w, h) = s
                .output(name)
                .map(|o| o.logical())
                .unwrap_or((1280.0, 720.0));
            let Some(drag) = &mut s.drag else { return };
            if drag.output != name {
                return;
            }
            if d.dx.abs() + d.dy.abs() > 2.0 {
                drag.moved = true;
            }
            let x = drag.start.0 as f64 + d.dx as f64 / layout.scale;
            let y = drag.start.1 as f64 + d.dy as f64 / layout.scale;
            let (x, y) = (x.round() as i32, y.round() as i32);
            let others: Vec<_> = outputs
                .iter()
                .filter(|o| o.enabled && o.position.is_some() && o.name != name)
                .map(|o| {
                    let (ox, oy) = o.position.unwrap_or((0, 0));
                    let (ow, oh) = o.logical();
                    (ox, oy, ow as i32, oh as i32)
                })
                .collect();
            drag.current = randr::snap_position(x, y, w as i32, h as i32, &others);
        }
        Phase::Up => {
            let Some(drag) = s.drag.take() else { return };
            if drag.output == name && !d.cancelled() && drag.moved && drag.current != drag.start {
                s.selected = Some(name.to_string());
                interact(s);
                stage(s, |draft| draft.position = Some(drag.current));
            }
        }
    }
}

fn view(s: &State, _cx: &mut Cx<State>) -> El {
    let k = kit_of(s);
    let t = theme_of(s);
    let mut layer = Vec::new();
    let content = col()
        .key("app")
        .w_full()
        .h_full()
        .fill(t.bg)
        .child(header(s, &k))
        .child(display_picker(s, &k, &mut layer))
        .child(map_section(s, &k, &t))
        .child(settings_area(s, &k, &t, &mut layer))
        .child(Divider::horizontal().build(&k))
        .child(footer(s, &k));
    dialog_layer(s, &k, &mut layer);
    root(content, layer).on_press(|s: &mut State| interact(s))
}

fn logo(s: &State) -> El {
    let Some(cache) = &s.icon_cache else {
        return el().size(30.0, 30.0);
    };
    let image = cache.svg(
        include_bytes!("../assets/super-simple-randr.svg").as_slice(),
        30.0,
        2.0,
    );
    el().key("logo")
        .size(30.0, 30.0)
        .pixels_fit(image.pixels(), SurfaceFit::Fit)
}

fn header(s: &State, k: &Kit) -> El {
    let t = theme_of(s);
    let title = row().gap(8.0).center_y().child(logo(s)).child(
        text("Super Simple RandR")
            .font(TextStyle::new(17.0, 600.0))
            .color(t.text),
    );
    row()
        .key("header")
        .h(HEADER_HEIGHT)
        .w_full()
        .pl(16.0)
        .pr(16.0)
        .gap(8.0)
        .center_y()
        .child(title)
        .child(el().grow(1.0))
        .child(
            text(&s.status)
                .font(k.ty.small)
                .color(k.c.text_muted)
                .truncate()
                .shrink()
                .min_w(0.0),
        )
        .child(
            Button::new("Revert")
                .control_size(ControlSize::Small)
                .disabled(!s.available() || !s.dirty())
                .on_press(|s: &mut State| discard_pressed(s))
                .build(k)
                .key("revert"),
        )
        .child(
            Button::new("Refresh")
                .control_size(ControlSize::Small)
                .disabled(!s.available())
                .on_press(|s: &mut State| {
                    interact(s);
                    start_load(s, false);
                })
                .build(k)
                .key("refresh"),
        )
}

/// The header's row of connected displays as one wide dropdown, in the same band the reference
/// app puts its search field: every connected screen, on or off, in one list.
fn display_picker(s: &State, k: &Kit, layer: &mut Vec<El>) -> El {
    let Some(outputs) = &s.outputs else {
        return col().key("picker").w_full().px(20.0).pb(8.0);
    };
    let options: Vec<String> = outputs.iter().map(picker_label).collect();
    let current = s.selected_output().map(picker_label);
    col().key("picker").w_full().px(20.0).pb(8.0).child(
        Select::new("display-select", &options)
            .appearance(SelectAppearance::Field)
            .fill()
            .menu_width(840.0)
            .current(current.as_deref())
            .placeholder("Select a display")
            .label("Display")
            .open(s.open == Some(Field::Display))
            .on_toggle(|s: &mut State| toggle_field(s, Field::Display))
            .on_close(|s: &mut State| close_field(s, Field::Display))
            .on_choose(|s: &mut State, label: &str, _tx: &mut Tx| choose_display(s, label))
            .disabled(!s.available() || options.is_empty())
            .build(k, layer),
    )
}

/// The display map and, under it, the settings for the selected display.
fn map_section(s: &State, k: &Kit, t: &Theme) -> El {
    let hint = match s.drag {
        Some(_) => "Release to stage the new position",
        None => "Press to select · drag to move",
    };
    col()
        .key("map-section")
        .w_full()
        .pl(20.0)
        .pr(20.0)
        .pt(10.0)
        .pb(10.0)
        .gap(6.0)
        .child(
            row()
                .gap(8.0)
                .center_y()
                .child(
                    text("Displays")
                        .font(type_::SECTION)
                        .color(t.text_secondary),
                )
                .child(el().grow(1.0))
                .child(
                    text(hint)
                        .key("map-hint")
                        .font(k.ty.small)
                        .color(k.c.text_faint),
                ),
        )
        .child(map_canvas(s, k, t))
}

fn map_canvas(s: &State, k: &Kit, t: &Theme) -> El {
    let mut canvas = col()
        .key("map")
        .w_full()
        .h(MAP_HEIGHT)
        .radius(k.radius.md)
        .fill(k.c.layer_01)
        .on_layout(|s: &mut State, [_, _, w, h]| {
            let size = [w, h];
            if s.map_size != size {
                s.map_size = size;
            }
        });
    let Some(outputs) = &s.outputs else {
        return canvas.center().child(
            text(if s.load_error.is_some() {
                "Display configuration unavailable"
            } else {
                "Reading the compositor's display configuration…"
            })
            .font(k.ty.ui)
            .color(t.text_secondary),
        );
    };
    if outputs.is_empty() {
        return canvas.center().child(
            text("No displays found")
                .font(k.ty.ui)
                .color(t.text_secondary),
        );
    }
    // The applied layout with any staged position in it, so a drag that has not been applied
    // still lands where it was dropped.
    let outputs = s.effective_outputs();
    let layout = map_layout(&outputs, s.map_size);
    if layout.scale <= 0.0 {
        return canvas.center().child(
            text("Every display is off")
                .font(k.ty.ui)
                .color(t.text_secondary),
        );
    }
    for output in outputs.iter().filter(|o| o.enabled) {
        canvas = canvas.child(monitor_card(s, k, t, output, &layout));
    }
    canvas
}

/// One enabled display on the map: a card where the compositor puts it,
/// labelled with its name and mode, showing its orientation when it has one.
fn monitor_card(s: &State, k: &Kit, t: &Theme, output: &Output, layout: &MapLayout) -> El {
    let name = output.name.clone();
    let selected = s.selected.as_deref() == Some(&name);
    let dragging = s.drag.as_ref().is_some_and(|d| d.output == name);
    let (x, y) = match &s.drag {
        Some(d) if d.output == name => d.current,
        _ => output.position.unwrap_or((0, 0)),
    };
    let (lw, lh) = output.logical();
    let mut w = ((lw * layout.scale) as f32).max(MIN_CARD_W);
    let mut h = ((lh * layout.scale) as f32).max(MIN_CARD_H);
    if dragging {
        w += 4.0;
        h += 4.0;
    }
    // Enlarged cards keep their centre where the display really is.
    let (cx, cy) = layout.point(x + (lw / 2.0).round() as i32, y + (lh / 2.0).round() as i32);
    let left = cx - w / 2.0;
    let top = cy - h / 2.0;
    let accent = teal();
    let staged = s.has_pending(&name);
    let border = if selected || dragging {
        (if dragging { 2.5 } else { 2.0 }, accent)
    } else if staged {
        // Something for this display is staged but not applied yet.
        (1.5, accent)
    } else {
        (1.25, k.c.border_muted)
    };
    let fill = if selected {
        k.alpha(k.c.bg_accent, 0.16)
    } else {
        k.c.layer_02
    };
    let mut label = col().key("card").gap(1.0).center();
    if output.transform != Transform::Normal {
        label = label.child(
            text(output.transform.arg())
                .key("transform")
                .font(k.ty.small)
                .color(k.c.text_accent)
                .truncate()
                .max_w((w - 10.0).max(12.0)),
        );
    }
    label = label
        .child(
            text(&name)
                .font(k.ty.ui_medium)
                .color(t.text)
                .truncate()
                .max_w((w - 10.0).max(12.0)),
        )
        .child(
            text(
                output
                    .current_mode()
                    .map(|m| format!("{} × {}", m.width, m.height))
                    .unwrap_or_else(|| "custom mode".into()),
            )
            .key("caption")
            .font(k.ty.small)
            .color(k.c.text_muted)
            .truncate()
            .max_w((w - 10.0).max(12.0)),
        );
    let mut card = el()
        .key(format!("output-{name}"))
        .role("button")
        .label(format!("Select the {} display", output.label()))
        .focusable(true)
        .absolute(left, top)
        .size(w, h)
        .radius(k.radius.sm)
        .fill(fill)
        .border(border.0, border.1)
        .center()
        .on_press({
            let name = name.clone();
            move |s: &mut State| {
                interact(s);
                select_output(s, &name);
            }
        })
        .on_drag({
            let name = name.clone();
            move |s: &mut State, d: &mut Drag, tx: &mut Tx| drag_monitor(s, &name, d, tx)
        })
        .touch_drags_at_once()
        .child(label);
    if selected || dragging {
        card = k.interactive(card);
    }
    card
}

fn settings_area(s: &State, k: &Kit, t: &Theme, layer: &mut Vec<El>) -> El {
    let mut area = col()
        .key("settings")
        .grow(1.0)
        .min_h(0.0)
        .scroll(ScrollSpec {
            stick_bottom: false,
        });
    let mut body = col()
        .key("settings-body")
        .w_full()
        .pt(10.0)
        .pb(12.0)
        .gap(2.0);
    match (&s.outputs, &s.load_error) {
        (None, None) => {
            body = body.child(
                col().key("loading").w_full().py(24.0).center().child(
                    text("Reading the compositor's display configuration…")
                        .font(k.ty.ui)
                        .color(t.text_secondary),
                ),
            );
        }
        (None, Some(error)) => {
            body = body.child(
                col()
                    .key("load-error")
                    .w_full()
                    .py(16.0)
                    .gap(10.0)
                    .center()
                    .child(
                        text("wlr-randr could not be read")
                            .font(k.ty.ui_medium)
                            .color(k.c.danger.fg),
                    )
                    .child(text(error).wrap().font(k.ty.mono).color(k.c.text_muted))
                    .child(
                        Button::new("Retry")
                            .control_size(ControlSize::Small)
                            .on_press(|s: &mut State| retry_load(s))
                            .build(k)
                            .key("retry"),
                    ),
            );
        }
        (Some(outputs), _) => {
            if outputs.is_empty() {
                body = body.child(
                    col().key("no-outputs").w_full().py(24.0).center().child(
                        text("No displays found")
                            .font(k.ty.ui)
                            .color(t.text_secondary),
                    ),
                );
            } else {
                body = body.children(settings_rows(s, k, t, layer));
            }
        }
    }
    area = area.child(body).scroll_bar(k);
    // The selects mount their listboxes as overlays over everything.
    col().w_full().grow(1.0).min_h(0.0).px(20.0).child(area)
}

/// The selected display's settings, one row per property `wlr-randr` manages.
fn settings_rows(s: &State, k: &Kit, t: &Theme, layer: &mut Vec<El>) -> Vec<El> {
    let Some(output) = s.selected_output().cloned() else {
        return vec![];
    };
    let lock = !s.available();
    let mut rows = Vec::new();
    // The display being edited, with its description and physical size.
    let subtitle = match output.physical {
        Some((w, h)) => format!("{} × {} mm", w, h),
        None => output.description.clone(),
    };
    let subtitle = if !output.description.is_empty() && output.physical.is_some() {
        format!("{} · {}", output.description, subtitle)
    } else {
        subtitle
    };
    rows.push(
        col()
            .key("display-title")
            .w_full()
            .pb(6.0)
            .gap(1.0)
            .child(
                row()
                    .gap(8.0)
                    .center_y()
                    .child(
                        text(output.name.clone())
                            .font(TextStyle::new(15.0, 600.0))
                            .color(t.text),
                    )
                    .child(
                        text(if output.enabled { "on" } else { "off" })
                            .key("state")
                            .font(k.ty.small)
                            .color(if output.enabled {
                                k.c.text_accent
                            } else {
                                k.c.text_faint
                            }),
                    ),
            )
            .child(
                text(subtitle)
                    .font(k.ty.small)
                    .color(k.c.text_muted)
                    .truncate()
                    .min_w(0.0)
                    .max_w(520.0),
            ),
    );

    // Enable.
    rows.push(setting_row(
        "enabled",
        "Enabled",
        Switch::new(output.enabled)
            .label("Enabled")
            .hide_label()
            .on_toggle_tx(|s: &mut State, _tx: &mut Tx| toggle_enabled(s))
            .disabled(lock)
            .build(k),
        k,
        t,
    ));

    // Mode: the listed modes plus Custom…, and the preferred-mode shortcut.
    let mode_options: Vec<String> = output
        .modes
        .iter()
        .map(|m| m.label())
        .chain([CUSTOM.to_string()])
        .collect();
    let current = match output.current_mode() {
        Some(mode) => mode.label(),
        None if output.enabled && output.position.is_some() => CUSTOM.into(),
        None => String::new(),
    };
    let mut mode_row = row()
        .key("row-mode")
        .w_full()
        .py(6.0)
        .center_y()
        .gap(8.0)
        .child(text("Mode").font(k.ty.ui).color(t.text))
        .child(el().grow(1.0));
    if output.modes.iter().any(|m| m.preferred) {
        mode_row = mode_row.child(
            Button::new("Preferred")
                .control_size(ControlSize::Small)
                .disabled(lock || !output.enabled)
                .on_press(|s: &mut State| preferred_pressed(s))
                .build(k)
                .key("preferred"),
        );
    }
    mode_row = mode_row.child(
        Select::new("mode-select", &mode_options)
            .current((!current.is_empty()).then_some(current.as_str()))
            .width(220.0)
            .label("Mode")
            .open(s.open == Some(Field::Mode))
            .on_toggle(|s: &mut State| toggle_field(s, Field::Mode))
            .on_close(|s: &mut State| close_field(s, Field::Mode))
            .on_choose(|s: &mut State, label: &str, _tx: &mut Tx| choose_mode(s, label))
            .disabled(lock || !output.enabled)
            .build(k, layer),
    );
    rows.push(mode_row);

    // A custom mode, once asked for (or when one is already running).
    if s.custom_open {
        rows.push(
            row()
                .key("row-custom")
                .w_full()
                .py(6.0)
                .center_y()
                .gap(8.0)
                .child(text("Custom mode").font(k.ty.ui).color(t.text))
                .child(
                    text("widthxheight[@rate]")
                        .font(k.ty.small)
                        .color(k.c.text_faint),
                )
                .child(el().grow(1.0))
                .child(
                    TextInput::new(&s.custom)
                        .placeholder("1920x1080@60")
                        .width(Some(160.0))
                        .on_edit(|s: &mut State| &mut s.custom)
                        .on_change(|s: &mut State, _tx: &mut Tx| interact(s))
                        .label("Custom mode")
                        .build(k),
                )
                .child(
                    Button::new("Set")
                        .control_size(ControlSize::Small)
                        .disabled(lock || !output.enabled)
                        .on_press(|s: &mut State| custom_pressed(s))
                        .build(k)
                        .key("set-custom"),
                ),
        );
    }

    // Orientation.
    let transform_options: Vec<&str> = Transform::ALL.iter().map(|t| t.label()).collect();
    rows.push(setting_row(
        "transform",
        "Orientation",
        Select::new("transform-select", &transform_options)
            .current(Some(output.transform.label()))
            .width(220.0)
            .label("Orientation")
            .open(s.open == Some(Field::Transform))
            .on_toggle(|s: &mut State| toggle_field(s, Field::Transform))
            .on_close(|s: &mut State| close_field(s, Field::Transform))
            .on_choose(|s: &mut State, label: &str, _tx: &mut Tx| choose_transform(s, label))
            .disabled(lock || !output.enabled)
            .build(k, layer),
        k,
        t,
    ));

    // Scale: common steps, plus the current one when it is not among them.
    let mut scale_options: Vec<String> = SCALE_STEPS
        .iter()
        .map(|&v| randr::format_scale(v))
        .collect();
    let current_scale = randr::format_scale(output.scale);
    if output.scale > 0.0 && !scale_options.contains(&current_scale) {
        scale_options.push(current_scale.clone());
        scale_options.sort_by(|a, b| {
            a.parse::<f64>()
                .unwrap_or(f64::MAX)
                .total_cmp(&b.parse::<f64>().unwrap_or(f64::MAX))
        });
    }
    rows.push(setting_row(
        "scale",
        "Scale",
        Select::new("scale-select", &scale_options)
            .current(Some(&current_scale))
            .width(160.0)
            .label("Scale")
            .open(s.open == Some(Field::Scale))
            .on_toggle(|s: &mut State| toggle_field(s, Field::Scale))
            .on_close(|s: &mut State| close_field(s, Field::Scale))
            .on_choose(|s: &mut State, label: &str, _tx: &mut Tx| choose_scale(s, label))
            .disabled(lock || !output.enabled)
            .build(k, layer),
        k,
        t,
    ));
    rows.push(setting_row(
        "custom-scale",
        "Custom scale",
        row()
            .gap(8.0)
            .center_y()
            .child(
                TextInput::new(&s.scale_input)
                    .label("Custom scale factor")
                    .width(Some(100.0))
                    .disabled(lock || !output.enabled)
                    .on_edit(|s: &mut State| &mut s.scale_input)
                    .build(k),
            )
            .child(
                Button::new("Set")
                    .control_size(ControlSize::Small)
                    .disabled(lock || !output.enabled)
                    .on_press(|s: &mut State| {
                        let value = s.scale_input.text.clone();
                        match value.trim().parse::<f64>() {
                            Ok(scale) if scale.is_finite() && scale > 0.0 => {
                                choose_scale(s, value.trim())
                            }
                            _ => s.status = "Scale must be a finite positive number".into(),
                        }
                    })
                    .build(k),
            ),
        k,
        t,
    ));

    // Adaptive sync, when the compositor reports it.
    if let Some(adaptive) = output.adaptive_sync {
        rows.push(setting_row(
            "adaptive-sync",
            "Adaptive sync",
            Switch::new(adaptive)
                .label("Adaptive sync")
                .hide_label()
                .on_toggle_tx(|s: &mut State, _tx: &mut Tx| adaptive_sync_toggled(s))
                .disabled(lock || !output.enabled)
                .build(k),
            k,
            t,
        ));
    }

    // Position: the drag handles this too; the fields make it exact.
    let position_lock = lock || !output.enabled;
    rows.push(
        row()
            .key("row-position")
            .w_full()
            .py(6.0)
            .center_y()
            .gap(8.0)
            .child(text("Position").font(k.ty.ui).color(t.text))
            .child(el().grow(1.0))
            .child(
                TextInput::new(&s.pos_x)
                    .placeholder("X")
                    .width(Some(80.0))
                    .on_edit(|s: &mut State| &mut s.pos_x)
                    .on_change(|s: &mut State, _tx: &mut Tx| interact(s))
                    .label("Position X")
                    .disabled(position_lock)
                    .build(k),
            )
            .child(
                TextInput::new(&s.pos_y)
                    .placeholder("Y")
                    .width(Some(80.0))
                    .on_edit(|s: &mut State| &mut s.pos_y)
                    .on_change(|s: &mut State, _tx: &mut Tx| interact(s))
                    .label("Position Y")
                    .disabled(position_lock)
                    .build(k),
            )
            .child(
                Button::new("Set")
                    .control_size(ControlSize::Small)
                    .disabled(position_lock)
                    .on_press(|s: &mut State| position_pressed(s))
                    .build(k)
                    .key("set-position"),
            ),
    );
    rows
}

/// One label-and-control line of the settings panel.
fn setting_row(key: &str, label: &str, control: El, k: &Kit, t: &Theme) -> El {
    row()
        .key(format!("row-{key}"))
        .w_full()
        .py(6.0)
        .center_y()
        .gap(8.0)
        .child(text(label).font(k.ty.ui).color(t.text))
        .child(el().grow(1.0))
        .child(control)
}

/// The bottom bar: what is staged on the left, the actions on the right — the same shape the
/// reference app's footer has.
fn footer(s: &State, k: &Kit) -> El {
    let lock = !s.available();
    let dirty = s.dirty();
    let staged = s.staged();
    let (note, note_color) = if dirty {
        (
            format!("Staged: {}", describe_batch(&staged)),
            k.c.text_accent,
        )
    } else {
        (FOOTNOTE.to_string(), k.c.text_faint)
    };
    row()
        .key("footer")
        .h(FOOTER_HEIGHT)
        .w_full()
        .pl(16.0)
        .pr(16.0)
        .gap(12.0)
        .center_y()
        .justify_between()
        .child(
            text(note)
                .key("footer-note")
                .font(k.ty.small)
                .color(note_color)
                .truncate()
                .shrink()
                .grow(1.0)
                .min_w(0.0),
        )
        .child(
            row()
                .key("footer-actions")
                .gap(8.0)
                .center_y()
                .child(
                    Button::new("OK")
                        .variant(ButtonVariant::Submit)
                        .control_size(ControlSize::Regular)
                        .disabled(lock)
                        .on_press_tx(|s: &mut State, tx: &mut Tx| ok_pressed(s, tx))
                        .build(k)
                        .key("ok"),
                )
                .child(
                    Button::new("Cancel")
                        .control_size(ControlSize::Regular)
                        .disabled(lock || !dirty)
                        .on_press_tx(|s: &mut State, tx: &mut Tx| cancel_pressed(s, tx))
                        .build(k)
                        .key("cancel"),
                )
                .child(
                    Button::new("Apply")
                        .control_size(ControlSize::Regular)
                        .disabled(lock || !dirty)
                        .on_press(|s: &mut State| apply_pressed(s))
                        .build(k)
                        .key("apply"),
                ),
        )
}

/// Apply everything staged and leave the window open.
fn apply_pressed(s: &mut State) {
    apply_after(s, AfterApply::Stay);
}

fn dialog_layer(s: &State, k: &Kit, layer: &mut Vec<El>) {
    let Some(dialog) = &s.dialog else { return };
    match dialog {
        Panel::ConfirmOff { names, after } => {
            let names = names.clone();
            let after = *after;
            Dialog::new("confirm-off", "Turn off the only display?")
                .description(names.clone())
                .fit()
                .open(true)
                .on_close(|s: &mut State| s.dialog = None)
                .child(
                    col()
                        .px(16.0)
                        .pb(16.0)
                        .gap(12.0)
                        .child(
                            text("Nothing will be shown until a display is turned on again, or the compositor restarts and your configuration takes over.")
                                .wrap()
                                .font(k.ty.small)
                                .color(k.c.text_muted),
                        )
                        .child(
                            row()
                                .justify_end()
                                .gap(8.0)
                                .child(
                                    Button::new("Cancel")
                                        .on_press(|s: &mut State| {
                                            interact(s);
                                            s.dialog = None;
                                        })
                                        .build(k)
                                        .key("confirm-off-cancel"),
                                )
                                .child(
                                    Button::new("Turn off")
                                        .variant(ButtonVariant::Danger)
                                        .on_press(move |s: &mut State| confirm_off(s, after))
                                        .build(k)
                                        .key("confirm-off-yes"),
                                ),
                        ),
                )
                .build(k, layer);
        }
        Panel::Keep => {
            let remaining = s.keep.as_ref().map_or(KEEP_SECONDS, |k| k.remaining);
            Dialog::new("keep", "Keep these display settings?")
                .description(format!(
                    "Reverting in {remaining} second{} unless you keep them.",
                    if remaining == 1 { "" } else { "s" }
                ))
                .fit()
                .open(true)
                // Escape restores the previous settings: dismissing means "no, put it back".
                .click_outside(false)
                .close_button(false)
                .on_close(|s: &mut State| {
                    start_revert(s);
                })
                .child(
                    col()
                        .px(16.0)
                        .pb(16.0)
                        .gap(12.0)
                        .child(
                            text("Closing this window during the countdown keeps the new settings, because there is nothing left to ask. Revert now restores the settings from before the apply.")
                                .wrap()
                                .font(k.ty.small)
                                .color(k.c.text_muted),
                        )
                        .child(
                            row()
                                .justify_end()
                                .gap(8.0)
                                .child(
                                    Button::new("Revert now")
                                        .variant(ButtonVariant::Danger)
                                        .control_size(ControlSize::Regular)
                                        .on_press(|s: &mut State| {
                                            start_revert(s);
                                        })
                                        .build(k)
                                        .key("keep-revert"),
                                )
                                .child(
                                    Button::new("Keep")
                                        .variant(ButtonVariant::Submit)
                                        .control_size(ControlSize::Regular)
                                        .on_press_tx(|s: &mut State, tx: &mut Tx| keep_pressed(s, tx))
                                        .build(k)
                                        .key("keep"),
                                ),
                        ),
                )
                .build(k, layer);
        }
        Panel::Error(error) => {
            let error = error.clone();
            Dialog::new("error", "The change was not applied")
                .fit()
                .open(true)
                .on_close(|s: &mut State| s.dialog = None)
                .child(
                    col()
                        .px(16.0)
                        .pb(16.0)
                        .gap(12.0)
                        .child(
                            col()
                                .key("error-text")
                                .h(160.0)
                                .w_full()
                                .scroll(ScrollSpec {
                                    stick_bottom: false,
                                })
                                .child(text(error).wrap().font(k.ty.mono)),
                        )
                        .child(
                            row().justify_end().child(
                                Button::new("OK")
                                    .on_press(|s: &mut State| {
                                        interact(s);
                                        s.dialog = None;
                                    })
                                    .build(k),
                            ),
                        ),
                )
                .build(k, layer);
        }
    }
}

fn main() {
    rune::set_app_id(APP_ID);
    rune::run(AppSpec::<State> {
        min_size: Some((640.0, 520.0)),
        // The system's own default faces, not a font this app ships.
        families: ("sans-serif", "monospace"),
        setup: Some(setup),
        poll: Some(poll),
        on_key: Some(on_key),
        scenes: &[
            ("fixture", |s| install_fixture(s)),
            ("fixture-light", |s| {
                install_fixture(s);
                s.dark = false;
            }),
            ("fixture-pending", |s| {
                install_fixture(s);
                stage(s, |draft| {
                    draft.scale = 1.5;
                    draft.transform = Transform::R90;
                });
                s.status = "Staged".into();
            }),
            ("fixture-keep", |s| {
                install_fixture(s);
                let snapshot = s.outputs.clone().unwrap_or_default();
                let batch = vec![("eDP-1".to_string(), vec![Change::Scale(1.5)])];
                begin_keep(s, &batch, snapshot);
                if let Some(keep) = s.keep.as_mut() {
                    keep.remaining = 7;
                }
            }),
            ("fixture-error", |s| {
                install_fixture(s);
                s.dialog = Some(Panel::Error(
                    "unknown mode: 5120x1440@120Hz\nfailed to apply configuration".into(),
                ));
            }),
        ],
        ..AppSpec::new("Super Simple RandR", (880.0, 620.0), State::default, view)
    });
}

/// A headless snapshot scene: a laptop display with an external one to its
/// right (rotated, scaled) and a TV that is off, so the map, chips, selects and
/// the footnote all show. No real `wlr-randr` run touches it: `demo` keeps
/// background loads away.
fn install_fixture(s: &mut State) {
    let laptop = Output {
        name: "eDP-1".into(),
        description: "Built-in display".into(),
        physical: Some((309, 174)),
        enabled: true,
        modes: vec![
            randr::Mode {
                width: 2560,
                height: 1600,
                refresh: Some(60.0),
                preferred: true,
                current: true,
            },
            randr::Mode {
                width: 2560,
                height: 1600,
                refresh: Some(59.97),
                preferred: false,
                current: false,
            },
            randr::Mode {
                width: 1920,
                height: 1200,
                refresh: Some(60.0),
                preferred: false,
                current: false,
            },
        ],
        position: Some((0, 0)),
        transform: Transform::Normal,
        scale: 2.0,
        adaptive_sync: Some(false),
    };
    let docked = Output {
        name: "DP-1".into(),
        description: "Dell U2720Q".into(),
        physical: Some((596, 335)),
        enabled: true,
        modes: vec![
            randr::Mode {
                width: 1920,
                height: 1080,
                refresh: Some(143.962997),
                preferred: false,
                current: true,
            },
            randr::Mode {
                width: 1920,
                height: 1080,
                refresh: Some(60.0),
                preferred: true,
                current: false,
            },
        ],
        position: Some((1280, 0)),
        transform: Transform::R90,
        scale: 1.0,
        adaptive_sync: Some(true),
    };
    let tv = Output {
        name: "HDMI-A-1".into(),
        description: "Living room TV".into(),
        physical: None,
        enabled: false,
        modes: vec![randr::Mode {
            width: 3840,
            height: 2160,
            refresh: Some(60.0),
            preferred: true,
            current: false,
        }],
        position: None,
        transform: Transform::Normal,
        scale: 1.0,
        adaptive_sync: None,
    };
    s.demo = true;
    s.dark = true;
    s.outputs = Some(vec![laptop, docked, tv]);
    s.selected = Some("eDP-1".into());
    rebuild_inputs(s);
}

#[cfg(test)]
mod tests {
    use super::*;
    use randr::{Mode, parse};
    use rune::{Env, Runtime};

    /// The wlr-randr sample the parser tests use, as fixture state.
    fn fixture_state() -> State {
        let outputs = parse(SAMPLE).unwrap();
        let mut s = State {
            demo: true,
            outputs: Some(outputs),
            selected: Some("DP-1".into()),
            ..Default::default()
        };
        rebuild_inputs(&mut s);
        s
    }

    /// What is staged for `name`, or nothing when it matches the compositor.
    fn staged_for(s: &State, name: &str) -> Vec<Change> {
        s.staged()
            .into_iter()
            .find(|(n, _)| n == name)
            .map(|(_, changes)| changes)
            .unwrap_or_default()
    }

    const SAMPLE: &str = "\
eDP-1 \"Built-in display\"
  Physical size: 309x174 mm
  Enabled: yes
  Modes:
    2560x1600 px, 60.000000 Hz (preferred, current)
  Position: 0,0
  Transform: normal
  Scale: 2.000000
  Adaptive Sync: disabled
DP-1 \"Dell D24\"
  Enabled: yes
  Modes:
    1920x1080 px, 143.962997 Hz (current)
    1920x1080 px, 60.000000 Hz (preferred)
  Position: 1280,0
  Transform: 90
  Scale: 1.000000
  Adaptive Sync: enabled
HDMI-A-1 \"Living room TV\"
  Enabled: no
  Modes:
    3840x2160 px, 60.000000 Hz (preferred)
";

    fn runtime(state: State) -> Runtime<State> {
        Runtime::new(state, view, (880.0, 620.0), Env::new(true, 1.0))
    }

    #[test]
    fn install_keeps_the_selection_and_falls_back_to_an_enabled_output() {
        let mut s = fixture_state();
        assert_eq!(s.selected.as_deref(), Some("DP-1"));
        // The selected display disappearing falls back to the first enabled.
        let fresh: Vec<_> = s
            .outputs
            .clone()
            .unwrap()
            .into_iter()
            .filter(|o| o.name != "DP-1")
            .collect();
        install(&mut s, fresh, true);
        assert_eq!(s.selected.as_deref(), Some("eDP-1"));
        assert_eq!(
            s.pos_x.text, "0",
            "the position fields follow the selection"
        );
        // A stale selection by name is kept when the output still exists.
        let fresh = s.outputs.clone().unwrap();
        install(&mut s, fresh, false);
        assert_eq!(s.selected.as_deref(), Some("eDP-1"));
    }

    #[test]
    fn external_positions_refresh_without_overwriting_pending_typing() {
        let mut s = fixture_state();
        let mut fresh = s.outputs.clone().unwrap();
        fresh[1].position = Some((-1080, 50));
        apply_loaded(&mut s, Ok(fresh.clone()), true);
        assert_eq!(s.pos_x.text, "-1080");
        s.pos_x = TextEdit::new("123");
        fresh[1].position = Some((-1080, 70));
        apply_loaded(&mut s, Ok(fresh), true);
        assert_eq!(
            s.pos_x.text, "123",
            "pending input survives a silent refresh"
        );
    }

    #[test]
    fn layout_supports_minimum_and_wide_windows() {
        for width in [640.0, 1280.0, 2400.0] {
            let mut rt = Runtime::new(fixture_state(), view, (width, 760.0), Env::new(true, 1.0));
            rt.frame(0.0);
            rt.frame(0.1);
            assert!(rt.find("map").is_some());
            assert!(rt.find("row-position").is_some());
            assert!((rt.state.map_size[0] - (width - 40.0)).abs() < 1.0);
        }
    }

    #[test]
    fn choosing_a_mode_stages_it_and_custom_only_reveals_the_row() {
        let mut s = fixture_state();
        choose_mode(&mut s, "Custom…");
        assert!(s.custom_open);
        assert!(s.busy.is_none(), "Custom… runs nothing");
        assert!(s.staged().is_empty(), "Custom… stages nothing until Set");
        let mode = s
            .selected_output()
            .unwrap()
            .modes
            .iter()
            .copied()
            .find(|m| m.preferred)
            .unwrap();
        choose_mode(&mut s, &mode.label());
        assert!(
            s.busy.is_none(),
            "nothing reaches the compositor before Apply"
        );
        assert_eq!(
            staged_for(&s, "DP-1"),
            vec![Change::Mode(mode)],
            "choosing a listed mode stages it"
        );
        // A label nothing matches stages nothing.
        s.pending.clear();
        choose_mode(&mut s, "4096 × 2160 @ 120.000 Hz");
        assert!(s.staged().is_empty());
    }

    #[test]
    fn every_choose_handler_stages_the_change_it_should() {
        let mut s = fixture_state();
        choose_transform(&mut s, "Flipped + 90°");
        assert_eq!(
            staged_for(&s, "DP-1"),
            vec![Change::Transform(Transform::Flipped90)]
        );
        s.pending.clear();
        choose_scale(&mut s, "1.25");
        assert_eq!(staged_for(&s, "DP-1"), vec![Change::Scale(1.25)]);
        s.pending.clear();
        adaptive_sync_toggled(&mut s);
        assert_eq!(staged_for(&s, "DP-1"), vec![Change::AdaptiveSync(false)]);
        s.pending.clear();
        preferred_pressed(&mut s);
        let preferred = s
            .selected_output()
            .unwrap()
            .modes
            .iter()
            .copied()
            .find(|m| m.preferred)
            .unwrap();
        assert_eq!(staged_for(&s, "DP-1"), vec![Change::Mode(preferred)]);
        assert!(s.busy.is_none(), "staging never starts a run");
    }

    #[test]
    fn non_finite_scales_and_refresh_rates_never_stage() {
        let mut s = fixture_state();
        for value in ["NaN", "inf", "-1", "0", "not a scale"] {
            choose_scale(&mut s, value);
            assert!(s.staged().is_empty(), "{value} staged something");
        }
        for value in ["1920x1080@NaN", "1920x1080@inf", "1920x1080@-60"] {
            s.custom = TextEdit::new(value);
            custom_pressed(&mut s);
            assert!(s.staged().is_empty(), "{value} staged something");
        }
    }

    #[test]
    fn position_and_custom_mode_inputs_validate_before_staging() {
        let mut s = fixture_state();
        s.pos_x = TextEdit::new("1280");
        s.pos_y = TextEdit::new("-256");
        position_pressed(&mut s);
        assert_eq!(
            staged_for(&s, "DP-1"),
            vec![Change::Position { x: 1280, y: -256 }]
        );
        s.pending.clear();
        s.pos_x = TextEdit::new("left");
        position_pressed(&mut s);
        assert!(s.staged().is_empty());
        assert_eq!(s.status, "Invalid position");
        s.custom = TextEdit::new("2048x1152@75");
        custom_pressed(&mut s);
        assert_eq!(
            staged_for(&s, "DP-1"),
            vec![Change::CustomMode {
                width: 2048,
                height: 1152,
                refresh: Some(75.0)
            }]
        );
        s.pending.clear();
        s.custom = TextEdit::new("2048x");
        custom_pressed(&mut s);
        assert!(s.staged().is_empty());
        assert!(s.status.contains("Invalid custom mode"));
    }

    #[test]
    fn turning_off_the_last_display_is_asked_for_at_apply_time() {
        let mut s = fixture_state();
        // Two displays are on: staging off is silent.
        toggle_enabled(&mut s);
        assert_eq!(staged_for(&s, "DP-1"), vec![Change::Off]);
        assert!(s.dialog.is_none(), "staging never asks");
        assert!(s.busy.is_none());
        // With one display left, staging still does not ask — Apply does.
        let mut outputs = s.outputs.clone().unwrap();
        outputs[0].enabled = false;
        outputs[0].position = None;
        install(&mut s, outputs, true);
        s.pending.clear();
        toggle_enabled(&mut s);
        assert!(s.dialog.is_none(), "the switch only stages");
        apply_pressed(&mut s);
        assert!(
            matches!(&s.dialog, Some(Panel::ConfirmOff { names, after }) if names == "DP-1" && *after == AfterApply::Stay)
        );
        assert!(s.busy.is_none(), "nothing runs until the confirmation");
        // Confirming runs the batch that asked for it; the demo scene takes it as applied.
        confirm_off(&mut s, AfterApply::Stay);
        assert!(s.pending.is_empty(), "the staged edits were handed over");
        assert!(
            matches!(s.dialog, Some(Panel::Keep)),
            "and the countdown starts"
        );
    }

    #[test]
    fn a_drag_stages_the_new_position_until_apply_runs_it() {
        let mut rt = runtime(fixture_state());
        rt.frame(0.0);
        rt.frame(0.1);
        let (x, y) = rt.find("output-eDP-1").unwrap();
        rt.pointer_down(x, y);
        rt.frame(0.01);
        assert_eq!(rt.state.selected.as_deref(), Some("eDP-1"));
        let scale = map_layout(&rt.state.effective_outputs(), rt.state.map_size).scale;
        let dx = (300.0 * scale) as f32;
        rt.pointer_move(x + dx, y);
        rt.frame(0.01);
        assert!(rt.state.drag.as_ref().unwrap().moved);
        rt.pointer_up(x + dx, y);
        rt.frame(0.01);
        assert!(
            rt.state.busy.is_none(),
            "a drag stages the move; it does not apply it"
        );
        assert!(matches!(
            staged_for(&rt.state, "eDP-1").as_slice(),
            [Change::Position { .. }]
        ));
        // Apply is what hands the staged move over.
        apply_pressed(&mut rt.state);
        assert!(matches!(rt.state.dialog, Some(Panel::Keep)));
        assert!(staged_for(&rt.state, "eDP-1").is_empty());
    }

    #[test]
    fn the_fixture_scene_lays_out_map_cards_and_settings() {
        let mut rt = runtime(fixture_state());
        rt.frame(0.0);
        assert!(
            rt.find("output-eDP-1").is_some(),
            "the laptop is on the map"
        );
        assert!(
            rt.find("output-DP-1").is_some(),
            "the docked display is on the map"
        );
        assert!(rt.find("output-HDMI-A-1").is_none(), "the off TV is not");
        assert!(
            rt.find("display-select-trigger").is_some(),
            "one dropdown lists every connected display"
        );
        assert!(rt.find("chip-HDMI-A-1").is_none(), "and no chip does");
        assert!(rt.find("footer").is_some(), "the bottom bar is there");
        assert!(rt.find("ok").is_some() && rt.find("apply").is_some());
        assert!(rt.find("row-enabled").is_some());
        assert!(rt.find("row-mode").is_some());
        assert!(rt.find("row-transform").is_some());
        assert!(rt.find("row-scale").is_some());
        assert!(
            rt.find("row-adaptive-sync").is_some(),
            "DP-1 reports adaptive sync"
        );
        assert!(rt.find("row-position").is_some());
        assert!(
            rt.find("row-custom").is_none(),
            "no custom row while a listed mode is current"
        );
        // The disabled display selected: its position row is disabled.
        rt.update(|s: &mut State, _| select_output(s, "HDMI-A-1"));
        rt.frame(1.0 / 60.0);
        assert!(rt.find("display-select-trigger").is_some());
        assert!(rt.find("row-position").is_some());
    }

    #[test]
    fn staged_edits_tint_the_map_and_gate_the_footer() {
        let mut rt = runtime(fixture_state());
        rt.frame(0.0);
        assert!(
            rt.elements()
                .iter()
                .any(|e| e.text.as_deref() == Some(FOOTNOTE)),
            "the footer carries the footnote while nothing is staged"
        );
        assert!(rt.find("revert").is_some(), "the header offers Revert");
        rt.update(|s: &mut State, _| choose_scale(s, "1.5"));
        rt.frame(1.0 / 60.0);
        assert!(rt.state.dirty());
        assert!(
            rt.elements()
                .iter()
                .any(|e| e.text.as_deref().is_some_and(|t| t.starts_with("Staged:"))),
            "the footer names what is staged"
        );
        assert!(
            rt.state.has_pending("DP-1"),
            "the map's card for a staged display is marked"
        );
        // Revert throws the drafts away and nothing reaches the compositor.
        rt.update(|s: &mut State, _| discard_pressed(s));
        assert!(!rt.state.dirty());
        assert!(rt.state.busy.is_none());
    }

    #[test]
    fn apply_opens_the_keep_countdown_and_the_deadline_restores_the_snapshot() {
        let mut rt = runtime(fixture_state());
        rt.update(|s: &mut State, _| choose_scale(s, "1.5"));
        assert!(rt.state.dirty(), "the drafts are staged, nothing applied");
        assert!(rt.state.keep.is_none());
        rt.update(|s: &mut State, _| apply_pressed(s));
        assert!(matches!(rt.state.dialog, Some(Panel::Keep)));
        assert!(rt.state.keep.is_some());
        assert!(staged_for(&rt.state, "DP-1").is_empty(), "applied");
        // The first tick arms the deadline from the remaining count.
        rt.update(|s: &mut State, tx| {
            poll(s, 200.0, tx);
        });
        let deadline = rt.state.keep.as_ref().unwrap().deadline.unwrap();
        assert!((deadline - (200.0 + KEEP_SECONDS as f64)).abs() < 1e-9);
        assert_eq!(rt.state.keep.as_ref().unwrap().remaining, KEEP_SECONDS);
        // One second later the counter comes down, and at the deadline it reverts.
        rt.update(|s: &mut State, tx| {
            poll(s, 201.0, tx);
        });
        assert_eq!(rt.state.keep.as_ref().unwrap().remaining, KEEP_SECONDS - 1);
        rt.update(|s: &mut State, tx| {
            poll(s, deadline + 0.5, tx);
        });
        assert!(rt.state.keep.is_none(), "the countdown ran out");
        assert!(rt.state.dialog.is_none(), "the dialog is gone with it");
        assert!(
            rt.state.status.contains("Reverted"),
            "the snapshot came back: {}",
            rt.state.status
        );
    }

    #[test]
    fn keeping_the_configuration_keeps_it_and_leaves_apply_open() {
        let mut rt = runtime(fixture_state());
        rt.update(|s: &mut State, _| choose_scale(s, "1.5"));
        rt.update(|s: &mut State, _| apply_pressed(s));
        assert!(matches!(rt.state.dialog, Some(Panel::Keep)));
        assert_eq!(
            rt.state.after_apply,
            Some(AfterApply::Stay),
            "Apply asked to stay open"
        );
        rt.update(|s: &mut State, tx| keep_pressed(s, tx));
        assert!(rt.state.keep.is_none());
        assert!(rt.state.dialog.is_none());
        assert_eq!(rt.state.status, "Kept");
        assert_eq!(rt.state.after_apply, None, "so nothing is left to close");
    }

    #[test]
    fn footer_actions_gate_on_dirty_and_busy_state() {
        let mut rt = runtime(fixture_state());
        // Clean: Apply runs nothing.
        rt.update(|s: &mut State, _| apply_pressed(s));
        assert!(rt.state.busy.is_none() && rt.state.dialog.is_none());
        rt.update(|s: &mut State, tx| cancel_pressed(s, tx));
        assert!(rt.state.busy.is_none(), "a clean Cancel never applies");
        // Dirty: Apply runs the batch and the countdown holds every control.
        rt.update(|s: &mut State, _| choose_scale(s, "1.5"));
        rt.update(|s: &mut State, _| apply_pressed(s));
        assert!(matches!(rt.state.dialog, Some(Panel::Keep)));
        assert!(!rt.state.available(), "the countdown holds the controls");
        rt.update(|s: &mut State, _| apply_pressed(s));
        assert!(
            matches!(rt.state.dialog, Some(Panel::Keep)),
            "Apply does nothing while the countdown runs"
        );
        // Keeping, then discarding, returns to the clean state.
        rt.update(|s: &mut State, tx| keep_pressed(s, tx));
        rt.update(|s: &mut State, _| choose_scale(s, "1.75"));
        assert!(rt.state.dirty());
        rt.update(|s: &mut State, _| discard_pressed(s));
        assert!(!rt.state.dirty());
        rt.update(|s: &mut State, _| apply_pressed(s));
        assert!(rt.state.busy.is_none() && rt.state.dialog.is_none());
    }

    #[test]
    fn custom_modes_and_disabled_outputs_shape_the_panel() {
        let mut s = fixture_state();
        // A custom mode: the row shows and the mode select says so.
        let mut outputs = s.outputs.clone().unwrap();
        outputs[1].modes.clear();
        install(&mut s, outputs, true);
        assert!(
            s.custom_open,
            "an output running a custom mode shows the row"
        );
        let mut rt = runtime(s);
        rt.frame(0.0);
        assert!(rt.find("row-custom").is_some());
        // Every display off: the map says so, and the one dropdown still lists them all.
        let mut s = fixture_state();
        let mut outputs = s.outputs.clone().unwrap();
        for o in &mut outputs {
            o.enabled = false;
            o.position = None;
        }
        install(&mut s, outputs, true);
        let mut rt = runtime(s);
        rt.frame(0.0);
        assert!(rt.find("display-select-trigger").is_some());
        assert!(rt.find("chip-eDP-1").is_none());
        assert!(rt.find("chip-DP-1").is_none());
        assert!(rt.find("chip-HDMI-A-1").is_none());
        let labels: Vec<String> = rt
            .state
            .outputs
            .as_ref()
            .unwrap()
            .iter()
            .map(picker_label)
            .collect();
        assert_eq!(
            labels,
            [
                "eDP-1 — Built-in display (off)",
                "DP-1 — Dell D24 (off)",
                "HDMI-A-1 — Living room TV (off)"
            ],
            "one entry per connected display, whatever state it is in"
        );
    }

    #[test]
    fn map_layout_scales_and_centers_the_enabled_outputs() {
        let outputs = parse(SAMPLE).unwrap();
        // eDP-1: 1280×800 logical at (0,0); DP-1: 1920×1080 rotated at
        // (1280,0) → 1080×1920. Bounds: 2360 × 1920.
        let layout = map_layout(&outputs, [600.0, MAP_HEIGHT]);
        assert!((layout.scale - (MAP_HEIGHT as f64 - 28.0) / 1920.0).abs() < 1e-9);
        let (x, _) = layout.point(0, 0);
        let (right, _) = layout.point(2360, 0);
        assert!(((right - x) as f64 - 2360.0 * layout.scale).abs() < 1e-4);
        // The whole arrangement is centered horizontally.
        let margin = x - 0.0;
        assert!((margin as f64 - (600.0 - 2360.0 * layout.scale) / 2.0).abs() < 1e-4);
    }

    #[test]
    fn the_watcher_only_silently_reloads_loaded_non_demo_state() {
        let mut s = fixture_state();
        s.demo = false;
        let mut rt = runtime(s);
        rt.update(|s: &mut State, tx| {
            s.watch_due = Some(90.0);
            poll(s, 100.0, tx);
        });
        assert_eq!(rt.state.attempt, 1, "a silent reload started");
        // While busy, the due check defers instead of stacking reloads.
        rt.update(|s: &mut State, tx| {
            s.busy = Some(vec![("eDP-1".into(), vec![Change::On])]);
            s.watch_due = Some(200.0);
            poll(s, 300.0, tx);
            assert!(s.reload_pending, "the reload waits for the busy change");
        });
        rt.update(|s: &mut State, tx| {
            s.busy = None;
            poll(s, 301.0, tx);
        });
        assert_eq!(rt.state.attempt, 2, "the deferred reload ran once free");
        // Staged edits defer it too: a re-read would re-seed the fields from the compositor
        // and the drafts would be lost from view.
        rt.update(|s: &mut State, tx| {
            choose_scale(s, "1.5");
            s.watch_due = Some(400.0);
            poll(s, 500.0, tx);
            assert!(
                s.reload_pending && s.dirty(),
                "the reload waits for the drafts"
            );
        });
        rt.update(|s: &mut State, tx| {
            s.pending.clear();
            poll(s, 501.0, tx);
        });
        assert_eq!(
            rt.state.attempt, 3,
            "the deferred reload ran once the drafts were gone"
        );
        // A demo scene never reloads.
        let mut rt = runtime(fixture_state());
        rt.update(|s: &mut State, tx| {
            s.watch_due = Some(90.0);
            poll(s, 100.0, tx);
        });
        assert_eq!(rt.state.attempt, 0);
    }

    #[test]
    fn apply_results_fence_by_attempt_and_refresh_the_inputs() {
        let mut s = fixture_state();
        s.demo = false;
        s.attempt = 7;
        s.busy = Some(vec![("DP-1".into(), vec![Change::Scale(1.25)])]);
        s.pos_x = TextEdit::new("999");
        let batch = vec![("DP-1".to_string(), vec![Change::Scale(1.25)])];
        let snapshot = s.outputs.clone().unwrap();
        let fresh = parse(SAMPLE).unwrap();
        let mut rt = runtime(s);
        rt.update(|s: &mut State, tx| {
            // A stale result is dropped outright.
            apply_event(
                s,
                UiEvent::Applied {
                    attempt: 6,
                    batch: batch.clone(),
                    result: Ok(()),
                    fresh: Ok(fresh.clone()),
                    snapshot: snapshot.clone(),
                },
                tx,
            );
        });
        assert!(rt.state.busy.is_some(), "a stale event changes nothing");
        assert!(rt.state.keep.is_none(), "and starts no countdown");
        rt.update(|s: &mut State, tx| {
            apply_event(
                s,
                UiEvent::Applied {
                    attempt: 7,
                    batch: batch.clone(),
                    result: Ok(()),
                    fresh: Ok(fresh.clone()),
                    snapshot: snapshot.clone(),
                },
                tx,
            );
        });
        assert!(rt.state.busy.is_none());
        assert_eq!(
            rt.state.pos_x.text, "1280",
            "the position fields refresh from the read-back"
        );
        assert_eq!(rt.state.status, "Applied: DP-1: scale 1.25");
        assert!(rt.state.keep.is_some(), "the countdown starts");
        assert!(matches!(rt.state.dialog, Some(Panel::Keep)));
        assert!(rt.state.pending.is_empty(), "applied drafts are dropped");
        // A failed run keeps the drafts and reports through the dialog.
        let mode = Mode {
            width: 4096,
            height: 2160,
            refresh: Some(120.0),
            preferred: false,
            current: false,
        };
        rt.update(|s: &mut State, tx| {
            s.keep = None;
            s.dialog = None;
            s.attempt = 8;
            s.busy = Some(vec![("DP-1".into(), vec![Change::Mode(mode)])]);
            let mut draft = Draft::of(s.output("DP-1").unwrap());
            draft.scale = 1.5;
            s.pending.insert("DP-1".into(), draft);
            apply_event(
                s,
                UiEvent::Applied {
                    attempt: 8,
                    batch: vec![("DP-1".to_string(), vec![Change::Mode(mode)])],
                    result: Err("unknown mode: 4096x2160@120Hz".into()),
                    fresh: Ok(fresh),
                    snapshot,
                },
                tx,
            );
        });
        assert!(matches!(rt.state.dialog, Some(Panel::Error(_))));
        assert_eq!(rt.state.status, "Failed");
        assert!(rt.state.keep.is_none(), "no countdown for a failed run");
        assert!(
            rt.state.dirty(),
            "the rejected change is still staged for another try"
        );
    }

    #[test]
    fn load_failures_show_the_error_and_retry_starts_a_fresh_query() {
        let mut rt = runtime(State::default());
        rt.update(|s: &mut State, tx| {
            apply_event(
                s,
                UiEvent::Loaded {
                    attempt: 0,
                    result: Err("failed to connect to display".into()),
                    silent: false,
                },
                tx,
            );
        });
        assert!(rt.state.load_error.is_some());
        rt.frame(0.0);
        assert!(rt.find("retry").is_some(), "the load error offers a retry");
        rt.update(|s: &mut State, _| retry_load(s));
        assert!(rt.state.load_error.is_none());
        assert_eq!(rt.state.attempt, 1, "retry started a new query");
    }
}
