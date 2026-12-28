//! Which files of a build context an image build uses, from its Dockerfile and `.dockerignore`.
//!
//! The build only gets the files found here, so a file missed here breaks the build; it's
//! never used unseen. What can't be worked out from the text counts as the whole context.

use std::collections::BTreeMap;

/// The instructions that read nothing from the build context.
const NO_FILES: [&str; 14] = [
    "ARG",
    "CMD",
    "ENTRYPOINT",
    "ENV",
    "EXPOSE",
    "FROM",
    "HEALTHCHECK",
    "LABEL",
    "MAINTAINER",
    "SHELL",
    "STOPSIGNAL",
    "USER",
    "VOLUME",
    "WORKDIR",
];

/// The paths `dockerfile`, built with build arguments `args`, uses from its context: the sources
/// of its `COPY`, `ADD` and `RUN --mount=type=bind`. Empty if it uses none.
pub(crate) fn sources(dockerfile: &str, args: &BTreeMap<String, String>) -> Vec<Glob> {
    // It names another Dockerfile syntax.
    if args.contains_key("BUILDKIT_SYNTAX") {
        return vec![Glob::everything()];
    }
    find_sources(dockerfile).unwrap_or_else(|| vec![Glob::everything()])
}

/// [`sources`], or `None` if they can't be worked out.
fn find_sources(dockerfile: &str) -> Option<Vec<Glob>> {
    let text = dockerfile.trim_start_matches('\u{feff}');
    let escape = escape_character(text)?;
    let mut found = Vec::new();
    let mut lines = text.lines();
    while let Some(instruction) = next_instruction(&mut lines, escape) {
        let (name, rest) = instruction.split_once(char::is_whitespace).unwrap_or((&instruction, ""));
        let name = name.to_ascii_uppercase();
        if NO_FILES.contains(&name.as_str()) {
            continue;
        }
        if !["COPY", "ADD", "RUN"].contains(&name.as_str()) {
            return None;
        }
        skip_heredocs(rest, &mut lines)?;
        let mut rest = rest.trim();
        let mut flags = Vec::new();
        while rest.starts_with("--") {
            let (flag, after) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
            flags.push(flag);
            rest = after.trim_start();
        }
        if name == "RUN" {
            for mount in flags.iter().filter_map(|f| f.strip_prefix("--mount=")) {
                found.extend(mount_source(mount)?);
            }
        } else if !flags.iter().any(|f| f.starts_with("--from=")) {
            let mut paths: Vec<String> = serde_json::from_str(rest).unwrap_or_else(|_| {
                rest.split_whitespace().filter(|w| heredoc(w).is_none()).map(String::from).collect()
            });
            // The last one is the destination.
            paths.pop();
            for path in paths.iter().filter(|p| !p.contains("://")) {
                found.push(source(path)?);
            }
        }
    }
    Some(found)
}

/// The line continuation character of Dockerfile `text`, from the directives it starts with, or
/// `None` if they ask for another syntax.
fn escape_character(text: &str) -> Option<char> {
    let mut escape = '\\';
    for (i, line) in text.lines().enumerate() {
        if i == 0 && line.starts_with("#!") {
            continue;
        }
        let Some((key, value)) = line.trim().strip_prefix('#').and_then(|l| l.split_once('=')) else { break };
        match (key.trim().to_ascii_lowercase().as_str(), value.trim()) {
            ("syntax", value) => {
                let image = value.strip_prefix("docker.io/").unwrap_or(value);
                let version = image.strip_prefix("docker/dockerfile")?;
                if !version.is_empty() && !version.starts_with([':', '@']) {
                    return None;
                }
            }
            ("escape", "`") => escape = '`',
            ("escape", "\\") | ("check", _) => {}
            _ => break,
        }
    }
    Some(escape)
}

/// The next instruction, with its continuation lines joined and comments left out.
fn next_instruction(lines: &mut std::str::Lines, escape: char) -> Option<String> {
    let mut instruction = String::new();
    for line in lines {
        if line.trim().is_empty() || line.trim_start().starts_with('#') {
            continue;
        }
        let line = line.trim_end();
        match line.strip_suffix(escape).filter(|l| !l.ends_with(escape)) {
            Some(line) => instruction += line,
            None => {
                instruction += line;
                return Some(instruction.trim_start().to_string());
            }
        }
    }
    let rest = instruction.trim_start();
    (!rest.is_empty()).then(|| rest.to_string())
}

/// The name of the heredoc `word` starts (`<<EOF`, `<<-"EOF"`), if it does.
fn heredoc(word: &str) -> Option<String> {
    let name = word.trim_start_matches(|c: char| c.is_ascii_digit()).strip_prefix("<<")?;
    let name = name.strip_prefix('-').unwrap_or(name).replace(['"', '\''], "");
    (!name.is_empty() && !name.contains('<')).then_some(name)
}

/// Skips the heredocs `instruction` starts, or returns `None` if one doesn't end.
fn skip_heredocs(instruction: &str, lines: &mut std::str::Lines) -> Option<()> {
    for name in instruction.split_whitespace().filter_map(heredoc) {
        lines.find(|line| line.trim_start_matches('\t') == name)?;
    }
    Some(())
}

/// What `--mount=<mount>` uses from the context, if anything, or `None` if that's unclear.
fn mount_source(mount: &str) -> Option<Option<Glob>> {
    if mount.contains(['"', '\'', '$']) {
        return None;
    }
    let (mut kind, mut path) = ("bind", "");
    for option in mount.split(',') {
        let (key, value) = option.split_once('=').unwrap_or((option, ""));
        match key.trim().to_ascii_lowercase().as_str() {
            "type" => kind = value,
            "source" | "src" => path = value,
            "from" => return Some(None),
            _ => {}
        }
    }
    if kind == "bind" {
        source(path).map(Some)
    } else {
        Some(None)
    }
}

/// The files source `path` names, or `None` if it has variables, quotes or escapes.
fn source(path: &str) -> Option<Glob> {
    if path.contains(['$', '"', '\'', '\\']) {
        return None;
    }
    let path = clean(path);
    // Windows ignores case, so the build may too.
    Some(if path.is_empty() { Glob::everything() } else { Glob::new(&path, true) })
}

/// `path` relative to the context: `./a//b/../c` → `a/c`.
fn clean(path: &str) -> String {
    let mut parts = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    parts.join("/")
}

/// A `.dockerignore`: the last pattern matching a path decides.
#[derive(Debug, Default)]
pub(crate) struct Ignore {
    /// Each pattern, and whether it's an exception (`!pattern`).
    patterns: Vec<(Glob, bool)>,
}

impl Ignore {
    pub fn parse(text: &str) -> Self {
        let lines = text.trim_start_matches('\u{feff}').lines().filter(|l| !l.starts_with('#')).map(str::trim);
        let patterns = lines
            .map(|line| line.strip_prefix('!').map_or((line, false), |p| (p.trim(), true)))
            .map(|(pattern, exception)| (clean(pattern), exception))
            .filter(|(pattern, _)| !pattern.is_empty())
            .map(|(pattern, exception)| (Glob::new(&pattern, false), exception))
            .collect();
        Self { patterns }
    }

    pub fn ignores(&self, path: &str) -> bool {
        self.patterns.iter().rev().find(|(glob, _)| glob.matches(path)).is_some_and(|(_, exception)| !exception)
    }

    /// Whether everything in folder `path` is ignored.
    pub fn ignores_all_in(&self, path: &str) -> bool {
        self.ignores(path) && !self.patterns.iter().any(|(_, exception)| *exception)
    }
}

/// A path pattern (`*`, `?`, `[a-z]`, `**`, `\x`), which also matches what's in a folder it
/// matches.
#[derive(Debug)]
pub(crate) struct Glob {
    tokens: Vec<Token>,
    ignore_case: bool,
}

#[derive(Debug)]
enum Token {
    Literal(char),
    /// `?`
    Any,
    /// `[a-z]`: whether it's negated, and the ranges.
    Class(bool, Vec<(char, char)>),
    /// `*`
    Star,
    /// `**`
    Everything,
    /// `**/`, as two tokens: this one goes on to the next, or past it.
    Folders,
    /// Goes past the next `/`, any number of times.
    ThroughSlash,
}

impl Glob {
    pub fn everything() -> Self {
        Self { tokens: vec![Token::Everything], ignore_case: false }
    }

    fn new(pattern: &str, ignore_case: bool) -> Self {
        let mut chars = pattern.chars().peekable();
        let mut tokens = Vec::new();
        while let Some(c) = chars.next() {
            match c {
                '*' if chars.next_if_eq(&'*').is_some() => {
                    while chars.next_if_eq(&'*').is_some() {}
                    if chars.next_if_eq(&'/').is_some() {
                        tokens.extend([Token::Folders, Token::ThroughSlash]);
                    } else {
                        tokens.push(Token::Everything);
                    }
                }
                '*' => tokens.push(Token::Star),
                '?' => tokens.push(Token::Any),
                '[' => {
                    let negated = chars.next_if_eq(&'^').is_some();
                    let mut ranges = Vec::new();
                    while let Some(from) = chars.next().filter(|c| *c != ']') {
                        let from = if from == '\\' { chars.next().unwrap_or(from) } else { from };
                        let to = if chars.next_if_eq(&'-').is_some() { chars.next().unwrap_or(from) } else { from };
                        ranges.push((from, to));
                    }
                    tokens.push(Token::Class(negated, ranges));
                }
                '\\' => tokens.push(Token::Literal(chars.next().unwrap_or(c))),
                c => tokens.push(Token::Literal(c)),
            }
        }
        Self { tokens, ignore_case }
    }

    /// Whether it matches file or folder `path`, or a folder that's in.
    pub fn matches(&self, path: &str) -> bool {
        self.run(path).0
    }

    /// Whether it may match something in folder `path`.
    pub fn may_match_in(&self, path: &str) -> bool {
        let (matches, goes_on) = self.run(&format!("{path}/"));
        matches || goes_on
    }

    /// Follows all the ways to match `path` at once (so no pattern is slow): whether it matches
    /// `path` or a folder it's in, and whether a longer path could match.
    fn run(&self, path: &str) -> (bool, bool) {
        let end = self.tokens.len();
        let fold = |c: char| if self.ignore_case { c.to_lowercase().next().unwrap_or(c) } else { c };
        // The tokens each way is at.
        let mut at = vec![false; end + 2];
        at[0] = true;
        let skip_optional = |at: &mut Vec<bool>| {
            for (i, token) in self.tokens.iter().enumerate().filter(|(_, t)| !matches!(t, Token::ThroughSlash)) {
                if at[i] && matches!(token, Token::Star | Token::Everything | Token::Folders) {
                    at[i + 1] = true;
                    at[i + 2] |= matches!(token, Token::Folders);
                }
            }
        };
        skip_optional(&mut at);
        for c in path.chars() {
            if c == '/' && at[end] {
                return (true, true);
            }
            let mut next = vec![false; end + 2];
            for (i, token) in self.tokens.iter().enumerate().filter(|(i, _)| at[*i]) {
                match token {
                    Token::Literal(l) => next[i + 1] |= fold(*l) == fold(c),
                    Token::Any => next[i + 1] |= c != '/',
                    Token::Class(negated, ranges) => {
                        let within = ranges.iter().any(|(from, to)| (fold(*from)..=fold(*to)).contains(&fold(c)));
                        next[i + 1] |= c != '/' && within != *negated;
                    }
                    Token::Star => next[i] |= c != '/',
                    Token::Everything => next[i] = true,
                    Token::Folders => {}
                    Token::ThroughSlash => {
                        next[i] = true;
                        next[i + 1] |= c == '/';
                    }
                }
            }
            at = next;
            skip_optional(&mut at);
        }
        (at[end], at[..end].contains(&true))
    }
}
