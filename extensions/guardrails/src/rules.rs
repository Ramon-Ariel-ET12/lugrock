//! Decisions, rule matching and the verdict accumulator.
//!
//! A decision is one of three values and they have a fixed order:
//! `allow < ask < deny`. Everything in this crate is built from that order:
//!
//! * Any `deny` from any source (a mode effect, a user rule, the fixed floor)
//!   wins over everything else. Nothing can lift it — not an allow rule, not a
//!   session grant, not a user approval.
//! * An `ask` wins over an `allow` unless an explicit **allow rule** matches the
//!   same thing. That is the only carve-out: a user may write
//!   `commands: allow: [git fetch]` to stop being asked for it, but no rule can
//!   approve a `deny`.
//! * With nothing deciding, the tool's default applies; the shipped default is
//!   `deny` for a tool no analyzer understands.
//!
//! Command rules match *resolved words*, not the raw command text: the analyzer
//! has already split the request into simple commands and removed quoting, so
//! `"git" "status"` and `git status` are the same component. A rule is a prefix
//! of the words, exactly, or — when it ends in `*` — a prefix followed by
//! anything. There is no other wildcard, and a rule never applies to a compound
//! command as a whole: every component must be allowed on its own.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::glob;

/// The three permission outcomes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, Hash)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    /// Execute.
    Allow,
    /// Ask the user first.
    Ask,
    /// Refuse.
    Deny,
}

impl Decision {
    /// Parses `allow`, `ask` or `deny`.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "allow" | "always" | "yes" => Some(Self::Allow),
            "ask" | "confirm" | "prompt" => Some(Self::Ask),
            "deny" | "never" | "no" | "block" => Some(Self::Deny),
            _ => None,
        }
    }

    /// The name used in configuration and in the transcript.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::Ask => "ask",
            Self::Deny => "deny",
        }
    }

    /// The stricter of two decisions.
    #[must_use]
    pub fn strictest(self, other: Self) -> Self {
        if other > self { other } else { self }
    }
}

impl std::fmt::Display for Decision {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One thing a request does, as the analyzer sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    /// Reads this path.
    Read(PathBuf),
    /// Creates, modifies or deletes this path.
    Write {
        /// The path affected.
        path: PathBuf,
        /// True when the path is removed rather than written.
        delete: bool,
        /// True when a delete is recursive (`rm -r`, `rm -rf`).
        recursive: bool,
    },
    /// Reaches the network.
    Network {
        /// What was recognised (`curl`, `git push`, …).
        what: String,
    },
    /// Runs code: a build, a test, an interpreter, a script.
    Code {
        /// What was recognised.
        what: String,
    },
    /// Could not be resolved statically (an unknown program, `eval`, a payload
    /// from stdin).
    Unknown {
        /// Why it could not be resolved.
        what: String,
    },
    /// Raises privilege.
    Privilege {
        /// The program or construct that does it.
        what: String,
    },
    /// The command could not be parsed at all.
    Unparseable {
        /// The parser's message.
        what: String,
    },
    /// Prints the process environment.
    ///
    /// With a constructed child environment this cannot expose a secret, but a
    /// command that prints its environment and then encodes it leaves no shape
    /// for the output filter to catch, so the mode decides: the shipped `auto`
    /// asks, `plan` refuses.
    Environment {
        /// What prints it and, when the command says so, the variable.
        what: String,
    },
}

impl Effect {
    /// The path an effect touches, when it touches one.
    #[must_use]
    pub fn path(&self) -> Option<&Path> {
        match self {
            Self::Read(path) | Self::Write { path, .. } => Some(path),
            Self::Network { .. }
            | Self::Code { .. }
            | Self::Unknown { .. }
            | Self::Privilege { .. }
            | Self::Unparseable { .. }
            | Self::Environment { .. } => None,
        }
    }
}

/// One reason a request is restricted, with the rule that produced it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    /// The decision this finding asks for.
    pub decision: Decision,
    /// Stable name of the boundary or rule (`write.outside`, `path.**/.env`).
    pub rule: String,
    /// One line for the user and the model.
    pub detail: String,
}

impl Finding {
    /// A finding for a boundary the engine enforced itself.
    #[must_use]
    pub fn new(decision: Decision, rule: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            decision,
            rule: rule.into(),
            detail: detail.into(),
        }
    }
}

/// The strictest finding of each decision, accumulated across every rule source.
#[derive(Debug, Clone, Default)]
pub struct Verdict {
    /// The strictest deny seen.
    pub deny: Option<Finding>,
    /// The strictest ask seen.
    pub ask: Option<Finding>,
    /// The first allow rule that matched.
    pub allow: Option<Finding>,
}

impl Verdict {
    /// Records a finding, keeping the strictest of each decision.
    pub fn record(&mut self, finding: Finding) {
        let slot = match finding.decision {
            Decision::Deny => &mut self.deny,
            Decision::Ask => &mut self.ask,
            Decision::Allow => &mut self.allow,
        };
        if slot.is_none() {
            *slot = Some(finding);
        }
    }

    /// Merges another verdict's findings into this one.
    pub fn merge(&mut self, other: &Self) {
        for finding in [&other.deny, &other.ask, &other.allow]
            .into_iter()
            .flatten()
        {
            self.record(finding.clone());
        }
    }

    /// The decision this verdict resolves to, and the finding that decides it.
    ///
    /// `deny` beats everything, an `ask` loses only to an explicit allow rule,
    /// and an `allow` in the absence of anything stricter is a plain allow.
    #[must_use]
    pub fn resolve(&self) -> Option<&Finding> {
        if let Some(deny) = &self.deny {
            return Some(deny);
        }
        if let Some(ask) = &self.ask {
            return match &self.allow {
                Some(allow) => Some(allow),
                None => Some(ask),
            };
        }
        self.allow.as_ref()
    }

    /// True when an explicit allow rule matched (used for the ask carve-out).
    #[must_use]
    pub fn allowed(&self) -> bool {
        self.allow.is_some()
    }

    /// True when any finding is a deny.
    #[must_use]
    pub fn denied(&self) -> bool {
        self.deny.is_some()
    }

    /// The decision, or `Allow` when nothing matched.
    #[must_use]
    pub fn decision(&self) -> Decision {
        self.resolve()
            .map_or(Decision::Allow, |finding| finding.decision)
    }

    /// A short reason for the resolved decision.
    #[must_use]
    pub fn reason(&self) -> String {
        self.resolve()
            .map_or_else(|| "allowed".to_string(), |finding| finding.detail.clone())
    }
}

/// What a rule applies to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuleSubject {
    /// Every call of this tool, whatever its arguments.
    Tool,
    /// A path effect (read, write or delete) on a matching path.
    Path(String),
    /// A simple command whose resolved words start with this prefix.
    Command(String),
}

/// One user rule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rule {
    /// What the rule applies to.
    pub subject: RuleSubject,
    /// What it decides.
    pub decision: Decision,
    /// Tool the rule is for, when it is scoped to one.
    pub tool: Option<String>,
    /// Where the rule came from, for the transcript.
    pub source: String,
}

impl Rule {
    /// Stable label for a finding produced by this rule.
    #[must_use]
    pub fn label(&self) -> String {
        match &self.subject {
            RuleSubject::Tool => format!("tool.{}", self.tool.as_deref().unwrap_or("*")),
            RuleSubject::Path(pattern) => format!("path.{pattern}"),
            RuleSubject::Command(prefix) => format!("command.{prefix}"),
        }
    }

    fn scoped_to(&self, tool: &str) -> bool {
        self.tool
            .as_deref()
            .is_none_or(|name| name == tool || name == "*")
    }

    /// True when this rule matches one simple command of `tool`'s request.
    #[must_use]
    pub fn matches_command(&self, tool: &str, argv: &[String]) -> bool {
        if !self.scoped_to(tool) {
            return false;
        }
        match &self.subject {
            RuleSubject::Tool => true,
            RuleSubject::Command(prefix) => command_prefix_matches(prefix, argv),
            RuleSubject::Path(_) => false,
        }
    }

    /// True when this rule matches a path touched by `tool`'s request.
    #[must_use]
    pub fn matches_path(&self, tool: &str, path: &Path) -> bool {
        if !self.scoped_to(tool) {
            return false;
        }
        match &self.subject {
            // A tool-wide rule is applied once per call by `decide_tool`; matching
            // it again per path would double count it.
            RuleSubject::Tool | RuleSubject::Command(_) => false,
            RuleSubject::Path(pattern) => glob::matches(pattern, path),
        }
    }

    /// The finding this rule produces.
    #[must_use]
    pub fn finding(&self, detail: impl Into<String>) -> Finding {
        Finding::new(self.decision, self.label(), detail)
    }
}

/// Prefix matching for a command rule.
///
/// `git status` matches exactly `git status`; `git status *` matches it with any
/// arguments after it; `*` alone matches everything. argv[0] is compared by
/// basename so `/bin/rm` is caught by a `rm` rule.
fn command_prefix_matches(pattern: &str, argv: &[String]) -> bool {
    let mut words: Vec<&str> = pattern.split_whitespace().collect();
    if argv.is_empty() {
        return words.is_empty();
    }
    let wildcard = words.last() == Some(&"*");
    if wildcard {
        words.pop();
    }
    let mut argv = argv.to_vec();
    if let Some(first) = argv.first_mut() {
        let basename = Path::new(first.as_str())
            .file_name()
            .map(|name| name.to_string_lossy().to_string());
        if let Some(basename) = basename {
            *first = basename;
        }
    }
    if argv.len() < words.len() {
        return false;
    }
    if !wildcard && argv.len() != words.len() {
        return false;
    }
    argv.iter()
        .zip(words.iter())
        .all(|(word, pattern)| word == pattern)
}

/// The user rules from every configuration source.
#[derive(Debug, Clone, Default)]
pub struct RuleSet {
    /// Rules in load order (user first, then workspace).
    pub rules: Vec<Rule>,
}

impl RuleSet {
    /// Adds one rule.
    pub fn push(&mut self, rule: Rule) {
        self.rules.push(rule);
    }

    /// True when no rule is configured.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    /// Records the decisions of every tool-scoped rule for `tool`.
    pub fn decide_tool(&self, tool: &str, verdict: &mut Verdict) {
        for rule in &self.rules {
            if rule.scoped_to(tool) && matches!(rule.subject, RuleSubject::Tool) {
                verdict.record(rule.finding(format!(
                    "a `{tool}` rule in {} says {}",
                    rule.source, rule.decision
                )));
            }
        }
    }

    /// Records the decisions of every command rule that matches `argv`.
    pub fn decide_command(&self, tool: &str, argv: &[String], verdict: &mut Verdict) {
        let rendered = argv.join(" ");
        for rule in &self.rules {
            if matches!(rule.subject, RuleSubject::Command(_)) && rule.matches_command(tool, argv) {
                verdict.record(rule.finding(format!(
                    "`{rendered}` matches `{}` ({}): {}",
                    rule.label(),
                    rule.source,
                    rule.decision
                )));
            }
        }
    }

    /// Records the decisions of every path rule that matches `path`.
    pub fn decide_path(&self, tool: &str, path: &Path, verdict: &mut Verdict) {
        for rule in &self.rules {
            if matches!(rule.subject, RuleSubject::Path(_)) && rule.matches_path(tool, path) {
                verdict.record(rule.finding(format!(
                    "{} matches `{}` ({}): {}",
                    path.display(),
                    rule.label(),
                    rule.source,
                    rule.decision
                )));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(pattern: &str, decision: Decision) -> Rule {
        Rule {
            subject: RuleSubject::Command(pattern.to_string()),
            decision,
            tool: Some("bash".into()),
            source: "test".into(),
        }
    }

    fn argv(words: &[&str]) -> Vec<String> {
        words.iter().map(|word| (*word).to_string()).collect()
    }

    #[test]
    fn deny_beats_ask_beats_allow() {
        assert_eq!(Decision::Allow.strictest(Decision::Deny), Decision::Deny);
        assert_eq!(Decision::Ask.strictest(Decision::Allow), Decision::Ask);
        assert_eq!(Decision::Deny.strictest(Decision::Ask), Decision::Deny);
        assert!(Decision::Deny > Decision::Ask);
    }

    #[test]
    fn an_allow_rule_never_lifts_a_deny_but_lifts_an_ask() {
        let mut verdict = Verdict::default();
        verdict.record(Finding::new(Decision::Deny, "floor", "sensitive file"));
        verdict.record(Finding::new(
            Decision::Allow,
            "command.git status",
            "allowed",
        ));
        assert_eq!(verdict.decision(), Decision::Deny);

        let mut ask = Verdict::default();
        ask.record(Finding::new(Decision::Ask, "network", "network access"));
        assert_eq!(ask.decision(), Decision::Ask);
        assert!(!ask.allowed());
        ask.record(Finding::new(
            Decision::Allow,
            "command.git fetch",
            "allowed",
        ));
        assert_eq!(
            ask.decision(),
            Decision::Allow,
            "an explicit allow rule carves out of an ask"
        );
    }

    #[test]
    fn command_rules_match_exact_prefixes_and_a_trailing_wildcard() {
        let exact = rule("git status", Decision::Allow);
        assert!(exact.matches_command("bash", &argv(&["git", "status"])));
        assert!(!exact.matches_command("bash", &argv(&["git", "status", "-s"])));

        let prefix = rule("git status *", Decision::Allow);
        assert!(prefix.matches_command("bash", &argv(&["git", "status"])));
        assert!(prefix.matches_command("bash", &argv(&["git", "status", "-s"])));
        assert!(!prefix.matches_command("bash", &argv(&["git", "statusx"])));
        assert!(!prefix.matches_command("bash", &argv(&["git"])));

        let any = rule("cargo *", Decision::Ask);
        assert!(any.matches_command("bash", &argv(&["cargo", "test", "--all"])));
        assert!(!any.matches_command("bash", &argv(&["npm", "test"])));
    }

    #[test]
    fn a_rule_is_scoped_to_its_tool_and_compares_the_basename() {
        let rm = rule("rm *", Decision::Deny);
        assert!(rm.matches_command("bash", &argv(&["/bin/rm", "-rf", "/"])));
        assert!(!rm.matches_command("write", &argv(&["rm", "-rf", "/"])));
        let tool_wide = Rule {
            subject: RuleSubject::Tool,
            decision: Decision::Deny,
            tool: Some("bash".into()),
            source: "test".into(),
        };
        assert!(tool_wide.matches_command("bash", &argv(&["ls"])));
        assert!(!tool_wide.matches_path("bash", Path::new("/tmp/x")));
    }

    #[test]
    fn a_compound_command_is_matched_by_component_not_by_text() {
        // The analyzer hands each component to `decide_command`; a rule can never
        // see "git status; rm -rf /" as one string.
        let set = RuleSet {
            rules: vec![rule("git status", Decision::Allow)],
        };
        let mut verdict = Verdict::default();
        set.decide_command("bash", &argv(&["git", "status"]), &mut verdict);
        set.decide_command("bash", &argv(&["rm", "-rf", "/"]), &mut verdict);
        assert!(verdict.allowed());
        assert!(!verdict.denied());
    }

    #[test]
    fn path_rules_use_globs_after_the_caller_normalizes() {
        let set = RuleSet {
            rules: vec![Rule {
                subject: RuleSubject::Path("/work/build/**".into()),
                decision: Decision::Allow,
                tool: None,
                source: "test".into(),
            }],
        };
        let mut verdict = Verdict::default();
        set.decide_path("bash", Path::new("/work/build/target/x"), &mut verdict);
        assert!(verdict.allowed());
        let mut other = Verdict::default();
        set.decide_path("bash", Path::new("/work/src/main.rs"), &mut other);
        assert!(!other.allowed());
    }
}
