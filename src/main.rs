use gpui::{
    App, Bounds, Context, SharedString, Window, WindowBounds, WindowOptions, div, prelude::*, px,
    rgb, size,
};
use gpui_platform::application;

/// Root view of the app: a simple click counter.
struct Counter {
    title: SharedString,
    count: i32,
}

impl Counter {
    fn button(
        id: &'static str,
        label: &'static str,
        cx: &mut Context<Self>,
        on_click: impl Fn(&mut Self) + 'static,
    ) -> impl IntoElement {
        div()
            .id(id)
            .px_4()
            .py_2()
            .rounded_md()
            .bg(rgb(0x89b4fa))
            .text_color(rgb(0x1e1e2e))
            .cursor_pointer()
            .hover(|style| style.bg(rgb(0xb4befe)))
            .child(label)
            .on_click(cx.listener(move |this, _, _, cx| {
                on_click(this);
                cx.notify();
            }))
    }
}

impl Render for Counter {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .flex()
            .flex_col()
            .size_full()
            .gap_4()
            .justify_center()
            .items_center()
            .bg(rgb(0x1e1e2e))
            .text_color(rgb(0xcdd6f4))
            .child(div().text_2xl().child(self.title.clone()))
            .child(div().text_xl().child(format!("Count: {}", self.count)))
            .child(
                div()
                    .flex()
                    .gap_2()
                    .child(Self::button("dec", "−", cx, |this| this.count -= 1))
                    .child(Self::button("reset", "Reset", cx, |this| this.count = 0))
                    .child(Self::button("inc", "+", cx, |this| this.count += 1)),
            )
    }
}

fn main() {
    application().run(|cx: &mut App| {
        let bounds = Bounds::centered(None, size(px(480.), px(320.)), cx);
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                ..Default::default()
            },
            |_, cx| {
                cx.new(|_| Counter {
                    title: "MultiCoder".into(),
                    count: 0,
                })
            },
        )
        .detach_and_log_err(cx);
        cx.activate(true);
    });
}
