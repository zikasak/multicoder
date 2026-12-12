//! The root view: a project sidebar on the left and, in the center, the
//! selected project's conversation with a prompt pinned below it.

use gpui::{
    AnyElement, Context, Entity, FocusHandle, Focusable, ScrollHandle, SharedString, Window, div,
    prelude::*, px, rgb,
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

struct Project {
    name: SharedString,
    messages: Vec<Message>,
    scroll_handle: ScrollHandle,
    scrollbar: ScrollbarState,
}

impl Project {
    fn new(name: impl Into<SharedString>, messages: Vec<Message>) -> Self {
        Self {
            name: name.into(),
            messages,
            scroll_handle: ScrollHandle::new(),
            scrollbar: ScrollbarState::default(),
        }
    }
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
    turns
        .into_iter()
        .map(|(role, text)| Message {
            role,
            text: text.into(),
        })
        .collect()
}

pub struct Workspace {
    projects: Vec<Project>,
    selected_project: Option<usize>,
    prompt: Entity<TextArea>,
    untitled_count: usize,
}

impl Workspace {
    pub fn new(cx: &mut Context<Self>) -> Self {
        // Mock data until projects are persisted.
        let projects = vec![
            Project::new("multicoder", mock_conversation()),
            Project::new("website", Vec::new()),
            Project::new("api-server", Vec::new()),
            Project::new("cli-tools", Vec::new()),
        ];
        let mut workspace = Self {
            projects,
            selected_project: None,
            prompt: cx.new(|cx| TextArea::new("Describe what you want to build…", cx)),
            untitled_count: 0,
        };
        workspace.select_project(0, cx);
        workspace
    }

    /// The selected project, if it has any conversation history.
    fn selected_conversation(&self) -> Option<&Project> {
        self.selected_project
            .and_then(|ix| self.projects.get(ix))
            .filter(|project| !project.messages.is_empty())
    }

    fn select_project(&mut self, ix: usize, cx: &mut Context<Self>) {
        if self.selected_project == Some(ix) {
            return;
        }
        self.selected_project = Some(ix);
        // Conversations open at their most recent message.
        self.projects[ix].scroll_handle.scroll_to_bottom();

        // Keep the prompt from crowding out the conversation above it.
        let fraction = if self.selected_conversation().is_some() {
            PROMPT_MAX_HEIGHT_WITH_CONVERSATION
        } else {
            PROMPT_MAX_HEIGHT_ALONE
        };
        self.prompt.update(cx, |prompt, cx| {
            prompt.set_max_height_fraction(fraction, cx)
        });
        cx.notify();
    }

    pub fn prompt_focus_handle(&self, cx: &gpui::App) -> FocusHandle {
        self.prompt.focus_handle(cx)
    }

    fn create_project(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.untitled_count += 1;
        let name = match self.untitled_count {
            1 => "Untitled project".to_string(),
            n => format!("Untitled project {n}"),
        };
        self.projects.insert(0, Project::new(name, Vec::new()));
        self.selected_project = None;
        self.select_project(0, cx);
        window.focus(&self.prompt_focus_handle(cx), cx);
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
            .gap_0p5()
            .flex_1()
            .overflow_y_scroll()
            .children(self.projects.iter().enumerate().map(|(ix, project)| {
                let selected = self.selected_project == Some(ix);
                div()
                    .id(("project", ix))
                    .px_3()
                    .py_1p5()
                    .rounded_md()
                    .text_sm()
                    .cursor_pointer()
                    .when(selected, |this| {
                        this.bg(rgb(0x313244)).text_color(rgb(0xcdd6f4))
                    })
                    .when(!selected, |this| {
                        this.text_color(rgb(0xa6adc8))
                            .hover(|style| style.bg(rgb(0x1e1e2e)))
                    })
                    .child(project.name.clone())
                    .on_click(cx.listener(move |this, _, _, cx| this.select_project(ix, cx)))
            }));

        div()
            .flex()
            .flex_col()
            .flex_none()
            .w(px(240.))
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

    fn render_conversation(project: &Project) -> impl IntoElement {
        div()
            .relative()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .child(
                div()
                    .id("conversation")
                    .track_scroll(&project.scroll_handle)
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
                            .children(project.messages.iter().map(Self::render_message)),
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
                        &project.scroll_handle,
                        &project.scrollbar,
                    )),
            )
    }
}

impl Render for Workspace {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let main = match self.selected_conversation() {
            // With history: the conversation scrolls, the prompt stays pinned below.
            Some(project) => div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w_0()
                .h_full()
                .child(Self::render_conversation(project))
                .child(
                    div().flex_none().px_8().pb_8().pt_2().child(
                        div()
                            .mx_auto()
                            .w_full()
                            .max_w(px(CONTENT_MAX_WIDTH))
                            .child(self.prompt.clone()),
                    ),
                ),
            // Fresh project: just the prompt, centered.
            None => div()
                .flex()
                .flex_1()
                .min_w_0()
                .h_full()
                .items_center()
                .justify_center()
                .p_8()
                .child(
                    div()
                        .w_full()
                        .max_w(px(CONTENT_MAX_WIDTH))
                        .child(self.prompt.clone()),
                ),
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
