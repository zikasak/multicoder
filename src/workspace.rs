//! The root view: a sidebar listing projects and their conversations on the
//! left and, in the center, the selected conversation with a prompt pinned
//! below it.

use std::path::{Path, PathBuf};

use claude_codes::ClaudeModel;
use gpui::{
    AnyElement, App, Context, Entity, FocusHandle, Focusable, PathPromptOptions, ScrollHandle,
    SharedString, Window, div, prelude::*, px, rgb,
};
use tokio::sync::mpsc;

use crate::claude::{ClaudeEvent, ClaudeSession};
use crate::pi::{self, PiEvent, PiModel, PiSession};
use crate::scrollbar::{Scrollbar, ScrollbarState};
use crate::text_area::{Submitted, TextArea};

const CONTENT_MAX_WIDTH: f32 = 720.;
const SCROLLBAR_WIDTH: f32 = 12.;
/// Prompt height cap (fraction of the window) when it stands alone...
const PROMPT_MAX_HEIGHT_ALONE: f32 = 0.7;
/// ...and when it shares the column with a conversation.
const PROMPT_MAX_HEIGHT_WITH_CONVERSATION: f32 = 0.4;
/// Sidebar titles taken from the first message are cut to this many characters.
const TITLE_MAX_CHARS: usize = 60;
const WORKTREE_GLYPH: &str = "⑂";

#[derive(Clone, Copy, PartialEq)]
enum Role {
    User,
    Assistant,
}

struct Message {
    role: Role,
    text: SharedString,
}

/// Which coding agent drives a conversation.
#[derive(Clone, Copy, PartialEq)]
enum AgentKind {
    /// Claude Code, through `claude-codes`.
    Claude,
    /// The pi coding agent, through `pi-codes`.
    Pi,
}

impl AgentKind {
    fn label(self) -> &'static str {
        match self {
            Self::Claude => "Claude",
            Self::Pi => "Pi",
        }
    }
}

/// The model a conversation runs when its agent starts.
#[derive(Clone, PartialEq)]
enum AgentModel {
    /// A Claude Code model, chosen from the CLI's model list.
    Claude(ClaudeModel),
    /// A pi model, named by its provider and model id.
    Pi {
        provider: SharedString,
        model: SharedString,
    },
}

impl AgentModel {
    /// The model a freshly created conversation of `kind` runs on.
    fn default_for(kind: AgentKind) -> Self {
        match kind {
            AgentKind::Claude => Self::Claude(ClaudeModel::Sonnet),
            AgentKind::Pi => Self::Pi {
                provider: pi::PI_PROVIDER.into(),
                model: pi::PI_MODEL.into(),
            },
        }
    }

    /// A short label naming the model, for the header badge.
    fn label(&self) -> SharedString {
        match self {
            Self::Claude(model) => model.display_name().into(),
            Self::Pi { model, .. } => model.clone(),
        }
    }
}

/// The state of pi's model catalog while the model picker fills.
enum PiModelsState {
    NotLoaded,
    Loading,
    Loaded(Vec<PiModel>),
    Failed(String),
}

/// A conversation's running agent session, whichever backend drives it.
/// Cheap to clone: the payload is a channel sender.
#[derive(Clone)]
enum Backend {
    Claude(ClaudeSession),
    Pi(PiSession),
}

impl Backend {
    /// Matches streamed events back to the conversation that owns them.
    /// Claude and pi sessions number independently, so events are matched
    /// on kind as well as id.
    fn id(&self) -> usize {
        match self {
            Self::Claude(session) => session.id,
            Self::Pi(session) => session.id,
        }
    }

    /// Which agent backend this session runs.
    fn kind(&self) -> AgentKind {
        match self {
            Self::Claude(_) => AgentKind::Claude,
            Self::Pi(_) => AgentKind::Pi,
        }
    }

    /// Queues the next prompt for the backend.
    fn send(&self, text: &str) {
        match self {
            Self::Claude(session) => session.send(text),
            Self::Pi(session) => session.send(text),
        }
    }
}

/// A conversation's agent event stream, from whichever backend drives it.
enum AgentStream {
    Claude(mpsc::UnboundedReceiver<ClaudeEvent>),
    Pi(mpsc::UnboundedReceiver<PiEvent>),
}

impl AgentStream {
    /// The next event from the stream, tagged with its backend.
    async fn recv(&mut self) -> Option<AgentEvent> {
        match self {
            Self::Claude(events) => events.recv().await.map(AgentEvent::Claude),
            Self::Pi(events) => events.recv().await.map(AgentEvent::Pi),
        }
    }
}

/// An agent event from either backend, folded into the conversation.
enum AgentEvent {
    Claude(ClaudeEvent),
    Pi(PiEvent),
}

/// Where a conversation's agent works.
enum Workdir {
    /// Directly in the project folder.
    Project,
    /// In a git worktree of the project, on its own branch.
    Worktree { path: PathBuf, branch: SharedString },
}

struct Conversation {
    title: SharedString,
    workdir: Workdir,
    messages: Vec<Message>,
    /// Which coding agent the conversation runs when it starts.
    agent_kind: AgentKind,
    /// The model that agent runs when the conversation starts.
    model: AgentModel,
    /// The conversation's agent session, started with its first prompt.
    agent: Option<Backend>,
    /// Assistant text accumulating for the turn in progress.
    streaming: Option<String>,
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
            prompt.set_submittable(true, cx);
            prompt
        });
        Self {
            title: title.into(),
            workdir: Workdir::Project,
            messages,
            agent_kind: AgentKind::Claude,
            model: AgentModel::default_for(AgentKind::Claude),
            agent: None,
            streaming: None,
            scroll_handle: ScrollHandle::new(),
            scrollbar: ScrollbarState::default(),
            prompt,
        }
    }

    fn untitled(cx: &mut App) -> Self {
        Self::new("New conversation", Vec::new(), cx)
    }

    fn in_worktree(mut self, path: PathBuf, branch: impl Into<SharedString>) -> Self {
        self.workdir = Workdir::Worktree {
            path,
            branch: branch.into(),
        };
        self
    }

    /// The folder the conversation's agent works in.
    fn path<'a>(&'a self, project: &'a Project) -> &'a Path {
        match &self.workdir {
            Workdir::Project => &project.path,
            Workdir::Worktree { path, .. } => path,
        }
    }
}

struct Project {
    name: SharedString,
    path: PathBuf,
    /// Most recent first.
    conversations: Vec<Conversation>,
    expanded: bool,
}

impl Project {
    /// A project is named after its folder.
    fn new(path: PathBuf, conversations: Vec<Conversation>) -> Self {
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string());
        Self {
            name: name.into(),
            path,
            conversations,
            expanded: true,
        }
    }
}

/// A conversation title from its first message: the first line, shortened.
fn title_from(text: &str) -> SharedString {
    let line = text.lines().next().unwrap_or(text).trim();
    if line.chars().count() > TITLE_MAX_CHARS {
        let cut: String = line.chars().take(TITLE_MAX_CHARS - 1).collect();
        format!("{}…", cut.trim_end()).into()
    } else {
        line.to_string().into()
    }
}

fn home_dir() -> PathBuf {
    std::env::home_dir().unwrap_or_else(|| PathBuf::from("/"))
}

/// Where conversations that run in a worktree check out the project.
fn worktree_path(project: &Project, branch: &str) -> PathBuf {
    let leaf = branch.rsplit('/').next().unwrap_or(branch);
    home_dir()
        .join(".multicoder/worktrees")
        .join(project.name.as_ref())
        .join(leaf)
}

/// Abbreviates the home directory to `~` for display.
fn display_path(path: &Path) -> SharedString {
    match path.strip_prefix(home_dir()) {
        Ok(rest) if rest.as_os_str().is_empty() => "~".into(),
        Ok(rest) => format!("~/{}", rest.display()).into(),
        Err(_) => path.display().to_string().into(),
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
    let code = home_dir().join("code");
    let worktrees = home_dir().join(".multicoder/worktrees");
    vec![
        Project::new(
            code.join("multicoder"),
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
                )
                .in_worktree(
                    worktrees.join("multicoder/quit-on-close"),
                    "multicoder/quit-on-close",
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
            code.join("website"),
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
            )
            .in_worktree(
                worktrees.join("website/hero-copy"),
                "multicoder/hero-copy",
            )],
        ),
        Project::new(code.join("api-server"), vec![Conversation::untitled(cx)]),
        Project::new(
            home_dir().join("Developer/cli-tools"),
            vec![Conversation::untitled(cx)],
        ),
    ]
}

pub struct Workspace {
    projects: Vec<Project>,
    selected: Option<Selection>,
    /// Numbers the mock worktree branches.
    worktree_count: usize,
    /// pi's model catalog, filled lazily when a conversation picks pi.
    pi_models: PiModelsState,
}

impl Workspace {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let workspace = Self {
            projects: mock_projects(cx),
            selected: Some(Selection {
                project: 0,
                conversation: 0,
            }),
            worktree_count: 0,
            pi_models: PiModelsState::NotLoaded,
        };
        if let Some(conversation) = workspace.selected_conversation() {
            conversation.scroll_handle.scroll_to_bottom();
        }
        for project in &workspace.projects {
            for conversation in &project.conversations {
                Self::watch_prompt(&conversation.prompt, window, cx);
            }
        }
        workspace
    }

    fn watch_prompt(prompt: &Entity<TextArea>, window: &mut Window, cx: &mut Context<Self>) {
        cx.subscribe_in(prompt, window, Self::send).detach();
    }

    /// Sends the prompt's text as the next message of its conversation.
    fn send(
        &mut self,
        prompt: &Entity<TextArea>,
        _: &Submitted,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((project_ix, project)) = self
            .projects
            .iter_mut()
            .enumerate()
            .find(|(_, project)| project.conversations.iter().any(|c| &c.prompt == prompt))
        else {
            return;
        };
        let Some(ix) = project
            .conversations
            .iter()
            .position(|c| &c.prompt == prompt)
        else {
            return;
        };
        let text = prompt.update(cx, |prompt, cx| prompt.take_text(window, cx));
        let text = text.trim();
        if text.is_empty() {
            return;
        }

        let mut conversation = project.conversations.remove(ix);
        if conversation.messages.is_empty() {
            conversation.title = title_from(text);
            prompt.update(cx, |prompt, cx| {
                prompt.set_max_height_fraction(PROMPT_MAX_HEIGHT_WITH_CONVERSATION, cx)
            });
        }
        conversation.messages.push(Message {
            role: Role::User,
            text: text.to_string().into(),
        });
        conversation.scroll_handle.scroll_to_bottom();

        // The conversation's agent session starts with its first prompt and
        // lives on for the later ones.
        let mut backend = conversation.agent.clone();
        let mut stream = None;
        if backend.is_none() {
            let path = conversation.path(project).to_path_buf();
            let (started, rx) = match conversation.agent_kind {
                AgentKind::Claude => {
                    let model = match &conversation.model {
                        AgentModel::Claude(model) => model.clone(),
                        _ => ClaudeModel::Sonnet,
                    };
                    let (session, rx) = ClaudeSession::start(&path, model);
                    (Backend::Claude(session), AgentStream::Claude(rx))
                }
                AgentKind::Pi => {
                    let (provider, model) = match &conversation.model {
                        AgentModel::Pi { provider, model } => {
                            (provider.to_string(), model.to_string())
                        }
                        _ => (pi::PI_PROVIDER.to_string(), pi::PI_MODEL.to_string()),
                    };
                    let (session, rx) = PiSession::start(&path, &provider, &model);
                    (Backend::Pi(session), AgentStream::Pi(rx))
                }
            };
            backend = Some(started.clone());
            conversation.agent = Some(started);
            stream = Some(rx);
        }

        // The most recently active conversation moves to the top.
        project.conversations.insert(0, conversation);
        if let Some(selected) = &mut self.selected
            && selected.project == project_ix
        {
            if selected.conversation == ix {
                selected.conversation = 0;
            } else if selected.conversation < ix {
                selected.conversation += 1;
            }
        }
        cx.notify();

        if let (Some(stream), Some(backend)) = (stream, backend.as_ref()) {
            self.watch_agent(backend.id(), stream, window, cx);
        }
        if let Some(backend) = backend {
            backend.send(text);
        }
    }

    /// Folds a conversation's agent events into its messages until the
    /// conversation — and the CLI process behind it — goes away.
    fn watch_agent(
        &mut self,
        session_id: usize,
        mut stream: AgentStream,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.spawn_in(window, async move |workspace, cx| {
            while let Some(event) = stream.recv().await {
                if workspace
                    .update(cx, |workspace, cx| {
                        workspace.apply_agent_event(session_id, event, cx)
                    })
                    .is_err()
                {
                    return;
                }
            }
        })
        .detach();
    }

    fn apply_agent_event(&mut self, session_id: usize, event: AgentEvent, cx: &mut Context<Self>) {
        // Claude and pi sessions number independently, so the event's
        // backend disambiguates the conversation that owns it.
        let kind = match &event {
            AgentEvent::Claude(_) => AgentKind::Claude,
            AgentEvent::Pi(_) => AgentKind::Pi,
        };
        let Some(conversation) = self
            .projects
            .iter_mut()
            .flat_map(|project| project.conversations.iter_mut())
            .find(|conversation| {
                conversation
                    .agent
                    .as_ref()
                    .is_some_and(|backend| backend.id() == session_id && backend.kind() == kind)
            })
        else {
            return;
        };
        match event {
            AgentEvent::Claude(ClaudeEvent::TurnStart) | AgentEvent::Pi(PiEvent::TurnStart) => {
                Self::finalize_streaming(conversation);
                conversation.streaming = Some(String::new());
            }
            AgentEvent::Claude(ClaudeEvent::Delta(text)) | AgentEvent::Pi(PiEvent::Delta(text)) => {
                conversation
                    .streaming
                    .get_or_insert_with(String::new)
                    .push_str(&text);
                conversation.scroll_handle.scroll_to_bottom();
            }
            AgentEvent::Claude(ClaudeEvent::TurnDone) | AgentEvent::Pi(PiEvent::TurnDone) => {
                Self::finalize_streaming(conversation);
                conversation.streaming = None;
                conversation.scroll_handle.scroll_to_bottom();
            }
            AgentEvent::Claude(ClaudeEvent::Failed(message))
            | AgentEvent::Pi(PiEvent::Failed(message)) => {
                Self::finalize_streaming(conversation);
                conversation.streaming = None;
                conversation.messages.push(Message {
                    role: Role::Assistant,
                    text: format!("⚠️ {message}").into(),
                });
                conversation.scroll_handle.scroll_to_bottom();
            }
        }
        cx.notify();
    }

    /// Moves the text accumulated for the turn in progress into the
    /// conversation's history.
    fn finalize_streaming(conversation: &mut Conversation) {
        if let Some(text) = conversation.streaming.take() {
            if !text.trim().is_empty() {
                conversation.messages.push(Message {
                    role: Role::Assistant,
                    text: text.into(),
                });
            }
        }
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

    /// Asks for a folder and opens it as a project.
    fn open_project(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Open Project".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = paths.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            this.update_in(cx, |this, window, cx| this.add_project(path, window, cx))
                .ok();
        })
        .detach();
    }

    fn add_project(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        // A folder that is already open just gets focused.
        if let Some(ix) = self
            .projects
            .iter()
            .position(|project| project.path == path)
        {
            let project = &mut self.projects[ix];
            project.expanded = true;
            if project.conversations.is_empty() {
                self.create_conversation(ix, window, cx);
            } else {
                let conversation = match self.selected {
                    Some(selected) if selected.project == ix => selected.conversation,
                    _ => 0,
                };
                self.select(
                    Selection {
                        project: ix,
                        conversation,
                    },
                    window,
                    cx,
                );
            }
            return;
        }

        let conversation = Conversation::untitled(cx);
        Self::watch_prompt(&conversation.prompt, window, cx);
        self.projects
            .insert(0, Project::new(path, vec![conversation]));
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
        Self::watch_prompt(&conversation.prompt, window, cx);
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

    /// Moves a conversation that hasn't started yet between the project
    /// folder and a fresh worktree.
    fn set_worktree(&mut self, selection: Selection, worktree: bool, cx: &mut Context<Self>) {
        let Some(project) = self.projects.get(selection.project) else {
            return;
        };
        let Some(conversation) = project.conversations.get(selection.conversation) else {
            return;
        };
        if !conversation.messages.is_empty()
            || worktree == matches!(conversation.workdir, Workdir::Worktree { .. })
        {
            return;
        }
        let workdir = if worktree {
            self.worktree_count += 1;
            let branch = format!("multicoder/conversation-{}", self.worktree_count);
            Workdir::Worktree {
                path: worktree_path(project, &branch),
                branch: branch.into(),
            }
        } else {
            Workdir::Project
        };
        self.projects[selection.project].conversations[selection.conversation].workdir = workdir;
        cx.notify();
    }

    /// Lets a conversation that hasn't started choose its coding agent, and
    /// resets its model to that agent's default.
    fn set_agent(
        &mut self,
        selection: Selection,
        kind: AgentKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(project) = self.projects.get(selection.project) else {
            return;
        };
        let Some(conversation) = project.conversations.get(selection.conversation) else {
            return;
        };
        if !conversation.messages.is_empty() || kind == conversation.agent_kind {
            return;
        }
        {
            let conversation =
                &mut self.projects[selection.project].conversations[selection.conversation];
            conversation.agent_kind = kind;
            conversation.model = AgentModel::default_for(kind);
        }
        cx.notify();
        if kind == AgentKind::Pi {
            // A previous failed load is worth another try when pi is picked
            // again.
            if matches!(self.pi_models, PiModelsState::Failed(_)) {
                self.pi_models = PiModelsState::NotLoaded;
            }
            self.ensure_pi_models_loaded(window, cx);
        }
    }

    /// Lets a conversation that hasn't started choose the model its agent
    /// runs.
    fn set_model(&mut self, selection: Selection, model: AgentModel, cx: &mut Context<Self>) {
        let Some(project) = self.projects.get(selection.project) else {
            return;
        };
        let Some(conversation) = project.conversations.get(selection.conversation) else {
            return;
        };
        if !conversation.messages.is_empty() || model == conversation.model {
            return;
        }
        self.projects[selection.project].conversations[selection.conversation].model = model;
        cx.notify();
    }

    /// Fills pi's model catalog once, on a background task, the first time
    /// the model picker needs it.
    fn ensure_pi_models_loaded(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !matches!(self.pi_models, PiModelsState::NotLoaded) {
            return;
        }
        self.pi_models = PiModelsState::Loading;
        cx.spawn_in(window, async move |this, cx| {
            let mut results = pi::list_models();
            let state = match results.recv().await {
                Some(Ok(models)) => PiModelsState::Loaded(models),
                Some(Err(err)) => PiModelsState::Failed(err),
                None => PiModelsState::Failed("pi stopped answering while listing models".into()),
            };
            this.update(cx, |this, cx| {
                this.pi_models = state;
                cx.notify();
            })
            .ok();
        })
        .detach();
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
                        let in_worktree = matches!(conversation.workdir, Workdir::Worktree { .. });
                        div()
                            .id(("conversation", cix))
                            .flex()
                            .items_center()
                            .gap_2()
                            .pl(px(28.))
                            .pr_3()
                            .py_1()
                            .rounded_md()
                            .text_sm()
                            .cursor_pointer()
                            .when(selected, |this| {
                                this.bg(rgb(0x313244)).text_color(rgb(0xcdd6f4))
                            })
                            .when(!selected, |this| {
                                this.text_color(rgb(0x9399b2))
                                    .hover(|style| style.bg(rgb(0x1e1e2e)))
                            })
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .child(conversation.title.clone()),
                            )
                            .when(in_worktree, |this| {
                                this.child(
                                    div()
                                        .flex_none()
                                        .text_xs()
                                        .text_color(rgb(0x6c7086))
                                        .child(WORKTREE_GLYPH),
                                )
                            })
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
            .child("+ Open project")
            .on_click(cx.listener(|this, _, window, cx| this.open_project(window, cx)));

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
            Role::Assistant => Self::render_assistant_text(&message.text),
        }
    }

    /// Assistant text split into paragraphs, shared by finished messages and
    /// the turn still streaming.
    fn render_assistant_text(text: &str) -> AnyElement {
        div()
            .flex()
            .flex_col()
            .gap_3()
            .text_color(rgb(0xbac2de))
            .children(
                text.split("\n\n")
                    .map(|paragraph| div().child(SharedString::from(paragraph.to_string()))),
            )
            .into_any_element()
    }

    /// The turn still streaming, rendered below the finished messages.
    fn render_streaming(conversation: &Conversation) -> Option<AnyElement> {
        let streaming = conversation.streaming.as_ref()?;
        Some(if streaming.trim().is_empty() {
            div()
                .text_sm()
                .text_color(rgb(0x6c7086))
                .child("Working…")
                .into_any_element()
        } else {
            Self::render_assistant_text(streaming)
        })
    }

    /// Title bar of the main area: what the conversation is, which agent
    /// drives it, and where that agent works.
    fn render_header(project: &Project, conversation: &Conversation) -> impl IntoElement {
        // Badge naming the agent driving a started conversation.
        let agent_badge = conversation.agent.as_ref().map(|_| {
            div()
                .flex_none()
                .max_w(px(220.))
                .truncate()
                .px_2()
                .py_0p5()
                .rounded_md()
                .text_xs()
                .text_color(match conversation.agent_kind {
                    AgentKind::Claude => rgb(0x89b4fa),
                    AgentKind::Pi => rgb(0xa6e3a1),
                })
                .bg(rgb(0x181825))
                .child(format!(
                    "{} · {}",
                    conversation.agent_kind.label(),
                    conversation.model.label()
                ))
        });
        let badge = match &conversation.workdir {
            Workdir::Project => div()
                .text_color(rgb(0x9399b2))
                .bg(rgb(0x181825))
                .child("Project folder"),
            Workdir::Worktree { branch, .. } => div()
                .text_color(rgb(0xf9e2af))
                .bg(rgb(0x313244))
                .child(format!("{WORKTREE_GLYPH} {branch}")),
        };

        div()
            .flex_none()
            .flex()
            .items_center()
            .gap_4()
            .px_8()
            .py_3()
            .border_b_1()
            .border_color(rgb(0x313244))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .gap_0p5()
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .text_sm()
                            .child(
                                div()
                                    .flex_none()
                                    .text_color(rgb(0x6c7086))
                                    .child(format!("{} /", project.name)),
                            )
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .child(conversation.title.clone()),
                            ),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(0x6c7086))
                            .truncate()
                            .child(display_path(conversation.path(project))),
                    ),
            )
            .children(agent_badge)
            .child(
                badge
                    .flex_none()
                    .max_w(px(260.))
                    .truncate()
                    .px_2()
                    .py_0p5()
                    .rounded_md()
                    .text_xs(),
            )
    }

    /// Lets a conversation that hasn't started choose between the project
    /// folder and its own worktree.
    fn render_workdir_picker(
        &self,
        selection: Selection,
        conversation: &Conversation,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let in_worktree = matches!(conversation.workdir, Workdir::Worktree { .. });
        let option = |id: &'static str, label: &'static str, active: bool, worktree: bool| {
            div()
                .id(id)
                .px_2p5()
                .py_1()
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
                .on_click(
                    cx.listener(move |this, _, _, cx| this.set_worktree(selection, worktree, cx)),
                )
        };

        div()
            .flex()
            .items_center()
            .gap_2()
            .text_xs()
            .child(div().text_color(rgb(0x6c7086)).child("Work in"))
            .child(
                div()
                    .flex()
                    .p_0p5()
                    .rounded_lg()
                    .bg(rgb(0x181825))
                    .border_1()
                    .border_color(rgb(0x313244))
                    .child(option(
                        "workdir-project",
                        "Project folder",
                        !in_worktree,
                        false,
                    ))
                    .child(option(
                        "workdir-worktree",
                        "New worktree",
                        in_worktree,
                        true,
                    )),
            )
    }

    /// Lets a conversation that hasn't started choose between the coding
    /// agents that can drive it.
    fn render_agent_picker(
        &self,
        selection: Selection,
        conversation: &Conversation,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let option = |id: &'static str, label: &'static str, active: bool, kind: AgentKind| {
            div()
                .id(id)
                .px_2p5()
                .py_1()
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
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.set_agent(selection, kind, window, cx)
                }))
        };

        div()
            .flex()
            .items_center()
            .gap_2()
            .text_xs()
            .child(div().text_color(rgb(0x6c7086)).child("Agent"))
            .child(
                div()
                    .flex()
                    .p_0p5()
                    .rounded_lg()
                    .bg(rgb(0x181825))
                    .border_1()
                    .border_color(rgb(0x313244))
                    .child(option(
                        "agent-claude",
                        "Claude",
                        conversation.agent_kind == AgentKind::Claude,
                        AgentKind::Claude,
                    ))
                    .child(option(
                        "agent-pi",
                        "Pi",
                        conversation.agent_kind == AgentKind::Pi,
                        AgentKind::Pi,
                    )),
            )
    }

    /// Lets a conversation that hasn't started choose the model its agent
    /// runs. The choices follow the selected agent.
    fn render_model_picker(
        &self,
        selection: Selection,
        conversation: &Conversation,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let options = match conversation.agent_kind {
            AgentKind::Claude => self.render_claude_model_options(selection, conversation, cx),
            AgentKind::Pi => self.render_pi_model_options(selection, conversation, cx),
        };
        div()
            .flex()
            .items_start()
            .gap_2()
            .text_xs()
            .child(div().flex_none().pt_1().text_color(rgb(0x6c7086)).child("Model"))
            .child(div().flex_1().min_w_0().child(options))
            .into_any_element()
    }

    /// The Claude models offered in the picker, floating aliases first.
    fn claude_model_choices() -> [ClaudeModel; 8] {
        [
            ClaudeModel::Sonnet,
            ClaudeModel::Opus,
            ClaudeModel::Haiku,
            ClaudeModel::Fable,
            ClaudeModel::Best,
            ClaudeModel::OpusPlan,
            ClaudeModel::Sonnet1m,
            ClaudeModel::Opus1m,
        ]
    }

    fn render_claude_model_options(
        &self,
        selection: Selection,
        conversation: &Conversation,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let current = match &conversation.model {
            AgentModel::Claude(model) => Some(model.clone()),
            _ => None,
        };
        div()
            .flex()
            .flex_wrap()
            .gap_1()
            .children(
                Self::claude_model_choices()
                    .into_iter()
                    .enumerate()
                    .map(|(ix, model)| {
                        let active = current.as_ref() == Some(&model);
                        let choice = AgentModel::Claude(model.clone());
                        div()
                            .id(("claude-model", ix))
                            .px_2p5()
                            .py_1()
                            .rounded_md()
                            .cursor_pointer()
                            .when(active, |this| this.bg(rgb(0x313244)).text_color(rgb(0xcdd6f4)))
                            .when(!active, |this| {
                                this.text_color(rgb(0x9399b2))
                                    .hover(|style| style.text_color(rgb(0xcdd6f4)))
                            })
                            .child(SharedString::from(model.display_name()))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.set_model(selection, choice.clone(), cx)
                            }))
                    }),
            )
            .into_any_element()
    }

    fn render_pi_model_options(
        &self,
        selection: Selection,
        conversation: &Conversation,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        match &self.pi_models {
            PiModelsState::NotLoaded | PiModelsState::Loading => div()
                .text_sm()
                .text_color(rgb(0x6c7086))
                .child("Loading models…")
                .into_any_element(),
            PiModelsState::Failed(err) => div()
                .text_sm()
                .text_color(rgb(0xf38ba8))
                .child(format!("Couldn't load pi's models: {err}"))
                .into_any_element(),
            PiModelsState::Loaded(models) => {
                let current = match &conversation.model {
                    AgentModel::Pi { provider, model } => Some((provider.clone(), model.clone())),
                    _ => None,
                };
                div()
                    .flex()
                    .flex_wrap()
                    .gap_1()
                    .children(
                        models.iter().enumerate().map(|(ix, model)| {
                            let active = current.as_ref().is_some_and(|(sel_provider, sel_model)| {
                                let sel_provider: &str = sel_provider;
                                let sel_model: &str = sel_model;
                                sel_provider == model.provider.as_str()
                                    && sel_model == model.id.as_str()
                            });
                            let choice = AgentModel::Pi {
                                provider: model.provider.clone().into(),
                                model: model.id.clone().into(),
                            };
                            let label = if model.name.trim().is_empty() {
                                model.id.clone()
                            } else {
                                model.name.clone()
                            };
                            div()
                                .id(("pi-model", ix))
                                .px_2p5()
                                .py_1()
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
                                    this.set_model(selection, choice.clone(), cx)
                                }))
                        }),
                    )
                    .into_any_element()
            }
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
                            .children(
                                conversation
                                    .messages
                                    .iter()
                                    .map(Self::render_message)
                                    .chain(Self::render_streaming(conversation)),
                            ),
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
        let main = div().flex().flex_col().flex_1().min_w_0().h_full();
        let main = match self.selected.and_then(|selection| {
            let project = self.projects.get(selection.project)?;
            let conversation = project.conversations.get(selection.conversation)?;
            Some((selection, project, conversation))
        }) {
            None => main,
            Some((selection, project, conversation)) => {
                let main = main.child(Self::render_header(project, conversation));
                let prompt = conversation.prompt.clone();
                if conversation.messages.is_empty() {
                    // New conversation: the prompt is centered, with choices of
                    // agent and workdir until the conversation starts.
                    main.child(
                        div()
                            .flex()
                            .flex_1()
                            .min_h_0()
                            .items_center()
                            .justify_center()
                            .p_8()
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_3()
                                    .w_full()
                                    .max_w(px(CONTENT_MAX_WIDTH))
                                    .child(prompt)
                                    .child(self.render_agent_picker(selection, conversation, cx))
                                    .child(self.render_model_picker(selection, conversation, cx))
                                    .child(self.render_workdir_picker(selection, conversation, cx)),
                            ),
                    )
                } else {
                    // With history: the conversation scrolls, the prompt stays pinned below.
                    main.child(Self::render_conversation(conversation)).child(
                        div().flex_none().px_8().pb_8().pt_2().child(
                            div()
                                .mx_auto()
                                .w_full()
                                .max_w(px(CONTENT_MAX_WIDTH))
                                .child(prompt),
                        ),
                    )
                }
            }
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
