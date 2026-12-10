//! Built-in helpers: ephemeral workers split by context, not by job title.
//!
//! When a session has no configured direct reports (an unregistered folder, a
//! registered project without a saved team, or a team with only its lead),
//! the lead may start these helpers with the `delegate` tool. Each helper runs
//! as a separate `rydex exec` process with a fresh context, reports only to
//! the lead, cannot delegate further and never messages other helpers.
//!
//! Helper role slugs use the reserved `builtin-` prefix so a worker process can
//! resolve them without a project record and they never collide with
//! user-configured role slugs (team validation rejects the prefix).

use serde::{Deserialize, Serialize};

use crate::team::{ModelTier, Role, RoleStaffing};

/// Reserved role-slug prefix for built-in helpers.
pub const PREFIX: &str = "builtin-";

/// Characters of a helper answer returned to the lead by `wait_report`.
pub const ANSWER_LIMIT: usize = 14_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HelperKind {
    Explore,
    Review,
    Build,
}

impl HelperKind {
    pub const ALL: [Self; 3] = [Self::Explore, Self::Review, Self::Build];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Explore => "explore",
            Self::Review => "review",
            Self::Build => "build",
        }
    }

    pub fn slug(self) -> &'static str {
        match self {
            Self::Explore => "builtin-explore",
            Self::Review => "builtin-review",
            Self::Build => "builtin-build",
        }
    }

    pub fn from_slug(slug: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.slug() == slug)
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Explore => "Explore",
            Self::Review => "Review",
            Self::Build => "Build",
        }
    }

    /// Read-only helpers run in place; `build` gets its own git worktree.
    pub fn read_only(self) -> bool {
        !matches!(self, Self::Build)
    }

    /// Whether the helper's answer must cite `path:line` evidence.
    pub fn cites(self) -> bool {
        matches!(self, Self::Explore | Self::Review)
    }

    /// The synthetic role used for staffing, permissions and display.
    pub fn role(self, lead: &str) -> Role {
        let mut role = Role::new(self.slug(), self.name());
        role.reports_to = Some(lead.to_owned());
        role.read_only = self.read_only();
        role.instructions = self.instructions().to_owned();
        match self {
            // Broad searches are cheap work: cap automatic staffing at the
            // fast tier and low effort, even when no tier is mapped.
            Self::Explore => {
                role.tier = Some(ModelTier::Fast);
                role.staffing = Some(RoleStaffing {
                    max_effort: Some("low".into()),
                    ..RoleStaffing::default()
                });
            }
            // An independent review should not drop to the cheapest tier.
            Self::Review => {
                role.staffing = Some(RoleStaffing {
                    min_tier: Some(ModelTier::Everyday),
                    ..RoleStaffing::default()
                });
            }
            Self::Build => {}
        }
        role
    }

    /// Run limits for one helper process. A helper's budget is its own,
    /// independent of the lead's per-message budget, and sized for the job:
    /// a search or review reads a lot and needs many short turns.
    pub fn limits(self) -> HelperLimits {
        match self {
            Self::Explore => HelperLimits {
                seconds: 300,
                completion_budget: 32_768,
                max_turns: 24,
            },
            Self::Review => HelperLimits {
                seconds: 300,
                completion_budget: 49_152,
                max_turns: 24,
            },
            Self::Build => HelperLimits {
                seconds: 600,
                completion_budget: 49_152,
                max_turns: 30,
            },
        }
    }

    /// Helper instructions. They replace configured role instructions.
    pub fn instructions(self) -> &'static str {
        match self {
            Self::Explore => concat!(
                "Helper role: explore. The lead agent started you in a fresh, read-only context. ",
                "You see only the brief, and the lead sees only your final answer.\n",
                "- Investigate exactly what the brief asks, within its scope.\n",
                "- Locate before you read. Use grep (pattern, optional path, glob, case_insensitive, ",
                "context, max_results) to find definitions and uses; it prints `path:line: text`. Use glob ",
                "(pattern such as src/**/*.rs) to find files by name, and list_dir only to orient.\n",
                "- Then read_file with offset and limit around each hit (about 40-80 lines). It returns ",
                "numbered lines; do not read whole large files.\n",
                "- Do not edit files or run commands. Your turns are limited: stop searching as soon as ",
                "you can answer.\n",
                "- Your final answer is a compact report, not a transcript, under about 400 words unless ",
                "the brief asks for more:\n",
                "  Findings: one line each, every claim cited as path:line (for example src/app.rs:42), ",
                "taken from grep output or read_file line numbers.\n",
                "  Not checked: what you did not look at or could not confirm.\n",
                "- Do not speculate beyond the evidence; when you looked and found nothing, say so and ",
                "where you looked."
            ),
            Self::Review => concat!(
                "Helper role: review. The lead agent started you for an independent second look at a ",
                "change. You run read-only in a fresh context and see only the brief.\n",
                "- Check the change against the stated requirement by reading the code yourself. ",
                "Treat any conclusion in the brief as unverified.\n",
                "- Use grep (pattern, optional path, glob, context) to find the changed code, its callers ",
                "and its tests; it prints `path:line: text`. Then read_file with offset and limit around ",
                "each hit; it returns numbered lines. Do not read whole large files.\n",
                "- Look for correctness bugs, missed requirements, broken edge cases, security problems ",
                "and missing tests. Ignore style unless it hides a bug.\n",
                "- Do not edit files or run commands. Your turns are limited: report once you have ",
                "checked what matters.\n",
                "- Final answer, under about 400 words unless the brief asks for more: one finding per ",
                "line as `severity - path:line - problem - fix`, with severity high, medium or low, most ",
                "severe first. If nothing needs fixing, say \"No issues found.\" and list what you checked.\n",
                "- End with a Not checked line for anything you could not verify."
            ),
            Self::Build => concat!(
                "Helper role: build. The lead agent started you in your own git worktree, a separate ",
                "checkout of the project. You see only the brief, and the lead sees only your final answer.\n",
                "- Make the smallest correct change that satisfies the brief. Stay inside its scope and ",
                "leave unrelated files alone. Use grep and read_file with offset and limit to find the ",
                "code to change.\n",
                "- Run the project's tests after your change (run_check, or bash when offered) and fix ",
                "failures your change caused. Reading files cannot establish a test result.\n",
                "- Do not commit, merge or switch branches. The lead reviews and merges your worktree.\n",
                "- Final answer: Changed files (one line each), Check (the command and its result, or ",
                "that no check was available), and Open issues. Cite path:line for anything the lead ",
                "must look at."
            ),
        }
    }
}

/// Time, completion-token and turn limits for one helper process.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HelperLimits {
    pub seconds: u64,
    pub completion_budget: u32,
    pub max_turns: u64,
}

/// Whether a role slug is reserved for built-in helpers.
pub fn is_reserved(slug: &str) -> bool {
    slug.starts_with(PREFIX)
}

/// Counts distinct `path:line` citations such as `src/app.rs:42` or
/// `tests/a.rs:10-20`. A path needs a letter and a `.` or `/`, which rules out
/// times and bare numbers.
pub fn citations(text: &str) -> usize {
    let mut seen = std::collections::BTreeSet::new();
    for token in text.split(|c: char| {
        c.is_whitespace()
            || matches!(
                c,
                '`' | '(' | ')' | '[' | ']' | '"' | '\'' | ',' | ';' | '<' | '>'
            )
    }) {
        let Some((path, rest)) = token.split_once(':') else {
            continue;
        };
        let line = rest
            .chars()
            .take_while(char::is_ascii_digit)
            .collect::<String>();
        let path = path.trim_start_matches(['*', '-']);
        if !line.is_empty()
            && path.chars().any(|c| c.is_ascii_alphabetic())
            && (path.contains('.') || path.contains('/'))
            && !path.contains("//")
            && path
                .chars()
                .all(|c| c.is_alphanumeric() || matches!(c, '.' | '/' | '_' | '-' | '+' | '@'))
        {
            seen.insert(format!("{path}:{line}"));
        }
    }
    seen.len()
}

/// Caps a report answer returned to the lead. Returns the kept text and the
/// original length in characters when it was truncated.
pub fn cap_answer(answer: &str, limit: usize) -> (String, Option<usize>) {
    let total = answer.chars().count();
    if total <= limit {
        return (answer.to_owned(), None);
    }
    (answer.chars().take(limit).collect(), Some(total))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugs_round_trip_and_are_reserved() {
        for kind in HelperKind::ALL {
            assert_eq!(HelperKind::from_slug(kind.slug()), Some(kind));
            assert!(is_reserved(kind.slug()));
            let role = kind.role("assistant");
            assert_eq!(role.read_only, kind != HelperKind::Build);
            assert_eq!(role.reports_to.as_deref(), Some("assistant"));
        }
        assert_eq!(HelperKind::from_slug("explore"), None);
        assert!(!is_reserved("reviewer"));
    }

    #[test]
    fn explore_runs_fast_and_low_effort_and_review_does_not() {
        use crate::projects::{StaffingGoal, StaffingMode};
        use crate::team::{StaffingRequest, choose_staffing};
        let staff = |kind: HelperKind, requested: Option<&str>, tiers: &[ModelTier]| {
            choose_staffing(
                &kind.role("assistant"),
                StaffingRequest {
                    project_mode: StaffingMode::Auto,
                    goal: StaffingGoal::Balanced,
                    task: "Map the parser entry points",
                    requested_tier: None,
                    requested_effort: requested,
                    available_tiers: tiers,
                    fallback_effort: "low",
                },
            )
        };
        // No tier mappings (a single local model): effort still follows the job.
        assert_eq!(staff(HelperKind::Explore, None, &[]).effort, "low");
        assert_eq!(staff(HelperKind::Explore, Some("high"), &[]).effort, "low");
        let mapped = [ModelTier::Fast, ModelTier::Everyday, ModelTier::Deep];
        let explore = staff(HelperKind::Explore, None, &mapped);
        assert_eq!(
            (explore.tier, explore.effort.as_str()),
            (Some(ModelTier::Fast), "low")
        );
        assert_eq!(staff(HelperKind::Review, None, &mapped).effort, "medium");
    }

    #[test]
    fn helper_limits_fit_the_job_and_instructions_name_the_search_tools() {
        for kind in [HelperKind::Explore, HelperKind::Review] {
            let limits = kind.limits();
            assert!(limits.completion_budget >= 32_768 && limits.seconds >= 300);
            assert!(limits.max_turns >= 20);
            let text = kind.instructions();
            for tool in [
                "grep",
                "read_file with offset and limit",
                "path:line",
                "400 words",
            ] {
                assert!(text.contains(tool), "{kind:?} instructions lack {tool}");
            }
        }
    }

    #[test]
    fn citations_count_distinct_file_lines_only() {
        let answer = "Findings:\n- `src/app.rs:42` builds the plan\n- src/app.rs:42 again\n\
            - (tests/run.rs:10-20) covers it\n- Cargo.toml:3\nAt 12:30 see http://example.com:80 and 10.0.0.1:8080";
        assert_eq!(citations(answer), 3);
        assert_eq!(citations("No issues found."), 0);
    }

    #[test]
    fn answers_are_capped_by_characters() {
        let (kept, total) = cap_answer("ééééé", 3);
        assert_eq!(kept, "ééé");
        assert_eq!(total, Some(5));
        assert_eq!(cap_answer("short", 10), ("short".into(), None));
    }
}
