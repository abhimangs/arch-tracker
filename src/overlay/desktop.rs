//! Claude Desktop's Code sessions. Claude Code keeps their status like a terminal session's
//! (~/.claude/sessions/<pid>.json, entrypoint "claude-desktop"), and the app keeps its own note of
//! each in ~/.config/Claude/claude-code-sessions/<account>/<organisation>/local_<id>.json, which
//! names Claude Code's id for it. Only those two ids are read from it, when you click Clawd: the
//! app then opens that very session (claude://code/continue?session=local_<id>).

use serde::Deserialize;
use std::path::{Path, PathBuf};

/// Whether a session runs in the Claude app (Claude Code's own grouping of its entrypoints).
pub fn is_desktop(entrypoint: &str) -> bool {
    matches!(
        entrypoint,
        "claude-desktop" | "claude-desktop-3p" | "local-agent"
    )
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Note {
    session_id: String,
    cli_session_id: Option<String>,
}

fn config_dir() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| crate::util::home().join(".config"))
}

/// The app's id for the session Claude Code calls `cli_session`, from its notes under `root`.
fn app_session_in(root: &Path, cli_session: &str) -> Option<String> {
    let valid = |id: &str| {
        id.len() <= 70
            && id.starts_with("local_")
            && id[6..]
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-')
    };
    for account in std::fs::read_dir(root).ok()?.flatten() {
        let Ok(orgs) = std::fs::read_dir(account.path()) else {
            continue;
        };
        for org in orgs.flatten() {
            let Ok(notes) = std::fs::read_dir(org.path()) else {
                continue;
            };
            for f in notes.flatten() {
                let name = f.file_name();
                let name = name.to_string_lossy();
                if !(name.starts_with("local_") && name.ends_with(".json")) {
                    continue;
                }
                let Ok(text) =
                    crate::sources::claude::open_read_only(&f.path()).and_then(|mut h| {
                        let mut s = String::new();
                        std::io::Read::read_to_string(
                            &mut std::io::Read::take(&mut h, 1 << 20),
                            &mut s,
                        )
                        .map(|_| s)
                    })
                else {
                    continue;
                };
                if let Ok(n) = serde_json::from_str::<Note>(&text)
                    && n.cli_session_id.as_deref() == Some(cli_session)
                    && valid(&n.session_id)
                {
                    return Some(n.session_id);
                }
            }
        }
    }
    None
}

/// The link that opens a Codex conversation in the ChatGPT app (which handles codex:// links),
/// when the id is one Codex makes (a UUID).
pub fn codex_link(thread: &str) -> Option<String> {
    let ok = !thread.is_empty()
        && thread.len() <= 64
        && thread.chars().all(|c| c.is_ascii_hexdigit() || c == '-');
    ok.then(|| format!("codex://threads/{thread}"))
}

/// Whether a window is the ChatGPT app's (its desktop file or window class).
pub fn is_chatgpt(desktop_file: &str, class: &str) -> bool {
    desktop_file.eq_ignore_ascii_case("chatgpt") || class.eq_ignore_ascii_case("chatgpt")
}

/// The link that opens a session in the Claude app: that very session when the app's note for it
/// is found, else its list of sessions waiting for you.
pub fn link(cli_session: &str) -> String {
    let root = config_dir().join("Claude/claude-code-sessions");
    match app_session_in(&root, cli_session) {
        Some(id) => format!("claude://code/continue?session={id}"),
        None => "claude://code/needs-input".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_apps_own_id_for_a_session() {
        let dir = std::env::temp_dir().join(format!("at-desktop-{}", std::process::id()));
        let org = dir.join("acct/org");
        std::fs::create_dir_all(&org).unwrap();
        std::fs::write(
            org.join("local_aaaa-1111.json"),
            r#"{"sessionId":"local_aaaa-1111","cliSessionId":"c0ffee00-0000-4000-8000-000000000001","title":"x"}"#,
        )
        .unwrap();
        std::fs::write(
            org.join("local_bbbb-2222.json"),
            r#"{"sessionId":"local_bbbb-2222","cliSessionId":"c0ffee00-0000-4000-8000-000000000002"}"#,
        )
        .unwrap();
        // A note whose id isn't one the app would make is not trusted in a link.
        std::fs::write(
            org.join("local_cccc.json"),
            r#"{"sessionId":"local_cc&x=1","cliSessionId":"c0ffee00-0000-4000-8000-000000000003"}"#,
        )
        .unwrap();
        let id = |s| app_session_in(&dir, s);
        assert_eq!(
            id("c0ffee00-0000-4000-8000-000000000002").as_deref(),
            Some("local_bbbb-2222")
        );
        assert_eq!(id("c0ffee00-0000-4000-8000-000000000003"), None);
        assert_eq!(id("c0ffee00-0000-4000-8000-000000000009"), None);
        std::fs::remove_dir_all(&dir).ok();
        assert!(is_desktop("claude-desktop") && is_desktop("local-agent"));
        assert_eq!(
            codex_link("019a0b83-d011-7452-9e37-7ded8e4d713c").as_deref(),
            Some("codex://threads/019a0b83-d011-7452-9e37-7ded8e4d713c")
        );
        assert_eq!(codex_link("x/../settings"), None);
        assert_eq!(codex_link(""), None);
        assert!(
            is_chatgpt("chatgpt", "") && is_chatgpt("", "ChatGPT") && !is_chatgpt("brave", "x")
        );
        assert!(!is_desktop("cli") && !is_desktop("claude-vscode"));
    }
}
