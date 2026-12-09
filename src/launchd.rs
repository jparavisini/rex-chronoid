//! Runs the daemon at login. Rex has no plugin supervisor, so launchd is the
//! one: it starts the daemon when you log in and again if it ever exits.

use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};
use std::process::Command;

const LABEL: &str = "com.github.jparavisini.rex-chronoid";

fn agent_file() -> PathBuf {
    crate::paths::home().join("Library/LaunchAgents").join(format!("{LABEL}.plist"))
}

fn domain() -> String {
    format!("gui/{}", unsafe { libc::getuid() })
}

pub fn install() -> Result<()> {
    let executable = std::env::current_exe().context("find this executable")?;
    // launchd starts the daemon with a bare PATH. The daemon runs `rex` and
    // `git`, so it is given the directories they are in today.
    let path = [directory_of("rex")?, directory_of("git")?, "/usr/bin".into(), "/bin".into()].join(":");
    let log = crate::paths::log_file();
    std::fs::create_dir_all(crate::paths::state_dir()).context("create the state directory")?;
    let plist = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>{LABEL}</string>
  <key>ProgramArguments</key>
  <array><string>{}</string><string>daemon</string></array>
  <key>EnvironmentVariables</key>
  <dict><key>PATH</key><string>{}</string></dict>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>StandardErrorPath</key><string>{}</string>
  <key>StandardOutPath</key><string>{}</string>
</dict>
</plist>
"#,
        xml(&executable),
        xml(Path::new(&path)),
        xml(&log),
        xml(&log),
    );
    let file = agent_file();
    std::fs::create_dir_all(file.parent().expect("the agent file has a directory"))?;
    // Replace a daemon installed from an older build.
    let _ = launchctl(&["bootout", &format!("{}/{LABEL}", domain())]);
    std::fs::write(&file, plist).with_context(|| format!("write {}", file.display()))?;
    launchctl(&["bootstrap", &domain(), &file.to_string_lossy()])?;
    println!("rex-chronoid runs at login from {}", executable.display());
    println!("Log: {}", log.display());
    Ok(())
}

pub fn uninstall() -> Result<()> {
    // Not loaded is already the state asked for.
    let _ = launchctl(&["bootout", &format!("{}/{LABEL}", domain())]);
    match std::fs::remove_file(agent_file()) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).context("remove the launch agent"),
    }
    println!("rex-chronoid no longer runs at login");
    Ok(())
}

fn launchctl(args: &[&str]) -> Result<()> {
    let output = Command::new("launchctl").args(args).output().context("run launchctl")?;
    if !output.status.success() {
        bail!("launchctl {}: {}", args.join(" "), String::from_utf8_lossy(&output.stderr).trim());
    }
    Ok(())
}

/// The directory on today's PATH that holds a program.
fn directory_of(program: &str) -> Result<String> {
    std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .find(|dir| dir.join(program).is_file())
        .map(|dir| dir.to_string_lossy().into_owned())
        .with_context(|| format!("{program} is not on PATH"))
}

fn xml(path: &Path) -> String {
    path.to_string_lossy().replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}
