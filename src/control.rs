//! Private one-command-per-connection socket shared by the shell and CLI.
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{mpsc, oneshot};
use tokio::time::timeout;

pub struct Request {
    pub command: String,
    pub reply: oneshot::Sender<Value>,
}

fn path() -> Result<PathBuf> {
    Ok(
        PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").context("missing XDG_RUNTIME_DIR")?)
            .join("conchy-idle.sock"),
    )
}

pub async fn client(args: &[String]) -> Result<()> {
    let value = timeout(Duration::from_secs(5), async {
        let mut socket = UnixStream::connect(path()?)
            .await
            .context("conchy-idle control unavailable")?;
        let command = args.join(" ");
        ensure!(!command.contains(['\n', '\r']), "invalid command");
        socket.write_all(format!("{command}\n").as_bytes()).await?;
        let mut line = String::new();
        BufReader::new(socket.take(131072))
            .read_line(&mut line)
            .await?;
        Ok::<Value, anyhow::Error>(serde_json::from_str(&line)?)
    })
    .await??;
    if let Some(err) = value["error"].as_str() {
        anyhow::bail!("{err}");
    }
    println!("{}", serde_json::to_string_pretty(&value)?);
    Ok(())
}

pub async fn listen() -> Result<mpsc::Receiver<Request>> {
    let path = path()?;
    if let Ok(meta) = path.symlink_metadata() {
        ensure!(meta.file_type().is_socket(), "unexpected control path");
        match UnixStream::connect(&path).await {
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => {
                std::fs::remove_file(&path)?
            }
            _ => anyhow::bail!("control socket in use"),
        }
    }
    let listener = UnixListener::bind(&path)?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    let (sender, receiver) = mpsc::channel(16);
    tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            let tx = sender.clone();
            tokio::spawn(async move {
                let _ = timeout(Duration::from_secs(4), serve(socket, tx)).await;
            });
        }
    });
    Ok(receiver)
}

async fn serve(mut socket: UnixStream, sender: mpsc::Sender<Request>) -> Result<()> {
    let mut command = String::new();
    BufReader::new((&mut socket).take(4096))
        .read_line(&mut command)
        .await?;
    ensure!(command.ends_with('\n'), "truncated request");
    let (reply, rx) = oneshot::channel();
    sender.send(Request { command, reply }).await?;
    socket
        .write_all(format!("{}\n", rx.await?).as_bytes())
        .await?;
    Ok(())
}
