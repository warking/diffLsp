//! Neither a partial header on stdout nor a full stdin pipe may prevent
//! deadlines or shutdown. Only the two pipe pumps perform blocking I/O.
use std::{
    io::{BufRead, BufReader, Read, Write},
    process::{Child, Command, Stdio},
    sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde_json::{Value, json};

use super::protocol;

pub(super) enum Event {
    Wake,
    Message(Value),
    Failed(anyhow::Error),
}

fn read_message(input: &mut impl BufRead) -> Result<Value> {
    let mut headers = (&mut *input).take(8192);
    let mut length = None;
    let mut line = String::new();
    loop {
        line.clear();
        ensure!(
            headers.read_line(&mut line)? > 0,
            "LSP server closed stdout or sent oversized headers"
        );
        if line == "\r\n" || line == "\n" {
            break;
        }
        let (name, value) = line.split_once(':').context("Malformed LSP header")?;
        if name.eq_ignore_ascii_case("Content-Length") {
            length = Some(value.trim().parse::<usize>()?);
        }
    }
    let len = length.context("Missing LSP Content-Length")?;
    ensure!(len <= 32 * 1024 * 1024, "LSP message exceeds 32 MiB");
    let mut body = vec![0; len];
    input.read_exact(&mut body)?;
    Ok(serde_json::from_slice(&body)?)
}

fn write_message(output: &mut impl Write, message: &Value) -> Result<()> {
    if message["type"] == "request" && message.get("seq").is_some() {
        serde_json::to_writer(&mut *output, message)?;
        output.write_all(b"\n")?;
        output.flush()?;
        return Ok(());
    }
    let body = serde_json::to_vec(message)?;
    write!(output, "Content-Length: {}\r\n\r\n", body.len())?;
    output.write_all(&body)?;
    output.flush()?;
    Ok(())
}

pub(super) struct Server {
    child: Child,
    incoming: Receiver<Event>,
    outgoing: SyncSender<Value>,
}

impl Server {
    pub fn spawn(
        mut command: Command,
        events: SyncSender<Event>,
        incoming: Receiver<Event>,
    ) -> Result<Self> {
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        let child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .with_context(|| format!("Starting {}", command.get_program().to_string_lossy()))?;
        let (outgoing, messages) = mpsc::sync_channel(32);
        let mut server = Self {
            child,
            incoming,
            outgoing,
        };
        let mut input = BufReader::new(server.child.stdout.take().unwrap());
        let mut output = server.child.stdin.take().unwrap();
        let errors = events.clone();
        thread::Builder::new()
            .name("lsp-stdin".into())
            .spawn(move || {
                for message in messages {
                    if let Err(err) = write_message(&mut output, &message) {
                        let _ = errors.send(Event::Failed(err.context("Writing to LSP server")));
                        break;
                    }
                }
            })?;
        thread::Builder::new()
            .name("lsp-stdout".into())
            .spawn(move || {
                loop {
                    match read_message(&mut input) {
                        Ok(mut message) => {
                            if message["type"] == "response"
                                && let Some(id) = message["request_seq"].as_u64()
                            {
                                message["id"] = id.into();
                            }
                            // Ignore diagnostics, logs and progress notifications.
                            if message.get("id").is_some()
                                && events.send(Event::Message(message)).is_err()
                            {
                                break;
                            }
                        }
                        Err(err) => {
                            let _ =
                                events.send(Event::Failed(err.context("Reading from LSP server")));
                            break;
                        }
                    }
                }
            })?;
        Ok(server)
    }

    pub fn send(&self, message: Value) -> Result<()> {
        self.outgoing
            .try_send(message)
            .map_err(|_| anyhow!("LSP server not reading stdin"))
    }

    pub fn receive(&self, deadline: Instant, folder: &Value) -> Result<Option<Value>> {
        match self
            .incoming
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        {
            Ok(Event::Message(msg)) if msg.get("method").is_some() => {
                self.send(protocol::answer(&msg, folder))?;
                Ok(None)
            }
            Ok(Event::Message(msg)) => Ok(Some(msg)),
            Ok(Event::Failed(err)) => Err(err),
            Ok(Event::Wake) | Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => bail!("LSP disconnected"),
        }
    }

    pub fn shutdown(&self) {
        if self
            .send(json!({"jsonrpc":"2.0", "id":0, "method":"shutdown", "params":null}))
            .is_err()
        {
            return;
        }
        let until = Instant::now() + Duration::from_millis(80);
        while Instant::now() < until {
            match self
                .incoming
                .recv_timeout(until.saturating_duration_since(Instant::now()))
            {
                Ok(Event::Message(message))
                    if message["id"] == 0 && message.get("method").is_none() =>
                {
                    let _ = self.send(json!({"jsonrpc":"2.0", "method":"exit"}));
                }
                Ok(Event::Failed(_)) | Err(_) => break,
                _ => (),
            }
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        // Clean up descendants too (tsserver, build tools). Never wait for
        // pipe threads: descendants outside our group might inherit the fds.
        #[cfg(unix)]
        {
            unsafe extern "C" {
                fn killpg(group: i32, signal: i32) -> i32;
            }
            // SAFETY: process_group(0) made this child the group leader. It
            // hasn't been reaped, so its PID cannot have been reused.
            unsafe {
                killpg(self.child.id() as i32, 9);
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn byte_length_and_optional_headers_preserve_next_frame() {
        let mut bytes = "content-length: 4\r\nContent-Type: application/vscode-jsonrpc; charset=utf-8\r\n\r\n\"λ\"".as_bytes().to_vec();
        write_message(&mut bytes, &json!({"id":2})).unwrap();
        let mut stream = bytes.as_slice();
        assert_eq!(read_message(&mut stream).unwrap(), "λ");
        assert_eq!(read_message(&mut stream).unwrap()["id"], 2);
        assert!(read_message(&mut &b"Content-Length: 9999999999\r\n\r\n"[..]).is_err());
    }
}
