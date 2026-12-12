//! The root view: a sidebar listing projects and their conversations on the
//! left and, in the center, the selected conversation with a prompt pinned
//! below it.

use gpui::{
    AnyElement, App, Context, Entity, FocusHandle, Focusable, ScrollHandle, SharedString, Window,
    div, prelude::*, px, rgb,
};

use crate::scrollbar::{Scrollbar, ScrollbarState};
use crate::text_area::TextArea;

const CONTENT_MAX_WIDTH: f32 = 720.;
const SCROLLBAR_WIDTH: f32 = 12.;
/// Prompt height cap (fraction of the window) when it stands alone...
const PROMPT_MAX_HEIGHT_ALONE: f32 = 0.7;
/// ...and when it shares the column with a conversation.
const PROMPT_MAX_HEIGHT_WITH_CONVERSATION: f32 = 0.4;

#[derive(Clone, Copy, PartialEq)]
enum Role {
    User,
    Assistant,
}

struct Message {
    role: Role,
    text: SharedString,
}

struct Conversation {
    title: SharedString,
    messages: Vec<Message>,
    scroll_handle: ScrollHandle,
    scrollbar: ScrollbarState,
    /// Each conversation keeps its own draft, cursor and selection.
    prompt: Entity<TextArea>,
}

impl Conversation {
    fn new(title: impl Into<SharedString>, messages: Vec<Message>, cx: &mut App) -> Self {
        // Keep the prompt from crowding out the conversation above it.
        let max_height = if messages.is_empty() {
            PROMPT_MAX_HEIGHT_ALONE
        } else {
            PROMPT_MAX_HEIGHT_WITH_CONVERSATION
        };
        let prompt = cx.new(|cx| {
            let mut prompt = TextArea::new("Describe what you want to build…", cx);
            prompt.set_max_height_fraction(max_height, cx);
            prompt
        });
        Self {
            title: title.into(),
            messages,
            scroll_handle: ScrollHandle::new(),
            scrollbar: ScrollbarState::default(),
            prompt,
        }
    }

    fn untitled(cx: &mut App) -> Self {
        Self::new("New conversation", Vec::new(), cx)
    }
}

struct Project {
    name: SharedString,
    /// Most recent first.
    conversations: Vec<Conversation>,
    expanded: bool,
}

impl Project {
    fn new(name: impl Into<SharedString>, conversations: Vec<Conversation>) -> Self {
        Self {
            name: name.into(),
            conversations,
            expanded: true,
        }
    }
}

/// Indices of a conversation within the workspace.
#[derive(Clone, Copy, PartialEq)]
struct Selection {
    project: usize,
    conversation: usize,
}

fn messages(turns: &[(Role, &str)]) -> Vec<Message> {
    turns
        .iter()
        .map(|&(role, text)| Message {
            role,
            text: SharedString::from(text.to_string()),
        })
        .collect()
}

/// Mock conversation history until conversations are persisted.
fn mock_conversation() -> Vec<Message> {
    let turns: [(Role, &str); 10] = [
        (
            Role::User,
            "I want to build a desktop app for running several coding agents side by side. Where should I start?",
        ),
        (
            Role::Assistant,
            "Start with the shell: a window with a project sidebar on the left and a main area for the active project. \
             Each project gets its own conversation history and a prompt box at the bottom.\n\n\
             Once the layout feels right, we can wire the prompt up to an agent process and stream its output into the conversation.",
        ),
        (
            Role::User,
            "Which UI toolkit would you recommend for a Rust app that needs to stay fast with long transcripts?",
        ),
        (
            Role::Assistant,
            "GPUI is a good fit. It renders on the GPU, has a flexbox-style layout API, and is what the Zed editor is built on, \
             so it is proven with large amounts of text.\n\n\
             The trade-off is that it is still young: fewer ready-made widgets, so we will write a few things ourselves, \
             like the multi-line text area and the scrollbar.",
        ),
        (Role::User, "Sounds good. Let's do the text area first."),
        (
            Role::Assistant,
            "Done. The text area supports soft wrapping, selection with the mouse and keyboard, copy/cut/paste, \
             and grows with its content up to 70% of the window height before it starts scrolling.",
        ),
        (
            Role::User,
            "Nice. Can the scrollbar be draggable too? Right now I can only use the wheel.",
        ),
        (
            Role::Assistant,
            "Yes. I added a small scrollbar element driven by the same scroll handle as the content. \
             You can drag the thumb, click the track to jump, and it hides itself when everything fits.",
        ),
        (
            Role::User,
            "Great. Next I'd like each project to show its conversation above the prompt.",
        ),
        (
            Role::Assistant,
            "The conversation now fills the space above the prompt and scrolls on its own, \
             while the prompt stays pinned to the bottom so it is always within reach.",
        ),
    ];
    messages(&turns)
}

/// Mock projects and conversations until they are persisted.
fn mock_projects(cx: &mut App) -> Vec<Project> {
    vec![
        Project::new(
            "multicoder",
            vec![
                Conversation::new(
                    "Workspace shell and conversation view",
                    mock_conversation(),
                    cx,
                ),
                Conversation::new(
                    "Quit when the last window closes",
                    messages(&[
                        (
                            Role::User,
                            "Closing the window leaves the app running in the dock. Can it quit instead?",
                        ),
                        (
                            Role::Assistant,
                            "Sure. I subscribed to window-closed events and quit once no windows remain, \
                             and bound cmd-q to a Quit action so the shortcut works too.",
                        ),
                    ]),
                    cx,
                ),
                Conversation::new(
                    "Project scaffold",
                    messages(&[
                        (Role::User, "Set up a new Rust project with GPUI."),
                        (
                            Role::Assistant,
                            "Created the crate with gpui and gpui_platform. Dependencies build with optimizations \
                             even in dev so rendering stays smooth.",
                        ),
                    ]),
                    cx,
                ),
            ],
        ),
        Project::new(
            "website",
            vec![Conversation::new(
                "Landing page copy",
                messages(&[
                    (
                        Role::User,
                        "Draft a short hero section for the MultiCoder landing page.",
                    ),
                    (
                        Role::Assistant,
                        "Run every coding agent you use, side by side, in one fast native window.\n\n\
                         Keep each project's conversations together and switch between them without losing your place.",
                    ),
                ]),
                cx,
            )],
        ),
        Project::new("api-server", vec![Conversation::untitled(cx)]),
        Project::new("cli-tools", vec![Conversation::untitled(cx)]),
    ]
}

pub struct Workspace {
    projects: Vec<Project>,
    selected: Option<Selection>,
    untitled_count: usize,
}

impl Workspace {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let workspace = Self {
            projects: mock_projects(cx),
            selected: Some(Selection {
                project: 0,
                conversation: 0,
            }),
            untitled_count: 0,
        };
        if let Some(conversation) = workspace.selected_conversation() {
            conversation.scroll_handle.scroll_to_bottom();
        }
        workspace
    }

    fn conversation(&self, selection: Selection) -> Option<&Conversation> {
        self.projects
            .get(selection.project)?
            .conversations
            .get(selection.conversation)
    }

    fn selected_conversation(&self) -> Option<&Conversation> {
        self.selected
            .and_then(|selection| self.conversation(selection))
    }

    /// Shows the conversation and moves typing focus to its prompt.
    fn select(&mut self, selection: Selection, window: &mut Window, cx: &mut Context<Self>) {
        let Some(conversation) = self.conversation(selection) else {
            return;
        };
        if self.selected != Some(selection) {
            // Conversations open at their most recent message.
            conversation.scroll_handle.scroll_to_bottom();
            self.selected = Some(selection);
            cx.notify();
        }
        if let Some(focus) = self.prompt_focus_handle(cx) {
            window.focus(&focus, cx);
        }
    }

    /// The selected conversation's prompt.
    pub fn prompt_focus_handle(&self, cx: &App) -> Option<FocusHandle> {
        self.selected_conversation()
            .map(|conversation| conversation.prompt.focus_handle(cx))
    }

    fn create_project(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.untitled_count += 1;
        let name = match self.untitled_count {
            1 => "Untitled project".to_string(),
            n => format!("Untitled project {n}"),
        };
        self.projects
            .insert(0, Project::new(name, vec![Conversation::untitled(cx)]));
        if let Some(selected) = &mut self.selected {
            selected.project += 1;
        }
        self.select(
            Selection {
                project: 0,
                conversation: 0,
            },
            window,
            cx,
        );
    }

    fn create_conversation(&mut self, project: usize, window: &mut Window, cx: &mut Context<Self>) {
        if project >= self.projects.len() {
            return;
        }
        let conversation = Conversation::untitled(cx);
        let Some(target) = self.projects.get_mut(project) else {
            return;
        };
        target.conversations.insert(0, conversation);
        target.expanded = true;
        if let Some(selected) = &mut self.selected
            && selected.project == project
        {
            selected.conversation += 1;
        }
        self.select(
            Selection {
                project,
                conversation: 0,
            },
            window,
            cx,
        );
    }

    fn toggle_project(&mut self, project: usize, cx: &mut Context<Self>) {
        if let Some(project) = self.projects.get_mut(project) {
            project.expanded = !project.expanded;
            cx.notify();
        }
    }

    fn render_project(&self, ix: usize, project: &Project, cx: &mut Context<Self>) -> AnyElement {
        let group = SharedString::from(format!("project-header-{ix}"));
        let holds_selection = self.selected.is_some_and(|selected| selected.project == ix);

        let header = div()
            .group(group.clone())
            .flex()
            .items_center()
            .rounded_md()
            .hover(|style| style.bg(rgb(0x1e1e2e)))
            .child(
                div()
                    .id("toggle")
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .items_center()
                    .gap_1p5()
                    .pl_2()
                    .py_1p5()
                    .text_sm()
                    .cursor_pointer()
                    .text_color(if holds_selection && !project.expanded {
                        rgb(0xcdd6f4)
                    } else {
                        rgb(0xa6adc8)
                    })
                    .child(
                        div()
                            .flex_none()
                            .w(px(12.))
                            .text_xs()
                            .text_color(rgb(0x6c7086))
                            .child(if project.expanded { "▾" } else { "▸" }),
                    )
                    .child(div().truncate().child(project.name.clone()))
                    .on_click(cx.listener(move |this, _, _, cx| this.toggle_project(ix, cx))),
            )
            .child(
                div()
                    .id("new-conversation")
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(22.))
                    .mr_1()
                    .rounded_sm()
                    .text_color(rgb(0x6c7086))
                    .cursor_pointer()
                    .opacity(0.)
                    .group_hover(group, |style| style.opacity(1.))
                    .hover(|style| style.bg(rgb(0x313244)).text_color(rgb(0xcdd6f4)))
                    .child("+")
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.create_conversation(ix, window, cx)
                    })),
            );

        let conversations = project.expanded.then(|| {
            div().flex().flex_col().gap_0p5().children(
                project
                    .conversations
                    .iter()
                    .enumerate()
                    .map(|(cix, conversation)| {
                        let selection = Selection {
                            project: ix,
                            conversation: cix,
                        };
                        let selected = self.selected == Some(selection);
                        div()
                            .id(("conversation", cix))
                            .pl(px(28.))
                            .pr_3()
                            .py_1()
                            .rounded_md()
                            .text_sm()
                            .truncate()
                            .cursor_pointer()
                            .when(selected, |this| {
                                this.bg(rgb(0x313244)).text_color(rgb(0xcdd6f4))
                            })
                            .when(!selected, |this| {
                                this.text_color(rgb(0x9399b2))
                                    .hover(|style| style.bg(rgb(0x1e1e2e)))
                            })
                            .child(conversation.title.clone())
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.select(selection, window, cx)
                            }))
                    }),
            )
        });

        div()
            .id(("project", ix))
            .flex()
            .flex_col()
            .gap_0p5()
            .child(header)
            .children(conversations)
            .into_any_element()
    }

    fn render_sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let new_project_button = div()
            .id("new-project")
            .flex()
            .items_center()
            .justify_center()
            .gap_2()
            .px_3()
            .py_2()
            .rounded_md()
            .bg(rgb(0x89b4fa))
            .text_color(rgb(0x1e1e2e))
            .text_sm()
            .font_weight(gpui::FontWeight::SEMIBOLD)
            .cursor_pointer()
            .hover(|style| style.bg(rgb(0xb4befe)))
            .child("+ New project")
            .on_click(cx.listener(|this, _, window, cx| this.create_project(window, cx)));

        let project_list = div()
            .id("project-list")
            .flex()
            .flex_col()
            .gap_2()
            .flex_1()
            .overflow_y_scroll()
            .children(
                self.projects
                    .iter()
                    .enumerate()
                    .map(|(ix, project)| self.render_project(ix, project, cx)),
            );

        div()
            .flex()
            .flex_col()
            .flex_none()
            .w(px(260.))
            .h_full()
            .gap_3()
            .p_3()
            .bg(rgb(0x181825))
            .border_r_1()
            .border_color(rgb(0x313244))
            .child(new_project_button)
            .child(
                div()
                    .px_3()
                    .text_xs()
                    .text_color(rgb(0x6c7086))
                    .child("PROJECTS"),
            )
            .child(project_list)
    }

    fn render_message(message: &Message) -> AnyElement {
        match message.role {
            Role::User => div()
                .flex()
                .justify_end()
                .child(
                    div()
                        .max_w(px(CONTENT_MAX_WIDTH * 0.8))
                        .px_4()
                        .py_2p5()
                        .rounded_lg()
                        .bg(rgb(0x313244))
                        .child(message.text.clone()),
                )
                .into_any_element(),
            Role::Assistant => div()
                .flex()
                .flex_col()
                .gap_3()
                .text_color(rgb(0xbac2de))
                .children(
                    message
                        .text
                        .split("\n\n")
                        .map(|paragraph| div().child(SharedString::from(paragraph.to_string()))),
                )
                .into_any_element(),
        }
    }

    fn render_conversation(conversation: &Conversation) -> impl IntoElement {
        div()
            .relative()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .child(
                div()
                    .id("conversation")
                    .track_scroll(&conversation.scroll_handle)
                    .overflow_y_scroll()
                    .flex_1()
                    .min_h_0()
                    .px_8()
                    .pt_8()
                    .pb_4()
                    .child(
                        div()
                            .mx_auto()
                            .w_full()
                            .max_w(px(CONTENT_MAX_WIDTH))
                            .flex()
                            .flex_col()
                            .gap_6()
                            .text_size(px(15.))
                            .line_height(px(22.))
                            .children(conversation.messages.iter().map(Self::render_message)),
                    ),
            )
            .child(
                div()
                    .absolute()
                    .top_0()
                    .right_0()
                    .h_full()
                    .w(px(SCROLLBAR_WIDTH))
                    .child(Scrollbar::vertical(
                        &conversation.scroll_handle,
                        &conversation.scrollbar,
                    )),
            )
    }
}

impl Render for Workspace {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let history = self
            .selected_conversation()
            .filter(|conversation| !conversation.messages.is_empty());
        let prompt = self
            .selected_conversation()
            .map(|conversation| conversation.prompt.clone());
        let main = match history {
            // With history: the conversation scrolls, the prompt stays pinned below.
            Some(conversation) => div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w_0()
                .h_full()
                .child(Self::render_conversation(conversation))
                .child(
                    div().flex_none().px_8().pb_8().pt_2().child(
                        div()
                            .mx_auto()
                            .w_full()
                            .max_w(px(CONTENT_MAX_WIDTH))
                            .children(prompt),
                    ),
                ),
            // New conversation: just the prompt, centered.
            None => div()
                .flex()
                .flex_1()
                .min_w_0()
                .h_full()
                .items_center()
                .justify_center()
                .p_8()
                .child(div().w_full().max_w(px(CONTENT_MAX_WIDTH)).children(prompt)),
        };

        div()
            .flex()
            .size_full()
            .bg(rgb(0x1e1e2e))
            .text_color(rgb(0xcdd6f4))
            .child(self.render_sidebar(cx))
            .child(main)
    }
}
