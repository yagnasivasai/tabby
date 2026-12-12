use anyhow::{Context, Result, bail, ensure};
use std::{
    io,
    path::PathBuf,
    pin::Pin,
    process::Stdio,
    task::{Context as TaskContext, Poll},
};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    process::{Child, ChildStdin, ChildStdout, Command},
};

#[derive(Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProxyCommand {
    pub program: PathBuf,
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shell: Option<String>,
}

pub(super) struct CommandStream {
    stdout: ChildStdout,
    stdin: Option<ChildStdin>,
    // The helper belongs to the transport. Dropping the stream signals the
    // direct child even if its pipes are blocked or the handshake is cancelled.
    _child: Child,
}

impl ProxyCommand {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.program.is_absolute(),
            "ProxyCommand requires an absolute executable path"
        );
        #[cfg(windows)]
        ensure!(
            self.program
                .extension()
                .and_then(|value| value.to_str())
                .is_some_and(|value| value.eq_ignore_ascii_case("exe")),
            "Windows ProxyCommand requires an .exe file"
        );
        if let Some(shell) = &self.shell {
            ensure!(
                !shell.trim().is_empty()
                    && shell.len() <= 8192
                    && !shell.contains(['\0', '\r', '\n']),
                "Invalid ProxyCommand shell text"
            );
            ensure!(
                self.args.is_empty(),
                "A shell ProxyCommand cannot also use argv"
            );
            #[cfg(windows)]
            ensure!(
                self.program
                    .file_name()
                    .is_some_and(|name| name.eq_ignore_ascii_case("cmd.exe")),
                "A Windows shell ProxyCommand must use cmd.exe"
            );
        }
        ensure!(self.args.len() <= 128, "Too many ProxyCommand arguments");
        Ok(())
    }

    pub(super) fn spawn(&self, host: &str, port: u16, user: &str) -> Result<CommandStream> {
        self.validate()?;
        let port = port.to_string();
        let mut command = Command::new(&self.program);
        if let Some(template) = &self.shell {
            ensure!(
                [host, user].iter().all(|value| value
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric()
                        || matches!(byte, b'.' | b'-' | b'_' | b'@' | b':'))),
                "Shell ProxyCommand destination contains unsafe characters"
            );
            let expanded = substitute(template, host, &port, user)?;
            #[cfg(windows)]
            command
                .args(["/D", "/V:OFF", "/S", "/C"])
                .raw_arg(format!("{quote}{expanded}{quote}", quote = char::from(34)));
            #[cfg(not(windows))]
            command.args(["-c", &expanded]);
        } else {
            let args = self
                .args
                .iter()
                .map(|arg| substitute(arg, host, &port, user))
                .collect::<Result<Vec<_>>>()?;
            command.args(args);
        }
        command
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        #[cfg(windows)]
        command.creation_flags(0x08000000); // CREATE_NO_WINDOW
        let mut child = command
            .spawn()
            .context("Launching ProxyCommand executable")?;
        let stdin = child
            .stdin
            .take()
            .context("ProxyCommand stdin unavailable")?;
        let stdout = child
            .stdout
            .take()
            .context("ProxyCommand stdout unavailable")?;
        Ok(CommandStream {
            stdout,
            stdin: Some(stdin),
            _child: child,
        })
    }
}

fn substitute(value: &str, host: &str, port: &str, user: &str) -> Result<String> {
    let mut result = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(ch) = chars.next() {
        if ch != '%' {
            result.push(ch);
            continue;
        }
        match chars.next() {
            Some('h') => result.push_str(host),
            Some('p') => result.push_str(port),
            Some('r') => result.push_str(user),
            Some('%') => result.push('%'),
            _ => bail!("ProxyCommand supports %h, %p, %r, and %% placeholders"),
        }
    }
    Ok(result)
}

impl AsyncRead for CommandStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().stdout).poll_read(cx, buf)
    }
}

impl AsyncWrite for CommandStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut().stdin.as_mut() {
            Some(stdin) => Pin::new(stdin).poll_write(cx, buf),
            None => Poll::Ready(Err(io::ErrorKind::BrokenPipe.into())),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        match self.get_mut().stdin.as_mut() {
            Some(stdin) => Pin::new(stdin).poll_flush(cx),
            None => Poll::Ready(Ok(())),
        }
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        match self.as_mut().poll_flush(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(result) => {
                self.get_mut().stdin.take();
                Poll::Ready(result)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placeholders_are_literal_argument_values() -> Result<()> {
        assert_eq!(
            substitute("%r@%h:%p%%", "dest;test", "2222", "user name")?,
            "user name@dest;test:2222%"
        );
        assert!(substitute("%x", "host", "22", "user").is_err());
        Ok(())
    }
    #[cfg(windows)]
    #[tokio::test]
    async fn windows_shell_proxy_expands_tokens_and_runs_pipeline() -> Result<()> {
        use tokio::io::AsyncReadExt;
        let system =
            PathBuf::from(std::env::var_os("SystemRoot").context("SystemRoot unavailable")?)
                .join("System32");
        let options = ProxyCommand {
            program: system.join("cmd.exe"),
            args: Vec::new(),
            shell: Some(format!(
                r#"echo %h:%p| "{}" /L /X "fixture:2222""#,
                system.join("findstr.exe").display()
            )),
        };
        assert!(options.spawn("bad&command", 2222, "user").is_err());
        let mut stream = options.spawn("fixture", 2222, "user")?;
        let mut output = String::new();
        tokio::time::timeout(super::super::DEADLINE, stream.read_to_string(&mut output)).await??;
        assert_eq!(output.trim(), "fixture:2222");
        Ok(())
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn proxy_command_transports_binary_stdio_on_windows() -> Result<()> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let program =
            PathBuf::from(std::env::var_os("SystemRoot").context("SystemRoot unavailable")?)
                .join("System32/WindowsPowerShell/v1.0/powershell.exe");
        let options = ProxyCommand {
            program,
            shell: None,
            args: [
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "[Console]::OpenStandardInput().CopyTo([Console]::OpenStandardOutput())",
            ]
            .map(str::to_owned)
            .into(),
        };
        let mut stream = options.spawn("127.0.0.1", 22, "test")?;
        let packet = [0, 200, 10, 13, 255];
        stream.write_all(&packet).await?;
        stream.shutdown().await?;
        let mut received = Vec::new();
        tokio::time::timeout(super::super::DEADLINE, stream.read_to_end(&mut received)).await??;
        assert_eq!(received, packet);
        Ok(())
    }
}
