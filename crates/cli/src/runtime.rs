use anyhow::Context;
use project::manifests::{DependenciesManifest, VersionManifest};
use project::settings::ProjectSettings;
use project::{dependencies, load_project, process_files};
use std::ffi::OsString;
use std::io::{self, ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::{env, fs};
use tokio::io::{AsyncWrite, AsyncWriteExt};
use tokio::process::{Child, Command};
use tokio::sync::mpsc;

pub async fn run_project(
    root_directory: PathBuf,
    profile_name: Option<String>,
    no_setup: bool,
) -> anyhow::Result<()> {
    let project = load_project(&root_directory)?;
    let settings = project.get_settings(profile_name).unwrap_or_else(|_| {
        log::warn!("No settings file was found, using default values...");
        ProjectSettings::default()
    });

    let version = project
        .get_manifest::<VersionManifest>()
        .context("Version manifest file was not found, make sure to run `crafty install` first")?;

    let dependencies = project
        .get_manifest::<DependenciesManifest>()
        .context("Dependency manifest was not found, make sure to run `crafty install` first")?;

    let server_directory = root_directory.join("server");
    fs::create_dir_all(&server_directory)?;

    if no_setup {
        log::warn!("Skipping setup, this is only recommended when running the server for the first time...");
    } else {
        prepare_files(&root_directory, &server_directory, dependencies, &settings)?;
    }

    run_server(&server_directory, version.jar_file, settings).await
}

fn prepare_files(
    root_directory: &Path,
    server_directory: &Path,
    dependencies: DependenciesManifest,
    settings: &ProjectSettings,
) -> anyhow::Result<()> {
    dependencies::prepare_server_dependencies(
        dependencies,
        &root_directory.join(".crafty").join("dependencies"),
        &server_directory,
    )?;

    // TODO: Refactor
    process_files(root_directory, server_directory, settings.clone())
}

async fn run_server<T: AsRef<Path>, U: AsRef<Path>>(
    server_directory: T,
    server_jar: U,
    settings: ProjectSettings,
) -> anyhow::Result<()> {
    log::info!("Running server...");
    let java: OsString = match (env::var("JAVA_BIN").ok(), env::var("JAVA_HOME").ok()) {
        (Some(java_bin), _) => PathBuf::from(java_bin).into(),
        (None, Some(java_home)) => PathBuf::from(java_home).join("bin/java").into(),
        (None, None) => "java".into(),
    };
    let mut command = Command::new(java);
    command.kill_on_drop(true);
    command.current_dir(server_directory.as_ref());

    for arg in settings.jvm_options {
        command.arg(arg);
    }

    command.arg("-jar");
    command.arg(server_jar.as_ref());

    for arg in settings.server_args {
        command.arg(arg);
    }

    let child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .spawn();

    match child {
        Ok(child) => match wait_for_server(child).await {
            Ok(_status) => log::warn!("The server has been stopped!"),
            Err(err) => log::error!("Failed to wait for server process: {}", err),
        },
        Err(err) => match err.kind() {
            ErrorKind::NotFound => {
                log::error!("Could not run server because java was not found!");
                log::warn!("Make sure java is set in your PATH environment variable and you can use it directly from your terminal,\nor set the path to the JRE in your .env file using the \"JAVA_BIN\" variable.");
            }
            _ => {
                log::error!(
                    "Could not run server because of an unknown error! ({})",
                    err.kind()
                );
            }
        },
    }

    Ok(())
}

async fn wait_for_server(mut child: Child) -> io::Result<ExitStatus> {
    let mut stdin = child.stdin.take();
    // Forward terminal stdin on a detached thread so exiting after server stop
    // does not block waiting for a pending stdin read.
    let mut stdin_rx = stdin.as_ref().map(|_| spawn_stdin_forwarder());

    loop {
        tokio::select! {
            status = child.wait() => return status,
            maybe_bytes = recv_stdin(&mut stdin_rx) => match maybe_bytes {
                Some(bytes) => {
                    if let Some(child_stdin) = stdin.as_mut() {
                        if let Err(err) = write_and_flush(child_stdin, &bytes).await {
                            if err.kind() == ErrorKind::BrokenPipe {
                                stdin = None;
                                stdin_rx = None;
                            } else {
                                log::warn!("Failed to forward input to server stdin: {}", err);
                            }
                        }
                    }
                }
                None => {
                    stdin_rx = None;
                }
            },
            res = tokio::signal::ctrl_c() => {
                if let Err(err) = res {
                    log::error!("Failed to listen for Ctrl+C signal: {}", err);
                    continue;
                }
                log::warn!("Received Ctrl+C, shutting down server gracefully...");
                drop(stdin_rx);
                return shutdown_child(&mut child, stdin.as_mut(), async {
                    let _ = tokio::signal::ctrl_c().await;
                })
                .await;
            }
        }
    }
}

fn spawn_stdin_forwarder() -> mpsc::Receiver<Vec<u8>> {
    let (tx, rx) = mpsc::channel(32);
    std::thread::spawn(move || {
        let mut stdin = io::stdin().lock();
        let mut buf = [0u8; 1024];
        loop {
            match stdin.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if tx.blocking_send(buf[..n].to_vec()).is_err() {
                        break;
                    }
                }
                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
    });
    rx
}

async fn recv_stdin(stdin_rx: &mut Option<mpsc::Receiver<Vec<u8>>>) -> Option<Vec<u8>> {
    match stdin_rx.as_mut() {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

async fn write_and_flush<W: AsyncWrite + Unpin>(writer: &mut W, bytes: &[u8]) -> io::Result<()> {
    writer.write_all(bytes).await?;
    writer.flush().await
}

async fn send_stop_command<W: AsyncWrite + Unpin>(stdin: &mut W) -> io::Result<()> {
    write_and_flush(stdin, b"stop\n").await
}

async fn shutdown_child<S, F>(
    child: &mut Child,
    stdin: Option<&mut S>,
    force_stop: F,
) -> io::Result<ExitStatus>
where
    S: AsyncWrite + Unpin,
    F: Future,
{
    if let Some(stdin) = stdin {
        if let Err(err) = send_stop_command(stdin).await {
            if err.kind() != ErrorKind::BrokenPipe {
                log::warn!("Failed to send `stop` command to server stdin: {}", err);
            }
        }
    }

    tokio::select! {
        status = child.wait() => status,
        _ = force_stop => {
            log::warn!("Received second Ctrl+C, force stopping server...");
            if let Err(err) = child.kill().await {
                log::warn!("Failed to force stop server: {}", err);
            }
            child.wait().await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn spawn_stop_listener() -> Child {
        #[cfg(unix)]
        let mut cmd = {
            let mut c = Command::new("sh");
            c.args(["-c", "read line; [ \"$line\" = \"stop\" ]"]);
            c
        };
        #[cfg(windows)]
        let mut cmd = {
            let mut c = Command::new("powershell");
            c.args([
                "-NoProfile",
                "-Command",
                "if ([Console]::In.ReadLine() -eq 'stop') { exit 0 } else { exit 1 }",
            ]);
            c
        };
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .expect("failed to spawn stop listener")
    }

    fn spawn_sleeper() -> Child {
        #[cfg(unix)]
        let mut cmd = {
            let mut c = Command::new("sh");
            c.args(["-c", "sleep 30"]);
            c
        };
        #[cfg(windows)]
        let mut cmd = {
            let mut c = Command::new("powershell");
            c.args(["-NoProfile", "-Command", "Start-Sleep -Seconds 30"]);
            c
        };
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .expect("failed to spawn sleeper")
    }

    fn spawn_immediate_exit() -> Child {
        #[cfg(unix)]
        let mut cmd = {
            let mut c = Command::new("sh");
            c.args(["-c", "exit 0"]);
            c
        };
        #[cfg(windows)]
        let mut cmd = {
            let mut c = Command::new("cmd");
            c.args(["/C", "exit 0"]);
            c
        };
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .expect("failed to spawn immediate exit process")
    }

    #[tokio::test]
    async fn send_stop_command_writes_stop_newline() {
        let mut buf = Vec::new();
        send_stop_command(&mut buf).await.unwrap();
        assert_eq!(buf, b"stop\n");
    }

    #[tokio::test]
    async fn shutdown_child_sends_stop_and_waits_for_exit() {
        let mut child = spawn_stop_listener();
        let mut stdin = child.stdin.take();

        let status = shutdown_child(&mut child, stdin.as_mut(), std::future::pending::<()>())
            .await
            .unwrap();

        assert!(status.success());
    }

    #[tokio::test]
    async fn shutdown_child_force_kills_on_second_signal() {
        let mut child = spawn_sleeper();
        let mut stdin = child.stdin.take();

        let status = shutdown_child(
            &mut child,
            stdin.as_mut(),
            tokio::time::sleep(Duration::from_millis(200)),
        )
        .await
        .unwrap();

        assert!(!status.success());
    }

    #[tokio::test]
    async fn shutdown_child_handles_already_exited_process() {
        let mut child = spawn_immediate_exit();
        let mut stdin = child.stdin.take();
        tokio::time::sleep(Duration::from_millis(100)).await;

        let status = shutdown_child(&mut child, stdin.as_mut(), std::future::pending::<()>())
            .await
            .unwrap();

        assert!(status.success());
    }
}
