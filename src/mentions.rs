//! File mentions: typing `@` in a prompt opens a picker over the
//! conversation's folder, and the picked file's path lands in the prompt.
//! The mention stays plain text: the agent gets the `@path` as typed and
//! reads the file itself if the turn needs it.

use std::path::Path;

use gpui::{Context, ScrollHandle, SharedString, div, prelude::*, px, rgb};

use crate::scrollbar::{Scrollbar, ScrollbarState};
use crate::workspace::Workspace;

/// Folders the picker never lists: dependency trees and build output
/// drown out the project's own files.
const SKIP_DIRS: [&str; 7] = [
    "node_modules",
    "target",
    "dist",
    "build",
    "out",
    "__pycache__",
    "coverage",
];
/// The most files one listing holds, so huge trees stay cheap to filter.
const MAX_FILES: usize = 10_000;
/// How deep the listing walks.
const MAX_DEPTH: usize = 12;
/// The most rows the picker shows for one query.
const MAX_ROWS: usize = 300;

/// The `@` mention query the prompt's text forms at the caret.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Trigger {
    /// The byte offset of the `@` that starts the mention.
    pub at: usize,
    /// The caret's offset when the query was read: the mention's end.
    pub end: usize,
    /// The query typed after the `@`.
    pub query: String,
}

/// The mention query at `caret`, if the text forms one: an `@` opening a
/// word, with nothing but the query between it and the caret.
pub fn trigger_at(text: &str, caret: usize) -> Option<Trigger> {
    let caret = caret.min(text.len());
    let before = &text[..caret];
    let at = before.rfind('@')?;
    let query = &before[at + 1..];
    if query.contains(char::is_whitespace) {
        return None;
    }
    if let Some(last) = text[..at].chars().next_back()
        && !last.is_whitespace()
    {
        return None;
    }
    Some(Trigger {
        at,
        end: caret,
        query: query.to_string(),
    })
}

/// The project's files, as root-relative paths, for the picker to filter.
/// The walk runs on a background thread: large trees must not block the UI.
pub fn list_files(root: &Path) -> Vec<String> {
    let mut files = Vec::new();
    let mut stack = vec![(root.to_path_buf(), 0usize)];
    while let Some((dir, depth)) = stack.pop() {
        if files.len() >= MAX_FILES {
            break;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut children = Vec::new();
        for entry in entries.flatten() {
            // The cap must hold within one directory too: a folder with
            // more eligible files than the limit would otherwise overflow
            // it, and every query would then re-rank the oversized list.
            if files.len() >= MAX_FILES {
                break;
            }
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with('.') || SKIP_DIRS.contains(&name.as_ref()) {
                continue;
            }
            let path = entry.path();
            // `metadata` follows symlinks, so a broken link drops out;
            // a symlinked folder is skipped to keep the walk acyclic.
            let Ok(meta) = std::fs::metadata(&path) else {
                continue;
            };
            let symlinked = path
                .symlink_metadata()
                .is_ok_and(|meta| meta.file_type().is_symlink());
            if meta.is_dir() {
                if !symlinked && depth + 1 < MAX_DEPTH {
                    children.push(path);
                }
            } else if meta.is_file()
                && let Some(rel) = path.strip_prefix(root).ok().and_then(|p| p.to_str())
            {
                files.push(rel.to_string());
            }
        }
        stack.extend(children.into_iter().map(|child| (child, depth + 1)));
    }
    files.sort();
    files
}

/// The indexes of `files` matching `query`, best first. Every
/// whitespace-separated token must match the path as a case-insensitive
/// subsequence; early and component-leading matches rank higher.
pub fn rank_paths(files: &[String], query: &str) -> Vec<usize> {
    let tokens: Vec<String> = query
        .split_whitespace()
        .map(|token| token.to_lowercase())
        .collect();
    let mut scored: Vec<(i64, usize)> = Vec::new();
    for (ix, path) in files.iter().enumerate() {
        let lower = path.to_lowercase();
        let mut score = 0;
        let mut matched = true;
        for token in &tokens {
            match score_token(&lower, token) {
                Some(scored) => score += scored,
                None => {
                    matched = false;
                    break;
                }
            }
        }
        if matched {
            scored.push((score, ix));
        }
    }
    scored.sort();
    scored.truncate(MAX_ROWS);
    scored.into_iter().map(|(_, ix)| ix).collect()
}

/// One token's score against a lowercased path: where its subsequence
/// match starts, with bonuses for opening a path component or the file
/// name.
fn score_token(lower: &str, token: &str) -> Option<i64> {
    let bytes = lower.as_bytes();
    let token = token.as_bytes();
    let mut next = 0;
    let mut start = None;
    for (ix, &byte) in bytes.iter().enumerate() {
        if byte != token[next] {
            continue;
        }
        if next == 0 {
            start = Some(ix);
        }
        next += 1;
        if next == token.len() {
            let start = start?;
            let mut score = start as i64;
            if start == 0 || bytes[start - 1] == b'/' {
                score -= 100;
            }
            if lower.rfind('/').is_some_and(|slash| start == slash + 1) {
                score -= 500;
            }
            return Some(score);
        }
    }
    None
}

/// One file row of the picker's list.
#[derive(Clone)]
pub struct MentionRow {
    /// The file's root-relative path.
    pub path: SharedString,
}

/// Everything the file picker's list renders, prepared by its owner.
pub struct MentionListData {
    pub rows: Vec<MentionRow>,
    pub highlight: usize,
    /// A notice shown in place of the list (loading or no matches).
    pub notice: Option<SharedString>,
    pub scroll: ScrollHandle,
    pub scrollbar: ScrollbarState,
}

/// The file picker's list: a compact card of matching files. The caller
/// positions it directly above the prompt.
///
/// The prompt keeps focus and types the query, and the [`Workspace`]
/// drives the list from the prompt's navigation keys and a row click: a
/// pick replaces the `@query` with the chosen path.
pub fn mention_list(data: &MentionListData, cx: &mut Context<Workspace>) -> impl IntoElement {
    div()
        .relative()
        .flex()
        .flex_col()
        .rounded_lg()
        .shadow_lg()
        .bg(rgb(0x181825))
        .border_1()
        .border_color(rgb(0x313244))
        .overflow_hidden()
        .child(
            div()
                .id("mention-files")
                .track_scroll(&data.scroll)
                .overflow_y_scroll()
                .max_h(px(300.))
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
                        .id(("mention-file", ix))
                        .flex()
                        .items_center()
                        .px_3()
                        .py_2()
                        .rounded_md()
                        .cursor_pointer()
                        .when(highlighted, |this| this.bg(rgb(0x313244)))
                        .text_color(if highlighted {
                            rgb(0xcdd6f4)
                        } else {
                            rgb(0x9399b2)
                        })
                        .hover(|style| style.text_color(rgb(0xcdd6f4)))
                        .child(div().truncate().text_sm().child(row.path.clone()))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.mention_select_ix(ix, window, cx)
                        }))
                })),
        )
        .child(
            div()
                .absolute()
                .top_0()
                .right_0()
                .h_full()
                .w(px(12.))
                .child(Scrollbar::vertical(&data.scroll, &data.scrollbar)),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trigger_needs_an_at_opening_a_word() {
        // An `@` at the start or after whitespace opens a query…
        assert_eq!(
            trigger_at("fix @src/main.rs", 16),
            Some(Trigger {
                at: 4,
                end: 16,
                query: "src/main.rs".into(),
            })
        );
        assert_eq!(
            trigger_at("@", 1),
            Some(Trigger {
                at: 0,
                end: 1,
                query: String::new(),
            })
        );
        // …not one inside a word, as in an email address…
        assert_eq!(trigger_at("email foo@bar.com", 17), None);
        // …nor one whose query has run into the next word…
        assert_eq!(trigger_at("a @b c", 6), None);
        // …though the caret's position decides, not the line's end.
        assert_eq!(
            trigger_at("a @b c", 4),
            Some(Trigger {
                at: 2,
                end: 4,
                query: "b".into(),
            })
        );
        // A second `@` inside the query breaks the trigger: the word
        // does not open with one.
        assert_eq!(trigger_at("@@abc", 5), None);
    }

    #[test]
    fn ranking_prefers_early_and_file_name_matches() {
        let files: Vec<String> = ["src/main.rs", "docs/main.md", "src/lib.rs"]
            .iter()
            .map(|path| path.to_string())
            .collect();
        // The file-name-leading match ranks first…
        let ranked = rank_paths(&files, "main");
        assert_eq!(ranked, vec![0, 1]);
        // …and every token must match, in any order.
        assert_eq!(rank_paths(&files, "src main"), vec![0]);
        assert_eq!(rank_paths(&files, "main src"), vec![0]);
        assert!(rank_paths(&files, "xyz").is_empty());
        // An empty query lists everything, alphabetically.
        assert_eq!(rank_paths(&files, ""), vec![0, 1, 2]);
    }
}
