//! SQLite persistence for projects, conversations and messages.
//!
//! The database lives at `~/.multicoder/multicoder.db`, next to the
//! `~/.multicoder/worktrees` folder conversations check out into. Everything
//! the sidebar shows — which projects are open, their conversations, the
//! conversation history, the agent and model a conversation runs, and where
//! its agent works — is written here as it happens, so a restart restores the
//! workspace exactly.
//!
//! # Threading
//!
//! [`Store`] wraps a [`rusqlite::Connection`], which is `Send` but not
//! `Sync`, and every statement here runs synchronously on the GPUI main
//! thread. The writes are single-row inserts and updates on a local file, so
//! they stay well under a frame budget; nothing in this module is allowed to
//! grow into work that would justify moving the connection off-thread.
//!
//! # Failure handling
//!
//! A store that cannot be opened — a home directory that cannot be written,
//! a corrupt database — degrades to a disabled store: loads come back empty
//! and writes log to stderr and do nothing, so the app still runs, just
//! without persistence. Callers never have to handle a failed write.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use claude_codes::ClaudeModel;
use rusqlite::{Connection, OptionalExtension, params};

use crate::permissions::Permissions;
use crate::settings::DEFAULT_BRANCH_PREFIX;
use crate::text_area::ThinkingEffort;

/// The database file, relative to the home directory.
const DB_FILE: &str = ".multicoder/multicoder.db";

/// The schema version this build writes. Bump it, and add a migration step
/// to [`migrate`], whenever the tables below change.
const SCHEMA_VERSION: i64 = 10;

/// The schema as of [`SCHEMA_VERSION`]. Conversation and project order is
/// derived, not stored: conversations sort by `updated_at` (bumped whenever
/// they become active), projects by insertion, newest first.
const SCHEMA_V1: &str = "
CREATE TABLE projects (
    id       INTEGER PRIMARY KEY,
    path     TEXT    NOT NULL UNIQUE,
    expanded INTEGER NOT NULL DEFAULT 1
);

CREATE TABLE conversations (
    id             INTEGER PRIMARY KEY,
    project_id     INTEGER NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    title          TEXT    NOT NULL,
    agent_kind     TEXT    NOT NULL,
    claude_model   TEXT,
    pi_provider    TEXT,
    pi_model       TEXT,
    thinking       TEXT    NOT NULL DEFAULT 'off',
    worktree_path  TEXT,
    worktree_branch TEXT,
    updated_at     REAL    NOT NULL
);

CREATE INDEX conversations_project ON conversations(project_id);

CREATE TABLE messages (
    id              INTEGER PRIMARY KEY,
    conversation_id INTEGER NOT NULL REFERENCES conversations(id) ON DELETE CASCADE,
    role            TEXT    NOT NULL,
    text            TEXT    NOT NULL
);

CREATE INDEX messages_conversation ON messages(conversation_id);
";

/// Schema version 2: the CLI session id a conversation's agent runs under.
/// Both CLIs persist every session under an id, so storing it lets a later
/// start resume the agent's own transcript instead of beginning over.
const SCHEMA_V2: &str = "
ALTER TABLE conversations ADD COLUMN agent_session_id TEXT;
";

/// Schema version 3: the conversation's edit switch. Off by default, so
/// conversations from before the switch existed keep the read-only
/// behaviour they had.
const SCHEMA_V3: &str = "
ALTER TABLE conversations ADD COLUMN allow_edits INTEGER NOT NULL DEFAULT 0;
";

/// Schema version 4: the permission mode that replaced the edit switch. A
/// conversation that allowed edits keeps doing so; one that didn't becomes
/// supervised. `allow_edits` stays behind, unused.
const SCHEMA_V4: &str = "
ALTER TABLE conversations ADD COLUMN permissions TEXT NOT NULL DEFAULT 'supervised';
UPDATE conversations SET permissions = 'edits' WHERE allow_edits != 0;
";

/// Schema version 5: where a conversation's worktree branches off — the
/// workspace's `WorktreeSource` spelling (`origin`, `checkout`, or
/// `branch:<name>`). Rows written before it read as the default.
const SCHEMA_V5: &str = "
ALTER TABLE conversations ADD COLUMN worktree_source TEXT;
";

/// Schema version 6: the agent's thinking that led to an assistant message,
/// streamed live and kept with the reply it preceded. `NULL` for everything
/// written before the column existed, and for messages without thinking.
const SCHEMA_V6: &str = "
ALTER TABLE messages ADD COLUMN thinking TEXT;
";

/// Schema version 7: what an assistant block holds — a reply, a thinking
/// block, or a tool call — so a turn's blocks persist in the order the
/// agent produced them instead of grouped. Rows written before the column
/// existed read as replies, and one carrying thinking with its reply
/// loads as the thinking block followed by the reply.
const SCHEMA_V7: &str = "
ALTER TABLE messages ADD COLUMN kind TEXT NOT NULL DEFAULT 'text';
";

/// Schema version 8: the settings new conversations start with — the agent
/// and model they run, the permission mode, and whether they run in a
/// worktree. One row, edited through the settings window; an upgrade finds
/// no row and reads the built-in defaults until the user changes one.
const SCHEMA_V8: &str = "
CREATE TABLE defaults (
    id           INTEGER PRIMARY KEY CHECK (id = 1),
    agent_kind   TEXT    NOT NULL DEFAULT 'claude',
    claude_model TEXT,
    pi_provider  TEXT,
    pi_model     TEXT,
    thinking     TEXT    NOT NULL DEFAULT 'off',
    permissions  TEXT    NOT NULL DEFAULT 'supervised',
    worktree     INTEGER NOT NULL DEFAULT 0
);
";

/// Schema version 9: the prefix new worktree branches are named under —
/// `<prefix>/<16 random characters>`. Rows written before it read as the
/// built-in default.
const SCHEMA_V9: &str = "
ALTER TABLE defaults ADD COLUMN branch_prefix TEXT NOT NULL DEFAULT 'multiCoder';
";

/// Schema version 10: the Antigravity model a conversation or the defaults
/// run, named by the slug its session reports. `NULL` for everything
/// written before the column existed, and for conversations on other
/// agents.
const SCHEMA_V10: &str = "
ALTER TABLE conversations ADD COLUMN agy_model TEXT;
ALTER TABLE defaults ADD COLUMN agy_model TEXT;
";

/// Which agent a stored conversation runs, and how. Mirrors the workspace's
/// `AgentModel`; the strings are the crate's own model aliases, so an alias
/// that resolves to a newer model in a later CLI keeps working.
#[derive(Clone, Debug, PartialEq)]
pub enum StoredAgent {
    Claude {
        model: ClaudeModel,
        thinking: ThinkingEffort,
    },
    Pi {
        provider: String,
        model: String,
        thinking: ThinkingEffort,
    },
    Antigravity {
        model: String,
        thinking: ThinkingEffort,
    },
}

impl StoredAgent {
    fn agent_kind(&self) -> &'static str {
        match self {
            Self::Claude { .. } => "claude",
            Self::Pi { .. } => "pi",
            Self::Antigravity { .. } => "agy",
        }
    }

    fn thinking(&self) -> ThinkingEffort {
        match self {
            Self::Claude { thinking, .. }
            | Self::Pi { thinking, .. }
            | Self::Antigravity { thinking, .. } => *thinking,
        }
    }
}

/// What a message block holds. Unknown kinds read as a reply rather than
/// failing the load.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StoredMessageKind {
    Text,
    Thinking,
    Tool,
}

impl StoredMessageKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Thinking => "thinking",
            Self::Tool => "tool",
        }
    }

    fn parse(text: &str) -> Self {
        match text {
            "thinking" => Self::Thinking,
            "tool" => Self::Tool,
            _ => Self::Text,
        }
    }
}

/// Who wrote a message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StoredRole {
    User,
    Assistant,
}

impl StoredRole {
    fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Assistant => "assistant",
        }
    }

    fn parse(text: &str) -> Self {
        match text {
            "assistant" => Self::Assistant,
            _ => Self::User,
        }
    }
}

/// One stored message block: a user prompt, or one piece of the agent's
/// output in the order it was produced.
#[derive(Clone, Debug, PartialEq)]
pub struct StoredMessage {
    pub role: StoredRole,
    pub kind: StoredMessageKind,
    pub text: String,
}

/// Where a conversation's agent works: the worktree checkout it runs in,
/// its branch, and the source that branch was cut from.
#[derive(Clone, Debug, PartialEq)]
pub struct StoredWorktree {
    pub path: PathBuf,
    pub branch: String,
    /// The workspace's `WorktreeSource` spelling: `origin`, `checkout`, or
    /// `branch:<name>`.
    pub source: String,
}

/// A stored conversation with its history.
pub struct StoredConversation {
    pub id: i64,
    pub title: String,
    pub agent: StoredAgent,
    /// The id of the CLI session this conversation's agent runs under, once
    /// it has started. `None` until the first prompt, or when the store is
    /// disabled.
    pub agent_session_id: Option<String>,
    /// Where the agent works: the worktree checkout, or `None` for the
    /// project folder itself.
    pub worktree: Option<StoredWorktree>,
    /// What the conversation's agent may do without asking.
    pub permissions: Permissions,
    /// Oldest first.
    pub messages: Vec<StoredMessage>,
}

/// The settings new conversations start with, edited in the settings
/// window. Mirrors the workspace's `Defaults`; unknown values read as the
/// built-in defaults rather than failing the load.
#[derive(Clone, Debug, PartialEq)]
pub struct StoredDefaults {
    /// The agent and model a new conversation runs, thinking level included.
    pub agent: StoredAgent,
    /// What a new conversation's agent may do without asking.
    pub permissions: Permissions,
    /// Whether a new conversation runs in a worktree instead of the project
    /// folder.
    pub worktree: bool,
    /// The prefix new worktree branches are named under.
    pub branch_prefix: String,
}

impl Default for StoredDefaults {
    fn default() -> Self {
        Self {
            agent: StoredAgent::Claude {
                model: ClaudeModel::Sonnet,
                thinking: ThinkingEffort::Off,
            },
            permissions: Permissions::default(),
            worktree: false,
            branch_prefix: DEFAULT_BRANCH_PREFIX.to_string(),
        }
    }
}

/// A stored project with its conversations, most recent first.
pub struct StoredProject {
    pub id: i64,
    pub path: PathBuf,
    pub expanded: bool,
    pub conversations: Vec<StoredConversation>,
}

/// The thinking effort as stored. Unknown or future levels fall back to
/// `Off` rather than failing the load.
fn thinking_to_str(thinking: ThinkingEffort) -> &'static str {
    match thinking {
        ThinkingEffort::Off => "off",
        ThinkingEffort::Low => "low",
        ThinkingEffort::Medium => "medium",
        ThinkingEffort::High => "high",
        ThinkingEffort::ExtraHigh => "xhigh",
    }
}

fn thinking_from_str(text: &str) -> ThinkingEffort {
    match text {
        "low" => ThinkingEffort::Low,
        "medium" => ThinkingEffort::Medium,
        "high" => ThinkingEffort::High,
        "xhigh" => ThinkingEffort::ExtraHigh,
        _ => ThinkingEffort::Off,
    }
}

/// Milliseconds since the epoch, as a float. Used for `updated_at` so the
/// sidebar can sort conversations by recency without relying on the SQL
/// clock's one-second `strftime` resolution.
fn now_millis() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as f64)
        .unwrap_or_default()
}

/// The default database path: `~/.multicoder/multicoder.db`.
pub fn default_path() -> PathBuf {
    std::env::home_dir()
        .unwrap_or_else(|| PathBuf::from("/"))
        .join(DB_FILE)
}

/// The app's persistent store. See the module docs for the threading and
/// failure model.
pub struct Store {
    conn: Option<Connection>,
}

impl Store {
    /// Opens the default database, creating it if needed.
    pub fn open() -> Self {
        Self::open_at(&default_path())
    }

    /// Opens the database at `path`, creating its parent folder and the
    /// schema if needed. A path that cannot be opened yields a disabled
    /// store rather than an error: the app keeps running without
    /// persistence.
    pub fn open_at(path: &Path) -> Self {
        let opened = Self::open_inner(path);
        match opened {
            Ok(conn) => Self { conn: Some(conn) },
            Err(err) => {
                eprintln!("store: cannot open {}: {err}", path.display());
                Self { conn: None }
            }
        }
    }

    fn open_inner(path: &Path) -> Result<Connection, Box<dyn std::error::Error>> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)?;
        // WAL with NORMAL sync skips most fsyncs on these main-thread writes;
        // a power loss may drop the last commits but never corrupts the file.
        // Foreign keys are off by default in SQLite; the cascade deletes
        // below depend on them being on.
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA foreign_keys = ON;",
        )?;
        migrate(&conn)?;
        Ok(conn)
    }

    /// All projects with their conversations and message history. Projects
    /// come newest-first; within a project, conversations are most-recently
    /// active first and messages are oldest first.
    pub fn load_projects(&self) -> Vec<StoredProject> {
        let Some(conn) = self.conn.as_ref() else {
            return Vec::new();
        };
        let mut projects = Vec::new();
        let mut project_rows = conn
            .prepare("SELECT id, path, expanded FROM projects ORDER BY id DESC")
            .expect("store: project query");
        let found = project_rows
            .query_map([], |row| {
                Ok(StoredProject {
                    id: row.get("id")?,
                    path: PathBuf::from(row.get::<_, String>("path")?),
                    expanded: row.get::<_, i64>("expanded")? != 0,
                    conversations: Vec::new(),
                })
            })
            .expect("store: project query");
        for project in found.flatten() {
            projects.push(project);
        }

        let mut conversation_rows = conn
            .prepare(
                "SELECT id, project_id, title, agent_kind, claude_model, pi_provider, \
                 pi_model, agy_model, thinking, worktree_path, worktree_branch, worktree_source, \
                 agent_session_id, permissions \
                 FROM conversations WHERE project_id = ?1 \
                 ORDER BY updated_at DESC, id DESC",
            )
            .expect("store: conversation query");
        for project in &mut projects {
            let found = conversation_rows
                .query_map(params![project.id], |row| {
                    let claude_model: Option<String> = row.get("claude_model")?;
                    let pi_provider: Option<String> = row.get("pi_provider")?;
                    let pi_model: Option<String> = row.get("pi_model")?;
                    let agy_model: Option<String> = row.get("agy_model")?;
                    let thinking = thinking_from_str(&row.get::<_, String>("thinking")?);
                    let agent = match row.get::<_, String>("agent_kind")?.as_str() {
                        "pi" => StoredAgent::Pi {
                            provider: pi_provider.unwrap_or_default(),
                            model: pi_model.unwrap_or_default(),
                            thinking,
                        },
                        "agy" => StoredAgent::Antigravity {
                            model: agy_model.unwrap_or_default(),
                            thinking,
                        },
                        _ => StoredAgent::Claude {
                            // An unknown or missing alias falls back to the
                            // floating `sonnet` alias, never a hard failure.
                            model: claude_model
                                .map(|alias| ClaudeModel::from(alias.as_str()))
                                .unwrap_or(ClaudeModel::Sonnet),
                            thinking,
                        },
                    };
                    let worktree = match (
                        row.get::<_, Option<String>>("worktree_path")?,
                        row.get::<_, Option<String>>("worktree_branch")?,
                    ) {
                        (Some(path), Some(branch)) => Some(StoredWorktree {
                            path: PathBuf::from(path),
                            branch,
                            source: row
                                .get::<_, Option<String>>("worktree_source")?
                                .unwrap_or_default(),
                        }),
                        _ => None,
                    };
                    Ok(StoredConversation {
                        id: row.get("id")?,
                        title: row.get("title")?,
                        agent,
                        agent_session_id: row.get("agent_session_id")?,
                        worktree,
                        permissions: Permissions::parse(&row.get::<_, String>("permissions")?),
                        messages: Vec::new(),
                    })
                })
                .expect("store: conversation query");
            for conversation in found.flatten() {
                project.conversations.push(conversation);
            }
        }

        let mut message_rows = conn
            .prepare(
                "SELECT role, text, kind, thinking FROM messages \
                 WHERE conversation_id = ?1 ORDER BY id",
            )
            .expect("store: message query");
        for project in &mut projects {
            for conversation in &mut project.conversations {
                let found = message_rows
                    .query_map(params![conversation.id], |row| {
                        let role = StoredRole::parse(&row.get::<_, String>("role")?);
                        let kind = StoredMessageKind::parse(&row.get::<_, String>("kind")?);
                        let text: String = row.get("text")?;
                        let mut messages = Vec::new();
                        // A row written before blocks were stored
                        // separately carries the thinking with its reply;
                        // expand it into the thinking block followed by
                        // the reply, the order the pair rendered in.
                        if let Some(thinking) = row
                            .get::<_, Option<String>>("thinking")?
                            .filter(|thinking| !thinking.trim().is_empty())
                        {
                            messages.push(StoredMessage {
                                role: StoredRole::Assistant,
                                kind: StoredMessageKind::Thinking,
                                text: thinking,
                            });
                        }
                        if !text.trim().is_empty() {
                            messages.push(StoredMessage { role, kind, text });
                        }
                        Ok(messages)
                    })
                    .expect("store: message query");
                for messages in found.flatten() {
                    conversation.messages.extend(messages);
                }
            }
        }

        projects
    }

    /// Adds a project folder and returns its id, or `None` when the store
    /// is disabled or the folder is already stored (its existing id comes
    /// back instead).
    pub fn insert_project(&self, path: &Path) -> Option<i64> {
        let conn = self.conn.as_ref()?;
        let existing: Option<i64> = conn
            .query_row(
                "SELECT id FROM projects WHERE path = ?1",
                params![path.to_string_lossy().as_ref()],
                |row| row.get(0),
            )
            .optional()
            .expect("store: project lookup");
        if let Some(id) = existing {
            return Some(id);
        }
        conn.execute(
            "INSERT INTO projects (path) VALUES (?1)",
            params![path.to_string_lossy().as_ref()],
        )
        .map(|_| conn.last_insert_rowid())
        .map_err(|err| Self::report("insert project", &err))
        .ok()
    }

    /// Remembers whether a project's conversation list is expanded.
    pub fn set_project_expanded(&self, id: i64, expanded: bool) {
        let Some(conn) = self.conn.as_ref() else {
            return;
        };
        let result = conn.execute(
            "UPDATE projects SET expanded = ?1 WHERE id = ?2",
            params![i64::from(expanded), id],
        );
        if let Err(err) = result {
            Self::report("update project", &err);
        }
    }

    /// Adds a conversation to a project and returns its id. `updated_at`
    /// starts at now, so a fresh conversation sorts to the top of its
    /// project.
    pub fn insert_conversation(
        &self,
        project_id: i64,
        title: &str,
        agent: &StoredAgent,
    ) -> Option<i64> {
        let conn = self.conn.as_ref()?;
        let (claude_model, pi_provider, pi_model, agy_model) = match agent {
            StoredAgent::Claude { model, .. } => {
                (Some(model.cli_arg().to_string()), None, None, None)
            }
            StoredAgent::Pi {
                provider, model, ..
            } => (None, Some(provider.clone()), Some(model.clone()), None),
            StoredAgent::Antigravity { model, .. } => (None, None, None, Some(model.clone())),
        };
        let result = conn.execute(
            "INSERT INTO conversations \
             (project_id, title, agent_kind, claude_model, pi_provider, pi_model, agy_model, \
              thinking, updated_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                project_id,
                title,
                agent.agent_kind(),
                claude_model,
                pi_provider,
                pi_model,
                agy_model,
                thinking_to_str(agent.thinking()),
                now_millis(),
            ],
        );
        match result {
            Ok(_) => Some(conn.last_insert_rowid()),
            Err(err) => {
                Self::report("insert conversation", &err);
                None
            }
        }
    }

    /// Remembers a conversation's agent and model after the picker changes
    /// them.
    pub fn set_conversation_agent(&self, id: i64, agent: &StoredAgent) {
        let Some(conn) = self.conn.as_ref() else {
            return;
        };
        let (claude_model, pi_provider, pi_model, agy_model) = match agent {
            StoredAgent::Claude { model, .. } => {
                (Some(model.cli_arg().to_string()), None, None, None)
            }
            StoredAgent::Pi {
                provider, model, ..
            } => (None, Some(provider.clone()), Some(model.clone()), None),
            StoredAgent::Antigravity { model, .. } => (None, None, None, Some(model.clone())),
        };
        let result = conn.execute(
            "UPDATE conversations \
             SET agent_kind = ?1, claude_model = ?2, pi_provider = ?3, pi_model = ?4, \
                 agy_model = ?5, thinking = ?6 \
             WHERE id = ?7",
            params![
                agent.agent_kind(),
                claude_model,
                pi_provider,
                pi_model,
                agy_model,
                thinking_to_str(agent.thinking()),
                id,
            ],
        );
        if let Err(err) = result {
            Self::report("update conversation agent", &err);
        }
    }

    /// Sets or clears the worktree a conversation's agent works in.
    pub fn set_conversation_worktree(&self, id: i64, worktree: Option<StoredWorktree>) {
        let Some(conn) = self.conn.as_ref() else {
            return;
        };
        let (path, branch, source) = match worktree {
            Some(worktree) => (
                Some(worktree.path.to_string_lossy().to_string()),
                Some(worktree.branch),
                Some(worktree.source),
            ),
            None => (None, None, None),
        };
        let result = conn.execute(
            "UPDATE conversations SET worktree_path = ?1, worktree_branch = ?2, \
             worktree_source = ?3 WHERE id = ?4",
            params![path, branch, source, id],
        );
        if let Err(err) = result {
            Self::report("update conversation worktree", &err);
        }
    }

    /// Stores a conversation's title once its first prompt names it.
    pub fn rename_conversation(&self, id: i64, title: &str) {
        let Some(conn) = self.conn.as_ref() else {
            return;
        };
        let result = conn.execute(
            "UPDATE conversations SET title = ?1 WHERE id = ?2",
            params![title, id],
        );
        if let Err(err) = result {
            Self::report("rename conversation", &err);
        }
    }

    /// Bumps a conversation's recency so it sorts to the top of its project,
    /// the way the sidebar moves it when it becomes active.
    pub fn touch_conversation(&self, id: i64) {
        let Some(conn) = self.conn.as_ref() else {
            return;
        };
        let result = conn.execute(
            "UPDATE conversations SET updated_at = ?1 WHERE id = ?2",
            params![now_millis(), id],
        );
        if let Err(err) = result {
            Self::report("touch conversation", &err);
        }
    }

    /// Remembers the id of the CLI session a conversation's agent runs
    /// under, so a start after a restart can resume that session — and the
    /// transcript the CLI persisted for it — instead of beginning over.
    pub fn set_conversation_agent_session(&self, id: i64, session_id: &str) {
        let Some(conn) = self.conn.as_ref() else {
            return;
        };
        let result = conn.execute(
            "UPDATE conversations SET agent_session_id = ?1 WHERE id = ?2",
            params![session_id, id],
        );
        if let Err(err) = result {
            Self::report("set conversation session", &err);
        }
    }

    /// Remembers a conversation's permission mode.
    pub fn set_conversation_permissions(&self, id: i64, permissions: Permissions) {
        let Some(conn) = self.conn.as_ref() else {
            return;
        };
        let result = conn.execute(
            "UPDATE conversations SET permissions = ?1 WHERE id = ?2",
            params![permissions.as_str(), id],
        );
        if let Err(err) = result {
            Self::report("set conversation permissions", &err);
        }
    }

    /// The settings new conversations start with: the stored row, or the
    /// built-in defaults when nothing is stored yet or the store is
    /// disabled.
    pub fn load_defaults(&self) -> StoredDefaults {
        let Some(conn) = self.conn.as_ref() else {
            return StoredDefaults::default();
        };
        let result = conn.query_row(
            "SELECT agent_kind, claude_model, pi_provider, pi_model, agy_model, thinking, \
             permissions, worktree, branch_prefix FROM defaults WHERE id = 1",
            [],
            |row| {
                let claude_model: Option<String> = row.get("claude_model")?;
                let pi_provider: Option<String> = row.get("pi_provider")?;
                let pi_model: Option<String> = row.get("pi_model")?;
                let agy_model: Option<String> = row.get("agy_model")?;
                let thinking = thinking_from_str(&row.get::<_, String>("thinking")?);
                let agent = match row.get::<_, String>("agent_kind")?.as_str() {
                    "pi" => StoredAgent::Pi {
                        provider: pi_provider.unwrap_or_default(),
                        model: pi_model.unwrap_or_default(),
                        thinking,
                    },
                    "agy" => StoredAgent::Antigravity {
                        model: agy_model.unwrap_or_default(),
                        thinking,
                    },
                    _ => StoredAgent::Claude {
                        model: claude_model
                            .map(|alias| ClaudeModel::from(alias.as_str()))
                            .unwrap_or(ClaudeModel::Sonnet),
                        thinking,
                    },
                };
                Ok(StoredDefaults {
                    agent,
                    permissions: Permissions::parse(&row.get::<_, String>("permissions")?),
                    worktree: row.get::<_, i64>("worktree")? != 0,
                    branch_prefix: row.get("branch_prefix")?,
                })
            },
        );
        match result {
            Ok(defaults) => defaults,
            Err(err) => {
                // No row yet, or one that cannot be read: the built-in
                // defaults, never a hard failure.
                if err != rusqlite::Error::QueryReturnedNoRows {
                    Self::report("load defaults", &err);
                }
                StoredDefaults::default()
            }
        }
    }

    /// Remembers the settings new conversations start with.
    pub fn save_defaults(&self, defaults: &StoredDefaults) {
        let Some(conn) = self.conn.as_ref() else {
            return;
        };
        let (claude_model, pi_provider, pi_model, agy_model) = match &defaults.agent {
            StoredAgent::Claude { model, .. } => {
                (Some(model.cli_arg().to_string()), None, None, None)
            }
            StoredAgent::Pi {
                provider, model, ..
            } => (None, Some(provider.clone()), Some(model.clone()), None),
            StoredAgent::Antigravity { model, .. } => (None, None, None, Some(model.clone())),
        };
        let result = conn.execute(
            "INSERT INTO defaults \
             (id, agent_kind, claude_model, pi_provider, pi_model, agy_model, thinking, \
              permissions, worktree, branch_prefix) \
             VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9) \
             ON CONFLICT(id) DO UPDATE SET \
                 agent_kind = excluded.agent_kind, \
                 claude_model = excluded.claude_model, \
                 pi_provider = excluded.pi_provider, \
                 pi_model = excluded.pi_model, \
                 agy_model = excluded.agy_model, \
                 thinking = excluded.thinking, \
                 permissions = excluded.permissions, \
                 worktree = excluded.worktree, \
                 branch_prefix = excluded.branch_prefix",
            params![
                defaults.agent.agent_kind(),
                claude_model,
                pi_provider,
                pi_model,
                agy_model,
                thinking_to_str(defaults.agent.thinking()),
                defaults.permissions.as_str(),
                i64::from(defaults.worktree),
                defaults.branch_prefix.as_str(),
            ],
        );
        if let Err(err) = result {
            Self::report("save defaults", &err);
        }
    }

    /// Appends one message block to a conversation's history and marks
    /// the conversation as the most recently active.
    pub fn insert_message(
        &self,
        conversation_id: i64,
        role: StoredRole,
        kind: StoredMessageKind,
        text: &str,
    ) {
        let Some(conn) = self.conn.as_ref() else {
            return;
        };
        let result = conn.execute(
            "INSERT INTO messages (conversation_id, role, kind, text) \
             VALUES (?1, ?2, ?3, ?4)",
            params![conversation_id, role.as_str(), kind.as_str(), text],
        );
        if let Err(err) = result {
            Self::report("insert message", &err);
            return;
        }
        self.touch_conversation(conversation_id);
    }

    /// Forgets a conversation and its messages.
    pub fn delete_conversation(&self, id: i64) {
        let Some(conn) = self.conn.as_ref() else {
            return;
        };
        if let Err(err) = conn.execute("DELETE FROM conversations WHERE id = ?1", params![id]) {
            Self::report("delete conversation", &err);
        }
    }

    /// Forgets a project with all its conversations and messages.
    pub fn delete_project(&self, id: i64) {
        let Some(conn) = self.conn.as_ref() else {
            return;
        };
        if let Err(err) = conn.execute("DELETE FROM projects WHERE id = ?1", params![id]) {
            Self::report("delete project", &err);
        }
    }

    /// Logs a failed write. The app keeps running; the change is simply not
    /// persisted.
    fn report(what: &str, err: &rusqlite::Error) {
        eprintln!("store: {what} failed: {err}");
    }
}

/// Brings an existing database up to [`SCHEMA_VERSION`], creating it from
/// scratch when empty. Each step only ever adds to the schema; a future
/// version bumps [`SCHEMA_VERSION`] and appends its migration here.
fn migrate(conn: &Connection) -> rusqlite::Result<()> {
    let version: i64 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if version < 1 {
        conn.execute_batch(SCHEMA_V1)?;
    }
    if version < 2 {
        conn.execute_batch(SCHEMA_V2)?;
    }
    if version < 3 {
        conn.execute_batch(SCHEMA_V3)?;
    }
    if version < 4 {
        conn.execute_batch(SCHEMA_V4)?;
    }
    if version < 5 {
        conn.execute_batch(SCHEMA_V5)?;
    }
    if version < 6 {
        conn.execute_batch(SCHEMA_V6)?;
    }
    if version < 7 {
        conn.execute_batch(SCHEMA_V7)?;
    }
    if version < 8 {
        conn.execute_batch(SCHEMA_V8)?;
    }
    if version < 9 {
        conn.execute_batch(SCHEMA_V9)?;
    }
    if version < 10 {
        conn.execute_batch(SCHEMA_V10)?;
    }
    if version < SCHEMA_VERSION {
        conn.execute_batch(&format!("PRAGMA user_version = {SCHEMA_VERSION}"))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fixed session id, so the round-trip test can assert the exact
    /// string survives a restart.
    const SESSION_ID: &str = "0f1e2d3c-4b5a-9876-fedc-ba9876543210";

    fn temp_store(name: &str) -> (Store, PathBuf) {
        let dir =
            std::env::temp_dir().join(format!("multicoder-store-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("store.db");
        let store = Store::open_at(&path);
        (store, path)
    }

    #[test]
    fn projects_conversations_and_messages_round_trip() {
        let (store, path) = temp_store("round-trip");
        let project_id = store
            .insert_project(Path::new("/tmp/code/app"))
            .expect("project stored");
        let agent = StoredAgent::Claude {
            model: ClaudeModel::Opus,
            thinking: ThinkingEffort::High,
        };
        let conversation = store
            .insert_conversation(project_id, "New conversation", &agent)
            .expect("conversation stored");
        store.insert_message(
            conversation,
            StoredRole::User,
            StoredMessageKind::Text,
            "hello",
        );
        store.insert_message(
            conversation,
            StoredRole::Assistant,
            StoredMessageKind::Thinking,
            "The user greeted me; answer briefly.",
        );
        store.insert_message(
            conversation,
            StoredRole::Assistant,
            StoredMessageKind::Text,
            "hi there",
        );
        store.rename_conversation(conversation, "hello");
        store.set_conversation_worktree(
            conversation,
            Some(StoredWorktree {
                path: PathBuf::from("/tmp/wt/app"),
                branch: "multicoder/conversation-1".to_string(),
                source: "checkout".to_string(),
            }),
        );
        store.set_conversation_agent(
            conversation,
            &StoredAgent::Pi {
                provider: "omlx".into(),
                model: "some-model".into(),
                thinking: ThinkingEffort::Off,
            },
        );
        store.set_conversation_agent_session(conversation, SESSION_ID);
        store.set_conversation_permissions(conversation, Permissions::FullAccess);
        store.set_project_expanded(project_id, false);

        // Reopen the same file, the way a restart would.
        let store = Store::open_at(&path);
        let projects = store.load_projects();
        assert_eq!(projects.len(), 1);
        let project = &projects[0];
        assert_eq!(project.id, project_id);
        assert_eq!(project.path, PathBuf::from("/tmp/code/app"));
        assert!(!project.expanded);
        assert_eq!(project.conversations.len(), 1);

        let stored = &project.conversations[0];
        // The row id survives the restart, so later updates still find it.
        assert_eq!(stored.id, conversation);
        assert_eq!(stored.title, "hello");
        // The agent update replaces the one from creation.
        assert_eq!(
            stored.agent,
            StoredAgent::Pi {
                provider: "omlx".into(),
                model: "some-model".into(),
                thinking: ThinkingEffort::Off,
            }
        );
        // The CLI session id survives, so the next start resumes it.
        assert_eq!(stored.agent_session_id.as_deref(), Some(SESSION_ID));
        assert_eq!(stored.permissions, Permissions::FullAccess);
        assert_eq!(
            stored.worktree,
            Some(StoredWorktree {
                path: PathBuf::from("/tmp/wt/app"),
                branch: "multicoder/conversation-1".to_string(),
                source: "checkout".to_string(),
            })
        );
        assert_eq!(
            stored.messages,
            vec![
                StoredMessage {
                    role: StoredRole::User,
                    kind: StoredMessageKind::Text,
                    text: "hello".into(),
                },
                StoredMessage {
                    role: StoredRole::Assistant,
                    kind: StoredMessageKind::Thinking,
                    text: "The user greeted me; answer briefly.".into(),
                },
                StoredMessage {
                    role: StoredRole::Assistant,
                    kind: StoredMessageKind::Text,
                    text: "hi there".into(),
                },
            ]
        );

        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[test]
    fn v1_database_migrates_to_current() {
        // A database written before the session-id column existed: opening
        // it with this build must add the column and keep the data, or an
        // upgrade would lose every stored conversation.
        let dir =
            std::env::temp_dir().join(format!("multicoder-store-migrate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("store.db");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(SCHEMA_V1).unwrap();
            conn.execute_batch("PRAGMA user_version = 1").unwrap();
            conn.execute("INSERT INTO projects (path) VALUES ('/tmp/code/app')", [])
                .unwrap();
            conn.execute(
                "INSERT INTO conversations (project_id, title, agent_kind, thinking, updated_at) \
                 VALUES (1, 'old conversation', 'claude', 'off', 0)",
                [],
            )
            .unwrap();
        }

        let store = Store::open_at(&path);
        let projects = store.load_projects();
        assert_eq!(projects.len(), 1);
        let conversation = &projects[0].conversations[0];
        assert_eq!(conversation.title, "old conversation");
        // The migrated column reads as empty until the next start fills it.
        assert_eq!(conversation.agent_session_id, None);
        // Conversations from before the edit switch become supervised.
        assert_eq!(conversation.permissions, Permissions::Supervised);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn v3_edit_switch_migrates_to_permission_modes() {
        // An edit switch that was on keeps allowing edits; one that was off
        // asks before every change, the closest match to read-only.
        let dir = std::env::temp_dir().join(format!(
            "multicoder-store-migrate-v3-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("store.db");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(SCHEMA_V1).unwrap();
            conn.execute_batch(SCHEMA_V2).unwrap();
            conn.execute_batch(SCHEMA_V3).unwrap();
            conn.execute_batch("PRAGMA user_version = 3").unwrap();
            conn.execute("INSERT INTO projects (path) VALUES ('/tmp/code/app')", [])
                .unwrap();
            conn.execute(
                "INSERT INTO conversations \
                 (project_id, title, agent_kind, thinking, updated_at, allow_edits) \
                 VALUES (1, 'editing', 'claude', 'off', 1, 1), (1, 'reading', 'claude', 'off', 0, 0)",
                [],
            )
            .unwrap();
        }

        let store = Store::open_at(&path);
        let conversations = &store.load_projects()[0].conversations;
        let mode = |title: &str| {
            conversations
                .iter()
                .find(|conversation| conversation.title == title)
                .unwrap()
                .permissions
        };
        assert_eq!(mode("editing"), Permissions::AllowEdits);
        assert_eq!(mode("reading"), Permissions::Supervised);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn legacy_combined_messages_load_as_ordered_blocks() {
        // A database written before blocks were stored separately: a row
        // carrying thinking with its reply must load as the thinking
        // block followed by the reply, the order the pair rendered in.
        let dir = std::env::temp_dir().join(format!(
            "multicoder-store-migrate-v7-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("store.db");
        {
            let conn = Connection::open(&path).unwrap();
            for schema in [
                SCHEMA_V1, SCHEMA_V2, SCHEMA_V3, SCHEMA_V4, SCHEMA_V5, SCHEMA_V6,
            ] {
                conn.execute_batch(schema).unwrap();
            }
            conn.execute_batch("PRAGMA user_version = 6").unwrap();
            conn.execute("INSERT INTO projects (path) VALUES ('/tmp/code/app')", [])
                .unwrap();
            conn.execute(
                "INSERT INTO conversations (project_id, title, agent_kind, thinking, updated_at) \
                 VALUES (1, 'old conversation', 'claude', 'off', 0)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO messages (conversation_id, role, text, thinking) \
                 VALUES (1, 'user', 'the prompt', NULL), \
                        (1, 'assistant', 'the reply', 'the thought')",
                [],
            )
            .unwrap();
        }

        let store = Store::open_at(&path);
        let messages = &store.load_projects()[0].conversations[0].messages;
        assert_eq!(
            messages,
            &vec![
                StoredMessage {
                    role: StoredRole::User,
                    kind: StoredMessageKind::Text,
                    text: "the prompt".into(),
                },
                StoredMessage {
                    role: StoredRole::Assistant,
                    kind: StoredMessageKind::Thinking,
                    text: "the thought".into(),
                },
                StoredMessage {
                    role: StoredRole::Assistant,
                    kind: StoredMessageKind::Text,
                    text: "the reply".into(),
                },
            ]
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn conversations_load_most_recently_active_first() {
        let (store, path) = temp_store("ordering");
        let project_id = store
            .insert_project(Path::new("/tmp/code/app"))
            .expect("project stored");
        let agent = StoredAgent::Claude {
            model: ClaudeModel::Sonnet,
            thinking: ThinkingEffort::Off,
        };
        let older = store
            .insert_conversation(project_id, "older", &agent)
            .expect("conversation stored");
        // Cross the SQL clock's millisecond boundary so the touch below is
        // unambiguously newer than the inserts.
        std::thread::sleep(std::time::Duration::from_millis(5));
        let newer = store
            .insert_conversation(project_id, "newer", &agent)
            .expect("conversation stored");

        let order = |store: &Store| {
            store.load_projects()[0]
                .conversations
                .iter()
                .map(|conversation| conversation.id)
                .collect::<Vec<_>>()
        };
        // Fresh conversations sort newest first.
        assert_eq!(order(&store), vec![newer, older]);

        // Touching the older one makes it the most recent, the way sending
        // a prompt moves its conversation to the top of the sidebar.
        std::thread::sleep(std::time::Duration::from_millis(5));
        store.touch_conversation(older);
        assert_eq!(order(&store), vec![older, newer]);

        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[test]
    fn deletes_cascade_to_conversations_and_messages() {
        let (store, path) = temp_store("delete");
        let agent = StoredAgent::Claude {
            model: ClaudeModel::Sonnet,
            thinking: ThinkingEffort::Off,
        };
        let kept = store.insert_project(Path::new("/tmp/code/kept")).unwrap();
        let gone = store.insert_project(Path::new("/tmp/code/gone")).unwrap();
        let first = store.insert_conversation(kept, "first", &agent).unwrap();
        let second = store.insert_conversation(kept, "second", &agent).unwrap();
        let other = store.insert_conversation(gone, "other", &agent).unwrap();
        for id in [first, second, other] {
            store.insert_message(id, StoredRole::User, StoredMessageKind::Text, "hello");
        }

        store.delete_conversation(first);
        store.delete_project(gone);

        let projects = store.load_projects();
        assert_eq!(projects.len(), 1);
        assert_eq!(projects[0].id, kept);
        assert_eq!(projects[0].conversations.len(), 1);
        assert_eq!(projects[0].conversations[0].id, second);
        let conn = store.conn.as_ref().unwrap();
        let messages: i64 = conn
            .query_row("SELECT COUNT(*) FROM messages", [], |row| row.get(0))
            .unwrap();
        assert_eq!(messages, 1);

        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[test]
    fn disabled_store_degrades_to_empty() {
        // A path whose parent is a regular file cannot be created; the store
        // must disable itself instead of panicking, and the app keeps
        // running without persistence.
        let dir = std::env::temp_dir().join(format!("multicoder-store-bad-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let blocker = dir.join("blocker");
        std::fs::write(&blocker, b"not a directory").unwrap();

        let store = Store::open_at(&blocker.join("store.db"));
        assert!(store.load_projects().is_empty());
        assert!(store.insert_project(Path::new("/tmp/code/app")).is_none());
        store.set_project_expanded(1, true);
        assert!(
            store
                .insert_conversation(
                    1,
                    "t",
                    &StoredAgent::Claude {
                        model: ClaudeModel::Sonnet,
                        thinking: ThinkingEffort::Off,
                    }
                )
                .is_none()
        );
        store.insert_message(1, StoredRole::User, StoredMessageKind::Text, "hello");
        store.rename_conversation(1, "t");
        store.touch_conversation(1);
        store.set_conversation_worktree(1, None);
        store.set_conversation_permissions(1, Permissions::AllowEdits);
        store.set_conversation_agent(
            1,
            &StoredAgent::Claude {
                model: ClaudeModel::Sonnet,
                thinking: ThinkingEffort::Off,
            },
        );
        assert_eq!(store.load_defaults(), StoredDefaults::default());
        store.save_defaults(&StoredDefaults::default());

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn defaults_round_trip_and_survive_a_restart() {
        let (store, path) = temp_store("defaults");
        // Nothing stored yet: the built-in defaults, Claude's floating
        // `sonnet` alias, supervised, in the project folder.
        assert_eq!(store.load_defaults(), StoredDefaults::default());

        let defaults = StoredDefaults {
            agent: StoredAgent::Pi {
                provider: "omlx".into(),
                model: "some-model".into(),
                thinking: ThinkingEffort::High,
            },
            permissions: Permissions::FullAccess,
            worktree: true,
            branch_prefix: "my-agent".to_string(),
        };
        store.save_defaults(&defaults);
        // Saving twice must replace the row, not fail on the primary key.
        store.save_defaults(&defaults);

        // Reopen the same file, the way a restart would.
        let store = Store::open_at(&path);
        assert_eq!(store.load_defaults(), defaults);

        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[test]
    fn v8_defaults_migrate_with_the_built_in_branch_prefix() {
        // A database written before the branch prefix existed: its stored
        // defaults must survive the migration, and the missing prefix reads
        // as the built-in one rather than failing the load.
        let dir = std::env::temp_dir().join(format!(
            "multicoder-store-migrate-v9-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("store.db");
        {
            let conn = Connection::open(&path).unwrap();
            for schema in [
                SCHEMA_V1, SCHEMA_V2, SCHEMA_V3, SCHEMA_V4, SCHEMA_V5, SCHEMA_V6, SCHEMA_V7,
                SCHEMA_V8,
            ] {
                conn.execute_batch(schema).unwrap();
            }
            conn.execute_batch("PRAGMA user_version = 8").unwrap();
            conn.execute(
                "INSERT INTO defaults (id, agent_kind, permissions, worktree) \
                 VALUES (1, 'claude', 'supervised', 0)",
                [],
            )
            .unwrap();
        }

        let store = Store::open_at(&path);
        let defaults = store.load_defaults();
        assert_eq!(defaults.permissions, Permissions::Supervised);
        assert_eq!(defaults.branch_prefix, DEFAULT_BRANCH_PREFIX.to_string());

        std::fs::remove_dir_all(&dir).ok();
    }
}
