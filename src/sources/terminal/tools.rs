//! Recognizes AI tools and other programs from a command line, and maps folders to projects.

use crate::config::Tool;
use crate::util;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

const INTERPRETERS: [&str; 12] = [
    "node", "bun", "deno", "python", "python3", "uv", "uvx", "npx", "pnpm", "ruby", "bunx", "tsx",
];

fn basename(s: &str) -> &str {
    s.rsplit('/').next().unwrap_or(s)
}

/// The folders of a path that name what is installed there: the packages under node_modules
/// ("@anthropic-ai/claude-code/cli.js") and the program of a versions folder
/// ("claude/versions/2.1.3"). Any other folder is the user's own ("~/work/amp/run.py" is not Amp).
fn install_segments(path: &str) -> Vec<String> {
    let segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    let mut out = vec![];
    if let Some(i) = segs.iter().rposition(|s| *s == "node_modules") {
        out.extend(segs[i + 1..].iter().map(|s| s.to_string()));
    }
    for w in segs.windows(2) {
        if w[1] == "versions" {
            out.push(w[0].to_string());
        }
    }
    out
}

/// Whether a program runs scripts: "node", "nodejs", "node22", "python3.13".
fn interpreter(b0: &str) -> bool {
    INTERPRETERS.iter().any(|i| {
        b0.strip_prefix(i).is_some_and(|rest| {
            rest.is_empty()
                || rest == "js"
                || rest.starts_with('.')
                || rest.chars().all(|c| c.is_ascii_digit() || c == '.')
        })
    })
}

/// Path segments and basenames that describe what a command line runs.
fn tokens(cmd: &[String]) -> Vec<String> {
    let mut out = vec![];
    let Some(argv0) = cmd.first() else { return out };
    let b0 = basename(argv0).to_string();
    out.push(b0.clone());
    let interp = interpreter(&b0);
    if interp && let Some(script) = cmd.iter().skip(1).find(|a| !a.starts_with('-')) {
        out.push(
            basename(script)
                .trim_end_matches(".js")
                .trim_end_matches(".mjs")
                .trim_end_matches(".py")
                .to_string(),
        );
        out.extend(install_segments(script));
    }
    if !interp {
        out.extend(install_segments(argv0));
    }
    out
}

pub fn match_tool<'a>(cmd: &[String], tools: &'a [Tool]) -> Option<&'a Tool> {
    let toks = tokens(cmd);
    tools.iter().find(|t| {
        t.matches
            .iter()
            .any(|m| toks.iter().any(|x| x.eq_ignore_ascii_case(m)))
    })
}

/// The program in a process title: its first word, basename, without a trailing ':'.
/// Programs that rewrite their title put arguments there ("npm run deploy -- --key=...",
/// "tmux: server"), so everything after the first whitespace is dropped.
fn title_program(s: &str) -> &str {
    let word = s.split_whitespace().next().unwrap_or("");
    basename(word).trim_end_matches(':')
}

/// Program name to store: the tool id, else the executable's basename. Never arguments.
pub fn program_name(cmd: &[String], tools: &[Tool]) -> String {
    program_name_ex(cmd, None, None, tools)
}

/// Like program_name, with the process's comm and /proc/<pid>/exe target, used instead of
/// argv[0] when argv[0] holds a rewritten process title (it contains whitespace).
pub fn program_name_ex(
    cmd: &[String],
    comm: Option<&str>,
    exe: Option<&str>,
    tools: &[Tool],
) -> String {
    if let Some(t) = match_tool(cmd, tools) {
        return t.id.clone();
    }
    let Some(argv0) = cmd.first() else {
        return String::new();
    };
    if argv0.chars().any(char::is_whitespace) {
        for s in [comm, exe].into_iter().flatten() {
            let p = title_program(s);
            if !p.is_empty() {
                return p.to_string();
            }
        }
    }
    title_program(argv0).to_string()
}

/// Project of a folder, cached. Clones share one cache: terminal windows are looked into on
/// tasks beside the tracker's loop (see Tracker::refresh_terminals).
#[derive(Default, Clone)]
pub struct Projects {
    cache: std::sync::Arc<std::sync::Mutex<HashMap<PathBuf, String>>>,
}

impl Projects {
    /// Git root of dir (home abbreviated), else dir itself.
    pub fn of(&mut self, dir: &Path) -> String {
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(p) = cache.get(dir) {
            return p.clone();
        }
        let mut cur = Some(dir);
        let mut root = None;
        while let Some(d) = cur {
            if d.join(".git").exists() {
                root = Some(d.to_path_buf());
                break;
            }
            cur = d.parent();
        }
        let p = util::abbreviate_home(root.as_deref().unwrap_or(dir));
        if cache.len() > 2000 {
            cache.clear();
        }
        cache.insert(dir.to_path_buf(), p.clone());
        p
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Agents;

    fn v(s: &[&str]) -> Vec<String> {
        s.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn recognizes_tools() {
        let tools = Agents::default().tools;
        assert_eq!(
            program_name(&v(&["claude", "--dangerously-skip-permissions"]), &tools),
            "claude"
        );
        assert_eq!(
            program_name(
                &v(&[
                    "node",
                    "/usr/lib/node_modules/@anthropic-ai/claude-code/cli.js"
                ]),
                &tools
            ),
            "claude"
        );
        assert_eq!(
            program_name(&v(&["/home/user/.opencode/bin/opencode"]), &tools),
            "opencode"
        );
        assert_eq!(
            program_name(
                &v(&["codex", "--dangerously-bypass-approvals-and-sandbox"]),
                &tools
            ),
            "codex"
        );
        assert_eq!(
            program_name(&v(&["/usr/bin/nvim", "secret.txt"]), &tools),
            "nvim"
        );
        assert_eq!(
            program_name(&v(&["python3", "-m", "http.server"]), &tools),
            "python3"
        );
        // Rewritten process titles carry arguments: only the program is kept.
        assert_eq!(
            program_name(&v(&["npm run deploy -- --key=abc123"]), &tools),
            "npm"
        );
        assert_eq!(program_name(&v(&["tmux: server"]), &tools), "tmux");
        assert_eq!(
            program_name(&v(&["/usr/local/bin/worker --token=abc"]), &tools),
            "worker"
        );
        assert_eq!(
            program_name_ex(
                &v(&["/opt/Some App/bin/app --flag=1"]),
                Some("app"),
                Some("/opt/Some App/bin/app"),
                &tools
            ),
            "app"
        );
        assert_eq!(
            program_name_ex(
                &v(&["npm run deploy -- --key=abc123"]),
                Some("npm run deploy "),
                Some("/usr/bin/node"),
                &tools
            ),
            "npm"
        );
        assert_eq!(
            program_name_ex(&v(&["x y"]), Some(""), Some("/usr/bin/real"), &tools),
            "real"
        );
        // Installed as a versioned binary, or by npm under any interpreter name.
        assert_eq!(
            program_name(
                &v(&["/home/user/.local/share/claude/versions/2.1.3"]),
                &tools
            ),
            "claude"
        );
        assert_eq!(
            program_name(
                &v(&[
                    "node22",
                    "/home/user/.npm-global/lib/node_modules/@sourcegraph/amp/dist/main.js"
                ]),
                &tools
            ),
            "amp"
        );
        assert_eq!(
            program_name(
                &v(&[
                    "nodejs",
                    "/home/user/.local/share/cursor-agent/versions/2025.11.25/index.js"
                ]),
                &tools
            ),
            "cursor-agent"
        );
        // A folder of the user's that happens to share a tool's name is not that tool.
        assert_eq!(
            program_name(&v(&["python3", "/home/user/work/amp/fetch.py"]), &tools),
            "python3"
        );
        assert_eq!(
            program_name(&v(&["/home/user/projects/gemini/bin/serve"]), &tools),
            "serve"
        );
        assert_eq!(
            program_name(
                &v(&["node", "/home/user/.local/share/claude/mcp/server.js"]),
                &tools
            ),
            "node"
        );
        // An MCP helper launched by an agent is not the agent.
        assert_eq!(
            program_name(
                &v(&[
                    "node",
                    "/home/user/.npm/_npx/a17/node_modules/.bin/rea",
                    "mcp"
                ]),
                &tools
            ),
            "node"
        );
    }
}
