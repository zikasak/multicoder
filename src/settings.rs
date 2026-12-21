//! The settings window: the defaults new conversations start with. Every
//! control here applies at once — the workspace remembers the change and
//! the next conversation created picks it up; a conversation that already
//! exists keeps the choices it was created with.

use claude_codes::ClaudeModel;
use gpui::{Context, Entity, Render, SharedString, Window, div, prelude::*, px, rgb};

use crate::permissions::Permissions;
use crate::store::StoredDefaults;
use crate::text_area::{RailState, SearchField, ThinkingEffort};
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

/// A provider entry in the settings window's model selector rail.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Provider {
    Claude,
    Antigravity,
    /// Placeholder while pi's catalog is loading or after a failed fetch.
    PiCatalog,
    /// A specific provider from pi's loaded catalog.
    Pi(SharedString),
}

struct ProviderRail {
    id: Provider,
    label: SharedString,
    state: RailState,
    has_selected: bool,
}

/// One model entry in the active provider's list.
struct ModelChoice {
    name: SharedString,
    detail: Option<SharedString>,
    selected: bool,
    choice: AgentModel,
}

/// The right-hand pane of the settings window's model selector.
enum ProviderContent {
    Models(Vec<ModelChoice>),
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
/// with. Every control edits the workspace's [`Defaults`] directly, which
/// re-renders this view through its observer.
pub(crate) struct SettingsView {
    workspace: Entity<Workspace>,
    /// The branch prefix input; its edits write to the defaults as they
    /// are typed.
    prefix: Entity<SearchField>,
    /// The provider rail the user picked; `None` tracks the current default's
    /// provider so a catalog that finishes loading lands on it automatically.
    selected_provider: Option<Provider>,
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
        Self {
            workspace,
            prefix,
            selected_provider: None,
        }
    }

    /// The provider rail: Claude first, then Antigravity, then pi's providers
    /// in the order the catalog first lists them (or a placeholder while a
    /// catalog loads or after a failure).
    fn provider_rails(
        defaults: &Defaults,
        agy_models: &AntigravityModelsState,
        pi_models: &PiModelsState,
    ) -> Vec<ProviderRail> {
        let mut rails = vec![
            ProviderRail {
                id: Provider::Claude,
                label: "Claude".into(),
                state: RailState::Ready,
                has_selected: matches!(defaults.agent, AgentModel::Claude { .. }),
            },
            ProviderRail {
                id: Provider::Antigravity,
                label: "Antigravity".into(),
                state: match agy_models {
                    AntigravityModelsState::Loaded(_) => RailState::Ready,
                    AntigravityModelsState::Failed(_) => RailState::Failed,
                    _ => RailState::Loading,
                },
                has_selected: matches!(defaults.agent, AgentModel::Antigravity { .. }),
            },
        ];
        match pi_models {
            PiModelsState::Loaded(models) => {
                let mut providers: Vec<SharedString> = Vec::new();
                for model in models {
                    let provider = SharedString::from(model.provider.clone());
                    if !providers.contains(&provider) {
                        providers.push(provider);
                    }
                }
                for provider in providers {
                    let has_selected = matches!(
                        &defaults.agent,
                        AgentModel::Pi {
                            provider: chosen, ..
                        } if chosen == &provider
                    );
                    rails.push(ProviderRail {
                        id: Provider::Pi(provider.clone()),
                        label: provider,
                        state: RailState::Ready,
                        has_selected,
                    });
                }
            }
            PiModelsState::Failed(_) => rails.push(ProviderRail {
                id: Provider::PiCatalog,
                label: "Pi".into(),
                state: RailState::Failed,
                has_selected: matches!(defaults.agent, AgentModel::Pi { .. }),
            }),
            _ => rails.push(ProviderRail {
                id: Provider::PiCatalog,
                label: "Pi".into(),
                state: RailState::Loading,
                has_selected: matches!(defaults.agent, AgentModel::Pi { .. }),
            }),
        }
        rails
    }

    fn default_provider(defaults: &Defaults, rails: &[ProviderRail]) -> Provider {
        match &defaults.agent {
            AgentModel::Claude { .. } => Provider::Claude,
            AgentModel::Antigravity { .. } => Provider::Antigravity,
            AgentModel::Pi { provider, .. } => {
                let target = Provider::Pi(provider.clone());
                if rails.iter().any(|rail| rail.id == target) {
                    target
                } else if rails.iter().any(|rail| rail.id == Provider::PiCatalog) {
                    Provider::PiCatalog
                } else {
                    Provider::Claude
                }
            }
        }
    }

    fn resolve_active_provider(
        selected: Option<&Provider>,
        defaults: &Defaults,
        rails: &[ProviderRail],
    ) -> Provider {
        if let Some(provider) = selected {
            if rails.iter().any(|rail| rail.id == *provider) {
                return provider.clone();
            }
            // If the user was viewing the Pi placeholder while it loaded, land
            // on the default's pi provider or the first loaded pi provider.
            if *provider == Provider::PiCatalog {
                let fallback = Self::default_provider(defaults, rails);
                if matches!(fallback, Provider::Pi(_)) {
                    return fallback;
                }
                if let Some(first_pi) = rails.iter().find(|rail| matches!(rail.id, Provider::Pi(_)))
                {
                    return first_pi.id.clone();
                }
            }
        }
        Self::default_provider(defaults, rails)
    }

    /// The models (or loading/error notice) shown for the active provider.
    fn provider_content(
        provider: &Provider,
        defaults: &Defaults,
        agy_models: &AntigravityModelsState,
        pi_models: &PiModelsState,
    ) -> ProviderContent {
        match provider {
            Provider::Claude => ProviderContent::Models(
                Workspace::claude_model_choices()
                    .into_iter()
                    .map(|model| {
                        let selected = matches!(
                            &defaults.agent,
                            AgentModel::Claude { model: current, .. } if current == &model
                        );
                        ModelChoice {
                            name: model.display_name().into(),
                            detail: None,
                            selected,
                            choice: AgentModel::Claude {
                                model,
                                thinking: defaults.agent.thinking(),
                            },
                        }
                    })
                    .collect(),
            ),
            Provider::Antigravity => match agy_models {
                AntigravityModelsState::Loaded(models) if models.is_empty() => {
                    ProviderContent::Notice {
                        text: "No Antigravity models available.".into(),
                        retry: None,
                    }
                }
                AntigravityModelsState::Loaded(models) => ProviderContent::Models(
                    models
                        .iter()
                        .map(|model| {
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
                            let detail = (model.name.trim() != model.id.as_str())
                                .then(|| SharedString::from(model.id.clone()));
                            ModelChoice {
                                name,
                                detail,
                                selected,
                                choice: AgentModel::Antigravity {
                                    model: SharedString::from(model.id.clone()),
                                    thinking: defaults.agent.thinking(),
                                },
                            }
                        })
                        .collect(),
                ),
                AntigravityModelsState::Failed(err) => ProviderContent::Notice {
                    text: SharedString::from(format!("Couldn't load Antigravity's models: {err}")),
                    retry: Some(Catalog::Antigravity),
                },
                _ => ProviderContent::Notice {
                    text: "Loading Antigravity's models…".into(),
                    retry: None,
                },
            },
            Provider::PiCatalog => match pi_models {
                PiModelsState::Failed(err) => ProviderContent::Notice {
                    text: SharedString::from(format!("Couldn't load pi's models: {err}")),
                    retry: Some(Catalog::Pi),
                },
                _ => ProviderContent::Notice {
                    text: "Loading pi's models…".into(),
                    retry: None,
                },
            },
            Provider::Pi(provider_name) => match pi_models {
                PiModelsState::Loaded(models) => {
                    let choices: Vec<ModelChoice> = models
                        .iter()
                        .filter(|model| model.provider.as_str() == provider_name.as_str())
                        .map(|model| {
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
                            let detail = (model.name.trim() != model.id.as_str())
                                .then(|| SharedString::from(model.id.clone()));
                            ModelChoice {
                                name,
                                detail,
                                selected,
                                choice: AgentModel::Pi {
                                    provider: provider_name.clone(),
                                    model: SharedString::from(model.id.clone()),
                                    // A model that cannot reason has nothing to
                                    // think about.
                                    thinking: if model.reasoning {
                                        defaults.agent.thinking()
                                    } else {
                                        ThinkingEffort::Off
                                    },
                                },
                            }
                        })
                        .collect();
                    if choices.is_empty() {
                        ProviderContent::Notice {
                            text: "No models available.".into(),
                            retry: None,
                        }
                    } else {
                        ProviderContent::Models(choices)
                    }
                }
                PiModelsState::Failed(err) => ProviderContent::Notice {
                    text: SharedString::from(format!("Couldn't load pi's models: {err}")),
                    retry: Some(Catalog::Pi),
                },
                _ => ProviderContent::Notice {
                    text: "Loading pi's models…".into(),
                    retry: None,
                },
            },
        }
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
        let rails = Self::provider_rails(&defaults, &agy_models, &pi_models);
        let active_provider =
            Self::resolve_active_provider(self.selected_provider.as_ref(), &defaults, &rails);
        let content = Self::provider_content(&active_provider, &defaults, &agy_models, &pi_models);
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
                    .flex()
                    .flex_row()
                    .h(px(280.))
                    .rounded_lg()
                    .bg(rgb(0x181825))
                    .border_1()
                    .border_color(rgb(0x313244))
                    .overflow_hidden()
                    .child(
                        div()
                            .id("default-model-rails")
                            .flex_none()
                            .w(px(150.))
                            .h_full()
                            .overflow_y_scroll()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .p_2()
                            .border_r_1()
                            .border_color(rgb(0x313244))
                            .children(rails.into_iter().enumerate().map(|(ix, rail)| {
                                let active = rail.id == active_provider;
                                let rail_id = rail.id.clone();
                                let muted = rail.state == RailState::Loading;
                                div()
                                    .id(("default-model-rail", ix))
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .px_2()
                                    .py_1p5()
                                    .rounded_md()
                                    .cursor_pointer()
                                    .when(active, |this| {
                                        this.bg(rgb(0x313244)).text_color(rgb(0xcdd6f4))
                                    })
                                    .when(!active, |this| {
                                        this.text_color(if muted {
                                            rgb(0x6c7086)
                                        } else {
                                            rgb(0x9399b2)
                                        })
                                        .hover(|style| {
                                            style.bg(rgb(0x1e1e2e)).text_color(rgb(0xcdd6f4))
                                        })
                                    })
                                    .child(
                                        div()
                                            .flex_none()
                                            .size(px(22.))
                                            .rounded_sm()
                                            .bg(rgb(0x313244))
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .text_xs()
                                            .text_color(rgb(0xa6adc8))
                                            .child(
                                                rail.label
                                                    .chars()
                                                    .next()
                                                    .unwrap_or('?')
                                                    .to_ascii_uppercase()
                                                    .to_string(),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .truncate()
                                            .text_sm()
                                            .child(rail.label),
                                    )
                                    .when(rail.has_selected, |this| {
                                        this.child(
                                            div()
                                                .flex_none()
                                                .size(px(6.))
                                                .rounded_full()
                                                .bg(rgb(0xa6e3a1)),
                                        )
                                    })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.selected_provider = Some(rail_id.clone());
                                        cx.notify();
                                    }))
                            })),
                    )
                    .child(
                        div()
                            .id("default-models")
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .overflow_y_scroll()
                            .flex()
                            .flex_col()
                            .gap_0p5()
                            .p_2()
                            .child(match content {
                                ProviderContent::Models(choices) => div()
                                    .flex()
                                    .flex_col()
                                    .gap_0p5()
                                    .children(choices.into_iter().enumerate().map(|(ix, item)| {
                                        let active_provider = active_provider.clone();
                                        div()
                                            .id(("default-model", ix))
                                            .flex()
                                            .items_center()
                                            .gap_2()
                                            .px_2()
                                            .py_1p5()
                                            .rounded_md()
                                            .cursor_pointer()
                                            .when(item.selected, |this| this.bg(rgb(0x313244)))
                                            .text_color(if item.selected {
                                                rgb(0xcdd6f4)
                                            } else {
                                                rgb(0x9399b2)
                                            })
                                            .hover(|style| style.text_color(rgb(0xcdd6f4)))
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .flex()
                                                    .flex_col()
                                                    .child(
                                                        div()
                                                            .truncate()
                                                            .text_sm()
                                                            .child(item.name),
                                                    )
                                                    .when_some(item.detail, |this, detail| {
                                                        this.child(
                                                            div()
                                                                .truncate()
                                                                .text_xs()
                                                                .text_color(rgb(0x6c7086))
                                                                .child(detail),
                                                        )
                                                    }),
                                            )
                                            .when(item.selected, |this| {
                                                this.child(
                                                    div()
                                                        .flex_none()
                                                        .text_color(rgb(0xa6e3a1))
                                                        .child("✓"),
                                                )
                                            })
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.selected_provider =
                                                    Some(active_provider.clone());
                                                this.workspace.update(cx, |workspace, cx| {
                                                    workspace.change_defaults(
                                                        |defaults| {
                                                            defaults.agent = item.choice.clone()
                                                        },
                                                        cx,
                                                    )
                                                });
                                            }))
                                    }))
                                    .into_any_element(),
                                ProviderContent::Notice { text, retry } => {
                                    let mut notice = div()
                                        .flex()
                                        .flex_col()
                                        .gap_1()
                                        .px_2()
                                        .py_1p5()
                                        .text_sm()
                                        .text_color(rgb(0x6c7086))
                                        .child(text);
                                    if let Some(catalog) = retry {
                                        notice = notice.child(
                                            div()
                                                .id("default-model-retry")
                                                .cursor_pointer()
                                                .text_color(rgb(0x89b4fa))
                                                .hover(|style| style.text_color(rgb(0xb4befe)))
                                                .child("Try again")
                                                .on_click(cx.listener(move |this, _, window, cx| {
                                                    this.workspace.update(cx, |workspace, cx| {
                                                        match catalog {
                                                            Catalog::Pi => {
                                                                workspace.ensure_pi_models_loaded(
                                                                    window, cx,
                                                                )
                                                            }
                                                            Catalog::Antigravity => {
                                                                workspace.ensure_agy_models_loaded(
                                                                    window, cx,
                                                                )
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pi::PiModel;

    fn pi_model(provider: &str, id: &str, name: &str, reasoning: bool) -> PiModel {
        PiModel {
            provider: provider.into(),
            id: id.into(),
            name: name.into(),
            reasoning,
        }
    }

    #[test]
    fn pi_models_from_interleaved_providers_group_under_one_rail_each() {
        let defaults = Defaults::default();
        let agy = AntigravityModelsState::Loaded(vec![]);
        let pi = PiModelsState::Loaded(vec![
            pi_model("openai", "gpt-5", "GPT-5", true),
            pi_model("omlx", "qwen", "Qwen", false),
            pi_model("openai", "gpt-4o", "GPT-4o", false),
        ]);

        let rails = SettingsView::provider_rails(&defaults, &agy, &pi);
        let ids: Vec<Provider> = rails.iter().map(|rail| rail.id.clone()).collect();
        assert_eq!(
            ids,
            vec![
                Provider::Claude,
                Provider::Antigravity,
                Provider::Pi("openai".into()),
                Provider::Pi("omlx".into()),
            ]
        );

        let ProviderContent::Models(openai_models) =
            SettingsView::provider_content(&Provider::Pi("openai".into()), &defaults, &agy, &pi)
        else {
            panic!("expected openai models");
        };
        let names: Vec<&str> = openai_models.iter().map(|m| m.name.as_ref()).collect();
        assert_eq!(names, vec!["GPT-5", "GPT-4o"]);
    }

    #[test]
    fn active_provider_tracks_pi_default_across_catalog_load() {
        let defaults = Defaults {
            agent: AgentModel::Pi {
                provider: "omlx".into(),
                model: "qwen".into(),
                thinking: ThinkingEffort::Off,
            },
            ..Defaults::default()
        };
        let agy = AntigravityModelsState::Loading;

        // While pi's catalog is loading, the default lands on the Pi placeholder.
        let loading = PiModelsState::Loading;
        let loading_rails = SettingsView::provider_rails(&defaults, &agy, &loading);
        assert_eq!(
            SettingsView::resolve_active_provider(None, &defaults, &loading_rails),
            Provider::PiCatalog
        );

        // Once loaded, it resolves to the default's specific provider — both
        // when following the default and when the user clicked the placeholder.
        let loaded = PiModelsState::Loaded(vec![
            pi_model("openai", "gpt-5", "GPT-5", true),
            pi_model("omlx", "qwen", "Qwen", false),
        ]);
        let loaded_rails = SettingsView::provider_rails(&defaults, &agy, &loaded);
        assert_eq!(
            SettingsView::resolve_active_provider(None, &defaults, &loaded_rails),
            Provider::Pi("omlx".into())
        );
        assert_eq!(
            SettingsView::resolve_active_provider(
                Some(&Provider::PiCatalog),
                &defaults,
                &loaded_rails
            ),
            Provider::Pi("omlx".into())
        );

        // Clicking the Pi placeholder when the default is Claude transitions to
        // the first loaded pi provider once the catalog arrives.
        let claude_defaults = Defaults::default();
        let claude_rails = SettingsView::provider_rails(&claude_defaults, &agy, &loaded);
        assert_eq!(
            SettingsView::resolve_active_provider(
                Some(&Provider::PiCatalog),
                &claude_defaults,
                &claude_rails
            ),
            Provider::Pi("openai".into())
        );
    }
}
