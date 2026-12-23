//! Agents that the user starts by hand in a shell get Konsol's tools, too.
//!
//! A folder in front of the shell's `PATH` has a small script for each
//! installed agent. It starts the real program and adds the address of
//! Konsol's MCP server for this one session, so no configuration is edited.

use std::path::{Path, PathBuf};

use serde_json::json;

use crate::agent_link::{AgentKind, MCP_CALL_TIMEOUT_SECS, write_claude_mcp, write_private};
use crate::app::build_opencode_config_content;

type Env = Vec<(String, String)>;

/// Name of the folder; the scripts skip all folders of this name.
const FOLDER: &str = "konsol-bin";

const HEAD: &str = r#"#!/bin/sh
# Written by Konsol for one tab; safe to delete.
name=@NAME@
link=@LINK@
real=
rest=$PATH:
while [ -n "$rest" ]; do
    dir=${rest%%:*}
    rest=${rest#*:}
    case $dir in */konsol-bin | '') continue ;; esac
    if [ -f "$dir/$name" ] && [ -x "$dir/$name" ]; then
        real=$dir/$name
        break
    fi
done
if [ -z "$real" ]; then
    echo "$name: command not found" >&2
    exit 127
fi
# Whether the program knows an option; asked once per tab.
knows() {
    [ -f "$link/help-$name" ] || "$real" --help >"$link/help-$name" 2>&1 </dev/null
    grep -q -e "$1" "$link/help-$name"
}
has() {
    want=$1
    shift
    for arg in "$@"; do
        case $arg in "$want" | "$want"=*) return 0 ;; esac
    done
    return 1
}
"#;

const CLAUDE: &str = r#"case ${1-} in
    accept-program | agents | attach | auth | auto-mode | config | doctor | gateway | import | install | logs | mcp | plugin | plugins | purge | respawn | rm | setup-token | stop | kill | ultrareview | update | upgrade | --version | -v | --help | -h)
        exec "$real" "$@" ;;
esac
@SETTINGS@
# The option takes several files, so nothing may follow it.
if has -- "$@"; then
    exec "$real" --mcp-config="$link/mcp.json" "$@"
fi
exec "$real" "$@" --mcp-config "$link/mcp.json"
"#;

const CLAUDE_SETTINGS: &str =
    r#"has --settings "$@" || set -- --settings "$link/allow-konsol.json" "$@""#;

const OPENCODE: &str = r#"[ -n "${OPENCODE_CONFIG_CONTENT-}" ] || export OPENCODE_CONFIG_CONTENT=@CONFIG@
case ${1-} in
    upgrade | update | uninstall | acp | api | debug | auth | mcp | plugin | models | stats | session | service | reload | machine | pair | serve | web | agent | github | export | import | attach | --version | -v | --help | -h | --completions)
        exec "$real" "$@" ;;
esac
# The shared background service does not know about this tab.
if ! has --standalone "$@" && ! has --server "$@" && ! has -- "$@" && knows --standalone; then
    exec "$real" "$@" --standalone
fi
exec "$real" "$@"
"#;

const CODEX: &str = r#"exec "$real" -c @URL@ -c @TIMEOUT@ "$@"
"#;

const ANTIGRAVITY: &str = r#"case ${1-} in
    acp | agent | agents | agentview | changelog | conversations | help | install | login | logout | mcp | mic-serve | models | plugin | plugins | remote-control | server | update | usage | --version | --help | -h)
        exec "$real" "$@" ;;
esac
if knows --add-dir && knows --no-server; then
    has --server "$@" || has --no-server "$@" || set -- --no-server "$@"
    set -- --add-dir "$link/agy" "$@"
fi
exec "$real" "$@"
"#;

pub(crate) fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

fn installed(name: &str) -> bool {
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .filter(|dir| !dir.ends_with(FOLDER))
        .any(|dir| dir.join(name).is_file())
}

/// Write the scripts to `dir`; returns the folder for `PATH`.
pub(crate) fn write_scripts(
    dir: &Path,
    url: &str,
    allow_tools: bool,
    installed: impl Fn(&str) -> bool,
) -> std::io::Result<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let bin = dir.join(FOLDER);
    let config = build_opencode_config_content(Some(url), None, Default::default(), None);
    for (name, kind) in [
        ("claude", AgentKind::Claude),
        ("opencode", AgentKind::OpenCode),
        ("codex", AgentKind::Codex),
        ("agy", AgentKind::Antigravity),
    ] {
        if !installed(name) {
            continue;
        }
        let body = match kind {
            AgentKind::Claude => {
                write_claude_mcp(dir, url)?;
                let allow = json!({ "permissions": { "allow": ["mcp__konsol"] } });
                write_private(&dir.join("allow-konsol.json"), &allow.to_string())?;
                CLAUDE.replace("@SETTINGS@", if allow_tools { CLAUDE_SETTINGS } else { "" })
            }
            AgentKind::OpenCode => {
                OPENCODE.replace("@CONFIG@", &quote(config.as_deref().unwrap_or("{}")))
            }
            AgentKind::Codex => CODEX
                .replace(
                    "@URL@",
                    &quote(&format!("mcp_servers.konsol.url=\"{url}\"")),
                )
                .replace(
                    "@TIMEOUT@",
                    &format!("mcp_servers.konsol.tool_timeout_sec={MCP_CALL_TIMEOUT_SECS}"),
                ),
            AgentKind::Antigravity => {
                let servers = json!({ "mcpServers": { "konsol": { "url": url } } });
                let file = dir.join("agy").join(".agents").join("mcp_config.json");
                write_private(&file, &servers.to_string())?;
                ANTIGRAVITY.to_string()
            }
        };
        let head = HEAD
            .replace("@NAME@", name)
            .replace("@LINK@", &quote(&dir.to_string_lossy()));
        let path = bin.join(name);
        write_private(&path, &format!("{head}{body}"))?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(bin)
}

/// What a shell needs so that `bin` is still first after the user's own
/// startup files: arguments and variables.
pub(crate) fn startup(shell: &str, dir: &Path, bin: &Path) -> std::io::Result<(Vec<String>, Env)> {
    let bin = bin.to_string_lossy();
    let path = std::env::var("PATH").unwrap_or_default();
    let mut env = vec![
        ("PATH".to_string(), format!("{bin}:{path}")),
        ("KONSOL_LINKS".to_string(), bin.to_string()),
    ];
    let front = r#"[ -z "$KONSOL_LINKS" ] || PATH=$KONSOL_LINKS:$PATH"#;
    let name = Path::new(shell).file_name().unwrap_or_default();
    let mut args = Vec::new();
    match name.to_string_lossy().as_ref() {
        "fish" => args.extend(["-C".to_string(), FISH.to_string()]),
        "bash" => {
            let file = dir.join("bashrc");
            let text = format!("[ -f ~/.bashrc ] && . ~/.bashrc\n{front}\n");
            write_private(&file, &text)?;
            args.extend(["--rcfile".to_string(), file.to_string_lossy().into_owned()]);
        }
        "zsh" => {
            // zsh has no option for this, only the folder of its files. Each
            // of ours gives way to the user's own.
            let own = dir.join("zsh");
            let source = |file: &str| {
                format!(
                    "ZDOTDIR=$KONSOL_ZDOTDIR\n[ -f \"$ZDOTDIR/{file}\" ] && . \"$ZDOTDIR/{file}\"\n"
                )
            };
            let back = format!(
                "KONSOL_ZDOTDIR=$ZDOTDIR\nZDOTDIR={}\n",
                quote(&own.to_string_lossy())
            );
            write_private(&own.join(".zshenv"), &(source(".zshenv") + &back))?;
            write_private(&own.join(".zprofile"), &(source(".zprofile") + &back))?;
            // macOS already chose the history file by our folder.
            let history = "[ \"$HISTFILE\" = \"$ZDOTDIR/.zsh_history\" ] && \
                           HISTFILE=$KONSOL_ZDOTDIR/.zsh_history\n";
            let rc = format!(
                "{history}{}unset KONSOL_ZDOTDIR\n{front}\n",
                source(".zshrc")
            );
            write_private(&own.join(".zshrc"), &rc)?;
            let home = std::env::var("ZDOTDIR").or_else(|_| std::env::var("HOME"));
            env.push(("KONSOL_ZDOTDIR".into(), home.unwrap_or_default()));
            env.push(("ZDOTDIR".into(), own.to_string_lossy().into_owned()));
        }
        _ => {}
    }
    Ok((args, env))
}

/// For fish, which also reads its files to run a single command.
pub(crate) const FISH: &str = "test -n \"$KONSOL_LINKS\"; and set -gx PATH $KONSOL_LINKS $PATH";

/// Prepare a shell tab. `args` are those of `program`, which may be a wrapper
/// that starts `shell` later.
pub(crate) fn prepare(
    dir: &Path,
    url: &str,
    allow_tools: bool,
    shell: &str,
    program: &str,
    args: &mut Vec<String>,
) -> std::io::Result<Env> {
    let bin = write_scripts(dir, url, allow_tools, installed)?;
    let (extra, env) = startup(shell, dir, &bin)?;
    let at = if program == shell {
        Some(0)
    } else {
        args.iter().position(|a| a == shell).map(|i| i + 1)
    };
    if let Some(at) = at {
        args.splice(at..at, extra);
    }
    Ok(env)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    /// A program that shows how it was called.
    fn fake(dir: &Path, name: &str) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::create_dir_all(dir).unwrap();
        let path = dir.join(name);
        let text = "#!/bin/sh\n[ \"$1\" = --help ] && { echo --standalone --add-dir --no-server; exit; }\n\
                    printf '<%s>' \"$@\"; echo \"$OPENCODE_CONFIG_CONTENT\"\n";
        std::fs::write(&path, text).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn agents_started_by_hand_get_the_tools_in_every_shell() {
        let tmp = tempfile::tempdir().unwrap();
        // A name that needs quotes.
        let dir = tmp.path().join("it's a tab");
        let (home, real) = (tmp.path().join("home"), tmp.path().join("real"));
        for name in ["claude", "opencode", "codex", "agy"] {
            fake(&real, name);
        }
        let url = "http://127.0.0.1:7777/mcp?tab=tab-1&x=1";
        let bin = write_scripts(&dir, url, true, |_| true).unwrap();
        let base = "/usr/local/bin:/usr/bin:/bin";
        let run = |name: &str, args: &[&str]| {
            let out = Command::new(bin.join(name))
                .args(args)
                .env(
                    "PATH",
                    format!("{}:{}:{base}", bin.display(), real.display()),
                )
                .env_remove("OPENCODE_CONFIG_CONTENT")
                .output()
                .unwrap();
            String::from_utf8(out.stdout).unwrap().trim().to_string()
        };
        let d = dir.display();
        let allow = format!("<--settings><{d}/allow-konsol.json>");
        assert_eq!(
            run("claude", &["-p", "fix it", ""]),
            format!("{allow}<-p><fix it><><--mcp-config><{d}/mcp.json>")
        );
        assert_eq!(
            run("claude", &["--settings=x", "--", "-a"]),
            format!("<--mcp-config={d}/mcp.json><--settings=x><--><-a>")
        );
        assert_eq!(run("claude", &["mcp", "list"]), "<mcp><list>");
        let codex = run("codex", &["exec", "a b"]);
        assert!(codex.starts_with(&format!("<-c><mcp_servers.konsol.url=\"{url}\"><-c>")));
        assert!(codex.ends_with("<exec><a b>"));
        let open = run("opencode", &["."]);
        assert!(
            open.starts_with("<.><--standalone>{") && open.contains(url),
            "{open}"
        );
        assert!(run("opencode", &["auth", "login"]).starts_with("<auth><login>{"));
        assert_eq!(
            run("agy", &["-c"]),
            format!("<--add-dir><{d}/agy><--no-server><-c>")
        );
        std::fs::remove_file(real.join("codex")).unwrap();
        assert_eq!(run("codex", &[]), "");

        // The user's own files put another folder first and still apply.
        let mut found = 0;
        for shell in ["bash", "zsh", "fish"] {
            let search = std::env::var_os("PATH").unwrap_or_default();
            let Some(program) = std::env::split_paths(&search)
                .map(|p| p.join(shell))
                .find(|p| p.is_file())
            else {
                continue;
            };
            found += 1;
            let first = format!("PATH={}:$PATH\nOWN=mine\n", real.display());
            std::fs::create_dir_all(home.join(".config/fish")).unwrap();
            std::fs::write(home.join(".bashrc"), &first).unwrap();
            std::fs::write(home.join(".zshrc"), &first).unwrap();
            let fish = format!("set -gx PATH {} $PATH\nset OWN mine\n", real.display());
            std::fs::write(home.join(".config/fish/config.fish"), fish).unwrap();
            let (args, env) = startup(program.to_str().unwrap(), &dir, &bin).unwrap();
            let mut child = Command::new(&program)
                .args(args)
                .arg("-i")
                .envs(env)
                .env("HOME", &home)
                .env("XDG_CONFIG_HOME", home.join(".config"))
                .env("XDG_DATA_HOME", home.join(".local"))
                .env("PATH", base)
                .envs((shell == "zsh").then_some(("KONSOL_ZDOTDIR", &home)))
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap();
            use std::io::Write;
            let mut stdin = child.stdin.take().unwrap();
            stdin
                .write_all(b"echo \"own=$OWN hist=$HISTFILE\"\ncommand -v claude\nexit\n")
                .unwrap();
            drop(stdin);
            let out = child.wait_with_output().unwrap();
            let text = String::from_utf8_lossy(&out.stdout).into_owned();
            assert!(text.contains("own=mine"), "{shell}: {text}");
            assert!(
                text.contains(bin.join("claude").to_str().unwrap()),
                "{shell}: {text}"
            );
            assert!(!text.contains("it's a tab/zsh"), "{shell}: {text}");
        }
        assert!(found > 0);
    }
}
