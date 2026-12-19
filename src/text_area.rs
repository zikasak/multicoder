//! A minimal multi-line text area built on GPUI's input primitives.
//!
//! Supports typing (incl. IME composition), newlines, soft wrapping, vertical
//! scrolling that follows the cursor, cursor movement in all four directions,
//! shift-selection, mouse selection, and clipboard actions.
//!
//! Also hosts the conversation's model selector: a chip in the prompt's
//! footer showing the provider, model and thinking effort, which expands
//! into a modal picker (search, provider rail, model list, thinking levels)
//! while the conversation has not started yet.

use std::ops::Range;

use gpui::{
    Action, App, AvailableSpace, Bounds, ClipboardItem, Context, CursorStyle, ElementId,
    ElementInputHandler, Entity, EntityInputHandler, EventEmitter, FocusHandle, Focusable, Font,
    GlobalElementId, Hsla, KeyBinding, KeyBindingContextPredicate, LayoutId, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, PaintQuad, Pixels, Point, ScrollHandle,
    SharedString, Style, TextRun, UTF16Selection, UnderlineStyle, Window, WrappedLine, actions,
    div, fill, point, prelude::*, px, relative, rgb, rgba, size,
};
use unicode_segmentation::UnicodeSegmentation;

use crate::mentions;
use crate::scrollbar::{Scrollbar, ScrollbarState};
use crate::workspace::Workspace;

const KEY_CONTEXT: &str = "TextArea";
/// Key context of the model picker modal; its actions navigate and confirm.
const MODEL_MODAL_KEY_CONTEXT: &str = "ModelModal";
/// Key context of the modal's search field; its actions edit the query.
const SEARCH_FIELD_KEY_CONTEXT: &str = "SearchField";
/// Placeholder of the modal's search field.
const SEARCH_PLACEHOLDER: &str = "Search models…";
/// Inner padding of the text area; also the margin kept around the cursor
/// when scrolling it into view.
const PADDING: Pixels = px(16.);
/// Width of the scrollbar overlay; it sits inside the right padding.
const SCROLLBAR_WIDTH: Pixels = px(12.);

actions!(
    text_area,
    [
        Backspace,
        Delete,
        Left,
        Right,
        Up,
        Down,
        SelectLeft,
        SelectRight,
        SelectUp,
        SelectDown,
        SelectAll,
        Home,
        End,
        DocStart,
        DocEnd,
        Newline,
        Paste,
        Cut,
        Copy,
        Submit,
        ModalClose,
        ModalSelect,
        ModalUp,
        ModalDown,
        MentionEscape,
    ]
);

/// Emitted when the user sends the text with the send button or cmd-enter.
pub struct Submitted;

/// Emitted when the user clicks the model selector chip.
pub struct ToggleSelector;

/// Emitted when the text around the caret starts, changes or drops an
/// `@` mention query, so the workspace can open its file picker.
pub struct MentionTrigger {
    /// The active query, or `None` when the text no longer forms one.
    pub trigger: Option<mentions::Trigger>,
}

/// Which navigation key the user pressed while the mention picker is open.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum MentionKey {
    Up,
    Down,
    Select,
    Dismiss,
}

/// Emitted when a navigation key is pressed while the mention picker is
/// open. The prompt keeps focus and types the query, so the workspace —
/// not a focused picker — drives the list from these.
pub struct MentionKeyEvent {
    pub key: MentionKey,
}

impl EventEmitter<Submitted> for TextArea {}

impl EventEmitter<ToggleSelector> for TextArea {}

impl EventEmitter<MentionTrigger> for TextArea {}

impl EventEmitter<MentionKeyEvent> for TextArea {}

/// How much thinking a model spends on a turn, as offered in the picker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThinkingEffort {
    Off,
    Low,
    Medium,
    High,
    ExtraHigh,
}

impl ThinkingEffort {
    /// Every level, lowest first.
    pub const ALL: [ThinkingEffort; 5] = [
        Self::Off,
        Self::Low,
        Self::Medium,
        Self::High,
        Self::ExtraHigh,
    ];

    /// The label the picker shows for this level.
    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::Low => "Low",
            Self::Medium => "Medium",
            Self::High => "High",
            Self::ExtraHigh => "Extra High",
        }
    }
}

/// Registers the key bindings used by [`TextArea`]. Call once at startup.
pub fn bind_keys(cx: &mut App) {
    let ctx = Some(KEY_CONTEXT);
    cx.bind_keys([
        KeyBinding::new("backspace", Backspace, ctx),
        KeyBinding::new("delete", Delete, ctx),
        KeyBinding::new("left", Left, ctx),
        KeyBinding::new("right", Right, ctx),
        KeyBinding::new("up", Up, ctx),
        KeyBinding::new("down", Down, ctx),
        KeyBinding::new("shift-left", SelectLeft, ctx),
        KeyBinding::new("shift-right", SelectRight, ctx),
        KeyBinding::new("shift-up", SelectUp, ctx),
        KeyBinding::new("shift-down", SelectDown, ctx),
        KeyBinding::new("home", Home, ctx),
        KeyBinding::new("end", End, ctx),
        KeyBinding::new("cmd-left", Home, ctx),
        KeyBinding::new("cmd-right", End, ctx),
        KeyBinding::new("cmd-up", DocStart, ctx),
        KeyBinding::new("cmd-down", DocEnd, ctx),
        KeyBinding::new("enter", Newline, ctx),
        KeyBinding::new("shift-enter", Newline, ctx),
        KeyBinding::new("cmd-enter", Submit, ctx),
        // Escape closes the mention picker while it is open; with no
        // picker open it is a no-op, as it always was.
        KeyBinding::new("escape", MentionEscape, ctx),
    ]);
    let modal = Some(MODEL_MODAL_KEY_CONTEXT);
    cx.bind_keys([
        KeyBinding::new("escape", ModalClose, modal),
        KeyBinding::new("enter", ModalSelect, modal),
        KeyBinding::new("up", ModalUp, modal),
        KeyBinding::new("down", ModalDown, modal),
    ]);
    // The search field is a text input of its own, so it binds the editing keys.
    // Enter, up, down and escape are left to the modal: they confirm the picker,
    // move its highlight and close it, even while the query has focus.
    let search = Some(SEARCH_FIELD_KEY_CONTEXT);
    cx.bind_keys([
        KeyBinding::new("backspace", Backspace, search),
        KeyBinding::new("delete", Delete, search),
        KeyBinding::new("left", Left, search),
        KeyBinding::new("right", Right, search),
        KeyBinding::new("shift-left", SelectLeft, search),
        KeyBinding::new("shift-right", SelectRight, search),
        KeyBinding::new("home", Home, search),
        KeyBinding::new("end", End, search),
        KeyBinding::new("cmd-left", Home, search),
        KeyBinding::new("cmd-right", End, search),
    ]);

    // The editing chords resolve per platform: cmd-a/x/c/v on macOS,
    // ctrl-a/x/c/v on Linux and Windows. `KeyBinding::new` parses without an
    // OS, so it cannot resolve the platform-independent `secondary-` prefix;
    // `load` resolves it against the host OS.
    fn secondary_binding(
        keystroke: &str,
        action: impl Action,
        context: &str,
        cx: &App,
    ) -> KeyBinding {
        KeyBinding::load(
            keystroke,
            Box::new(action),
            Some(KeyBindingContextPredicate::parse(context).unwrap().into()),
            false,
            None,
            cx,
        )
        .unwrap()
    }
    let bindings = [
        secondary_binding("secondary-a", SelectAll, KEY_CONTEXT, cx),
        secondary_binding("secondary-x", Cut, KEY_CONTEXT, cx),
        secondary_binding("secondary-c", Copy, KEY_CONTEXT, cx),
        secondary_binding("secondary-v", Paste, KEY_CONTEXT, cx),
        secondary_binding("secondary-a", SelectAll, SEARCH_FIELD_KEY_CONTEXT, cx),
        secondary_binding("secondary-x", Cut, SEARCH_FIELD_KEY_CONTEXT, cx),
        secondary_binding("secondary-c", Copy, SEARCH_FIELD_KEY_CONTEXT, cx),
        secondary_binding("secondary-v", Paste, SEARCH_FIELD_KEY_CONTEXT, cx),
    ];
    cx.bind_keys(bindings);
}

pub struct TextArea {
    focus_handle: FocusHandle,
    scroll_handle: ScrollHandle,
    scrollbar: ScrollbarState,
    content: String,
    /// Bumped on every content change so stale layouts can be detected.
    revision: u64,
    placeholder: SharedString,
    selected_range: Range<usize>,
    selection_reversed: bool,
    /// The cursor sits at a soft wrap and is shown at the end of the earlier
    /// row rather than the start of the next one.
    cursor_upstream: bool,
    marked_range: Option<Range<usize>>,
    is_selecting: bool,
    /// Horizontal position kept while moving up/down through rows.
    goal_x: Option<Pixels>,
    /// Scroll the cursor into view on the next frame.
    autoscroll: bool,
    /// Layout from the last paint, used for hit-testing and cursor movement.
    last_layout: Option<Layout>,
    /// How tall the area may grow, as a fraction of the window height.
    max_height_fraction: f32,
    /// Shows a send button and enables cmd-enter to emit [`Submitted`].
    submittable: bool,
    /// What the model selector chip shows: the provider serving the model.
    selector_provider: SharedString,
    /// What the model selector chip shows: the model's name.
    selector_model: SharedString,
    /// What the model selector chip shows: the thinking effort in use.
    selector_thinking: ThinkingEffort,
    /// Whether clicking the chip opens the model picker. False once the
    /// conversation has started; the model is then fixed.
    selector_expandable: bool,
    /// The mention query the last content change formed, so only a
    /// change in it is emitted.
    last_trigger: Option<mentions::Trigger>,
    /// Swallows the next trigger change, so landing a mentioned file's
    /// path does not immediately reopen the picker.
    silence_trigger: bool,
    /// Whether the mention picker is open. While it is, the navigation
    /// keys drive the picker instead of the cursor and newline.
    mention_open: bool,
}

/// One painted row of text. A logical line becomes several rows when wrapped.
#[derive(Clone)]
struct VisualRow {
    /// Index into [`Layout::lines`].
    line_ix: usize,
    /// Byte offset in the content where the logical line starts.
    line_start: usize,
    /// Byte range of this row in the content.
    range: Range<usize>,
    /// Whether this is the last row of its logical line.
    is_line_end: bool,
    /// X position of the row start within the unwrapped line layout.
    start_x: Pixels,
}

struct Layout {
    revision: u64,
    lines: Vec<WrappedLine>,
    rows: Vec<VisualRow>,
    bounds: Bounds<Pixels>,
    line_height: Pixels,
}

impl Layout {
    fn build(
        revision: u64,
        lines: Vec<WrappedLine>,
        bounds: Bounds<Pixels>,
        line_height: Pixels,
    ) -> Self {
        let mut rows = Vec::new();
        let mut line_start = 0;
        for (line_ix, line) in lines.iter().enumerate() {
            let unwrapped = &line.unwrapped_layout;
            let mut row_start = 0;
            let breaks = line
                .wrap_boundaries()
                .iter()
                .map(|b| unwrapped.runs[b.run_ix].glyphs[b.glyph_ix].index)
                .chain([line.len()]);
            let mut breaks = breaks.peekable();
            while let Some(row_end) = breaks.next() {
                rows.push(VisualRow {
                    line_ix,
                    line_start,
                    range: line_start + row_start..line_start + row_end,
                    is_line_end: breaks.peek().is_none(),
                    start_x: unwrapped.x_for_index(row_start),
                });
                row_start = row_end;
            }
            line_start += line.len() + 1;
        }
        Self {
            revision,
            lines,
            rows,
            bounds,
            line_height,
        }
    }

    /// The row the cursor at `offset` is displayed on. An offset at a soft
    /// wrap belongs to the start of the following row, unless `upstream`
    /// places it at the end of the earlier row.
    fn row_for_offset(&self, offset: usize, upstream: bool) -> usize {
        self.rows
            .iter()
            .position(|row| {
                offset >= row.range.start
                    && (offset < row.range.end
                        || (offset == row.range.end
                            && (row.is_line_end || (upstream && offset > row.range.start))))
            })
            .unwrap_or(self.rows.len().saturating_sub(1))
    }

    fn x_for_offset(&self, row: usize, offset: usize) -> Pixels {
        let row = &self.rows[row];
        self.lines[row.line_ix]
            .unwrapped_layout
            .x_for_index(offset - row.line_start)
            - row.start_x
    }

    fn row_top(&self, row: usize) -> Pixels {
        self.bounds.top() + self.line_height * row as f32
    }

    /// The content offset closest to horizontal position `x` on `row`, and
    /// whether it is the end of a soft-wrapped row (upstream affinity), so
    /// the cursor stays after this row's last character instead of jumping
    /// to the start of the next row.
    fn offset_for_x(&self, row: usize, x: Pixels) -> (usize, bool) {
        let row = &self.rows[row];
        let line = &self.lines[row.line_ix];
        let local = line.unwrapped_layout.closest_index_for_x(x + row.start_x);
        let offset = row.line_start
            + local.clamp(
                row.range.start - row.line_start,
                row.range.end - row.line_start,
            );
        let upstream = !row.is_line_end && offset == row.range.end && offset > row.range.start;
        (offset, upstream)
    }

    fn offset_for_position(&self, position: Point<Pixels>) -> (usize, bool) {
        if position.y < self.bounds.top() {
            return (0, false);
        }
        let row = ((position.y - self.bounds.top()) / self.line_height).floor() as usize;
        match self.rows.get(row) {
            Some(_) => self.offset_for_x(row, position.x - self.bounds.left()),
            None => (self.rows.last().map_or(0, |row| row.range.end), false),
        }
    }
}

impl TextArea {
    pub fn new(placeholder: impl Into<SharedString>, cx: &mut Context<Self>) -> Self {
        Self {
            focus_handle: cx.focus_handle(),
            scroll_handle: ScrollHandle::new(),
            scrollbar: ScrollbarState::default(),
            content: String::new(),
            revision: 0,
            placeholder: placeholder.into(),
            selected_range: 0..0,
            selection_reversed: false,
            cursor_upstream: false,
            marked_range: None,
            is_selecting: false,
            goal_x: None,
            autoscroll: false,
            last_layout: None,
            max_height_fraction: 0.7,
            submittable: false,
            selector_provider: "".into(),
            selector_model: "".into(),
            selector_thinking: ThinkingEffort::Off,
            selector_expandable: true,
            last_trigger: None,
            silence_trigger: false,
            mention_open: false,
        }
    }

    // --- Actions -----------------------------------------------------------

    fn left(&mut self, _: &Left, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            self.move_to(self.previous_boundary(self.cursor_offset()), window, cx);
        } else {
            self.move_to(self.selected_range.start, window, cx)
        }
    }

    fn right(&mut self, _: &Right, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            self.move_to(self.next_boundary(self.cursor_offset()), window, cx);
        } else {
            self.move_to(self.selected_range.end, window, cx)
        }
    }

    fn up(&mut self, _: &Up, window: &mut Window, cx: &mut Context<Self>) {
        if self.mention_open {
            cx.emit(MentionKeyEvent {
                key: MentionKey::Up,
            });
            return;
        }
        self.move_vertically(-1, false, window, cx);
    }

    fn down(&mut self, _: &Down, window: &mut Window, cx: &mut Context<Self>) {
        if self.mention_open {
            cx.emit(MentionKeyEvent {
                key: MentionKey::Down,
            });
            return;
        }
        self.move_vertically(1, false, window, cx);
    }

    fn select_left(&mut self, _: &SelectLeft, window: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.previous_boundary(self.cursor_offset()), window, cx);
    }

    fn select_right(&mut self, _: &SelectRight, window: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.next_boundary(self.cursor_offset()), window, cx);
    }

    fn select_up(&mut self, _: &SelectUp, window: &mut Window, cx: &mut Context<Self>) {
        self.move_vertically(-1, true, window, cx);
    }

    fn select_down(&mut self, _: &SelectDown, window: &mut Window, cx: &mut Context<Self>) {
        self.move_vertically(1, true, window, cx);
    }

    fn select_all(&mut self, _: &SelectAll, window: &mut Window, cx: &mut Context<Self>) {
        self.move_to(0, window, cx);
        self.select_to(self.content.len(), window, cx)
    }

    fn home(&mut self, _: &Home, window: &mut Window, cx: &mut Context<Self>) {
        let offset = match self.fresh_layout() {
            Some(layout) => {
                let row = layout.row_for_offset(self.cursor_offset(), self.cursor_upstream);
                layout.rows[row].range.start
            }
            None => self.line_range_at(self.cursor_offset()).start,
        };
        self.move_to(offset, window, cx);
    }

    fn end(&mut self, _: &End, window: &mut Window, cx: &mut Context<Self>) {
        let (offset, upstream) = match self.fresh_layout() {
            Some(layout) => {
                let row = layout.row_for_offset(self.cursor_offset(), self.cursor_upstream);
                layout.offset_for_x(row, Pixels::MAX)
            }
            None => (self.line_range_at(self.cursor_offset()).end, false),
        };
        self.move_to(offset, window, cx);
        self.cursor_upstream = upstream;
    }

    fn doc_start(&mut self, _: &DocStart, window: &mut Window, cx: &mut Context<Self>) {
        self.move_to(0, window, cx);
    }

    fn doc_end(&mut self, _: &DocEnd, window: &mut Window, cx: &mut Context<Self>) {
        self.move_to(self.content.len(), window, cx);
    }

    fn submit(&mut self, _: &Submit, _: &mut Window, cx: &mut Context<Self>) {
        if self.submittable && self.can_submit() {
            cx.emit(Submitted);
        }
    }

    fn newline(&mut self, _: &Newline, window: &mut Window, cx: &mut Context<Self>) {
        if self.mention_open {
            cx.emit(MentionKeyEvent {
                key: MentionKey::Select,
            });
            return;
        }
        self.replace_text_in_range(None, "\n", window, cx);
    }

    fn mention_escape(&mut self, _: &MentionEscape, _: &mut Window, cx: &mut Context<Self>) {
        if self.mention_open {
            cx.emit(MentionKeyEvent {
                key: MentionKey::Dismiss,
            });
        }
    }

    fn backspace(&mut self, _: &Backspace, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            let prev = self.previous_boundary(self.cursor_offset());
            if self.cursor_offset() == prev {
                return;
            }
            self.select_to(prev, window, cx)
        }
        self.replace_text_in_range(None, "", window, cx)
    }

    fn delete(&mut self, _: &Delete, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            let next = self.next_boundary(self.cursor_offset());
            if self.cursor_offset() == next {
                return;
            }
            self.select_to(next, window, cx)
        }
        self.replace_text_in_range(None, "", window, cx)
    }

    fn paste(&mut self, _: &Paste, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
            self.replace_text_in_range(None, &text, window, cx);
        }
    }

    fn copy(&mut self, _: &Copy, _: &mut Window, cx: &mut Context<Self>) {
        if !self.selected_range.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(
                self.content[self.selected_range.clone()].to_string(),
            ));
        }
    }

    fn cut(&mut self, _: &Cut, window: &mut Window, cx: &mut Context<Self>) {
        if !self.selected_range.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(
                self.content[self.selected_range.clone()].to_string(),
            ));
            self.replace_text_in_range(None, "", window, cx)
        }
    }

    // --- Mouse -------------------------------------------------------------

    fn on_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&self.focus_handle, cx);
        self.is_selecting = true;
        let (offset, upstream) = self.index_for_position(event.position);
        if event.modifiers.shift {
            self.select_to(offset, window, cx);
        } else {
            self.move_to(offset, window, cx)
        }
        self.cursor_upstream = upstream;
    }

    fn on_mouse_up(&mut self, _: &MouseUpEvent, _: &mut Window, _: &mut Context<Self>) {
        self.is_selecting = false;
    }

    fn on_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_selecting {
            let (offset, upstream) = self.index_for_position(event.position);
            self.select_to(offset, window, cx);
            self.cursor_upstream = upstream;
        }
    }

    // --- Helpers -----------------------------------------------------------

    fn move_to(&mut self, offset: usize, window: &Window, cx: &mut Context<Self>) {
        self.selected_range = offset..offset;
        self.selection_reversed = false;
        self.cursor_upstream = false;
        self.goal_x = None;
        self.autoscroll = true;
        window.notify_text_selection_changed(&self.focus_handle);
        cx.notify();
        self.refresh_mention_trigger(cx);
    }

    fn select_to(&mut self, offset: usize, window: &Window, cx: &mut Context<Self>) {
        if self.selection_reversed {
            self.selected_range.start = offset
        } else {
            self.selected_range.end = offset
        };
        if self.selected_range.end < self.selected_range.start {
            self.selection_reversed = !self.selection_reversed;
            self.selected_range = self.selected_range.end..self.selected_range.start;
        }
        self.cursor_upstream = false;
        self.goal_x = None;
        self.autoscroll = true;
        window.notify_text_selection_changed(&self.focus_handle);
        cx.notify();
        self.refresh_mention_trigger(cx);
    }

    /// Moves (or extends the selection) one visual row up or down, keeping
    /// the horizontal position across consecutive vertical moves.
    fn move_vertically(
        &mut self,
        delta: isize,
        select: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let offset = self.cursor_offset();
        let (target, upstream, goal_x) = match self.fresh_layout() {
            Some(layout) => {
                let row = layout.row_for_offset(offset, self.cursor_upstream);
                let goal_x = self
                    .goal_x
                    .unwrap_or_else(|| layout.x_for_offset(row, offset));
                let target_row = row as isize + delta;
                let (target, upstream) = if target_row < 0 {
                    (0, false)
                } else if target_row as usize >= layout.rows.len() {
                    (self.content.len(), false)
                } else {
                    layout.offset_for_x(target_row as usize, goal_x)
                };
                (target, upstream, Some(goal_x))
            }
            None if delta < 0 => (0, false, None),
            None => (self.content.len(), false, None),
        };
        if select {
            self.select_to(target, window, cx);
        } else {
            self.move_to(target, window, cx);
        }
        self.cursor_upstream = upstream;
        self.goal_x = goal_x;
    }

    fn cursor_offset(&self) -> usize {
        if self.selection_reversed {
            self.selected_range.start
        } else {
            self.selected_range.end
        }
    }

    fn line_range_at(&self, offset: usize) -> Range<usize> {
        let start = self.content[..offset].rfind('\n').map_or(0, |ix| ix + 1);
        let end = self.content[offset..]
            .find('\n')
            .map_or(self.content.len(), |ix| offset + ix);
        start..end
    }

    /// The last painted layout, if it still matches the current content.
    fn fresh_layout(&self) -> Option<&Layout> {
        self.last_layout
            .as_ref()
            .filter(|layout| layout.revision == self.revision && !self.content.is_empty())
    }

    fn index_for_position(&self, position: Point<Pixels>) -> (usize, bool) {
        self.fresh_layout()
            .map_or((0, false), |layout| layout.offset_for_position(position))
    }

    fn content_changed(&mut self, window: &Window, cx: &mut Context<Self>) {
        self.revision += 1;
        self.cursor_upstream = false;
        self.goal_x = None;
        self.autoscroll = true;
        window.notify_text_input_changed(&self.focus_handle);
        cx.notify();
        if self.silence_trigger {
            self.silence_trigger = false;
            return;
        }
        let trigger = mentions::trigger_at(&self.content, self.selected_range.end);
        if trigger != self.last_trigger {
            self.last_trigger = trigger.clone();
            cx.emit(MentionTrigger { trigger });
        }
    }

    /// Closes the picker when a caret-only move takes the caret out of the
    /// `@` token it opened for: the span enter would replace is stale, so
    /// acting on it would edit the wrong place. Text edits recompute the
    /// trigger in `content_changed`; this guards moves and clicks only, and
    /// leaves the span untouched while the caret stays inside the token.
    fn refresh_mention_trigger(&mut self, cx: &mut Context<Self>) {
        if !self.mention_open {
            return;
        }
        let caret = self.cursor_offset();
        let left = self
            .last_trigger
            .as_ref()
            .is_some_and(|trigger| caret < trigger.at || caret > trigger.end);
        if left {
            self.last_trigger = None;
            cx.emit(MentionTrigger { trigger: None });
        }
    }

    fn previous_boundary(&self, offset: usize) -> usize {
        self.content
            .grapheme_indices(true)
            .rev()
            .find_map(|(idx, _)| (idx < offset).then_some(idx))
            .unwrap_or(0)
    }

    fn next_boundary(&self, offset: usize) -> usize {
        self.content
            .grapheme_indices(true)
            .find_map(|(idx, _)| (idx > offset).then_some(idx))
            .unwrap_or(self.content.len())
    }

    fn offset_from_utf16(&self, offset: usize) -> usize {
        let mut utf8_offset = 0;
        let mut utf16_count = 0;
        for ch in self.content.chars() {
            if utf16_count >= offset {
                break;
            }
            utf16_count += ch.len_utf16();
            utf8_offset += ch.len_utf8();
        }
        utf8_offset
    }

    fn offset_to_utf16(&self, offset: usize) -> usize {
        let mut utf16_offset = 0;
        let mut utf8_count = 0;
        for ch in self.content.chars() {
            if utf8_count >= offset {
                break;
            }
            utf8_count += ch.len_utf8();
            utf16_offset += ch.len_utf16();
        }
        utf16_offset
    }

    fn range_to_utf16(&self, range: &Range<usize>) -> Range<usize> {
        self.offset_to_utf16(range.start)..self.offset_to_utf16(range.end)
    }

    fn range_from_utf16(&self, range_utf16: &Range<usize>) -> Range<usize> {
        self.offset_from_utf16(range_utf16.start)..self.offset_from_utf16(range_utf16.end)
    }
}

impl EntityInputHandler for TextArea {
    fn text_for_range(
        &mut self,
        range_utf16: Range<usize>,
        actual_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        let range = self.range_from_utf16(&range_utf16);
        actual_range.replace(self.range_to_utf16(&range));
        Some(self.content[range].to_string())
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: self.range_to_utf16(&self.selected_range),
            reversed: self.selection_reversed,
        })
    }

    fn set_selected_text_range(
        &mut self,
        range_utf16: Range<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.selected_range = self.range_from_utf16(&range_utf16);
        self.selection_reversed = false;
        self.cursor_upstream = false;
        window.notify_text_selection_changed(&self.focus_handle);
        cx.notify();
    }

    fn text_length_utf16(
        &mut self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        Some(self.content.encode_utf16().count())
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        self.marked_range
            .as_ref()
            .map(|range| self.range_to_utf16(range))
    }

    fn unmark_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.marked_range = None;
        window.notify_text_input_changed(&self.focus_handle);
        cx.notify();
    }

    fn replace_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = range_utf16
            .as_ref()
            .map(|range_utf16| self.range_from_utf16(range_utf16))
            .or(self.marked_range.clone())
            .unwrap_or(self.selected_range.clone());

        self.content.replace_range(range.clone(), new_text);
        self.selected_range = range.start + new_text.len()..range.start + new_text.len();
        self.selection_reversed = false;
        self.marked_range.take();
        self.content_changed(window, cx);
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        new_selected_range_utf16: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = range_utf16
            .as_ref()
            .map(|range_utf16| self.range_from_utf16(range_utf16))
            .or(self.marked_range.clone())
            .unwrap_or(self.selected_range.clone());

        self.content.replace_range(range.clone(), new_text);
        self.marked_range =
            (!new_text.is_empty()).then(|| range.start..range.start + new_text.len());
        let insertion_start_utf16 = self.offset_to_utf16(range.start);
        let inserted_length_utf16 = new_text.encode_utf16().count();
        self.selected_range = new_selected_range_utf16
            .map(|selected| {
                self.range_from_utf16(
                    &(insertion_start_utf16 + selected.start.min(inserted_length_utf16)
                        ..insertion_start_utf16 + selected.end.min(inserted_length_utf16)),
                )
            })
            .unwrap_or_else(|| range.start + new_text.len()..range.start + new_text.len());
        self.selection_reversed = false;
        self.content_changed(window, cx);
    }

    fn bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        _bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let range = self.range_from_utf16(&range_utf16);
        let layout = self.fresh_layout()?;
        let upstream =
            self.cursor_upstream && range.is_empty() && range.start == self.cursor_offset();
        let row = layout.row_for_offset(range.start, upstream);
        let end = range.end.min(layout.rows[row].range.end);
        let top = layout.row_top(row);
        let left = layout.bounds.left();
        Some(Bounds::from_corners(
            point(left + layout.x_for_offset(row, range.start), top),
            point(
                left + layout.x_for_offset(row, end),
                top + layout.line_height,
            ),
        ))
    }

    fn character_index_for_point(
        &mut self,
        point: Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        let (offset, _) = self.fresh_layout()?.offset_for_position(point);
        Some(self.offset_to_utf16(offset))
    }
}

impl Focusable for TextArea {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl TextArea {
    /// Sets how tall the area may grow before it scrolls, as a fraction of
    /// the window height.
    pub fn set_max_height_fraction(&mut self, fraction: f32, cx: &mut Context<Self>) {
        if self.max_height_fraction != fraction {
            self.max_height_fraction = fraction;
            self.autoscroll = true;
            cx.notify();
        }
    }
}

impl TextArea {
    /// Adds a send button; sending emits [`Submitted`].
    pub fn set_submittable(&mut self, submittable: bool, cx: &mut Context<Self>) {
        if self.submittable != submittable {
            self.submittable = submittable;
            cx.notify();
        }
    }

    /// Sets what the model selector chip shows and whether it expands.
    pub fn set_selector_info(
        &mut self,
        provider: SharedString,
        model: SharedString,
        thinking: ThinkingEffort,
        expandable: bool,
        cx: &mut Context<Self>,
    ) {
        self.selector_provider = provider;
        self.selector_model = model;
        self.selector_thinking = thinking;
        self.selector_expandable = expandable;
        cx.notify();
    }

    fn can_submit(&self) -> bool {
        !self.content.trim().is_empty()
    }

    /// Whether the area holds a non-empty selection — the workspace checks
    /// this before letting cmd-c copy a conversation's text selection.
    pub fn has_selection(&self) -> bool {
        !self.selected_range.is_empty()
    }

    /// Removes and returns the text, leaving the area empty.
    pub fn take_text(&mut self, window: &Window, cx: &mut Context<Self>) -> String {
        let text = std::mem::take(&mut self.content);
        self.selected_range = 0..0;
        self.selection_reversed = false;
        self.marked_range = None;
        self.content_changed(window, cx);
        text
    }

    /// Replaces `range` (utf-8 offsets) with `text`, leaving the caret
    /// after the inserted text. The mention picker uses it to land a
    /// file's path over the query it replaces.
    pub fn replace_range(
        &mut self,
        range: Range<usize>,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.content.replace_range(range.clone(), text);
        self.selected_range = range.start + text.len()..range.start + text.len();
        self.selection_reversed = false;
        self.marked_range.take();
        self.content_changed(window, cx);
    }

    /// Swallows the next mention trigger change, so replacing a query
    /// with a mentioned file's path does not immediately reopen the
    /// picker over the path itself.
    pub fn silence_mention_trigger(&mut self) {
        self.silence_trigger = true;
    }

    /// Marks the mention picker as open or closed. While it is open, the
    /// navigation keys — up, down, enter and escape — drive the picker
    /// instead of the cursor and newline, while typing keeps editing the
    /// prompt.
    pub fn set_mention_open(&mut self, open: bool, cx: &mut Context<Self>) {
        if self.mention_open != open {
            self.mention_open = open;
            cx.notify();
        }
    }

    /// The chip naming the conversation's provider, model and thinking
    /// effort. Clicking it emits [`ToggleSelector`] while the conversation
    /// has not started.
    fn render_selector_chip(&self, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .id("model-selector")
            .flex()
            .items_center()
            .gap_1p5()
            .max_w(px(380.))
            .px_2()
            .py_1()
            .rounded_md()
            .bg(rgb(0x313244))
            .text_xs()
            .text_color(rgb(0xa6adc8))
            .child(div().truncate().child(format!(
                "{} · {} · {}",
                self.selector_provider,
                self.selector_model,
                self.selector_thinking.label()
            )))
            .when(self.selector_expandable, |this| {
                this.cursor_pointer()
                    .hover(|style| style.bg(rgb(0x45475a)).text_color(rgb(0xcdd6f4)))
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(ToggleSelector)))
                    .child(div().flex_none().text_color(rgb(0x6c7086)).child("▾"))
            })
    }

    fn render_footer(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let enabled = self.can_submit();
        div()
            .flex()
            .items_center()
            .justify_between()
            .gap_3()
            .px_3()
            .pb_3()
            .cursor(CursorStyle::Arrow)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| window.focus(&this.focus_handle, cx)),
            )
            .child(self.render_selector_chip(cx))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(0x6c7086))
                            .child("⌘↵ to send"),
                    )
                    .child(
                        div()
                            .id("send")
                            .px_3()
                            .py_1()
                            .rounded_md()
                            .text_sm()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .when(enabled, |this| {
                                this.bg(rgb(0x89b4fa))
                                    .text_color(rgb(0x1e1e2e))
                                    .cursor_pointer()
                                    .hover(|style| style.bg(rgb(0xb4befe)))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.submit(&Submit, window, cx)
                                    }))
                            })
                            .when(!enabled, |this| {
                                this.bg(rgb(0x313244)).text_color(rgb(0x6c7086))
                            })
                            .child("Send"),
                    ),
            )
    }
}

impl Render for TextArea {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let focused = self.focus_handle.is_focused(window);
        // The footer takes part of the minimum height so the box keeps its size.
        let min_height = if self.submittable { px(120.) } else { px(160.) };
        let max_height = (window.viewport_size().height * self.max_height_fraction).max(min_height);
        div()
            .id("text-area")
            .key_context(KEY_CONTEXT)
            .track_focus(&self.focus_handle)
            .cursor(CursorStyle::IBeam)
            .on_action(cx.listener(Self::backspace))
            .on_action(cx.listener(Self::delete))
            .on_action(cx.listener(Self::left))
            .on_action(cx.listener(Self::right))
            .on_action(cx.listener(Self::up))
            .on_action(cx.listener(Self::down))
            .on_action(cx.listener(Self::select_left))
            .on_action(cx.listener(Self::select_right))
            .on_action(cx.listener(Self::select_up))
            .on_action(cx.listener(Self::select_down))
            .on_action(cx.listener(Self::select_all))
            .on_action(cx.listener(Self::home))
            .on_action(cx.listener(Self::end))
            .on_action(cx.listener(Self::doc_start))
            .on_action(cx.listener(Self::doc_end))
            .on_action(cx.listener(Self::newline))
            .on_action(cx.listener(Self::mention_escape))
            .on_action(cx.listener(Self::paste))
            .on_action(cx.listener(Self::cut))
            .on_action(cx.listener(Self::copy))
            .on_action(cx.listener(Self::submit))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            .w_full()
            .rounded_lg()
            .overflow_hidden()
            .bg(rgb(0x181825))
            .border_1()
            .border_color(if focused {
                rgb(0x89b4fa)
            } else {
                rgb(0x45475a)
            })
            .text_color(rgb(0xcdd6f4))
            .text_size(px(15.))
            .line_height(px(22.))
            .child(
                div()
                    .relative()
                    .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
                    .child(
                        div()
                            .id("text-area-scroll")
                            .track_scroll(&self.scroll_handle)
                            .overflow_y_scroll()
                            .min_h(min_height)
                            .max_h(max_height)
                            .p(PADDING)
                            .child(TextElement { input: cx.entity() }),
                    )
                    .child(
                        div()
                            .absolute()
                            .top_0()
                            .right_0()
                            .h_full()
                            .w(SCROLLBAR_WIDTH)
                            .child(Scrollbar::vertical(&self.scroll_handle, &self.scrollbar)),
                    ),
            )
            .when(self.submittable, |this| this.child(self.render_footer(cx)))
    }
}

/// Lays out and paints the wrapped text, selection and cursor.
struct TextElement {
    input: Entity<TextArea>,
}

struct PrepaintState {
    layout: Option<Layout>,
    cursor: Option<PaintQuad>,
    selections: Vec<PaintQuad>,
}

/// Text to shape: one entry per logical line, each with its own runs.
fn shaping_input(input: &TextArea, base: &TextRun) -> Vec<(SharedString, Vec<TextRun>)> {
    if input.content.is_empty() {
        let placeholder = input.placeholder.clone();
        let run = TextRun {
            len: placeholder.len(),
            color: Hsla::from(rgb(0x6c7086)),
            ..base.clone()
        };
        return vec![(placeholder, vec![run])];
    }
    let mut start = 0;
    input
        .content
        .split('\n')
        .map(|line| {
            let range = start..start + line.len();
            start = range.end + 1;
            let runs = runs_for_line(&range, input.marked_range.as_ref(), base);
            (SharedString::from(line.to_string()), runs)
        })
        .collect()
}

fn shape_lines(
    lines: &[(SharedString, Vec<TextRun>)],
    font_size: Pixels,
    wrap_width: Option<Pixels>,
    window: &Window,
) -> Vec<WrappedLine> {
    lines
        .iter()
        .map(|(text, runs)| {
            window
                .text_system()
                .shape_text(text.clone(), font_size, runs, wrap_width, None)
                .ok()
                .and_then(|lines| lines.into_iter().next())
                .unwrap_or_default()
        })
        .collect()
}

fn base_run(font: Font, color: Hsla) -> TextRun {
    TextRun {
        len: 0,
        font,
        color,
        background_color: None,
        underline: None,
        strikethrough: None,
    }
}

impl Element for TextElement {
    type RequestLayoutState = ();
    type PrepaintState = PrepaintState;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let style = window.text_style();
        let font_size = style.font_size.to_pixels(window.rem_size());
        let line_height = window.line_height();
        let lines = shaping_input(self.input.read(cx), &base_run(style.font(), style.color));

        let mut layout_style = Style::default();
        layout_style.size.width = relative(1.).into();
        let layout_id =
            window.request_measured_layout(layout_style, move |known, available, window, _cx| {
                let width = known.width.or(match available.width {
                    AvailableSpace::Definite(width) => Some(width),
                    _ => None,
                });
                let shaped = shape_lines(&lines, font_size, width, window);
                let rows: usize = shaped
                    .iter()
                    .map(|line| line.wrap_boundaries().len() + 1)
                    .sum();
                let width = width.unwrap_or_else(|| {
                    shaped
                        .iter()
                        .map(|line| line.width())
                        .fold(px(0.), Pixels::max)
                });
                size(width, line_height * rows as f32)
            });
        (layout_id, ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let input = self.input.read(cx);
        let style = window.text_style();
        let font_size = style.font_size.to_pixels(window.rem_size());
        let line_height = window.line_height();
        let lines = shaping_input(input, &base_run(style.font(), style.color));
        let shaped = shape_lines(&lines, font_size, Some(bounds.size.width), window);
        let layout = Layout::build(input.revision, shaped, bounds, line_height);
        let is_placeholder = input.content.is_empty();

        let mut selections = Vec::new();
        let mut cursor = None;
        let selected = input.selected_range.clone();
        let cursor_offset = input.cursor_offset();
        let cursor_row = if is_placeholder {
            0
        } else {
            layout.row_for_offset(cursor_offset, input.cursor_upstream)
        };

        if selected.is_empty() {
            let x = if is_placeholder {
                px(0.)
            } else {
                layout.x_for_offset(cursor_row, cursor_offset)
            };
            cursor = Some(fill(
                Bounds::new(
                    point(bounds.left() + x, layout.row_top(cursor_row)),
                    size(px(2.), line_height),
                ),
                rgb(0x89b4fa),
            ));
        } else {
            for (ix, row) in layout.rows.iter().enumerate() {
                if selected.end < row.range.start || selected.start > row.range.end {
                    continue;
                }
                let start = selected.start.max(row.range.start);
                let end = selected.end.min(row.range.end);
                let start_x = layout.x_for_offset(ix, start);
                let mut end_x = layout.x_for_offset(ix, end);
                // Show that the selection includes the line break.
                if row.is_line_end && selected.end > row.range.end {
                    end_x += px(6.);
                }
                if end_x <= start_x {
                    continue;
                }
                let top = layout.row_top(ix);
                selections.push(fill(
                    Bounds::from_corners(
                        point(bounds.left() + start_x, top),
                        point(bounds.left() + end_x, top + line_height),
                    ),
                    rgba(0x89b4fa40),
                ));
            }
        }

        if input.autoscroll {
            scroll_into_view(
                &input.scroll_handle,
                layout.row_top(cursor_row),
                line_height,
                window,
            );
        }

        PrepaintState {
            layout: Some(layout),
            cursor,
            selections,
        }
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let focus_handle = self.input.read(cx).focus_handle.clone();
        window.handle_input(
            &focus_handle,
            ElementInputHandler::new(bounds, self.input.clone()),
            cx,
        );

        for selection in prepaint.selections.drain(..) {
            window.paint_quad(selection);
        }

        let Some(layout) = prepaint.layout.take() else {
            return;
        };
        let visible = window.content_mask().bounds;
        let mut row_ix = 0;
        for line in &layout.lines {
            let row_count = line.wrap_boundaries().len() + 1;
            let top = layout.row_top(row_ix);
            let bottom = top + layout.line_height * row_count as f32;
            row_ix += row_count;
            // Skip lines scrolled out of view.
            if bottom < visible.top() || top > visible.bottom() {
                continue;
            }
            line.paint(
                point(bounds.left(), top),
                layout.line_height,
                gpui::TextAlign::Left,
                None,
                window,
                cx,
            )
            .ok();
        }

        if focus_handle.is_focused(window)
            && let Some(cursor) = prepaint.cursor.take()
        {
            window.paint_quad(cursor);
        }

        self.input.update(cx, |input, _| {
            input.autoscroll = false;
            input.last_layout = Some(layout);
        });
    }
}

/// Adjusts the scroll offset so the row at `row_top` is fully visible.
fn scroll_into_view(
    scroll_handle: &ScrollHandle,
    row_top: Pixels,
    line_height: Pixels,
    window: &mut Window,
) {
    let viewport = scroll_handle.bounds();
    if viewport.size.height <= px(0.) {
        return;
    }
    let row_bottom = row_top + line_height;
    let visible_top = viewport.top() + PADDING;
    let visible_bottom = viewport.bottom() - PADDING;
    let mut offset = scroll_handle.offset();
    if row_top < visible_top {
        offset.y += visible_top - row_top;
    } else if row_bottom > visible_bottom {
        offset.y -= row_bottom - visible_bottom;
    } else {
        return;
    }
    offset.y = offset.y.min(px(0.)).max(-scroll_handle.max_offset().y);
    scroll_handle.set_offset(offset);
    window.refresh();
}

/// Text runs for one line, underlining any part covered by IME composition.
fn runs_for_line(
    line: &Range<usize>,
    marked: Option<&Range<usize>>,
    base: &TextRun,
) -> Vec<TextRun> {
    let len = line.end - line.start;
    let Some(marked) = marked.filter(|m| m.start < line.end && m.end > line.start) else {
        return vec![TextRun {
            len,
            ..base.clone()
        }];
    };
    let start = marked.start.max(line.start) - line.start;
    let end = marked.end.min(line.end) - line.start;
    [
        TextRun {
            len: start,
            ..base.clone()
        },
        TextRun {
            len: end - start,
            underline: Some(UnderlineStyle {
                color: Some(base.color),
                thickness: px(1.),
                wavy: false,
            }),
            ..base.clone()
        },
        TextRun {
            len: len - end,
            ..base.clone()
        },
    ]
    .into_iter()
    .filter(|run| run.len > 0)
    .collect()
}

// --- Model picker ---------------------------------------------------------

/// The state of a provider entry in the picker's rail.
#[derive(Clone, Copy, PartialEq)]
pub enum RailState {
    /// The provider's models are listed and selectable.
    Ready,
    /// The catalog is still being fetched.
    Loading,
    /// The catalog fetch failed; clicking the entry retries it.
    Failed,
}

/// One provider entry in the picker's rail.
#[derive(Clone)]
pub struct ModalRail {
    pub label: SharedString,
    pub state: RailState,
}

/// One model row in the picker's list.
#[derive(Clone)]
pub struct ModalModelRow {
    pub name: SharedString,
    /// A secondary line, e.g. the model id when the name differs from it.
    pub detail: Option<SharedString>,
    pub selected: bool,
}

/// Everything the model picker modal renders, prepared by its owner.
pub struct ModelModalData {
    pub rails: Vec<ModalRail>,
    pub active_rail: usize,
    pub rows: Vec<ModalModelRow>,
    pub highlight: usize,
    /// Thinking levels offered, with the level in use marked.
    pub thinking: Vec<(ThinkingEffort, bool)>,
    /// The model named in the modal's header badge.
    pub badge: SharedString,
    /// A notice shown in place of the model list (loading or failed).
    pub notice: Option<SharedString>,
    pub scroll: ScrollHandle,
    pub scrollbar: ScrollbarState,
}

/// The model picker modal: a backdrop with a centered card holding the
/// provider rail, the search field and model list, and the thinking levels.
///
/// Clicks and keys are handled by the [`Workspace`], which owns the
/// conversation the picker configures. The modal only opens while the
/// conversation has not started.
pub fn model_modal(
    search: &Entity<SearchField>,
    data: &ModelModalData,
    cx: &mut Context<Workspace>,
) -> impl IntoElement {
    div()
        .absolute()
        .top_0()
        .right_0()
        .bottom_0()
        .left_0()
        .bg(rgba(0x11111bb3))
        .key_context(MODEL_MODAL_KEY_CONTEXT)
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _: &MouseDownEvent, window, cx| this.close_modal(window, cx)),
        )
        .on_action(cx.listener(|this, _: &ModalClose, window, cx| this.close_modal(window, cx)))
        .on_action(cx.listener(|this, _: &ModalSelect, window, cx| this.modal_select(window, cx)))
        .on_action(cx.listener(|this, _: &ModalUp, _, cx| this.modal_up(cx)))
        .on_action(cx.listener(|this, _: &ModalDown, _, cx| this.modal_down(cx)))
        .flex()
        .items_center()
        .justify_center()
        .child(
            div()
                // Keep clicks inside the card from reaching the backdrop.
                .on_mouse_down(
                    MouseButton::Left,
                    |_: &MouseDownEvent, _: &mut Window, cx: &mut App| cx.stop_propagation(),
                )
                .flex()
                .flex_row()
                .w(px(780.))
                .h(px(500.))
                .rounded_lg()
                .shadow_lg()
                .bg(rgb(0x181825))
                .border_1()
                .border_color(rgb(0x313244))
                .overflow_hidden()
                .child(rail_column(data, cx))
                .child(model_column(search, data, cx))
                .child(thinking_column(data, cx)),
        )
}

fn rail_column(data: &ModelModalData, cx: &mut Context<Workspace>) -> impl IntoElement {
    div()
        .flex_none()
        .w(px(150.))
        .flex()
        .flex_col()
        .gap_1()
        .p_2()
        .border_r_1()
        .border_color(rgb(0x313244))
        .children(data.rails.iter().enumerate().map(|(ix, rail)| {
            let active = ix == data.active_rail;
            let interactive = rail.state != RailState::Loading;
            div()
                .id(("modal-rail", ix))
                .flex()
                .items_center()
                .gap_2()
                .px_2()
                .py_1p5()
                .rounded_md()
                .when(active, |this| {
                    this.bg(rgb(0x313244)).text_color(rgb(0xcdd6f4))
                })
                .when(!active, |this| {
                    this.text_color(rgb(0x9399b2))
                        .hover(|style| style.bg(rgb(0x1e1e2e)).text_color(rgb(0xcdd6f4)))
                })
                .when(interactive, |this| {
                    this.cursor_pointer().on_click(
                        cx.listener(move |this, _, window, cx| this.select_rail(ix, window, cx)),
                    )
                })
                .child(
                    div()
                        .flex_none()
                        .size(px(22.))
                        .rounded_sm()
                        .bg(rgb(0x313244))
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_xs()
                        .text_color(rgb(0xa6adc8))
                        .child(
                            rail.label
                                .chars()
                                .next()
                                .unwrap_or('?')
                                .to_ascii_uppercase()
                                .to_string(),
                        ),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_sm()
                        .child(rail.label.clone()),
                )
        }))
}

fn model_column(
    search: &Entity<SearchField>,
    data: &ModelModalData,
    cx: &mut Context<Workspace>,
) -> impl IntoElement {
    let active_rail = data.active_rail;
    div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_col()
        .child(search.clone())
        .child(
            div()
                .relative()
                .flex_1()
                .min_h_0()
                .child(
                    div()
                        .id("modal-models")
                        .track_scroll(&data.scroll)
                        .overflow_y_scroll()
                        .h_full()
                        .p_2()
                        .children(data.notice.iter().map(|notice| {
                            div()
                                .px_3()
                                .py_2()
                                .text_sm()
                                .text_color(rgb(0x6c7086))
                                .child(notice.clone())
                        }))
                        .children(data.rows.iter().enumerate().map(|(ix, row)| {
                            let highlighted = ix == data.highlight;
                            div()
                                .id(("modal-model", ix))
                                .flex()
                                .items_center()
                                .gap_2()
                                .px_3()
                                .py_2()
                                .rounded_md()
                                .cursor_pointer()
                                .when(highlighted || row.selected, |this| this.bg(rgb(0x313244)))
                                .text_color(if highlighted || row.selected {
                                    rgb(0xcdd6f4)
                                } else {
                                    rgb(0x9399b2)
                                })
                                .hover(|style| style.text_color(rgb(0xcdd6f4)))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .flex()
                                        .flex_col()
                                        .child(div().truncate().text_sm().child(row.name.clone()))
                                        .when(row.detail.is_some(), |this| {
                                            this.child(
                                                div()
                                                    .truncate()
                                                    .text_xs()
                                                    .text_color(rgb(0x6c7086))
                                                    .child(row.detail.clone().unwrap_or_default()),
                                            )
                                        }),
                                )
                                .when(row.selected, |this| {
                                    this.child(
                                        div().flex_none().text_color(rgb(0xa6e3a1)).child("✓"),
                                    )
                                })
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.pick_model(active_rail, ix, window, cx)
                                }))
                        })),
                )
                .child(
                    div()
                        .absolute()
                        .top_0()
                        .right_0()
                        .h_full()
                        .w(SCROLLBAR_WIDTH)
                        .child(Scrollbar::vertical(&data.scroll, &data.scrollbar)),
                ),
        )
}

fn thinking_column(data: &ModelModalData, cx: &mut Context<Workspace>) -> impl IntoElement {
    div()
        .flex_none()
        .w(px(190.))
        .flex()
        .flex_col()
        .gap_2()
        .p_3()
        .border_l_1()
        .border_color(rgb(0x313244))
        .child(
            div()
                .flex()
                .items_center()
                .gap_1p5()
                .child(
                    div()
                        .flex_none()
                        .text_xs()
                        .text_color(rgb(0x6c7086))
                        .child("Thinking"),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_xs()
                        .text_color(rgb(0xa6adc8))
                        .child(data.badge.clone()),
                ),
        )
        .child(div().h(px(1.)).bg(rgb(0x313244)))
        .children(
            data.thinking
                .iter()
                .enumerate()
                .map(|(ix, (effort, selected))| {
                    let effort = *effort;
                    let selected = *selected;
                    div()
                        .id(("modal-thinking", ix))
                        .flex()
                        .items_center()
                        .justify_between()
                        .px_2()
                        .py_1p5()
                        .rounded_md()
                        .cursor_pointer()
                        .text_color(if selected {
                            rgb(0xcdd6f4)
                        } else {
                            rgb(0x9399b2)
                        })
                        .hover(|style| style.bg(rgb(0x1e1e2e)))
                        .child(div().text_sm().child(effort.label()))
                        .when(selected, |this| {
                            this.child(div().text_color(rgb(0xa6e3a1)).child("✓"))
                        })
                        .on_click(cx.listener(move |this, _, _, cx| this.pick_thinking(effort, cx)))
                }),
        )
}

// --- Search field ---------------------------------------------------------

/// The modal's one-line search input: the query filtering the model list.
pub struct SearchField {
    focus_handle: FocusHandle,
    /// The element id, unique among the window's elements: more than one
    /// field can be on screen at a time.
    element_id: String,
    value: String,
    selected_range: Range<usize>,
    selection_reversed: bool,
    /// Whether a mouse drag is extending the selection.
    is_selecting: bool,
    /// The last painted line and its bounds, for hit-testing.
    last_line: Option<WrappedLine>,
    last_bounds: Bounds<Pixels>,
}

impl SearchField {
    pub fn new(cx: &mut Context<Self>) -> Self {
        Self::with_id("search-field", cx)
    }

    /// A field under an element id of its own, for screens that hold more
    /// than one at a time.
    pub fn with_id(element_id: impl Into<String>, cx: &mut Context<Self>) -> Self {
        Self {
            focus_handle: cx.focus_handle(),
            element_id: element_id.into(),
            value: String::new(),
            selected_range: 0..0,
            selection_reversed: false,
            is_selecting: false,
            last_line: None,
            last_bounds: Bounds::default(),
        }
    }

    /// The current query.
    pub fn value(&self) -> SharedString {
        self.value.as_str().into()
    }

    /// Replaces the query and clears the selection.
    pub fn set_value(&mut self, value: String, cx: &mut Context<Self>) {
        self.value = value;
        self.selected_range = 0..0;
        self.selection_reversed = false;
        cx.notify();
    }

    fn cursor_offset(&self) -> usize {
        if self.selection_reversed {
            self.selected_range.start
        } else {
            self.selected_range.end
        }
    }

    fn range_to_utf16(&self, range: &Range<usize>) -> Range<usize> {
        utf16_offset_for_utf8(&self.value, range.start)
            ..utf16_offset_for_utf8(&self.value, range.end)
    }

    fn range_from_utf16(&self, range_utf16: &Range<usize>) -> Range<usize> {
        utf8_offset_for_utf16(&self.value, range_utf16.start)
            ..utf8_offset_for_utf16(&self.value, range_utf16.end)
    }

    // --- Actions -----------------------------------------------------------

    fn left(&mut self, _: &Left, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            self.move_to(self.previous_boundary(self.cursor_offset()), window, cx);
        } else {
            self.move_to(self.selected_range.start, window, cx);
        }
    }

    fn right(&mut self, _: &Right, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            self.move_to(self.next_boundary(self.cursor_offset()), window, cx);
        } else {
            self.move_to(self.selected_range.end, window, cx);
        }
    }

    fn select_left(&mut self, _: &SelectLeft, window: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.previous_boundary(self.cursor_offset()), window, cx);
    }

    fn select_right(&mut self, _: &SelectRight, window: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.next_boundary(self.cursor_offset()), window, cx);
    }

    fn select_all(&mut self, _: &SelectAll, window: &mut Window, cx: &mut Context<Self>) {
        self.move_to(0, window, cx);
        self.select_to(self.value.len(), window, cx);
    }

    fn home(&mut self, _: &Home, window: &mut Window, cx: &mut Context<Self>) {
        self.move_to(0, window, cx);
    }

    fn end(&mut self, _: &End, window: &mut Window, cx: &mut Context<Self>) {
        self.move_to(self.value.len(), window, cx);
    }

    fn backspace(&mut self, _: &Backspace, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            let prev = self.previous_boundary(self.cursor_offset());
            if self.cursor_offset() == prev {
                return;
            }
            self.select_to(prev, window, cx);
        }
        self.replace_text_in_range(None, "", window, cx);
    }

    fn delete(&mut self, _: &Delete, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            let next = self.next_boundary(self.cursor_offset());
            if self.cursor_offset() == next {
                return;
            }
            self.select_to(next, window, cx);
        }
        self.replace_text_in_range(None, "", window, cx);
    }

    fn paste(&mut self, _: &Paste, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
            self.replace_text_in_range(None, &text, window, cx);
        }
    }

    fn copy(&mut self, _: &Copy, _: &mut Window, cx: &mut Context<Self>) {
        if !self.selected_range.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(
                self.value[self.selected_range.clone()].to_string(),
            ));
        }
    }

    fn cut(&mut self, _: &Cut, window: &mut Window, cx: &mut Context<Self>) {
        if !self.selected_range.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(
                self.value[self.selected_range.clone()].to_string(),
            ));
            self.replace_text_in_range(None, "", window, cx);
        }
    }

    // --- Mouse -------------------------------------------------------------

    /// Puts the caret where the click landed, or starts a selection with shift.
    fn on_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&self.focus_handle, cx);
        self.is_selecting = true;
        let offset = self.offset_for_point(event.position);
        if event.modifiers.shift {
            self.select_to(offset, window, cx);
        } else {
            self.move_to(offset, window, cx);
        }
    }

    fn on_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_selecting {
            let offset = self.offset_for_point(event.position);
            self.select_to(offset, window, cx);
        }
    }

    fn on_mouse_up(&mut self, _: &MouseUpEvent, _: &mut Window, _: &mut Context<Self>) {
        self.is_selecting = false;
    }

    // --- Helpers -----------------------------------------------------------

    fn move_to(&mut self, offset: usize, window: &mut Window, cx: &mut Context<Self>) {
        let offset = self.boundary_near(offset);
        self.selected_range = offset..offset;
        self.selection_reversed = false;
        window.notify_text_selection_changed(&self.focus_handle);
        cx.notify();
    }

    fn select_to(&mut self, offset: usize, window: &mut Window, cx: &mut Context<Self>) {
        let offset = self.boundary_near(offset);
        if self.selection_reversed {
            self.selected_range.start = offset;
        } else {
            self.selected_range.end = offset;
        }
        if self.selected_range.end < self.selected_range.start {
            self.selection_reversed = !self.selection_reversed;
            self.selected_range = self.selected_range.end..self.selected_range.start;
        }
        window.notify_text_selection_changed(&self.focus_handle);
        cx.notify();
    }

    /// The start of the grapheme before `offset`, so editing never splits one.
    fn previous_boundary(&self, offset: usize) -> usize {
        self.value
            .grapheme_indices(true)
            .rev()
            .find_map(|(idx, _)| (idx < offset).then_some(idx))
            .unwrap_or(0)
    }

    /// The start of the grapheme at or after `offset`.
    fn next_boundary(&self, offset: usize) -> usize {
        self.value
            .grapheme_indices(true)
            .find_map(|(idx, _)| (idx > offset).then_some(idx))
            .unwrap_or(self.value.len())
    }

    /// The byte offset a point lands on, measured against the last painted line.
    fn offset_for_point(&self, position: Point<Pixels>) -> usize {
        self.last_line.as_ref().map_or(0, |line| {
            let index = line
                .unwrapped_layout
                .closest_index_for_x(position.x - self.last_bounds.left());
            index.clamp(0, self.value.len())
        })
    }

    /// The grapheme boundary nearest `offset`.
    ///
    /// A click resolves to a glyph, and a character made of several code points
    /// — an accent over a letter, a flag, a family emoji — has one glyph per
    /// piece, so a click can land between them. Editing from there would delete
    /// half a character, so the caret is always pulled to the nearer edge.
    fn boundary_near(&self, offset: usize) -> usize {
        let offset = offset.clamp(0, self.value.len());
        let mut before = 0;
        let mut after = self.value.len();
        for (idx, _) in self.value.grapheme_indices(true) {
            if idx <= offset {
                before = idx;
            } else {
                after = idx;
                break;
            }
        }
        if offset - before <= after - offset {
            before
        } else {
            after
        }
    }
}

impl Focusable for SearchField {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for SearchField {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let focused = self.focus_handle.is_focused(window);
        div()
            .id(self.element_id.clone())
            .track_focus(&self.focus_handle)
            .key_context(SEARCH_FIELD_KEY_CONTEXT)
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_action(cx.listener(Self::backspace))
            .on_action(cx.listener(Self::delete))
            .on_action(cx.listener(Self::left))
            .on_action(cx.listener(Self::right))
            .on_action(cx.listener(Self::select_left))
            .on_action(cx.listener(Self::select_right))
            .on_action(cx.listener(Self::select_all))
            .on_action(cx.listener(Self::home))
            .on_action(cx.listener(Self::end))
            .on_action(cx.listener(Self::paste))
            .on_action(cx.listener(Self::cut))
            .on_action(cx.listener(Self::copy))
            .flex()
            .items_center()
            .px_3()
            .py_2p5()
            .border_b_1()
            .border_color(if focused {
                rgb(0x89b4fa)
            } else {
                rgb(0x313244)
            })
            .text_sm()
            .child(SearchInputElement { field: cx.entity() })
    }
}

impl EntityInputHandler for SearchField {
    fn text_for_range(
        &mut self,
        range_utf16: Range<usize>,
        actual_range: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        let range = self.range_from_utf16(&range_utf16);
        actual_range.replace(self.range_to_utf16(&range));
        Some(self.value[range].to_string())
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: self.range_to_utf16(&self.selected_range),
            reversed: self.selection_reversed,
        })
    }

    fn set_selected_text_range(
        &mut self,
        range_utf16: Range<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.selected_range = self.range_from_utf16(&range_utf16);
        self.selection_reversed = false;
        window.notify_text_selection_changed(&self.focus_handle);
        cx.notify();
    }

    fn text_length_utf16(&mut self, _: &mut Window, _: &mut Context<Self>) -> Option<usize> {
        Some(self.value.encode_utf16().count())
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        None
    }

    fn unmark_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        window.notify_text_input_changed(&self.focus_handle);
        cx.notify();
    }

    fn replace_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Only the incoming range is UTF-16: `selected_range` is already UTF-8,
        // and reading it as UTF-16 shifts the edit past the caret for anything
        // outside ASCII, which deletes the wrong text or nothing at all.
        let range = range_utf16
            .map(|range_utf16| self.range_from_utf16(&range_utf16))
            .unwrap_or_else(|| self.selected_range.clone());
        self.value.replace_range(range.clone(), new_text);
        self.selected_range = range.start + new_text.len()..range.start + new_text.len();
        self.selection_reversed = false;
        window.notify_text_input_changed(&self.focus_handle);
        cx.notify();
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        _new_selected_range_utf16: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = range_utf16
            .map(|range_utf16| self.range_from_utf16(&range_utf16))
            .unwrap_or_else(|| self.selected_range.clone());
        self.value.replace_range(range.clone(), new_text);
        self.selected_range = range.start + new_text.len()..range.start + new_text.len();
        self.selection_reversed = false;
        window.notify_text_input_changed(&self.focus_handle);
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        _bounds: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let line = self.last_line.as_ref()?;
        let range = self.range_from_utf16(&range_utf16);
        let height = self.last_bounds.size.height;
        Some(Bounds::from_corners(
            point(
                self.last_bounds.left() + line.unwrapped_layout.x_for_index(range.start),
                self.last_bounds.top(),
            ),
            point(
                self.last_bounds.left() + line.unwrapped_layout.x_for_index(range.end),
                self.last_bounds.top() + height,
            ),
        ))
    }

    fn character_index_for_point(
        &mut self,
        point: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        let line = self.last_line.as_ref()?;
        let local = line
            .unwrapped_layout
            .closest_index_for_x(point.x - self.last_bounds.left());
        Some(utf16_offset_for_utf8(
            &self.value,
            local.clamp(0, self.value.len()),
        ))
    }
}

/// Lays out and paints the search field's single line of text.
struct SearchInputElement {
    field: Entity<SearchField>,
}

struct SearchPrepaint {
    line: Option<WrappedLine>,
    cursor: Option<PaintQuad>,
    selection: Option<PaintQuad>,
}

impl Element for SearchInputElement {
    type RequestLayoutState = ();
    type PrepaintState = SearchPrepaint;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let style = window.text_style();
        let font_size = style.font_size.to_pixels(window.rem_size());
        let field = self.field.read(cx);
        let text = if field.value.is_empty() {
            SharedString::from(SEARCH_PLACEHOLDER)
        } else {
            field.value.clone().into()
        };
        let is_placeholder = field.value.is_empty();

        let mut layout_style = Style::default();
        layout_style.size.width = relative(1.).into();
        let layout_id =
            window.request_measured_layout(layout_style, move |known, available, window, _cx| {
                let width = known.width.or(match available.width {
                    AvailableSpace::Definite(width) => Some(width),
                    _ => None,
                });
                let run = TextRun {
                    len: text.len(),
                    color: Hsla::from(rgb(if is_placeholder { 0x6c7086 } else { 0xcdd6f4 })),
                    font: style.font(),
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                };
                let shaped = shape_lines(&[(text.clone(), vec![run])], font_size, None, window);
                let width = width.unwrap_or_else(|| {
                    shaped
                        .iter()
                        .map(|line| line.width())
                        .fold(px(0.), Pixels::max)
                });
                size(width, window.line_height())
            });
        (layout_id, ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let field = self.field.read(cx);
        let style = window.text_style();
        let font_size = style.font_size.to_pixels(window.rem_size());
        let is_placeholder = field.value.is_empty();
        let text = if is_placeholder {
            SharedString::from(SEARCH_PLACEHOLDER)
        } else {
            field.value.clone().into()
        };
        let run = TextRun {
            len: text.len(),
            color: Hsla::from(rgb(if is_placeholder { 0x6c7086 } else { 0xcdd6f4 })),
            font: style.font(),
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let shaped = shape_lines(&[(text, vec![run])], font_size, None, window);
        let line = shaped.into_iter().next().unwrap_or_default();
        let line_height = window.line_height();

        let cursor = if is_placeholder {
            None
        } else {
            Some(fill(
                Bounds::new(
                    point(
                        bounds.left() + line.unwrapped_layout.x_for_index(field.cursor_offset()),
                        bounds.top(),
                    ),
                    size(px(2.), line_height),
                ),
                rgb(0x89b4fa),
            ))
        };
        let selection = if is_placeholder || field.selected_range.is_empty() {
            None
        } else {
            Some(fill(
                Bounds::from_corners(
                    point(
                        bounds.left()
                            + line
                                .unwrapped_layout
                                .x_for_index(field.selected_range.start),
                        bounds.top(),
                    ),
                    point(
                        bounds.left() + line.unwrapped_layout.x_for_index(field.selected_range.end),
                        bounds.top() + line_height,
                    ),
                ),
                rgba(0x89b4fa40),
            ))
        };
        SearchPrepaint {
            line: Some(line),
            cursor,
            selection,
        }
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let focus_handle = self.field.read(cx).focus_handle.clone();
        window.handle_input(
            &focus_handle,
            ElementInputHandler::new(bounds, self.field.clone()),
            cx,
        );

        if let Some(selection) = prepaint.selection.take() {
            window.paint_quad(selection);
        }
        if let Some(line) = prepaint.line.take() {
            line.paint(
                point(bounds.left(), bounds.top()),
                window.line_height(),
                gpui::TextAlign::Left,
                None,
                window,
                cx,
            )
            .ok();
            self.field.update(cx, |field, _| {
                field.last_line = Some(line);
                field.last_bounds = bounds;
            });
        }
        if focus_handle.is_focused(window)
            && let Some(cursor) = prepaint.cursor.take()
        {
            window.paint_quad(cursor);
        }
    }
}

/// The byte offset of the character at UTF-16 position `utf16_offset`.
fn utf8_offset_for_utf16(value: &str, utf16_offset: usize) -> usize {
    let mut utf8_offset = 0;
    let mut utf16_count = 0;
    for ch in value.chars() {
        if utf16_count >= utf16_offset {
            break;
        }
        utf16_count += ch.len_utf16();
        utf8_offset += ch.len_utf8();
    }
    utf8_offset
}

/// The UTF-16 position of the character at byte offset `utf8_offset`.
fn utf16_offset_for_utf8(value: &str, utf8_offset: usize) -> usize {
    let mut utf16_count = 0;
    let mut utf8_count = 0;
    for ch in value.chars() {
        if utf8_count >= utf8_offset {
            break;
        }
        utf8_count += ch.len_utf8();
        utf16_count += ch.len_utf16();
    }
    utf16_count
}

/// Editing behaviour of the model picker's search field.
///
/// Gated behind `test-support` because gpui's in-process harness drags in
/// criterion, proptest and plotters, which an ordinary build should not pay for.
/// Run them with `cargo test --features test-support`.
#[cfg(all(test, feature = "test-support", target_os = "macos"))]
mod tests {
    use super::{SearchField, bind_keys};
    use gpui::{
        AppContext, Context, Entity, Focusable, InteractiveElement, IntoElement, Modifiers,
        ParentElement, Render, TestAppContext, VisualTestContext, Window, div, point,
    };
    use std::ops::Range;

    /// The modal body, so the field sits in the key context it has in the app.
    struct ModalHost {
        search: Entity<SearchField>,
    }

    impl Render for ModalHost {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            div().key_context("ModelModal").child(self.search.clone())
        }
    }

    fn modal(cx: &mut TestAppContext) -> (Entity<ModalHost>, &mut VisualTestContext) {
        cx.update(bind_keys);
        cx.add_window_view(|_, cx| ModalHost {
            search: cx.new(SearchField::new),
        })
    }

    fn focus(host: &Entity<ModalHost>, cx: &mut VisualTestContext) {
        cx.update(|window, cx| window.focus(&host.read(cx).search.focus_handle(cx), cx));
    }

    fn query(host: &Entity<ModalHost>, cx: &mut VisualTestContext) -> String {
        cx.update(|_, cx| host.read(cx).search.read(cx).value())
            .to_string()
    }

    fn selection(host: &Entity<ModalHost>, cx: &mut VisualTestContext) -> Range<usize> {
        cx.update(|_, cx| host.read(cx).search.read(cx).selected_range.clone())
    }

    /// Clicks where byte offset `offset` is painted on the last line.
    fn click_at(host: &Entity<ModalHost>, cx: &mut VisualTestContext, offset: usize) {
        let (x, y) = cx.update(|_, cx| {
            let field = host.read(cx).search.read(cx);
            let line = field
                .last_line
                .as_ref()
                .expect("the field has not painted yet");
            (
                field.last_bounds.left() + line.unwrapped_layout.x_for_index(offset),
                field.last_bounds.center().y,
            )
        });
        cx.simulate_click(point(x, y), Modifiers::default());
    }

    // Deleting. The field stores UTF-8 offsets, so anything that converts the
    // caret position has to know which encoding it is holding.

    #[gpui::test]
    fn backspace_deletes_a_multibyte_character(cx: &mut TestAppContext) {
        let (host, cx) = modal(cx);
        focus(&host, cx);
        cx.simulate_input("caf\u{e9}");
        cx.simulate_keystrokes("backspace");
        assert_eq!(query(&host, cx), "caf");
    }

    #[gpui::test]
    fn backspace_deletes_a_combining_cluster(cx: &mut TestAppContext) {
        let (host, cx) = modal(cx);
        focus(&host, cx);
        cx.simulate_input("e\u{301}");
        cx.simulate_keystrokes("backspace");
        assert_eq!(query(&host, cx), "");
    }

    /// Two accented characters: the byte offset runs ahead of the UTF-16 offset,
    /// so a caret read as UTF-16 lands past the end of the string.
    #[gpui::test]
    fn backspace_after_two_multibyte_characters(cx: &mut TestAppContext) {
        let (host, cx) = modal(cx);
        focus(&host, cx);
        cx.simulate_input("\u{e9}\u{e9}");
        cx.simulate_keystrokes("backspace");
        assert_eq!(query(&host, cx), "\u{e9}");
    }

    #[gpui::test]
    fn backspace_in_the_middle_of_multibyte_text(cx: &mut TestAppContext) {
        let (host, cx) = modal(cx);
        focus(&host, cx);
        cx.simulate_input("\u{e9}\u{e9}");
        cx.simulate_keystrokes("left");
        cx.simulate_keystrokes("backspace");
        assert_eq!(query(&host, cx), "\u{e9}");
    }

    #[gpui::test]
    fn select_all_then_backspace_clears_multibyte_text(cx: &mut TestAppContext) {
        let (host, cx) = modal(cx);
        focus(&host, cx);
        cx.simulate_input("\u{e9}\u{e9}");
        cx.simulate_keystrokes("cmd-a backspace");
        assert_eq!(query(&host, cx), "");
    }

    // Caret movement.

    #[gpui::test]
    fn arrows_stop_on_grapheme_boundaries(cx: &mut TestAppContext) {
        let (host, cx) = modal(cx);
        focus(&host, cx);
        cx.simulate_input("caf\u{e9}");
        cx.simulate_keystrokes("left");
        assert_eq!(selection(&host, cx), 3..3);
        cx.simulate_input("x");
        assert_eq!(query(&host, cx), "cafx\u{e9}");
    }

    // Clicking. A click resolves to a glyph, and a character made of several
    // code points has one glyph per piece, so it can land inside a cluster.

    #[gpui::test]
    fn click_then_backspace_deletes_the_character_before_the_caret(cx: &mut TestAppContext) {
        let (host, cx) = modal(cx);
        focus(&host, cx);
        cx.simulate_input("caf\u{e9}");
        click_at(&host, cx, 3);
        cx.simulate_keystrokes("backspace");
        assert_eq!(query(&host, cx), "ca\u{e9}");
    }

    #[gpui::test]
    fn click_then_forward_delete(cx: &mut TestAppContext) {
        let (host, cx) = modal(cx);
        focus(&host, cx);
        cx.simulate_input("caf\u{e9}");
        click_at(&host, cx, 3);
        cx.simulate_keystrokes("delete");
        assert_eq!(query(&host, cx), "caf");
    }

    #[gpui::test]
    fn clicking_never_lands_inside_a_grapheme(cx: &mut TestAppContext) {
        let (host, cx) = modal(cx);
        focus(&host, cx);
        cx.simulate_input("e\u{301}");
        click_at(&host, cx, 1);
        let range = selection(&host, cx);
        assert_eq!(range.start, range.end);
        assert_ne!(range.start, 1);
    }

    #[gpui::test]
    fn forward_delete_after_clicking_inside_a_cluster_deletes_the_whole_grapheme(
        cx: &mut TestAppContext,
    ) {
        let (host, cx) = modal(cx);
        focus(&host, cx);
        cx.simulate_input("e\u{301}");
        click_at(&host, cx, 1);
        cx.simulate_keystrokes("delete");
        assert_eq!(query(&host, cx), "");
    }
}
