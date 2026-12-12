//! A minimal multi-line text area built on GPUI's input primitives.
//!
//! Supports typing (incl. IME composition), newlines, soft wrapping, vertical
//! scrolling that follows the cursor, cursor movement in all four directions,
//! shift-selection, mouse selection, and clipboard actions.

use std::ops::Range;

use gpui::{
    App, AvailableSpace, Bounds, ClipboardItem, Context, CursorStyle, ElementId,
    ElementInputHandler, Entity, EntityInputHandler, EventEmitter, FocusHandle, Focusable, Font,
    GlobalElementId, Hsla, KeyBinding, LayoutId, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, PaintQuad, Pixels, Point, ScrollHandle, SharedString, Style, TextRun,
    UTF16Selection, UnderlineStyle, Window, WrappedLine, actions, div, fill, point, prelude::*, px,
    relative, rgb, rgba, size,
};
use unicode_segmentation::UnicodeSegmentation;

use crate::scrollbar::{Scrollbar, ScrollbarState};

const KEY_CONTEXT: &str = "TextArea";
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
    ]
);

/// Emitted when the user sends the text with the send button or cmd-enter.
pub struct Submitted;

impl EventEmitter<Submitted> for TextArea {}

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
        KeyBinding::new("cmd-a", SelectAll, ctx),
        KeyBinding::new("home", Home, ctx),
        KeyBinding::new("end", End, ctx),
        KeyBinding::new("cmd-left", Home, ctx),
        KeyBinding::new("cmd-right", End, ctx),
        KeyBinding::new("cmd-up", DocStart, ctx),
        KeyBinding::new("cmd-down", DocEnd, ctx),
        KeyBinding::new("enter", Newline, ctx),
        KeyBinding::new("shift-enter", Newline, ctx),
        KeyBinding::new("cmd-v", Paste, ctx),
        KeyBinding::new("cmd-c", Copy, ctx),
        KeyBinding::new("cmd-x", Cut, ctx),
        KeyBinding::new("cmd-enter", Submit, ctx),
    ]);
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
        self.move_vertically(-1, false, window, cx);
    }

    fn down(&mut self, _: &Down, window: &mut Window, cx: &mut Context<Self>) {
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
        self.replace_text_in_range(None, "\n", window, cx);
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
        cx.notify()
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
        cx.notify()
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

    fn can_submit(&self) -> bool {
        !self.content.trim().is_empty()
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

    fn render_footer(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let enabled = self.can_submit();
        div()
            .flex()
            .items_center()
            .justify_end()
            .gap_3()
            .px_3()
            .pb_3()
            .cursor(CursorStyle::Arrow)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| window.focus(&this.focus_handle, cx)),
            )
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
                            .on_click(
                                cx.listener(|this, _, window, cx| this.submit(&Submit, window, cx)),
                            )
                    })
                    .when(!enabled, |this| {
                        this.bg(rgb(0x313244)).text_color(rgb(0x6c7086))
                    })
                    .child("Send"),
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
