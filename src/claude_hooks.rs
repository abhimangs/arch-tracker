//! Claude Code hooks for the overlay and the agent notices: installs, checks and removes
//! arch-tracker's entries in Claude Code's settings.json.
//!
//! Every entry runs `arch-tracker hook` asynchronously (exec form, no shell), so Claude never
//! waits on it. Editing is surgical: only the text of arch-tracker's own entries inside "hooks"
//! changes; every other byte of the file stays as it was. An entry already in place is left
//! alone, a wrong one is replaced on its own, duplicates are removed, and a file that is not
//! valid JSON (or whose "hooks" can't be read) is never touched.

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

/// The program and argument every entry runs.
pub const PROGRAM: &str = "arch-tracker";
pub const ARG: &str = "hook";

/// The events arch-tracker listens to: (event, matcher, why).
pub const EVENTS: &[(&str, Option<&str>, &str)] = &[
    (
        "SessionStart",
        None,
        "a Claude session opened: its Clawd appears, asleep",
    ),
    (
        "UserPromptSubmit",
        None,
        "you sent a prompt: Clawd starts building",
    ),
    (
        "PreToolUse",
        Some("AskUserQuestion|ExitPlanMode"),
        "Claude asks you a question or shows a plan: needs you",
    ),
    (
        "PermissionRequest",
        None,
        "a permission dialog opened: needs you",
    ),
    (
        "PermissionDenied",
        None,
        "auto mode turned a tool down and Claude carries on",
    ),
    ("PostToolUse", None, "a tool finished: back to building"),
    (
        "PostToolUseFailure",
        None,
        "a tool failed: back to building",
    ),
    (
        "Notification",
        Some("permission_prompt|elicitation_dialog|elicitation_url_dialog|agent_needs_input"),
        "Claude is still waiting on you (a backup for the events above)",
    ),
    (
        "Elicitation",
        None,
        "an MCP server asks you for input: needs you",
    ),
    (
        "ElicitationResult",
        None,
        "you answered the MCP server: back to building",
    ),
    ("Stop", None, "Claude finished its turn: Clawd celebrates"),
    (
        "StopFailure",
        None,
        "the turn ended on an API error: needs you",
    ),
    ("PreCompact", None, "compacting the conversation: building"),
    ("PostCompact", None, "compaction finished"),
    ("SessionEnd", None, "the session closed: its Clawd leaves"),
];

/// The handler every entry holds, its keys in the order Claude Code itself writes them.
#[derive(serde::Serialize, Clone, Copy)]
pub struct Handler {
    #[serde(rename = "type")]
    kind: &'static str,
    command: &'static str,
    args: [&'static str; 1],
    #[serde(rename = "async")]
    background: bool,
}

pub const HANDLER: Handler = Handler {
    kind: "command",
    command: PROGRAM,
    args: [ARG],
    background: true,
};

/// One matcher group: an optional matcher and our handler.
#[derive(serde::Serialize)]
pub struct Group {
    #[serde(skip_serializing_if = "Option::is_none")]
    matcher: Option<&'static str>,
    hooks: [Handler; 1],
}

fn group(matcher: Option<&'static str>) -> Group {
    Group {
        matcher,
        hooks: [HANDLER],
    }
}

/// The handler as a JSON value, for comparisons (key order doesn't matter there).
pub fn handler() -> Value {
    serde_json::to_value(HANDLER).expect("a plain struct")
}

/// Claude Code's user settings file: $CLAUDE_CONFIG_DIR, else ~/.claude, else
/// $XDG_CONFIG_HOME/claude when only that one exists.
pub fn settings_path() -> PathBuf {
    if let Some(dir) = std::env::var_os("CLAUDE_CONFIG_DIR").filter(|v| !v.is_empty()) {
        return PathBuf::from(dir).join("settings.json");
    }
    let home = crate::util::home().join(".claude");
    let xdg = crate::util::xdg("XDG_CONFIG_HOME", ".config").join("claude");
    if !home.exists() && xdg.exists() {
        return xdg.join("settings.json");
    }
    home.join("settings.json")
}

/// Whether a handler is one of arch-tracker's: `arch-tracker hook` in exec or shell form, by
/// name or by path.
pub fn is_ours(h: &Value) -> bool {
    if h["type"] != "command" {
        return false;
    }
    let Some(cmd) = h["command"].as_str() else {
        return false;
    };
    let named = |s: &str| s.rsplit('/').next() == Some(PROGRAM);
    match h.get("args") {
        Some(Value::Array(args)) => {
            named(cmd.trim()) && args.first().and_then(Value::as_str) == Some(ARG)
        }
        _ => {
            let mut words = cmd.split_whitespace();
            words.next().is_some_and(named) && words.next() == Some(ARG)
        }
    }
}

fn matcher_ok(group: &Value, want: Option<&str>) -> bool {
    let have = group.get("matcher");
    match want {
        Some(m) => have.and_then(Value::as_str) == Some(m),
        None => match have {
            None | Some(Value::Null) => true,
            Some(Value::String(s)) => s.is_empty() || s == "*",
            _ => false,
        },
    }
}

/// The state of one event's entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryState {
    Ok,
    Missing,
    /// Present but different from what arch-tracker writes (an older version, a hand edit).
    Outdated,
    /// More than one of arch-tracker's handlers.
    Duplicated,
    /// The event's list can't be read (not a list); arch-tracker leaves it alone.
    Unreadable,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct Status {
    pub path: PathBuf,
    /// The file exists.
    pub exists: bool,
    /// Why the file can't be changed (invalid JSON, "hooks" not an object); None when it can.
    pub error: Option<String>,
    /// Per event in EVENTS: (event, state, why).
    pub events: Vec<(String, EntryState, String)>,
    /// arch-tracker handlers under events it doesn't use (left by an older version).
    pub strays: usize,
    /// "disableAllHooks": true in this file: no hook runs at all.
    pub all_disabled: bool,
}

impl Status {
    /// Every event has exactly the right entry, and nothing else of ours is there.
    pub fn complete(&self) -> bool {
        self.error.is_none()
            && self.strays == 0
            && self.events.iter().all(|e| e.1 == EntryState::Ok)
    }

    /// Nothing of arch-tracker's is in the file.
    pub fn absent(&self) -> bool {
        self.strays == 0
            && self
                .events
                .iter()
                .all(|e| matches!(e.1, EntryState::Missing | EntryState::Unreadable))
    }
}

pub fn status() -> Status {
    status_of(&settings_path())
}

pub fn status_of(path: &Path) -> Status {
    let mut st = Status {
        path: path.to_path_buf(),
        exists: path.exists(),
        error: None,
        events: vec![],
        strays: 0,
        all_disabled: false,
    };
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => {
            st.error = Some(format!("can't read it: {e}"));
            return st;
        }
    };
    let v: Value = if text.trim().is_empty() {
        json!({})
    } else {
        match serde_json::from_str(&text) {
            Ok(v) => v,
            Err(e) => {
                st.error = Some(format!("it is not valid JSON ({e})"));
                return st;
            }
        }
    };
    if !v.is_object() {
        st.error = Some("it is not a JSON object".into());
        return st;
    }
    st.all_disabled = v["disableAllHooks"] == true;
    let hooks = &v["hooks"];
    if !hooks.is_null() && !hooks.is_object() {
        st.error = Some("its \"hooks\" is not an object".into());
    }
    for (event, matcher, why) in EVENTS {
        let state = match &hooks[*event] {
            Value::Null => EntryState::Missing,
            Value::Array(groups) => {
                let mine: Vec<(&Value, &Value)> = groups
                    .iter()
                    .flat_map(|g| {
                        g["hooks"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter(|h| is_ours(h))
                            .map(move |h| (g, h))
                    })
                    .collect();
                match mine.as_slice() {
                    [] => EntryState::Missing,
                    [(g, h)] if matcher_ok(g, *matcher) && **h == handler() => EntryState::Ok,
                    [_] => EntryState::Outdated,
                    _ => EntryState::Duplicated,
                }
            }
            _ => EntryState::Unreadable,
        };
        st.events.push((event.to_string(), state, why.to_string()));
    }
    if let Some(obj) = hooks.as_object() {
        st.strays = obj
            .iter()
            .filter(|(k, _)| !EVENTS.iter().any(|e| e.0 == k.as_str()))
            .filter_map(|(_, v)| v.as_array())
            .flatten()
            .filter_map(|g| g["hooks"].as_array())
            .flatten()
            .filter(|h| is_ours(h))
            .count();
    }
    st
}

/// What install or remove did.
#[derive(Debug, Default, serde::Serialize)]
pub struct Outcome {
    pub added: Vec<String>,
    pub replaced: Vec<String>,
    pub removed: Vec<String>,
    /// Events whose list can't be read; left alone.
    pub skipped: Vec<String>,
    /// The copy of the file from before this change, when one was made.
    pub backup: Option<PathBuf>,
}

impl Outcome {
    pub fn changed(&self) -> bool {
        !(self.added.is_empty() && self.replaced.is_empty() && self.removed.is_empty())
    }
}

pub fn install() -> Result<Outcome> {
    apply(&settings_path(), true)
}

pub fn remove() -> Result<Outcome> {
    apply(&settings_path(), false)
}

/// Brings the file in line (install) or takes every arch-tracker entry out (remove), retrying
/// when something else (Claude Code) writes the file meanwhile.
pub fn apply(path: &Path, install: bool) -> Result<Outcome> {
    // Write through a symlink (dotfiles) to the file it points at.
    let target = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    for _ in 0..5 {
        let before = match std::fs::read_to_string(&target) {
            Ok(t) => Some(t),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e).with_context(|| format!("reading {}", target.display())),
        };
        let (after, mut out) = edit(before.as_deref().unwrap_or(""), install)?;
        if !out.changed() {
            return Ok(out);
        }
        if let Some(b) = &before {
            let bak = backup_path(&target);
            std::fs::write(&bak, b).with_context(|| format!("writing {}", bak.display()))?;
            out.backup = Some(bak);
        }
        match write_if_unchanged(&target, before.as_deref(), &after)? {
            true => return Ok(out),
            false => continue,
        }
    }
    bail!(
        "{} kept changing while arch-tracker tried to edit it; try again",
        target.display()
    )
}

pub fn backup_path(target: &Path) -> PathBuf {
    let name = target
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "settings.json".into());
    target.with_file_name(format!("{name}.arch-tracker.bak"))
}

/// Replaces the file atomically (same directory, same permissions), unless its content is no
/// longer `before`: then nothing is written and false comes back.
fn write_if_unchanged(target: &Path, before: Option<&str>, after: &str) -> Result<bool> {
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    let dir = target.parent().context("settings.json has no folder")?;
    std::fs::create_dir_all(dir)?;
    let tmp = dir.join(format!(
        ".{}.arch-tracker-{}.tmp",
        target
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default(),
        std::process::id()
    ));
    let mode = std::fs::metadata(target)
        .map(|m| m.permissions().mode() & 0o7777)
        .unwrap_or(0o644);
    {
        let mut f =
            std::fs::File::create(&tmp).with_context(|| format!("writing {}", tmp.display()))?;
        f.write_all(after.as_bytes())?;
        f.sync_all()?;
    }
    let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(mode));
    let now = std::fs::read_to_string(target).ok();
    if now.as_deref() != before {
        let _ = std::fs::remove_file(&tmp);
        return Ok(false);
    }
    std::fs::rename(&tmp, target).with_context(|| format!("replacing {}", target.display()))?;
    Ok(true)
}

/// The new text and what changed. Pure: the file's text in, the edited text out.
pub fn edit(text: &str, install: bool) -> Result<(String, Outcome)> {
    let mut text = if text.trim().is_empty() {
        String::new()
    } else {
        text.to_string()
    };
    let original: Value = if text.is_empty() {
        json!({})
    } else {
        serde_json::from_str(&text)
            .context("settings.json is not valid JSON, so arch-tracker leaves it alone")?
    };
    if !original.is_object() {
        bail!("settings.json is not a JSON object, so arch-tracker leaves it alone");
    }
    if !original["hooks"].is_null() && !original["hooks"].is_object() {
        bail!("\"hooks\" in settings.json is not an object, so arch-tracker leaves it alone");
    }
    let created = text.is_empty();
    if created {
        if !install {
            return Ok((String::new(), Outcome::default()));
        }
        text = "{}\n".into();
    }
    let mut out = Outcome::default();
    // One fix at a time, re-reading the text after each: simple, and every edit sees fresh spans.
    for _ in 0..500 {
        let doc = cst::parse(&text)?;
        let Some((fix, what)) = next_fix(&text, &doc, install)? else {
            break;
        };
        text = fix.apply(&text);
        match what {
            Did::Added(e) => push_once(&mut out.added, e),
            Did::Replaced(e) => push_once(&mut out.replaced, e),
            Did::Removed(e) => push_once(&mut out.removed, e),
        }
    }
    // A replaced entry is not also "added" or "removed".
    let replaced = out.replaced.clone();
    out.added.retain(|e| !replaced.contains(e));
    out.removed
        .retain(|e| !replaced.contains(e) && !out.added.contains(e));
    if let Value::Object(hooks) = &original["hooks"] {
        for (event, v) in hooks {
            if !v.is_array() && EVENTS.iter().any(|e| e.0 == event.as_str()) {
                out.skipped.push(event.clone());
            }
        }
    }
    // Safety net: apart from arch-tracker's own handlers the file means exactly what it did.
    let new: Value = serde_json::from_str(&text).context("the edit produced invalid JSON")?;
    if strip_ours(&new) != strip_ours(&original) {
        bail!(
            "internal error: the edit would change more than arch-tracker's hooks; nothing was written"
        );
    }
    Ok((text, out))
}

fn push_once(v: &mut Vec<String>, e: String) {
    if !v.contains(&e) {
        v.push(e);
    }
}

/// The settings with every arch-tracker handler (and any group, list or "hooks" object left
/// empty by taking them out) removed.
fn strip_ours(v: &Value) -> Value {
    let mut v = v.clone();
    let Some(hooks) = v.get_mut("hooks").and_then(Value::as_object_mut) else {
        return v;
    };
    let mut emptied = vec![];
    for (event, groups) in hooks.iter_mut() {
        let Some(list) = groups.as_array_mut() else {
            continue;
        };
        let had = list.len();
        list.retain_mut(|g| match g.get_mut("hooks").and_then(Value::as_array_mut) {
            Some(hs) => {
                let n = hs.len();
                hs.retain(|h| !is_ours(h));
                !(hs.is_empty() && n > 0)
            }
            None => true,
        });
        if list.is_empty() && had > 0 {
            emptied.push(event.clone());
        }
    }
    for e in emptied {
        hooks.remove(&e);
    }
    if hooks.is_empty() {
        v.as_object_mut().map(|o| o.remove("hooks"));
    }
    v
}

enum Did {
    Added(String),
    Replaced(String),
    Removed(String),
}

/// The first change the text still needs, if any.
fn next_fix(text: &str, doc: &cst::Node, install: bool) -> Result<Option<(cst::Edit, Did)>> {
    let fmt = cst::Format::detect(text);
    let Some(top) = doc.members() else {
        bail!("settings.json is not a JSON object");
    };
    let hooks = top.iter().find(|m| m.key == "hooks");
    let Some(hooks) = hooks else {
        if !install {
            return Ok(None);
        }
        let (event, matcher, _) = EVENTS[0];
        let value = std::collections::BTreeMap::from([(event, [group(matcher)])]);
        return Ok(Some((
            cst::insert_member(text, doc, "hooks", &value, &fmt),
            Did::Added(event.into()),
        )));
    };
    let Some(events) = hooks.value.members() else {
        return Ok(None); // not an object: edit() refuses before this
    };
    // Our handlers, wherever they are: (event index, group index, handler index).
    let mut mine: Vec<(usize, usize, usize)> = vec![];
    for (ei, ev) in events.iter().enumerate() {
        let Some(groups) = ev.value.items() else {
            continue;
        };
        for (gi, g) in groups.iter().enumerate() {
            let Some(hs) = g.member("hooks").and_then(|h| h.items()) else {
                continue;
            };
            for (hi, h) in hs.iter().enumerate() {
                if is_ours(&h.value(text)?) {
                    mine.push((ei, gi, hi));
                }
            }
        }
    }
    let wanted = |name: &str| {
        if install {
            EVENTS.iter().find(|e| e.0 == name)
        } else {
            None
        }
    };
    // 1. Handlers to take out: under events we don't use (or all of them, when removing),
    //    duplicates, and ones in a group with the wrong matcher.
    for (ei, ev) in events.iter().enumerate() {
        let here: Vec<&(usize, usize, usize)> = mine.iter().filter(|m| m.0 == ei).collect();
        if here.is_empty() {
            continue;
        }
        let groups = ev.value.items().unwrap_or(&[]);
        let keep = wanted(&ev.key).and_then(|(_, matcher, _)| {
            // The best one to keep: right matcher and exactly our handler, else right matcher.
            let ok = |m: &&&(usize, usize, usize)| {
                groups
                    .get(m.1)
                    .is_some_and(|g| matcher_ok(&g.value(text).unwrap_or(Value::Null), *matcher))
            };
            let exact = here.iter().find(|m| {
                ok(m)
                    && groups[m.1]
                        .member("hooks")
                        .and_then(|h| h.items())
                        .and_then(|hs| hs.get(m.2))
                        .and_then(|h| h.value(text).ok())
                        == Some(handler())
            });
            exact.or_else(|| here.iter().find(|m| ok(m))).copied()
        });
        if let Some(m) = here.iter().rev().find(|m| Some(**m) != keep) {
            let edit = remove_handler(doc, events, m.0, m.1, m.2, install);
            return Ok(Some((edit, Did::Removed(ev.key.clone()))));
        }
        // 2. The one we keep: replace it when it differs from ours.
        if let Some(k) = keep {
            let h = &groups[k.1]
                .member("hooks")
                .and_then(|h| h.items())
                .unwrap_or(&[])[k.2];
            if h.value(text)? != handler() {
                let edit = cst::replace(text, h, &HANDLER, &fmt);
                return Ok(Some((edit, Did::Replaced(ev.key.clone()))));
            }
        }
    }
    if !install {
        return Ok(None);
    }
    // 3. Events with no handler of ours: add our group to the end of their list.
    for (event, matcher, _) in EVENTS {
        let has = events
            .iter()
            .position(|e| e.key == *event)
            .map(|ei| mine.iter().any(|m| m.0 == ei));
        match has {
            Some(true) => continue,
            Some(false) => {
                let ev = events
                    .iter()
                    .find(|e| e.key == *event)
                    .expect("found above");
                let Some(_) = ev.value.items() else { continue }; // unreadable: left alone
                let edit = cst::append_item(text, &ev.value, &group(*matcher), &fmt);
                return Ok(Some((edit, Did::Added(event.to_string()))));
            }
            None => {
                let edit = cst::insert_member(text, &hooks.value, event, &[group(*matcher)], &fmt);
                return Ok(Some((edit, Did::Added(event.to_string()))));
            }
        }
    }
    Ok(None)
}

/// Takes one handler out; its group too when it held nothing else, the event's list when that
/// was its last group, and (when removing) "hooks" itself when nothing is left in it.
fn remove_handler(
    doc: &cst::Node,
    events: &[cst::Member],
    ei: usize,
    gi: usize,
    hi: usize,
    install: bool,
) -> cst::Edit {
    let groups_node = &events[ei].value;
    let groups = groups_node.items().unwrap_or(&[]);
    let g = &groups[gi];
    let hs_node = g.member("hooks").expect("handler found in it");
    let hs = hs_node.items().unwrap_or(&[]);
    if hs.len() > 1 {
        return cst::remove_item(hs_node, hi);
    }
    if groups.len() > 1 {
        return cst::remove_item(groups_node, gi);
    }
    let hooks = doc.member("hooks").expect("hooks found before");
    if events.len() > 1 || install {
        return cst::remove_member(hooks, ei);
    }
    let top_index = doc
        .members()
        .unwrap_or(&[])
        .iter()
        .position(|m| m.key == "hooks")
        .unwrap_or(0);
    cst::remove_member(doc, top_index)
}

/// A JSON reader that keeps where every value sits in the text, and the edits made with it.
pub(crate) mod cst {
    use anyhow::{Result, bail};
    use serde_json::Value;

    #[derive(Debug, Clone)]
    pub struct Member {
        pub key: String,
        pub key_start: usize,
        pub value: Node,
    }

    #[derive(Debug, Clone)]
    pub enum Node {
        Object {
            start: usize,
            end: usize,
            members: Vec<Member>,
        },
        Array {
            start: usize,
            end: usize,
            items: Vec<Node>,
        },
        Scalar {
            start: usize,
            end: usize,
        },
    }

    impl Node {
        pub fn span(&self) -> (usize, usize) {
            match self {
                Node::Object { start, end, .. }
                | Node::Array { start, end, .. }
                | Node::Scalar { start, end } => (*start, *end),
            }
        }
        pub fn members(&self) -> Option<&[Member]> {
            match self {
                Node::Object { members, .. } => Some(members),
                _ => None,
            }
        }
        pub fn items(&self) -> Option<&[Node]> {
            match self {
                Node::Array { items, .. } => Some(items),
                _ => None,
            }
        }
        pub fn member(&self, key: &str) -> Option<&Node> {
            self.members()?
                .iter()
                .find(|m| m.key == key)
                .map(|m| &m.value)
        }
        pub fn value(&self, text: &str) -> Result<Value> {
            let (s, e) = self.span();
            Ok(serde_json::from_str(&text[s..e])?)
        }
    }

    pub fn parse(text: &str) -> Result<Node> {
        let mut p = Parser {
            b: text.as_bytes(),
            i: 0,
            text,
        };
        p.ws();
        let n = p.value(0)?;
        p.ws();
        if p.i != p.b.len() {
            bail!("unexpected text after the JSON value at byte {}", p.i);
        }
        Ok(n)
    }

    struct Parser<'a> {
        b: &'a [u8],
        i: usize,
        text: &'a str,
    }

    impl Parser<'_> {
        fn ws(&mut self) {
            while self.i < self.b.len() && matches!(self.b[self.i], b' ' | b'\t' | b'\n' | b'\r') {
                self.i += 1;
            }
        }
        fn value(&mut self, depth: usize) -> Result<Node> {
            if depth > 128 {
                bail!("JSON nested too deeply");
            }
            let start = self.i;
            match self.b.get(self.i) {
                Some(b'{') => {
                    self.i += 1;
                    let mut members = vec![];
                    self.ws();
                    if self.b.get(self.i) == Some(&b'}') {
                        self.i += 1;
                        return Ok(Node::Object {
                            start,
                            end: self.i,
                            members,
                        });
                    }
                    loop {
                        self.ws();
                        let key_start = self.i;
                        let key = self.string()?;
                        self.ws();
                        if self.b.get(self.i) != Some(&b':') {
                            bail!("expected ':' at byte {}", self.i);
                        }
                        self.i += 1;
                        self.ws();
                        let value = self.value(depth + 1)?;
                        members.push(Member {
                            key,
                            key_start,
                            value,
                        });
                        self.ws();
                        match self.b.get(self.i) {
                            Some(b',') => self.i += 1,
                            Some(b'}') => {
                                self.i += 1;
                                return Ok(Node::Object {
                                    start,
                                    end: self.i,
                                    members,
                                });
                            }
                            _ => bail!("expected ',' or '}}' at byte {}", self.i),
                        }
                    }
                }
                Some(b'[') => {
                    self.i += 1;
                    let mut items = vec![];
                    self.ws();
                    if self.b.get(self.i) == Some(&b']') {
                        self.i += 1;
                        return Ok(Node::Array {
                            start,
                            end: self.i,
                            items,
                        });
                    }
                    loop {
                        self.ws();
                        items.push(self.value(depth + 1)?);
                        self.ws();
                        match self.b.get(self.i) {
                            Some(b',') => self.i += 1,
                            Some(b']') => {
                                self.i += 1;
                                return Ok(Node::Array {
                                    start,
                                    end: self.i,
                                    items,
                                });
                            }
                            _ => bail!("expected ',' or ']' at byte {}", self.i),
                        }
                    }
                }
                Some(b'"') => {
                    self.string()?;
                    Ok(Node::Scalar { start, end: self.i })
                }
                Some(_) => {
                    while self.i < self.b.len()
                        && !matches!(
                            self.b[self.i],
                            b',' | b'}' | b']' | b' ' | b'\t' | b'\n' | b'\r'
                        )
                    {
                        self.i += 1;
                    }
                    if self.i == start {
                        bail!("expected a value at byte {start}");
                    }
                    serde_json::from_str::<Value>(&self.text[start..self.i])?;
                    Ok(Node::Scalar { start, end: self.i })
                }
                None => bail!("unexpected end of JSON"),
            }
        }
        fn string(&mut self) -> Result<String> {
            let start = self.i;
            if self.b.get(self.i) != Some(&b'"') {
                bail!("expected a string at byte {start}");
            }
            self.i += 1;
            while self.i < self.b.len() {
                match self.b[self.i] {
                    b'\\' => self.i += 2,
                    b'"' => {
                        self.i += 1;
                        return Ok(serde_json::from_str(&self.text[start..self.i])?);
                    }
                    _ => self.i += 1,
                }
            }
            bail!("unterminated string at byte {start}")
        }
    }

    /// How the file is laid out: its indent unit, or none for a one-line file.
    pub struct Format {
        pub unit: Option<String>,
    }

    impl Format {
        pub fn detect(text: &str) -> Format {
            let unit = text.lines().skip(1).find_map(|l| {
                let ws: String = l.chars().take_while(|c| *c == ' ' || *c == '\t').collect();
                (!ws.is_empty() && l.len() > ws.len()).then_some(ws)
            });
            let unit = match unit {
                Some(u) if u.starts_with('\t') => Some("\t".to_string()),
                Some(u) => Some(" ".repeat(u.len().clamp(1, 8))),
                None if text.contains('\n') && text.trim().len() > 2 => Some("  ".into()),
                None => None,
            };
            // A file with nothing in it yet ("{}") gets Claude Code's own two spaces.
            let unit = if text.trim() == "{}" {
                Some("  ".into())
            } else {
                unit
            };
            Format { unit }
        }

        /// The value as text, its lines after the first indented by `base`.
        fn render<T: serde::Serialize + ?Sized>(&self, v: &T, base: &str) -> String {
            match &self.unit {
                None => serde_json::to_string(v).unwrap_or_default(),
                Some(unit) => {
                    let mut buf = vec![];
                    let f = serde_json::ser::PrettyFormatter::with_indent(unit.as_bytes());
                    let mut ser = serde_json::Serializer::with_formatter(&mut buf, f);
                    serde::Serialize::serialize(v, &mut ser).expect("serializing a JSON value");
                    let s = String::from_utf8(buf).expect("JSON is UTF-8");
                    s.replace('\n', &format!("\n{base}"))
                }
            }
        }
    }

    /// Replace text[start..end] with `text`.
    pub struct Edit {
        pub start: usize,
        pub end: usize,
        pub text: String,
    }

    impl Edit {
        pub fn apply(&self, s: &str) -> String {
            let mut out = String::with_capacity(s.len() + self.text.len());
            out.push_str(&s[..self.start]);
            out.push_str(&self.text);
            out.push_str(&s[self.end..]);
            out
        }
    }

    /// The whitespace that starts the line `pos` is on.
    fn indent_at(text: &str, pos: usize) -> &str {
        let line = text[..pos].rfind('\n').map_or(0, |i| i + 1);
        let rest = &text[line..];
        let n = rest.len() - rest.trim_start_matches([' ', '\t']).len();
        &rest[..n]
    }

    /// Whether `pos` is the first non-blank character of its line.
    fn starts_line(text: &str, pos: usize) -> bool {
        let line = text[..pos].rfind('\n').map_or(0, |i| i + 1);
        text[line..pos].chars().all(|c| c == ' ' || c == '\t')
    }

    fn entry<T: serde::Serialize + ?Sized>(
        key: Option<&str>,
        v: &T,
        fmt: &Format,
        base: &str,
    ) -> String {
        let body = fmt.render(v, base);
        match key {
            Some(k) => {
                let k = serde_json::to_string(k).unwrap_or_default();
                if fmt.unit.is_some() {
                    format!("{k}: {body}")
                } else {
                    format!("{k}:{body}")
                }
            }
            None => body,
        }
    }

    /// Adds an item (key = None) or member at the end of an array or object.
    fn append<T: serde::Serialize + ?Sized>(
        text: &str,
        container: &Node,
        key: Option<&str>,
        v: &T,
        fmt: &Format,
    ) -> Edit {
        let (start, end) = container.span();
        let last = match container {
            Node::Object { members, .. } => members.last().map(|m| (m.key_start, m.value.span().1)),
            Node::Array { items, .. } => items.last().map(|n| n.span()),
            Node::Scalar { .. } => None,
        };
        let (open, close) = if matches!(container, Node::Object { .. }) {
            ('{', '}')
        } else {
            ('[', ']')
        };
        match (last, &fmt.unit) {
            (Some((ls, le)), Some(_)) if starts_line(text, ls) => {
                let base = indent_at(text, ls).to_string();
                Edit {
                    start: le,
                    end: le,
                    text: format!(",\n{base}{}", entry(key, v, fmt, &base)),
                }
            }
            (Some((_, le)), _) => {
                let sep = if fmt.unit.is_some() { ", " } else { "," };
                let flat = Format { unit: None };
                Edit {
                    start: le,
                    end: le,
                    text: format!("{sep}{}", entry(key, v, &flat, "")),
                }
            }
            (None, Some(unit)) => {
                let outer = indent_at(text, start).to_string();
                let inner = format!("{outer}{unit}");
                Edit {
                    start,
                    end,
                    text: format!(
                        "{open}\n{inner}{}\n{outer}{close}",
                        entry(key, v, fmt, &inner)
                    ),
                }
            }
            (None, None) => Edit {
                start,
                end,
                text: format!("{open}{}{close}", entry(key, v, fmt, "")),
            },
        }
    }

    pub fn insert_member<T: serde::Serialize + ?Sized>(
        text: &str,
        obj: &Node,
        key: &str,
        v: &T,
        fmt: &Format,
    ) -> Edit {
        append(text, obj, Some(key), v, fmt)
    }

    pub fn append_item<T: serde::Serialize + ?Sized>(
        text: &str,
        arr: &Node,
        v: &T,
        fmt: &Format,
    ) -> Edit {
        append(text, arr, None, v, fmt)
    }

    pub fn replace<T: serde::Serialize + ?Sized>(
        text: &str,
        node: &Node,
        v: &T,
        fmt: &Format,
    ) -> Edit {
        let (start, end) = node.span();
        let base = indent_at(text, start).to_string();
        let one_line = !text[start..end].contains('\n');
        let flat = Format { unit: None };
        let body = if one_line && fmt.unit.is_some() {
            // Keep a one-line handler on one line, in the file's spacing.
            serde_json::to_string(v)
                .unwrap_or_default()
                .replace("\":", "\": ")
                .replace(",\"", ", \"")
        } else if one_line {
            flat.render(v, "")
        } else {
            fmt.render(v, &base)
        };
        Edit {
            start,
            end,
            text: body,
        }
    }

    /// Removes the i-th item and the comma and space that separate it from its neighbour.
    fn remove(container: &Node, spans: &[(usize, usize)], i: usize) -> Edit {
        let (cs, ce) = container.span();
        if spans.len() == 1 {
            let empty = if matches!(container, Node::Object { .. }) {
                "{}"
            } else {
                "[]"
            };
            return Edit {
                start: cs,
                end: ce,
                text: empty.into(),
            };
        }
        let (s, e) = spans[i];
        if i + 1 < spans.len() {
            Edit {
                start: s,
                end: spans[i + 1].0,
                text: String::new(),
            }
        } else {
            Edit {
                start: spans[i - 1].1,
                end: e,
                text: String::new(),
            }
        }
    }

    pub fn remove_item(arr: &Node, i: usize) -> Edit {
        let spans: Vec<(usize, usize)> =
            arr.items().unwrap_or(&[]).iter().map(Node::span).collect();
        remove(arr, &spans, i)
    }

    pub fn remove_member(obj: &Node, i: usize) -> Edit {
        let spans: Vec<(usize, usize)> = obj
            .members()
            .unwrap_or(&[])
            .iter()
            .map(|m| (m.key_start, m.value.span().1))
            .collect();
        remove(obj, &spans, i)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A settings file shaped like Claude Code's own (two-space indent), with someone else's
    /// hooks in it.
    const THEIRS: &str = r#"{
  "model": "opus",
  "hooks": {
    "Stop": [
      {
        "hooks": [
          {
            "type": "command",
            "command": "notify-send done"
          }
        ]
      }
    ],
    "PreToolUse": [
      {
        "matcher": "Bash",
        "hooks": [
          {
            "type": "command",
            "command": "/opt/guard.sh"
          }
        ]
      }
    ]
  },
  "theme": "dark"
}
"#;

    fn ours_in(text: &str) -> usize {
        let v: Value = serde_json::from_str(text).unwrap();
        v["hooks"]
            .as_object()
            .into_iter()
            .flatten()
            .filter_map(|(_, v)| v.as_array())
            .flatten()
            .filter_map(|g| g["hooks"].as_array())
            .flatten()
            .filter(|h| is_ours(h))
            .count()
    }

    fn status_text(text: &str) -> Status {
        let dir =
            std::env::temp_dir().join(format!("at-hooks-{}-{}", std::process::id(), text.len()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("settings.json");
        std::fs::write(&p, text).unwrap();
        let s = status_of(&p);
        let _ = std::fs::remove_dir_all(&dir);
        s
    }

    #[test]
    fn install_adds_every_event_once_and_keeps_everything_else() {
        let (text, out) = edit(THEIRS, true).unwrap();
        assert_eq!(out.added.len(), EVENTS.len(), "{out:?}");
        assert!(out.replaced.is_empty() && out.removed.is_empty());
        assert_eq!(ours_in(&text), EVENTS.len());
        // Their hooks and settings are untouched, and the file keeps its layout.
        assert_eq!(
            strip_ours(&serde_json::from_str(&text).unwrap()),
            serde_json::from_str::<Value>(THEIRS).unwrap()
        );
        assert!(text.starts_with("{\n  \"model\": \"opus\",\n  \"hooks\": {\n    \"Stop\": [\n"));
        assert!(text.ends_with("  \"theme\": \"dark\"\n}\n"));
        assert!(text.contains("\"command\": \"notify-send done\""));
        assert!(text.contains(
            "{\n            \"type\": \"command\",\n            \"command\": \"arch-tracker\",\n            \"args\": [\n              \"hook\"\n            ],\n            \"async\": true\n          }"
        ));
        assert!(status_text(&text).complete());
        // Again: nothing to do, not a byte changes.
        let (again, out) = edit(&text, true).unwrap();
        assert!(!out.changed(), "{out:?}");
        assert_eq!(again, text);
    }

    #[test]
    fn remove_takes_out_exactly_what_install_added() {
        let (installed, _) = edit(THEIRS, true).unwrap();
        let (removed, out) = edit(&installed, false).unwrap();
        assert_eq!(out.removed.len(), EVENTS.len(), "{out:?}");
        assert_eq!(removed, THEIRS);
        // Removing again does nothing.
        let (again, out) = edit(&removed, false).unwrap();
        assert!(!out.changed());
        assert_eq!(again, THEIRS);
    }

    #[test]
    fn a_file_without_hooks_or_without_anything() {
        let plain = "{\n  \"model\": \"opus\"\n}\n";
        let (text, out) = edit(plain, true).unwrap();
        assert_eq!(out.added.len(), EVENTS.len());
        assert!(
            text.starts_with(
                "{\n  \"model\": \"opus\",\n  \"hooks\": {\n    \"SessionStart\": [\n"
            )
        );
        let (back, _) = edit(&text, false).unwrap();
        assert_eq!(back, plain);
        // Missing or empty file: created with just the hooks.
        let (text, out) = edit("", true).unwrap();
        assert_eq!(out.added.len(), EVENTS.len());
        assert_eq!(ours_in(&text), EVENTS.len());
        let (text, _) = edit("{}", true).unwrap();
        assert!(text.starts_with("{\n  \"hooks\": {\n"));
        // A one-line file stays on one line.
        let (text, _) = edit(r#"{"model":"opus"}"#, true).unwrap();
        assert!(!text.contains('\n'), "{text}");
        assert_eq!(ours_in(&text), EVENTS.len());
        assert_eq!(edit(&text, false).unwrap().0, r#"{"model":"opus"}"#);
    }

    #[test]
    fn a_wrong_entry_is_replaced_on_its_own_and_duplicates_go() {
        let (mut text, _) = edit(THEIRS, true).unwrap();
        // Hand edits: Stop's entry in shell form, a second copy of PostToolUse's, a stale
        // event from an older version, and PreToolUse's matcher changed.
        let v: Value = serde_json::from_str(&text).unwrap();
        let mut v2 = v.clone();
        let stop = v2["hooks"]["Stop"].as_array_mut().unwrap();
        let mine = stop.iter_mut().find(|g| is_ours(&g["hooks"][0])).unwrap();
        mine["hooks"][0] = json!({"type": "command", "command": "/usr/bin/arch-tracker hook"});
        let post = v2["hooks"]["PostToolUse"].as_array_mut().unwrap();
        post.push(json!({"hooks": [handler()]}));
        v2["hooks"]["SubagentStop"] = json!([{"hooks": [handler()]}]);
        let pre = v2["hooks"]["PreToolUse"].as_array_mut().unwrap();
        let mine = pre.iter_mut().find(|g| is_ours(&g["hooks"][0])).unwrap();
        mine["matcher"] = json!("Bash");
        text = serde_json::to_string_pretty(&v2).unwrap();
        let st = status_text(&text);
        assert!(!st.complete());
        assert_eq!(st.strays, 1);
        let state = |e: &str| st.events.iter().find(|x| x.0 == e).unwrap().1;
        assert_eq!(state("Stop"), EntryState::Outdated);
        assert_eq!(state("PostToolUse"), EntryState::Duplicated);
        assert_eq!(state("PreToolUse"), EntryState::Outdated);
        let (fixed, out) = edit(&text, true).unwrap();
        assert!(out.replaced.contains(&"Stop".to_string()), "{out:?}");
        assert!(out.removed.contains(&"SubagentStop".to_string()), "{out:?}");
        assert!(status_text(&fixed).complete(), "{fixed}");
        // Everything that isn't ours is as before.
        assert_eq!(
            strip_ours(&serde_json::from_str(&fixed).unwrap()),
            serde_json::from_str::<Value>(THEIRS).unwrap()
        );
        // The guard on Bash is still there, alone in its group.
        let f: Value = serde_json::from_str(&fixed).unwrap();
        assert!(
            f["hooks"]["PreToolUse"]
                .as_array()
                .unwrap()
                .iter()
                .any(|g| g["matcher"] == "Bash"
                    && g["hooks"].as_array().unwrap().len() == 1
                    && g["hooks"][0]["command"] == "/opt/guard.sh")
        );
    }

    #[test]
    fn a_handler_sharing_a_group_with_someone_elses_is_taken_out_alone() {
        let text = r#"{
  "hooks": {
    "Stop": [
      {
        "hooks": [
          { "type": "command", "command": "notify-send done" },
          { "type": "command", "command": "arch-tracker", "args": ["hook"], "async": true }
        ]
      }
    ]
  }
}"#;
        let (out_text, out) = edit(text, false).unwrap();
        assert_eq!(out.removed, vec!["Stop".to_string()]);
        let v: Value = serde_json::from_str(&out_text).unwrap();
        assert_eq!(v["hooks"]["Stop"][0]["hooks"].as_array().unwrap().len(), 1);
        assert_eq!(
            v["hooks"]["Stop"][0]["hooks"][0]["command"],
            "notify-send done"
        );
        // Installing keeps that one (right matcher, right handler) instead of adding another.
        let (again, out) = edit(text, true).unwrap();
        assert!(!out.removed.contains(&"Stop".to_string()), "{out:?}");
        assert_eq!(
            serde_json::from_str::<Value>(&again).unwrap()["hooks"]["Stop"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn files_it_cannot_read_are_left_alone() {
        assert!(edit("{ \"hooks\": [1, 2] }", true).is_err());
        assert!(edit("{ not json", true).is_err());
        assert!(edit("[1, 2]", true).is_err());
        // An event whose value isn't a list: left as it is, the rest installed.
        let (text, out) =
            edit("{\n  \"hooks\": {\n    \"Stop\": \"oops\"\n  }\n}\n", true).unwrap();
        assert_eq!(out.skipped, vec!["Stop".to_string()]);
        let v: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(v["hooks"]["Stop"], "oops");
        assert_eq!(ours_in(&text), EVENTS.len() - 1);
        let st = status_text(&text);
        assert_eq!(
            st.events.iter().find(|e| e.0 == "Stop").unwrap().1,
            EntryState::Unreadable
        );
    }

    #[test]
    fn recognises_its_own_handlers_only() {
        assert!(is_ours(&handler()));
        assert!(is_ours(
            &json!({"type": "command", "command": "/usr/bin/arch-tracker", "args": ["hook"]})
        ));
        assert!(is_ours(
            &json!({"type": "command", "command": "arch-tracker hook"})
        ));
        assert!(!is_ours(
            &json!({"type": "command", "command": "arch-tracker", "args": ["status"]})
        ));
        assert!(!is_ours(
            &json!({"type": "command", "command": "my-arch-tracker hook"})
        ));
        assert!(!is_ours(
            &json!({"type": "http", "url": "http://localhost/arch-tracker hook"})
        ));
        assert!(!is_ours(
            &json!({"type": "command", "command": "echo arch-tracker hook"})
        ));
    }

    #[test]
    fn writes_through_a_symlink_atomically_with_a_backup() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("at-hooks-link-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("dotfiles")).unwrap();
        let real = dir.join("dotfiles/settings.json");
        std::fs::write(&real, THEIRS).unwrap();
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o600)).unwrap();
        let link = dir.join("settings.json");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let out = apply(&link, true).unwrap();
        assert!(out.changed());
        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            std::fs::metadata(&real).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            std::fs::read_to_string(out.backup.unwrap()).unwrap(),
            THEIRS
        );
        assert!(status_of(&link).complete());
        let out = apply(&link, true).unwrap();
        assert!(!out.changed());
        apply(&link, false).unwrap();
        assert_eq!(std::fs::read_to_string(&real).unwrap(), THEIRS);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
