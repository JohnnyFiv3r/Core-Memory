//! Match and extract: one question asked of each of many stored statements.
//!
//! A model reads each statement as it is stored and answers of it alone: by
//! yes or no (match), or with the words of it that give the answer
//! (extract).
//! What it answers picks rows for a caller that asked. It is no fact about
//! the statement and no relationship between two, and nothing else the
//! engine says of a statement is taken from it.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::ids::BeadId;

/// Longest question, in bytes.
pub const MATCH_MAX_QUESTION_BYTES: usize = 2_000;
/// Most statements one request may name.
pub const MATCH_MAX_STATEMENTS: usize = 1_000;

/// A question, and the statements to ask it of.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MatchRequest {
    /// What to ask of each statement, so that yes or no answers it, as in
    /// `Does it say why a supplier was dropped?`
    pub question: String,
    /// The statements, by ID: at most 1,000, and at most what the engine's
    /// `matcher.max_statements` allows. One named twice is asked once.
    #[schemars(length(max = MATCH_MAX_STATEMENTS))]
    pub statements: Vec<BeadId>,
    /// The scopes the statements may be of. Without it, every scope the
    /// caller may recall from. One of another scope is not read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scopes: Option<Vec<String>>,
}

/// What a model answered of one statement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MatchReply {
    Yes,
    No,
    /// It read the statement and could not say. This is not a no.
    Unsure,
}

impl MatchReply {
    pub const ALL: [MatchReply; 3] = [MatchReply::Yes, MatchReply::No, MatchReply::Unsure];

    pub fn as_str(self) -> &'static str {
        match self {
            MatchReply::Yes => "yes",
            MatchReply::No => "no",
            MatchReply::Unsure => "unsure",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|reply| reply.as_str() == name)
    }
}

/// Why a statement has no answer. It was not read, which is not a no.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum MatchUnread {
    /// Its scope does not allow the model's destination, or is not active.
    NotAllowed,
    /// There is nothing to read: no such statement is stored in the scopes
    /// that were asked, or it is a tool call no model has described yet.
    NothingToRead,
    /// What the model may be asked in a day is spent.
    OverBudget,
    /// The model did not answer. Asked again, it may.
    ModelUnavailable,
    /// The model would not read it, or it did not fit.
    ModelRefused,
    /// The model's reply gave no answer for it, or gave words as its own
    /// that are not in it. Asked again, it may.
    ReplyInvalid,
    /// The model cannot be used until whoever runs the engine has looked at
    /// its binding: a key turned down, say, or a certificate not trusted.
    ModelMisconfigured,
}

impl MatchUnread {
    pub fn as_str(self) -> &'static str {
        match self {
            MatchUnread::NotAllowed => "not_allowed",
            MatchUnread::NothingToRead => "nothing_to_read",
            MatchUnread::OverBudget => "over_budget",
            MatchUnread::ModelUnavailable => "model_unavailable",
            MatchUnread::ModelRefused => "model_refused",
            MatchUnread::ReplyInvalid => "reply_invalid",
            MatchUnread::ModelMisconfigured => "model_misconfigured",
        }
    }
}

/// One statement's answer: a reply, or why there is none. Exactly one of
/// the two is there.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct MatchedStatement {
    pub statement_id: BeadId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<MatchReply>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unread: Option<MatchUnread>,
}

/// Statements that were not read, for one reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct MatchUnreadCount {
    pub why: MatchUnread,
    pub statements: u32,
}

/// What asking one question came to, in numbers. `yes`, `no`, `unsure` and
/// the counts of `unread` add up to `statements`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct MatchTally {
    /// Different statements the question was asked of.
    pub statements: u32,
    pub yes: u32,
    pub no: u32,
    pub unsure: u32,
    /// Those with no answer, by why.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unread: Vec<MatchUnreadCount>,
    /// Of the answers, those the engine had from the same question asked
    /// before. They cost nothing.
    pub reused: u32,
    /// Model calls made.
    pub calls: u32,
    /// Tokens the provider counted for those calls.
    pub input_tokens: u64,
    pub output_tokens: u64,
}

impl MatchTally {
    /// Statements with no answer, whatever the reason.
    pub fn unread_in_all(&self) -> u32 {
        self.unread
            .iter()
            .fold(0, |sum, group| sum.saturating_add(group.statements))
    }
}

/// What asking for the words that answer a question came to, in numbers.
/// `found`, `none` and the counts of `unread` add up to `statements`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ExtractTally {
    /// Different statements the question was asked of.
    pub statements: u32,
    /// Those that give an answer, in words of their own.
    pub found: u32,
    /// Those a model read and found no answer in.
    pub none: u32,
    /// Those with no reading, by why.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unread: Vec<MatchUnreadCount>,
    /// Of the readings, those the engine had from the same question asked
    /// before. They cost nothing.
    pub reused: u32,
    /// Model calls made.
    pub calls: u32,
    /// Tokens the provider counted for those calls.
    pub input_tokens: u64,
    pub output_tokens: u64,
}

/// Each statement's answer, in the order they were named, and the sums.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct MatchAnswer {
    pub statements: Vec<MatchedStatement>,
    pub tally: MatchTally,
}
