use std::io::{self, Write};

use base64::{Engine as _, engine::general_purpose::STANDARD};

pub(super) async fn copy(text: &str) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    if std::env::var_os("SSH_CONNECTION").is_none() && std::env::var_os("SSH_TTY").is_none() {
        return copy_to_macos(text).await;
    }

    let mut output = io::stdout().lock();
    write!(output, "\x1b]52;c;{}\x1b\\", STANDARD.encode(text))?;
    output.flush()
}

#[cfg(target_os = "macos")]
async fn copy_to_macos(text: &str) -> io::Result<()> {
    use std::process::Stdio;

    use tokio::io::AsyncWriteExt;
    use tokio::process::Command;

    let mut child = Command::new("/usr/bin/pbcopy")
        .env("LC_ALL", "en_US.UTF-8")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    let mut input = child.stdin.take().expect("pbcopy stdin is piped");
    input.write_all(text.as_bytes()).await?;
    drop(input);
    let status = child.wait().await?;
    if !status.success() {
        return Err(io::Error::other(format!("pbcopy exited with {status}")));
    }
    Ok(())
}
