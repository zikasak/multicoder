//! The questions agents ask mid-turn, and the answers the UI collects for
//! them. The backends that can ask share these types; each maps its own
//! mechanism onto them — Claude's `AskUserQuestion` tool and pi's extension
//! dialogs. Antigravity has no mid-turn ask in the protocol it speaks, so
//! its agent's questions arrive as end-of-turn text instead.

/// A question an agent asks the user mid-turn, waiting on the answer.
#[derive(Clone, Debug, PartialEq)]
pub struct QuestionRequest {
    /// The backend's id for the request; the answer echoes it.
    pub id: String,
    /// The questions, in the order the agent asked them. Claude packs up
    /// to four into one request; pi asks one at a time.
    pub questions: Vec<Question>,
}

/// One question with the choices the agent offers for it. A question
/// without options takes a free-form answer.
#[derive(Clone, Debug, PartialEq)]
pub struct Question {
    /// The question text.
    pub question: String,
    /// A short label for the question, when the agent names one.
    pub header: String,
    /// The choices the agent offers; empty for free-form answers.
    pub options: Vec<QuestionOption>,
    /// Whether several options can be picked at once.
    pub multi_select: bool,
}

/// One choice of a [`Question`].
#[derive(Clone, Debug, PartialEq)]
pub struct QuestionOption {
    /// The choice's label, shown as the answer's text.
    pub label: String,
    /// What the choice means, when the agent explains it.
    pub description: Option<String>,
}
