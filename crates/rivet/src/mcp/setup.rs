//! Helps a person connect an agent: the settings to copy, and a test of the connection.

use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use super::policy::{Agent, Level, Target, closed};
use super::{local, protocol};
use crate::app::App;
use crate::ui::time;

/// An agent app that Rivet can give exact settings for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Client {
    /// Anthropic's agent for the terminal.
    #[default]
    ClaudeCode,
    /// Anthropic's desktop app.
    ClaudeDesktop,
    /// OpenAI's agent for the terminal.
    Codex,
    /// The Cursor editor.
    Cursor,
}

impl Client {
    /// Every client, in the order of the page.
    pub(crate) const ALL: [Self; 4] = [Self::ClaudeCode, Self::ClaudeDesktop, Self::Codex, Self::Cursor];

    /// The name that its maker uses.
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::ClaudeCode => "Claude Code",
            Self::ClaudeDesktop => "Claude Desktop",
            Self::Codex => "Codex",
            Self::Cursor => "Cursor",
        }
    }

    /// Where the person puts the copied text.
    pub(crate) const fn advice(self) -> &'static str {
        match self {
            Self::ClaudeCode | Self::Codex if cfg!(windows) => "Run this command in PowerShell.",
            Self::ClaudeCode | Self::Codex => "Run this command in a terminal.",
            Self::ClaudeDesktop => {
                "Open Settings > Developer > Edit config. Add these lines to the file, then restart Claude Desktop. If the file already has \"mcpServers\", add only the \"rivet\" part."
            }
            Self::Cursor => {
                "Add these lines to .cursor/mcp.json in your home folder. If the file already has \"mcpServers\", add only the \"rivet\" part."
            }
        }
    }

    /// The command or the settings that start `program` as the bridge.
    pub(crate) fn text(self, program: &Path) -> String {
        match self {
            Self::ClaudeCode => format!("claude mcp add --scope user rivet -- {} mcp", quoted(program, cfg!(windows))),
            Self::Codex => format!("codex mcp add rivet -- {} mcp", quoted(program, cfg!(windows))),
            Self::ClaudeDesktop | Self::Cursor => {
                let settings = json!({"mcpServers":{"rivet":{"command":program.to_string_lossy(),"args":["mcp"]}}});
                format!("{settings:#}")
            }
        }
    }
}

/// Writes a path as one word of a command, for PowerShell on Windows and a POSIX shell elsewhere.
///
/// Both take everything between single quotes as it is, except a single quote. PowerShell also ends
/// the text at a curly single quote, and reads two of any kind as one.
fn quoted(path: &Path, windows: bool) -> String {
    let text = path.to_string_lossy();
    if text.chars().all(|c| c.is_ascii_alphanumeric() || "/._-+:".contains(c) || (windows && c == '\\')) {
        text.into_owned()
    } else if windows {
        let mut word = String::from("'");
        for c in text.chars() {
            if matches!(c, '\'' | '\u{2018}'..='\u{201b}') {
                word.push(c);
            }
            word.push(c);
        }
        word + "'"
    } else {
        format!("'{}'", text.replace('\'', r"'\''"))
    }
}

/// The path of the installed app for an agent to start, or `None` if the system does not tell it.
///
/// An AppImage unpacks to another folder at each start, so agents must start the image itself.
pub(crate) fn program() -> Option<PathBuf> {
    #[cfg(target_os = "linux")]
    if let Some(image) = std::env::var_os("APPIMAGE").map(PathBuf::from).filter(|path| path.is_absolute()) {
        return Some(image);
    }
    std::env::current_exe().ok()
}

/// What a test of the connection found.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Connection {
    /// Whether an agent on this computer can reach the window.
    pub ready: bool,
    /// What the person must know or do, in full sentences.
    pub message: String,
}

impl Connection {
    /// A test that failed, with advice.
    fn failed(message: impl Into<String>) -> Self {
        Self { ready: false, message: message.into() }
    }
}

/// The last agent that tried to connect since the window opened. It stays in memory only.
pub(crate) struct Contact {
    /// Who connected, or why Rivet refused the connection.
    pub(super) agent: Result<Agent, &'static str>,
    /// When it tried.
    pub(super) at: Timestamp,
}

/// Why the app refused a connection before it knew the agent's name.
pub(super) const UNKNOWN_PROGRAM: &str = "Rivet could not identify its program. Start the agent under your own account on this computer.";
/// The limit protects the window from a client that opens connections in a loop.
pub(super) const TOO_MANY: &str = "Too many agents are connected. Close one of them.";
/// A name with line breaks or hidden characters could change the meaning of a question.
pub(super) const BAD_NAME: &str = "Its name is longer than 80 characters or has characters that Rivet does not show.";
/// The app answers nothing in time.
const BUSY: &str = "Rivet is open, but it does not answer. Wait a moment and try again. If that does not help, restart Rivet.";

/// What an agent would find now. The window and `rivet mcp --check` both show this.
///
/// Any program under this account can ask, without a grant. So this says nothing about a workspace.
pub(super) fn report(app: &App) -> Connection {
    if !app.preferences.mcp {
        return Connection::failed("Local agents are off. Turn on \"Allow local agents\" in Preferences > Agents.");
    }
    let mut message = "Rivet is ready for agents. ".to_owned();
    match &app.agents.last {
        None => message.push_str("No agent has connected since Rivet started."),
        Some(Contact { agent: Err(problem), at }) => {
            message.push_str(&format!("The last agent could not connect at {}. {problem}", time::clock(*at, &app.zone)));
        }
        Some(Contact { agent: Ok(agent), at }) => {
            let waits = app.agents.question.as_ref().is_some_and(|question| question.agent == *agent);
            let access = match app.agents.book.grant(agent).map(|(_, level)| level) {
                None if waits => "It waits for your answer in Rivet.",
                None => "You have not allowed it yet. Restart the agent, then answer the question in Rivet.",
                Some(Level::Blocked) => "You blocked it.",
                Some(Level::Read) => "It can only read.",
                Some(Level::Ask) => "It can read, and it asks before each change.",
                Some(Level::Act) => "It can read and make changes.",
            };
            message.push_str(&format!("{} connected last, at {}. {access}", agent.name, time::clock(*at, &app.zone)));
        }
    }
    Connection { ready: true, message }
}

/// The report for the person at the window, who may also know what the owners chose.
pub(super) fn local_report(app: &App) -> Connection {
    let mut found = report(app);
    if found.ready && Target::current(app).workspace.is_some_and(|workspace| closed(app, workspace)) {
        found.message.push_str(" An owner turned agents off in the open workspace.");
    }
    found
}

/// Says what to do when nothing answers on the local endpoint.
fn advice(error: &io::Error) -> &'static str {
    match error.kind() {
        ErrorKind::NotFound | ErrorKind::ConnectionRefused => {
            "Rivet does not accept agents now. Open Rivet, then turn on \"Allow local agents\" in Preferences > Agents."
        }
        ErrorKind::PermissionDenied => {
            "Rivet refused its own connection folder, because another account can change it. Sign out of this computer, sign in, and try again."
        }
        _ => "Rivet cannot open its connection for agents. Restart Rivet and try again.",
    }
}

/// Opens the local endpoint as an agent does, and waits until the app answers.
///
/// # Errors
/// Returns advice if nothing answers or if the endpoint is not safe.
async fn reach() -> Result<(), &'static str> {
    let stream = local::connect().await.map_err(|error| advice(&error))?;
    greeted(stream).await
}

/// Asks for a report and waits for the start of any answer. An open connection alone proves nothing,
/// because the app accepts one before it looks for a free place.
///
/// # Errors
/// Returns advice if the app closes the connection or sends nothing in time.
async fn greeted(mut stream: impl AsyncRead + AsyncWrite + Unpin) -> Result<(), &'static str> {
    let ask = async {
        stream.write_all(protocol::check_request().as_bytes()).await?;
        stream.read_u8().await
    };
    match tokio::time::timeout(super::BRIDGE_DRAIN_TIMEOUT, ask).await {
        Ok(Ok(_)) => Ok(()),
        // The app closes a connection of its own window only when every place is taken.
        Ok(Err(_)) => Err(TOO_MANY),
        Err(_) => Err(BUSY),
    }
}

/// Answers the test of the window without a report, which the window can make itself.
///
/// It then reads until the window closes its end, because Windows can lose an answer that nobody has
/// read yet.
pub(super) async fn greet(mut read: impl AsyncRead + Unpin, mut write: impl AsyncWrite + Unpin) {
    // A window that stopped waiting needs no answer, so an error changes nothing.
    if write.write_all(b"\n").await.is_ok() {
        let _ = tokio::io::copy(&mut read, &mut tokio::io::sink()).await;
    }
}

/// Tests the endpoint for the window. The button and the action both use this path.
pub(crate) fn test(app: &mut App, done: impl FnOnce(&mut App, Connection) + Send + 'static) {
    if !app.preferences.mcp {
        let off = local_report(app);
        return done(app, off);
    }
    app.backend.spawn(reach(), move |app, result| {
        let found = result.map_or_else(Connection::failed, |()| local_report(app));
        done(app, found);
    });
}

/// Tests the endpoint from a terminal, and asks the app what it knows.
pub(super) async fn check() -> Connection {
    use tokio::io::{AsyncBufReadExt, BufReader};
    let mut stream = match local::connect().await {
        Ok(stream) => stream,
        Err(error) => return Connection::failed(advice(&error)),
    };
    let ask = async {
        stream.write_all(protocol::check_request().as_bytes()).await?;
        let mut line = String::new();
        BufReader::new(stream).take(64 * 1024).read_line(&mut line).await?;
        Ok::<_, io::Error>(line)
    };
    match tokio::time::timeout(super::BRIDGE_DRAIN_TIMEOUT, ask).await {
        Ok(Ok(line)) if !line.is_empty() => protocol::check_result(&line).unwrap_or_else(|| Connection::failed(BUSY)),
        // The app closes a stream from a program that it cannot identify.
        Ok(_) => Connection::failed(format!("Rivet closed the connection. {UNKNOWN_PROGRAM}")),
        Err(_) => Connection::failed(BUSY),
    }
}

/// The answer when the window has too much work to look.
pub(super) fn busy() -> Connection {
    Connection::failed(BUSY)
}

#[cfg(test)]
mod tests {
    //! The copied text must start the right program, whatever its path is.
    use super::*;

    /// Each shell gets one word. A plain path stays easy to read.
    #[test]
    fn paths_become_one_word() {
        for (path, windows, expected) in [
            ("/usr/bin/rivet", false, "/usr/bin/rivet"),
            ("/Applications/My Apps/Rivet.app/Contents/MacOS/rivet", false, "'/Applications/My Apps/Rivet.app/Contents/MacOS/rivet'"),
            ("/home/o'neil/$x/rivet", false, r"'/home/o'\''neil/$x/rivet'"),
            (r"C:\Rivet\rivet.exe", true, r"C:\Rivet\rivet.exe"),
            (r"C:\Program Files\Rivet\rivet.exe", true, r"'C:\Program Files\Rivet\rivet.exe'"),
            (r"C:\Apps\$team\`$(x)\rivet.exe", true, r"'C:\Apps\$team\`$(x)\rivet.exe'"),
            ("C:\\o'neil\\\u{2019}s\\rivet.exe", true, "'C:\\o''neil\\\u{2019}\u{2019}s\\rivet.exe'"),
        ] {
            assert_eq!(quoted(Path::new(path), windows), expected);
        }
    }

    /// The window needs an answer. A connection that the app drops at once is not a success.
    #[tokio::test]
    async fn an_open_connection_is_not_enough() {
        let (window, app) = tokio::io::duplex(8);
        drop(app);
        assert_eq!(greeted(window).await, Err(TOO_MANY));

        let (window, app) = tokio::io::duplex(8);
        let (read, write) = tokio::io::split(app);
        // `greet` ends only after `greeted` drops its side of the stream.
        let (found, ()) = tokio::join!(greeted(window), greet(read, write));
        assert_eq!(found, Ok(()));
    }

    /// The settings are JSON with the exact path, and each command ends with the bridge.
    #[test]
    fn each_client_starts_the_bridge() {
        let program = Path::new(r#"/opt/a "b"\rivet"#);
        for client in Client::ALL {
            let text = client.text(program);
            if matches!(client, Client::ClaudeDesktop | Client::Cursor) {
                let settings: serde_json::Value = serde_json::from_str(&text).unwrap();
                assert_eq!(settings["mcpServers"]["rivet"], json!({"command":program.to_str().unwrap(),"args":["mcp"]}));
            } else {
                assert!(text.ends_with(" mcp") && text.contains(&quoted(program, cfg!(windows))), "{text}");
            }
        }
    }
}
