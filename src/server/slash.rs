//! Suggest-don't-guess slash parser.
//!
//! Exact commands still dispatch. Fuzzy input that matches a mutation family
//! never executes; it only prints suggestions. This module does not call web
//! search, write memory, or spawn agentic work.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::common::edit_distance;
use crate::server::schemas::{Validate, MAX_MESSAGE_LEN};

const DISPATCH_THRESHOLD: u8 = 80;

const COMMANDS: &[&str] = &[
    "analytics",
    "help",
    "session",
    "prompt",
    "soul",
    "style",
    "memory",
    "net",
    "api",
    "model",
    "connectors",
    "registry",
    "skill",
    "skills",
    "tools",
    "web",
    "browse",
    "github",
    "agent",
    "harness",
    "goal",
    "loop",
    "tokens",
    "status",
    "users",
    "clear",
    "diag",
];

const FILLER: &[&str] = &[
    "please",
    "can",
    "you",
    "me",
    "the",
    "from",
    "this",
    "session",
    "to",
    "a",
    "an",
    "of",
    "into",
    "my",
    "just",
    "could",
    "would",
    "i",
    "i'd",
    "want",
    "like",
    "some",
    "any",
    "insights",
    "notes",
    "episodic",
    "actually",
    "really",
    "now",
    "currently",
    "using",
    "for",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SlashKind {
    Dispatch,
    Suggest,
    NotSlash,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SlashSuggestion {
    pub line: String,
    pub score: u8,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SlashParse {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub web: Option<super::web_command::WebCommand>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diag: Option<DiagCommand>,
    pub kind: SlashKind,
    pub dispatch: bool,
    pub canonical: Option<String>,
    pub command: Option<String>,
    pub sub: Option<String>,
    pub rest: String,
    pub confidence: u8,
    pub suggestions: Vec<SlashSuggestion>,
    pub notice: Option<String>,
}

impl SlashParse {
    pub fn to_json(&self) -> Value {
        json!(self)
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SlashParseRequest {
    pub line: String,
}

impl Validate for SlashParseRequest {
    fn validate(&self) -> Vec<String> {
        let n = self.line.chars().count();
        if (1..=MAX_MESSAGE_LEN).contains(&n) {
            vec![]
        } else {
            vec!["line".into()]
        }
    }
}

/// Invisible or direction-changing characters a slash line may not carry.
/// U+FEFF is whitespace to the console's JS `\s` but not to Rust, so the two
/// sides would split one line into different commands; the rest render as
/// nothing or reorder the text shown. ZWJ/ZWNJ (emoji, Persian, Indic text)
/// and LRM/RLM stay allowed: neither side splits on them.
pub(crate) fn is_hidden_format_char(c: char) -> bool {
    matches!(
        c,
        '\u{FEFF}' | '\u{200B}' | '\u{180E}' | '\u{2060}'..='\u{2064}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
    )
}

pub fn parse_line(input: &str) -> SlashParse {
    let trimmed = input.trim();
    // A leading U+FEFF is trimmed by the console but not by `str::trim`; such a
    // line is meant as a slash command and is refused below, not passed to chat.
    let bom_slash = trimmed.trim_start_matches(['\u{FEFF}', ' ']).starts_with('/');
    if trimmed.is_empty() || !(trimmed.starts_with('/') || bom_slash) {
        return SlashParse {
            web: None,
            diag: None,
            kind: SlashKind::NotSlash,
            dispatch: false,
            canonical: None,
            command: None,
            sub: None,
            rest: trimmed.to_string(),
            confidence: 0,
            suggestions: Vec::new(),
            notice: None,
        };
    }

    // Slash commands are single-line operator intent, never pasted scripts.
    // Reject separators before tokenization can normalize them into spaces.
    if input
        .chars()
        .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
    {
        return suggest_only(
            "slash commands require one line without control characters; not dispatched",
            &[],
        );
    }
    if input.chars().any(is_hidden_format_char) {
        return suggest_only(
            "slash commands cannot contain invisible or direction-changing characters (such as U+FEFF, U+200B or U+202E); retype the line; not dispatched",
            &[],
        );
    }

    let (primary, second_intent) = split_second_intent(trimmed);
    let mut parsed = parse_slash_primary(&primary);
    if let Some(other) = second_intent {
        parsed.dispatch = false;
        parsed.kind = SlashKind::Suggest;
        parsed.notice = Some("not dispatched: one command per line — send the /memory consolidate line by itself and run the search separately".into());
        if let Some(primary) = parsed
            .canonical
            .clone()
            .filter(|c| !parsed.suggestions.iter().any(|s| &s.line == c))
        {
            parsed.suggestions.insert(
                0,
                SlashSuggestion {
                    line: primary,
                    score: 60,
                },
            );
        }
        parsed.suggestions.push(SlashSuggestion { line: other, score: 50 });
    }
    parsed
}

fn split_second_intent(line: &str) -> (String, Option<String>) {
    let lower = line.to_ascii_lowercase();
    // Only the conversational consolidation form has a second-intent grammar.
    // In an exact save/search/rename command, these words belong to its data.
    if !lower.starts_with("/memory consolidate ") && !lower.starts_with("/mem consolidate ") {
        return (line.to_string(), None);
    }
    let needle = " and search ";
    if let Some(idx) = lower.find(needle) {
        if idx > 0 {
            let primary = line[..idx].trim().to_string();
            let rest = line[idx + needle.len()..].trim();
            if !primary.is_empty() && !rest.is_empty() {
                return (primary, Some(format!("/web search {rest}")));
            }
        }
    }
    (line.to_string(), None)
}

fn parse_slash_primary(line: &str) -> SlashParse {
    let body = line.trim().strip_prefix('/').unwrap_or(line);
    if body.starts_with('/') || body.starts_with(char::is_whitespace) {
        return suggest_only(
            "use one slash immediately before the command — try /help",
            &[("help", 40)],
        );
    }
    let tokens: Vec<&str> = body.split_whitespace().filter(|t| !t.is_empty()).collect();
    if tokens.is_empty() {
        return suggest_only("unknown command: / — try /help", &[("help", 40)]);
    }

    let raw_cmd = tokens[0];
    let cmd_l = raw_cmd.to_ascii_lowercase();
    if cmd_l == "net"
        && tokens.len() == 2
        && matches!(tokens[1].to_ascii_lowercase().as_str(), "help" | "--help" | "-h")
    {
        return parse_line("/help net");
    }
    if !preexisting_slash_names().contains(cmd_l.as_str()) {
        if let Some(intent) = crate::netconnect::slash::interpret(&cmd_l, &tokens[1..], &preexisting_slash_names()) {
            return net_intent(intent);
        }
    }
    if cmd_l == "diag" || DIAG_ALIASES.contains(&cmd_l.as_str()) {
        return parse_diag(&tokens[1..]);
    }
    let (cmd, aliased, cmd_score) = resolve_command(&cmd_l);
    let Some(cmd) = cmd else {
        let near = nearby_commands(&cmd_l);
        return suggest_only(&format!("unknown command: /{cmd_l} — try /help"), &near);
    };

    let after_cmd = &tokens[1..];
    if cmd != "help"
        && after_cmd.len() == 1
        && matches!(after_cmd[0].to_ascii_lowercase().as_str(), "help" | "--help" | "-h")
    {
        return parse_line(&format!("/help {cmd}"));
    }
    let (sub, args, sub_fuzzy) = resolve_sub(cmd, after_cmd);
    // `/memory search --help` asks for help, not a search for "--help". A note
    // or fact body (`/memory add --help`) stays literal text.
    if matches!(cmd, "memory" | "soul" | "agent")
        && sub
            .as_deref()
            .is_some_and(|s| !matches!(s, "add" | "save" | "remember"))
        && args.len() == 1
        && matches!(args[0].to_ascii_lowercase().as_str(), "-h" | "--help")
    {
        return parse_line(&format!("/help {cmd}"));
    }
    // Goals and loop counts have a free-form/numeric fallback. Other families
    // can suggest a mistyped subcommand without granting it execution authority.
    if sub.is_none() && !matches!(cmd, "goal" | "loop") {
        if let Some(raw_sub) = after_cmd.first() {
            let near = nearby_tokens(&raw_sub.to_ascii_lowercase(), known_subs(cmd));
            if !near.is_empty() {
                let mut parsed = suggest_only("unknown subcommand; suggestions were not dispatched", &[]);
                let tail = if after_cmd.len() > 1 {
                    format!(" {}", echoable_args(cmd, &after_cmd[1..]).join(" "))
                } else {
                    String::new()
                };
                parsed.suggestions = near
                    .into_iter()
                    .map(|(sub, score)| SlashSuggestion {
                        line: format!("/{cmd} {sub}{tail}"),
                        score,
                    })
                    .collect();
                return parsed;
            }
        }
    }
    if matches!(cmd, "agent" | "soul") && sub.is_none() && !after_cmd.is_empty() {
        // `/agent schedules` or `/soul enable` would otherwise print a table or
        // the status and look as if the word had done something.
        let near: &[(&str, u8)] = if cmd == "agent" {
            &[("help agent", 60)]
        } else {
            &[("soul status", 50), ("help soul", 40)]
        };
        return suggest_only(&format!("unknown /{cmd} subcommand; not dispatched"), near);
    }
    if cmd == "session" && sub.is_none() && !after_cmd.is_empty() {
        // `/session delete x` or `/session open x` would otherwise list sessions.
        return suggest_only(
            "unknown /session subcommand; not dispatched",
            &[("session list", 60), ("help session", 50)],
        );
    }
    if cmd == "model" && sub.is_none() && !after_cmd.is_empty() {
        // `/model qwen3:8b` or `/model pull x` would otherwise show the status table
        // and drop what was typed. Suggest only; selecting a model stays exact.
        let mut parsed = suggest_only(
            "unknown /model subcommand; not dispatched — /model use <exact tag> selects a model",
            &[],
        );
        parsed.suggestions = vec![
            SlashSuggestion {
                line: format!("/model use {}", after_cmd.last().unwrap()),
                score: 60,
            },
            SlashSuggestion {
                line: "/model list".into(),
                score: 50,
            },
        ];
        return parsed;
    }
    if matches!(cmd, "memory" | "web") && sub.is_none() && !after_cmd.is_empty() {
        if cmd == "web" && after_cmd == ["--help"] {
            return parse_line("/help web");
        }
        if cmd == "web" {
            // `/web tokio select macro` most often means a search. Suggest it;
            // a suggestion is printed, never dispatched.
            let mut parsed = suggest_only("unknown /web subcommand; not dispatched — did you mean a search?", &[]);
            parsed.suggestions = vec![SlashSuggestion {
                line: format!("/web search {}", after_cmd.join(" ")),
                score: 60,
            }];
            return parsed;
        }
        return suggest_only(
            "unknown /memory subcommand; not dispatched",
            &[("memory", 50), ("memory facts", 45), ("help memory", 40)],
        );
    }
    // #1346 decision 2: a mistyped web flag at the start of /goal or /loop
    // is read as the canonical pair and echoed, not refused or kept as text.
    // Filler is judged on the words as typed: the flag rewrite is not filler.
    let filler_stripped = filler_was_stripped(after_cmd, sub.as_deref(), &args);
    let mut args = args;
    let mut flag_notice = None;
    if matches!((cmd, sub.as_deref()), ("goal", None) | ("loop", None | Some("auto"))) {
        match read_web_flag(&args) {
            WebFlag::Mode(mode, read) => {
                if args[..read] != ["--web", mode] {
                    flag_notice = Some(format!("read {} as --web {mode}", args[..read].join(" ")));
                }
                args.splice(..read, ["--web", mode]);
            }
            // A web flag with no readable mode is refused, never kept as goal text.
            WebFlag::Unreadable => return suggest_only(web_flag_usage(cmd), &[("help", 100)]),
            WebFlag::Absent => {}
        }
    }
    if let Some(notice) = mutation_argument_refusal(cmd, sub.as_deref(), &args) {
        return suggest_only(notice, &[("help", 100)]);
    }
    let rest = match (cmd, sub.as_deref()) {
        ("memory", Some("consolidate")) => id_tokens(&args).join(" "),
        ("web", Some("search" | "pages" | "research" | "fetch")) => args.join(" "),
        // A style id is opaque: an overlay may be called `notes` or
        // `session`, which the filler list would otherwise swallow.
        ("style", _) => args.join(" "),
        _ => echoable_args(cmd, &args).join(" "),
    };
    let fuzzy = aliased
        || sub_fuzzy
        || filler_stripped
        || (cmd == "memory" && sub.as_deref() == Some("consolidate") && rest != args.join(" "));
    let confidence = if !fuzzy && cmd_score == 100 {
        100
    } else if cmd_score == 100 {
        90
    } else {
        cmd_score.min(70)
    };

    let mut canonical = format!("/{cmd}");
    if let Some(sub) = &sub {
        canonical.push(' ');
        canonical.push_str(sub);
    }
    if !rest.is_empty() {
        canonical.push(' ');
        canonical.push_str(&rest);
    }

    let mutation = is_mutation(cmd, sub.as_deref())
        || (cmd == "memory" && sub.as_deref() == Some("consolidate") && !rest.is_empty());
    let web = if cmd == "web" {
        match super::web_command::parse(sub.as_deref(), &rest) {
            Ok(command) if command.action == "help" => return parse_line("/help web"),
            Ok(command) => Some(command),
            Err(message) => return suggest_only(&message, &[("help web", 100)]),
        }
    } else {
        None
    };
    let mut notice = web.as_ref().and_then(|w| w.notice.clone()).or(flag_notice.clone());
    if cmd == "memory" && sub.as_deref() == Some("consolidate") && rest.is_empty() {
        notice = Some(
            "consolidate needs selected episode ids or the Memory panel; no ids were taken from filler text".into(),
        );
    }

    let dispatch = !((mutation || cmd == "memory") && fuzzy) && confidence >= DISPATCH_THRESHOLD;

    if dispatch {
        SlashParse {
            web,
            diag: None,
            kind: SlashKind::Dispatch,
            dispatch: true,
            canonical: Some(canonical),
            command: Some(cmd.to_string()),
            sub,
            rest,
            confidence,
            suggestions: Vec::new(),
            notice,
        }
    } else {
        let mut suggestions = vec![SlashSuggestion {
            line: canonical.clone(),
            score: confidence,
        }];
        if cmd == "memory" && fuzzy {
            notice = Some("memory requires an exact command; suggestions were not dispatched".into());
        } else if mutation && fuzzy {
            // The flag echo never replaces the reason nothing was dispatched.
            const FUZZY: &str = "mutation family matched from fuzzy input; not dispatched";
            notice = Some(match (notice, flag_notice) {
                (Some(n), Some(flag)) if n == flag => format!("{FUZZY}; {flag}"),
                (Some(n), _) => n,
                (None, _) => FUZZY.into(),
            });
        }
        suggestions.extend(nearby_commands(cmd).into_iter().map(|(c, s)| SlashSuggestion {
            line: format!("/{c}"),
            score: s,
        }));
        SlashParse {
            web: None,
            diag: None,
            kind: SlashKind::Suggest,
            dispatch: false,
            canonical: Some(canonical),
            command: Some(cmd.to_string()),
            sub,
            rest,
            confidence,
            suggestions,
            notice,
        }
    }
}

/// Slash roots that existed before `/net`. Netconnect aliases are checked
/// against this set and dropped on a hit. `net` itself is excluded because
/// this registry owns that root.
pub fn preexisting_slash_names() -> std::collections::BTreeSet<&'static str> {
    const EARLIER_ALIASES: &[&str] = &["cmds", "commands", "mem", "persona", "diagnostics", "logs", "browser"];
    let mut names = std::collections::BTreeSet::new();
    for name in COMMANDS {
        if *name != "net" {
            names.insert(*name);
        }
    }
    names.extend(EARLIER_ALIASES.iter().copied());
    names
}

fn net_intent(intent: crate::netconnect::slash::Intent) -> SlashParse {
    match intent {
        crate::netconnect::slash::Intent::Dispatch { canonical, sub } => SlashParse {
            web: None,
            diag: None,
            kind: SlashKind::Dispatch,
            dispatch: true,
            canonical: Some(canonical),
            command: Some("net".to_string()),
            sub: Some(sub.to_string()),
            rest: String::new(),
            confidence: 100,
            suggestions: Vec::new(),
            notice: None,
        },
        crate::netconnect::slash::Intent::Suggest { notice, suggestions } => SlashParse {
            web: None,
            diag: None,
            kind: SlashKind::Suggest,
            dispatch: false,
            canonical: None,
            command: Some("net".to_string()),
            sub: None,
            rest: String::new(),
            confidence: 0,
            suggestions: suggestions
                .into_iter()
                .map(|line| SlashSuggestion { line, score: 70 })
                .collect(),
            notice: Some(notice),
        },
    }
}

fn resolve_command(cmd: &str) -> (Option<&'static str>, bool, u8) {
    if let Some(found) = COMMANDS.iter().copied().find(|c| *c == cmd) {
        return (Some(found), false, 100);
    }
    match cmd {
        "cmds" | "commands" => (Some("help"), true, 80),
        "mem" => (Some("memory"), true, 80),
        "persona" => (Some("soul"), true, 70),
        // #1346: the operator asked that browser-use commands forgive the
        // spelling; `/browser` is the same admin command, not a guess.
        "browser" => (Some("browse"), false, 100),
        _ => (None, false, 0),
    }
}

fn known_subs(cmd: &str) -> &'static [&'static str] {
    match cmd {
        "session" => &["new", "list", "use", "rename", "info", "unpin"],
        "soul" => &[
            "edit", "propose", "history", "review", "apply", "reject", "on", "off", "status",
        ],
        "memory" => &[
            "on",
            "off",
            "add",
            "forget",
            "clear",
            "capture",
            "recall",
            "retrieval",
            "auto-retrieve",
            "consolidation",
            "auto-consolidate",
            "auto-suggest-chat",
            "auto-suggest-coding",
            "search",
            "retrieve",
            "consolidate",
            "save",
            "remember",
            "proposals",
            "facts",
            "status",
        ],
        "api" => &["set", "clear"],
        "model" => &["list", "use", "profile", "status"],
        "skill" => &["use", "clear", "status"],
        "web" => &[
            "help", "status", "check", "on", "off", "allow", "deny", "block", "unblock", "mode", "fetch", "search",
            "pages", "research", "cancel", "inject", "forget", "job", "jobs",
        ],
        "agent" => &[
            "run",
            "plan",
            "planner",
            "read",
            "checks",
            "iterations",
            "pr",
            "issue",
            "cancel",
            "confirm",
            "jobs",
            "job",
            "stop",
            "runs",
            "status",
            "approve",
            "reject",
            "push",
            "publish",
            "discard",
            "pr-body",
        ],
        "goal" => &["stage", "task", "clear"],
        "loop" => &["stop", "auto"],
        _ => &[],
    }
}

fn resolve_sub<'a>(cmd: &str, tokens: &'a [&'a str]) -> (Option<String>, Vec<&'a str>, bool) {
    let subs = known_subs(cmd);
    if tokens.is_empty() {
        return (None, Vec::new(), false);
    }
    let first = tokens[0].to_ascii_lowercase();
    if cmd == "goal" {
        // Goal text is free-form: "/goal the task is …" or "/goal Task list for …"
        // is a goal, not a fuzzy subcommand. task and clear take no operands.
        let sub = subs.iter().any(|s| *s == first) && (first == "stage" || tokens.len() == 1);
        return if sub {
            (Some(first), tokens[1..].to_vec(), false)
        } else {
            (None, tokens.to_vec(), false)
        };
    }
    if subs.iter().any(|s| *s == first) {
        return (Some(first), tokens[1..].to_vec(), false);
    }
    // Once a subcommand is found, all remaining words are its payload.
    let stripped: Vec<&str> = tokens.iter().copied().skip_while(|t| is_filler(t)).collect();
    if let Some(head) = stripped.first() {
        let head_l = head.to_ascii_lowercase();
        if subs.iter().any(|s| *s == head_l) {
            let args = stripped[1..].to_vec();
            return (Some(head_l), args, true);
        }
        if cmd == "web" && matches!(head_l.as_str(), "google" | "serpapi") {
            return (Some("search".into()), stripped[1..].to_vec(), true);
        }
    }
    (None, tokens.to_vec(), false)
}

fn is_filler(tok: &str) -> bool {
    let t = tok.trim_matches(|c: char| c == ',' || c == '.').to_ascii_lowercase();
    FILLER.iter().any(|f| *f == t)
}

fn filler_was_stripped(after_cmd: &[&str], sub: Option<&str>, args: &[&str]) -> bool {
    if after_cmd.is_empty() {
        return false;
    }
    let mut rebuilt = Vec::new();
    if let Some(s) = sub {
        rebuilt.push(s);
    }
    rebuilt.extend(args.iter().copied());
    let original: Vec<String> = after_cmd.iter().map(|t| t.to_ascii_lowercase()).collect();
    let rebuilt: Vec<String> = rebuilt.iter().map(|t| t.to_ascii_lowercase()).collect();
    original != rebuilt
}

fn id_tokens<'a>(tokens: &'a [&'a str]) -> Vec<&'a str> {
    tokens.iter().copied().filter(|t| looks_like_id(t)).collect()
}

fn looks_like_id(tok: &str) -> bool {
    let t = tok.trim();
    let n = t.len();
    (8..=32).contains(&n) && t.chars().all(|c| c.is_ascii_hexdigit())
}

fn is_mutation(cmd: &str, sub: Option<&str>) -> bool {
    match (cmd, sub) {
        ("agent", Some("status" | "runs" | "jobs" | "job")) => false,
        ("agent", _) => true,
        (
            "web",
            Some("allow" | "deny" | "block" | "unblock" | "mode" | "on" | "off" | "inject" | "forget" | "cancel"),
        ) => true,
        ("api", _) => true,
        ("soul", Some("apply" | "reject" | "edit" | "propose")) => true,
        ("soul", Some("on" | "off")) => true,
        ("memory", Some("on" | "off" | "forget" | "clear" | "save" | "remember" | "add")) => true,
        ("session", Some("new" | "rename" | "use" | "unpin")) => true,
        ("goal" | "style" | "model" | "skill" | "loop" | "clear" | "browse", _) => true,
        (
            "memory",
            Some(
                "capture"
                | "recall"
                | "retrieval"
                | "auto-retrieve"
                | "consolidation"
                | "auto-consolidate"
                | "auto-suggest-chat"
                | "auto-suggest-coding",
            ),
        ) => true,
        ("users", _) => true,
        ("keys", _) => true,
        _ => false,
    }
}

fn mutation_argument_refusal(cmd: &str, sub: Option<&str>, args: &[&str]) -> Option<&'static str> {
    // Web has a complete grammar, including inert help and validated flags.
    if cmd == "web" {
        return None;
    }
    // /loop [auto] [--web off|fetch|all] [n] [goal text]: the documented mode
    // flag, then an optional count, then optional goal text set before the loop.
    if (cmd, sub) == ("loop", None) || (cmd, sub) == ("loop", Some("auto")) {
        return (!loop_args_ok(args, sub.is_none())).then_some(LOOP_USAGE);
    }
    if (cmd, sub) == ("goal", None) {
        // `--web=all`, `-web all` or `web all` would otherwise be stored as goal
        // text. Only a dashed word or a bare `web <mode>` is a flag attempt, so
        // goal text such as "website redesign" still dispatches.
        let flag = args.first().and_then(|a| {
            let bare = a.trim_start_matches(DASHES);
            (bare.len() < a.len()).then(|| bare.to_ascii_lowercase())
        });
        let bare_mode = matches!(args, [w, m, ..] if w.eq_ignore_ascii_case("web")
            && ["off", "fetch", "all"].iter().any(|x| m.eq_ignore_ascii_case(x)));
        if (bare_mode || flag.is_some_and(|f| f.starts_with("web")))
            && !matches!(args, ["--web", "off" | "fetch" | "all", ..])
        {
            return Some(GOAL_WEB_USAGE);
        }
    }
    if (cmd, sub) == ("goal", Some("stage")) && args.len() > 1 {
        return Some("/goal stage takes one branch name; to set a goal that starts with \"stage\", reword it (for example /goal Plan to stage …); not dispatched");
    }
    if cmd == "api" && sub == Some("set") && args.get(1).is_some_and(|a| is_control_flag(a)) {
        return Some("help or dry-run flags are not a credential value; not dispatched — use /help api");
    }
    // Validate fixed operands before console dispatch so ignored extra text
    // cannot authorize an action. Keep free-form command payloads intact.
    let max_args = match (cmd, sub) {
        ("memory", Some("on" | "off" | "clear" | "proposals" | "facts" | "status"))
        | ("soul", Some("on" | "off" | "edit" | "propose"))
        | ("skill", Some("clear"))
        | ("web", Some("on" | "off" | "inject" | "forget" | "cancel" | "jobs"))
        | ("agent", Some("cancel"))
        | ("loop", Some("stop"))
        | ("model", Some("list" | "profile" | "status"))
        | ("clear", None) => Some(0),
        (
            "memory",
            Some(
                "forget"
                | "capture"
                | "recall"
                | "retrieval"
                | "auto-retrieve"
                | "consolidation"
                | "auto-consolidate"
                | "auto-suggest-chat"
                | "auto-suggest-coding",
            ),
        )
        | ("session", Some("use"))
        | ("api", Some("clear"))
        | ("agent", Some("plan" | "iterations" | "pr" | "issue" | "stop" | "discard" | "pr-body"))
        | ("goal", Some("stage"))
        | ("model", Some("use"))
        | ("web", Some("job")) => Some(1),
        ("skill", None) if args.first().is_some_and(|arg| arg.starts_with("check:")) => Some(1),
        ("agent", Some("planner")) => Some(2),
        ("web", Some("allow")) => Some(3),
        _ => None,
    };
    if max_args.is_some_and(|max| args.len() > max || args.iter().any(|arg| is_control_flag(arg))) {
        return Some("unsupported arguments; command not dispatched — use /help for syntax");
    }

    if cmd == "memory" && sub == Some("retrieve") && args.first().is_some_and(|arg| is_control_flag(arg)) {
        return Some("retrieve starts a chat; help or dry-run flags are not supported — use /help");
    }

    let reason_start = match (cmd, sub) {
        ("agent", Some("confirm")) => Some(0),
        ("agent", Some("approve" | "reject" | "push" | "publish")) | ("soul", Some("apply" | "reject")) => Some(1),
        _ => None,
    };
    let reason_is_help = reason_start.is_some_and(|start| is_help_reason(args.get(start..).unwrap_or_default()))
        || (matches!((cmd, sub), ("memory", Some("save" | "remember")))
            && args
                .join(" ")
                .rsplit_once("::")
                .is_some_and(|(_, reason)| is_help_reason(&reason.split_whitespace().collect::<Vec<_>>())));
    if reason_is_help {
        return Some("help, dry-run or confirm flags are not an approval reason; command not dispatched — use /help");
    }
    None
}

const GOAL_WEB_USAGE: &str = "usage: /goal --web off|fetch|all [text]; not dispatched";
const LOOP_USAGE: &str = "usage: /loop [auto] [--web off|fetch|all] [n] [goal text] | /loop stop; not dispatched";

fn web_flag_usage(cmd: &str) -> &'static str {
    if cmd == "loop" {
        LOOP_USAGE
    } else {
        GOAL_WEB_USAGE
    }
}

/// The goal web modes (#1346 decision 2). No synonyms: "read the docs" or
/// "search for" after the flag stays the user's words, never a mode.
const WEB_MODES: &[&str] = &["off", "fetch", "all"];

/// Hyphen, the Unicode dashes and the minus signs a pasted flag may start with.
const DASHES: &[char] = &[
    '-', '\u{2010}', '\u{2011}', '\u{2012}', '\u{2013}', '\u{2014}', '\u{2015}', '\u{2212}', '\u{fe58}', '\u{fe63}',
    '\u{ff0d}',
];

#[derive(Debug, PartialEq)]
enum WebFlag {
    /// The mode and how many words spelled the flag.
    Mode(&'static str, usize),
    /// A dashed word one typo from `web` whose mode cannot be read.
    Unreadable,
    /// Not a web flag: the words stay the user's.
    Absent,
}

/// Reads a mistyped `--web <mode>` at the start of /goal or /loop words
/// (#1346 decision 2): any letter case; one or more dashes ([`DASHES`]); `=`,
/// `-`, `_` or nothing between flag and mode (`--web=all`, `--web-all`,
/// `--weball`); `allow` or `mode` before the mode (`--web-allow-all`); a flag
/// and a mode each one typo away ([`one_typo`]). A bare `web` needs an exact
/// mode, so goal text such as "web design" stays text.
fn read_web_flag(args: &[&str]) -> WebFlag {
    let Some(first) = args.first() else {
        return WebFlag::Absent;
    };
    let body = first.trim_start_matches(DASHES);
    if body.len() == first.len() {
        let exact = first
            .eq_ignore_ascii_case("web")
            .then(|| {
                args.get(1)
                    .and_then(|m| WEB_MODES.iter().find(|w| w.eq_ignore_ascii_case(m)))
            })
            .flatten();
        return exact.map_or(WebFlag::Absent, |mode| WebFlag::Mode(mode, 2));
    }
    let body = body.to_lowercase().replace('_', "-");
    let (name, inline) = match body.split_once(['=', '-']) {
        Some((name, value)) => (name.to_string(), value.to_string()),
        None if body.len() > 3 && body.starts_with("web") => ("web".to_string(), body[3..].to_string()),
        None => (body, String::new()),
    };
    if !one_typo(&name, "web") {
        return WebFlag::Absent;
    }
    let inline: Vec<&str> = inline
        .split(['=', '-'])
        .filter(|part| !part.is_empty() && !matches!(*part, "allow" | "mode"))
        .collect();
    let read = match inline.as_slice() {
        [] => args.get(1).and_then(|mode| web_mode(mode)).map(|mode| (mode, 2)),
        [mode] => web_mode(mode).map(|mode| (mode, 1)),
        _ => None,
    };
    read.map_or(WebFlag::Unreadable, |(mode, words)| WebFlag::Mode(mode, words))
}

/// The one mode a word names or is one typo from.
fn web_mode(word: &str) -> Option<&'static str> {
    let word = word.to_lowercase();
    let near: Vec<&'static str> = WEB_MODES.iter().copied().filter(|mode| one_typo(&word, mode)).collect();
    match near.as_slice() {
        [mode] => Some(mode),
        _ => None,
    }
}

/// `word` is `target` or one typo from it: a letter changed, missing, added, or
/// two neighbours swapped (decision 2's "1–2 edits": a swap is two Levenshtein
/// edits). Lowercase ASCII letters only, so a glued count (`all5`) is never a
/// mode, and a target under three letters must match exactly. Two free edits
/// on a three-letter word would read `--yes`, `--set` or `--db` as `--web`.
fn one_typo(word: &str, target: &str) -> bool {
    if word == target {
        return true;
    }
    if target.len() < 3 || word.is_empty() || !word.bytes().all(|b| b.is_ascii_lowercase()) {
        return false;
    }
    let (w, t) = (word.as_bytes(), target.as_bytes());
    let drop_one =
        |long: &[u8], short: &[u8]| (0..long.len()).any(|i| long[..i] == short[..i] && long[i + 1..] == short[i..]);
    if w.len() == t.len() + 1 {
        return drop_one(w, t);
    }
    if t.len() == w.len() + 1 {
        return drop_one(t, w);
    }
    if w.len() != t.len() {
        return false;
    }
    let diffs: Vec<usize> = (0..w.len()).filter(|&i| w[i] != t[i]).collect();
    match diffs.as_slice() {
        [_] => true,
        [i, j] => *j == i + 1 && w[*i] == t[*j] && w[*j] == t[*i],
        _ => false,
    }
}

/// The `/loop` tail after an optional `auto` subcommand. `auto` may also follow
/// the web flag when it was not the first word. Goal text never opens with a
/// dash (`--help`, `--web=all`) or a subcommand word (`/loop auto auto`), and
/// is never a lone number (`/loop 3 4`, `/loop 0`).
fn loop_args_ok(args: &[&str], auto_allowed: bool) -> bool {
    let mut rest = match args {
        ["--web", "off" | "fetch" | "all", rest @ ..] => rest,
        ["--web", ..] => return false,
        rest => rest,
    };
    if let [word, tail @ ..] = rest {
        if auto_allowed && word.eq_ignore_ascii_case("auto") {
            rest = tail;
        }
    }
    if let [n, tail @ ..] = rest {
        if n.bytes().all(|b| b.is_ascii_digit()) && !n.starts_with('0') {
            rest = tail;
        }
    }
    match rest {
        [] => true,
        [n] if n.bytes().all(|b| b.is_ascii_digit()) => false,
        [first, ..] => !first.starts_with(DASHES) && !["auto", "stop"].iter().any(|w| first.eq_ignore_ascii_case(w)),
    }
}

fn is_control_flag(token: &str) -> bool {
    // `--confirm` or `--yes` typed where a reason belongs is not a reason.
    matches!(
        token.to_ascii_lowercase().as_str(),
        "-h" | "--help" | "--dry-run" | "--dryrun" | "--confirm" | "--yes" | "-y" | "--force"
    )
}

fn is_help_reason(tokens: &[&str]) -> bool {
    // A reason is prose; one that opens with a flag (`--confirm`, `--yes`) is not.
    tokens
        .first()
        .is_some_and(|token| is_control_flag(token) || token.starts_with("--"))
        || (tokens.len() == 1 && matches!(tokens[0].to_ascii_lowercase().as_str(), "help" | "?"))
}

fn nearby_commands(cmd: &str) -> Vec<(&'static str, u8)> {
    nearby_tokens(cmd, COMMANDS)
}

fn nearby_tokens<'a>(cmd: &str, candidates: &[&'a str]) -> Vec<(&'a str, u8)> {
    let mut scored: Vec<(&str, u8)> = candidates
        .iter()
        .copied()
        .filter_map(|c| {
            let d = edit_distance(cmd, c);
            if d == 0 {
                None
            } else if d == 1 || adjacent_transposition(cmd, c) {
                Some((c, 70))
            } else if c.starts_with(cmd) && cmd.len() >= 3 {
                Some((c, 60))
            } else {
                None
            }
        })
        .collect();
    scored.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
    scored.truncate(5);
    scored
}

fn adjacent_transposition(a: &str, b: &str) -> bool {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    if a.len() != b.len() {
        return false;
    }
    let differences: Vec<usize> = (0..a.len()).filter(|&i| a[i] != b[i]).collect();
    matches!(differences.as_slice(), [i, j] if *j == i + 1 && a[*i] == b[*j] && a[*j] == b[*i])
}

/// Arguments the parser may return in `canonical`, `rest` or suggestions.
/// `/api set KEY value` carries a credential after the key name: the parse
/// response and the console's `normalized:` line must never repeat it, so
/// only the key name is echoed. The console dispatches `/api set` from the
/// operator's own line instead (see `runSlashMaybeFuzzy`).
fn echoable_args<'a>(cmd: &str, args: &'a [&'a str]) -> &'a [&'a str] {
    if cmd == "api" {
        &args[..args.len().min(1)]
    } else {
        args
    }
}

/// Exact `/diag` aliases. Each is a root only while no other root or alias
/// uses the name (`diag_aliases_collide_with_no_slash_root`).
const DIAG_ALIASES: &[&str] = &["diagnostics", "logs"];
const DIAG_SUBS: &[&str] = &[
    "status", "audit", "spend", "unslop", "errors", "inject", "forget", "help",
];

/// A parsed `/diag` line. Fixed actions and allowlisted file names only: no
/// token becomes a path, and the server re-validates every field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DiagCommand {
    /// `status`, `read`, `inject`, `forget` or `help`.
    pub action: &'static str,
    pub file: Option<&'static str>,
    pub last: Option<usize>,
    pub event: Option<String>,
    pub since: Option<String>,
    pub errors: bool,
}

/// `/diag [sub] [--flag value | --flag=value]...`. Unknown, repeated or
/// valueless flags and stray words refuse; a near-miss subcommand only suggests.
fn parse_diag(args: &[&str]) -> SlashParse {
    let refuse = |message: String| suggest_only(&message, &[("diag help", 100)]);
    let sub = args
        .first()
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_else(|| "status".into());
    let Some(sub) = DIAG_SUBS.iter().copied().find(|known| *known == sub) else {
        let mut parsed = suggest_only("unknown /diag subcommand; suggestions were not dispatched", &[]);
        parsed.suggestions = nearby_tokens(&sub, DIAG_SUBS)
            .into_iter()
            .map(|(near, score)| SlashSuggestion {
                line: format!("/diag {near}"),
                score,
            })
            .collect();
        if parsed.suggestions.is_empty() {
            parsed.suggestions.push(SlashSuggestion {
                line: "/diag help".into(),
                score: 60,
            });
        }
        return parsed;
    };
    let accepted: &[&str] = match sub {
        "audit" => &["--last", "--event", "--since", "--rotated"],
        "spend" | "errors" => &["--last", "--since", "--rotated"],
        "unslop" => &["--last"],
        _ => &[],
    };
    let mut command = DiagCommand {
        action: match sub {
            "audit" | "spend" | "unslop" | "errors" => "read",
            other => other,
        },
        file: None,
        last: None,
        event: None,
        since: None,
        errors: sub == "errors",
    };
    let mut rotated = false;
    let mut seen: Vec<&str> = Vec::new();
    let mut i = 1;
    while i < args.len() {
        let token = args[i];
        let (flag, inline) = match token.split_once('=') {
            Some((flag, value)) if flag.starts_with("--") => (flag, Some(value)),
            _ => (token, None),
        };
        if !flag.starts_with("--") {
            return refuse(format!("unexpected word {token:?} for /diag {sub}; see /diag help"));
        }
        let Some(flag) = accepted.iter().copied().find(|known| *known == flag) else {
            let list = if accepted.is_empty() {
                "none".to_string()
            } else {
                accepted.join(", ")
            };
            return refuse(format!("unsupported flag {flag} for /diag {sub}: {list}"));
        };
        if seen.contains(&flag) {
            return refuse(format!("{flag} may appear once"));
        }
        seen.push(flag);
        if flag == "--rotated" {
            if inline.is_some() {
                return refuse("--rotated takes no value".into());
            }
            rotated = true;
            i += 1;
            continue;
        }
        let value = match inline {
            Some(value) => value,
            None => {
                i += 1;
                match args.get(i) {
                    Some(value) if !value.starts_with('-') => *value,
                    _ => return refuse(format!("{flag} needs a value")),
                }
            }
        };
        match flag {
            "--last" => match value.parse::<usize>() {
                Ok(n) if (1..=1000).contains(&n) && value.bytes().all(|b| b.is_ascii_digit()) => command.last = Some(n),
                _ => return refuse("--last must be an integer from 1 to 1000".into()),
            },
            "--event" if super::diag_reader::valid_event_name(value) => command.event = Some(value.to_string()),
            "--event" => return refuse("--event must match [a-z][a-z0-9_.]{0,63}".into()),
            "--since" if super::diag_reader::parse_since(value).is_some() => command.since = Some(value.to_string()),
            _ => return refuse("--since must look like 15m, 2h or 1d, at most 30d".into()),
        }
        i += 1;
    }
    command.file = match (sub, rotated) {
        ("audit" | "errors", false) => Some("audit.jsonl"),
        ("audit" | "errors", true) => Some("audit.jsonl.1"),
        ("spend", false) => Some("spend.jsonl"),
        ("spend", true) => Some("spend.jsonl.1"),
        ("unslop", _) => Some("unslop.jsonl"),
        _ => None,
    };
    let rest = args.get(1..).unwrap_or_default().join(" ");
    let canonical = if rest.is_empty() {
        format!("/diag {sub}")
    } else {
        format!("/diag {sub} {rest}")
    };
    SlashParse {
        web: None,
        diag: Some(command),
        kind: SlashKind::Dispatch,
        dispatch: true,
        canonical: Some(canonical),
        command: Some("diag".to_string()),
        sub: Some(sub.to_string()),
        rest,
        confidence: 100,
        suggestions: Vec::new(),
        notice: None,
    }
}

pub(super) fn suggest_only(notice: &str, near: &[(&str, u8)]) -> SlashParse {
    SlashParse {
        web: None,
        diag: None,
        kind: SlashKind::Suggest,
        dispatch: false,
        canonical: None,
        command: None,
        sub: None,
        rest: String::new(),
        confidence: 0,
        suggestions: near
            .iter()
            .map(|(c, s)| SlashSuggestion {
                line: format!("/{c}"),
                score: *s,
            })
            .collect(),
        notice: Some(notice.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_status_is_read_only_and_rejects_extra_or_hidden_arguments() {
        let parsed = parse_line("/MoDeL StAtUs");
        assert!(parsed.dispatch);
        assert_eq!(parsed.canonical.as_deref(), Some("/model status"));
        for bad in ["/model status extra", "/model\u{2029}status", "/model sta\u{200b}tus"] {
            assert!(!parse_line(bad).dispatch);
        }
    }

    #[test]
    fn loop_web_mode_goal_text_and_model_payloads_parse_as_documented() {
        for line in [
            "/loop --web all",
            "/loop --web fetch 3",
            "/loop --web off 12",
            "/loop 5",
            "/loop",
            "/loop --web all auto",
            "/loop auto",
            "/loop auto 3",
            "/loop auto --web fetch 2 compare hvac vendors",
            "/loop 3 compare hvac vendors",
            "/loop --web off summarize the attached notes",
            "/loop find the best hvac repair shop",
        ] {
            let p = parse_line(line);
            assert!(p.dispatch, "{line}: {p:?}");
            assert_eq!(p.canonical.as_deref(), Some(line), "{line}");
        }
        for line in [
            "/loop --web bogus",
            "/loop --web",
            "/loop 0",
            "/loop 3 4",
            "/loop --help --web all",
            "/loop auto auto",
            "/loop auto 2 --help",
            "/loop 2 --web all find hvac",
            "/loop auto auto find hvac",
        ] {
            assert!(!parse_line(line).dispatch, "{line}");
        }
        for (line, canonical) in [
            (
                "/goal the task is to find hvac repair",
                "/goal the task is to find hvac repair",
            ),
            ("/goal Task list for hvac vendors", "/goal Task list for hvac vendors"),
            (
                "/goal I want to stage a comparison",
                "/goal I want to stage a comparison",
            ),
            ("/goal clear", "/goal clear"),
            ("/goal stage claude/hvac", "/goal stage claude/hvac"),
        ] {
            let p = parse_line(line);
            assert!(p.dispatch, "{line}: {p:?}");
            assert_eq!(p.canonical.as_deref(), Some(canonical));
        }
        for line in [
            "/model use --help",
            "/model use a b",
            "/api set SERPAPI_API_KEY --dry-run",
        ] {
            assert!(!parse_line(line).dispatch, "{line}");
        }
        for line in [
            "/agent schedules",
            "/soul enable",
            "/agent approve 0123456789abcdef0123456789abcdef --confirm",
            "/agent confirm --yes",
        ] {
            assert!(!parse_line(line).dispatch, "{line}");
        }
        assert_eq!(parse_line("/net help").canonical.as_deref(), Some("/help net"));
        assert_eq!(
            parse_line("/agent checks --help").canonical.as_deref(),
            Some("/help agent")
        );
        let p = parse_line("/memory consolidate 0123456789abcdef0123456789abcdef and search Google for hvac");
        assert!(
            !p.dispatch && p.suggestions[0].line.starts_with("/memory consolidate 0123"),
            "{p:?}"
        );
        for line in [
            "/goal --web bogus find hvac",
            "/goal --web=bogus find hvac",
            "/goal --web",
        ] {
            assert!(!parse_line(line).dispatch, "{line}");
        }
        for line in [
            "/goal --web all find hvac",
            "/goal website redesign plan",
            "/goal Webinar series for hvac techs",
            "/goal web design for the shop",
        ] {
            assert!(parse_line(line).dispatch, "{line}");
        }
        assert!(parse_line("/goal Stage the rollout").notice.unwrap().contains("reword"));
        let p = parse_line("/session delete 3f9a1c2b");
        assert!(
            !p.dispatch && p.suggestions.iter().any(|s| s.line == "/session list"),
            "{p:?}"
        );
        let p = parse_line("/model qwen3:8b");
        assert!(!p.dispatch && p.suggestions[0].line == "/model use qwen3:8b", "{p:?}");
        assert_eq!(parse_line("/model HELP").canonical.as_deref(), Some("/help model"));
    }

    /// #1346 decision 2: a mistyped goal or loop web flag is read as the
    /// canonical `--web <mode>` and echoed, and dispatches; a word that is no
    /// web mode is still refused, and goal text stays text.
    #[test]
    fn one_typo_reads_one_slip_and_never_a_common_word() {
        let letters = || (b'a'..=b'z').map(char::from);
        let three: Vec<String> = letters()
            .flat_map(|a| letters().flat_map(move |b| letters().map(move |c| format!("{a}{b}{c}"))))
            .collect();
        // 75 one-letter changes, 2 swaps (`ewb`, `wbe`) and `web` itself.
        assert_eq!(three.iter().filter(|w| one_typo(w, "web")).count(), 78);
        let two: Vec<String> = letters()
            .flat_map(|a| letters().map(move |b| format!("{a}{b}")))
            .collect();
        assert_eq!(two.iter().filter(|w| one_typo(w, "web")).count(), 3, "we, wb, eb");
        for word in [
            "yes", "set", "new", "get", "key", "see", "dev", "net", "job", "tab", "rev", "ver", "per", "db",
        ] {
            assert!(!one_typo(word, "web"), "{word}");
        }
        for (word, mode) in [
            ("al", "all"),
            ("of", "off"),
            ("fecth", "fetch"),
            ("fech", "fetch"),
            ("fetchh", "fetch"),
        ] {
            assert_eq!(web_mode(word), Some(mode), "{word}");
        }
        for word in ["all5", "fetch10", "watch", "serch", "on", "o", "", "\u{e1}ll"] {
            assert_eq!(web_mode(word), None, "{word}");
        }
    }

    #[test]
    fn a_mistyped_web_flag_is_read_as_the_canonical_one_and_echoed() {
        for (line, canonical) in [
            ("/goal --web=all find hvac", "/goal --web all find hvac"),
            ("/goal -web all find hvac", "/goal --web all find hvac"),
            ("/goal \u{2014}web all find hvac", "/goal --web all find hvac"),
            ("/goal --WEB ALL find hvac", "/goal --web all find hvac"),
            ("/goal --web-all find hvac", "/goal --web all find hvac"),
            ("/goal --web_all find hvac", "/goal --web all find hvac"),
            ("/goal --weball find hvac", "/goal --web all find hvac"),
            ("/goal --web-allow-all find hvac", "/goal --web all find hvac"),
            ("/goal -web-allow-all find hvac", "/goal --web all find hvac"),
            ("/goal --web-mode=fetch find hvac", "/goal --web fetch find hvac"),
            ("/goal \u{2010}web all find hvac", "/goal --web all find hvac"),
            (
                "/goal \u{2212}\u{2212}web=fetch find hvac",
                "/goal --web fetch find hvac",
            ),
            ("/goal --we all find hvac", "/goal --web all find hvac"),
            ("/goal --web fecth find hvac", "/goal --web fetch find hvac"),
            ("/goal --wbe al find hvac", "/goal --web all find hvac"),
            ("/goal --wb fech find hvac", "/goal --web fetch find hvac"),
            ("/goal --web of find hvac", "/goal --web off find hvac"),
            ("/goal web all find hvac", "/goal --web all find hvac"),
            ("/goal Web Fetch find hvac", "/goal --web fetch find hvac"),
            ("/goal --web=off", "/goal --web off"),
            ("/loop --web=all find hvac", "/loop --web all find hvac"),
            ("/loop -web fetch 3", "/loop --web fetch 3"),
            (
                "/loop auto --web-allow-all 2 compare vendors",
                "/loop auto --web all 2 compare vendors",
            ),
            ("/loop --Web=Off auto", "/loop --web off auto"),
            ("/loop \u{ff0d}web all 3", "/loop --web all 3"),
        ] {
            let p = parse_line(line);
            assert!(p.dispatch, "{line}: {p:?}");
            assert_eq!(p.canonical.as_deref(), Some(canonical), "{line}");
            let mode = canonical.split(' ').skip_while(|w| *w != "--web").nth(1).unwrap();
            let notice = p.notice.unwrap_or_default();
            assert!(notice.starts_with("read "), "{line}: {notice}");
            assert!(notice.ends_with(&format!(" as --web {mode}")), "{line}: {notice}");
        }
        // The exact flag needs no echo.
        assert_eq!(parse_line("/goal --web all find hvac").notice, None);
        for line in [
            "/goal --web=bogus find hvac",
            "/goal --web-allow-everything find hvac",
            "/loop --web=sometimes",
            "/loop 2 --web=all find hvac",
            "/goal --web ftch-or-all find hvac",
            // No synonyms: the word after the flag is never silently a mode.
            "/goal --web on the roadmap",
            "/goal --web search for hvac",
            "/goal --web read the docs",
            "/goal --web none",
            // A misspelled synonym or a word two typos from a mode is refused.
            "/goal --web serch find hvac",
            "/goal --web watch prices daily",
            "/goal --web batch jobs",
            "/goal --web etc",
            // A count glued to the mode is never dropped.
            "/loop --web=all5",
            "/loop --web=fetch10",
            // A web flag with no readable mode is refused, not kept as text.
            "/goal --wbe bogus find hvac",
            "/goal --web-design review",
            // Dashed words two edits from `web` were never the flag.
            "/loop --yes all 3",
            "/loop --net on 3",
            "/loop --set off 2 tidy notes",
            // Loop goal text never opens with a dash of any kind.
            "/loop \u{2012}E -rf 3",
            "/loop \u{2212}help",
        ] {
            let p = parse_line(line);
            assert!(!p.dispatch, "{line}: {p:?}");
            assert!(
                !p.canonical.as_deref().unwrap_or("").contains("--web "),
                "{line}: {p:?}"
            );
        }
        // Goal text that opens with a dashed word two edits from `web` stays the
        // user's words: nothing is rewritten and nothing is echoed.
        for line in [
            "/goal --yes all tests pass",
            "/goal --set off the alarms",
            "/goal --db all tables",
        ] {
            let p = parse_line(line);
            assert!(p.dispatch, "{line}: {p:?}");
            assert_eq!(p.canonical.as_deref(), Some(line), "{line}");
            assert_eq!(p.notice, None, "{line}");
        }
        // A suggestion that is not dispatched says so first; the echo follows.
        let p = parse_line("/loop please auto --web=all 3");
        assert!(!p.dispatch, "{p:?}");
        let notice = p.notice.unwrap_or_default();
        assert!(
            notice.starts_with("mutation family matched from fuzzy input; not dispatched"),
            "{notice}"
        );
        assert!(notice.ends_with("read --web=all as --web all"), "{notice}");
        // A bare `web` needs an exact mode: everything else is goal text.
        for line in [
            "/goal web design for the shop",
            "/goal web search engines compared",
            "/goal web al pages",
            "/goal website redesign plan",
        ] {
            let p = parse_line(line);
            assert!(p.dispatch, "{line}: {p:?}");
            assert_eq!(p.canonical.as_deref(), Some(line), "{line}");
            assert_eq!(p.notice, None, "{line}");
        }
        // `/browser` is `/browse`: the same administrator command, exactly.
        let p = parse_line("/browser docs.python.org find the latest version");
        assert!(p.dispatch, "{p:?}");
        assert_eq!(
            p.canonical.as_deref(),
            Some("/browse docs.python.org find the latest version")
        );
    }

    #[test]
    fn help_after_a_memory_or_soul_subcommand_opens_help() {
        for line in ["/memory search --help", "/memory facts -h", "/soul review --help"] {
            let p = parse_line(line);
            assert_eq!(
                p.canonical.as_deref(),
                Some(if line.starts_with("/soul") {
                    "/help soul"
                } else {
                    "/help memory"
                }),
                "{line}"
            );
        }
        assert_eq!(
            parse_line("/memory add --help").canonical.as_deref(),
            Some("/memory add --help")
        );
        let p = parse_line("/memory list");
        assert!(
            !p.dispatch && p.suggestions.iter().any(|s| s.line == "/memory facts"),
            "{p:?}"
        );
    }

    #[test]
    fn all_fuzzy_memory_forms_are_suggestions_only() {
        for line in [
            "/memory please retrieve private preference",
            "/memory can you search private preference",
            "/memory please proposals",
            "/memory consolidate insights from this session",
            "/mem retrieve private preference",
            "/mem",
            "/memory something-unrecognized",
        ] {
            let parsed = parse_line(line);
            assert!(!parsed.dispatch, "{line}: {parsed:?}");
            assert_eq!(parsed.kind, SlashKind::Suggest);
        }
    }

    const HIDDEN_NOTICE: &str = "slash commands cannot contain invisible or direction-changing characters (such as U+FEFF, U+200B or U+202E); retype the line; not dispatched";

    /// The console re-splits a dispatched canonical with JS `/\s+/`
    /// (assets/static/harness.html, `runSlash`). ECMAScript `\s` is Rust's
    /// whitespace minus U+0085, plus U+FEFF.
    fn js_split(line: &str) -> Vec<&str> {
        line.split(|c: char| (c.is_whitespace() && c != '\u{85}') || c == '\u{FEFF}')
            .filter(|t| !t.is_empty())
            .collect()
    }

    #[test]
    fn hidden_format_characters_never_dispatch_or_echo() {
        for line in [
            // U+FEFF splits for the console but not for the parser, so these
            // used to dispatch as a bare root and run as push/confirm/apply.
            "/agent push\u{FEFF}abc --dry-run",
            "/agent confirm\u{FEFF}--dry-run",
            "/soul apply\u{FEFF}p1 --help",
            "/goal \u{FEFF}clear",
            "/api set KEY\u{FEFF}secret-value",
            "\u{FEFF}/model list",
            "/memory remember fact\u{202E}txet :: because",
            "/session rename a\u{200B}b",
            "/agent run fix\u{2066}bug\u{2069}",
            "/web search word\u{2060}joined",
        ] {
            let parsed = parse_line(line);
            assert!(!parsed.dispatch, "{line:?}: {parsed:?}");
            assert_eq!(parsed.kind, SlashKind::Suggest, "{line:?}");
            assert_eq!(parsed.notice.as_deref(), Some(HIDDEN_NOTICE), "{line:?}");
            let json = parsed.to_json().to_string();
            assert!(!json.contains("secret-value"), "{line:?} echoed: {json}");
        }
        // Joiners and marks that neither side splits on stay usable in text.
        for line in [
            "/memory save family \u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467} :: operator note",
            "/memory save heart \u{2764}\u{FE0F} :: operator note",
            "/memory save \u{0645}\u{06CC}\u{200C}\u{062E}\u{0648}\u{0627}\u{0645} :: operator note",
        ] {
            assert!(parse_line(line).dispatch, "{line:?}");
        }
    }

    use proptest::prelude::*;

    proptest::proptest! {
        /// Whatever the parser dispatches, the console must split into the
        /// same words the parser saw: a mismatch lets one side refuse what the
        /// other runs.
        #[test]
        fn dispatched_canonical_splits_the_same_in_rust_and_js(
            words in proptest::collection::vec(
                proptest::sample::select(vec![
                    "agent", "push", "confirm", "status", "memory", "save", "facts", "api", "set", "clear",
                    "goal", "stage", "loop", "stop", "model", "list", "use", "soul", "apply", "web", "search",
                    "session", "rename", "abc", "KEY", "--dry-run", "--help", "::", "reason", "please",
                ]),
                1..6,
            ),
            seps in proptest::collection::vec(
                proptest::sample::select(vec![" ", "  ", "\u{A0}", "\u{FEFF}", "\u{200B}", "\u{3000}", "\u{2009}", "\u{202E}", "\u{200D}"]),
                6,
            ),
        ) {
            let mut line = String::from("/");
            for (i, word) in words.iter().enumerate() {
                if i > 0 {
                    line.push_str(seps[i]);
                }
                line.push_str(word);
            }
            let parsed = parse_line(&line);
            if parsed.dispatch {
                let canonical = parsed.canonical.clone().unwrap_or_default();
                prop_assert_eq!(js_split(&canonical), canonical.split_whitespace().collect::<Vec<_>>(), "{:?}", line);
                prop_assert!(!line.chars().any(is_hidden_format_char), "{:?}", line);
            }
        }
    }

    #[test]
    fn slash_control_characters_and_ignored_memory_operands_never_dispatch() {
        for line in [
            "/memory\nclear",
            "/memory\tclear",
            "/memory clear\n",
            "/memory\r\noff",
            "/memory\u{2028}clear",
            "/memory\u{2029}clear",
            "/memory add first line\n/memory clear",
            "/memory save first line\nsecond line :: reason",
            "/agent\nconfirm operator approved",
            "/api\tclear GROK_API_KEY",
            "/session\r\nnew",
            "/soul\u{2028}apply proposal operator-approved",
            "/model\u{2029}use grok",
            "/goal\nclear",
            "/skill\tclear",
            "/style\noff",
        ] {
            let parsed = parse_line(line);
            assert!(!parsed.dispatch, "{line:?}");
            assert_eq!(
                parsed.notice.as_deref(),
                Some("slash commands require one line without control characters; not dispatched"),
                "{line:?}"
            );
        }
        // Help after a subcommand opens read-only help, never the subcommand.
        for line in ["/memory retrieve --help", "/memory facts --help"] {
            let parsed = parse_line(line);
            assert_eq!(
                (parsed.command.as_deref(), parsed.canonical.as_deref()),
                (Some("help"), Some("/help memory")),
                "{line:?}"
            );
        }
        for line in [
            "/memory proposals and then clear",
            "/memory retrieve --dry-run private preference",
            "/memory facts clear",
            "/memory status off",
            "/memory please facts",
            "/memory my facts",
            "/mem facts",
        ] {
            assert!(!parse_line(line).dispatch, "{line:?}");
        }
        for (line, sub) in [
            ("/memory facts", "facts"),
            ("/MEMORY FACTS", "facts"),
            ("  /memory   status ", "status"),
        ] {
            let parsed = parse_line(line);
            assert!(parsed.dispatch, "{line:?}");
            assert_eq!(parsed.confidence, 100, "{line:?}");
            assert_eq!(parsed.sub.as_deref(), Some(sub), "{line:?}");
            assert_eq!(parsed.canonical.as_deref(), Some(format!("/memory {sub}").as_str()));
            assert!(!is_mutation("memory", Some(sub)), "{line:?}");
        }
        for line in [
            "/memory",
            "/memory proposals",
            "/MEMORY CAPTURE OFF",
            "/memory retrieve private preference",
            "/memory search private preference",
            "/memory consolidate 123456789abcdef0123456789abcdef0",
            "/memory add literal --help text",
            "/memory save note :: operator requested",
        ] {
            assert!(parse_line(line).dispatch, "{line:?}");
        }
    }

    #[test]
    fn exact_help_dispatches() {
        let p = parse_line("/help");
        assert!(p.dispatch);
        assert_eq!(p.canonical.as_deref(), Some("/help"));
        assert_eq!(p.kind, SlashKind::Dispatch);
    }

    #[test]
    fn exact_analytics_dispatches_as_a_read() {
        let p = parse_line("/analytics");
        assert!(p.dispatch);
        assert_eq!(p.confidence, 100);
        assert_eq!(p.canonical.as_deref(), Some("/analytics"));
        assert_eq!(p.kind, SlashKind::Dispatch);
    }

    #[test]
    fn exact_style_dispatches_with_its_name() {
        for (line, canonical) in [
            ("/style concise", "/style concise"),
            ("/style off", "/style off"),
            ("/style", "/style"),
            // Overlay ids that collide with filler words stay intact.
            ("/style notes", "/style notes"),
            ("/style session", "/style session"),
            ("/style My-Notes", "/style My-Notes"),
        ] {
            let p = parse_line(line);
            assert!(p.dispatch, "{line}: {p:?}");
            assert_eq!(p.kind, SlashKind::Dispatch, "{line}");
            assert_eq!(p.command.as_deref(), Some("style"), "{line}");
            assert_eq!(p.canonical.as_deref(), Some(canonical), "{line}");
        }
    }

    #[test]
    fn memory_consolidate_fixture_suggests_without_inventing_ids() {
        let p = parse_line("/memory consolidate insights from this session to episodic memory");
        assert_eq!(p.command.as_deref(), Some("memory"));
        assert_eq!(p.sub.as_deref(), Some("consolidate"));
        assert!(p.rest.is_empty(), "invented ids: {}", p.rest);
        assert_eq!(p.canonical.as_deref(), Some("/memory consolidate"));
        assert!(!p.dispatch, "conversational memory commands only suggest");
        assert!(p.notice.as_deref().unwrap_or("").contains("not dispatched"));
    }

    #[test]
    fn web_search_fixture_passes_remainder_and_does_not_search() {
        let p = parse_line("/web search first 2 links for \"cgfixit\"");
        assert_eq!(p.command.as_deref(), Some("web"));
        assert_eq!(p.sub.as_deref(), Some("search"));
        assert!(p.rest.contains("cgfixit"));
        assert!(p.dispatch);
        assert_eq!(
            p.canonical.as_deref(),
            Some("/web search first 2 links for \"cgfixit\"")
        );
    }

    #[test]
    fn bare_google_search_is_not_a_slash() {
        let p = parse_line("search Google for the first 2 links for \"Bob Smith\"");
        assert_eq!(p.kind, SlashKind::NotSlash);
        assert!(!p.dispatch);
    }

    #[test]
    fn combined_utterance_does_not_silent_run_web() {
        let p = parse_line(
            "/memory consolidate insights from this session to episodic memory and search Google (serpapi) for the first 2 links for 'alice' and 'Bob Smith'",
        );
        assert_eq!(p.command.as_deref(), Some("memory"));
        assert_eq!(p.sub.as_deref(), Some("consolidate"));
        assert!(!p.dispatch);
        assert_eq!(p.kind, SlashKind::Suggest);
        assert!(p
            .suggestions
            .iter()
            .any(|s| s.line.to_ascii_lowercase().contains("search")));
        assert!(p.notice.as_deref().unwrap_or("").contains("not dispatched"));
    }

    #[test]
    fn fuzzy_memory_save_does_not_dispatch() {
        let p = parse_line("/memory please save this note for me");
        assert!(!p.dispatch);
        assert_eq!(p.kind, SlashKind::Suggest);
    }

    #[test]
    fn exact_memory_save_still_dispatches() {
        let p = parse_line("/memory save keep the loopback bind :: operator confirmed");
        assert!(p.dispatch);
        assert_eq!(p.sub.as_deref(), Some("save"));
        assert_eq!(
            p.canonical.as_deref(),
            Some("/memory save keep the loopback bind :: operator confirmed")
        );
    }

    #[test]
    fn exact_command_arguments_are_data_not_filler_or_second_intents() {
        for line in [
            "/memory save search the docs and search Google :: for my notes",
            "/memory remember this is the note :: please keep this for me",
            "/agent confirm this is the reason for my change",
            "/session rename notes from this session",
            "/goal the notes for this session",
            "/web search the phrase and search Google",
        ] {
            let parsed = parse_line(line);
            assert!(parsed.dispatch, "{line}: {parsed:?}");
            assert_eq!(parsed.canonical.as_deref(), Some(line), "{line}");
        }
        for line in [
            "/mem please save this note :: my reason",
            "/agent please confirm for me",
            "/memory please clear",
            "/memory please on",
            "/soul please off",
            "/web please cancel",
            "/session please new",
            "/model please use local",
            "/memory consolidate please use 123456789abcdef0",
        ] {
            assert!(!parse_line(line).dispatch, "{line}");
        }
    }

    #[test]
    fn api_set_never_echoes_the_credential() {
        // Failure messages name a case index, never the line or the parse:
        // either would print the credential this test guards.
        let secret = "sk-slash-parse-secret-0123456789";
        let exact = parse_line(&format!("/api set EXAMPLE {secret}"));
        assert!(exact.dispatch, "exact /api set must dispatch");
        assert!(
            exact.command.as_deref() == Some("api")
                && exact.sub.as_deref() == Some("set")
                && exact.canonical.as_deref() == Some("/api set EXAMPLE")
                && exact.rest == "EXAMPLE",
            "exact /api set must echo only the key name"
        );
        for (case, line) in [
            format!("/api set EXAMPLE {secret}"),
            format!("/API SET EXAMPLE {secret}"),
            format!("/api   set  EXAMPLE   {secret} with spaces"),
            format!("/api sett EXAMPLE {secret}"),
            format!("/api please set EXAMPLE {secret}"),
            format!("/api EXAMPLE {secret}"),
            format!("/apii set EXAMPLE {secret}"),
            format!("/api set EXAMPLE {secret} and search docs"),
        ]
        .iter()
        .enumerate()
        {
            let echoed = parse_line(line).to_json().to_string();
            assert!(!echoed.contains(secret), "case {case} echoed the credential");
        }
    }

    #[test]
    fn fuzzy_agent_does_not_dispatch() {
        let p = parse_line("/agent please run this for me");
        assert!(!p.dispatch);
        assert_eq!(p.kind, SlashKind::Suggest);
    }

    #[test]
    fn agent_planner_dispatches_only_with_its_documented_operands() {
        for line in [
            "/agent planner local",
            "/agent planner grok confirm-online",
            "/agent planner claude confirm-online",
        ] {
            let p = parse_line(line);
            assert!(p.dispatch, "{line}: {:?}", p.notice);
            assert_eq!(p.sub.as_deref(), Some("planner"), "{line}");
            assert_eq!(p.canonical.as_deref(), Some(line));
        }
        // `confirm-online` approves sending repository content to a cloud
        // provider, so text after it must not ride along.
        for line in [
            "/agent planner grok confirm-online and push",
            "/agent planner grok --yes",
            "/agent planner local --dry-run",
        ] {
            assert!(!parse_line(line).dispatch, "{line}");
        }
        assert_eq!(
            parse_line("/agent planner --help").canonical.as_deref(),
            Some("/help agent")
        );
    }

    /// The browser acceptance scripts answer `/api/slash/parse` from a mock, so
    /// a console handler this parser refuses passes them (`/agent planner` did).
    #[test]
    fn the_console_help_lists_no_subcommand_the_parser_calls_unknown() {
        let html = include_str!("../../assets/static/harness.html");
        let mut probes = std::collections::BTreeSet::new();
        for row in html.lines().filter_map(|line| line.trim_start().strip_prefix("['/")) {
            let usage = row.split('\'').next().unwrap_or_default();
            let mut words = usage.split_whitespace();
            let cmd = words.next().unwrap_or_default();
            for alt in words.next().unwrap_or_default().split('|') {
                let alt = alt.trim_matches(['[', ']']);
                if alt.starts_with(|c: char| c.is_ascii_lowercase())
                    && alt.bytes().all(|b| b.is_ascii_lowercase() || b == b'-')
                {
                    probes.insert(format!("/{cmd} {alt}"));
                }
            }
        }
        // A reformatted help table must fail here, not pass with nothing checked.
        assert!(
            probes.len() >= 60,
            "read only {} subcommands from the help table",
            probes.len()
        );
        let unknown: Vec<&String> = probes
            .iter()
            .filter(|line| parse_line(line).notice.is_some_and(|notice| notice.contains("unknown")))
            .collect();
        assert!(
            unknown.is_empty(),
            "the console lists subcommands the parser refuses: {unknown:?}"
        );
    }

    #[test]
    fn empty_slash_suggests_help() {
        let p = parse_line("/");
        assert!(!p.dispatch);
        assert_eq!(p.kind, SlashKind::Suggest);
    }

    #[test]
    fn malformed_slash_prefix_cannot_become_a_mutation() {
        for line in [
            "//memory clear",
            "///agent confirm approved",
            "/ memory clear",
            "/\nweb off",
        ] {
            assert!(!parse_line(line).dispatch, "{line}");
        }
        assert!(parse_line("  /memory clear  ").dispatch);
    }

    #[test]
    fn conversational_prefix_preserves_the_entire_payload() {
        for (line, canonical, dispatch) in [
            ("/web please search The Who", "/web search The Who", true),
            ("/web google to be or not to be", "/web search to be or not to be", true),
            (
                "/memory please search notes from my session",
                "/memory search notes from my session",
                false,
            ),
            (
                "/memory please save The Who notes :: for my notes",
                "/memory save The Who notes :: for my notes",
                false,
            ),
            (
                "/agent please confirm for my change",
                "/agent confirm for my change",
                false,
            ),
        ] {
            let p = parse_line(line);
            assert_eq!(p.canonical.as_deref(), Some(canonical), "{line}");
            assert_eq!(p.dispatch, dispatch, "{line}");
        }
    }

    #[test]
    fn extra_arguments_and_help_cannot_authorize_mutations() {
        for line in [
            "/memory clear --help",
            "/memory clear what does this do",
            "/memory on please",
            "/memory forget note-id --dry-run",
            "/memory capture off --dry-run",
            "/soul off --help",
            "/soul edit --help",
            "/session use session-id --help",
            "/api clear EXAMPLE --dry-run",
            "/skill clear --help",
            "/web off --help",
            "/web inject --help",
            "/web forget --dry-run",
            "/web allow https://example.com --dry-run",
            "/web allow https://example.com --help",
            "/agent cancel --help",
            "/agent discard run-id --dry-run",
            "/agent stop job-id --help",
            "/agent pr-body run-id --help",
            "/goal stage codex/test --help",
            "/loop auto --help",
            "/loop stop --help",
            "/loop 2 --help",
            "/clear --help",
            "/skill check:rust-test --help",
            "/agent confirm --help",
            "/agent confirm --dry-run",
            "/agent confirm help",
            "/agent confirm ?",
            "/agent approve run-id --help",
            "/agent push run-id --dry-run",
            "/agent publish run-id -h",
            "/agent reject run-id --help",
            "/soul apply proposal-id --help",
            "/soul reject proposal-id --dry-run",
            "/memory save note :: --help",
            "/memory remember note :: --dry-run",
        ] {
            let p = parse_line(line);
            if p.command.as_deref() == Some("help") {
                assert_eq!(
                    p.canonical.as_deref(),
                    Some(
                        format!(
                            "/help {}",
                            line.split_whitespace().next().unwrap().trim_start_matches('/')
                        )
                        .as_str()
                    )
                );
                assert!(p.web.is_none(), "help must not carry a web mutation");
                continue;
            }
            assert!(!p.dispatch, "{line}: {p:?}");
            assert_eq!(p.kind, SlashKind::Suggest, "{line}");
        }
    }

    #[test]
    fn exact_mutations_and_free_form_flag_mentions_remain_available() {
        for line in [
            "/memory clear",
            "/memory on",
            "/memory forget note-id",
            "/memory capture off",
            "/soul off",
            "/soul edit",
            "/session use session-id",
            "/api clear EXAMPLE",
            "/skill clear",
            "/skill use one two",
            "/web off",
            "/web inject",
            "/web forget",
            "/web allow https://example.com",
            "/web allow https://example.com docs-notes_2",
            "/web allow https://example.com/* help https://example.com/start?flag=--help",
            "/agent cancel",
            "/agent discard run-id",
            "/agent stop job-id",
            "/agent pr-body run-id",
            "/goal stage codex/test",
            "/loop auto",
            "/loop 2",
            "/loop stop",
            "/clear",
            "/skill check:rust-test",
            "/agent confirm fix --help output",
            "/agent approve run-id repair dry-run mode",
            "/agent push run-id approved fix",
            "/agent publish run-id ready for review",
            "/agent reject run-id",
            "/soul apply proposal-id improve help",
            "/soul reject proposal-id keep current text",
            "/memory save --help explains the flags :: preserve useful notes",
            "/memory remember help with dry-run :: keep this for me",
            "/memory add --help",
            "/goal --help output should explain flags",
            "/goal clear the cache",
            "/session rename help with --dry-run",
            "/web search -- --help for The Who",
        ] {
            let p = parse_line(line);
            assert!(p.dispatch, "{line}: {p:?}");
            assert_eq!(p.canonical.as_deref(), Some(line), "{line}");
        }
    }

    #[test]
    fn typos_and_ambiguous_subcommands_only_suggest() {
        for (line, expected) in [
            ("/hlep", vec!["/help"]),
            ("/memroy", vec!["/memory"]),
            ("/skil", vec!["/skill", "/skills"]),
            ("/memory cler", vec!["/memory clear"]),
            ("/memory fact", vec!["/memory facts"]),
            ("/memory stats", vec!["/memory status"]),
            (
                "/memory retr notes",
                vec!["/memory retrieval notes", "/memory retrieve notes"],
            ),
            (
                "/agent confrim keep --help text",
                vec!["/agent confirm keep --help text"],
            ),
        ] {
            let p = parse_line(line);
            assert!(!p.dispatch, "{line}: {p:?}");
            for suggestion in expected {
                assert!(p.suggestions.iter().any(|s| s.line == suggestion), "{line}: {p:?}");
            }
            assert!(p.suggestions.len() <= 5, "{line}");
        }
    }

    #[test]
    fn net_exact_alias_dispatches_and_fuzzy_does_not_execute() {
        for line in [
            "/net status",
            "/netconnect devices",
            "/lan devices",
            "/scan status",
            "/ports devices",
            "/speed status",
        ] {
            let parsed = parse_line(line);
            assert!(parsed.dispatch, "{line}: {parsed:?}");
            assert_eq!(parsed.command.as_deref(), Some("net"));
            assert!(parsed.canonical.as_deref().unwrap().starts_with("/net "));
        }
        for line in ["/nett status", "/scann devices", "/net devic", "/net devicee"] {
            let parsed = parse_line(line);
            assert!(!parsed.dispatch, "{line}: {parsed:?}");
            assert_eq!(parsed.kind, SlashKind::Suggest);
            let notice = parsed.notice.unwrap_or_default();
            assert!(notice.contains("did you mean"), "{line}: {notice}");
            assert!(
                parsed.suggestions.iter().all(|item| item.line != "/net device"),
                "{line}"
            );
        }
        let device = parse_line("/net device");
        assert!(device.dispatch);
        assert_eq!(device.sub.as_deref(), Some("device"));
        let (kept, dropped) = crate::netconnect::slash::classify_aliases(&preexisting_slash_names());
        assert!(dropped.is_empty(), "{dropped:?}");
        assert_eq!(kept, crate::netconnect::slash::CANDIDATE_ALIASES);
    }

    #[test]
    fn every_diag_form_parses_to_a_fixed_command() {
        let cases: &[(&str, &str, Option<&str>)] = &[
            ("/diag", "status", None),
            ("/diag status", "status", None),
            ("/diag help", "help", None),
            ("/diag inject", "inject", None),
            ("/diag forget", "forget", None),
            ("/diag audit", "read", Some("audit.jsonl")),
            ("/diag audit --rotated", "read", Some("audit.jsonl.1")),
            ("/diag spend --since 2h", "read", Some("spend.jsonl")),
            ("/diag spend --rotated --last=3", "read", Some("spend.jsonl.1")),
            ("/diag unslop --last 4", "read", Some("unslop.jsonl")),
            ("/diag errors --since=1d", "read", Some("audit.jsonl")),
            ("/diagnostics audit", "read", Some("audit.jsonl")),
            ("/logs errors", "read", Some("audit.jsonl")),
            ("/DIAG AUDIT", "read", Some("audit.jsonl")),
        ];
        for (line, action, file) in cases {
            let parsed = parse_line(line);
            assert!(parsed.dispatch, "{line}: {parsed:?}");
            assert_eq!(parsed.command.as_deref(), Some("diag"), "{line}");
            let diag = parsed.diag.expect(line);
            assert_eq!((diag.action, diag.file), (*action, *file), "{line}");
        }
        let full = parse_line("/diag audit --last 5 --event portal.request --since 15m")
            .diag
            .unwrap();
        assert_eq!(full.last, Some(5));
        assert_eq!(full.event.as_deref(), Some("portal.request"));
        assert_eq!(full.since.as_deref(), Some("15m"));
        assert!(parse_line("/diag errors").diag.unwrap().errors);
        assert!(!parse_line("/diag audit").diag.unwrap().errors);
    }

    #[test]
    fn diag_flag_grammar_refuses_and_near_misses_only_suggest() {
        for line in [
            "/diag audit --last",
            "/diag audit --last 0",
            "/diag audit --last 1001",
            "/diag audit --last five",
            "/diag audit --last 5 --last 6",
            "/diag audit --event Portal",
            "/diag audit --event ../x",
            "/diag audit --since 31d",
            "/diag audit --since 10s",
            "/diag audit --file config.yaml",
            "/diag audit ../config.yaml",
            "/diag audit --confirm",
            "/diag audit --dry-run",
            "/diag spend --event x",
            "/diag unslop --since 1h",
            "/diag status --last 5",
            "/diag inject --confirm",
            "/diag audit --rotated=yes",
            "/diag audit --rotated --rotated",
            "/diag audit --last --event x",
        ] {
            let parsed = parse_line(line);
            assert!(!parsed.dispatch, "{line}: {parsed:?}");
            assert!(parsed.diag.is_none(), "{line}");
        }
        for (line, want) in [
            ("/diag audti", "/diag audit"),
            ("/diag injct", "/diag inject"),
            ("/diag stat", "/diag status"),
        ] {
            let parsed = parse_line(line);
            assert!(!parsed.dispatch && parsed.kind == SlashKind::Suggest, "{line}");
            assert!(
                parsed.suggestions.iter().any(|s| s.line == want),
                "{line}: {:?}",
                parsed.suggestions
            );
        }
        let unknown = parse_line("/diag cat config.yaml");
        assert!(!unknown.dispatch && unknown.diag.is_none());
        let near_root = parse_line("/diagnose");
        assert!(!near_root.dispatch);
    }

    #[test]
    fn diag_aliases_collide_with_no_slash_root() {
        for alias in DIAG_ALIASES.iter().chain(["diag"].iter()) {
            assert_eq!(
                COMMANDS.iter().filter(|c| *c == alias).count(),
                usize::from(*alias == "diag"),
                "{alias}"
            );
            assert!(!crate::netconnect::slash::CANDIDATE_ALIASES.contains(alias), "{alias}");
            assert!(
                !matches!(resolve_command(alias).0, Some(cmd) if cmd != "diag"),
                "{alias}"
            );
        }
        assert!(!DIAG_ALIASES.contains(&"log") && !DIAG_ALIASES.contains(&"loop"));
        // /net diag stays the netconnect subcommand.
        assert_eq!(parse_line("/net diag").command.as_deref(), Some("net"));
    }

    #[test]
    fn a_bare_web_query_suggests_a_search_without_dispatching() {
        let parsed = parse_line("/web tokio select macro");
        assert!(!parsed.dispatch);
        assert_eq!(parsed.kind, SlashKind::Suggest);
        assert_eq!(parsed.suggestions[0].line, "/web search tokio select macro");
    }
}
