//! The root view: a project sidebar on the left and a prompt area in the center.

use gpui::{
    Context, Entity, FocusHandle, Focusable, SharedString, Window, div, prelude::*, px, rgb,
};

use crate::text_area::TextArea;

struct Project {
    name: SharedString,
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
        let projects = ["multicoder", "website", "api-server", "cli-tools"]
            .into_iter()
            .map(|name| Project { name: name.into() })
            .collect();

        Self {
            projects,
            selected_project: Some(0),
            prompt: cx.new(|cx| TextArea::new("Describe what you want to build…", cx)),
            untitled_count: 0,
        }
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
        self.projects.insert(0, Project { name: name.into() });
        self.selected_project = Some(0);
        window.focus(&self.prompt_focus_handle(cx), cx);
        cx.notify();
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
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.selected_project = Some(ix);
                        cx.notify();
                    }))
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
}

impl Render for Workspace {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .flex()
            .size_full()
            .bg(rgb(0x1e1e2e))
            .text_color(rgb(0xcdd6f4))
            .child(self.render_sidebar(cx))
            .child(
                div()
                    .flex()
                    .flex_1()
                    .h_full()
                    .items_center()
                    .justify_center()
                    .p_8()
                    .child(div().w_full().max_w(px(720.)).child(self.prompt.clone())),
            )
    }
}
