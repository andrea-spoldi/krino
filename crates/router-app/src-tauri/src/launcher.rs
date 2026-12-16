//! Launches Claude Code in a terminal, pointed at the proxy.
//!
//! `ANTHROPIC_BASE_URL` is set only for the launched session (never written
//! to Claude Code's settings), so sessions started elsewhere are unaffected
//! when the proxy is off.

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::settings::TerminalKind;

/// One way to open the terminal: a program and its arguments.
#[derive(Debug, Clone, PartialEq)]
pub struct LaunchPlan {
    pub label: &'static str,
    pub program: String,
    pub args: Vec<String>,
}

/// POSIX shell single-quoting.
pub fn shell_quote(s: &str) -> String {
    if !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./:=@%+,".contains(c))
    {
        return s.to_string();
    }
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// AppleScript string literal.
pub fn applescript_str(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

/// `claude`, with `--model <model>` when a router profile is chosen.
pub fn claude_command(model: Option<&str>) -> String {
    match model {
        Some(m) => format!("claude --model {}", shell_quote(m)),
        None => "claude".to_string(),
    }
}

/// Ordered launch attempts for a terminal; the first that succeeds wins.
pub fn plans(
    terminal: TerminalKind,
    dir: &Path,
    base_url: &str,
    model: Option<&str>,
) -> Vec<LaunchPlan> {
    let dir_s = dir.to_string_lossy();
    let env = format!("ANTHROPIC_BASE_URL={base_url}");
    let claude = claude_command(model);
    // For terminals that run a shell line: env applies to this command only.
    let line = format!(
        "cd {} && {} {}",
        shell_quote(&dir_s),
        shell_quote(&env),
        claude
    );
    let osascript = |label, script: String| LaunchPlan {
        label,
        program: "osascript".into(),
        args: vec!["-e".into(), script],
    };
    match terminal {
        TerminalKind::Ghostty => {
            // Ghostty >= 1.3: AppleScript surface configuration. The command is
            // typed into the user's own shell (PATH, aliases), which stays open
            // after Claude Code exits.
            let script = format!(
                "tell application \"Ghostty\"\n\
                 activate\n\
                 set cfg to new surface configuration\n\
                 set initial working directory of cfg to {dir}\n\
                 set environment variables of cfg to {{{env}}}\n\
                 set initial input of cfg to {input} & linefeed\n\
                 new window with configuration cfg\n\
                 end tell",
                dir = applescript_str(&dir_s),
                env = applescript_str(&env),
                input = applescript_str(&claude),
            );
            // Older Ghostty, or Automation permission denied: run through a
            // login shell and keep it open afterwards.
            let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".into());
            let fallback_line = format!(
                "{} {}; exec {} -l",
                shell_quote(&env),
                claude,
                shell_quote(&shell)
            );
            vec![
                osascript("Ghostty (AppleScript)", script),
                LaunchPlan {
                    label: "Ghostty (open -e)",
                    program: "open".into(),
                    args: vec![
                        "-na".into(),
                        "Ghostty".into(),
                        "--args".into(),
                        format!("--working-directory={dir_s}"),
                        "-e".into(),
                        shell.clone(),
                        "-lc".into(),
                        fallback_line,
                    ],
                },
            ]
        }
        TerminalKind::Terminal => vec![osascript(
            "Terminal",
            format!(
                "tell application \"Terminal\"\nactivate\ndo script {}\nend tell",
                applescript_str(&line)
            ),
        )],
        TerminalKind::Iterm2 => vec![osascript(
            "iTerm2",
            format!(
                "tell application \"iTerm\"\n\
                 activate\n\
                 set w to (create window with default profile)\n\
                 tell current session of w to write text {}\n\
                 end tell",
                applescript_str(&line)
            ),
        )],
    }
}

/// A Claude Code settings file that sets `ANTHROPIC_BASE_URL` to another
/// value: settings-file values win over the environment, so the launched
/// session would bypass the proxy.
#[derive(Debug, Clone, PartialEq)]
pub struct Override {
    pub file: PathBuf,
    pub value: String,
}

pub fn settings_files(home: &Path, dir: &Path) -> Vec<PathBuf> {
    vec![
        home.join(".claude/settings.json"),
        dir.join(".claude/settings.json"),
        dir.join(".claude/settings.local.json"),
        PathBuf::from("/Library/Application Support/ClaudeCode/managed-settings.json"),
    ]
}

pub fn find_overrides(files: &[PathBuf], base_url: &str) -> Vec<Override> {
    files
        .iter()
        .filter_map(|f| {
            let raw = std::fs::read_to_string(f).ok()?;
            let v: serde_json::Value = serde_json::from_str(&raw).ok()?;
            let url = v.get("env")?.get("ANTHROPIC_BASE_URL")?.as_str()?;
            (url.trim_end_matches('/') != base_url.trim_end_matches('/')).then(|| Override {
                file: f.clone(),
                value: url.to_string(),
            })
        })
        .collect()
}

/// Runs the plans in order until one succeeds. macOS only for now.
pub fn run(plans: &[LaunchPlan]) -> Result<&'static str, String> {
    if !cfg!(target_os = "macos") {
        return Err("launching a terminal is only supported on macOS for now".into());
    }
    let mut errors = Vec::new();
    for p in plans {
        match Command::new(&p.program).args(&p.args).output() {
            Ok(out) if out.status.success() => return Ok(p.label),
            Ok(out) => errors.push(format!(
                "{}: {}",
                p.label,
                String::from_utf8_lossy(&out.stderr).trim()
            )),
            Err(e) => errors.push(format!("{}: {e}", p.label)),
        }
    }
    Err(format!(
        "could not open the terminal. {}",
        errors.join(" | ")
    ))
}

/// Moves `dir` to the front of the recent list (deduplicated, at most `max`).
pub fn remember(recent: &mut Vec<String>, dir: &str, max: usize) {
    recent.retain(|d| d != dir);
    recent.insert(0, dir.to_string());
    recent.truncate(max);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoting() {
        assert_eq!(shell_quote("router/bilanciato"), "router/bilanciato");
        assert_eq!(
            shell_quote("/Users/me/My Project"),
            "'/Users/me/My Project'"
        );
        assert_eq!(shell_quote("it's"), r"'it'\''s'");
        assert_eq!(shell_quote(""), "''");
        assert_eq!(applescript_str(r#"a "b" \c"#), r#""a \"b\" \\c""#);
    }

    #[test]
    fn ghostty_plan_sets_env_only_for_the_session() {
        let p = plans(
            TerminalKind::Ghostty,
            Path::new("/Users/me/My Project"),
            "http://127.0.0.1:8787",
            Some("router/risparmio"),
        );
        assert_eq!(p.len(), 2, "AppleScript first, open -e as fallback");
        let script = &p[0].args[1];
        assert!(
            script.contains(r#"set initial working directory of cfg to "/Users/me/My Project""#)
        );
        assert!(script.contains(
            r#"set environment variables of cfg to {"ANTHROPIC_BASE_URL=http://127.0.0.1:8787"}"#
        ));
        assert!(script.contains(
            r#"set initial input of cfg to "claude --model router/risparmio" & linefeed"#
        ));
        assert_eq!(p[1].program, "open");
        assert!(p[1]
            .args
            .contains(&"--working-directory=/Users/me/My Project".to_string()));
        assert!(p[1].args.last().unwrap().starts_with(
            "ANTHROPIC_BASE_URL=http://127.0.0.1:8787 claude --model router/risparmio; exec "
        ));
    }

    #[test]
    fn terminal_and_iterm_run_a_quoted_shell_line() {
        let dir = Path::new("/tmp/a b");
        for t in [TerminalKind::Terminal, TerminalKind::Iterm2] {
            let p = plans(t, dir, "http://127.0.0.1:8787", None);
            let script = &p[0].args[1];
            assert!(
                script.contains(
                    r#"cd '/tmp/a b' && ANTHROPIC_BASE_URL=http://127.0.0.1:8787 claude"#
                ),
                "{script}"
            );
        }
    }

    #[test]
    fn detects_settings_that_bypass_the_proxy() {
        let dir = std::env::temp_dir().join(format!("llm-router-launch-{}", std::process::id()));
        let project = dir.join("proj");
        std::fs::create_dir_all(project.join(".claude")).unwrap();
        std::fs::write(
            project.join(".claude/settings.json"),
            r#"{"env": {"ANTHROPIC_BASE_URL": "https://gateway.example.com"}}"#,
        )
        .unwrap();
        std::fs::write(
            project.join(".claude/settings.local.json"),
            r#"{"env": {"ANTHROPIC_BASE_URL": "http://127.0.0.1:8787/"}}"#,
        )
        .unwrap();
        let files = settings_files(&dir.join("home"), &project);
        let found = find_overrides(&files, "http://127.0.0.1:8787");
        assert_eq!(found.len(), 1, "same URL (trailing slash aside) is fine");
        assert_eq!(found[0].value, "https://gateway.example.com");
    }

    #[test]
    fn recent_dirs() {
        let mut r = vec!["a".to_string(), "b".to_string(), "c".to_string()];
        remember(&mut r, "b", 3);
        assert_eq!(r, ["b", "a", "c"]);
        remember(&mut r, "d", 3);
        assert_eq!(r, ["d", "b", "a"]);
    }
}
