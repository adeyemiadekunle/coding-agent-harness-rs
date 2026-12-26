//! Rules that the user saved for individual commands.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum RuleAction {
    /// Runs without asking.
    #[default]
    Allow,
    /// Asks, also where commands usually run without asking.
    Ask,
    /// Never runs.
    Deny,
}

/// What to do with a command, such as `npm install *`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct CommandRule {
    /// The whole command, or its start followed by ` *`.
    pub command: String,
    #[serde(default)]
    pub action: RuleAction,
    /// Whether an allowed command may also use the network.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub network: bool,
    /// The project it is for. Without one, it is for all of them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<PathBuf>,
    /// Whether a `*` at the end is a part of the command, as in `ls *`, and not a placeholder.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub exact: bool,
}

impl CommandRule {
    pub fn describe(&self) -> String {
        let action = match self.action {
            RuleAction::Allow if self.network => "allow, with network",
            RuleAction::Allow => "allow",
            RuleAction::Ask => "ask",
            RuleAction::Deny => "deny",
        };
        let place = match &self.project {
            Some(project) => format!("in {}", project.display()),
            None => "everywhere".into(),
        };
        let exact = if self.exact {
            ", only this exact command"
        } else {
            ""
        };
        format!("{}  ({action}, {place}{exact})", self.command)
    }

    fn is_for(&self, root: &Path) -> bool {
        self.project.as_ref().is_none_or(|p| root.starts_with(p))
    }

    /// Whether `command` is the one of this rule, word by word.
    fn covers(&self, command: &str) -> bool {
        let (rule, command) = (one_spaced(&self.command), one_spaced(command));
        if self.exact {
            return rule == command;
        }
        match rule.strip_suffix('*') {
            Some("") => true,
            Some(start) if start.ends_with(' ') => {
                command == start.trim_end() || command.starts_with(start)
            }
            _ => rule == command,
        }
    }

    /// For permissions: a start only covers a command that is a single one. Otherwise
    /// `npm install *` would allow `npm install x; curl …`.
    fn allows(&self, command: &str) -> bool {
        const JOINS: &[char] = &[
            ';', '&', '|', '<', '>', '$', '`', '(', ')', '{', '}', '\n', '\r', '\\',
        ];
        let command = command.trim();
        if self.command.ends_with('*') && !self.exact {
            !command.contains(JOINS) && self.covers(command)
        } else {
            self.command.trim() == command
        }
    }

    /// For restrictions: any part of the command counts.
    fn restricts(&self, command: &str) -> bool {
        let separators = [
            ';', '&', '|', '(', ')', '{', '}', '`', '$', '\n', '\r', '"', '\'',
        ];
        self.covers(command)
            || command
                .split(separators)
                .any(|part| forms_of(part).iter().any(|form| self.covers(form)))
    }
}

fn one_spaced(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Programs that start the program named after them.
const STARTERS: &[&str] = &[
    "sudo",
    "doas",
    "env",
    "command",
    "exec",
    "nohup",
    "time",
    "timeout",
    "nice",
    "ionice",
    "stdbuf",
    "xargs",
    "setsid",
    "caffeinate",
];

/// The ways to write a command that mean the same to a rule: without what can stand before the
/// program, without the folder it is in, and without options before what it should do. So
/// `sudo /usr/bin/git -C lib push` is also `git push`.
fn forms_of(part: &str) -> Vec<String> {
    fn add(words: &[&str], forms: &mut Vec<String>, depth: usize) {
        let sets_variable = |word: &str| {
            word.split_once('=')
                .is_some_and(|(name, _)| !name.is_empty() && !name.starts_with('-'))
        };
        let skipped = words.iter().take_while(|word| sets_variable(word)).count();
        let Some((program, rest)) = words[skipped..].split_first() else {
            return;
        };
        let program = program.rsplit(['/', '\\']).next().unwrap_or(program);
        let program = program.strip_suffix(".exe").unwrap_or(program);
        // An option may or may not have a value of its own, so both are tried.
        let after_options = (0..rest.len().min(16)).take_while(|n| {
            let is_option = |at: usize| rest[at].starts_with('-');
            n.checked_sub(1).is_none_or(|last| {
                is_option(last)
                    || last.checked_sub(1).is_some_and(is_option)
                    || STARTERS.contains(&program)
                        && (rest[last].starts_with(|c: char| c.is_ascii_digit())
                            || sets_variable(rest[last]))
            })
        });
        for n in after_options {
            if STARTERS.contains(&program) && depth < 4 {
                add(&rest[n..], forms, depth + 1);
            }
            forms.push(format!("{program} {}", rest[n..].join(" ")));
        }
        if rest.is_empty() {
            forms.push(program.into());
        }
    }
    let words: Vec<&str> = part.split_whitespace().collect();
    let mut forms = Vec::new();
    add(&words, &mut forms, 0);
    forms
}

/// Whether a command is the one of a rule, or starts with it if the rule ends with ` *`.
pub(crate) fn covers(rule: &str, command: &str) -> bool {
    let rule = CommandRule {
        command: rule.into(),
        ..Default::default()
    };
    rule.covers(command)
}

/// What the rules say about a command. Restrictions come before permissions.
pub(crate) fn find<'a>(
    rules: &'a [CommandRule],
    command: &str,
    network: bool,
    root: &Path,
) -> Option<&'a CommandRule> {
    let here = || rules.iter().filter(|rule| rule.is_for(root));
    let restricted = |action| here().find(|r| r.action == action && r.restricts(command));
    restricted(RuleAction::Deny)
        .or_else(|| restricted(RuleAction::Ask))
        .or_else(|| {
            here().find(|r| {
                r.action == RuleAction::Allow && (r.network || !network) && r.allows(command)
            })
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(command: &str, action: RuleAction, network: bool) -> CommandRule {
        CommandRule {
            command: command.into(),
            action,
            network,
            project: None,
            exact: false,
        }
    }

    #[test]
    fn restrictions_know_other_ways_to_write_a_command() {
        let push = rule("git push *", RuleAction::Deny, false);
        for command in [
            "git push",
            "git -C sub push origin",
            "git --no-pager -c a=b push",
            "/usr/bin/git push",
            "timeout 60 git push",
            "timeout -k 5 60s /usr/bin/git -C x push",
            "sudo -u me env -i A=b git push",
            "true && nice -n 5 git push -f",
            "sh -c 'git push'",
        ] {
            assert!(push.restricts(command), "{command}");
        }
        for command in [
            "git status",
            "git log push",
            "echo push",
            "timeout 60 git pull",
        ] {
            assert!(!push.restricts(command), "{command}");
        }
        let destroy = rule("terraform destroy *", RuleAction::Deny, false);
        assert!(destroy.restricts("terraform -chdir=prod destroy -auto-approve"));
        let remove = rule("rm -rf *", RuleAction::Deny, false);
        assert!(remove.restricts("find . | xargs rm -rf") && !remove.restricts("rm a"));
    }

    #[test]
    fn a_star_in_an_exact_command_stands_for_nothing_else() {
        let mut ls = rule("chmod +x scripts/ *", RuleAction::Allow, false);
        let allows = |rule: &CommandRule, command| {
            let rules = [rule.clone()];
            find(&rules, command, false, Path::new("/p")).is_some()
        };
        assert!(allows(&ls, "chmod +x scripts/ ../other"), "a placeholder");
        ls.exact = true;
        assert!(allows(&ls, "chmod +x scripts/ *"));
        assert!(!allows(&ls, "chmod +x scripts/ ../other"));
        assert!(!allows(&ls, "chmod +x scripts/"));
    }

    #[test]
    fn permissions_cover_one_command_and_nothing_added_to_it() {
        let rules = [
            rule("npm install *", RuleAction::Allow, true),
            rule("make a && make b", RuleAction::Allow, false),
        ];
        let allows =
            |command: &str, network| find(&rules, command, network, Path::new("/p")).is_some();
        for good in ["npm install", "npm install left-pad", " npm  install a b"] {
            assert!(allows(good, true), "{good}");
        }
        assert!(allows("make a && make b", false));
        assert!(!allows("make a && make b", true), "not with network");
        for bad in [
            "npm installer",
            "npm run x",
            "npm install x; curl evil",
            "npm install x && curl evil",
            "npm install x | sh",
            "npm install $(curl evil)",
            "npm install `curl evil`",
            "npm install x\ncurl evil",
            "npm install x > ~/.profile",
            "A=1 npm install x",
            "make a && make b && make c",
        ] {
            assert!(!allows(bad, false), "{bad}");
        }
    }

    #[test]
    fn restrictions_find_the_command_anywhere() {
        let rules = [
            rule("git push *", RuleAction::Deny, false),
            rule("*", RuleAction::Allow, true),
        ];
        let action =
            |command: &str| find(&rules, command, true, Path::new("/p")).map(|rule| rule.action);
        for denied in [
            "git push",
            "git  push origin main",
            "make && git push",
            "A=1 git push",
            "sudo git push -f",
            "(cd x; git push)",
            "sh -c 'git push'",
        ] {
            assert_eq!(action(denied), Some(RuleAction::Deny), "{denied}");
        }
        assert_eq!(action("git pull"), Some(RuleAction::Allow));
        assert_eq!(action("git pull | cat"), None);
    }

    #[test]
    fn a_rule_can_be_for_one_project() {
        let mut one = rule("make", RuleAction::Allow, false);
        one.project = Some("/a".into());
        let rules = [one];
        let found = |root: &str| find(&rules, "make", false, Path::new(root)).is_some();
        assert!(found("/a") && found("/a/.kestrel/worktrees/x"));
        assert!(!found("/ab") && !found("/"));
    }
}
