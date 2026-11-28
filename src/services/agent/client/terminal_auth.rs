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
        let escaped = full_cmd.replace('\\', "\\\\").replace('"', "\\\"");
        let script = format!("tell application \"Terminal\" to do script \"{escaped}\"");
        Command::new("osascript")
            .args(["-e", &script])
            .current_dir(cwd)
            .envs(env.iter().map(|(k, v)| (k, v)))
            .spawn()?;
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

