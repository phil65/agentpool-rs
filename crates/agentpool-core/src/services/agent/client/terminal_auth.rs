//! OS terminal launcher for ACP v2 `AuthMethod::Terminal` flows.

use std::path::Path;
use std::process::Command;

pub fn spawn_terminal_auth(
    base_command: &str,
    extra_args: &[String],
    env: &[(String, String)],
    cwd: &Path,
) -> anyhow::Result<()> {
    if super::super::profiles::is_remote_acp_url(base_command) {
        anyhow::bail!(
            "Terminal login is not supported for remote ACP URL `{base_command}`. Authenticate on the remote server or configure a Bearer token."
        );
    }
    let full_cmd = format_terminal_command(base_command, extra_args);

    #[cfg(target_os = "macos")]
    {
        // Terminal starts a shell of its own, which inherits neither variables nor the folder.
        let path = write_login_script(&full_cmd, env, cwd)?;
        let command = login_script_command(&path);
        let escaped = command.replace('\\', "\\\\").replace('"', "\\\"");
        let script = format!("tell application \"Terminal\" to do script \"{escaped}\"");
        let child = Command::new("osascript").args(["-e", &script]).spawn();
        let mut child = child.inspect_err(|_| _ = std::fs::remove_file(&path))?;
        std::thread::spawn(move || {
            // The script removes itself when it runs.
            if !child.wait().is_ok_and(|status| status.success()) {
                let _ = std::fs::remove_file(&path);
            }
        });
        Ok(())
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let shell_cmd = format!(
            "{full_cmd}; echo; echo 'Authentication command finished. You can close this window and click Retry in AgentPool.'; read -r _"
        );
        let env_term = std::env::var("TERMINAL").ok();
        let candidates: Vec<(&str, Vec<&str>)> = [
            env_term.as_deref().map(|t| (t, vec!["-e", "sh", "-c"])),
            Some(("x-terminal-emulator", vec!["-e", "sh", "-c"])),
            Some(("ghostty", vec!["-e", "sh", "-c"])),
            Some(("kitty", vec!["sh", "-c"])),
            Some(("alacritty", vec!["-e", "sh", "-c"])),
            Some(("wezterm", vec!["start", "--", "sh", "-c"])),
            Some(("gnome-terminal", vec!["--", "sh", "-c"])),
            Some(("konsole", vec!["-e", "sh", "-c"])),
            Some(("xfce4-terminal", vec!["-e", "sh", "-c"])),
            Some(("xterm", vec!["-e", "sh", "-c"])),
        ]
        .into_iter()
        .flatten()
        .collect();

        for (bin, prefix) in candidates {
            let mut cmd = Command::new(bin);
            cmd.args(&prefix)
                .arg(&shell_cmd)
                .current_dir(cwd)
                .envs(env.iter().map(|(k, v)| (k, v)));
            if cmd.spawn().is_ok() {
                return Ok(());
            }
        }
        anyhow::bail!("No supported terminal emulator found. Copy and run the command manually.")
    }

    #[cfg(windows)]
    {
        Command::new("cmd")
            .args(["/C", "start", "cmd", "/K", &full_cmd])
            .current_dir(cwd)
            .envs(env.iter().map(|(k, v)| (k, v)))
            .spawn()?;
        Ok(())
    }
}

/// Write a script that only the user can read and that removes itself, then runs `command` in
/// `cwd` with `env`. The values can be keys, so they must not show up in the terminal window
/// or the shell history.
#[cfg(any(target_os = "macos", all(test, unix)))]
fn write_login_script(
    command: &str,
    env: &[(String, String)],
    cwd: &Path,
) -> std::io::Result<std::path::PathBuf> {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;

    let mut script = format!(
        "rm -f -- \"$0\"\ncd {} || exit 1\n",
        shell_quote(&cwd.to_string_lossy())
    );
    for (name, value) in env {
        let is_name = |c: char| c == '_' || c.is_ascii_alphanumeric();
        if name.starts_with(|c: char| is_name(c) && !c.is_ascii_digit())
            && name.chars().all(is_name)
        {
            script.push_str(&format!("export {name}={}\n", shell_quote(value)));
        } else {
            tracing::warn!("`{name}` cannot be set in a shell; the login command runs without it");
        }
    }
    script.push_str(command);
    script.push('\n');

    let path = std::env::temp_dir().join(format!(
        "agentpool-login-{}",
        super::super::messages::generate_idempotency_key()
    ));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)?;
    file.write_all(script.as_bytes())?;
    Ok(path)
}

/// What a terminal has to run for the script at `path`.
#[cfg(any(target_os = "macos", all(test, unix)))]
fn login_script_command(path: &Path) -> String {
    format!("/bin/sh {}", shell_quote(&path.to_string_lossy()))
}

#[cfg(any(target_os = "macos", all(test, unix)))]
fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

pub(super) fn format_terminal_command(base_command: &str, extra_args: &[String]) -> String {
    if extra_args.is_empty() {
        return base_command.to_string();
    }
    let quoted_args: Vec<String> = extra_args
        .iter()
        .map(|arg| {
            if arg.is_empty() || arg.chars().any(|c| c.is_whitespace() || c == '"') {
                format!("\"{}\"", arg.replace('"', "\\\""))
            } else {
                arg.clone()
            }
        })
        .collect();
    format!("{base_command} {}", quoted_args.join(" "))
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;

    use super::*;

    #[test]
    fn login_script_sets_folder_and_variables_and_removes_itself() {
        let cwd = std::fs::canonicalize(std::env::temp_dir())
            .unwrap()
            .join(format!("agentpool login's test {}", std::process::id()));
        std::fs::create_dir_all(&cwd).unwrap();
        let env = [
            ("CLAUDE_CONFIG_DIR", "/home/me/it's $HOME"),
            ("not a name", "x"),
        ]
        .map(|(k, v)| (k.to_string(), v.to_string()));
        let command = r#"printf '%s|%s|%s' "$CLAUDE_CONFIG_DIR" "$(pwd)" done"#;

        let path = write_login_script(command, &env, &cwd).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        let out = Command::new("sh")
            .args(["-c", &login_script_command(&path)])
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            format!("/home/me/it's $HOME|{}|done", cwd.display())
        );
        assert!(!path.exists());
        std::fs::remove_dir_all(&cwd).unwrap();
    }
}
