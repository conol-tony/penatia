//! Count top-level CLI processes. Command lines never leave the collector.
use std::collections::HashMap;
use std::ffi::OsString;

use penatia_plugin_host_monitor::KINDS;
use sysinfo::{Pid, Process, ProcessStatus};

fn basename(path: &str) -> &str {
    #[cfg(windows)]
    {
        let file = path.rsplit(['/', '\\']).next().unwrap_or(path);
        if let Some((stem, ext)) = file.rsplit_once('.')
            && ext.eq_ignore_ascii_case("exe")
        {
            return stem;
        }
        file
    }
    #[cfg(unix)]
    path.rsplit('/').next().unwrap_or(path)
}

fn entry<'a>(name: &'a str, argv: &mut impl Iterator<Item = &'a str>) -> Option<&'static str> {
    let known = |s: &str| KINDS.into_iter().find(|k| *k == s);
    let exe = basename(argv.next().unwrap_or(name));
    if let Some(kind) = known(exe).or_else(|| known(name)) {
        return Some(kind);
    }
    if !matches!(
        exe,
        "node" | "nodejs" | "bun" | "deno" | "python" | "python3"
    ) && !exe.starts_with("python3.")
    {
        return None;
    }
    // Only recognize CLI entry points. A preload, worker or MCP script can
    // live in the same package (and even use the CLI's private Node runtime).
    let script = loop {
        match argv.next()? {
            "-m" if exe.starts_with("python") && argv.next() == Some("aider") => {
                return Some("aider");
            }
            "--require" | "-r" | "--import" | "--loader" => {
                argv.next()?;
            }
            "--eval" | "--print" | "--" => return None,
            flag if flag.starts_with("--") => continue,
            flag if flag.starts_with('-') => return None,
            script => break script,
        }
    };
    #[cfg(windows)]
    let normalized = script.replace('\\', "/");
    #[cfg(windows)]
    let script = normalized.as_str();
    if script.ends_with("/@anthropic-ai/claude-code/cli.js") {
        return Some("claude");
    }
    if script.ends_with("/@google/gemini-cli/dist/index.js") {
        return Some("gemini");
    }
    let file = basename(script);
    known(
        file.strip_suffix(".js")
            .or_else(|| file.strip_suffix(".mjs"))
            .unwrap_or(file),
    )
}

fn agent(name: &str, args: &[OsString], parent: &str) -> Option<usize> {
    let mut argv = args.iter().map(|s| s.to_str().unwrap_or_default());
    let kind = entry(name, &mut argv)?;
    // Inspect only leading CLI options and the command, never text after a
    // prompt or an exec/run command. Desktop apps reuse the CLI for services.
    while let Some(arg) = argv.next() {
        match arg {
            "--chrome-native-host"
            | "--claude-in-chrome-mcp"
            | "--mcp-server"
            | "--language-server"
            | "--worker"
            | "--service"
            | "--version"
            | "--help" => return None,
            "--args-from-env" if kind == "claude" && parent == "disclaimer" => return None,
            "-c" | "--config" | "--enable" | "--disable" | "-C" | "--cd" | "--model" | "-m"
            | "--profile" | "--mode" => {
                argv.next();
            }
            "--" | "-p" | "--print" | "--prompt" => break,
            flag if flag.starts_with('-') => continue,
            // Conol starts one CLI backend per agent, using these transports.
            "app-server" if kind == "codex" && parent == "conol-engine" => break,
            "serve" if kind == "opencode" && parent == "conol-engine" => break,
            "app-server" | "serve" | "exec-server" | "mcp" | "mcp-server" | "mcp-serve"
            | "server" | "daemon" | "web" | "lsp" | "language-server" | "worker" | "completion"
            | "login" | "logout" | "auth" | "update" | "doctor" => return None,
            _ => break,
        }
    }
    KINDS.iter().position(|k| *k == kind)
}

fn roots(
    candidates: &HashMap<Pid, usize>,
    parent: impl Fn(Pid) -> Option<Pid>,
) -> impl Iterator<Item = (Pid, usize)> {
    // Walk through non-agent intermediates too, e.g. cursor-agent → sh → node.
    // Keep siblings independent. Bound traversal for inconsistent PID snapshots.
    candidates.iter().filter_map(move |(&pid, &kind)| {
        let mut current = pid;
        for _ in 0..64 {
            let Some(next) = parent(current) else { break };
            if candidates.contains_key(&next) {
                return None;
            }
            current = next;
        }
        Some((pid, kind))
    })
}

fn name(p: &Process) -> &str {
    let name = p.name().to_str().unwrap_or_default();
    #[cfg(windows)]
    return basename(name);
    #[cfg(unix)]
    name
}

pub fn counts(processes: &HashMap<Pid, Process>) -> [u32; KINDS.len()] {
    let mut candidates = HashMap::new();
    for (&pid, p) in processes {
        if p.status() == ProcessStatus::Zombie {
            continue;
        }
        let parent = p.parent().and_then(|id| processes.get(&id));
        if let Some(kind) = agent(name(p), p.cmd(), parent.map(name).unwrap_or_default()) {
            candidates.insert(pid, kind);
        }
    }
    let mut counts = [0; KINDS.len()];
    for (_, kind) in roots(&candidates, |pid| processes.get(&pid)?.parent()) {
        counts[kind] += 1;
    }
    counts
}

#[cfg(test)]
mod tests {
    use super::*;

    fn classify(parent: &str, args: &[&str]) -> Option<&'static str> {
        let argv = args.iter().map(OsString::from).collect::<Vec<_>>();
        agent(basename(args[0]), &argv, parent).map(|i| KINDS[i])
    }

    #[test]
    #[cfg(windows)]
    fn windows_paths_and_node_shims() {
        assert_eq!(classify("", &[r"C:\bin\codex.EXE"]), Some("codex"));
        assert_eq!(
            classify(
                "",
                &[r"C:\node.exe", r"C:\npm\@anthropic-ai\claude-code\cli.js"]
            ),
            Some("claude")
        );
        assert_eq!(classify("", &[r"C:\bin\codex.exe", "app-server"]), None);
    }

    #[test]
    fn cli_entry_points_and_prompts() {
        for kind in KINDS {
            assert_eq!(agent(kind, &[], "").map(|i| KINDS[i]), Some(kind));
        }
        for (cmd, kind) in [
            (
                &["node", "--flag", "/path/@google/gemini-cli/dist/index.js"][..],
                "gemini",
            ),
            (&["python", "-m", "aider"], "aider"),
            (&["node", "/bin/codex.js", "exec", "app-server"], "codex"),
            (&["claude", "-p", "mcp"], "claude"),
            (
                &["claude", "--print", "--input-format", "stream-json"],
                "claude",
            ),
            (
                &[
                    "cursor-agent",
                    "--no-auto-update",
                    "agent",
                    "--no-leader",
                    "stdio",
                ],
                "cursor-agent",
            ),
            (&["agy", "--mode", "auto", "acp"], "agy"),
        ] {
            assert_eq!(classify("zsh", cmd), Some(kind));
        }
    }

    #[test]
    fn helpers_and_desktop_services_are_not_agent_runs() {
        for cmd in [
            &["codex-code-mode-host"][..],
            &["/Applications/Claude"],
            &["zsh", "-c", "codex"],
            &["node", "helper.js", "codex"],
            &["node", "-e", "claude"],
            &[
                "node",
                "--require",
                "/.grok/node-compile-cache.cjs",
                "/.grok/bin/xai-grok-agent-host.cjs",
            ],
            &["node", "/@openai/codex/bin/worker.js"],
            &["node", "/@anthropic-ai/claude-code/language-server.js"],
            &["claude", "--chrome-native-host"],
            &["claude", "--claude-in-chrome-mcp"],
            &["claude", "--args-from-env"],
            &["codex", "mcp-server"],
            &["codex", "-c", "k=v", "app-server"],
            &["codex", "--enable", "x", "exec-server"],
            &["opencode", "serve", "--service"],
            &["opencode", "lsp"],
        ] {
            assert_eq!(classify("disclaimer", cmd), None, "{cmd:?}");
        }
        assert_eq!(
            classify("conol-engine", &["codex", "app-server"]),
            Some("codex")
        );
        assert_eq!(
            classify("conol-engine", &["opencode", "serve"]),
            Some("opencode")
        );
        assert_eq!(classify("conol-engine", &["codex", "mcp-server"]), None);
    }

    #[test]
    fn count_siblings_once_and_ignore_nested_agents_across_shells() {
        let pid = Pid::from_u32;
        let candidates = HashMap::from([(pid(1), 2), (pid(3), 3), (pid(4), 2), (pid(5), 2)]);
        let parents = HashMap::from([(pid(3), pid(2)), (pid(2), pid(1)), (pid(5), pid(4))]);
        let retained: HashMap<_, _> = roots(&candidates, |id| parents.get(&id).copied()).collect();
        assert_eq!(retained, HashMap::from([(pid(1), 2), (pid(4), 2)]));
    }
}
