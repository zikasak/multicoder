mod antigravity;
mod claude;
mod git;
mod markdown;
mod mentions;
mod permissions;
mod pi;
mod questions;
mod scrollbar;
mod selectable;
mod settings;
mod shell_env;
mod store;
mod text_area;
mod updater;
mod workspace;
mod worktree;

use gpui::{
    App, Bounds, KeyBinding, KeystrokeEvent, TitlebarOptions, WindowBounds, WindowOptions, actions,
    prelude::*, px, size,
};
use gpui_platform::application;

use workspace::Workspace;

actions!(multicoder, [Quit, OpenSettings]);

fn main() {
    // Before anything spawns a thread: a GUI-launched app has launchd's
    // bare `PATH`, on which neither `claude` nor `pi` (nor `node`) is found.
    shell_env::import_login_path();

    application().run(|cx: &mut App| {
        // A previous update may have parked the installation it replaced at
        // a `.old` backup path next to this one; now that the new version
        // is running, that backup is garbage.
        updater::cleanup_after_update();

        text_area::bind_keys(cx);
        // Enter in the question card answers the pending question, the way
        // the model modal's Enter confirms the picker.
        cx.bind_keys([KeyBinding::new(
            "enter",
            workspace::SubmitQuestion,
            Some(workspace::QUESTION_KEY_CONTEXT),
        )]);
        cx.bind_keys([
            KeyBinding::new("cmd-q", Quit, None),
            KeyBinding::new("cmd-,", OpenSettings, None),
        ]);
        cx.on_action(|_: &Quit, cx| cx.quit());
        cx.on_window_closed(|cx, _| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();

        let bounds = Bounds::centered(None, size(px(1100.), px(720.)), cx);
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(TitlebarOptions {
                    title: Some("MultiCoder".into()),
                    ..Default::default()
                }),
                ..Default::default()
            },
            |window, cx| {
                let workspace = cx.new(|cx| Workspace::new(window, cx));
                if let Some(prompt) = workspace.read(cx).prompt_focus_handle(cx) {
                    window.focus(&prompt, cx);
                }
                // cmd-c copies the conversation's text selection. The
                // interceptor runs before the key bindings, so a selection
                // in the prompt still wins over the conversation's.
                let copy_entity = workspace.clone();
                cx.intercept_keystrokes(move |event: &KeystrokeEvent, _, cx| {
                    copy_entity.update(cx, |workspace, cx| {
                        workspace.handle_copy_keystroke(event, cx)
                    });
                })
                .detach();
                // cmd-, opens the settings window, the way a macOS app's
                // menu would.
                let entity = workspace.clone();
                cx.on_action(move |_: &OpenSettings, cx| {
                    entity.update(cx, |workspace, cx| workspace.open_settings(cx));
                });
                workspace
            },
        )
        .detach_and_log_err(cx);
        cx.activate(true);
    });
}
