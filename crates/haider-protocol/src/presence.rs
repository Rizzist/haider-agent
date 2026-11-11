//! Shared identity and human-facing labels for computer-use presence.

use crate::activity::ActivityKind;
use serde::{Deserialize, Serialize};

/// What is being controlled. Each surface owns its indicator and acknowledgements.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PresenceSurface {
    Screen,
    Phone,
    Browser,
}

impl PresenceSurface {
    #[must_use]
    pub const fn badge_label(self) -> &'static str {
        match self {
            Self::Screen => "Haider is controlling this screen",
            Self::Phone => "Haider is controlling your phone",
            Self::Browser => "Haider is controlling this browser",
        }
    }

    /// The activity badge when a named subagent drives this surface.
    #[must_use]
    pub fn actor_label(self, actor: &str, emoji: bool) -> String {
        let (kind, object) = match self {
            Self::Screen => (ActivityKind::Computer, "your screen"),
            Self::Phone => (ActivityKind::Mobile, "your phone"),
            Self::Browser => (ActivityKind::Web, "this browser"),
        };
        if emoji {
            format!("{} {actor} is using {object}", kind.emoji())
        } else {
            format!("{actor} is using {object}")
        }
    }

    #[must_use]
    pub const fn noun(self) -> &'static str {
        match self {
            Self::Screen => "screen",
            Self::Phone => "phone",
            Self::Browser => "browser",
        }
    }
}
