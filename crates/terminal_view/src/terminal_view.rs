mod particles;
mod particles_element;
mod persistence;
mod screensaver_ticker;
pub mod terminal_element;
pub mod terminal_panel;
mod terminal_path_like_target;
pub mod terminal_scrollbar;

use editor::{
    Editor, EditorSettings, actions::SelectAll, blink_manager::BlinkManager,
    ui_scrollbar_settings_from_raw,
};
use gpui::{
    Action, AnyElement, App, ClipboardEntry, DismissEvent, Entity,
    EventEmitter, ExternalPaths, FocusHandle, Focusable, Font, KeyContext, KeyDownEvent,
    Keystroke, MouseButton, MouseDownEvent, Pixels, Point, Render, ScrollWheelEvent, Styled,
    Subscription, Task, WeakEntity, actions, anchored, deferred, div,
};
use itertools::Itertools;
use menu;
use persistence::TerminalDb;
use project::{Project, ProjectEntryId, search::SearchQuery};
use schemars::JsonSchema;
use serde::Deserialize;
use settings::{Settings, SettingsStore, TerminalBell, TerminalBlink, WorkingDirectory};
use std::{
    any::Any,
    cmp,
    ops::{Range, RangeInclusive},
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};
use task::TaskId;
use terminal::{
    Clear, Copy, Event, HoveredWord, MaybeNavigationTarget, Paste, PasteText, ScrollLineDown,
    ScrollLineUp, ScrollPageDown, ScrollPageUp, ScrollToBottom, ScrollToTop, ShowCharacterPalette,
    TaskState, TaskStatus, Terminal, TerminalBounds, ToggleViMode,
    alacritty_terminal::{
        index::Point as AlacPoint,
        term::{TermMode, point_to_viewport, search::RegexSearch},
    },
    terminal_settings::{CursorShape, TerminalSettings},
};
use terminal_element::TerminalElement;
use terminal_panel::TerminalPanel;
use terminal_path_like_target::{hover_path_like_target, open_path_like_target};
use terminal_scrollbar::TerminalScrollHandle;
use theme::ActiveTheme;
use ui::{
    ContextMenu, Divider, ScrollAxes, Scrollbars, Tooltip, WithScrollbar,
    prelude::*,
    scrollbars::{self, ScrollbarVisibility},
};
use util::ResultExt;
use workspace::{
    CloseActiveItem, DraggedSelection, DraggedTab, ItemHandle, NewCenterTerminal, NewTerminal,
    Pane, ToolbarItemLocation, Workspace, WorkspaceId, delete_unloaded_items,
    item::{
        HighlightedText, Item, ItemEvent, SerializableItem, TabContentParams, TabTooltipContent,
    },
    register_serializable_item,
    searchable::{
        Direction, SearchEvent, SearchOptions, SearchToken, SearchableItem, SearchableItemHandle,
    },
};
use zed_actions::{agent::AddSelectionToThread, assistant::InlineAssist};

struct ImeState {
    marked_text: String,
}

const CURSOR_BLINK_INTERVAL: Duration = Duration::from_millis(500);

/// Event to transmit the scroll from the element to the view
#[derive(Clone, Debug, PartialEq)]
pub struct ScrollTerminal(pub i32);

/// Sends the specified text directly to the terminal.
#[derive(Clone, Debug, Default, Deserialize, JsonSchema, PartialEq, Action)]
#[action(namespace = terminal)]
pub struct SendText(String);

/// Sends a keystroke sequence to the terminal.
#[derive(Clone, Debug, Default, Deserialize, JsonSchema, PartialEq, Action)]
#[action(namespace = terminal)]
pub struct SendKeystroke(String);

actions!(
    terminal,
    [
        /// Reruns the last executed task in the terminal.
        RerunTask,
    ]
);

/// Renames the terminal tab.
#[derive(Clone, Debug, Default, Deserialize, JsonSchema, PartialEq, Action)]
#[action(namespace = terminal)]
pub struct RenameTerminal;

pub fn init(cx: &mut App) {
    terminal_panel::init(cx);

    register_serializable_item::<TerminalView>(cx);

    cx.observe_new(|workspace: &mut Workspace, _window, _cx| {
        workspace.register_action(TerminalView::deploy);
    })
    .detach();
}

pub struct BlockProperties {
    pub height: u8,
    pub render: Box<dyn Send + Fn(&mut BlockContext) -> AnyElement>,
}

pub struct BlockContext<'a, 'b> {
    pub window: &'a mut Window,
    pub context: &'b mut App,
    pub dimensions: TerminalBounds,
}

///A terminal view, maintains the PTY's file handles and communicates with the terminal
pub struct TerminalView {
    terminal: Entity<Terminal>,
    workspace: WeakEntity<Workspace>,
    project: WeakEntity<Project>,
    focus_handle: FocusHandle,
    //Currently using iTerm bell, show bell emoji in tab until input is received
    has_bell: bool,
    last_bell_sound_at: Option<Instant>,
    context_menu: Option<(Entity<ContextMenu>, Point<Pixels>, Subscription)>,
    cursor_shape: CursorShape,
    blink_manager: Entity<BlinkManager>,
    mode: TerminalMode,
    blinking_terminal_enabled: bool,
    needs_serialize: bool,
    custom_title: Option<String>,
    hover: Option<HoverTarget>,
    hover_tooltip_update: Task<()>,
    workspace_id: Option<WorkspaceId>,
    show_breadcrumbs: bool,
    block_below_cursor: Option<Rc<BlockProperties>>,
    scroll_top: Pixels,
    scroll_handle: TerminalScrollHandle,
    ime_state: Option<ImeState>,
    self_handle: WeakEntity<Self>,
    rename_editor: Option<Entity<Editor>>,
    rename_editor_subscription: Option<Subscription>,
    _subscriptions: Vec<Subscription>,
    _terminal_subscriptions: Vec<Subscription>,
    pub agent_icon: Option<ui::IconName>,
    pub agent_name: Option<String>,
    has_had_input: bool,
    last_activity: Instant,
    idle_timer: Task<()>,
    screensaver: Option<particles::Particles>,
    window_active: bool,
    visibility_cache: bool,
    ticker_handle: Option<screensaver_ticker::TickerHandle>,
    // Agent attention detection (only active when `agent_icon` is set).
    // `turn_active` tracks "a submitted turn is in progress" and is
    // deliberately independent of focus/visibility: glancing at a working
    // agent must not stop its completion from being detected later.
    turn_active: bool,
    turn_first_output_at: Option<Instant>,
    turn_last_output_at: Option<Instant>,
    attention_pending: bool,
    agent_quiet_timer: Task<()>,
    last_pty_fingerprint: u64,
    last_user_input: Instant,
    last_attention_at: Option<Instant>,
}

#[derive(Default, Clone)]
pub enum TerminalMode {
    #[default]
    Standalone,
    Embedded {
        max_lines_when_unfocused: Option<usize>,
    },
}

#[derive(Clone)]
pub enum ContentMode {
    Scrollable,
    Inline {
        displayed_lines: usize,
        total_lines: usize,
    },
}

impl ContentMode {
    pub fn is_limited(&self) -> bool {
        match self {
            ContentMode::Scrollable => false,
            ContentMode::Inline {
                displayed_lines,
                total_lines,
            } => displayed_lines < total_lines,
        }
    }

    pub fn is_scrollable(&self) -> bool {
        matches!(self, ContentMode::Scrollable)
    }
}

#[derive(Debug)]
#[cfg_attr(test, derive(Clone, Eq, PartialEq))]
struct HoverTarget {
    tooltip: String,
    hovered_word: HoveredWord,
}

/// Why an AI agent terminal is requesting the user's attention.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentAttentionReason {
    /// The agent rang the terminal bell (BEL) — it finished a turn or is
    /// blocked on a prompt, and asked for attention explicitly.
    Bell,
    /// The agent's output went quiet after a burst of activity — it most
    /// likely finished its turn or is waiting for input.
    WentQuiet,
}

/// Emitted by agent terminals (see [`TerminalView::agent_icon`]) so the AI
/// terminal panel can surface notifications. Detection lives here because the
/// view owns the input/output/focus signals; delivery policy (toast vs OS
/// notification, watching checks) lives in the panel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentAttentionEvent {
    Requested { reason: AgentAttentionReason },
    Cleared,
}

impl EventEmitter<Event> for TerminalView {}
impl EventEmitter<ItemEvent> for TerminalView {}
impl EventEmitter<SearchEvent> for TerminalView {}
impl EventEmitter<AgentAttentionEvent> for TerminalView {}

impl Focusable for TerminalView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl TerminalView {
    ///Create a new Terminal in the current working directory or the user's home directory
    pub fn deploy(
        workspace: &mut Workspace,
        action: &NewCenterTerminal,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        let local = action.local;
        let working_directory = default_working_directory(workspace, cx);
        TerminalPanel::add_center_terminal(workspace, window, cx, move |project, cx| {
            if local {
                project.create_local_terminal(cx)
            } else {
                project.create_terminal_shell(working_directory, cx)
            }
        })
        .detach_and_log_err(cx);
    }

    pub fn new(
        terminal: Entity<Terminal>,
        workspace: WeakEntity<Workspace>,
        workspace_id: Option<WorkspaceId>,
        project: WeakEntity<Project>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let workspace_handle = workspace.clone();
        let terminal_subscriptions =
            subscribe_for_terminal_events(&terminal, workspace, window, cx);

        let focus_handle = cx.focus_handle();
        let focus_in = cx.on_focus_in(&focus_handle, window, |terminal_view, window, cx| {
            terminal_view.focus_in(window, cx);
        });
        let focus_out = cx.on_focus_out(
            &focus_handle,
            window,
            |terminal_view, _event, window, cx| {
                terminal_view.focus_out(window, cx);
            },
        );
        let cursor_shape = TerminalSettings::get_global(cx).cursor_shape;

        let scroll_handle = TerminalScrollHandle::new(terminal.read(cx));

        let blink_manager = cx.new(|cx| {
            BlinkManager::new(
                CURSOR_BLINK_INTERVAL,
                |cx| {
                    !matches!(
                        TerminalSettings::get_global(cx).blinking,
                        TerminalBlink::Off
                    )
                },
                cx,
            )
        });

        let window_active = window.is_window_active();
        let activation_subscription =
            cx.observe_window_activation(window, |this, window, cx| {
                this.window_active = window.is_window_active();
                this.recompute_visibility_cache(cx);
                if !this.window_active && this.screensaver.is_some() {
                    this.deregister_from_ticker(cx);
                } else if this.window_active
                    && this.screensaver.is_some()
                    && this.ticker_handle.is_none()
                {
                    this.reregister_with_ticker(cx);
                }
            });

        cx.spawn(async move |this, cx| {
            this.update(cx, |this, cx| this.arm_idle_timer(cx)).ok();
        })
        .detach();

        let subscriptions = vec![
            focus_in,
            focus_out,
            cx.observe(&blink_manager, |_, _, cx| cx.notify()),
            cx.observe_global::<SettingsStore>(Self::settings_changed),
            activation_subscription,
        ];

        Self {
            terminal,
            workspace: workspace_handle,
            project,
            has_bell: false,
            last_bell_sound_at: None,
            focus_handle,
            context_menu: None,
            cursor_shape,
            blink_manager,
            blinking_terminal_enabled: false,
            hover: None,
            hover_tooltip_update: Task::ready(()),
            mode: TerminalMode::Standalone,
            workspace_id,
            show_breadcrumbs: TerminalSettings::get_global(cx).toolbar.breadcrumbs,
            block_below_cursor: None,
            scroll_top: Pixels::ZERO,
            scroll_handle,
            needs_serialize: false,
            custom_title: None,
            ime_state: None,
            self_handle: cx.entity().downgrade(),
            rename_editor: None,
            rename_editor_subscription: None,
            _subscriptions: subscriptions,
            _terminal_subscriptions: terminal_subscriptions,
            agent_icon: None,
            agent_name: None,
            has_had_input: false,
            last_activity: Instant::now(),
            idle_timer: Task::ready(()),
            screensaver: None,
            window_active,
            visibility_cache: false,
            ticker_handle: None,
            turn_active: false,
            turn_first_output_at: None,
            turn_last_output_at: None,
            attention_pending: false,
            agent_quiet_timer: Task::ready(()),
            last_pty_fingerprint: 0,
            // Start "long ago" so the very first PTY wakeup isn't mistaken
            // for the echo of a phantom keystroke.
            last_user_input: Instant::now() - Duration::from_secs(60),
            last_attention_at: None,
        }
    }

    /// Enable 'embedded' mode where the terminal displays the full content with an optional limit of lines.
    pub fn set_embedded_mode(
        &mut self,
        max_lines_when_unfocused: Option<usize>,
        cx: &mut Context<Self>,
    ) {
        self.mode = TerminalMode::Embedded {
            max_lines_when_unfocused,
        };
        cx.notify();
    }

    const MAX_EMBEDDED_LINES: usize = 1_000;

    /// Returns the current `ContentMode` depending on the set `TerminalMode` and the current number of lines
    ///
    /// Note: Even in embedded mode, the terminal will fallback to scrollable when its content exceeds `MAX_EMBEDDED_LINES`
    pub fn content_mode(&self, window: &Window, cx: &App) -> ContentMode {
        match &self.mode {
            TerminalMode::Standalone => ContentMode::Scrollable,
            TerminalMode::Embedded {
                max_lines_when_unfocused,
            } => {
                let total_lines = self.terminal.read(cx).total_lines();

                if total_lines > Self::MAX_EMBEDDED_LINES {
                    ContentMode::Scrollable
                } else {
                    let mut displayed_lines = total_lines;

                    if !self.focus_handle.is_focused(window)
                        && let Some(max_lines) = max_lines_when_unfocused
                    {
                        displayed_lines = displayed_lines.min(*max_lines)
                    }

                    ContentMode::Inline {
                        displayed_lines,
                        total_lines,
                    }
                }
            }
        }
    }

    /// Sets the marked (pre-edit) text from the IME.
    pub(crate) fn set_marked_text(&mut self, text: String, cx: &mut Context<Self>) {
        if text.is_empty() {
            return self.clear_marked_text(cx);
        }
        self.ime_state = Some(ImeState { marked_text: text });
        cx.notify();
    }

    /// Gets the current marked range (UTF-16).
    pub(crate) fn marked_text_range(&self) -> Option<Range<usize>> {
        self.ime_state
            .as_ref()
            .map(|state| 0..state.marked_text.encode_utf16().count())
    }

    /// Clears the marked (pre-edit) text state.
    pub(crate) fn clear_marked_text(&mut self, cx: &mut Context<Self>) {
        if self.ime_state.is_some() {
            self.ime_state = None;
            cx.notify();
        }
    }

    /// Commits (sends) the given text to the PTY. Called by InputHandler::replace_text_in_range.
    pub(crate) fn commit_text(&mut self, text: &str, cx: &mut Context<Self>) {
        if self.intercept_for_screensaver(cx) {
            return;
        }
        if !text.is_empty() {
            self.terminal.update(cx, |term, _| {
                term.input(text.to_string().into_bytes());
            });
        }
    }

    pub(crate) fn terminal_bounds(&self, cx: &App) -> TerminalBounds {
        self.terminal.read(cx).last_content().terminal_bounds
    }

    pub fn entity(&self) -> &Entity<Terminal> {
        &self.terminal
    }

    pub(crate) fn mode(&self) -> &TerminalMode {
        &self.mode
    }

    pub(crate) fn screensaver(&self) -> Option<&particles::Particles> {
        self.screensaver.as_ref()
    }

    pub(crate) fn screensaver_mut(&mut self) -> Option<&mut particles::Particles> {
        self.screensaver.as_mut()
    }

    pub(crate) fn is_visible_for_screensaver_cached(&self) -> bool {
        self.visibility_cache && self.window_active
    }

    fn pane_visibility(&self, cx: &App) -> (bool, bool) {
        let Some(self_handle) = self.self_handle.upgrade() else {
            return (false, false);
        };
        let Some(workspace) = self.workspace.upgrade() else {
            return (false, false);
        };
        let workspace = workspace.read(cx);
        let Some(parent_pane) = workspace.pane_for(&self_handle) else {
            return (false, false);
        };
        let in_center = workspace.panes().iter().any(|pane| pane == &parent_pane);
        let is_active = parent_pane
            .read(cx)
            .active_item()
            .map(|item| item.item_id())
            == Some(self_handle.item_id());
        (in_center, is_active)
    }

    fn recompute_visibility_cache(&mut self, cx: &App) {
        let (in_center, is_active) = self.pane_visibility(cx);
        self.visibility_cache = in_center && is_active;
    }

    fn deregister_from_ticker(&mut self, cx: &mut App) {
        if let Some(handle) = self.ticker_handle.take() {
            screensaver_ticker::unregister(handle.view_id(), cx);
        }
    }

    fn reregister_with_ticker(&mut self, cx: &mut Context<Self>) {
        // Defensive: deregister any existing handle so a stale entry can't
        // outlive this call and leak a registry slot until the next sweep.
        self.deregister_from_ticker(cx);
        let weak = cx.entity().downgrade();
        let fps = TerminalSettings::get_global(cx).screensaver.fps;
        self.ticker_handle = screensaver_ticker::register(weak, fps, cx);
    }

    pub(crate) fn bump_activity(&mut self, cx: &mut Context<Self>) {
        let now = Instant::now();
        if now.duration_since(self.last_activity) < Duration::from_millis(250) {
            return;
        }
        self.last_activity = now;
        if self.screensaver.is_some() {
            self.dismiss_screensaver(cx);
        }
        self.arm_idle_timer(cx);
    }

    /// Called from every keyboard input path. Flips `has_had_input`, which
    /// `terminal_panel` reads to suppress startup-only affordances until the
    /// user has actually interacted with the terminal. Also anchors the
    /// agent-output suppression window (PTY echoes of the user's typing must
    /// not count as agent activity) and acknowledges any pending agent
    /// attention — the user is interacting with this terminal, so they have
    /// seen whatever the agent wanted them to see.
    fn note_user_input(&mut self, cx: &mut Context<Self>) {
        self.has_had_input = true;
        self.last_user_input = Instant::now();
        self.clear_agent_attention(cx);
    }

    fn is_agent_terminal(&self) -> bool {
        self.agent_icon.is_some()
    }

    /// The user submitted something to the agent (Enter, or pasted/sent text
    /// containing a newline). Starts turn tracking so the quiet-output
    /// fallback can detect the turn's completion.
    fn note_agent_submit(&mut self, cx: &mut Context<Self>) {
        if !self.is_agent_terminal() {
            return;
        }
        self.turn_active = true;
        self.turn_first_output_at = None;
        self.turn_last_output_at = None;
        self.clear_agent_attention(cx);
    }

    /// The agent rang the terminal bell — an explicit request for attention
    /// (turn finished, or blocked on a permission prompt).
    fn note_agent_bell(&mut self, cx: &mut Context<Self>) {
        if !self.is_agent_terminal() {
            return;
        }
        self.turn_active = false;
        self.agent_quiet_timer = Task::ready(());
        self.raise_agent_attention(AgentAttentionReason::Bell, cx);
    }

    /// The agent emitted a desktop-notification escape (OSC 9 / OSC 777) — a
    /// deterministic, explicit request for attention. Handled like the bell:
    /// the turn is over (or paused for input), so stop quiet-detection and
    /// raise attention immediately. Classified as `Bell` because delivery is
    /// identical; the escape's message is neutral and not surfaced.
    fn note_agent_notification(&mut self, cx: &mut Context<Self>) {
        if !self.is_agent_terminal() {
            return;
        }
        self.turn_active = false;
        self.agent_quiet_timer = Task::ready(());
        self.raise_agent_attention(AgentAttentionReason::Bell, cx);
    }

    /// Called on every PTY wakeup (and, with `force`, on OSC title changes)
    /// for agent terminals. Decides whether the wakeup represents genuine
    /// agent output and, if so, keeps the quiet-detection timer armed.
    ///
    /// Three suppression rules (ported from the removed activity-animation
    /// detection, commit a017269d1c) cover wakeups that are NOT agent work:
    ///
    /// * The content fingerprint must change — cursor-blink toggles and
    ///   no-op repaints leave it stable.
    /// * Output within `USER_INPUT_SUPPRESS_WINDOW` of a keystroke (or focus
    ///   change, see `note_agent_focus_change`) is treated as an echo/redraw
    ///   of the user's action, not agent output.
    /// * Output within `RESIZE_SUPPRESS_WINDOW` of a resize is the agent's
    ///   SIGWINCH repaint.
    fn note_agent_output(&mut self, force: bool, cx: &mut Context<Self>) {
        if !self.is_agent_terminal() || !self.turn_active {
            return;
        }
        const USER_INPUT_SUPPRESS_WINDOW: Duration = Duration::from_millis(500);
        const RESIZE_SUPPRESS_WINDOW: Duration = Duration::from_millis(500);

        let new_fingerprint = self.terminal.read(cx).pty_activity_fingerprint();
        let changed = new_fingerprint != self.last_pty_fingerprint;
        // Always advance the baseline so that once suppression lifts, the
        // next genuine agent burst is recognized as new rather than as a
        // delta against pre-input state.
        self.last_pty_fingerprint = new_fingerprint;
        if !changed && !force {
            return;
        }
        if !self.has_had_input {
            return;
        }
        let input_suppressed = self.last_user_input.elapsed() < USER_INPUT_SUPPRESS_WINDOW;
        let resize_suppressed =
            self.terminal.read(cx).last_resize_at().elapsed() < RESIZE_SUPPRESS_WINDOW;
        if input_suppressed || resize_suppressed {
            // Inside a suppression window we can't tell echo from genuine
            // streaming output (they arrive through the same path). Don't
            // record new output from here, but keep the quiet timer alive so
            // a long stream interleaved with suppressed wakeups isn't
            // declared "quiet" prematurely.
            if self.turn_first_output_at.is_some() {
                self.arm_agent_quiet_timer(cx);
            }
            return;
        }
        let now = Instant::now();
        if self.turn_first_output_at.is_none() {
            self.turn_first_output_at = Some(now);
        }
        self.turn_last_output_at = Some(now);
        self.arm_agent_quiet_timer(cx);
    }

    /// Treat a focus change as user input for suppression purposes (without
    /// marking `has_had_input` or acknowledging attention). Agents that opt
    /// into XTerm focus reporting (`CSI ?1004h`) — Copilot does — receive
    /// `\x1b[I` / `\x1b[O` on focus changes and redraw in response, which
    /// would otherwise be counted as agent output.
    fn note_agent_focus_change(&mut self) {
        self.last_user_input = Instant::now();
    }

    fn arm_agent_quiet_timer(&mut self, cx: &mut Context<Self>) {
        let threshold = Duration::from_secs(
            TerminalSettings::get_global(cx)
                .agent_notifications
                .quiet_threshold_secs,
        );
        self.agent_quiet_timer = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(threshold).await;
            this.update(cx, |this, cx| this.agent_quiet_timer_fired(cx))
                .ok();
        });
    }

    fn agent_quiet_timer_fired(&mut self, cx: &mut Context<Self>) {
        if !self.turn_active {
            return;
        }
        // A real agent turn animates a spinner / streams tokens for seconds.
        // A trivial burst (the echo of an empty Enter, a one-line response to
        // a stray newline) shouldn't raise attention.
        const MIN_ACTIVITY: Duration = Duration::from_secs(2);
        let qualified = match (self.turn_first_output_at, self.turn_last_output_at) {
            (Some(first), Some(last)) => last.duration_since(first) >= MIN_ACTIVITY,
            _ => false,
        };
        self.turn_active = false;
        if qualified {
            self.raise_agent_attention(AgentAttentionReason::WentQuiet, cx);
        }
    }

    fn raise_agent_attention(&mut self, reason: AgentAttentionReason, cx: &mut Context<Self>) {
        // Collapses bell re-rings and the bell-then-quiet double fire for a
        // single turn into one notification.
        const ATTENTION_DEDUP_WINDOW: Duration = Duration::from_secs(10);
        if self
            .last_attention_at
            .is_some_and(|last| last.elapsed() < ATTENTION_DEDUP_WINDOW)
        {
            return;
        }
        self.attention_pending = true;
        self.last_attention_at = Some(Instant::now());
        cx.emit(AgentAttentionEvent::Requested { reason });
    }

    fn clear_agent_attention(&mut self, cx: &mut Context<Self>) {
        if self.attention_pending {
            self.attention_pending = false;
            cx.emit(AgentAttentionEvent::Cleared);
        }
    }

    pub(crate) fn intercept_for_screensaver(&mut self, cx: &mut Context<Self>) -> bool {
        // The screensaver renders BEHIND the terminal grid (text stays
        // visible), so dismissing it shouldn't swallow the wake-up
        // keystroke — the user is looking at a normal terminal and expects
        // their input to reach the shell. We still bump activity (which
        // dismisses any running screensaver), but always return `false` so
        // callers fall through to their normal input handling.
        self.bump_activity(cx);
        false
    }

    /// Screensaver is opt-in via settings AND gated to the "Type Shii"
    /// theme family — it's a themed flourish, not a generic terminal
    /// feature. Other themes get a normal terminal regardless of the
    /// `enabled` setting.
    fn screensaver_globally_enabled(&self, cx: &App) -> bool {
        TerminalSettings::get_global(cx).screensaver.enabled
            && cx.theme().name.starts_with("Type Shii")
    }

    fn arm_idle_timer(&mut self, cx: &mut Context<Self>) {
        if !self.screensaver_globally_enabled(cx) {
            self.idle_timer = Task::ready(());
            return;
        }
        let settings = TerminalSettings::get_global(cx).screensaver;
        let delay = Duration::from_secs(settings.idle_seconds.max(1));
        self.idle_timer = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(delay).await;
            this.update(cx, |this, cx| this.maybe_activate(cx)).ok();
        });
    }

    fn maybe_activate(&mut self, cx: &mut Context<Self>) {
        if !self.screensaver_globally_enabled(cx) {
            return;
        }
        let settings = TerminalSettings::get_global(cx).screensaver;
        self.recompute_visibility_cache(cx);
        if !self.visibility_cache || !self.window_active {
            // Re-arm with a short delay; visibility may change soon.
            let delay = Duration::from_secs(1);
            self.idle_timer = cx.spawn(async move |this, cx| {
                cx.background_executor().timer(delay).await;
                this.update(cx, |this, cx| this.maybe_activate(cx)).ok();
            });
            return;
        }
        let bounds = self.terminal_bounds(cx);
        let cols = bounds.num_columns().max(1);
        let rows = bounds.num_lines().max(1);
        let theme = particles::theme_by_name(settings.theme.name());
        let cfg = particles::ParticlesCfg {
            count: settings.particle_count,
            gravity: settings.gravity,
            friction: settings.friction,
            opacity: settings.opacity,
        };
        let seed = cx.entity_id().as_u64();
        self.screensaver = Some(particles::Particles::new(cols, rows, theme, cfg, seed));
        self.reregister_with_ticker(cx);
        cx.notify();
    }

    fn dismiss_screensaver(&mut self, cx: &mut Context<Self>) {
        if self.screensaver.is_none() {
            return;
        }
        self.screensaver = None;
        self.deregister_from_ticker(cx);
        cx.notify();
    }

    pub fn has_bell(&self) -> bool {
        self.has_bell
    }

    fn ring_bell(&mut self, cx: &mut Context<Self>) {
        if TerminalSettings::get_global(cx).bell != TerminalBell::Audible {
            return;
        }
        const BELL_COOLDOWN: Duration = Duration::from_millis(200);
        let now = Instant::now();
        if let Some(last) = self.last_bell_sound_at
            && now.duration_since(last) < BELL_COOLDOWN
        {
            return;
        }
        self.last_bell_sound_at = Some(now);
        audio::Audio::play_sound(audio::Sound::TerminalBell, cx);
    }

    pub fn has_had_input(&self) -> bool {
        self.has_had_input
    }

    pub fn custom_title(&self) -> Option<&str> {
        self.custom_title.as_deref()
    }

    pub fn set_custom_title(&mut self, label: Option<String>, cx: &mut Context<Self>) {
        let label = label.filter(|l| !l.trim().is_empty());
        if self.custom_title != label {
            self.custom_title = label;
            self.needs_serialize = true;
            cx.emit(ItemEvent::UpdateTab);
            cx.notify();
        }
    }

    pub fn is_renaming(&self) -> bool {
        self.rename_editor.is_some()
    }

    pub fn rename_editor_is_focused(&self, window: &Window, cx: &App) -> bool {
        self.rename_editor
            .as_ref()
            .is_some_and(|editor| editor.focus_handle(cx).is_focused(window))
    }

    fn finish_renaming(&mut self, save: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editor) = self.rename_editor.take() else {
            return;
        };
        self.rename_editor_subscription = None;
        if save {
            let new_label = editor.read(cx).text(cx).trim().to_string();
            let label = if new_label.is_empty() {
                None
            } else {
                // Only set custom_title if the text differs from the terminal's dynamic title.
                // This prevents subtle layout changes when clicking away without making changes.
                let terminal_title = self.terminal.read(cx).title(true);
                if new_label == terminal_title {
                    None
                } else {
                    Some(new_label)
                }
            };
            self.set_custom_title(label, cx);
        }
        cx.notify();
        self.focus_handle.focus(window, cx);
    }

    pub fn rename_terminal(
        &mut self,
        _: &RenameTerminal,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.intercept_for_screensaver(cx) {
            return;
        }
        if self.terminal.read(cx).task().is_some() {
            return;
        }

        let current_label = self
            .custom_title
            .clone()
            .unwrap_or_else(|| self.terminal.read(cx).title(true));

        let rename_editor = cx.new(|cx| Editor::single_line(window, cx));
        let rename_editor_subscription = cx.subscribe_in(&rename_editor, window, {
            let rename_editor = rename_editor.clone();
            move |_this, _, event, window, cx| {
                if let editor::EditorEvent::Blurred = event {
                    // Defer to let focus settle (avoids canceling during double-click).
                    let rename_editor = rename_editor.clone();
                    cx.defer_in(window, move |this, window, cx| {
                        let still_current = this
                            .rename_editor
                            .as_ref()
                            .is_some_and(|current| current == &rename_editor);
                        if still_current && !rename_editor.focus_handle(cx).is_focused(window) {
                            this.finish_renaming(false, window, cx);
                        }
                    });
                }
            }
        });

        self.rename_editor = Some(rename_editor.clone());
        self.rename_editor_subscription = Some(rename_editor_subscription);

        rename_editor.update(cx, |editor, cx| {
            editor.set_text(current_label, window, cx);
            editor.select_all(&SelectAll, window, cx);
            editor.focus_handle(cx).focus(window, cx);
        });
        cx.notify();
    }

    pub fn clear_bell(&mut self, cx: &mut Context<TerminalView>) {
        self.has_bell = false;
        cx.emit(Event::Wakeup);
    }

    pub fn deploy_context_menu(
        &mut self,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let context_menu = ContextMenu::build(window, cx, |menu, _, _| {
            menu.context(self.focus_handle.clone())
                .action("New Terminal", Box::new(NewTerminal::default()))
                .separator()
                .action("Copy", Box::new(Copy))
                .action("Paste", Box::new(Paste))
                .action("Paste Text", Box::new(PasteText))
                .action("Select All", Box::new(SelectAll))
                .action("Clear", Box::new(Clear))
                .separator()
                .action(
                    "Close Terminal Tab",
                    Box::new(CloseActiveItem {
                        save_intent: None,
                        close_pinned: true,
                    }),
                )
        });

        window.focus(&context_menu.focus_handle(cx), cx);
        let subscription = cx.subscribe_in(
            &context_menu,
            window,
            |this, _, _: &DismissEvent, window, cx| {
                if this.context_menu.as_ref().is_some_and(|context_menu| {
                    context_menu.0.focus_handle(cx).contains_focused(window, cx)
                }) {
                    cx.focus_self(window);
                }
                this.context_menu.take();
                cx.notify();
            },
        );

        self.context_menu = Some((context_menu, position, subscription));
    }

    fn settings_changed(&mut self, cx: &mut Context<Self>) {
        // Snapshot all settings up-front (copy out of the global ref) so we
        // can mutate self/terminal/blink_manager without holding an immutable
        // borrow of `cx`.
        let (breadcrumbs, blinking, new_cursor_shape, screensaver) = {
            let settings = TerminalSettings::get_global(cx);
            (
                settings.toolbar.breadcrumbs,
                settings.blinking,
                settings.cursor_shape,
                settings.screensaver,
            )
        };

        let breadcrumb_visibility_changed = self.show_breadcrumbs != breadcrumbs;
        self.show_breadcrumbs = breadcrumbs;

        let should_blink = match blinking {
            TerminalBlink::Off => false,
            TerminalBlink::On => true,
            TerminalBlink::TerminalControlled => self.blinking_terminal_enabled,
        };
        let old_cursor_shape = self.cursor_shape;
        if old_cursor_shape != new_cursor_shape {
            self.cursor_shape = new_cursor_shape;
            self.terminal.update(cx, |term, _| {
                term.set_cursor_shape(self.cursor_shape);
            });
        }

        self.blink_manager.update(
            cx,
            if should_blink {
                BlinkManager::enable
            } else {
                BlinkManager::disable
            },
        );

        // SettingsStore fires for any setting change, including the active
        // theme — re-check the theme gate here so toggling to a non-Type-Shii
        // theme tears down a running screensaver immediately.
        if !self.screensaver_globally_enabled(cx) {
            if self.screensaver.is_some() {
                self.dismiss_screensaver(cx);
            }
            self.idle_timer = Task::ready(());
        } else {
            // Re-arm idle timer with the (possibly updated) idle_seconds.
            self.arm_idle_timer(cx);
            // If a screensaver is currently running, reflect any cfg/theme
            // changes by recreating it in place at the same dimensions.
            if let Some(existing) = self.screensaver.as_ref() {
                let cols = existing.cols;
                let rows = existing.rows;
                let theme = particles::theme_by_name(screensaver.theme.name());
                let cfg = particles::ParticlesCfg {
                    count: screensaver.particle_count,
                    gravity: screensaver.gravity,
                    friction: screensaver.friction,
                    opacity: screensaver.opacity,
                };
                let seed = cx.entity_id().as_u64();
                self.screensaver = Some(particles::Particles::new(cols, rows, theme, cfg, seed));
                cx.notify();
            }
        }

        if breadcrumb_visibility_changed {
            cx.emit(ItemEvent::UpdateBreadcrumbs);
        }
        cx.notify();
    }

    fn show_character_palette(
        &mut self,
        _: &ShowCharacterPalette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.intercept_for_screensaver(cx) {
            return;
        }
        if self
            .terminal
            .read(cx)
            .last_content
            .mode
            .contains(TermMode::ALT_SCREEN)
        {
            self.terminal.update(cx, |term, cx| {
                term.try_keystroke(
                    &Keystroke::parse("ctrl-cmd-space").unwrap(),
                    TerminalSettings::get_global(cx).option_as_meta,
                )
            });
        } else {
            window.show_character_palette();
        }
    }

    fn select_all(&mut self, _: &SelectAll, _: &mut Window, cx: &mut Context<Self>) {
        if self.intercept_for_screensaver(cx) {
            return;
        }
        self.terminal.update(cx, |term, _| term.select_all());
        cx.notify();
    }

    fn rerun_task(&mut self, _: &RerunTask, window: &mut Window, cx: &mut Context<Self>) {
        if self.intercept_for_screensaver(cx) {
            return;
        }
        let task = self
            .terminal
            .read(cx)
            .task()
            .map(|task| terminal_rerun_override(&task.spawned_task.id))
            .unwrap_or_default();
        window.dispatch_action(Box::new(task), cx);
    }

    fn clear(&mut self, _: &Clear, _: &mut Window, cx: &mut Context<Self>) {
        if self.intercept_for_screensaver(cx) {
            return;
        }
        self.scroll_top = px(0.);
        self.terminal.update(cx, |term, _| term.clear());
        cx.notify();
    }

    fn max_scroll_top(&self, cx: &App) -> Pixels {
        let terminal = self.terminal.read(cx);

        let Some(block) = self.block_below_cursor.as_ref() else {
            return Pixels::ZERO;
        };

        let line_height = terminal.last_content().terminal_bounds.line_height;
        let viewport_lines = terminal.viewport_lines();
        let cursor = point_to_viewport(
            terminal.last_content.display_offset,
            terminal.last_content.cursor.point,
        )
        .unwrap_or_default();
        let max_scroll_top_in_lines =
            (block.height as usize).saturating_sub(viewport_lines.saturating_sub(cursor.line + 1));

        max_scroll_top_in_lines as f32 * line_height
    }

    fn scroll_wheel(&mut self, event: &ScrollWheelEvent, cx: &mut Context<Self>) {
        let terminal_content = self.terminal.read(cx).last_content();

        if self.block_below_cursor.is_some() && terminal_content.display_offset == 0 {
            let line_height = terminal_content.terminal_bounds.line_height;
            let y_delta = event.delta.pixel_delta(line_height).y;
            if y_delta < Pixels::ZERO || self.scroll_top > Pixels::ZERO {
                self.scroll_top = cmp::max(
                    Pixels::ZERO,
                    cmp::min(self.scroll_top - y_delta, self.max_scroll_top(cx)),
                );
                cx.notify();
                return;
            }
        }
        self.terminal.update(cx, |term, cx| {
            term.scroll_wheel(
                event,
                TerminalSettings::get_global(cx).scroll_multiplier.max(0.01),
            )
        });
    }

    fn scroll_line_up(&mut self, _: &ScrollLineUp, _: &mut Window, cx: &mut Context<Self>) {
        if self.intercept_for_screensaver(cx) {
            return;
        }
        let terminal_content = self.terminal.read(cx).last_content();
        if self.block_below_cursor.is_some()
            && terminal_content.display_offset == 0
            && self.scroll_top > Pixels::ZERO
        {
            let line_height = terminal_content.terminal_bounds.line_height;
            self.scroll_top = cmp::max(self.scroll_top - line_height, Pixels::ZERO);
            return;
        }

        self.terminal.update(cx, |term, _| term.scroll_line_up());
        cx.notify();
    }

    fn scroll_line_down(&mut self, _: &ScrollLineDown, _: &mut Window, cx: &mut Context<Self>) {
        if self.intercept_for_screensaver(cx) {
            return;
        }
        let terminal_content = self.terminal.read(cx).last_content();
        if self.block_below_cursor.is_some() && terminal_content.display_offset == 0 {
            let max_scroll_top = self.max_scroll_top(cx);
            if self.scroll_top < max_scroll_top {
                let line_height = terminal_content.terminal_bounds.line_height;
                self.scroll_top = cmp::min(self.scroll_top + line_height, max_scroll_top);
            }
            return;
        }

        self.terminal.update(cx, |term, _| term.scroll_line_down());
        cx.notify();
    }

    fn scroll_page_up(&mut self, _: &ScrollPageUp, _: &mut Window, cx: &mut Context<Self>) {
        if self.intercept_for_screensaver(cx) {
            return;
        }
        if self.scroll_top == Pixels::ZERO {
            self.terminal.update(cx, |term, _| term.scroll_page_up());
        } else {
            let line_height = self
                .terminal
                .read(cx)
                .last_content
                .terminal_bounds
                .line_height();
            let visible_block_lines = (self.scroll_top / line_height) as usize;
            let viewport_lines = self.terminal.read(cx).viewport_lines();
            let visible_content_lines = viewport_lines - visible_block_lines;

            if visible_block_lines >= viewport_lines {
                self.scroll_top = ((visible_block_lines - viewport_lines) as f32) * line_height;
            } else {
                self.scroll_top = px(0.);
                self.terminal
                    .update(cx, |term, _| term.scroll_up_by(visible_content_lines));
            }
        }
        cx.notify();
    }

    fn scroll_page_down(&mut self, _: &ScrollPageDown, _: &mut Window, cx: &mut Context<Self>) {
        if self.intercept_for_screensaver(cx) {
            return;
        }
        self.terminal.update(cx, |term, _| term.scroll_page_down());
        let terminal = self.terminal.read(cx);
        if terminal.last_content().display_offset < terminal.viewport_lines() {
            self.scroll_top = self.max_scroll_top(cx);
        }
        cx.notify();
    }

    fn scroll_to_top(&mut self, _: &ScrollToTop, _: &mut Window, cx: &mut Context<Self>) {
        if self.intercept_for_screensaver(cx) {
            return;
        }
        self.terminal.update(cx, |term, _| term.scroll_to_top());
        cx.notify();
    }

    fn scroll_to_bottom(&mut self, _: &ScrollToBottom, _: &mut Window, cx: &mut Context<Self>) {
        if self.intercept_for_screensaver(cx) {
            return;
        }
        self.terminal.update(cx, |term, _| term.scroll_to_bottom());
        if self.block_below_cursor.is_some() {
            self.scroll_top = self.max_scroll_top(cx);
        }
        cx.notify();
    }

    fn toggle_vi_mode(&mut self, _: &ToggleViMode, _: &mut Window, cx: &mut Context<Self>) {
        if self.intercept_for_screensaver(cx) {
            return;
        }
        self.terminal.update(cx, |term, _| term.toggle_vi_mode());
        cx.notify();
    }

    pub fn should_show_cursor(&self, focused: bool, cx: &mut Context<Self>) -> bool {
        // Hide cursor when in embedded mode and not focused (read-only output like Agent panel)
        if let TerminalMode::Embedded { .. } = &self.mode {
            if !focused {
                return false;
            }
        }

        // For Standalone mode: always show cursor when not focused or in special modes
        if !focused
            || self
                .terminal
                .read(cx)
                .last_content
                .mode
                .contains(TermMode::ALT_SCREEN)
        {
            return true;
        }

        // When focused, check blinking settings and blink manager state
        match TerminalSettings::get_global(cx).blinking {
            TerminalBlink::Off => true,
            TerminalBlink::TerminalControlled => {
                !self.blinking_terminal_enabled || self.blink_manager.read(cx).visible()
            }
            TerminalBlink::On => self.blink_manager.read(cx).visible(),
        }
    }

    pub fn pause_cursor_blinking(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.blink_manager.update(cx, BlinkManager::pause_blinking);
    }

    pub fn terminal(&self) -> &Entity<Terminal> {
        &self.terminal
    }

    /// Description of an actively running process in this terminal, used to
    /// warn before quitting / closing. `None` when idle. For AI agent
    /// terminals the underlying task label is the agent name (e.g. "Claude
    /// Code"), which is exactly what we want to show the user.
    pub fn running_process_description(&self, cx: &App) -> Option<String> {
        self.terminal.read(cx).running_process_name()
    }

    pub fn set_block_below_cursor(
        &mut self,
        block: BlockProperties,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.block_below_cursor = Some(Rc::new(block));
        self.scroll_to_bottom(&ScrollToBottom, window, cx);
        cx.notify();
    }

    pub fn clear_block_below_cursor(&mut self, cx: &mut Context<Self>) {
        self.block_below_cursor = None;
        self.scroll_top = Pixels::ZERO;
        cx.notify();
    }

    ///Attempt to paste the clipboard into the terminal
    fn copy(&mut self, _: &Copy, _: &mut Window, cx: &mut Context<Self>) {
        if self.intercept_for_screensaver(cx) {
            return;
        }
        self.terminal.update(cx, |term, _| term.copy(None));
        cx.notify();
    }

    ///Attempt to paste the clipboard into the terminal
    fn paste(&mut self, _: &Paste, window: &mut Window, cx: &mut Context<Self>) {
        if self.intercept_for_screensaver(cx) {
            return;
        }
        let Some(clipboard) = cx.read_from_clipboard() else {
            return;
        };

        self.note_user_input(cx);
        match clipboard.entries().first() {
            Some(ClipboardEntry::Image(image)) if !image.bytes.is_empty() => {
                self.forward_ctrl_v(cx);
            }
            Some(ClipboardEntry::ExternalPaths(paths)) => {
                self.add_paths_to_terminal(paths.paths(), window, cx);
            }
            _ => {
                if let Some(text) = clipboard.text() {
                    if text.contains('\n') || text.contains('\r') {
                        self.note_agent_submit(cx);
                    }
                    self.terminal
                        .update(cx, |terminal, _cx| terminal.paste(&text));
                }
            }
        }
    }

    ///Attempt to paste the clipboard text into the terminal
    fn paste_text(&mut self, _: &PasteText, _: &mut Window, cx: &mut Context<Self>) {
        if self.intercept_for_screensaver(cx) {
            return;
        }
        let Some(clipboard) = cx.read_from_clipboard() else {
            return;
        };

        if let Some(text) = clipboard.text() {
            self.note_user_input(cx);
            if text.contains('\n') || text.contains('\r') {
                self.note_agent_submit(cx);
            }
            self.terminal
                .update(cx, |terminal, _cx| terminal.paste(&text));
        }
    }

    /// Emits a raw Ctrl+V so TUI agents can read the OS clipboard directly
    /// and attach images using their native workflows.
    fn forward_ctrl_v(&self, cx: &mut Context<Self>) {
        self.terminal.update(cx, |term, _| {
            term.input(vec![0x16]);
        });
    }

    fn add_paths_to_terminal(&self, paths: &[PathBuf], window: &mut Window, cx: &mut App) {
        let mut text = paths.iter().map(|path| format!(" {path:?}")).join("");
        text.push(' ');
        window.focus(&self.focus_handle(cx), cx);
        self.terminal.update(cx, |terminal, _| {
            terminal.paste(&text);
        });
    }

    fn send_text(&mut self, text: &SendText, _: &mut Window, cx: &mut Context<Self>) {
        if self.intercept_for_screensaver(cx) {
            return;
        }
        self.clear_bell(cx);
        self.blink_manager.update(cx, BlinkManager::pause_blinking);
        self.note_user_input(cx);
        if text.0.contains('\n') || text.0.contains('\r') {
            self.note_agent_submit(cx);
        }
        self.terminal.update(cx, |term, _| {
            term.input(text.0.to_string().into_bytes());
        });
    }

    fn send_keystroke(&mut self, text: &SendKeystroke, _: &mut Window, cx: &mut Context<Self>) {
        if self.intercept_for_screensaver(cx) {
            return;
        }
        if let Some(keystroke) = Keystroke::parse(&text.0).log_err() {
            self.clear_bell(cx);
            self.blink_manager.update(cx, BlinkManager::pause_blinking);
            self.note_user_input(cx);
            if keystroke.key == "enter" {
                self.note_agent_submit(cx);
            }
            self.process_keystroke(&keystroke, cx);
        }
    }

    fn dispatch_context(&self, cx: &App) -> KeyContext {
        let mut dispatch_context = KeyContext::new_with_defaults();
        dispatch_context.add("Terminal");

        if self.terminal.read(cx).vi_mode_enabled() {
            dispatch_context.add("vi_mode");
        }

        let mode = self.terminal.read(cx).last_content.mode;
        dispatch_context.set(
            "screen",
            if mode.contains(TermMode::ALT_SCREEN) {
                "alt"
            } else {
                "normal"
            },
        );

        if mode.contains(TermMode::APP_CURSOR) {
            dispatch_context.add("DECCKM");
        }
        if mode.contains(TermMode::APP_KEYPAD) {
            dispatch_context.add("DECPAM");
        } else {
            dispatch_context.add("DECPNM");
        }
        if mode.contains(TermMode::SHOW_CURSOR) {
            dispatch_context.add("DECTCEM");
        }
        if mode.contains(TermMode::LINE_WRAP) {
            dispatch_context.add("DECAWM");
        }
        if mode.contains(TermMode::ORIGIN) {
            dispatch_context.add("DECOM");
        }
        if mode.contains(TermMode::INSERT) {
            dispatch_context.add("IRM");
        }
        //LNM is apparently the name for this. https://vt100.net/docs/vt510-rm/LNM.html
        if mode.contains(TermMode::LINE_FEED_NEW_LINE) {
            dispatch_context.add("LNM");
        }
        if mode.contains(TermMode::FOCUS_IN_OUT) {
            dispatch_context.add("report_focus");
        }
        if mode.contains(TermMode::ALTERNATE_SCROLL) {
            dispatch_context.add("alternate_scroll");
        }
        if mode.contains(TermMode::BRACKETED_PASTE) {
            dispatch_context.add("bracketed_paste");
        }
        if mode.intersects(TermMode::MOUSE_MODE) {
            dispatch_context.add("any_mouse_reporting");
        }
        {
            let mouse_reporting = if mode.contains(TermMode::MOUSE_REPORT_CLICK) {
                "click"
            } else if mode.contains(TermMode::MOUSE_DRAG) {
                "drag"
            } else if mode.contains(TermMode::MOUSE_MOTION) {
                "motion"
            } else {
                "off"
            };
            dispatch_context.set("mouse_reporting", mouse_reporting);
        }
        {
            let format = if mode.contains(TermMode::SGR_MOUSE) {
                "sgr"
            } else if mode.contains(TermMode::UTF8_MOUSE) {
                "utf8"
            } else {
                "normal"
            };
            dispatch_context.set("mouse_format", format);
        };

        if self.terminal.read(cx).last_content.selection.is_some() {
            dispatch_context.add("selection");
        }

        dispatch_context
    }

    fn set_terminal(
        &mut self,
        terminal: Entity<Terminal>,
        window: &mut Window,
        cx: &mut Context<TerminalView>,
    ) {
        self._terminal_subscriptions =
            subscribe_for_terminal_events(&terminal, self.workspace.clone(), window, cx);
        self.terminal = terminal;
    }

    fn rerun_button(task: &TaskState) -> Option<IconButton> {
        if !task.spawned_task.show_rerun {
            return None;
        }

        let task_id = task.spawned_task.id.clone();
        Some(
            IconButton::new("rerun-icon", IconName::Rerun)
                .icon_size(IconSize::Small)
                .size(ButtonSize::Compact)
                .icon_color(Color::Default)
                .shape(ui::IconButtonShape::Square)
                .tooltip(move |_window, cx| Tooltip::for_action("Rerun task", &RerunTask, cx))
                .on_click(move |_, window, cx| {
                    window.dispatch_action(Box::new(terminal_rerun_override(&task_id)), cx);
                }),
        )
    }
}

fn terminal_rerun_override(task: &TaskId) -> zed_actions::Rerun {
    zed_actions::Rerun {
        task_id: Some(task.0.clone()),
        allow_concurrent_runs: Some(true),
        use_new_terminal: Some(false),
        reevaluate_context: false,
    }
}

fn subscribe_for_terminal_events(
    terminal: &Entity<Terminal>,
    workspace: WeakEntity<Workspace>,
    window: &mut Window,
    cx: &mut Context<TerminalView>,
) -> Vec<Subscription> {
    let terminal_subscription = cx.observe(terminal, |_, _, cx| cx.notify());
    let mut previous_cwd = None;
    let terminal_events_subscription = cx.subscribe_in(
        terminal,
        window,
        move |terminal_view, terminal, event, window, cx| {
            let current_cwd = terminal.read(cx).working_directory();
            if current_cwd != previous_cwd {
                previous_cwd = current_cwd;
                terminal_view.needs_serialize = true;
            }

            match event {
                Event::Wakeup => {
                    terminal_view.bump_activity(cx);
                    terminal_view.note_agent_output(false, cx);
                    cx.notify();
                    cx.emit(Event::Wakeup);
                    cx.emit(ItemEvent::UpdateTab);
                    cx.emit(SearchEvent::MatchesInvalidated);
                }

                Event::Bell => {
                    terminal_view.has_bell = true;
                    terminal_view.ring_bell(cx);
                    terminal_view.note_agent_bell(cx);
                    cx.emit(Event::Wakeup);
                }

                Event::DesktopNotification(_message) => {
                    terminal_view.note_agent_notification(cx);
                }

                Event::BlinkChanged(blinking) => {
                    terminal_view.blinking_terminal_enabled = *blinking;

                    // If in terminal-controlled mode and focused, update blink manager
                    if matches!(
                        TerminalSettings::get_global(cx).blinking,
                        TerminalBlink::TerminalControlled
                    ) && terminal_view.focus_handle.is_focused(window)
                    {
                        terminal_view.blink_manager.update(cx, |manager, cx| {
                            if *blinking {
                                manager.enable(cx);
                            } else {
                                manager.disable(cx);
                            }
                        });
                    }
                }

                Event::TitleChanged => {
                    // AI CLIs update their OSC title with progress
                    // ("✦ Pondering...", "⌛ Generating..."); refresh the tab
                    // so the new title shows. A title change is also genuine
                    // agent activity even when the grid fingerprint didn't
                    // move (e.g. a long phase that only updates the title).
                    terminal_view.note_agent_output(true, cx);
                    cx.emit(ItemEvent::UpdateTab);
                }

                Event::NewNavigationTarget(maybe_navigation_target) => {
                    match maybe_navigation_target
                        .as_ref()
                        .zip(terminal.read(cx).last_content.last_hovered_word.as_ref())
                    {
                        Some((MaybeNavigationTarget::Url(url), hovered_word)) => {
                            if Some(hovered_word)
                                != terminal_view
                                    .hover
                                    .as_ref()
                                    .map(|hover| &hover.hovered_word)
                            {
                                terminal_view.hover = Some(HoverTarget {
                                    tooltip: url.clone(),
                                    hovered_word: hovered_word.clone(),
                                });
                                terminal_view.hover_tooltip_update = Task::ready(());
                                cx.notify();
                            }
                        }
                        Some((MaybeNavigationTarget::PathLike(path_like_target), hovered_word)) => {
                            if Some(hovered_word)
                                != terminal_view
                                    .hover
                                    .as_ref()
                                    .map(|hover| &hover.hovered_word)
                            {
                                terminal_view.hover = None;
                                terminal_view.hover_tooltip_update = hover_path_like_target(
                                    &workspace,
                                    hovered_word.clone(),
                                    path_like_target,
                                    cx,
                                );
                                cx.notify();
                            }
                        }
                        None => {
                            terminal_view.hover = None;
                            terminal_view.hover_tooltip_update = Task::ready(());
                            cx.notify();
                        }
                    }
                }

                Event::Open(maybe_navigation_target) => match maybe_navigation_target {
                    MaybeNavigationTarget::Url(url) => cx.open_url(url),
                    MaybeNavigationTarget::PathLike(path_like_target) => open_path_like_target(
                        &workspace,
                        terminal_view,
                        path_like_target,
                        window,
                        cx,
                    ),
                },
                Event::BreadcrumbsChanged => cx.emit(ItemEvent::UpdateBreadcrumbs),
                Event::CloseTerminal => cx.emit(ItemEvent::CloseItem),
                Event::SelectionsChanged => {
                    window.invalidate_character_coordinates();
                    cx.emit(SearchEvent::ActiveMatchChanged)
                }
            }
        },
    );
    vec![terminal_subscription, terminal_events_subscription]
}

fn regex_search_for_query(query: &SearchQuery) -> Option<RegexSearch> {
    let str = query.as_str();
    if query.is_regex() {
        if str == "." {
            return None;
        }
        RegexSearch::new(str).ok()
    } else {
        RegexSearch::new(&regex::escape(str)).ok()
    }
}

#[derive(Default)]
struct TerminalScrollbarSettingsWrapper;

impl ScrollbarVisibility for TerminalScrollbarSettingsWrapper {
    fn visibility(&self, cx: &App) -> scrollbars::ShowScrollbar {
        TerminalSettings::get_global(cx)
            .scrollbar
            .show
            .map(ui_scrollbar_settings_from_raw)
            .unwrap_or_else(|| EditorSettings::get_global(cx).scrollbar.show)
    }
}

impl TerminalView {
    /// Attempts to process a keystroke in the terminal. Returns true if handled.
    ///
    /// In vi mode, explicitly triggers a re-render because vi navigation (like j/k)
    /// updates the cursor locally without sending data to the shell, so there's no
    /// shell output to automatically trigger a re-render.
    fn process_keystroke(&mut self, keystroke: &Keystroke, cx: &mut Context<Self>) -> bool {
        let (handled, vi_mode_enabled) = self.terminal.update(cx, |term, cx| {
            (
                term.try_keystroke(keystroke, TerminalSettings::get_global(cx).option_as_meta),
                term.vi_mode_enabled(),
            )
        });

        if handled && vi_mode_enabled {
            cx.notify();
        }

        handled
    }

    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.intercept_for_screensaver(cx) {
            cx.stop_propagation();
            return;
        }
        self.clear_bell(cx);
        self.pause_cursor_blinking(window, cx);
        self.has_had_input = true;
        self.note_user_input(cx);
        // Enter is how a turn is submitted to an agent CLI. Shift/alt+enter
        // (multiline input) starting turn tracking early is harmless: the
        // quiet fallback still requires a sustained output burst.
        if event.keystroke.key == "enter" {
            self.note_agent_submit(cx);
        }

        if self.process_keystroke(&event.keystroke, cx) {
            cx.stop_propagation();
        }
    }

    fn focus_in(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.terminal.update(cx, |terminal, _| {
            terminal.set_cursor_shape(self.cursor_shape);
            terminal.focus_in();
        });

        let should_blink = match TerminalSettings::get_global(cx).blinking {
            TerminalBlink::Off => false,
            TerminalBlink::On => true,
            TerminalBlink::TerminalControlled => self.blinking_terminal_enabled,
        };

        if should_blink {
            self.blink_manager.update(cx, BlinkManager::enable);
        }

        // Resume a paused screensaver when this terminal becomes active
        // again (tab switch back, window refocus). `Item::deactivated`
        // dropped the ticker registration but kept `self.screensaver`, so
        // the simulation state is preserved and we just need to put the
        // view back on the tick path.
        self.recompute_visibility_cache(cx);
        if self.screensaver.is_some() && self.ticker_handle.is_none() {
            self.reregister_with_ticker(cx);
        }

        // The user is now looking at this terminal: acknowledge any pending
        // agent attention, and suppress the focus-report redraw (CSI ?1004h
        // agents) from counting as agent output.
        self.note_agent_focus_change();
        self.clear_agent_attention(cx);

        window.invalidate_character_coordinates();
        cx.notify();
    }

    fn focus_out(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.blink_manager.update(cx, BlinkManager::disable);
        self.note_agent_focus_change();
        self.terminal.update(cx, |terminal, _| {
            terminal.focus_out();
            terminal.set_cursor_shape(CursorShape::Hollow);
        });
        cx.notify();
    }
}

impl Render for TerminalView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // TODO: this should be moved out of render
        self.scroll_handle.update(self.terminal.read(cx));

        if let Some(new_display_offset) = self.scroll_handle.future_display_offset.take() {
            self.terminal.update(cx, |term, _| {
                let delta = new_display_offset as i32 - term.last_content.display_offset as i32;
                match delta.cmp(&0) {
                    cmp::Ordering::Greater => term.scroll_up_by(delta as usize),
                    cmp::Ordering::Less => term.scroll_down_by(-delta as usize),
                    cmp::Ordering::Equal => {}
                }
            });
        }

        let terminal_handle = self.terminal.clone();
        let terminal_view_handle = cx.entity();
        let self_handle = self.self_handle.clone();

        let focused = self.focus_handle.is_focused(window);

        div()
            .id("terminal-view")
            .size_full()
            .relative()
            .track_focus(&self.focus_handle(cx))
            .key_context(self.dispatch_context(cx))
            .on_action(cx.listener(TerminalView::send_text))
            .on_action(cx.listener(TerminalView::send_keystroke))
            .on_action(cx.listener(TerminalView::copy))
            .on_action(cx.listener(TerminalView::paste))
            .on_action(cx.listener(TerminalView::paste_text))
            .on_action(cx.listener(TerminalView::clear))
            .on_action(cx.listener(TerminalView::scroll_line_up))
            .on_action(cx.listener(TerminalView::scroll_line_down))
            .on_action(cx.listener(TerminalView::scroll_page_up))
            .on_action(cx.listener(TerminalView::scroll_page_down))
            .on_action(cx.listener(TerminalView::scroll_to_top))
            .on_action(cx.listener(TerminalView::scroll_to_bottom))
            .on_action(cx.listener(TerminalView::toggle_vi_mode))
            .on_action(cx.listener(TerminalView::show_character_palette))
            .on_action(cx.listener(TerminalView::select_all))
            .on_action(cx.listener(TerminalView::rerun_task))
            .on_action(cx.listener(TerminalView::rename_terminal))
            .on_key_down(cx.listener(Self::key_down))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, event: &MouseDownEvent, window, cx| {
                    this.bump_activity(cx);
                    if !this.terminal.read(cx).mouse_mode(event.modifiers.shift) {
                        if this.terminal.read(cx).last_content.selection.is_none() {
                            this.terminal.update(cx, |terminal, _| {
                                terminal.select_word_at_event_position(event);
                            });
                        };
                        this.deploy_context_menu(event.position, window, cx);
                        cx.notify();
                    }
                }),
            )
            .child(
                // TODO: Oddly this wrapper div is needed for TerminalElement to not steal events from the context menu
                div()
                    .id("terminal-view-container")
                    .size_full()
                    .bg(cx.theme().colors().editor_background)
                    // ParticlesElement, when active, paints BEFORE TerminalElement so
                    // it sits beneath the terminal grid (GPUI sibling order = paint
                    // order; later siblings paint on top). The full-bounds bg quad
                    // inside `TerminalElement::paint` is suppressed by the
                    // `screensaver_active` flag below so this layer is visible.
                    .when_some(
                        self.screensaver
                            .as_ref()
                            .map(|_| particles_element::ParticlesElement::new(self_handle.clone())),
                        |container, element| container.child(element),
                    )
                    .child(TerminalElement::new(
                        terminal_handle,
                        terminal_view_handle,
                        self.workspace.clone(),
                        self.focus_handle.clone(),
                        focused,
                        self.should_show_cursor(focused, cx),
                        self.block_below_cursor.clone(),
                        self.mode.clone(),
                        self.screensaver.is_some(),
                    ))
                    .when(self.content_mode(window, cx).is_scrollable(), |div| {
                        div.custom_scrollbars(
                            Scrollbars::for_settings::<TerminalScrollbarSettingsWrapper>()
                                .show_along(ScrollAxes::Vertical)
                                .with_track_along(
                                    ScrollAxes::Vertical,
                                    cx.theme().colors().editor_background,
                                )
                                .tracked_scroll_handle(&self.scroll_handle),
                            window,
                            cx,
                        )
                    }),
            )
            .children(self.context_menu.as_ref().map(|(menu, position, _)| {
                deferred(
                    anchored()
                        .position(*position)
                        .anchor(gpui::Corner::TopLeft)
                        .child(menu.clone()),
                )
                .with_priority(1)
            }))
    }
}

impl Item for TerminalView {
    type Event = ItemEvent;

    fn tab_tooltip_content(&self, cx: &App) -> Option<TabTooltipContent> {
        Some(TabTooltipContent::Custom(Box::new(Tooltip::element({
            let terminal = self.terminal().read(cx);
            let title = terminal.title(false);
            let pid = terminal.pid_getter()?.fallback_pid();

            move |_, _| {
                v_flex()
                    .gap_1()
                    .child(Label::new(title.clone()))
                    .child(h_flex().flex_grow().child(Divider::horizontal()))
                    .child(
                        Label::new(format!("Process ID (PID): {}", pid))
                            .color(Color::Muted)
                            .size(LabelSize::Small),
                    )
                    .into_any_element()
            }
        }))))
    }

    fn tab_content(&self, params: TabContentParams, _window: &Window, cx: &App) -> AnyElement {
        let terminal = self.terminal().read(cx);
        // Pass the un-truncated title (truncate=false) so the OSC title isn't
        // clipped at the hardcoded TAB_TITLE_MAX_CHARS (=25) in
        // `select_tab_title`. Layout-level truncation (Label::truncate()) is
        // applied only when the host Pane is in equal-width mode — see the
        // `if params.equal_width` block below. Adding it unconditionally
        // collapses the title block to a bare "…" under flex pressure
        // because `Label::truncate()` implicitly sets `min_w_0` +
        // `overflow:hidden` and that propagates min-content=0 up auto-sized
        // tabs, letting flex pressure shrink the title to nothing.
        let title = self
            .custom_title
            .as_ref()
            .filter(|title| !title.trim().is_empty())
            .cloned()
            .unwrap_or_else(|| terminal.title(false));

        let terminal_title = if self.custom_title.is_some() {
            let osc_title = terminal.title(false);
            if !osc_title.is_empty() && osc_title != title {
                Some(osc_title)
            } else {
                None
            }
        } else {
            None
        };
        let equal_width = params.equal_width;

        let is_ai_agent = self.agent_icon.is_some();
        let (icon, icon_color, rerun_button): (IconName, Color, Option<IconButton>) =
            if let Some(agent_icon) = self.agent_icon {
                let color = match terminal.task() {
                    Some(terminal_task) => match &terminal_task.status {
                        TaskStatus::Running => Color::Accent,
                        TaskStatus::Unknown => Color::Warning,
                        TaskStatus::Completed { success: true } => Color::Success,
                        TaskStatus::Completed { success: false } => Color::Error,
                    },
                    None => Color::Accent,
                };
                (agent_icon, color, None)
            } else {
            match terminal.task() {
                Some(terminal_task) => match &terminal_task.status {
                    TaskStatus::Running => (
                        IconName::PlayFilled,
                        Color::Disabled,
                        TerminalView::rerun_button(terminal_task),
                    ),
                    TaskStatus::Unknown => (
                        IconName::Warning,
                        Color::Warning,
                        TerminalView::rerun_button(terminal_task),
                    ),
                    TaskStatus::Completed { success } => {
                        let rerun_button = TerminalView::rerun_button(terminal_task);
                        if *success {
                            (IconName::Check, Color::Success, rerun_button)
                        } else {
                            (IconName::XCircle, Color::Error, rerun_button)
                        }
                    }
                },
                None => (IconName::Terminal, Color::Muted, None),
            }
        };

        let self_handle = self.self_handle.clone();
        h_flex()
            .gap_1()
            .group("term-tab-icon")
            // Equal-width hosts allocate each tab a fixed share of the bar
            // width; without min_w_0 + overflow_hidden here, the icon +
            // title's combined preferred width would push the tab past its
            // allocation. The Label::truncate() inside the title block does
            // the actual ellipsization.
            .when(equal_width, |this| {
                this.min_w_0().w_full().overflow_x_hidden()
            })
            .when(!params.selected, |this| {
                this.track_focus(&self.focus_handle)
            })
            .on_action(move |action: &RenameTerminal, window, cx| {
                self_handle
                    .update(cx, |this, cx| this.rename_terminal(action, window, cx))
                    .ok();
            })
            .child(
                h_flex()
                    .group("term-tab-icon")
                    .when(is_ai_agent, |this| this.pl_0p5())
                    .child(
                        div()
                            .when(rerun_button.is_some(), |this| {
                                this.hover(|style| style.invisible().w_0())
                            })
                            .child(
                                Icon::new(icon).color(icon_color).when(is_ai_agent, |i| {
                                    i.size(IconSize::Custom(rems_from_px(20.)))
                                }),
                            ),
                    )
                    .when_some(rerun_button, |this, rerun_button| {
                        this.child(
                            div()
                                .absolute()
                                .visible_on_hover("term-tab-icon")
                                .child(rerun_button),
                        )
                    }),
            )
            .child(
                div()
                    .relative()
                    .when(equal_width, |this| {
                        this.min_w_0().w_full().overflow_x_hidden()
                    })
                    .child(
                        v_flex()
                            .when(equal_width, |this| this.min_w_0().w_full())
                            .child(
                                Label::new(title)
                                    .color(params.text_color())
                                    .when(self.is_renaming(), |this| this.alpha(0.))
                                    .when(equal_width, |this| this.truncate()),
                            )
                            .when_some(terminal_title, |this, subtitle| {
                                this.child(
                                    Label::new(subtitle)
                                        .color(Color::Muted)
                                        .size(LabelSize::XSmall)
                                        .when(equal_width, |this| this.truncate()),
                                )
                            }),
                    )
                    .when_some(self.rename_editor.clone(), |this, editor| {
                        let self_handle = self.self_handle.clone();
                        let self_handle_cancel = self.self_handle.clone();
                        this.child(
                            div()
                                .absolute()
                                .top_0()
                                .left_0()
                                .size_full()
                                .child(editor)
                                .on_action(move |_: &menu::Confirm, window, cx| {
                                    self_handle
                                        .update(cx, |this, cx| {
                                            this.finish_renaming(true, window, cx)
                                        })
                                        .ok();
                                })
                                .on_action(move |_: &menu::Cancel, window, cx| {
                                    self_handle_cancel
                                        .update(cx, |this, cx| {
                                            this.finish_renaming(false, window, cx)
                                        })
                                        .ok();
                                }),
                        )
                    }),
            )
            .into_any()
    }

    fn tab_content_text(&self, detail: usize, cx: &App) -> SharedString {
        if let Some(custom_title) = self.custom_title.as_ref().filter(|l| !l.trim().is_empty()) {
            return custom_title.clone().into();
        }
        let terminal = self.terminal().read(cx);
        terminal.title(detail == 0).into()
    }

    fn deactivated(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        // Pause the screensaver when this terminal stops being the active item
        // in its pane (tab switch, focus moved to another item, etc.). Drop
        // the ticker registration so we stop animating, but keep the
        // simulation state and last-activity bookkeeping so resuming on
        // re-activation picks up where it left off.
        self.visibility_cache = false;
        if self.screensaver.is_some() {
            self.deregister_from_ticker(cx);
        }
    }

    fn pane_changed(&mut self, _new_pane_id: gpui::EntityId, cx: &mut Context<Self>) {
        // Pane fires this while Workspace is mid-update on initial add and on
        // tab moves, so reading Workspace synchronously here would panic with
        // "cannot read workspace::Workspace while it is already being
        // updated." Defer the recompute to the next foreground tick.
        cx.spawn(async move |this, cx| {
            this.update(cx, |this, cx| {
                this.recompute_visibility_cache(cx);
                if !this.visibility_cache && this.screensaver.is_some() {
                    this.dismiss_screensaver(cx);
                }
            })
            .ok();
        })
        .detach();
    }

    fn telemetry_event_text(&self) -> Option<&'static str> {
        None
    }

    fn handle_drop(
        &self,
        active_pane: &Pane,
        dropped: &dyn Any,
        window: &mut Window,
        cx: &mut App,
    ) -> bool {
        let Some(project) = self.project.upgrade() else {
            return false;
        };

        if let Some(paths) = dropped.downcast_ref::<ExternalPaths>() {
            let is_local = project.read(cx).is_local();
            if is_local {
                self.add_paths_to_terminal(paths.paths(), window, cx);
                return true;
            }

            return false;
        } else if let Some(tab) = dropped.downcast_ref::<DraggedTab>() {
            let Some(self_handle) = self.self_handle.upgrade() else {
                return false;
            };

            let Some(workspace) = self.workspace.upgrade() else {
                return false;
            };

            let Some(this_pane) = workspace.read(cx).pane_for(&self_handle) else {
                return false;
            };

            let item = if tab.pane == this_pane {
                active_pane.item_for_index(tab.ix)
            } else {
                tab.pane.read(cx).item_for_index(tab.ix)
            };

            let Some(item) = item else {
                return false;
            };

            if item.downcast::<TerminalView>().is_some() {
                let Some(split_direction) = active_pane.drag_split_direction() else {
                    return false;
                };

                let Some(terminal_panel) = workspace.read(cx).panel::<TerminalPanel>(cx) else {
                    return false;
                };

                if !terminal_panel.read(cx).center.panes().contains(&&this_pane) {
                    return false;
                }

                let source = tab.pane.clone();
                let item_id_to_move = item.item_id();
                let is_zoomed = {
                    let terminal_panel = terminal_panel.read(cx);
                    if terminal_panel.active_pane == this_pane {
                        active_pane.is_zoomed()
                    } else {
                        terminal_panel.active_pane.read(cx).is_zoomed()
                    }
                };

                let workspace = workspace.downgrade();
                let terminal_panel = terminal_panel.downgrade();
                // Defer the split operation to avoid re-entrancy panic.
                // The pane may be the one currently being updated, so we cannot
                // call mark_positions (via split) synchronously.
                window
                    .spawn(cx, async move |cx| {
                        cx.update(|window, cx| {
                            let Ok(new_pane) = terminal_panel.update(cx, |terminal_panel, cx| {
                                let new_pane = terminal_panel::new_terminal_pane(
                                    workspace, project, is_zoomed, window, cx,
                                );
                                terminal_panel.apply_tab_bar_buttons(&new_pane, cx);
                                terminal_panel.center.split(
                                    &this_pane,
                                    &new_pane,
                                    split_direction,
                                    cx,
                                );
                                anyhow::Ok(new_pane)
                            }) else {
                                return;
                            };

                            let Some(new_pane) = new_pane.log_err() else {
                                return;
                            };

                            workspace::move_item(
                                &source,
                                &new_pane,
                                item_id_to_move,
                                new_pane.read(cx).active_item_index(),
                                true,
                                window,
                                cx,
                            );
                        })
                        .ok();
                    })
                    .detach();

                return true;
            } else {
                if let Some(project_path) = item.project_path(cx)
                    && let Some(path) = project.read(cx).absolute_path(&project_path, cx)
                {
                    self.add_paths_to_terminal(&[path], window, cx);
                    return true;
                }
            }

            return false;
        } else if let Some(selection) = dropped.downcast_ref::<DraggedSelection>() {
            let project = project.read(cx);
            let paths = selection
                .items()
                .map(|selected_entry| selected_entry.entry_id)
                .filter_map(|entry_id| project.path_for_entry(entry_id, cx))
                .filter_map(|project_path| project.absolute_path(&project_path, cx))
                .collect::<Vec<_>>();

            if !paths.is_empty() {
                self.add_paths_to_terminal(&paths, window, cx);
            }

            return true;
        } else if let Some(&entry_id) = dropped.downcast_ref::<ProjectEntryId>() {
            let project = project.read(cx);
            if let Some(path) = project
                .path_for_entry(entry_id, cx)
                .and_then(|project_path| project.absolute_path(&project_path, cx))
            {
                self.add_paths_to_terminal(&[path], window, cx);
            }

            return true;
        }

        false
    }

    fn tab_extra_context_menu_actions(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Vec<(SharedString, Box<dyn gpui::Action>)> {
        Vec::new()
    }

    fn buffer_kind(&self, _: &App) -> workspace::item::ItemBufferKind {
        workspace::item::ItemBufferKind::Singleton
    }

    fn can_split(&self) -> bool {
        true
    }

    fn clone_on_split(
        &self,
        workspace_id: Option<WorkspaceId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Option<Entity<Self>>> {
        let Ok(terminal) = self.project.update(cx, |project, cx| {
            let cwd = project
                .active_project_directory(cx)
                .map(|it| it.to_path_buf());
            project.clone_terminal(self.terminal(), cx, cwd)
        }) else {
            return Task::ready(None);
        };
        cx.spawn_in(window, async move |this, cx| {
            let terminal = terminal.await.log_err()?;
            this.update_in(cx, |this, window, cx| {
                cx.new(|cx| {
                    TerminalView::new(
                        terminal,
                        this.workspace.clone(),
                        workspace_id,
                        this.project.clone(),
                        window,
                        cx,
                    )
                })
            })
            .ok()
        })
    }

    fn is_dirty(&self, cx: &App) -> bool {
        match self.terminal.read(cx).task() {
            Some(task) => task.status == TaskStatus::Running,
            None => self.has_bell(),
        }
    }

    fn show_indicator(&self, _cx: &App) -> bool {
        // AI terminals communicate "agent working" through the breathing
        // agent icon (see `tab_content`); a separate dot would be redundant
        // and historically lingered after bells. Regular terminals keep the
        // default behavior.
        self.agent_icon.is_none()
    }

    fn has_conflict(&self, _cx: &App) -> bool {
        false
    }

    fn can_save_as(&self, _cx: &App) -> bool {
        false
    }

    fn as_searchable(
        &self,
        handle: &Entity<Self>,
        _: &App,
    ) -> Option<Box<dyn SearchableItemHandle>> {
        Some(Box::new(handle.clone()))
    }

    fn breadcrumb_location(&self, cx: &App) -> ToolbarItemLocation {
        if self.show_breadcrumbs && !self.terminal().read(cx).breadcrumb_text.trim().is_empty() {
            ToolbarItemLocation::PrimaryLeft
        } else {
            ToolbarItemLocation::Hidden
        }
    }

    fn breadcrumbs(&self, cx: &App) -> Option<(Vec<HighlightedText>, Option<Font>)> {
        Some((
            vec![HighlightedText {
                text: self.terminal().read(cx).breadcrumb_text.clone().into(),
                highlights: vec![],
            }],
            None,
        ))
    }

    fn added_to_workspace(
        &mut self,
        workspace: &mut Workspace,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.terminal().read(cx).task().is_none() {
            if let Some((new_id, old_id)) = workspace.database_id().zip(self.workspace_id) {
                log::debug!(
                    "Updating workspace id for the terminal, old: {old_id:?}, new: {new_id:?}",
                );
                let db = TerminalDb::global(cx);
                let entity_id = cx.entity_id().as_u64();
                cx.background_spawn(async move {
                    db.update_workspace_id(new_id, old_id, entity_id).await
                })
                .detach();
            }
            self.workspace_id = workspace.database_id();
        }
    }

    fn to_item_events(event: &Self::Event, f: &mut dyn FnMut(ItemEvent)) {
        f(*event)
    }
}

impl SerializableItem for TerminalView {
    fn serialized_item_kind() -> &'static str {
        "Terminal"
    }

    fn cleanup(
        workspace_id: WorkspaceId,
        alive_items: Vec<workspace::ItemId>,
        _window: &mut Window,
        cx: &mut App,
    ) -> Task<anyhow::Result<()>> {
        let db = TerminalDb::global(cx);
        delete_unloaded_items(alive_items, workspace_id, "terminals", &db, cx)
    }

    fn serialize(
        &mut self,
        _workspace: &mut Workspace,
        item_id: workspace::ItemId,
        _closing: bool,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Task<anyhow::Result<()>>> {
        let terminal = self.terminal().read(cx);
        if terminal.task().is_some() {
            return None;
        }

        if !self.needs_serialize {
            return None;
        }

        let workspace_id = self.workspace_id?;
        let cwd = terminal.working_directory();
        let custom_title = self.custom_title.clone();
        self.needs_serialize = false;

        let db = TerminalDb::global(cx);
        Some(cx.background_spawn(async move {
            if let Some(cwd) = cwd {
                db.save_working_directory(item_id, workspace_id, cwd)
                    .await?;
            }
            db.save_custom_title(item_id, workspace_id, custom_title)
                .await?;
            Ok(())
        }))
    }

    fn should_serialize(&self, _: &Self::Event) -> bool {
        self.needs_serialize
    }

    fn deserialize(
        project: Entity<Project>,
        workspace: WeakEntity<Workspace>,
        workspace_id: WorkspaceId,
        item_id: workspace::ItemId,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<anyhow::Result<Entity<Self>>> {
        window.spawn(cx, async move |cx| {
            let (cwd, custom_title) = cx
                .update(|_window, cx| {
                    let db = TerminalDb::global(cx);
                    let from_db = db
                        .get_working_directory(item_id, workspace_id)
                        .log_err()
                        .flatten();
                    let cwd = if from_db
                        .as_ref()
                        .is_some_and(|from_db| !from_db.as_os_str().is_empty())
                    {
                        from_db
                    } else {
                        workspace
                            .upgrade()
                            .and_then(|workspace| default_working_directory(workspace.read(cx), cx))
                    };
                    let custom_title = db
                        .get_custom_title(item_id, workspace_id)
                        .log_err()
                        .flatten()
                        .filter(|title| !title.trim().is_empty());
                    (cwd, custom_title)
                })
                .ok()
                .unwrap_or((None, None));

            let terminal = project
                .update(cx, |project, cx| project.create_terminal_shell(cwd, cx))
                .await?;
            cx.update(|window, cx| {
                cx.new(|cx| {
                    let mut view = TerminalView::new(
                        terminal,
                        workspace,
                        Some(workspace_id),
                        project.downgrade(),
                        window,
                        cx,
                    );
                    if custom_title.is_some() {
                        view.custom_title = custom_title;
                    }
                    view
                })
            })
        })
    }
}

impl SearchableItem for TerminalView {
    type Match = RangeInclusive<AlacPoint>;

    fn supported_options(&self) -> SearchOptions {
        SearchOptions {
            case: false,
            word: false,
            regex: true,
            replacement: false,
            selection: false,
            select_all: false,
            find_in_results: false,
        }
    }

    /// Clear stored matches
    fn clear_matches(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.terminal().update(cx, |term, _| term.matches.clear())
    }

    /// Store matches returned from find_matches somewhere for rendering
    fn update_matches(
        &mut self,
        matches: &[Self::Match],
        _active_match_index: Option<usize>,
        _token: SearchToken,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.terminal()
            .update(cx, |term, _| term.matches = matches.to_vec())
    }

    /// Returns the selection content to pre-load into this search
    fn query_suggestion(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> String {
        self.terminal()
            .read(cx)
            .last_content
            .selection_text
            .clone()
            .unwrap_or_default()
    }

    /// Focus match at given index into the Vec of matches
    fn activate_match(
        &mut self,
        index: usize,
        _: &[Self::Match],
        _token: SearchToken,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.terminal()
            .update(cx, |term, _| term.activate_match(index));
        cx.notify();
    }

    /// Add selections for all matches given.
    fn select_matches(
        &mut self,
        matches: &[Self::Match],
        _token: SearchToken,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.terminal()
            .update(cx, |term, _| term.select_matches(matches));
        cx.notify();
    }

    /// Get all of the matches for this query, should be done on the background
    fn find_matches(
        &mut self,
        query: Arc<SearchQuery>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Vec<Self::Match>> {
        if let Some(s) = regex_search_for_query(&query) {
            self.terminal()
                .update(cx, |term, cx| term.find_matches(s, cx))
        } else {
            Task::ready(vec![])
        }
    }

    /// Reports back to the search toolbar what the active match should be (the selection)
    fn active_match_index(
        &mut self,
        direction: Direction,
        matches: &[Self::Match],
        _token: SearchToken,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<usize> {
        // Selection head might have a value if there's a selection that isn't
        // associated with a match. Therefore, if there are no matches, we should
        // report None, no matter the state of the terminal

        if !matches.is_empty() {
            if let Some(selection_head) = self.terminal().read(cx).selection_head {
                // If selection head is contained in a match. Return that match
                match direction {
                    Direction::Prev => {
                        // If no selection before selection head, return the first match
                        Some(
                            matches
                                .iter()
                                .enumerate()
                                .rev()
                                .find(|(_, search_match)| {
                                    search_match.contains(&selection_head)
                                        || search_match.start() < &selection_head
                                })
                                .map(|(ix, _)| ix)
                                .unwrap_or(0),
                        )
                    }
                    Direction::Next => {
                        // If no selection after selection head, return the last match
                        Some(
                            matches
                                .iter()
                                .enumerate()
                                .find(|(_, search_match)| {
                                    search_match.contains(&selection_head)
                                        || search_match.start() > &selection_head
                                })
                                .map(|(ix, _)| ix)
                                .unwrap_or(matches.len().saturating_sub(1)),
                        )
                    }
                }
            } else {
                // Matches found but no active selection, return the first last one (closest to cursor)
                Some(matches.len().saturating_sub(1))
            }
        } else {
            None
        }
    }
    fn replace(
        &mut self,
        _: &Self::Match,
        _: &SearchQuery,
        _token: SearchToken,
        _window: &mut Window,
        _: &mut Context<Self>,
    ) {
        // Replacement is not supported in terminal view, so this is a no-op.
    }
}

/// Gets the working directory for the given workspace, respecting the user's settings.
/// Falls back to home directory when no project directory is available.
pub(crate) fn default_working_directory(workspace: &Workspace, cx: &App) -> Option<PathBuf> {
    let directory = match &TerminalSettings::get_global(cx).working_directory {
        WorkingDirectory::CurrentFileDirectory => workspace
            .project()
            .read(cx)
            .active_entry_directory(cx)
            .or_else(|| current_project_directory(workspace, cx)),
        WorkingDirectory::CurrentProjectDirectory => current_project_directory(workspace, cx),
        WorkingDirectory::FirstProjectDirectory => first_project_directory(workspace, cx),
        WorkingDirectory::AlwaysHome => None,
        WorkingDirectory::Always { directory } => shellexpand::full(directory)
            .ok()
            .map(|dir| Path::new(&dir.to_string()).to_path_buf())
            .filter(|dir| dir.is_dir()),
    };
    directory.or_else(dirs::home_dir)
}

fn current_project_directory(workspace: &Workspace, cx: &App) -> Option<PathBuf> {
    workspace
        .project()
        .read(cx)
        .active_project_directory(cx)
        .as_deref()
        .map(Path::to_path_buf)
        .or_else(|| first_project_directory(workspace, cx))
}

///Gets the first project's home directory, or the home directory
fn first_project_directory(workspace: &Workspace, cx: &App) -> Option<PathBuf> {
    let worktree = workspace.worktrees(cx).next()?.read(cx);
    let worktree_path = worktree.abs_path();
    if worktree.root_entry()?.is_dir() {
        Some(worktree_path.to_path_buf())
    } else {
        // If worktree is a file, return its parent directory
        worktree_path.parent().map(|p| p.to_path_buf())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;
    use project::{Entry, Project, ProjectPath, Worktree};
    use std::path::{Path, PathBuf};
    use util::paths::PathStyle;
    use util::rel_path::RelPath;
    use workspace::item::test::{TestItem, TestProjectItem};
    use workspace::{AppState, MultiWorkspace, SelectedEntry};

    fn expected_drop_text(paths: &[PathBuf]) -> String {
        let mut text = String::new();
        for path in paths {
            text.push(' ');
            text.push_str(&format!("{path:?}"));
        }
        text.push(' ');
        text
    }

    fn assert_drop_writes_to_terminal(
        pane: &Entity<Pane>,
        terminal_view_index: usize,
        terminal: &Entity<Terminal>,
        dropped: &dyn Any,
        expected_text: &str,
        window: &mut Window,
        cx: &mut Context<MultiWorkspace>,
    ) {
        let _ = terminal.update(cx, |terminal, _| terminal.take_input_log());

        let handled = pane.update(cx, |pane, cx| {
            pane.item_for_index(terminal_view_index)
                .unwrap()
                .handle_drop(pane, dropped, window, cx)
        });
        assert!(handled, "handle_drop should return true for {:?}", dropped);

        let mut input_log = terminal.update(cx, |terminal, _| terminal.take_input_log());
        assert_eq!(input_log.len(), 1, "expected exactly one write to terminal");
        let written =
            String::from_utf8(input_log.remove(0)).expect("terminal write should be valid UTF-8");
        assert_eq!(written, expected_text);
    }

    // Working directory calculation tests

    // No Worktrees in project -> home_dir()
    #[gpui::test]
    async fn no_worktree(cx: &mut TestAppContext) {
        let (project, workspace) = init_test(cx).await;
        cx.read(|cx| {
            let workspace = workspace.read(cx);
            let active_entry = project.read(cx).active_entry();

            //Make sure environment is as expected
            assert!(active_entry.is_none());
            assert!(workspace.worktrees(cx).next().is_none());

            let res = default_working_directory(workspace, cx);
            assert_eq!(res, dirs::home_dir());
            let res = first_project_directory(workspace, cx);
            assert_eq!(res, None);
        });
    }

    // No active entry, but a worktree, worktree is a file -> parent directory
    #[gpui::test]
    async fn no_active_entry_worktree_is_file(cx: &mut TestAppContext) {
        let (project, workspace) = init_test(cx).await;

        create_file_wt(project.clone(), "/root.txt", cx).await;
        cx.read(|cx| {
            let workspace = workspace.read(cx);
            let active_entry = project.read(cx).active_entry();

            //Make sure environment is as expected
            assert!(active_entry.is_none());
            assert!(workspace.worktrees(cx).next().is_some());

            let res = default_working_directory(workspace, cx);
            assert_eq!(res, Some(Path::new("/").to_path_buf()));
            let res = first_project_directory(workspace, cx);
            assert_eq!(res, Some(Path::new("/").to_path_buf()));
        });
    }

    // No active entry, but a worktree, worktree is a folder -> worktree_folder
    #[gpui::test]
    async fn no_active_entry_worktree_is_dir(cx: &mut TestAppContext) {
        let (project, workspace) = init_test(cx).await;

        let (_wt, _entry) = create_folder_wt(project.clone(), "/root/", cx).await;
        cx.update(|cx| {
            let workspace = workspace.read(cx);
            let active_entry = project.read(cx).active_entry();

            assert!(active_entry.is_none());
            assert!(workspace.worktrees(cx).next().is_some());

            let res = default_working_directory(workspace, cx);
            assert_eq!(res, Some(Path::new("/root/").to_path_buf()));
            let res = first_project_directory(workspace, cx);
            assert_eq!(res, Some(Path::new("/root/").to_path_buf()));
        });
    }

    // Active entry with a work tree, worktree is a file -> worktree_folder()
    #[gpui::test]
    async fn active_entry_worktree_is_file(cx: &mut TestAppContext) {
        let (project, workspace) = init_test(cx).await;

        let (_wt, _entry) = create_folder_wt(project.clone(), "/root1/", cx).await;
        let (wt2, entry2) = create_file_wt(project.clone(), "/root2.txt", cx).await;
        insert_active_entry_for(wt2, entry2, project.clone(), cx);

        cx.update(|cx| {
            let workspace = workspace.read(cx);
            let active_entry = project.read(cx).active_entry();

            assert!(active_entry.is_some());

            let res = default_working_directory(workspace, cx);
            assert_eq!(res, Some(Path::new("/root1/").to_path_buf()));
            let res = first_project_directory(workspace, cx);
            assert_eq!(res, Some(Path::new("/root1/").to_path_buf()));
        });
    }

    // Active entry, with a worktree, worktree is a folder -> worktree_folder
    #[gpui::test]
    async fn active_entry_worktree_is_dir(cx: &mut TestAppContext) {
        let (project, workspace) = init_test(cx).await;

        let (_wt, _entry) = create_folder_wt(project.clone(), "/root1/", cx).await;
        let (wt2, entry2) = create_folder_wt(project.clone(), "/root2/", cx).await;
        insert_active_entry_for(wt2, entry2, project.clone(), cx);

        cx.update(|cx| {
            let workspace = workspace.read(cx);
            let active_entry = project.read(cx).active_entry();

            assert!(active_entry.is_some());

            let res = default_working_directory(workspace, cx);
            assert_eq!(res, Some(Path::new("/root2/").to_path_buf()));
            let res = first_project_directory(workspace, cx);
            assert_eq!(res, Some(Path::new("/root1/").to_path_buf()));
        });
    }

    // active_entry_directory: No active entry -> returns None (used by CurrentFileDirectory)
    #[gpui::test]
    async fn active_entry_directory_no_active_entry(cx: &mut TestAppContext) {
        let (project, _workspace) = init_test(cx).await;

        let (_wt, _entry) = create_folder_wt(project.clone(), "/root/", cx).await;

        cx.update(|cx| {
            assert!(project.read(cx).active_entry().is_none());

            let res = project.read(cx).active_entry_directory(cx);
            assert_eq!(res, None);
        });
    }

    // active_entry_directory: Active entry is file -> returns parent directory (used by CurrentFileDirectory)
    #[gpui::test]
    async fn active_entry_directory_active_file(cx: &mut TestAppContext) {
        let (project, _workspace) = init_test(cx).await;

        let (wt, _entry) = create_folder_wt(project.clone(), "/root/", cx).await;
        let entry = create_file_in_worktree(wt.clone(), "src/main.rs", cx).await;
        insert_active_entry_for(wt, entry, project.clone(), cx);

        cx.update(|cx| {
            let res = project.read(cx).active_entry_directory(cx);
            assert_eq!(res, Some(Path::new("/root/src").to_path_buf()));
        });
    }

    // active_entry_directory: Active entry is directory -> returns that directory (used by CurrentFileDirectory)
    #[gpui::test]
    async fn active_entry_directory_active_dir(cx: &mut TestAppContext) {
        let (project, _workspace) = init_test(cx).await;

        let (wt, entry) = create_folder_wt(project.clone(), "/root/", cx).await;
        insert_active_entry_for(wt, entry, project.clone(), cx);

        cx.update(|cx| {
            let res = project.read(cx).active_entry_directory(cx);
            assert_eq!(res, Some(Path::new("/root/").to_path_buf()));
        });
    }

    /// Creates a worktree with 1 file: /root.txt
    pub async fn init_test(cx: &mut TestAppContext) -> (Entity<Project>, Entity<Workspace>) {
        let (project, workspace, _) = init_test_with_window(cx).await;
        (project, workspace)
    }

    /// Creates a worktree with 1 file /root.txt and returns the project, workspace, and window handle.
    async fn init_test_with_window(
        cx: &mut TestAppContext,
    ) -> (
        Entity<Project>,
        Entity<Workspace>,
        gpui::WindowHandle<MultiWorkspace>,
    ) {
        let params = cx.update(AppState::test);
        cx.update(|cx| {
            theme_settings::init(theme::LoadThemes::JustBase, cx);
        });

        let project = Project::test(params.fs.clone(), [], cx).await;
        let window_handle =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window_handle
            .read_with(cx, |mw, _| mw.workspace().clone())
            .unwrap();

        (project, workspace, window_handle)
    }

    /// Creates a file in the given worktree and returns its entry.
    async fn create_file_in_worktree(
        worktree: Entity<Worktree>,
        relative_path: impl AsRef<Path>,
        cx: &mut TestAppContext,
    ) -> Entry {
        cx.update(|cx| {
            worktree.update(cx, |worktree, cx| {
                worktree.create_entry(
                    RelPath::new(relative_path.as_ref(), PathStyle::local())
                        .unwrap()
                        .as_ref()
                        .into(),
                    false,
                    None,
                    cx,
                )
            })
        })
        .await
        .unwrap()
        .into_included()
        .unwrap()
    }

    /// Creates a worktree with 1 folder: /root{suffix}/
    async fn create_folder_wt(
        project: Entity<Project>,
        path: impl AsRef<Path>,
        cx: &mut TestAppContext,
    ) -> (Entity<Worktree>, Entry) {
        create_wt(project, true, path, cx).await
    }

    /// Creates a worktree with 1 file: /root{suffix}.txt
    async fn create_file_wt(
        project: Entity<Project>,
        path: impl AsRef<Path>,
        cx: &mut TestAppContext,
    ) -> (Entity<Worktree>, Entry) {
        create_wt(project, false, path, cx).await
    }

    async fn create_wt(
        project: Entity<Project>,
        is_dir: bool,
        path: impl AsRef<Path>,
        cx: &mut TestAppContext,
    ) -> (Entity<Worktree>, Entry) {
        let (wt, _) = project
            .update(cx, |project, cx| {
                project.find_or_create_worktree(path, true, cx)
            })
            .await
            .unwrap();

        let entry = cx
            .update(|cx| {
                wt.update(cx, |wt, cx| {
                    wt.create_entry(RelPath::empty().into(), is_dir, None, cx)
                })
            })
            .await
            .unwrap()
            .into_included()
            .unwrap();

        (wt, entry)
    }

    pub fn insert_active_entry_for(
        wt: Entity<Worktree>,
        entry: Entry,
        project: Entity<Project>,
        cx: &mut TestAppContext,
    ) {
        cx.update(|cx| {
            let p = ProjectPath {
                worktree_id: wt.read(cx).id(),
                path: entry.path,
            };
            project.update(cx, |project, cx| project.set_active_path(Some(p), cx));
        });
    }

    // Terminal drag/drop test

    #[gpui::test]
    async fn test_handle_drop_writes_paths_for_all_drop_types(cx: &mut TestAppContext) {
        let (project, _workspace, window_handle) = init_test_with_window(cx).await;

        let (worktree, _) = create_folder_wt(project.clone(), "/root/", cx).await;
        let first_entry = create_file_in_worktree(worktree.clone(), "first.txt", cx).await;
        let second_entry = create_file_in_worktree(worktree.clone(), "second.txt", cx).await;

        let worktree_id = worktree.read_with(cx, |worktree, _| worktree.id());
        let first_path = project
            .read_with(cx, |project, cx| {
                project.absolute_path(
                    &ProjectPath {
                        worktree_id,
                        path: first_entry.path.clone(),
                    },
                    cx,
                )
            })
            .unwrap();
        let second_path = project
            .read_with(cx, |project, cx| {
                project.absolute_path(
                    &ProjectPath {
                        worktree_id,
                        path: second_entry.path.clone(),
                    },
                    cx,
                )
            })
            .unwrap();

        let (active_pane, terminal, terminal_view, tab_item) = window_handle
            .update(cx, |multi_workspace, window, cx| {
                let workspace = multi_workspace.workspace().clone();
                let active_pane = workspace.read(cx).active_pane().clone();

                let terminal = cx.new(|cx| {
                    terminal::TerminalBuilder::new_display_only(
                        CursorShape::default(),
                        terminal::terminal_settings::AlternateScroll::On,
                        None,
                        0,
                        cx.background_executor(),
                        PathStyle::local(),
                    )
                    .unwrap()
                    .subscribe(cx)
                });
                let terminal_view = cx.new(|cx| {
                    TerminalView::new(
                        terminal.clone(),
                        workspace.downgrade(),
                        None,
                        project.downgrade(),
                        window,
                        cx,
                    )
                });

                active_pane.update(cx, |pane, cx| {
                    pane.add_item(
                        Box::new(terminal_view.clone()),
                        true,
                        false,
                        None,
                        window,
                        cx,
                    );
                });

                let tab_project_item = cx.new(|_| TestProjectItem {
                    entry_id: Some(second_entry.id),
                    project_path: Some(ProjectPath {
                        worktree_id,
                        path: second_entry.path.clone(),
                    }),
                    is_dirty: false,
                });
                let tab_item =
                    cx.new(|cx| TestItem::new(cx).with_project_items(&[tab_project_item]));
                active_pane.update(cx, |pane, cx| {
                    pane.add_item(Box::new(tab_item.clone()), true, false, None, window, cx);
                });

                (active_pane, terminal, terminal_view, tab_item)
            })
            .unwrap();

        cx.run_until_parked();

        window_handle
            .update(cx, |multi_workspace, window, cx| {
                let workspace = multi_workspace.workspace().clone();
                let terminal_view_index =
                    active_pane.read(cx).index_for_item(&terminal_view).unwrap();
                let dragged_tab_index = active_pane.read(cx).index_for_item(&tab_item).unwrap();

                assert!(
                    workspace.read(cx).pane_for(&terminal_view).is_some(),
                    "terminal view not registered with workspace after run_until_parked"
                );

                // Dragging an external file should write its path to the terminal
                let external_paths = ExternalPaths(vec![first_path.clone()].into());
                assert_drop_writes_to_terminal(
                    &active_pane,
                    terminal_view_index,
                    &terminal,
                    &external_paths,
                    &expected_drop_text(std::slice::from_ref(&first_path)),
                    window,
                    cx,
                );

                // Dragging a tab should write the path of the tab's item to the terminal
                let dragged_tab = DraggedTab {
                    pane: active_pane.clone(),
                    item: Box::new(tab_item.clone()),
                    ix: dragged_tab_index,
                    detail: 0,
                    is_active: false,
                };
                assert_drop_writes_to_terminal(
                    &active_pane,
                    terminal_view_index,
                    &terminal,
                    &dragged_tab,
                    &expected_drop_text(std::slice::from_ref(&second_path)),
                    window,
                    cx,
                );

                // Dragging multiple selections should write both paths to the terminal
                let dragged_selection = DraggedSelection {
                    active_selection: SelectedEntry {
                        worktree_id,
                        entry_id: first_entry.id,
                    },
                    marked_selections: Arc::from([
                        SelectedEntry {
                            worktree_id,
                            entry_id: first_entry.id,
                        },
                        SelectedEntry {
                            worktree_id,
                            entry_id: second_entry.id,
                        },
                    ]),
                };
                assert_drop_writes_to_terminal(
                    &active_pane,
                    terminal_view_index,
                    &terminal,
                    &dragged_selection,
                    &expected_drop_text(&[first_path.clone(), second_path.clone()]),
                    window,
                    cx,
                );

                // Dropping a project entry should write the entry's path to the terminal
                let dropped_entry_id = first_entry.id;
                assert_drop_writes_to_terminal(
                    &active_pane,
                    terminal_view_index,
                    &terminal,
                    &dropped_entry_id,
                    &expected_drop_text(&[first_path]),
                    window,
                    cx,
                );
            })
            .unwrap();
    }

    // Terminal rename tests

    #[gpui::test]
    async fn test_custom_title_initially_none(cx: &mut TestAppContext) {
        cx.executor().allow_parking();

        let (project, workspace) = init_test(cx).await;

        let terminal = project
            .update(cx, |project, cx| project.create_terminal_shell(None, cx))
            .await
            .unwrap();

        let terminal_view = cx
            .add_window(|window, cx| {
                TerminalView::new(
                    terminal,
                    workspace.downgrade(),
                    None,
                    project.downgrade(),
                    window,
                    cx,
                )
            })
            .root(cx)
            .unwrap();

        terminal_view.update(cx, |view, _cx| {
            assert!(view.custom_title().is_none());
        });
    }

    #[gpui::test]
    async fn test_set_custom_title(cx: &mut TestAppContext) {
        cx.executor().allow_parking();

        let (project, workspace) = init_test(cx).await;

        let terminal = project
            .update(cx, |project, cx| project.create_terminal_shell(None, cx))
            .await
            .unwrap();

        let terminal_view = cx
            .add_window(|window, cx| {
                TerminalView::new(
                    terminal,
                    workspace.downgrade(),
                    None,
                    project.downgrade(),
                    window,
                    cx,
                )
            })
            .root(cx)
            .unwrap();

        terminal_view.update(cx, |view, cx| {
            view.set_custom_title(Some("frontend".to_string()), cx);
            assert_eq!(view.custom_title(), Some("frontend"));
        });
    }

    #[gpui::test]
    async fn test_set_custom_title_empty_becomes_none(cx: &mut TestAppContext) {
        cx.executor().allow_parking();

        let (project, workspace) = init_test(cx).await;

        let terminal = project
            .update(cx, |project, cx| project.create_terminal_shell(None, cx))
            .await
            .unwrap();

        let terminal_view = cx
            .add_window(|window, cx| {
                TerminalView::new(
                    terminal,
                    workspace.downgrade(),
                    None,
                    project.downgrade(),
                    window,
                    cx,
                )
            })
            .root(cx)
            .unwrap();

        terminal_view.update(cx, |view, cx| {
            view.set_custom_title(Some("test".to_string()), cx);
            assert_eq!(view.custom_title(), Some("test"));

            view.set_custom_title(Some("".to_string()), cx);
            assert!(view.custom_title().is_none());

            view.set_custom_title(Some("  ".to_string()), cx);
            assert!(view.custom_title().is_none());
        });
    }

    #[gpui::test]
    async fn test_custom_title_marks_needs_serialize(cx: &mut TestAppContext) {
        cx.executor().allow_parking();

        let (project, workspace) = init_test(cx).await;

        let terminal = project
            .update(cx, |project, cx| project.create_terminal_shell(None, cx))
            .await
            .unwrap();

        let terminal_view = cx
            .add_window(|window, cx| {
                TerminalView::new(
                    terminal,
                    workspace.downgrade(),
                    None,
                    project.downgrade(),
                    window,
                    cx,
                )
            })
            .root(cx)
            .unwrap();

        terminal_view.update(cx, |view, cx| {
            view.needs_serialize = false;
            view.set_custom_title(Some("new_label".to_string()), cx);
            assert!(view.needs_serialize);
        });
    }

    #[gpui::test]
    async fn test_tab_content_uses_custom_title(cx: &mut TestAppContext) {
        cx.executor().allow_parking();

        let (project, workspace) = init_test(cx).await;

        let terminal = project
            .update(cx, |project, cx| project.create_terminal_shell(None, cx))
            .await
            .unwrap();

        let terminal_view = cx
            .add_window(|window, cx| {
                TerminalView::new(
                    terminal,
                    workspace.downgrade(),
                    None,
                    project.downgrade(),
                    window,
                    cx,
                )
            })
            .root(cx)
            .unwrap();

        terminal_view.update(cx, |view, cx| {
            view.set_custom_title(Some("my-server".to_string()), cx);
            let text = view.tab_content_text(0, cx);
            assert_eq!(text.as_ref(), "my-server");
        });

        terminal_view.update(cx, |view, cx| {
            view.set_custom_title(None, cx);
            let text = view.tab_content_text(0, cx);
            assert_ne!(text.as_ref(), "my-server");
        });
    }

    #[gpui::test]
    async fn test_inline_terminal_displays_all_of_its_lines(cx: &mut TestAppContext) {
        let (project, workspace) = init_test(cx).await;
        let terminal = cx.new(|cx| {
            terminal::TerminalBuilder::new_display_only(
                CursorShape::default(),
                terminal::terminal_settings::AlternateScroll::On,
                None,
                0,
                cx.background_executor(),
                PathStyle::local(),
            )
            .subscribe(cx)
        });
        let (terminal_view, cx) = cx.add_window_view(|window, cx| {
            let mut terminal_view = TerminalView::new(
                terminal.clone(),
                workspace.downgrade(),
                None,
                project.downgrade(),
                window,
                cx,
            );
            terminal_view.set_embedded_mode(None, cx);
            terminal_view
        });

        for _ in 1..=20 {
            terminal.update(cx, |terminal, cx| {
                terminal.write_output(b"line\n", cx);
            });
            cx.draw(
                gpui::Point::default(),
                gpui::size(px(400.), px(100.)),
                |_, _| terminal_view.clone().into_any_element(),
            );
            terminal.read_with(cx, |terminal, _| {
                assert_eq!(terminal.viewport_lines(), terminal.total_lines());
            })
        }
    }

    #[gpui::test]
    async fn test_tab_content_shows_terminal_title_when_custom_title_directly_set_empty(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();

        let (project, workspace) = init_test(cx).await;

        let terminal = project
            .update(cx, |project, cx| project.create_terminal_shell(None, cx))
            .await
            .unwrap();

        let terminal_view = cx
            .add_window(|window, cx| {
                TerminalView::new(
                    terminal,
                    workspace.downgrade(),
                    None,
                    project.downgrade(),
                    window,
                    cx,
                )
            })
            .root(cx)
            .unwrap();

        terminal_view.update(cx, |view, cx| {
            view.custom_title = Some("".to_string());
            let text = view.tab_content_text(0, cx);
            assert!(
                !text.is_empty(),
                "Tab should show terminal title, not empty string; got: '{}'",
                text
            );
        });

        terminal_view.update(cx, |view, cx| {
            view.custom_title = Some("   ".to_string());
            let text = view.tab_content_text(0, cx);
            assert!(
                !text.is_empty() && text.as_ref() != "   ",
                "Tab should show terminal title, not whitespace; got: '{}'",
                text
            );
        });
    }

    // Agent attention detection tests

    /// Creates a display-only (no PTY) terminal hosted in a TerminalView
    /// that's marked as an AI agent terminal, plus a collector for the
    /// `AgentAttentionEvent`s it emits.
    async fn init_agent_attention_test(
        cx: &mut TestAppContext,
    ) -> (
        Entity<TerminalView>,
        std::rc::Rc<std::cell::RefCell<Vec<AgentAttentionEvent>>>,
        Subscription,
    ) {
        let (project, workspace) = init_test(cx).await;

        let terminal_view = cx
            .add_window(|window, cx| {
                let terminal = cx.new(|cx| {
                    terminal::TerminalBuilder::new_display_only(
                        CursorShape::default(),
                        terminal::terminal_settings::AlternateScroll::On,
                        None,
                        0,
                        cx.background_executor(),
                        PathStyle::local(),
                    )
                    .unwrap()
                    .subscribe(cx)
                });
                let mut view = TerminalView::new(
                    terminal,
                    workspace.downgrade(),
                    None,
                    project.downgrade(),
                    window,
                    cx,
                );
                view.agent_icon = Some(ui::IconName::AiClaude);
                view.agent_name = Some("Claude Code".to_string());
                view
            })
            .root(cx)
            .unwrap();

        let events = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let subscription = cx.update(|cx| {
            cx.subscribe(&terminal_view, {
                let events = events.clone();
                move |_, event: &AgentAttentionEvent, _| events.borrow_mut().push(*event)
            })
        });

        // Let the window finish its initial layout (which calls
        // `Terminal::set_size`) before tests start writing output, so they
        // control the resize-suppression window themselves.
        cx.run_until_parked();

        (terminal_view, events, subscription)
    }

    #[gpui::test]
    async fn test_agent_bell_raises_attention_once(cx: &mut TestAppContext) {
        let (terminal_view, events, _subscription) = init_agent_attention_test(cx).await;

        terminal_view.update(cx, |view, cx| {
            view.has_had_input = true;
            view.note_agent_bell(cx);
        });
        cx.run_until_parked();
        assert_eq!(
            events.borrow().as_slice(),
            &[AgentAttentionEvent::Requested {
                reason: AgentAttentionReason::Bell
            }]
        );

        // A re-ring inside the dedup window is collapsed into the first.
        terminal_view.update(cx, |view, cx| view.note_agent_bell(cx));
        cx.run_until_parked();
        assert_eq!(events.borrow().len(), 1, "bell re-ring should be deduped");
    }

    #[gpui::test]
    async fn test_agent_notification_raises_attention(cx: &mut TestAppContext) {
        let (terminal_view, events, _subscription) = init_agent_attention_test(cx).await;

        // An OSC 9 / OSC 777 desktop notification is an explicit signal: it
        // raises attention immediately, without any prior turn tracking or
        // input (unlike the quiet-output fallback).
        terminal_view.update(cx, |view, cx| view.note_agent_notification(cx));
        cx.run_until_parked();
        assert_eq!(
            events.borrow().as_slice(),
            &[AgentAttentionEvent::Requested {
                reason: AgentAttentionReason::Bell
            }]
        );

        // It collapses with the bell / quiet fallbacks for the same turn.
        terminal_view.update(cx, |view, cx| view.note_agent_bell(cx));
        cx.run_until_parked();
        assert_eq!(
            events.borrow().len(),
            1,
            "notification then bell should be deduped"
        );
    }

    #[gpui::test]
    async fn test_agent_quiet_raises_attention_after_qualifying_burst(cx: &mut TestAppContext) {
        let (terminal_view, events, _subscription) = init_agent_attention_test(cx).await;

        terminal_view.update(cx, |view, cx| {
            view.has_had_input = true;
            view.note_agent_submit(cx);
            // Fabricate a long output burst that just went quiet (Instants
            // are real time, which tests can't advance — the timer clock is
            // virtual, so arm it and let it fire below).
            view.turn_first_output_at = Some(Instant::now() - Duration::from_secs(30));
            view.turn_last_output_at = Some(Instant::now());
            view.arm_agent_quiet_timer(cx);
        });

        cx.executor().advance_clock(Duration::from_secs(6));
        cx.run_until_parked();

        assert_eq!(
            events.borrow().as_slice(),
            &[AgentAttentionEvent::Requested {
                reason: AgentAttentionReason::WentQuiet
            }]
        );
        terminal_view.update(cx, |view, _| {
            assert!(!view.turn_active, "turn ends once attention is raised");
        });
    }

    #[gpui::test]
    async fn test_agent_quiet_ignores_trivial_burst(cx: &mut TestAppContext) {
        let (terminal_view, events, _subscription) = init_agent_attention_test(cx).await;

        terminal_view.update(cx, |view, cx| {
            view.has_had_input = true;
            view.note_agent_submit(cx);
            // A burst much shorter than MIN_ACTIVITY (the echo of an empty
            // Enter press).
            let now = Instant::now();
            view.turn_first_output_at = Some(now - Duration::from_millis(100));
            view.turn_last_output_at = Some(now);
            view.arm_agent_quiet_timer(cx);
        });

        cx.executor().advance_clock(Duration::from_secs(6));
        cx.run_until_parked();

        assert!(
            events.borrow().is_empty(),
            "a trivial output burst must not raise attention"
        );
        terminal_view.update(cx, |view, _| {
            assert!(!view.turn_active, "the turn still ends quietly");
        });
    }

    #[gpui::test]
    async fn test_agent_quiet_requires_submit(cx: &mut TestAppContext) {
        let (terminal_view, events, _subscription) = init_agent_attention_test(cx).await;

        // Agent output arrives without the user ever submitting a turn
        // (e.g. the CLI's startup banner finishing to draw).
        terminal_view.update(cx, |view, cx| {
            view.has_had_input = true;
            let terminal = view.terminal().clone();
            terminal.update(cx, |terminal, cx| {
                terminal.write_output(b"startup banner\n", cx);
            });
        });

        cx.executor().advance_clock(Duration::from_secs(10));
        cx.run_until_parked();

        assert!(
            events.borrow().is_empty(),
            "output without a submitted turn must not raise attention"
        );
    }

    #[gpui::test]
    async fn test_agent_focus_does_not_reset_turn(cx: &mut TestAppContext) {
        let (terminal_view, events, _subscription) = init_agent_attention_test(cx).await;

        terminal_view.update(cx, |view, cx| {
            view.has_had_input = true;
            view.note_agent_submit(cx);
            view.turn_first_output_at = Some(Instant::now() - Duration::from_secs(30));
            view.turn_last_output_at = Some(Instant::now());
            view.arm_agent_quiet_timer(cx);

            // The user glances at the working agent (focus in/out). This must
            // acknowledge nothing (no attention pending) and must NOT stop
            // the in-progress turn from completing later.
            view.note_agent_focus_change();
            view.clear_agent_attention(cx);
            assert!(view.turn_active, "focus must not reset an active turn");
        });

        cx.executor().advance_clock(Duration::from_secs(6));
        cx.run_until_parked();

        assert_eq!(
            events.borrow().as_slice(),
            &[AgentAttentionEvent::Requested {
                reason: AgentAttentionReason::WentQuiet
            }],
            "completion is still detected after the user glanced at the terminal"
        );
    }

    #[gpui::test]
    async fn test_agent_attention_cleared_on_user_input(cx: &mut TestAppContext) {
        let (terminal_view, events, _subscription) = init_agent_attention_test(cx).await;

        terminal_view.update(cx, |view, cx| {
            view.has_had_input = true;
            view.note_agent_bell(cx);
        });
        cx.run_until_parked();

        terminal_view.update(cx, |view, cx| {
            view.note_user_input(cx);
        });
        cx.run_until_parked();

        assert_eq!(
            events.borrow().as_slice(),
            &[
                AgentAttentionEvent::Requested {
                    reason: AgentAttentionReason::Bell
                },
                AgentAttentionEvent::Cleared,
            ]
        );
    }

    #[gpui::test]
    async fn test_regular_terminal_never_raises_attention(cx: &mut TestAppContext) {
        let (terminal_view, events, _subscription) = init_agent_attention_test(cx).await;

        terminal_view.update(cx, |view, cx| {
            // Strip the agent marker: this is now a plain terminal.
            view.agent_icon = None;
            view.agent_name = None;
            view.has_had_input = true;

            view.note_agent_bell(cx);
            view.note_agent_submit(cx);
            view.turn_first_output_at = Some(Instant::now() - Duration::from_secs(30));
            view.turn_last_output_at = Some(Instant::now());
            view.arm_agent_quiet_timer(cx);
        });

        cx.executor().advance_clock(Duration::from_secs(10));
        cx.run_until_parked();

        assert!(
            events.borrow().is_empty(),
            "non-agent terminals must never raise agent attention"
        );
    }

    #[gpui::test]
    async fn test_agent_output_fingerprint_filters_noop_redraws(cx: &mut TestAppContext) {
        let (terminal_view, _events, _subscription) = init_agent_attention_test(cx).await;

        // Real output (changes the grid) is counted; cursor-visibility
        // toggles (no grid/cursor change) are not.
        terminal_view.update(cx, |view, cx| {
            view.has_had_input = true;
            view.note_agent_submit(cx);
            let terminal = view.terminal().clone();
            terminal.update(cx, |terminal, cx| {
                terminal.backdate_last_resize(Duration::from_secs(60));
                terminal.write_output(b"the agent says things\n", cx);
            });
        });
        cx.run_until_parked();

        let after_real_output = terminal_view.update(cx, |view, _| {
            assert!(
                view.turn_first_output_at.is_some(),
                "real output must be counted"
            );
            view.turn_last_output_at
        });

        terminal_view.update(cx, |view, cx| {
            let terminal = view.terminal().clone();
            terminal.update(cx, |terminal, cx| {
                // Hide + show cursor: produces a Wakeup but leaves the grid
                // and cursor position untouched.
                terminal.write_output(b"\x1b[?25l\x1b[?25h", cx);
            });
        });
        cx.run_until_parked();

        terminal_view.update(cx, |view, _| {
            assert_eq!(
                view.turn_last_output_at, after_real_output,
                "no-op redraws must not be counted as agent output"
            );
        });
    }

    #[gpui::test]
    async fn test_agent_output_suppressed_right_after_user_input(cx: &mut TestAppContext) {
        let (terminal_view, _events, _subscription) = init_agent_attention_test(cx).await;

        terminal_view.update(cx, |view, cx| {
            // Real flow: the keystroke that submits the turn anchors the
            // suppression window. Backdate the resize so this test exercises
            // ONLY the user-input suppression.
            view.note_user_input(cx);
            view.note_agent_submit(cx);
            let terminal = view.terminal().clone();
            terminal.update(cx, |terminal, cx| {
                terminal.backdate_last_resize(Duration::from_secs(60));
                terminal.write_output(b"echo of the user's prompt", cx);
            });
        });
        cx.run_until_parked();

        terminal_view.update(cx, |view, _| {
            assert!(
                view.turn_first_output_at.is_none(),
                "output within the user-input suppression window is an echo, not agent output"
            );
        });
    }
}
