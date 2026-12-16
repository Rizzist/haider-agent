//! Typed failures at the tool boundary.
//!
//! Blocking variants stay machine-readable so callers can act, not parse:
//! [`ToolError::AuthorizationRequired`] names the menu to answer before
//! retrying as a fresh effect, [`ToolError::InvalidMenuAnswer`] keeps malformed
//! answers closed and retryable, [`ToolError::WorkspaceBoundary`] reports path
//! escapes, [`ToolError::PathChanged`] refuses post-authorization namespace
//! changes, [`ToolError::EditAnchor`] carries anchored replacement evidence,
//! [`ToolError::AnchorInRedactedContent`] refuses anchors on redacted content,
//! and [`ToolError::Ledger`] makes a post-apply evidence failure explicit.

use haider_protocol::ids::MenuId;
use haider_protocol::tool::ToolFileEffect;
use std::path::{Path, PathBuf};

pub type ToolResult<T> = Result<T, ToolError>;

/// An anchored edit could not identify the required number of occurrences.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FsEditAnchorMismatch {
    pub path: PathBuf,
    pub matches: usize,
    pub replace_all: bool,
    /// Bounded, informational suggestion; never used to apply a replacement.
    pub nearest_candidate: Option<String>,
}

/// Why a partial read could not authorize a mutation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PartialReadNeed {
    /// An existing-file overwrite replaces every byte.
    Overwrite,
    /// The edit's unique anchor lies past the shown text.
    AnchorBeyondShown,
    /// `replace_all` or a multi-edit call may touch unshown text.
    CompleteForMultiEdit,
}

/// A mutation needs text the session has not been shown yet. Positions use
/// the numbered `fs_read` coordinates (one-based line, one-based character
/// column of the presented line). Byte counts are present only for files
/// without redacted spans, so a refusal never measures redacted content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartialReadGap {
    pub path: PathBuf,
    pub need: PartialReadNeed,
    pub unread_from_line: usize,
    pub unread_from_column: usize,
    pub total_lines: usize,
    pub shown_bytes: Option<usize>,
    pub total_bytes: Option<usize>,
}

impl PartialReadGap {
    /// An executable continuation must omit a path the model cannot see.
    pub fn continuation_path(&self) -> Option<String> {
        (!crate::redact::model_path_masked(&self.path)).then(|| self.model_path())
    }

    fn model_path(&self) -> String {
        crate::redact::model_visible_path(&self.path)
    }
}

/// Typed failures at the tool boundary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolError {
    /// The filesystem mutation landed before a later evidence/publication
    /// failure. Preserve the original error classification and text while
    /// retaining truthful file effects for a failed tool result.
    Applied {
        source: Box<ToolError>,
        effects: Vec<ToolFileEffect>,
    },
    RefusedByLockdown {
        tool: String,
        reason: String,
    },
    LockdownQuotaExceeded {
        used: u64,
        limit: u64,
    },
    InvalidArgument {
        message: String,
    },
    PermissionDenied {
        reason: String,
    },
    AuthorizationRequired {
        menu: MenuId,
    },
    InvalidMenuAnswer {
        menu: MenuId,
        message: String,
    },
    WorkspaceBoundary {
        workspace_root: PathBuf,
        requested_path: PathBuf,
        resolved_path: Option<PathBuf>,
    },
    PathChanged {
        path: PathBuf,
        message: String,
    },
    UnreadFile {
        path: PathBuf,
    },
    StaleRead {
        path: PathBuf,
        recorded_digest: String,
        current_digest: String,
    },
    /// A partial read covers the file, but not the bytes this mutation needs.
    PartialRead(PartialReadGap),
    /// An edit anchor in a file with redacted spans matched no visible text,
    /// or matched visible text touching a redacted span (any anchor at all
    /// when the whole file is redacted). One fixed shape and text for every
    /// such refusal, whatever the anchor: it depends only on the redacted
    /// rendering, never on redacted bytes, so an edit cannot test a guess
    /// about a secret. (No nearest candidate: its choice would vary with the
    /// guess.)
    AnchorInRedactedContent {
        path: PathBuf,
        whole_file: bool,
    },
    EditAnchor(FsEditAnchorMismatch),
    Io {
        operation: &'static str,
        path: PathBuf,
        message: String,
    },
    Journal {
        message: String,
    },
    Cas {
        message: String,
    },
    Ledger {
        message: String,
    },
    Runtime {
        message: String,
    },
    Computer(crate::ComputerError),
    Mobile(crate::MobileError),
    Lifecycle {
        message: String,
    },
}

impl ToolError {
    /// Keep access checks and redaction on the resolved target, but name that
    /// target in diagnostics by the spelling the caller can actually reissue.
    pub(crate) fn with_path_spelling(self, resolved: &Path, requested: &Path) -> Self {
        let mut error = match self {
            Self::Applied { source, effects } => {
                return Self::Applied {
                    source: Box::new(source.with_path_spelling(resolved, requested)),
                    effects,
                };
            }
            error => error,
        };
        let path = match &mut error {
            Self::UnreadFile { path }
            | Self::StaleRead { path, .. }
            | Self::AnchorInRedactedContent { path, .. } => path,
            Self::PartialRead(gap) => &mut gap.path,
            Self::EditAnchor(conflict) => &mut conflict.path,
            _ => return error,
        };
        if path.as_path() == resolved {
            *path = requested.to_path_buf();
        }
        error
    }

    pub fn source_error(&self) -> &Self {
        match self {
            Self::Applied { source, .. } => source.source_error(),
            other => other,
        }
    }

    pub fn applied_effects(&self) -> &[ToolFileEffect] {
        match self {
            Self::Applied { effects, .. } => effects,
            _ => &[],
        }
    }

    pub fn with_applied_effects(self, effects: Vec<ToolFileEffect>) -> Self {
        if effects.is_empty() {
            return self;
        }
        let source = match self {
            Self::Applied { source, .. } => source,
            other => Box::new(other),
        };
        Self::Applied { source, effects }
    }

    pub fn invalid_argument(message: impl Into<String>) -> Self {
        Self::InvalidArgument {
            message: message.into(),
        }
    }

    pub fn journal(message: impl Into<String>) -> Self {
        Self::Journal {
            message: message.into(),
        }
    }

    pub fn cas(message: impl Into<String>) -> Self {
        Self::Cas {
            message: message.into(),
        }
    }

    pub fn ledger(message: impl Into<String>) -> Self {
        Self::Ledger {
            message: message.into(),
        }
    }

    pub(crate) fn io(
        operation: &'static str,
        path: impl Into<PathBuf>,
        error: impl std::fmt::Display,
    ) -> Self {
        Self::Io {
            operation,
            path: path.into(),
            message: error.to_string(),
        }
    }
}

impl std::fmt::Display for ToolError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Applied { source, .. } => std::fmt::Display::fmt(source, formatter),
            Self::RefusedByLockdown { tool, reason } => write!(
                formatter,
                "RefusedByLockdown {{ tool: {tool}, reason: {reason} }}"
            ),
            Self::LockdownQuotaExceeded { used, limit } => write!(
                formatter,
                "LockdownQuotaExceeded {{ used: {used}, limit: {limit} }}"
            ),
            Self::InvalidArgument { message } => formatter.write_str(message),
            Self::PermissionDenied { reason } => {
                write!(formatter, "effect denied by policy: {reason}")
            }
            Self::AuthorizationRequired { menu } => {
                write!(
                    formatter,
                    "effect requires authorization through menu {menu}"
                )
            }
            Self::InvalidMenuAnswer { menu, message } => {
                write!(formatter, "invalid answer for menu {menu}: {message}")
            }
            Self::WorkspaceBoundary {
                workspace_root,
                requested_path,
                resolved_path,
            } => {
                write!(
                    formatter,
                    "path {} escapes workspace root {}",
                    crate::redact::model_visible_path(requested_path),
                    crate::redact::model_visible_path(workspace_root)
                )?;
                if let Some(resolved_path) = resolved_path {
                    write!(
                        formatter,
                        " (resolved to {})",
                        crate::redact::model_visible_path(resolved_path)
                    )?;
                }
                Ok(())
            }
            Self::PathChanged { path, message } => write!(
                formatter,
                "authorized path {} changed before access: {message}",
                crate::redact::model_visible_path(path)
            ),
            Self::UnreadFile { path } => write!(
                formatter,
                "refusing to mutate unread file {}; read it before editing",
                crate::redact::model_visible_path(path)
            ),
            Self::StaleRead { path, .. } => write!(
                formatter,
                "refusing to mutate stale file {}; re-read before editing",
                crate::redact::model_visible_path(path)
            ),
            Self::PartialRead(gap) => {
                write!(
                    formatter,
                    "{} was only partly read; unread from line {} column {} through line {}",
                    gap.model_path(),
                    gap.unread_from_line,
                    gap.unread_from_column,
                    gap.total_lines
                )?;
                if let (Some(shown), Some(total)) = (gap.shown_bytes, gap.total_bytes) {
                    write!(
                        formatter,
                        " ({} of {total} bytes unread)",
                        total.saturating_sub(shown)
                    )?;
                }
                let need = match gap.need {
                    PartialReadNeed::Overwrite => {
                        "an overwrite replaces every byte, so read the rest first"
                    }
                    PartialReadNeed::AnchorBeyondShown => {
                        "the edit anchor lies in text not shown yet"
                    }
                    PartialReadNeed::CompleteForMultiEdit => {
                        "replace_all and multi-edit calls need a complete read"
                    }
                };
                write!(
                    formatter,
                    "; {need}; {}",
                    crate::file_preview::read_continuation_hint(
                        &gap.path,
                        gap.unread_from_line,
                        gap.unread_from_column,
                        None,
                    )
                )
            }

            Self::EditAnchor(conflict) => {
                write!(
                    formatter,
                    "edit anchor for {} matched {} locations; ",
                    crate::redact::model_visible_path(&conflict.path),
                    conflict.matches
                )?;
                if conflict.replace_all {
                    write!(formatter, "replace_all requires at least one match")?;
                } else {
                    write!(formatter, "expected exactly 1")?;
                }
                if conflict.matches == 0 {
                    write!(
                        formatter,
                        "; no exact byte-for-byte match (including whitespace)"
                    )?;
                    if let Some(candidate) = &conflict.nearest_candidate {
                        write!(formatter, "; {candidate}")?;
                    } else {
                        write!(formatter, "; file is empty, so no nearest candidate exists")?;
                    }
                } else {
                    write!(
                        formatter,
                        "; include more surrounding text or explicitly use replace_all"
                    )?;
                }
                Ok(())
            }
            Self::AnchorInRedactedContent { path, whole_file } => {
                let path = crate::redact::model_visible_path(path);
                if *whole_file {
                    write!(
                        formatter,
                        "every byte of {path} is redacted, so no edit anchor can match it; replace the file with fs_write and its complete new content"
                    )
                } else {
                    write!(
                        formatter,
                        "edit anchor for {path} is not in visible text clear of redacted content; anchors match only visible text that does not touch a [REDACTED:...] marker, and an anchor with no visible match is treated as naming redacted content; anchor on visible text away from the marker or replace the file with fs_write"
                    )
                }
            }
            Self::Io {
                operation,
                path,
                message,
            } => write!(
                formatter,
                "{operation} {}: {message}",
                crate::redact::model_visible_path(path)
            ),
            Self::Journal { message } => write!(formatter, "effect journal failed: {message}"),
            Self::Cas { message } => write!(formatter, "artifact storage failed: {message}"),
            Self::Ledger { message } => write!(formatter, "change ledger failed: {message}"),
            Self::Runtime { message } => write!(formatter, "tool runtime failed: {message}"),
            Self::Computer(error) => write!(formatter, "computer tool failed: {error}"),
            Self::Mobile(error) => write!(formatter, "mobile tool failed: {error}"),
            Self::Lifecycle { message } => write!(formatter, "invalid effect lifecycle: {message}"),
        }
    }
}

impl std::error::Error for ToolError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Applied { source, .. } => Some(source.as_ref()),
            _ => None,
        }
    }
}

impl From<crate::ComputerError> for ToolError {
    fn from(error: crate::ComputerError) -> Self {
        Self::Computer(error)
    }
}

impl From<crate::MobileError> for ToolError {
    fn from(error: crate::MobileError) -> Self {
        Self::Mobile(error)
    }
}
