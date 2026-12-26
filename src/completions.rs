//! What a shell offers when the user presses Tab after `kestrel`. The shell scripts are short, and ask
//! Kestrel itself each time, so they stay right after an update and know the user's own models.

use clap::builder::PossibleValue;
use clap::{Arg, Command, CommandFactory, ValueEnum};

/// The first argument of a call from one of the scripts. After it come what is being typed, with a dot
/// in front as some shells leave out what is empty, and the words before that.
pub const ASKED: &str = "__complete";

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
#[non_exhaustive]
pub enum Shell {
    Bash,
    Zsh,
    Fish,
    Powershell,
}

const BASH: &str = r#"_kestrel() {
    local line="${COMP_LINE:0:COMP_POINT}" words=() current="" found="" name
    read -ra words <<< "$line"
    case "$line" in
        *[[:space:]]) ;;
        *) current="${words[${#words[@]}-1]}"; unset "words[${#words[@]}-1]" ;;
    esac
    # Bash starts a new word at each of these, and only wants what comes after the last one.
    local before="${current%"${current##*[:=]}"}"
    COMPREPLY=()
    while IFS=$'\t' read -r name _; do
        [ -n "$name" ] && COMPREPLY+=("${name#"$before"}")
    done < <(kestrel __complete ".$current" "${words[@]:1}" 2>/dev/null)
}
complete -o bashdefault -o default -F _kestrel kestrel
"#;

const ZSH: &str = r#"#compdef kestrel
_kestrel() {
    local -a found
    local name about
    while IFS=$'\t' read -r name about; do
        found+=("${name//:/\\:}:$about")
    done < <(kestrel __complete ".${words[CURRENT]}" "${(@)words[2,CURRENT-1]}" 2>/dev/null)
    if (( ${#found} )); then
        _describe kestrel found
    else
        _files
    fi
}
if [ "$funcstack[1]" = _kestrel ]; then
    _kestrel "$@"
else
    (( $+functions[compdef] )) || { autoload -Uz compinit && compinit -i; }
    compdef _kestrel kestrel
fi
"#;

const FISH: &str = r#"function __kestrel_complete
    set -l before (commandline -opc)
    set -l found (kestrel __complete .(commandline -ct) $before[2..-1] 2>/dev/null)
    if test (count $found) -gt 0
        printf '%s\n' $found
    else
        __fish_complete_path (commandline -ct)
    end
end
complete -c kestrel -f -a '(__kestrel_complete)'
"#;

const POWERSHELL: &str = r#"Register-ArgumentCompleter -Native -CommandName kestrel -ScriptBlock {
    param($current, $line, $position)
    $before = @($line.CommandElements | Select-Object -Skip 1 |
        Where-Object { $_.Extent.EndOffset -lt $position } | ForEach-Object { $_.ToString() })
    kestrel __complete ".$current" @before 2>$null | ForEach-Object {
        $name, $about = $_ -split "`t", 2
        if (-not $about) { $about = $name }
        [System.Management.Automation.CompletionResult]::new($name, $name, 'ParameterValue', $about)
    }
}
"#;

/// What the shell has to run for this.
pub fn script(shell: Shell) -> &'static str {
    match shell {
        Shell::Bash => BASH,
        Shell::Zsh => ZSH,
        Shell::Fish => FISH,
        Shell::Powershell => POWERSHELL,
    }
}

/// Names that only the user's settings know.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Names {
    Models,
    McpServers,
}

/// A name, and what it is.
type Found = Vec<(String, String)>;

/// What could come next, one in each line, with a tab before what it means. Nothing means that the
/// shell should offer files.
pub fn answer(asked: &[String], names: impl Fn(Names) -> Found) -> String {
    let (current, before) = match asked.split_first() {
        Some((current, before)) => (current.strip_prefix('.').unwrap_or(current), before),
        None => ("", asked),
    };
    let mut lines = String::new();
    for (name, about) in candidates(before, current, names) {
        // A shell puts these into the line of the user. One with a space or a sign that means
        // something to a shell could do more than that.
        let is_plain = |c: char| c.is_alphanumeric() || "-_./:@+=".contains(c);
        if name.is_empty() || !name.starts_with(current) || !name.chars().all(is_plain) {
            continue;
        }
        let about = about.lines().next().unwrap_or_default();
        let about: String = about
            .chars()
            .filter(|c| !c.is_control())
            .take(100)
            .collect();
        lines.push_str(&format!("{name}\t{about}\n"));
    }
    lines
}

fn candidates(before: &[String], current: &str, names: impl Fn(Names) -> Found) -> Found {
    let mut root = crate::cli::Cli::command();
    root.build();
    let mut command = &root;
    let mut path: Vec<&str> = Vec::new();
    let mut place = 0;
    let mut words = before.iter();
    let mut waiting: Option<&Arg> = None;
    while let Some(word) = words.next() {
        if word == "--" {
            return Vec::new(); // What comes now is a command of its own.
        }
        if word.len() > 1 && word.starts_with('-') {
            if !word.contains('=') {
                waiting = flag(command, word).filter(|arg| arg.get_action().takes_values());
                if waiting.is_some() && words.next().is_some() {
                    waiting = None;
                }
            }
        } else if let Some(inner) = command.find_subcommand(word).filter(|_| place == 0) {
            command = inner;
            path.push(inner.get_name());
        } else {
            place += 1;
        }
    }

    if let Some(arg) = waiting {
        return values(arg, &path, &names);
    }
    if let Some((name, _)) = current
        .split_once('=')
        .filter(|(name, _)| name.starts_with("--"))
    {
        let found = flag(command, name).map(|arg| values(arg, &path, &names));
        let found = found.unwrap_or_default().into_iter();
        return found
            .map(|(value, about)| (format!("{name}={value}"), about))
            .collect();
    }
    if current.starts_with('-') {
        let args = command.get_arguments().filter(|arg| !arg.is_hide_set());
        let args =
            args.filter_map(|arg| Some((format!("--{}", arg.get_long()?), help(arg.get_help()))));
        return args.collect();
    }
    let mut found: Found = Vec::new();
    if place == 0 {
        let inner = command
            .get_subcommands()
            .filter(|inner| !inner.is_hide_set());
        found.extend(inner.map(|inner| (inner.get_name().to_string(), help(inner.get_about()))));
    }
    if let Some(arg) = command.get_positionals().nth(place) {
        found.extend(values(arg, &path, &names));
    }
    found
}

fn help(text: Option<&clap::builder::StyledStr>) -> String {
    text.map(ToString::to_string).unwrap_or_default()
}

fn flag<'a>(command: &'a Command, word: &str) -> Option<&'a Arg> {
    let long = word.strip_prefix("--");
    let short = word.chars().nth(1);
    let is_it = |arg: &&Arg| match long {
        Some(long) => {
            let other = arg.get_all_aliases().unwrap_or_default();
            arg.get_long() == Some(long) || other.contains(&long)
        }
        None => arg.get_short() == short,
    };
    command.get_arguments().find(is_it)
}

fn values(arg: &Arg, path: &[&str], names: impl Fn(Names) -> Found) -> Found {
    let fixed: Vec<PossibleValue> = arg.get_possible_values();
    if !fixed.is_empty() {
        let shown = fixed.iter().filter(|value| !value.is_hide_set());
        let shown = shown.map(|value| (value.get_name().to_string(), help(value.get_help())));
        return shown.collect();
    }
    match (path, arg.get_id().as_str()) {
        (_, "model" | "planner_model" | "fast_model" | "fallback_models" | "models") => {
            names(Names::Models)
        }
        (["models"], "spec") => names(Names::Models),
        (["mcp", "login" | "logout" | "remove"], "name") => names(Names::McpServers),
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(which: Names) -> Found {
        let all: &[&str] = match which {
            Names::Models => &["ollama/qwen4:35b", "openai/gpt-6", "mine", "bad $(touch x)"],
            Names::McpServers => &["notion", "files"],
        };
        all.iter()
            .map(|name| (name.to_string(), "About\nit".into()))
            .collect()
    }

    fn ask(line: &str) -> Vec<String> {
        let mut words: Vec<String> = line.split(' ').map(Into::into).collect();
        let current = format!(".{}", words.pop().unwrap());
        words.insert(0, current);
        let answer = answer(&words, names);
        answer
            .lines()
            .map(|line| line.split('\t').next().unwrap().to_string())
            .collect()
    }

    #[test]
    fn commands_flags_and_values_are_offered() {
        assert_eq!(ask("mc"), ["mcp"]);
        assert!(ask("").contains(&"run".to_string()));
        assert!(!ask("").iter().any(|name| name.starts_with('_')));
        assert_eq!(ask("--sandb"), ["--sandbox"]);
        assert_eq!(ask("run --sch"), ["--schema"]);
        // Flags of the main command work after the others too.
        assert_eq!(ask("run --thinking-b"), ["--thinking-budget"]);
        assert_eq!(ask("--mode read"), ["read-only"]);
        assert_eq!(ask("--mode=read"), ["--mode=read-only"]);
        assert_eq!(ask("--mode read-only mcp log"), ["login", "logout"]);
        assert_eq!(ask("completions z"), ["zsh"]);
    }

    #[test]
    fn names_from_the_settings_are_offered() {
        assert_eq!(
            ask("--model "),
            ["ollama/qwen4:35b", "openai/gpt-6", "mine"]
        );
        assert_eq!(ask("-m m"), ["mine"]);
        assert_eq!(ask("mcp login n"), ["notion"]);
        assert_eq!(ask("mcp login notion --tok"), ["--token"]);
        // A prompt, a file and another program are left to the shell.
        for line in ["run ", "run x --schema ", "mcp add a -- np"] {
            assert!(ask(line).is_empty(), "{line}");
        }
        assert!(answer(&[], names).contains("tui\t"));
    }
}
