//! Renders agent markdown output as GPUI elements.
//!
//! Agent replies — and the buffer of a turn still streaming — contain
//! markdown: headings, lists, fenced code blocks, tables and inline styles.
//! This module parses that markdown with `pulldown-cmark` into a small block
//! document ([`Block`]), then renders every block as a styled GPUI element,
//! so a conversation reads like a rendered document instead of raw source.
//!
//! Parsing is deliberately forgiving: agent output arrives token by token, so
//! half-written syntax (an unclosed fence, a cut-off table row) must still
//! render something sensible. `pulldown-cmark` never fails — it parses
//! whatever is there — and events we do not model are skipped rather than
//! shown as markup.
//!
//! Inline runs (bold, italic, code, links) are rendered with GPUI's
//! [`StyledText`], which lays a whole paragraph out as one wrapping text flow
//! with per-range styles, the way a browser renders a `<p>`. Combining two
//! inline styles (bold *and* italic) keeps only the innermost one; markdown
//! output rarely nests them, and the trade keeps the run model flat.
//! Paragraphs that contain links render inside [`InteractiveText`], which
//! hit-tests clicks against the link ranges and opens them in the browser.

use std::ops::Range;

use gpui::{
    AnyElement, ElementId, FontStyle, FontWeight, HighlightStyle, InteractiveElement as _,
    InteractiveText, IntoElement as _, ParentElement, SharedString,
    StatefulInteractiveElement as _, StrikethroughStyle, Styled, StyledText, UnderlineStyle, div,
    px, rgb,
};
use pulldown_cmark::{
    CodeBlockKind, Event, HeadingLevel, Options, Parser as CmarkParser, Tag, TagEnd,
};

/// The monospace family used for code. The app is macOS-only, where Menlo is
/// always present.
const MONO: &str = "Menlo";

/// Palette, matching the conversation view in `workspace`.
const TEXT: u32 = 0xbac2de;
const MUTED: u32 = 0x9399b2;
const FAINT: u32 = 0x6c7086;
const SURFACE: u32 = 0x313244;
const BACKDROP: u32 = 0x181825;
const LINK: u32 = 0x89b4fa;
const CODE_TEXT: u32 = 0xf5c2e7;
const QUOTE_BORDER: u32 = 0x585b70;
const HEADING: u32 = 0xcdd6f4;

/// Renders markdown text as a column of styled block elements.
///
/// The returned element carries its own palette, so it can sit anywhere in
/// the conversation column.
pub fn render_markdown(text: &str) -> AnyElement {
    let blocks = parse(text);
    div()
        .flex()
        .flex_col()
        .gap_3()
        .text_color(rgb(TEXT))
        .children(blocks.iter().map(render_block))
        .into_any_element()
}

// ---------------------------------------------------------------------------
// Document model
// ---------------------------------------------------------------------------

/// One piece of inline content with the style markdown gave it.
#[derive(Clone, Copy, Debug, PartialEq)]
enum InlineKind {
    Plain,
    Strong,
    Emphasis,
    Strike,
    Code,
    Link,
}

#[derive(Clone, Debug, PartialEq)]
struct Chunk {
    text: String,
    kind: InlineKind,
    /// Where the run points: a link's destination, or an image's URL. Only
    /// link runs carry one.
    url: Option<String>,
}

/// One row of a table: its cells, each cell inline content. `header` marks
/// the header row, which renders heavier.
#[derive(Clone, Debug, PartialEq)]
struct Row {
    header: bool,
    cells: Vec<Vec<Chunk>>,
}

/// A parsed block-level element of the document.
#[derive(Debug, PartialEq)]
enum Block {
    Heading {
        level: HeadingLevel,
        inline: Vec<Chunk>,
    },
    Paragraph(Vec<Chunk>),
    Code {
        lang: Option<String>,
        code: String,
    },
    Quote(Vec<Block>),
    List {
        ordered: bool,
        start: Option<u64>,
        items: Vec<Vec<Block>>,
    },
    Table(Vec<Row>),
    Rule,
    /// A container whose own markup is dropped but whose children render:
    /// footnote definitions and any block tag this renderer does not know.
    Group(Vec<Block>),
}

// ---------------------------------------------------------------------------
// Parser: markdown text -> document
// ---------------------------------------------------------------------------

/// Parses markdown into blocks.
///
/// The event cursor walks pulldown-cmark's stream recursively: block parsers
/// consume their `Start`/`End` pair, inline parsers stop at the closing `End`
/// and leave it for their caller. Every consumed `Start` is matched by an
/// `End`, so nothing leaks into a parent container and drops its siblings.
fn parse(text: &str) -> Vec<Block> {
    // Tables, strikethrough, task-list markers and footnotes: the GitHub
    // flavored extras agent output leans on. (In 0.13 `ENABLE_GFM` alone
    // only covers blockquote callout tags.)
    let parser = CmarkParser::new_ext(
        text,
        Options::ENABLE_TABLES
            | Options::ENABLE_STRIKETHROUGH
            | Options::ENABLE_TASKLISTS
            | Options::ENABLE_FOOTNOTES,
    );
    let mut md = Markdown {
        events: parser.peekable(),
    };
    md.parse_blocks()
}

/// A cursor over pulldown-cmark's event stream.
struct Markdown<'a> {
    events: std::iter::Peekable<CmarkParser<'a>>,
}

impl<'a> Markdown<'a> {
    /// Consumes events until the end of the current block container — an
    /// `End` event belonging to a tag this parser did not open — leaving that
    /// `End` for the caller, or until the stream ends.
    fn parse_blocks(&mut self) -> Vec<Block> {
        let mut blocks = Vec::new();
        while let Some(event) = self.events.peek() {
            if matches!(event, Event::End(_)) {
                return blocks;
            }
            if let Some(block) = self.parse_block() {
                blocks.push(block);
            }
        }
        blocks
    }

    /// Renders one block-level event, consuming it and everything it wraps.
    /// Returns `None` for events whose markup is dropped.
    fn parse_block(&mut self) -> Option<Block> {
        // Inline events can appear directly at block level in tight list
        // items, whose text pulldown-cmark does not wrap in a paragraph.
        // They form one paragraph run, stopped by the next block or the
        // container's `End`.
        let is_block = match self.events.peek() {
            Some(Event::Start(tag)) => Self::is_block_tag(tag),
            Some(Event::Rule) => true,
            Some(Event::End(_)) => true,
            _ => false,
        };
        if !is_block {
            let inline = self.parse_inline();
            return Some(Block::Paragraph(inline));
        }

        // Not an `End`: `parse_blocks` filters those out.
        let event = self.events.next().expect("event");
        Some(match event {
            Event::Start(Tag::Heading { level, .. }) => {
                let inline = self.parse_inline();
                self.expect_end();
                Block::Heading { level, inline }
            }
            Event::Start(Tag::Paragraph) => {
                let inline = self.parse_inline();
                self.expect_end();
                Block::Paragraph(inline)
            }
            Event::Start(Tag::BlockQuote(_)) => {
                let inner = self.parse_blocks();
                self.expect_end();
                Block::Quote(inner)
            }
            Event::Start(Tag::CodeBlock(kind)) => self.code_block(kind),
            Event::Start(Tag::List(start)) => self.list(start),
            Event::Start(Tag::Table(_)) => Block::Table(self.table()),
            Event::Rule => Block::Rule,
            // Raw HTML and metadata blocks are not rendered; their markup is
            // dropped.
            Event::Start(Tag::HtmlBlock) | Event::Start(Tag::MetadataBlock(_)) => {
                self.skip_until_end();
                return None;
            }
            // Footnote definitions and any other block tag (definition lists,
            // future tags) keep their children so nothing is lost.
            Event::Start(Tag::FootnoteDefinition(_)) | Event::Start(Tag::DefinitionList) => {
                let inner = self.parse_blocks();
                self.expect_end();
                Block::Group(inner)
            }
            Event::Start(_) => {
                let inner = self.parse_blocks();
                self.expect_end();
                Block::Group(inner)
            }
            // Unreachable: inline events took the run path above.
            Event::End(_) => return None,
            _ => return None,
        })
    }

    /// Whether a tag opens a block, as opposed to an inline run. Inline tags
    /// (strong, emphasis, links, and anything unknown) may appear directly
    /// at block level inside tight list items.
    fn is_block_tag(tag: &Tag) -> bool {
        matches!(
            tag,
            Tag::Paragraph
                | Tag::Heading { .. }
                | Tag::BlockQuote(_)
                | Tag::CodeBlock(_)
                | Tag::List(_)
                | Tag::Item
                | Tag::Table(_)
                | Tag::TableHead
                | Tag::TableRow
                | Tag::TableCell
                | Tag::HtmlBlock
                | Tag::FootnoteDefinition(_)
                | Tag::MetadataBlock(_)
                | Tag::DefinitionList
                | Tag::DefinitionListTitle
                | Tag::DefinitionListDefinition
        )
    }

    /// Consumes inline events until the closing `End` of the tag that opened
    /// the run or the start of the next block, leaving whichever it stopped
    /// at for the caller.
    fn parse_inline(&mut self) -> Vec<Chunk> {
        let mut chunks = Vec::new();
        loop {
            let stop = match self.events.peek() {
                Some(Event::End(_)) => true,
                Some(Event::Start(tag)) => Self::is_block_tag(tag),
                _ => false,
            };
            if stop {
                return chunks;
            }
            let event = self.events.next().expect("event");
            match event {
                Event::Text(text) => chunks.push(Chunk {
                    text: text.to_string(),
                    kind: InlineKind::Plain,
                    url: None,
                }),
                Event::Code(text) => chunks.push(Chunk {
                    text: text.to_string(),
                    kind: InlineKind::Code,
                    url: None,
                }),
                Event::SoftBreak | Event::HardBreak => chunks.push(Chunk {
                    text: "\n".into(),
                    kind: InlineKind::Plain,
                    url: None,
                }),
                Event::Start(Tag::Strong) => {
                    let inner = self.parse_inline();
                    self.expect_end();
                    chunks.extend(Self::retag(inner, InlineKind::Strong));
                }
                Event::Start(Tag::Emphasis) => {
                    let inner = self.parse_inline();
                    self.expect_end();
                    chunks.extend(Self::retag(inner, InlineKind::Emphasis));
                }
                Event::Start(Tag::Strikethrough) => {
                    let inner = self.parse_inline();
                    self.expect_end();
                    chunks.extend(Self::retag(inner, InlineKind::Strike));
                }
                Event::Start(Tag::Link { dest_url, .. }) => {
                    let inner = self.parse_inline();
                    self.expect_end();
                    // Links cannot nest, so every chunk of the run shares
                    // the link's destination.
                    let url = dest_url.to_string();
                    let mut retagged = Self::retag(inner, InlineKind::Link);
                    for chunk in &mut retagged {
                        chunk.url = Some(url.clone());
                    }
                    chunks.extend(retagged);
                }
                Event::Start(Tag::Image { dest_url, .. }) => {
                    // Images are not loaded; show the alt text, or the URL
                    // when the image has none, styled like a link — and
                    // clicking it opens the image URL.
                    let inner = self.parse_inline();
                    self.expect_end();
                    let label: String = inner.iter().map(|chunk| chunk.text.as_str()).collect();
                    let label = if label.trim().is_empty() {
                        dest_url.to_string()
                    } else {
                        label
                    };
                    chunks.push(Chunk {
                        text: label,
                        kind: InlineKind::Link,
                        url: Some(dest_url.to_string()),
                    });
                }
                // Inline HTML, math, footnote references and unknown inline
                // tags are skipped; their text children still render.
                Event::Start(_) => {
                    let inner = self.parse_inline();
                    self.expect_end();
                    chunks.extend(inner);
                }
                Event::TaskListMarker(checked) => chunks.push(Chunk {
                    text: if checked { "☑ " } else { "☐ " }.into(),
                    kind: InlineKind::Plain,
                    url: None,
                }),
                // Inline HTML, math, footnote references and unknown inline
                // tags are skipped; their text children still render.
                Event::Html(_)
                | Event::InlineHtml(_)
                | Event::FootnoteReference(_)
                | Event::InlineMath(_)
                | Event::DisplayMath(_)
                | Event::Rule
                | Event::End(_) => {}
            }
        }
    }

    /// Consumes the code of a fenced or indented block, including its `End`.
    fn code_block(&mut self, kind: CodeBlockKind<'a>) -> Block {
        let mut code = String::new();
        loop {
            match self.events.next() {
                Some(Event::Text(text)) | Some(Event::Code(text)) => code.push_str(&text),
                Some(Event::SoftBreak) | Some(Event::HardBreak) => code.push('\n'),
                Some(Event::End(TagEnd::CodeBlock)) => break,
                Some(_) => {}
                None => break,
            }
        }
        let lang = match kind {
            CodeBlockKind::Fenced(info) if !info.trim().is_empty() => Some(info.trim().to_string()),
            _ => None,
        };
        Block::Code {
            lang,
            code: code.trim_end_matches('\n').to_string(),
        }
    }

    /// Parses a list, deciding bullet vs. numbering from the closing `End`,
    /// which says whether it was ordered.
    fn list(&mut self, start: Option<u64>) -> Block {
        let mut items = Vec::new();
        while matches!(self.events.peek(), Some(Event::Start(Tag::Item))) {
            self.events.next();
            let blocks = self.parse_blocks();
            self.expect_end();
            items.push(blocks);
        }
        // `TagEnd::List(true)` means ordered.
        let ordered = matches!(self.events.peek(), Some(Event::End(TagEnd::List(true))));
        self.expect_end();
        Block::List {
            ordered,
            start,
            items,
        }
    }

    /// Parses a GFM table into rows of cells. Header cells may sit directly
    /// under `TableHead` without a `TableRow` wrapper, or inside one; both
    /// shapes are handled.
    fn table(&mut self) -> Vec<Row> {
        let mut rows = Vec::new();
        let mut in_head = false;
        loop {
            match self.events.peek() {
                Some(Event::Start(Tag::TableHead)) => {
                    self.events.next();
                    in_head = true;
                    let cells = self.table_cells();
                    if !cells.is_empty() {
                        rows.push(Row {
                            header: true,
                            cells,
                        });
                    }
                }
                Some(Event::End(TagEnd::TableHead)) => {
                    self.events.next();
                    in_head = false;
                }
                Some(Event::Start(Tag::TableRow)) => {
                    self.events.next();
                    let cells = self.table_cells();
                    rows.push(Row {
                        header: in_head,
                        cells,
                    });
                    self.expect_end();
                }
                Some(Event::End(TagEnd::Table)) => {
                    self.events.next();
                    break;
                }
                // Any other table event is skipped.
                Some(_) => {
                    self.events.next();
                }
                None => break,
            }
        }
        rows
    }

    /// Consumes consecutive `TableCell` events, leaving the first non-cell
    /// event for the caller.
    fn table_cells(&mut self) -> Vec<Vec<Chunk>> {
        let mut cells = Vec::new();
        while matches!(self.events.peek(), Some(Event::Start(Tag::TableCell))) {
            self.events.next();
            let cell = self.parse_inline();
            self.expect_end();
            cells.push(cell);
        }
        cells
    }

    /// Re-tags a nested run with the enclosing inline style. The innermost
    /// style wins where two nest.
    fn retag(mut chunks: Vec<Chunk>, kind: InlineKind) -> Vec<Chunk> {
        for chunk in &mut chunks {
            chunk.kind = kind;
        }
        chunks
    }

    /// Consumes the `End` that closes the tag just parsed.
    fn expect_end(&mut self) {
        if matches!(self.events.peek(), Some(Event::End(_))) {
            self.events.next();
        }
    }

    /// Consumes events up to and including the next `End`, for tags whose
    /// content is dropped.
    fn skip_until_end(&mut self) {
        let mut depth = 1usize;
        for event in self.events.by_ref() {
            match event {
                Event::Start(_) => depth += 1,
                Event::End(_) => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
                _ => {}
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Renderer: document -> GPUI elements
// ---------------------------------------------------------------------------

fn render_block(block: &Block) -> AnyElement {
    match block {
        Block::Heading { level, inline } => {
            let (size, margin) = match level {
                HeadingLevel::H1 => (px(20.), px(6.)),
                HeadingLevel::H2 => (px(17.), px(5.)),
                HeadingLevel::H3 => (px(15.5), px(4.)),
                HeadingLevel::H4 => (px(14.5), px(3.)),
                HeadingLevel::H5 => (px(14.), px(3.)),
                HeadingLevel::H6 => (px(13.5), px(2.)),
            };
            div()
                .mt(margin)
                .text_size(size)
                .font_weight(FontWeight::SEMIBOLD)
                .child(inline_element(inline))
                .into_any_element()
        }
        Block::Paragraph(inline) => div().child(inline_element(inline)).into_any_element(),
        Block::Code { lang, code } => {
            let mut block = div().flex().flex_col().gap_1p5();
            if let Some(lang) = lang {
                block = block.child(div().text_xs().text_color(rgb(FAINT)).child(lang.clone()));
            }
            block = block.child(
                div()
                    // A stable, content-derived id makes the block stateful,
                    // which is what enables scrolling; identical code blocks
                    // share one scroll position, which is fine.
                    .id(ElementId::from(hash_code(code)))
                    // Flex, not block: a block container stretches its child
                    // to the viewport, so long lines would wrap in place and
                    // the scroll range would stay zero. As a flex item that
                    // never shrinks, the nowrap text sizes to its content and
                    // overflows into the scroll viewport instead.
                    .flex()
                    .font_family(MONO)
                    .text_size(px(12.5))
                    .text_color(rgb(CODE_TEXT))
                    .bg(rgb(BACKDROP))
                    .rounded_md()
                    .p_3()
                    .w_full()
                    .overflow_x_scroll()
                    .child(
                        div()
                            .flex_none()
                            .whitespace_nowrap()
                            .child(SharedString::from(code.clone())),
                    ),
            );
            block.into_any_element()
        }
        Block::Quote(inner) => div()
            .flex()
            .flex_col()
            .gap_3()
            .border_l_2()
            .border_color(rgb(QUOTE_BORDER))
            .pl_3()
            .text_color(rgb(MUTED))
            .child(render_blocks(inner))
            .into_any_element(),
        Block::List {
            ordered,
            start,
            items,
        } => {
            let mut number = start.unwrap_or(1);
            let rows: Vec<AnyElement> = items
                .iter()
                .map(|blocks| {
                    let marker = if *ordered {
                        let text = format!("{number}.");
                        number += 1;
                        text
                    } else {
                        "•".to_string()
                    };
                    div()
                        .flex()
                        .flex_row()
                        .gap_2()
                        .child(
                            div()
                                .flex_none()
                                .w(px(20.))
                                .text_right()
                                .text_color(rgb(FAINT))
                                .child(marker),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap_2()
                                .flex_1()
                                .min_w_0()
                                .child(render_blocks(blocks)),
                        )
                        .into_any_element()
                })
                .collect();
            div()
                .flex()
                .flex_col()
                .gap_1p5()
                .children(rows)
                .into_any_element()
        }
        Block::Table(rows) => {
            let last = rows.len().saturating_sub(1);
            let rendered: Vec<AnyElement> = rows
                .iter()
                .enumerate()
                .map(|(ix, row)| {
                    let mut row_div = div().flex().flex_row();
                    if ix != last {
                        row_div = row_div.border_b_1().border_color(rgb(SURFACE));
                    }
                    row_div = row_div.children(row.cells.iter().map(|cell| {
                        let mut cell_div = div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .flex_1()
                            .min_w_0()
                            .px_3()
                            .py_2()
                            .text_sm();
                        if row.header {
                            cell_div = cell_div
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(HEADING));
                        }
                        cell_div.child(inline_element(cell)).into_any_element()
                    }));
                    row_div.into_any_element()
                })
                .collect();
            div()
                .flex()
                .flex_col()
                .rounded_md()
                .border_1()
                .border_color(rgb(SURFACE))
                .overflow_hidden()
                .children(rendered)
                .into_any_element()
        }
        Block::Rule => div().h_px().bg(rgb(SURFACE)).my_1().into_any_element(),
        Block::Group(inner) => render_blocks(inner),
    }
}

fn render_blocks(blocks: &[Block]) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .gap_3()
        .children(blocks.iter().map(render_block))
        .into_any_element()
}

/// One wrapping text flow with a style per markdown run. Link runs become
/// clickable ranges that open their destination in the browser.
fn inline_element(chunks: &[Chunk]) -> AnyElement {
    if chunks.is_empty() {
        return div().into_any_element();
    }
    let mut text = String::new();
    let mut highlights: Vec<(Range<usize>, HighlightStyle)> = Vec::new();
    let mut mono: Vec<(Range<usize>, SharedString)> = Vec::new();
    let mut link_ranges: Vec<Range<usize>> = Vec::new();
    let mut link_urls: Vec<String> = Vec::new();
    for chunk in chunks {
        if chunk.text.is_empty() {
            continue;
        }
        let start = text.len();
        text.push_str(&chunk.text);
        let range = start..text.len();
        if chunk.kind == InlineKind::Link
            && let Some(url) = &chunk.url
        {
            // Adjacent runs of one link merge into a single clickable
            // range, so a click on their shared boundary still counts.
            match link_ranges.last_mut() {
                Some(last) if last.end == start && link_urls.last() == Some(url) => {
                    *last = range.clone();
                }
                _ => {
                    link_ranges.push(range.clone());
                    link_urls.push(url.clone());
                }
            }
        }
        let style = match chunk.kind {
            InlineKind::Plain => continue,
            InlineKind::Strong => HighlightStyle {
                font_weight: Some(FontWeight::BOLD),
                ..Default::default()
            },
            InlineKind::Emphasis => HighlightStyle {
                font_style: Some(FontStyle::Italic),
                ..Default::default()
            },
            InlineKind::Strike => HighlightStyle {
                strikethrough: Some(StrikethroughStyle {
                    thickness: px(1.),
                    color: None,
                }),
                ..Default::default()
            },
            InlineKind::Code => {
                mono.push((range.clone(), MONO.into()));
                HighlightStyle {
                    color: Some(rgb(CODE_TEXT).into()),
                    background_color: Some(rgb(SURFACE).into()),
                    ..Default::default()
                }
            }
            InlineKind::Link => HighlightStyle {
                color: Some(rgb(LINK).into()),
                underline: Some(UnderlineStyle {
                    thickness: px(1.),
                    color: None,
                    wavy: false,
                }),
                ..Default::default()
            },
        };
        highlights.push((range, style));
    }
    let element_id = ElementId::from(hash_code(&text));
    let styled = StyledText::new(text)
        .with_highlights(highlights)
        .with_font_family_overrides(mono);
    if link_ranges.is_empty() {
        return styled.into_any_element();
    }
    // The element id is a hash of the paragraph text: state keyed by it is
    // stable across frames while the text is, which is what lets a click
    // span a mousedown/mouseup refresh.
    InteractiveText::new(element_id, styled)
        .on_click(link_ranges, move |ix, _window, cx| {
            if let Some(url) = link_urls.get(ix) {
                cx.open_url(url);
            }
        })
        .into_any_element()
}

/// A stable hash of a code block's text, used as its element id.
fn hash_code(code: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    code.hash(&mut hasher);
    hasher.finish()
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    /// The structure a realistic agent reply must produce: every block kind
    /// in order, with its content, level and inline styles intact. Guards
    /// against the event cursor dropping, reordering or mis-nesting content.
    #[test]
    fn parses_agent_output_into_blocks() {
        let blocks = parse(
            "\
# Title

Intro **bold** and *em* and `code` and ~~gone~~ and [link](https://example.com).

## List

- first
- second
  - nested
1. one
3. three

```rust
fn main() {}
```

> quoted **text**

| a | b |
|---|---|
| 1 | 2 |

---

trailing paragraph
",
        );

        let kinds: Vec<&str> = blocks
            .iter()
            .map(|block| match block {
                Block::Heading { .. } => "heading",
                Block::Paragraph(_) => "paragraph",
                Block::Code { .. } => "code",
                Block::Quote(_) => "quote",
                Block::List { .. } => "list",
                Block::Table(_) => "table",
                Block::Rule => "rule",
                Block::Group(_) => "group",
            })
            .collect();
        assert_eq!(
            kinds,
            [
                "heading",
                "paragraph",
                "heading",
                "list",
                "list",
                "code",
                "quote",
                "table",
                "rule",
                "paragraph"
            ]
        );

        // Heading level and inline styles of the intro paragraph.
        assert!(matches!(
            blocks[0],
            Block::Heading {
                level: HeadingLevel::H1,
                ..
            }
        ));
        assert_eq!(
            blocks[1],
            Block::Paragraph(vec![
                Chunk {
                    text: "Intro ".into(),
                    kind: InlineKind::Plain,
                    url: None,
                },
                Chunk {
                    text: "bold".into(),
                    kind: InlineKind::Strong,
                    url: None,
                },
                Chunk {
                    text: " and ".into(),
                    kind: InlineKind::Plain,
                    url: None,
                },
                Chunk {
                    text: "em".into(),
                    kind: InlineKind::Emphasis,
                    url: None,
                },
                Chunk {
                    text: " and ".into(),
                    kind: InlineKind::Plain,
                    url: None,
                },
                Chunk {
                    text: "code".into(),
                    kind: InlineKind::Code,
                    url: None,
                },
                Chunk {
                    text: " and ".into(),
                    kind: InlineKind::Plain,
                    url: None,
                },
                Chunk {
                    text: "gone".into(),
                    kind: InlineKind::Strike,
                    url: None,
                },
                Chunk {
                    text: " and ".into(),
                    kind: InlineKind::Plain,
                    url: None,
                },
                Chunk {
                    text: "link".into(),
                    kind: InlineKind::Link,
                    url: Some("https://example.com".into()),
                },
                Chunk {
                    text: ".".into(),
                    kind: InlineKind::Plain,
                    url: None,
                },
            ])
        );

        // Two lists back to back: the bullets, then the ordered one keeping
        // its start number.
        assert_eq!(
            blocks[3],
            Block::List {
                ordered: false,
                start: None,
                items: vec![
                    vec![Block::Paragraph(vec![Chunk {
                        text: "first".into(),
                        kind: InlineKind::Plain,
                        url: None,
                    }])],
                    vec![
                        Block::Paragraph(vec![Chunk {
                            text: "second".into(),
                            kind: InlineKind::Plain,
                            url: None,
                        }]),
                        Block::List {
                            ordered: false,
                            start: None,
                            items: vec![vec![Block::Paragraph(vec![Chunk {
                                text: "nested".into(),
                                kind: InlineKind::Plain,
                                url: None,
                            }])]],
                        },
                    ],
                ],
            }
        );
        assert_eq!(
            blocks[4],
            Block::List {
                ordered: true,
                start: Some(1),
                items: vec![
                    vec![Block::Paragraph(vec![Chunk {
                        text: "one".into(),
                        kind: InlineKind::Plain,
                        url: None,
                    }])],
                    vec![Block::Paragraph(vec![Chunk {
                        text: "three".into(),
                        kind: InlineKind::Plain,
                        url: None,
                    }])],
                ],
            }
        );

        // Code keeps its language and body; the paragraph after the closing
        // fence of every block above still rendered (see `kinds`).
        assert_eq!(
            blocks[5],
            Block::Code {
                lang: Some("rust".into()),
                code: "fn main() {}".into(),
            }
        );

        // The quote's inline content survives.
        assert_eq!(
            blocks[6],
            Block::Quote(vec![Block::Paragraph(vec![
                Chunk {
                    text: "quoted ".into(),
                    kind: InlineKind::Plain,
                    url: None,
                },
                Chunk {
                    text: "text".into(),
                    kind: InlineKind::Strong,
                    url: None,
                },
            ])])
        );

        // The table: header row flagged, body cells parsed.
        assert_eq!(
            blocks[7],
            Block::Table(vec![
                Row {
                    header: true,
                    cells: vec![
                        vec![Chunk {
                            text: "a".into(),
                            kind: InlineKind::Plain,
                            url: None,
                        }],
                        vec![Chunk {
                            text: "b".into(),
                            kind: InlineKind::Plain,
                            url: None,
                        }],
                    ],
                },
                Row {
                    header: false,
                    cells: vec![
                        vec![Chunk {
                            text: "1".into(),
                            kind: InlineKind::Plain,
                            url: None,
                        }],
                        vec![Chunk {
                            text: "2".into(),
                            kind: InlineKind::Plain,
                            url: None,
                        }],
                    ],
                },
            ])
        );

        assert!(matches!(blocks[8], Block::Rule));
        assert_eq!(
            blocks[9],
            Block::Paragraph(vec![Chunk {
                text: "trailing paragraph".into(),
                kind: InlineKind::Plain,
                url: None,
            }])
        );
    }

    /// Links and images carry their destination, so the renderer can make
    /// them clickable; runs inside a link (bold, code) all share it.
    #[test]
    fn links_and_images_carry_their_destination() {
        let blocks = parse(
            "\
[link](https://example.com) and **bold [in link](https://nested.dev)** and <https://autolink.dev>

![img](https://x.y/i.png) and ![](https://bare.dev/i.png)
",
        );

        let Block::Paragraph(chunks) = &blocks[0] else {
            panic!("expected a paragraph");
        };
        assert_eq!(chunks[0].text, "link");
        assert_eq!(chunks[0].url.as_deref(), Some("https://example.com"));
        // The autolink at the end of the paragraph.
        let autolink = chunks.last().expect("autolink chunk");
        assert_eq!(autolink.kind, InlineKind::Link);
        assert_eq!(autolink.url.as_deref(), Some("https://autolink.dev"));

        // A run nested in a link keeps the link's destination.
        let nested = chunks
            .iter()
            .find(|chunk| chunk.text == "in link")
            .expect("nested link chunk");
        assert_eq!(nested.url.as_deref(), Some("https://nested.dev"));

        // Images point at their URL; an image without alt text falls back to
        // showing the URL, still clickable.
        let Block::Paragraph(images) = &blocks[1] else {
            panic!("expected a paragraph");
        };
        assert_eq!(images[0].text, "img");
        assert_eq!(images[0].url.as_deref(), Some("https://x.y/i.png"));
        let bare = images
            .iter()
            .find(|chunk| chunk.kind == InlineKind::Link && chunk.text.starts_with("https://"))
            .expect("bare image chunk");
        assert_eq!(bare.url.as_deref(), Some("https://bare.dev/i.png"));
    }

    /// Plain runs never carry a URL, so non-link text stays non-clickable.
    #[test]
    fn plain_runs_have_no_destination() {
        let blocks = parse("just **plain** text");
        let Block::Paragraph(chunks) = &blocks[0] else {
            panic!("expected a paragraph");
        };
        assert!(chunks.iter().all(|chunk| chunk.url.is_none()));
    }

    /// Content after a block must not be swallowed by it: a paragraph, list
    /// and table each followed by more text all keep their siblings.
    #[test]
    fn blocks_do_not_swallow_following_content() {
        let blocks = parse(
            "\
before

```
code
```

- item

| h |
|---|
| c |

after
",
        );
        assert_eq!(blocks.len(), 5);
        assert!(matches!(blocks[0], Block::Paragraph(_)));
        assert!(matches!(blocks[1], Block::Code { .. }));
        assert!(matches!(blocks[2], Block::List { .. }));
        assert!(matches!(blocks[3], Block::Table(_)));
        assert_eq!(
            blocks[4],
            Block::Paragraph(vec![Chunk {
                text: "after".into(),
                kind: InlineKind::Plain,
                url: None,
            }])
        );
    }

    /// Half-written markdown — what a streaming turn looks like mid-flight —
    /// must parse and render without panicking. Every prefix of a rich
    /// document, plus adversarial fragments.
    #[test]
    fn truncated_and_adversarial_input_still_parses() {
        let rich = "\
# Head

Some **bold** text with `code` and a [link](https://x.y).

- a
- b
  - c

```py
print(1)
```

> quote

| a | b |
|---|---|
| 1 | 2 |
";
        let chars: Vec<char> = rich.chars().collect();
        for end in 0..chars.len() {
            let prefix: String = chars[..end].iter().collect();
            assert!(!parse(&prefix).is_empty() || prefix.trim().is_empty());
            let _ = render_markdown(&prefix);
        }

        let adversarial = [
            "",
            "   ",
            "```",
            "```unclosed\nstill code",
            "**unclosed",
            "| a | b\n|---|---\n| 1",
            "> ",
            "-",
            "- [x] task\n- [ ] todo",
            "<div>html</div>\n\n<b>inline</b>",
            "foot[^1]\n\n[^1]: definition",
            "![alt](img.png)\n![](https://x.y/i.png)",
            "a\n---\nb",
            "deep\n- 1\n  - 2\n    - 3\n      - 4",
            "unicode: café 日本語 🎉\u{301}",
            "text with <b>html</b> inside",
        ];
        for sample in adversarial {
            let _ = render_markdown(sample);
        }
    }
}

/// The code block's horizontal scrolling depends on GPUI's flex layout, so
/// pin the contract it rests on: a block container stretches its text child
/// to the viewport — even with `whitespace_nowrap` the child never exceeds
/// the container and the scroll range stays zero — while a flex container
/// with a `flex_none` nowrap child sizes to its content and overflows into
/// the scroll viewport. If a future GPUI makes block containers scroll their
/// overflow, the first assertion flips and the code block can drop the flex
/// workaround.
#[cfg(all(test, feature = "test-support", target_os = "macos"))]
mod scroll_tests {
    use gpui::{
        Context, InteractiveElement, IntoElement, ParentElement, Render, ScrollHandle,
        StatefulInteractiveElement, Styled, TestAppContext, Window, div, px,
    };

    /// A 300px scroll strip holding one long line of text, laid out either
    /// as a block child or as a `flex_none` child of a flex container.
    struct Strip {
        handle: ScrollHandle,
        flex: bool,
        nowrap: bool,
    }

    impl Render for Strip {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            let mut outer = div()
                .id("strip")
                .w(px(300.))
                .overflow_x_scroll()
                .track_scroll(&self.handle);
            if self.flex {
                outer = outer.flex();
            }
            let mut text = div().child("x".repeat(200));
            if self.nowrap {
                text = text.whitespace_nowrap();
            }
            if self.flex {
                text = text.flex_none();
            }
            outer.child(text)
        }
    }

    fn scroll_max(cx: &mut TestAppContext, flex: bool, nowrap: bool) -> gpui::Pixels {
        let handle = ScrollHandle::new();
        let h = handle.clone();
        let (_view, v) = cx.add_window_view(move |_, _| Strip {
            handle: h,
            flex,
            nowrap,
        });
        v.run_until_parked();
        handle.max_offset().x
    }

    #[gpui::test]
    fn nowrap_text_in_a_block_container_does_not_scroll(cx: &mut TestAppContext) {
        assert_eq!(scroll_max(cx, false, true), px(0.));
    }

    #[gpui::test]
    fn a_flex_none_nowrap_child_overflows_the_scroll_viewport(cx: &mut TestAppContext) {
        assert!(scroll_max(cx, true, true) > px(0.));
    }
}
