//! Read-only text selection for conversation messages.
//!
//! GPUI ships no selectable-text element, so this module supplies one.
//! [`SelectableText`] wraps a [`StyledText`] and lets the user drag a
//! selection across the conversation's text blocks. The selection lives in
//! a [`TextSelectionStore`] the workspace owns: elements fold mouse drags
//! into it and refresh the window, and the workspace resolves the covered
//! ranges to a string when copying (the copy chord, or the context menu's
//! Copy item).
//!
//! A selection spans blocks by document order. Each selectable block claims
//! an ordinal as the conversation renders — the render pass threads a
//! [`TextRenderContext`] through the markdown renderer for exactly this —
//! and a selection is a pair of endpoints, block ordinal plus byte index.
//! A drag from one paragraph into the next therefore covers everything
//! between them. The same pass fills a registry mapping ordinals to block
//! text, which is what makes a selection resolvable at copy time.

use std::cell::{Cell, RefCell};
use std::hash::{Hash, Hasher};
use std::ops::Range;
use std::rc::Rc;

use gpui::{
    Bounds, CursorStyle, DispatchPhase, Element, ElementId, GlobalElementId, HighlightStyle,
    Hitbox, HitboxBehavior, LayoutId, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
    PaintQuad, Pixels, SharedString, StyledText, TextLayout, Window, fill, point, rgba,
};

/// The selection highlight, the same blue the prompt's own selection uses.
const SELECTION_COLOR: u32 = 0x89b4fa40;

/// One endpoint of a selection: a byte index into one block's text.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct SelectionPoint {
    /// The block's position in document order.
    pub ordinal: usize,
    /// Byte index into the block's text.
    pub index: usize,
}

/// A selection across the conversation's text, from an anchor to a focus.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct TextSelection {
    pub anchor: SelectionPoint,
    pub focus: SelectionPoint,
}

impl TextSelection {
    /// A selection that covers nothing — a click leaves one behind at the
    /// clicked index, and copy actions treat it as absent.
    pub fn is_empty(&self) -> bool {
        self.anchor == self.focus
    }
}

#[derive(Default)]
struct SelectionState {
    selection: Option<TextSelection>,
    /// Whether a left-button drag started on a selectable block. Moves only
    /// extend the selection while it is set, so a drag begun elsewhere — in
    /// the prompt, say — never steals them.
    dragging: bool,
}

/// The conversation's text selection, shared between the workspace and the
/// selectable blocks. Elements mutate it from their mouse handlers; the
/// workspace reads it to render highlights and to copy.
#[derive(Clone, Default)]
pub struct TextSelectionStore(Rc<RefCell<SelectionState>>);

impl TextSelectionStore {
    pub fn selection(&self) -> Option<TextSelection> {
        self.0.borrow().selection
    }

    /// Whether a selection covering something exists — the copy actions
    /// check this before offering or performing a copy.
    pub fn has_selection(&self) -> bool {
        self.0
            .borrow()
            .selection
            .is_some_and(|selection| !selection.is_empty())
    }

    /// Drops the selection and any drag in progress. Returns whether there
    /// was one, so callers can skip a refresh when nothing changed.
    pub fn clear(&self) -> bool {
        let mut state = self.0.borrow_mut();
        let had = state.selection.take().is_some();
        state.dragging = false;
        had
    }

    /// A left press on a block: starts a selection at `point`, or extends
    /// the existing one to it when `extend`. A double-click widens the
    /// selection to the word around `point`, a triple-click to the whole
    /// block.
    pub fn mouse_down(&self, point: SelectionPoint, extend: bool, click_count: usize, plain: &str) {
        let mut state = self.0.borrow_mut();
        let mut selection =
            if extend { state.selection.take() } else { None }.unwrap_or(TextSelection {
                anchor: point,
                focus: point,
            });
        match click_count {
            2 => {
                let span = word_span(plain, point.index);
                selection.anchor = SelectionPoint {
                    ordinal: point.ordinal,
                    index: span.start,
                };
                selection.focus = SelectionPoint {
                    ordinal: point.ordinal,
                    index: span.end,
                };
            }
            n if n >= 3 => {
                selection.anchor = SelectionPoint {
                    ordinal: point.ordinal,
                    index: 0,
                };
                selection.focus = SelectionPoint {
                    ordinal: point.ordinal,
                    index: plain.len(),
                };
            }
            _ => {
                if extend {
                    selection.focus = point;
                } else {
                    selection.anchor = point;
                    selection.focus = point;
                }
            }
        }
        state.selection = Some(selection);
        state.dragging = true;
    }

    /// A drag over a block: moves the selection's focus to `point`. Returns
    /// whether the selection changed, so the caller can skip a refresh.
    pub fn mouse_move(&self, point: SelectionPoint) -> bool {
        let mut state = self.0.borrow_mut();
        if !state.dragging {
            return false;
        }
        let Some(selection) = state.selection.as_mut() else {
            return false;
        };
        if selection.focus == point {
            return false;
        }
        selection.focus = point;
        true
    }

    /// A release anywhere: ends the drag. Returns whether one ended.
    pub fn mouse_up(&self) -> bool {
        let mut state = self.0.borrow_mut();
        if !state.dragging {
            return false;
        }
        state.dragging = false;
        true
    }
}

/// The byte range of block `ordinal` that `selection` covers, or `None`
/// when the selection does not touch it. Blocks strictly between the
/// endpoints are covered whole; the endpoint blocks are covered up to their
/// endpoint index.
pub fn covered_range(
    selection: &TextSelection,
    ordinal: usize,
    len: usize,
) -> Option<Range<usize>> {
    let (anchor, focus) = (&selection.anchor, &selection.focus);
    if anchor.ordinal == ordinal && focus.ordinal == ordinal {
        Some(anchor.index.min(focus.index)..anchor.index.max(focus.index))
    } else if anchor.ordinal == ordinal {
        Some(if anchor.ordinal < focus.ordinal {
            anchor.index..len
        } else {
            0..anchor.index
        })
    } else if focus.ordinal == ordinal {
        Some(if focus.ordinal < anchor.ordinal {
            focus.index..len
        } else {
            0..focus.index
        })
    } else if (anchor.ordinal.min(focus.ordinal)..anchor.ordinal.max(focus.ordinal))
        .contains(&ordinal)
    {
        Some(0..len)
    } else {
        None
    }
}

/// The byte range of the word around `index` — or of the whitespace run,
/// when `index` sits on whitespace — which a double-click selects.
fn word_span(text: &str, index: usize) -> Range<usize> {
    let index = index.min(text.len());
    let word = text[index..]
        .chars()
        .next()
        .is_some_and(|c| !c.is_whitespace());
    let mut start = index;
    while start > 0 {
        let Some(c) = text[..start].chars().next_back() else {
            break;
        };
        if c.is_whitespace() == word {
            break;
        }
        start -= c.len_utf8();
    }
    let mut end = index;
    while end < text.len() {
        let Some(c) = text[end..].chars().next() else {
            break;
        };
        if c.is_whitespace() == word {
            break;
        }
        end += c.len_utf8();
    }
    start..end
}

/// Resolves a selection against the render's registry — block ordinal to
/// text — into the string a copy produces: every block the selection covers
/// contributes its slice, in document order, the slices joined by newlines.
/// An empty or unresolvable selection resolves to `None`.
pub fn resolve_selection(selection: &TextSelection, registry: &[SharedString]) -> Option<String> {
    if selection.is_empty() {
        return None;
    }
    let first = selection.anchor.ordinal.min(selection.focus.ordinal);
    let last = selection.anchor.ordinal.max(selection.focus.ordinal);
    let mut parts: Vec<String> = Vec::new();
    for ordinal in first..=last {
        let Some(text) = registry.get(ordinal) else {
            continue;
        };
        let Some(range) = covered_range(selection, ordinal, text.len()) else {
            continue;
        };
        let range = snap_to_boundaries(text, range);
        if let Some(part) = text.get(range)
            && !part.is_empty()
        {
            parts.push(part.to_string());
        }
    }
    (!parts.is_empty()).then(|| parts.join("\n"))
}

/// Clamps a range made against older block text — a selection whose block
/// has since changed — back onto character boundaries inside the current
/// text, so copying never panics on a stale index.
fn snap_to_boundaries(text: &str, range: Range<usize>) -> Range<usize> {
    let mut start = range.start.min(text.len());
    let mut end = range.end.min(text.len());
    while start > 0 && !text.is_char_boundary(start) {
        start -= 1;
    }
    while end < text.len() && !text.is_char_boundary(end) {
        end += 1;
    }
    start..end
}

/// What the conversation's render pass threads through the markdown
/// renderer: the selection store every block shares, the next document-order
/// ordinal, and the registry mapping ordinals to block text for copy.
#[derive(Default)]
pub struct TextRenderContext {
    pub store: TextSelectionStore,
    next_ordinal: usize,
    pub registry: Vec<SharedString>,
}

impl TextRenderContext {
    /// Starts a render pass: fresh ordinals and an empty registry, the
    /// store shared with the blocks rendered last time.
    pub fn new(store: TextSelectionStore) -> Self {
        Self {
            store,
            next_ordinal: 0,
            registry: Vec::new(),
        }
    }

    /// Builds the selectable element for one block of conversation text:
    /// claims the next ordinal, registers the block's text so a selection
    /// can be resolved to a string at copy time, and derives the element id
    /// from the text so the block's state survives frames while it is
    /// unchanged.
    pub fn text(
        &mut self,
        plain: impl Into<SharedString>,
        highlights: Vec<(Range<usize>, HighlightStyle)>,
        mono: Vec<(Range<usize>, SharedString)>,
        links: Vec<(Range<usize>, String)>,
    ) -> SelectableText {
        let plain = plain.into();
        let ordinal = self.next_ordinal;
        self.next_ordinal += 1;
        self.registry.push(plain.clone());
        let mut styled = StyledText::new(plain.clone()).with_highlights(highlights);
        if !mono.is_empty() {
            styled = styled.with_font_family_overrides(mono);
        }
        SelectableText {
            id: content_id(&plain, ordinal),
            plain,
            styled,
            links,
            store: self.store.clone(),
            ordinal,
        }
    }
}

/// Per-block state kept across frames: element state outlives the mouse
/// handlers' closures, which a re-render between a press and its release
/// replaces.
#[derive(Default)]
struct SelectableTextState {
    /// Which link range a press landed on, checked against the release.
    link_down: Rc<Cell<Option<usize>>>,
}

/// Read-only text that can be selected with the mouse. Wraps a
/// [`StyledText`]: the selection paints as quads between the run backgrounds
/// and the glyphs, and the mouse handlers fold the drag into the shared
/// [`TextSelectionStore`].
pub struct SelectableText {
    id: ElementId,
    plain: SharedString,
    styled: StyledText,
    /// Clickable link ranges as (byte range, destination), opened when a
    /// press and its release land in the same range.
    links: Vec<(Range<usize>, String)>,
    store: TextSelectionStore,
    ordinal: usize,
}

impl Element for SelectableText {
    type RequestLayoutState = ();
    type PrepaintState = Hitbox;

    fn id(&self) -> Option<ElementId> {
        Some(self.id.clone())
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        id: Option<&GlobalElementId>,
        inspector_id: Option<&gpui::InspectorElementId>,
        window: &mut Window,
        cx: &mut gpui::App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        self.styled.request_layout(id, inspector_id, window, cx)
    }

    fn prepaint(
        &mut self,
        id: Option<&GlobalElementId>,
        inspector_id: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut gpui::App,
    ) -> Hitbox {
        self.styled
            .prepaint(id, inspector_id, bounds, request_layout, window, cx);
        window.insert_hitbox(bounds, HitboxBehavior::Normal)
    }

    fn paint(
        &mut self,
        id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        hitbox: &mut Hitbox,
        window: &mut Window,
        cx: &mut gpui::App,
    ) {
        let layout = self.styled.layout().clone();
        let hitbox = hitbox.clone();
        // The link press must survive the re-render the selection change
        // causes before the release arrives, so it lives in element state.
        let link_down = id.map(|id| {
            window.with_element_state::<SelectableTextState, _>(id, |state, _window| {
                let state = state.unwrap_or_default();
                (state.link_down.clone(), state)
            })
        });

        let cursor = if !self.links.is_empty()
            && layout
                .index_for_position(window.mouse_position())
                .is_ok_and(|index| self.links.iter().any(|(range, _)| range.contains(&index)))
        {
            CursorStyle::PointingHand
        } else {
            CursorStyle::IBeam
        };
        window.set_cursor_style(cursor, &hitbox);

        self.register_mouse_events(&layout, &hitbox, link_down, window, cx);

        let _ = layout.paint_background(window, cx);
        // The selection sits between the run backgrounds and the glyphs, so
        // a run's opaque background — an inline code span, say — doesn't
        // paint over the highlight.
        if let Some(selection) = self.store.selection()
            && let Some(range) = covered_range(&selection, self.ordinal, layout.len())
        {
            for quad in selection_quads(&layout, bounds, range, layout.line_height()) {
                window.paint_quad(quad);
            }
        }
        let _ = layout.paint_foreground(window, cx);
    }
}

impl SelectableText {
    fn register_mouse_events(
        &self,
        layout: &TextLayout,
        hitbox: &Hitbox,
        link_down: Option<Rc<Cell<Option<usize>>>>,
        window: &mut Window,
        _cx: &mut gpui::App,
    ) {
        // Left press: start or extend the selection at the pressed index.
        {
            let layout = layout.clone();
            let hitbox = hitbox.clone();
            let store = self.store.clone();
            let plain = self.plain.clone();
            let ordinal = self.ordinal;
            let link_down = link_down.clone();
            let links = self.links.clone();
            window.on_mouse_event(move |event: &MouseDownEvent, phase, window, cx| {
                if phase != DispatchPhase::Bubble
                    || event.button != MouseButton::Left
                    || !hitbox.is_hovered(window)
                {
                    return;
                }
                let index = layout
                    .index_for_position(event.position)
                    .unwrap_or_default()
                    .clamp(0, layout.len());
                if let Some(link_down) = link_down.as_ref() {
                    link_down.set(links.iter().position(|(range, _)| range.contains(&index)));
                }
                store.mouse_down(
                    SelectionPoint { ordinal, index },
                    event.modifiers.shift,
                    event.click_count,
                    &plain,
                );
                window.refresh();
                cx.stop_propagation();
            });
        }

        // Drag: extend the selection to the hovered block.
        {
            let layout = layout.clone();
            let hitbox = hitbox.clone();
            let store = self.store.clone();
            let ordinal = self.ordinal;
            window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, _| {
                if phase != DispatchPhase::Bubble
                    || event.pressed_button != Some(MouseButton::Left)
                    || !hitbox.is_hovered(window)
                {
                    return;
                }
                let index = layout
                    .index_for_position(event.position)
                    .unwrap_or_default()
                    .clamp(0, layout.len());
                if store.mouse_move(SelectionPoint { ordinal, index }) {
                    window.refresh();
                }
            });
        }

        // Release: end the drag wherever it lands, and open a link the
        // press and release both landed in.
        {
            let layout = layout.clone();
            let hitbox = hitbox.clone();
            let store = self.store.clone();
            let links = self.links.clone();
            window.on_mouse_event(move |event: &MouseUpEvent, phase, window, cx| {
                if phase != DispatchPhase::Bubble {
                    return;
                }
                if store.mouse_up() {
                    window.refresh();
                }
                let Some(pressed) = link_down.as_ref().and_then(|link_down| link_down.take())
                else {
                    return;
                };
                if !hitbox.is_hovered(window) {
                    return;
                }
                let index = layout
                    .index_for_position(event.position)
                    .unwrap_or_default();
                if let Some((range, url)) = links.get(pressed)
                    && range.contains(&index)
                {
                    cx.open_url(url);
                }
            });
        }
    }
}

/// One highlight quad per visual row the selection touches. A wrapped
/// logical line spans several rows, each starting at the line's left edge:
/// the first covered row runs from the selection's start to the row's right
/// edge, the last from the row's left edge to the selection's end, and any
/// rows between are covered in full out to the line's wrap width. The
/// layout counts one newline byte between logical lines, so the row walk
/// skips it.
fn selection_quads(
    layout: &TextLayout,
    bounds: Bounds<Pixels>,
    range: Range<usize>,
    line_height: Pixels,
) -> Vec<PaintQuad> {
    let mut quads = Vec::new();
    let mut line_start = 0;
    let mut top = bounds.origin.y;
    let left = bounds.origin.x;
    for line in layout.line_layouts().iter() {
        let line_end = line_start + line.len();
        let height = line_height * (line.wrap_boundaries().len() + 1) as f32;
        let start = range.start.max(line_start);
        let end = range.end.min(line_end);
        if start < end
            && let (Some(from), Some(to)) = (
                layout.position_for_index(start),
                layout.position_for_index(end),
            )
        {
            // `from` and `to` carry the row each endpoint landed on, so the
            // covered rows are the ones between them; a row covered in full
            // reaches the line's wrap width.
            let right = left + line.width();
            let first_row = ((from.y - top) / line_height).round() as usize;
            let last_row = ((to.y - top) / line_height).round() as usize;
            for row in first_row..=last_row {
                let row_top = top + line_height * row as f32;
                let x_from = if row == first_row { from.x } else { left };
                let x_to = if row == last_row { to.x } else { right };
                if x_from < x_to {
                    quads.push(fill(
                        Bounds::from_corners(
                            point(x_from, row_top),
                            point(x_to, row_top + line_height),
                        ),
                        rgba(SELECTION_COLOR),
                    ));
                }
            }
        }
        line_start = line_end + 1;
        top += height;
    }
    quads
}

/// A stable id for a block: element state keyed by it survives frames
/// while the block is unchanged. The ordinal is part of it so two
/// identical blocks at different positions keep state of their own.
fn content_id(text: &str, ordinal: usize) -> ElementId {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut hasher);
    ordinal.hash(&mut hasher);
    ElementId::from(hasher.finish())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selection_covers_blocks_between_its_endpoints() {
        let selection = TextSelection {
            anchor: SelectionPoint {
                ordinal: 1,
                index: 3,
            },
            focus: SelectionPoint {
                ordinal: 4,
                index: 2,
            },
        };
        assert_eq!(covered_range(&selection, 0, 10), None);
        assert_eq!(covered_range(&selection, 1, 10), Some(3..10));
        assert_eq!(covered_range(&selection, 2, 10), Some(0..10));
        assert_eq!(covered_range(&selection, 3, 10), Some(0..10));
        assert_eq!(covered_range(&selection, 4, 10), Some(0..2));
        assert_eq!(covered_range(&selection, 5, 10), None);
    }

    #[test]
    fn selection_within_one_block_spans_min_to_max() {
        let selection = TextSelection {
            anchor: SelectionPoint {
                ordinal: 2,
                index: 8,
            },
            focus: SelectionPoint {
                ordinal: 2,
                index: 3,
            },
        };
        assert_eq!(covered_range(&selection, 2, 10), Some(3..8));
        assert_eq!(covered_range(&selection, 1, 10), None);
    }

    #[test]
    fn word_span_expands_to_word_or_whitespace_runs() {
        assert_eq!(word_span("hello world", 6), 6..11);
        assert_eq!(word_span("hello world", 0), 0..5);
        assert_eq!(word_span("  ab", 1), 0..2);
        // "naïve" starts at byte 6: the é before it is two bytes wide.
        assert_eq!(word_span("café naïve", 6), 6..12);
    }

    #[test]
    fn multi_click_widens_the_selection() {
        let store = TextSelectionStore::default();
        let at = |index| SelectionPoint { ordinal: 0, index };

        // A double-click selects the word around the press.
        store.mouse_down(at(6), false, 2, "hello world");
        let selection = store.selection().unwrap();
        assert_eq!(covered_range(&selection, 0, 11), Some(6..11));

        // A triple-click selects the whole block.
        store.mouse_down(at(3), false, 3, "hello world");
        let selection = store.selection().unwrap();
        assert_eq!(covered_range(&selection, 0, 11), Some(0..11));
    }

    #[test]
    fn selection_resolves_to_its_text_in_document_order() {
        let registry: Vec<SharedString> = ["alpha", "beta", "gamma"]
            .into_iter()
            .map(SharedString::from)
            .collect();
        let selection = TextSelection {
            anchor: SelectionPoint {
                ordinal: 0,
                index: 2,
            },
            focus: SelectionPoint {
                ordinal: 2,
                index: 3,
            },
        };
        assert_eq!(
            resolve_selection(&selection, &registry).as_deref(),
            Some("pha\nbeta\ngam")
        );

        // A point selection covers nothing.
        let point = SelectionPoint {
            ordinal: 1,
            index: 1,
        };
        let point_selection = TextSelection {
            anchor: point,
            focus: point,
        };
        assert_eq!(resolve_selection(&point_selection, &registry), None);

        // An index past a block's text snaps instead of panicking.
        let stale = TextSelection {
            anchor: SelectionPoint {
                ordinal: 0,
                index: 2,
            },
            focus: SelectionPoint {
                ordinal: 0,
                index: 99,
            },
        };
        assert_eq!(resolve_selection(&stale, &registry).as_deref(), Some("pha"));
    }

    #[test]
    fn store_tracks_drag_and_clear() {
        let store = TextSelectionStore::default();
        assert!(!store.has_selection());
        assert!(!store.mouse_move(SelectionPoint {
            ordinal: 0,
            index: 0
        }));

        let point = SelectionPoint {
            ordinal: 0,
            index: 4,
        };
        store.mouse_down(point, false, 1, "hello");
        // A single click leaves a point selection, which covers nothing.
        assert!(!store.has_selection());
        assert!(store.mouse_move(SelectionPoint {
            ordinal: 0,
            index: 2
        }));
        assert!(store.has_selection());
        assert!(!store.mouse_move(SelectionPoint {
            ordinal: 0,
            index: 2
        }));
        assert!(store.mouse_up());
        assert!(!store.mouse_up());
        // A drag that never started on a block extends nothing.
        store.mouse_move(SelectionPoint {
            ordinal: 0,
            index: 1,
        });
        assert!(!store.mouse_move(SelectionPoint {
            ordinal: 0,
            index: 0
        }));
        assert!(store.clear());
        assert!(!store.clear());
        assert!(!store.has_selection());
    }
}

/// The GPUI harness pulls in criterion, proptest and plotters, so the
/// feature stays off by default; run these with `cargo test --features
/// test-support`.
#[cfg(all(test, feature = "test-support", target_os = "macos"))]
mod harness_tests {
    use super::*;
    use gpui::{
        Background, Entity, IntoElement, Modifiers, MouseButton, ParentElement, Render,
        SharedString, Styled as _, TestAppContext, VisualTestContext, Window, div, point, px, rgba,
    };

    /// Two selectable blocks sharing one store, the way a conversation
    /// renders its messages.
    struct SelectHost {
        store: TextSelectionStore,
    }

    impl Render for SelectHost {
        fn render(
            &mut self,
            _window: &mut Window,
            _cx: &mut gpui::Context<Self>,
        ) -> impl IntoElement {
            let mut ctx = TextRenderContext::new(self.store.clone());
            div()
                .size_full()
                .flex()
                .flex_col()
                .child(ctx.text("first block", vec![], vec![], vec![]))
                .child(ctx.text("second block", vec![], vec![], vec![]))
        }
    }

    fn selection(host: &Entity<SelectHost>, cx: &mut VisualTestContext) -> Option<TextSelection> {
        cx.update(|_, cx| host.read(cx).store.selection())
    }

    /// A drag that starts on one block and passes over the next selects
    /// everything between, and releasing ends the drag.
    #[gpui::test]
    fn a_drag_across_blocks_selects_what_it_passes_over(cx: &mut TestAppContext) {
        let (host, cx) = cx.add_window_view(|_, _| SelectHost {
            store: TextSelectionStore::default(),
        });

        // Press over the first block.
        cx.simulate_mouse_down(
            point(px(5.), px(5.)),
            MouseButton::Left,
            Modifiers::default(),
        );
        assert_eq!(selection(&host, cx).unwrap().anchor.ordinal, 0);

        // Drag down, probing until the focus lands on the second block: the
        // exact line height is the font's business, the ordinal is not.
        let mut y = px(5.);
        loop {
            cx.simulate_mouse_move(
                point(px(5.), y),
                Some(MouseButton::Left),
                Modifiers::default(),
            );
            if selection(&host, cx).unwrap().focus.ordinal == 1 {
                break;
            }
            y += px(5.);
            assert!(y < px(400.), "the drag never reached the second block");
        }

        // The first block is selected from the press onward, the second up
        // to where the drag stopped.
        let selected = selection(&host, cx).unwrap();
        assert_eq!(
            covered_range(&selected, 0, "first block".len()),
            Some(selected.anchor.index.."first block".len())
        );
        assert_eq!(
            covered_range(&selected, 1, "second block".len()),
            Some(0..selected.focus.index)
        );

        // Releasing ends the drag: a later move extends nothing.
        cx.simulate_mouse_up(point(px(5.), y), MouseButton::Left, Modifiers::default());
        let before = selection(&host, cx).unwrap();
        cx.simulate_mouse_move(
            point(px(5.), px(5.)),
            Some(MouseButton::Left),
            Modifiers::default(),
        );
        assert_eq!(selection(&host, cx).unwrap(), before);
    }

    /// A paragraph in a narrow column wraps onto several rows; a selection
    /// across them paints one one-row-tall highlight per row, not a single
    /// block spanning the wrapped line.
    struct WrappedHost {
        store: TextSelectionStore,
        text: SharedString,
    }

    impl Render for WrappedHost {
        fn render(
            &mut self,
            _window: &mut Window,
            _cx: &mut gpui::Context<Self>,
        ) -> impl IntoElement {
            let mut ctx = TextRenderContext::new(self.store.clone());
            div()
                .w(px(120.))
                .child(ctx.text(self.text.clone(), vec![], vec![], vec![]))
        }
    }

    #[gpui::test]
    fn a_selection_across_wrapped_rows_paints_one_quad_per_row(cx: &mut TestAppContext) {
        let text = "the quick brown fox jumps over the lazy dog ".repeat(12);
        let (host, cx) = cx.add_window_view(|_, _| WrappedHost {
            store: TextSelectionStore::default(),
            text: text.clone().into(),
        });

        // Select from the paragraph's start to a point past its first rows.
        cx.update(|window, cx| {
            let host = host.read(cx);
            host.store.mouse_down(
                SelectionPoint {
                    ordinal: 0,
                    index: 0,
                },
                false,
                1,
                &host.text,
            );
            host.store.mouse_move(SelectionPoint {
                ordinal: 0,
                index: 200,
            });
            window.refresh();
        });
        cx.run_until_parked();

        let expected = Background::from(rgba(SELECTION_COLOR));
        let quads: Vec<_> = cx.update(|window, _| {
            window
                .painted_quads()
                .into_iter()
                .filter(|quad| quad.background == expected)
                .collect()
        });

        // One highlight per covered row: the paragraph wraps well past two
        // rows, each quad is a single row tall, and each sits at its own
        // height rather than one tall block.
        assert!(
            quads.len() >= 2,
            "expected a quad per wrapped row, got {}",
            quads.len()
        );
        let height = quads[0].bounds.size.height.0;
        assert!(
            quads
                .iter()
                .all(|q| (q.bounds.size.height.0 - height).abs() < 0.5),
            "every row highlight should be one row tall"
        );
        let mut tops: Vec<f32> = quads.iter().map(|q| q.bounds.origin.y.0).collect();
        tops.sort_by(|a, b| a.partial_cmp(b).unwrap());
        tops.dedup_by(|a, b| (*a - *b).abs() < 0.5);
        assert_eq!(
            tops.len(),
            quads.len(),
            "each row highlight sits at its own height"
        );
    }
}
