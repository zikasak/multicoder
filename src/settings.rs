//! The settings window: the defaults new conversations start with. Every
//! control here applies at once — the workspace remembers the change and
//! the next conversation created picks it up; a conversation that already
//! exists keeps the choices it was created with.

use claude_codes::ClaudeModel;
use gpui::{Context, Entity, Render, SharedString, Window, div, prelude::*, px, rgb};

use crate::permissions::Permissions;
use crate::store::StoredDefaults;
use crate::text_area::{SearchField, ThinkingEffort};
use crate::workspace::{
    AgentModel, AntigravityModelsState, PiModelsState, Workspace, agent_model_from_stored,
    stored_agent,
};

/// The prefix new worktree branches are named under — `<prefix>/<16 random
/// characters>` — when the setting is unset or blank.
pub(crate) const DEFAULT_BRANCH_PREFIX: &str = "multiCoder";

/// The settings new conversations start with, edited in the settings
/// window. A conversation copies them when it is created and keeps its own
/// choices from then on.
#[derive(Clone)]
pub(crate) struct Defaults {
    /// The agent and model a new conversation runs, thinking level included.
    pub agent: AgentModel,
    /// What a new conversation's agent may do without asking.
    pub permissions: Permissions,
    /// Whether a new conversation runs in a worktree instead of the
    /// project folder.
    pub worktree: bool,
    /// The prefix new worktree branches are named under.
    pub branch_prefix: String,
}

impl Default for Defaults {
    fn default() -> Self {
        Self {
            // Claude's floating `sonnet` alias, with no extended thinking.
            agent: AgentModel::Claude {
                model: ClaudeModel::Sonnet,
                thinking: ThinkingEffort::Off,
            },
            permissions: Permissions::default(),
            worktree: false,
            branch_prefix: DEFAULT_BRANCH_PREFIX.to_string(),
        }
    }
}

impl Defaults {
    /// The store's form of these defaults.
    pub(crate) fn to_stored(&self) -> StoredDefaults {
        StoredDefaults {
            agent: stored_agent(&self.agent),
            permissions: self.permissions,
            worktree: self.worktree,
            branch_prefix: self.branch_prefix.clone(),
        }
    }

    /// Stored defaults as the runtime's form.
    pub(crate) fn from_stored(stored: &StoredDefaults) -> Self {
        Self {
            agent: agent_model_from_stored(stored.agent.clone()),
            permissions: stored.permissions,
            worktree: stored.worktree,
            branch_prefix: stored.branch_prefix.clone(),
        }
    }
}

/// One row of the settings window's model list.
enum ModelRow {
    /// A section header naming Claude, Antigravity, or a pi provider.
    Header(SharedString),
    /// A model the default can run on, and the default clicking it sets.
    Model {
        name: SharedString,
        selected: bool,
        choice: AgentModel,
    },
    /// A catalog is loading or failed to load; `retry` re-runs the load.
    Notice {
        text: SharedString,
        retry: Option<Catalog>,
    },
}

/// Which catalog a notice's retry button refetches.
#[derive(Clone, Copy)]
enum Catalog {
    Pi,
    Antigravity,
}

/// The settings window's root view: the defaults new conversations start
/// with. It holds no state of its own — every control edits the workspace's
/// [`Defaults`] directly, which re-renders this view through its observer.
pub(crate) struct SettingsView {
    workspace: Entity<Workspace>,
    /// The branch prefix input; its edits write to the defaults as they
    /// are typed.
    prefix: Entity<SearchField>,
}

impl SettingsView {
    pub(crate) fn new(
        workspace: Entity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        // Re-render whenever the workspace's defaults or pi's catalog change.
        cx.observe(&workspace, |_, _, cx| cx.notify()).detach();
        // The model list's Antigravity and pi halves need their catalogs;
        // fetch them once, the way the conversation's picker does.
        workspace.update(cx, |workspace, cx| {
            workspace.ensure_agy_models_loaded(window, cx);
            workspace.ensure_pi_models_loaded(window, cx);
        });
        // The prefix input starts from the stored default, and every
        // keystroke applies at once, the way the rest of the window does.
        let prefix = cx.new(SearchField::new);
        let branch_prefix = workspace.read(cx).defaults.branch_prefix.clone();
        prefix.update(cx, |field, cx| field.set_value(branch_prefix, cx));
        cx.observe(&prefix, |this, _, cx| {
            let value = this.prefix.read(cx).value().to_string();
            this.workspace.update(cx, |workspace, cx| {
                // Only a real edit reaches the store; the field also
                // notifies on caret moves.
                if workspace.defaults.branch_prefix != value {
                    workspace
                        .change_defaults(|defaults| defaults.branch_prefix = value.clone(), cx);
                }
            });
        })
        .detach();
        Self { workspace, prefix }
    }

    /// The model list's rows: Claude's aliases first, then Antigravity's
    /// catalog, then pi's grouped by provider — or a notice while a catalog
    /// loads or after a failure.
    fn model_rows(
        defaults: &Defaults,
        agy_models: &AntigravityModelsState,
        pi_models: &PiModelsState,
    ) -> Vec<ModelRow> {
        let mut rows = vec![ModelRow::Header("Claude".into())];
        for model in Workspace::claude_model_choices() {
            let selected = matches!(
                &defaults.agent,
                AgentModel::Claude { model: current, .. } if current == &model
            );
            rows.push(ModelRow::Model {
                name: model.display_name().into(),
                selected,
                choice: AgentModel::Claude {
                    model,
                    thinking: defaults.agent.thinking(),
                },
            });
        }
        match agy_models {
            AntigravityModelsState::Loaded(models) => {
                rows.push(ModelRow::Header("Antigravity".into()));
                for model in models {
                    let selected = matches!(
                        &defaults.agent,
                        AgentModel::Antigravity { model: current, .. }
                            if current.as_str() == model.id.as_str()
                    );
                    let name = if model.name.trim().is_empty() {
                        SharedString::from(model.id.clone())
                    } else {
                        model.name.clone().into()
                    };
                    rows.push(ModelRow::Model {
                        name,
                        selected,
                        choice: AgentModel::Antigravity {
                            model: SharedString::from(model.id.clone()),
                            thinking: defaults.agent.thinking(),
                        },
                    });
                }
            }
            AntigravityModelsState::Failed(err) => rows.push(ModelRow::Notice {
                text: SharedString::from(format!("Couldn't load Antigravity's models: {err}")),
                retry: Some(Catalog::Antigravity),
            }),
            _ => rows.push(ModelRow::Notice {
                text: "Loading Antigravity's models…".into(),
                retry: None,
            }),
        }
        match pi_models {
            PiModelsState::Loaded(models) => {
                // One header per provider, in the order the catalog lists
                // them the first time.
                let mut providers: Vec<SharedString> = Vec::new();
                for model in models {
                    let provider = SharedString::from(model.provider.clone());
                    if !providers.contains(&provider) {
                        providers.push(provider.clone());
                        rows.push(ModelRow::Header(provider.clone()));
                    }
                    let selected = matches!(
                        &defaults.agent,
                        AgentModel::Pi {
                            provider: chosen_provider,
                            model: chosen_model,
                            ..
                        } if chosen_provider.as_str() == model.provider.as_str()
                            && chosen_model.as_str() == model.id.as_str()
                    );
                    let name = if model.name.trim().is_empty() {
                        SharedString::from(model.id.clone())
                    } else {
                        model.name.clone().into()
                    };
                    rows.push(ModelRow::Model {
                        name,
                        selected,
                        choice: AgentModel::Pi {
                            provider,
                            model: SharedString::from(model.id.clone()),
                            // A model that cannot reason has nothing to
                            // think about.
                            thinking: if model.reasoning {
                                defaults.agent.thinking()
                            } else {
                                ThinkingEffort::Off
                            },
                        },
                    });
                }
            }
            PiModelsState::Failed(err) => rows.push(ModelRow::Notice {
                text: SharedString::from(format!("Couldn't load pi's models: {err}")),
                retry: Some(Catalog::Pi),
            }),
            _ => rows.push(ModelRow::Notice {
                text: "Loading pi's models…".into(),
                retry: None,
            }),
        }
        rows
    }

    /// The thinking levels the default model offers, with the one in use
    /// marked. A pi model that cannot reason offers only `Off`.
    fn thinking_choices(
        defaults: &Defaults,
        pi_models: &PiModelsState,
    ) -> Vec<(ThinkingEffort, bool)> {
        let current = defaults.agent.thinking();
        let reasoning = match &defaults.agent {
            AgentModel::Claude { .. } => true,
            AgentModel::Antigravity { .. } => true,
            AgentModel::Pi {
                provider, model, ..
            } => match pi_models {
                PiModelsState::Loaded(models) => models
                    .iter()
                    .find(|candidate| {
                        candidate.provider.as_str() == provider.as_str()
                            && candidate.id.as_str() == model.as_str()
                    })
                    .is_none_or(|candidate| candidate.reasoning),
                _ => true,
            },
        };
        if !reasoning {
            return vec![(ThinkingEffort::Off, true)];
        }
        ThinkingEffort::ALL
            .into_iter()
            .map(|effort| (effort, effort == current))
            .collect()
    }
}

impl Render for SettingsView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Snapshot the state the controls render from, so the borrow of
        // the workspace ends before the click listeners borrow the context.
        let defaults = self.workspace.read(cx).defaults.clone();
        let agy_models = self.workspace.read(cx).agy_models().clone();
        let pi_models = self.workspace.read(cx).pi_models().clone();
        let model_rows = Self::model_rows(&defaults, &agy_models, &pi_models);
        let thinking = Self::thinking_choices(&defaults, &pi_models);

        let section =
            |text: &'static str| div().px_1().text_xs().text_color(rgb(0x6c7086)).child(text);

        div()
            .size_full()
            .flex()
            .flex_col()
            .gap_3()
            .p_6()
            .id("settings")
            .overflow_y_scroll()
            .child(
                div()
                    .text_sm()
                    .text_color(rgb(0x6c7086))
                    .child("New conversations start with these settings. A conversation keeps the choices it was created with."),
            )
            .child(section("ACCESS PERMISSION"))
            .child(
                div()
                    .flex()
                    .gap_1()
                    .p_0p5()
                    .rounded_lg()
                    .bg(rgb(0x181825))
                    .text_xs()
                    .children(
                        Permissions::ALL
                            .into_iter()
                            .enumerate()
                            .map(|(ix, permissions)| {
                                let active = defaults.permissions == permissions;
                                div()
                                    .id(("default-permissions", ix))
                                    .px_2()
                                    .py_0p5()
                                    .rounded_md()
                                    .cursor_pointer()
                                    .when(active, |this| {
                                        this.bg(rgb(0x313244))
                                            .text_color(match permissions {
                                                Permissions::FullAccess => rgb(0xf38ba8),
                                                _ => rgb(0xcdd6f4),
                                            })
                                    })
                                    .when(!active, |this| {
                                        this.text_color(rgb(0x9399b2))
                                            .hover(|style| style.text_color(rgb(0xcdd6f4)))
                                    })
                                    .child(permissions.label())
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.workspace.update(cx, |workspace, cx| {
                                            workspace.change_defaults(
                                                |defaults| defaults.permissions = permissions,
                                                cx,
                                            )
                                        });
                                    }))
                            }),
                    ),
            )
            .child(section("MODEL"))
            .child(
                div()
                    .id("default-models")
                    .flex()
                    .flex_col()
                    .gap_0p5()
                    .p_1()
                    .rounded_lg()
                    .bg(rgb(0x181825))
                    .border_1()
                    .border_color(rgb(0x313244))
                    .max_h(px(280.))
                    .overflow_y_scroll()
                    .children(
                        model_rows
                            .into_iter()
                            .enumerate()
                            .map(|(ix, row)| match row {
                                ModelRow::Header(name) => div()
                                    .px_2()
                                    .pt_2()
                                    .pb_0p5()
                                    .text_xs()
                                    .text_color(rgb(0x6c7086))
                                    .child(name)
                                    .into_any_element(),
                                ModelRow::Model {
                                    name,
                                    selected,
                                    choice,
                                } => div()
                                    .id(("default-model", ix))
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .px_2()
                                    .py_1p5()
                                    .rounded_md()
                                    .cursor_pointer()
                                    .when(selected, |this| this.bg(rgb(0x313244)))
                                    .text_color(if selected {
                                        rgb(0xcdd6f4)
                                    } else {
                                        rgb(0x9399b2)
                                    })
                                    .hover(|style| style.text_color(rgb(0xcdd6f4)))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .truncate()
                                            .text_sm()
                                            .child(name),
                                    )
                                    .when(selected, |this| {
                                        this.child(
                                            div()
                                                .flex_none()
                                                .text_color(rgb(0xa6e3a1))
                                                .child("✓"),
                                        )
                                    })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.workspace.update(cx, |workspace, cx| {
                                            workspace.change_defaults(
                                                |defaults| defaults.agent = choice.clone(),
                                                cx,
                                            )
                                        });
                                    }))
                                    .into_any_element(),
                                ModelRow::Notice { text, retry } => {
                                    let mut notice = div()
                                        .px_2()
                                        .py_1p5()
                                        .text_sm()
                                        .text_color(rgb(0x6c7086))
                                        .child(text);
                                    if let Some(catalog) = retry {
                                        notice = notice.child(
                                            div()
                                                .id(("default-model-retry", ix))
                                                .cursor_pointer()
                                                .text_color(rgb(0x89b4fa))
                                                .hover(|style| style.text_color(rgb(0xb4befe)))
                                                .child("Try again")
                                                .on_click(cx.listener(move |this, _, window, cx| {
                                                    this.workspace.update(cx, |workspace, cx| {
                                                        match catalog {
                                                            Catalog::Pi => {
                                                                workspace.ensure_pi_models_loaded(window, cx)
                                                            }
                                                            Catalog::Antigravity => {
                                                                workspace.ensure_agy_models_loaded(window, cx)
                                                            }
                                                        }
                                                    });
                                                })),
                                        );
                                    }
                                    notice.into_any_element()
                                }
                            }),
                    ),
            )
            .child(section("THINKING"))
            .child(
                div()
                    .flex()
                    .gap_1()
                    .p_0p5()
                    .rounded_lg()
                    .bg(rgb(0x181825))
                    .text_xs()
                    .children(
                        thinking.into_iter().enumerate().map(|(ix, (effort, selected))| {
                            div()
                                .id(("default-thinking", ix))
                                .px_2()
                                .py_0p5()
                                .rounded_md()
                                .cursor_pointer()
                                .when(selected, |this| {
                                    this.bg(rgb(0x313244)).text_color(rgb(0xcdd6f4))
                                })
                                .when(!selected, |this| {
                                    this.text_color(rgb(0x9399b2))
                                        .hover(|style| style.text_color(rgb(0xcdd6f4)))
                                })
                                .child(effort.label())
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.workspace.update(cx, |workspace, cx| {
                                        workspace.change_defaults(
                                            |defaults| {
                                                defaults.agent =
                                                    defaults.agent.with_thinking(effort)
                                            },
                                            cx,
                                        )
                                    });
                                }))
                        }),
                    ),
            )
            .child(section("WORK IN"))
            .child(
                div()
                    .flex()
                    .gap_1()
                    .p_0p5()
                    .rounded_lg()
                    .bg(rgb(0x181825))
                    .text_xs()
                    .children(
                        [(false, "Project folder"), (true, "New worktree")]
                            .into_iter()
                            .enumerate()
                            .map(|(ix, (worktree, label))| {
                                let active = defaults.worktree == worktree;
                                div()
                                    .id(("default-workdir", ix))
                                    .px_2()
                                    .py_0p5()
                                    .rounded_md()
                                    .cursor_pointer()
                                    .when(active, |this| {
                                        this.bg(rgb(0x313244)).text_color(rgb(0xcdd6f4))
                                    })
                                    .when(!active, |this| {
                                        this.text_color(rgb(0x9399b2))
                                            .hover(|style| style.text_color(rgb(0xcdd6f4)))
                                    })
                                    .child(label)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.workspace.update(cx, |workspace, cx| {
                                            workspace.change_defaults(
                                                |defaults| defaults.worktree = worktree,
                                                cx,
                                            )
                                        });
                                    }))
                            }),
                    ),
            )
            .child(section("BRANCH PREFIX"))
            .child(
                div()
                    .id("branch-prefix")
                    .flex()
                    .flex_col()
                    .p_1()
                    .rounded_lg()
                    .bg(rgb(0x181825))
                    .border_1()
                    .border_color(rgb(0x313244))
                    .child(self.prefix.clone())
                    .child(
                        div()
                            .px_2()
                            .pt_0p5()
                            .pb_1()
                            .text_xs()
                            .text_color(rgb(0x6c7086))
                            .child("New worktree branches are named <prefix>/<16 random characters>."),
                    ),
            )
    }
}
