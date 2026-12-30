//! One running app per data directory. The first launch holds `run/app.lock` and listens on a
//! loopback port recorded (with a random token) in the owner-only `run/instance` file. A later
//! launch finds the lock held, sends its command-line links (or a request to show the window)
//! to that port, and exits. Messages without the token are ignored, so other users on the
//! machine can't post into the running app.

use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::Context;

/// What a later launch asks the running app to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Message {
    /// Show the main window.
    Focus,
    /// Open a forwarded `superviser://` link (still validated by the receiver).
    Link(String),
}

/// How [`start`] went.
pub enum Start {
    /// This is the only instance: call [`Primary::serve`] to receive later launches.
    Primary(Primary),
    /// Another instance is running and has the message.
    Forwarded,
    /// Another instance holds the lock but couldn't be reached.
    Unreachable(anyhow::Error),
}

pub struct Primary {
    lock: File,
    listener: TcpListener,
    token: String,
}

/// Longest line accepted (prompt links are at most 128 KiB), and most lines per connection.
const MAX_LINE: usize = 132 * 1024;
const MAX_LINES: usize = 16;
const READ_TIMEOUT: Duration = Duration::from_secs(2);
/// How long a later launch waits for a starting first instance to write its port.
const FORWARD_WAIT: Duration = Duration::from_secs(5);

/// Becomes the primary instance for `run_dir`, or forwards `links` (or [`Message::Focus`] when
/// `links` is empty and `focus` is set) to the one already running.
pub fn start(run_dir: &Path, links: &[String], focus: bool) -> anyhow::Result<Start> {
    crate::paths::private_dir(run_dir).with_context(|| format!("creating {}", run_dir.display()))?;
    let lock = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(run_dir.join("app.lock"))
        .context("opening the instance lock")?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => {
            let mut messages: Vec<Message> = links.iter().cloned().map(Message::Link).collect();
            if messages.is_empty() && focus {
                messages.push(Message::Focus);
            }
            return Ok(match forward(run_dir, &messages) {
                Ok(()) => Start::Forwarded,
                Err(e) => Start::Unreachable(e),
            });
        }
        Err(std::fs::TryLockError::Error(e)) => return Err(e).context("locking the instance lock"),
    }
    let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).context("listening for later launches")?;
    let mut raw = [0u8; 16];
    getrandom::fill(&mut raw).map_err(|e| anyhow::anyhow!("random token: {e}"))?;
    let token = hex::encode(raw);
    let port = listener.local_addr()?.port();
    crate::paths::write_private(&run_dir.join("instance"), format!("{port} {token}\n").as_bytes())
        .context("recording the instance port")?;
    Ok(Start::Primary(Primary { lock, listener, token }))
}

impl Primary {
    /// Receives later launches on a background thread for the rest of the process, calling
    /// `on_message` for each message.
    pub fn serve(self, on_message: impl Fn(Message) + Send + 'static) {
        let Primary { lock, listener, token } = self;
        let spawned = std::thread::Builder::new().name("single-instance".into()).spawn(move || {
            let _lock = lock;
            for stream in listener.incoming() {
                let Ok(stream) = stream else { continue };
                // Only loopback can reach the socket; checked anyway.
                if !stream.peer_addr().is_ok_and(|a| a.ip().is_loopback()) {
                    continue;
                }
                for message in read_messages(stream, &token) {
                    on_message(message);
                }
            }
        });
        if let Err(e) = spawned {
            tracing::warn!("couldn't listen for later launches: {e}");
        }
    }
}

fn read_messages(stream: TcpStream, token: &str) -> Vec<Message> {
    let _ = stream.set_read_timeout(Some(READ_TIMEOUT));
    let mut reader = BufReader::new(stream.take((MAX_LINE * (MAX_LINES + 1)) as u64));
    let mut line = String::new();
    let mut next_line = |line: &mut String| -> bool {
        line.clear();
        let mut limited = (&mut reader).take(MAX_LINE as u64);
        matches!(limited.read_line(line), Ok(n) if n > 0) && line.ends_with('\n')
    };
    if !next_line(&mut line) || !constant_time_eq(line.trim_end().as_bytes(), token.as_bytes()) {
        return Vec::new();
    }
    let mut out = Vec::new();
    while out.len() < MAX_LINES && next_line(&mut line) {
        let text = line.trim_end_matches(['\r', '\n']);
        if text == "focus" {
            out.push(Message::Focus);
        } else if let Some(link) = text.strip_prefix("link ") {
            out.push(Message::Link(link.to_string()));
        }
    }
    out
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn forward(run_dir: &Path, messages: &[Message]) -> anyhow::Result<()> {
    let deadline = Instant::now() + FORWARD_WAIT;
    let mut last_error = anyhow::anyhow!("the running instance hasn't recorded its port");
    while Instant::now() < deadline {
        match try_forward(run_dir, messages) {
            Ok(()) => return Ok(()),
            Err(e) => last_error = e,
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    Err(last_error)
}

fn try_forward(run_dir: &Path, messages: &[Message]) -> anyhow::Result<()> {
    let record = std::fs::read_to_string(run_dir.join("instance"))?;
    let (port, token) = record.trim().split_once(' ').context("malformed instance record")?;
    let port: u16 = port.parse()?;
    let mut stream = TcpStream::connect_timeout(&SocketAddr::from((Ipv4Addr::LOCALHOST, port)), Duration::from_secs(1))?;
    let mut payload = format!("{token}\n");
    for message in messages.iter().take(MAX_LINES) {
        match message {
            Message::Focus => payload.push_str("focus\n"),
            // A link never holds a raw newline (it would end the line); skip any that does.
            Message::Link(link) if !link.contains(['\n', '\r']) && link.len() < MAX_LINE - 8 => {
                payload.push_str("link ");
                payload.push_str(link);
                payload.push('\n');
            }
            Message::Link(_) => {}
        }
    }
    stream.write_all(payload.as_bytes())?;
    stream.flush()?;
    let _ = stream.shutdown(std::net::Shutdown::Write);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    fn run_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("sv-instance-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn a_second_launch_forwards_its_links_to_the_first() {
        let dir = run_dir("forward");
        let Start::Primary(primary) = start(&dir, &[], true).unwrap() else { panic!("expected primary") };
        let (tx, rx) = mpsc::channel();
        primary.serve(move |m| {
            let _ = tx.send(m);
        });

        let links = vec!["superviser://new?prompt=hi".to_string()];
        assert!(matches!(start(&dir, &links, true).unwrap(), Start::Forwarded));
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            Message::Link("superviser://new?prompt=hi".into())
        );
        assert!(matches!(start(&dir, &[], true).unwrap(), Start::Forwarded));
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), Message::Focus);
    }

    #[test]
    fn messages_without_the_token_are_ignored() {
        let dir = run_dir("token");
        let Start::Primary(primary) = start(&dir, &[], true).unwrap() else { panic!("expected primary") };
        let (tx, rx) = mpsc::channel();
        primary.serve(move |m| {
            let _ = tx.send(m);
        });
        let record = std::fs::read_to_string(dir.join("instance")).unwrap();
        let port: u16 = record.split_whitespace().next().unwrap().parse().unwrap();
        let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        stream.write_all(b"wrong-token\nfocus\nlink superviser://new?prompt=x\n").unwrap();
        drop(stream);
        assert!(rx.recv_timeout(Duration::from_millis(500)).is_err());
    }
}
