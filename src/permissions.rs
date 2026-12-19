//! A conversation's permission mode, and the tool approvals it asks the user
//! for. Both agent backends share these types; each maps the mode onto its
//! own CLI's mechanism.

use serde_json::Value;

/// How much the agent may do without asking. Reads never need approval.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Permissions {
    /// Every tool call except reads waits for the user's approval.
    #[default]
    Supervised,
    /// File edits run unasked; every other non-read tool call waits for approval.
    AllowEdits,
    /// Everything runs unasked.
    FullAccess,
}

impl Permissions {
    pub const ALL: [Self; 3] = [Self::Supervised, Self::AllowEdits, Self::FullAccess];

    pub fn label(self) -> &'static str {
        match self {
            Self::Supervised => "Supervised",
            Self::AllowEdits => "Allow edits",
            Self::FullAccess => "Full access",
        }
    }

    /// The mode as the store writes it.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Supervised => "supervised",
            Self::AllowEdits => "edits",
            Self::FullAccess => "full",
        }
    }

    /// Unknown values fall back to the most restrictive mode.
    pub fn parse(text: &str) -> Self {
        match text {
            "edits" => Self::AllowEdits,
            "full" => Self::FullAccess,
            _ => Self::Supervised,
        }
    }
}

/// A tool call the agent is waiting on the user to allow or deny.
#[derive(Clone, Debug, PartialEq)]
pub struct ApprovalRequest {
    /// The backend's id for the request; the answer echoes it.
    pub id: String,
    /// What the agent wants to do, in a few words.
    pub title: String,
    /// The call's details: a command, a path, or the raw arguments.
    pub detail: String,
}

/// The longest detail an approval shows; tool inputs can be whole files.
const DETAIL_MAX_CHARS: usize = 2000;

/// A readable summary of a tool call's input: the field a reviewer cares
/// about when the tool has one, the arguments as JSON otherwise.
pub fn describe_input(input: &Value) -> String {
    const KEYS: [&str; 7] = [
        "command",
        "file_path",
        "path",
        "notebook_path",
        "url",
        "pattern",
        "question",
    ];
    let detail = KEYS
        .iter()
        .find_map(|key| input.get(key).and_then(Value::as_str))
        .map(str::to_string)
        .unwrap_or_else(|| serde_json::to_string_pretty(input).unwrap_or_default());
    truncate(&detail)
}

/// A readable summary of an Antigravity tool call's arguments: the field a
/// reviewer cares about when the tool has one, the arguments as JSON
/// otherwise. Antigravity names its argument fields capitalized.
pub fn describe_tool_args(input: &Value) -> String {
    const KEYS: [&str; 5] = ["CommandLine", "Path", "Url", "Query", "Pattern"];
    let detail = KEYS
        .iter()
        .find_map(|key| input.get(*key).and_then(Value::as_str))
        .map(str::to_string)
        .unwrap_or_else(|| serde_json::to_string_pretty(input).unwrap_or_default());
    truncate(&detail)
}

pub fn truncate(text: &str) -> String {
    if text.chars().count() > DETAIL_MAX_CHARS {
        let cut: String = text.chars().take(DETAIL_MAX_CHARS).collect();
        format!("{cut}…")
    } else {
        text.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn stored_modes_round_trip_and_unknown_falls_back_to_supervised() {
        for mode in Permissions::ALL {
            assert_eq!(Permissions::parse(mode.as_str()), mode);
        }
        assert_eq!(Permissions::parse("bogus"), Permissions::Supervised);
    }

    #[test]
    fn describe_input_prefers_the_meaningful_field() {
        assert_eq!(
            describe_input(&json!({"command": "rm -rf target", "description": "clean"})),
            "rm -rf target"
        );
        assert_eq!(
            describe_input(&json!({"file_path": "/tmp/a.rs", "content": "fn main() {}"})),
            "/tmp/a.rs"
        );
        assert!(describe_input(&json!({"query": "x"})).contains("\"query\""));
    }

    #[test]
    fn describe_tool_args_prefers_the_meaningful_field() {
        assert_eq!(
            describe_tool_args(&json!({"CommandLine": "npm test", "WaitMsBeforeAsync": 5000})),
            "npm test"
        );
        assert_eq!(
            describe_tool_args(&json!({"Content": "hello", "Path": "/tmp/notes.txt"})),
            "/tmp/notes.txt"
        );
        assert!(describe_tool_args(&json!({"other": 1})).contains("other"));
    }
}
