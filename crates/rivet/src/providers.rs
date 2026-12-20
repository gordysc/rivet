//! The AI providers that can refine a draft, and how Rivet reaches each one.
//!
//! Each person uses their own account, and Rivet keeps to what each provider's terms allow:
//!
//! - **Claude** is called with the person's own Anthropic API key, through Anthropic's SDK. Anthropic
//!   doesn't let other apps use a Claude subscription, so Rivet never starts Claude Code or offers to
//!   sign in to claude.ai.
//! - **Codex** and **Antigravity** run as the unmodified command-line tools that the person installed
//!   and signed in to. Rivet never reads, copies or asks for what they sign in with.
//!
//! A prompt goes to a tool on its standard input, never as an argument, because other programs can
//! read arguments. Nothing a provider says in an error is shown or logged, because it can repeat the
//! draft.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, SystemTime};
use std::{env, fs, io};

use anthropic::types::beta::messages::{
    BetaEffortLevel, BetaFallbacksParam, BetaMessageParam, BetaOutputConfig, BetaStopReason, MessageCreateParams,
};
use anthropic::types::models::{EffortCapability, ModelInfo, ModelListLifecycleItem, ModelListParams};
use anthropic::{ApiErrorKind, CallError, Client};
use rivet_core::account::Secret;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::oneshot;
use uuid::Uuid;

use crate::models::{self, Choice, Effort, Model};
use crate::saved;

/// How long a provider may take to refine a draft.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(90);
/// How long a small question may take, such as whether someone is signed in or which models there are.
const CHECK_TIMEOUT: Duration = Duration::from_secs(20);
/// The most that is read from a tool, in bytes, so that a broken one can't fill the memory.
const MAX_OUTPUT: u64 = 1024 * 1024;
/// The most that is read from a list of models, in bytes. Codex prints each model's whole instructions
/// too, which is almost a megabyte.
const MAX_LIST: u64 = 16 * 1024 * 1024;
/// The Claude model that refines drafts until the person chooses another.
const CLAUDE_MODEL: &str = "claude-opus-5-5";
/// The most tokens Claude may use for its thinking and its answer.
const CLAUDE_MAX_TOKENS: i64 = 16_000;
/// Lets another Claude model answer when the first one's safety check refuses by mistake. Only the
/// models in [`CLAUDE_FALLBACKS`] have this.
const CLAUDE_FALLBACK_BETA: &str = "server-side-fallback-2026-07-01";
/// How the IDs start of the Claude models that another model can answer for.
const CLAUDE_FALLBACKS: [&str; 3] = ["claude-opus-5", "claude-fable-5", "claude-sonnet-5-5"];

/// Who refines drafts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Provider {
    /// Anthropic's Claude, with the person's own API key.
    Claude,
    /// OpenAI, through the Codex command-line tool.
    Codex,
    /// Google, through the Antigravity command-line tool.
    Antigravity,
}

impl Provider {
    /// Every provider, in the order that Preferences lists them.
    pub const ALL: [Self; 3] = [Self::Claude, Self::Codex, Self::Antigravity];

    /// What people call it.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Claude => "Claude",
            Self::Codex => "OpenAI Codex",
            Self::Antigravity => "Google Antigravity",
        }
    }

    /// The company that gets the draft.
    #[must_use]
    pub const fn company(self) -> &'static str {
        match self {
            Self::Claude => "Anthropic",
            Self::Codex => "OpenAI",
            Self::Antigravity => "Google",
        }
    }

    /// How Rivet reaches it, and whose account pays.
    #[must_use]
    pub const fn description(self) -> &'static str {
        match self {
            Self::Claude => "Uses your API key. Anthropic bills you for each use.",
            Self::Codex => "Uses the Codex CLI, and the account you signed in to there.",
            Self::Antigravity => "Uses the Antigravity CLI, and the account you signed in to there.",
        }
    }

    /// What to run in a terminal to sign in to the provider's tool. `None` for one without a tool.
    #[must_use]
    pub const fn sign_in_command(self) -> Option<&'static str> {
        match self {
            Self::Claude => None,
            Self::Codex => Some("codex login"),
            Self::Antigravity => Some("agy login"),
        }
    }

    /// A name that never changes, for the keys of elements.
    #[must_use]
    pub const fn slug(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Antigravity => "antigravity",
        }
    }

    /// The model and effort to use until the person chooses.
    ///
    /// Claude has no default of its own, so Rivet names a model, and uses little effort because a
    /// draft is short. The command-line tools each have a default, and Rivet leaves it to them.
    #[must_use]
    pub fn first_choice(self) -> Choice {
        match self {
            Self::Claude => Choice { model: Some(CLAUDE_MODEL.to_owned()), effort: Some(Effort::Low) },
            Self::Codex | Self::Antigravity => Choice::default(),
        }
    }

    /// Whether [`ask`] works without a model, so that Preferences can offer the provider's default.
    #[must_use]
    pub const fn has_own_default(self) -> bool {
        !matches!(self, Self::Claude)
    }

    /// The page that helps with setup: where to make a key, or how to install the tool.
    #[must_use]
    pub const fn setup_url(self) -> &'static str {
        match self {
            Self::Claude => "https://platform.claude.com/settings/keys",
            Self::Codex => "https://developers.openai.com/codex/cli",
            Self::Antigravity => "https://antigravity.google/docs/getting-started",
        }
    }
}

/// Whether a provider can be used.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Readiness {
    /// Nobody has looked yet.
    #[default]
    Unknown,
    /// Someone is looking.
    Checking,
    /// It has what it needs.
    Ready,
    /// The tool is installed, and it has no safe way to say whether someone is signed in.
    Installed,
    /// The tool isn't installed, or isn't where Rivet looks.
    NotInstalled,
    /// The tool is installed, and nobody is signed in to it.
    SignedOut,
    /// No API key is saved.
    NoKey,
    /// It couldn't be found out. Holds a sentence for people that says why.
    Failed(String),
}

impl Readiness {
    /// Whether the person has to do something in Preferences before a draft can be refined.
    #[must_use]
    pub const fn needs_setup(&self) -> bool {
        matches!(self, Self::NotInstalled | Self::SignedOut | Self::NoKey)
    }
}

/// Asks `provider` for an answer to `prompt` with the model and effort in `choice`, and stops when
/// `cancelled` gets a value or its sender is dropped.
///
/// # Errors
///
/// With a sentence for people, when the provider isn't set up, fails, or takes too long.
pub async fn ask(provider: Provider, choice: Choice, prompt: String, cancelled: oneshot::Receiver<()>) -> Result<String, String> {
    match provider {
        Provider::Claude => until(ANSWER_TIMEOUT, cancelled, ask_claude(choice, prompt)).await,
        Provider::Codex => until(ANSWER_TIMEOUT, cancelled, ask_codex(&choice, prompt)).await,
        // It handles `cancelled` itself, because it has something to clean up afterwards.
        Provider::Antigravity => {
            let tool =
                Tool::find("agy").ok_or("Rivet can't find the Antigravity CLI. Install it, or choose another provider in Preferences.")?;
            ask_antigravity(&tool, &Leftovers::here().ok_or(NOT_NOTED)?, &choice, &prompt, cancelled).await
        }
    }
}

/// Finds out whether `provider` can be used, without sending it anything.
pub async fn check(provider: Provider) -> Readiness {
    match provider {
        Provider::Claude => match read_key().await {
            Ok(Some(_)) => Readiness::Ready,
            Ok(None) => Readiness::NoKey,
            Err(reason) => Readiness::Failed(reason),
        },
        Provider::Codex => check_codex().await,
        Provider::Antigravity => {
            if Tool::find("agy").is_some() {
                Readiness::Installed
            } else {
                Readiness::NotInstalled
            }
        }
    }
}

/// Asks `provider` which models the person may choose from. It sends no draft.
///
/// # Errors
///
/// With a sentence for people, when the provider isn't set up, fails, or takes too long.
pub async fn models(provider: Provider) -> Result<Vec<Model>, String> {
    let list = async {
        match provider {
            Provider::Claude => claude_models().await,
            Provider::Codex => list_with("codex", &["debug", "models"])
                .await
                .and_then(|output| models::read_codex(&output))
                .ok_or_else(|| "Rivet couldn't get the list of models from Codex. Update the Codex CLI, then check again.".to_owned()),
            Provider::Antigravity => {
                list_with("agy", &["models"]).await.and_then(|output| models::read_antigravity(&output)).ok_or_else(|| {
                    "Rivet couldn't get the list of models from Antigravity. Check your connection, then check again.".to_owned()
                })
            }
        }
    };
    // `timeout` gives an outer error when it runs out, and dropping `list` then stops the tool.
    tokio::time::timeout(CHECK_TIMEOUT, list)
        .await
        .unwrap_or_else(|_| Err(format!("{} took too long to list its models. Check your connection, then check again.", provider.label())))
}

/// Runs the tool called `name` with `args`, and gives back what it prints. `None` when the tool isn't
/// there or fails. The caller limits the time.
async fn list_with(name: &str, args: &[&str]) -> Option<String> {
    let tool = Tool::find(name)?;
    let mut child = tool.command(&env::temp_dir()).args(args).stdin(Stdio::null()).stdout(Stdio::piped()).spawn().ok()?;
    let mut output = String::new();
    child.stdout.take()?.take(MAX_LIST).read_to_string(&mut output).await.ok()?;
    child.wait().await.ok()?.success().then_some(output)
}

/// Runs `work`, and gives up after `limit` or when `cancelled` resolves. Giving up drops `work`, and
/// with it any program that it started.
async fn until<T>(limit: Duration, cancelled: oneshot::Receiver<()>, work: impl Future<Output = Result<T, String>>) -> Result<T, String> {
    // `select!` polls all three and takes the first that finishes. The others are dropped.
    tokio::select! {
        done = work => done,
        _ = cancelled => Err("Refining was stopped.".to_owned()),
        () = tokio::time::sleep(limit) => Err("The answer took too long, so your draft wasn't changed. Try again, or choose less effort in Preferences.".to_owned()),
    }
}

// Claude

/// Asks Claude with the saved API key.
async fn ask_claude(choice: Choice, prompt: String) -> Result<String, String> {
    let key = read_key().await?.ok_or("Add your Anthropic API key in Preferences first.")?;
    let message = claude(&key)?.beta().messages().create(claude_request(choice, prompt)).await.map_err(|error| claude_problem(&error))?;
    match message.stop_reason {
        Some(BetaStopReason::Refusal) => Err("Claude declined to refine this draft.".to_owned()),
        Some(BetaStopReason::MaxTokens) => Err("The answer was cut off, so your draft wasn't changed. Try again.".to_owned()),
        _ => Ok(message.text()),
    }
}

/// The request for one answer from Claude. It leaves out what the chosen model doesn't accept.
fn claude_request(choice: Choice, prompt: String) -> MessageCreateParams {
    let model = choice.model.unwrap_or_else(|| CLAUDE_MODEL.to_owned());
    let can_fall_back = CLAUDE_FALLBACKS.iter().any(|start| model.starts_with(start));
    // Each setter takes the request and gives it back, so it's assigned again after each step.
    let mut params = MessageCreateParams::new(model, [BetaMessageParam::user(prompt)], CLAUDE_MAX_TOKENS);
    if let Some(effort) = choice.effort {
        let effort = match effort {
            Effort::Low => BetaEffortLevel::Low,
            Effort::Medium => BetaEffortLevel::Medium,
            Effort::High => BetaEffortLevel::High,
            Effort::XHigh => BetaEffortLevel::XHigh,
            Effort::Max => BetaEffortLevel::Max,
        };
        params = params.output_config(BetaOutputConfig::new().effort(effort));
    }
    if can_fall_back {
        params = params.add_beta(CLAUDE_FALLBACK_BETA).fallbacks(BetaFallbacksParam::Default);
    }
    params
}

/// The models that the saved API key may use, newest first.
async fn claude_models() -> Result<Vec<Model>, String> {
    let key = read_key().await?.ok_or("Add your Anthropic API key in Preferences first.")?;
    // One page is enough: Anthropic has far fewer than 100 active models.
    let wanted = ModelListParams::new().add_lifecycle(ModelListLifecycleItem::Active).limit(100);
    let page = claude(&key)?.models().list(wanted).await.map_err(|error| claude_problem(&error))?;
    Ok(page.iter().map(claude_model).collect())
}

/// Reads one model from Anthropic's list. A model that doesn't say which efforts it has gets none.
fn claude_model(info: &ModelInfo) -> Model {
    let efforts = info.capabilities.as_ref().map(|all| claude_efforts(&all.effort));
    Model { id: info.id.clone(), label: info.display_name.clone(), efforts: efforts.unwrap_or_default() }
}

/// The efforts that a Claude model says it accepts, lowest first.
fn claude_efforts(levels: &EffortCapability) -> Vec<Effort> {
    let accepts = |effort: &Effort| match effort {
        Effort::Low => levels.low.supported,
        Effort::Medium => levels.medium.supported,
        Effort::High => levels.high.supported,
        // Not every model says whether it has this one.
        Effort::XHigh => levels.xhigh.as_ref().is_some_and(|level| level.supported),
        Effort::Max => levels.max.supported,
    };
    Effort::ALL.into_iter().filter(accepts).collect()
}

/// Checks `key` with Anthropic, and keeps it in the system's keychain when it works.
///
/// # Errors
///
/// With a sentence for people, when Anthropic refuses the key or the keychain can't keep it.
pub async fn save_key(key: Secret) -> Result<(), String> {
    if saved::diagnostics_port().is_some() {
        return Err("This session cannot save keys. Open Rivet normally to save a key.".to_owned());
    }
    // Listing models costs nothing and proves the key. The person chooses among them afterwards.
    claude(&key)?.models().list(ModelListParams::new().limit(1)).await.map_err(|error| claude_problem(&error))?;
    blocking(move || saved::keep_anthropic_key(&key).map_err(|_| KEYCHAIN.to_owned())).await
}

/// Removes the API key from the system's keychain.
///
/// # Errors
///
/// With a sentence for people, when the keychain can't be changed.
pub async fn forget_key() -> Result<(), String> {
    if saved::diagnostics_port().is_some() {
        return Ok(());
    }
    blocking(|| saved::forget_anthropic_key().map_err(|_| KEYCHAIN.to_owned())).await
}

/// What to say when the system's keychain can't be used.
const KEYCHAIN: &str = "Rivet couldn't use your system's keychain. Unlock it and try again.";

/// The saved API key, or `None` when there isn't one.
async fn read_key() -> Result<Option<Secret>, String> {
    if saved::diagnostics_port().is_some() {
        return Ok(None);
    }
    blocking(|| saved::anthropic_key().map_err(|_| KEYCHAIN.to_owned())).await
}

/// Runs `work` on a thread that may wait, since the keychain can ask the person to unlock it.
async fn blocking<T: Send + 'static>(work: impl FnOnce() -> Result<T, String> + Send + 'static) -> Result<T, String> {
    // The outer error means that `work` panicked or the app is closing.
    tokio::task::spawn_blocking(work).await.unwrap_or_else(|_| Err(KEYCHAIN.to_owned()))
}

/// A client that sends `key`, and nothing from the environment.
fn claude(key: &Secret) -> Result<Client, String> {
    Client::new(key.expose()).map_err(|_| "This doesn't look like an Anthropic API key. Copy it again from the Claude Console.".to_owned())
}

/// What to say when Anthropic doesn't accept the API key, such as a revoked one.
pub(crate) const KEY_REFUSED: &str = "Anthropic didn't accept the API key. Add a working key in Preferences.";

/// Says what to do about a failed call. It never repeats Anthropic's own message.
fn claude_problem(error: &CallError) -> String {
    match error {
        CallError::Api(error) => match error.kind() {
            ApiErrorKind::Authentication => KEY_REFUSED,
            ApiErrorKind::PermissionDenied | ApiErrorKind::NotFound => {
                "This API key may not use that model. Choose another in Preferences, or check the key in the Claude Console."
            }
            ApiErrorKind::RateLimit => "You reached a limit of your Anthropic account. Wait a little and try again.",
            ApiErrorKind::Overloaded | ApiErrorKind::InternalServerError | ApiErrorKind::ServiceUnavailable => {
                "Claude is busy at the moment. Try again soon."
            }
            _ => "Anthropic refused the request. Check your credit and limits in the Claude Console.",
        },
        CallError::Connection(_) | CallError::Timeout(_) => "Rivet couldn't reach Anthropic. Check your connection and try again.",
        _ => "Claude's answer couldn't be used. Try again.",
    }
    .to_owned()
}

// Command-line tools

/// A command-line tool on this computer.
struct Tool {
    /// The program's full path.
    program: PathBuf,
    /// Where the tool looks for other programs. An app that starts from the desktop gets a short
    /// `PATH`, so this adds the usual folders to it.
    path: OsString,
}

impl Tool {
    /// Finds the tool called `name`. It may look at a few dozen files, which takes no time that
    /// matters on a background thread.
    fn find(name: &str) -> Option<Self> {
        let folders = folders(env::var_os("PATH"), home().as_deref());
        let program = find_in(&folders, name)?;
        Some(Self { program, path: env::join_paths(&folders).ok()? })
    }

    /// Prepares the tool to run in `folder`. It stops when the returned command's child is dropped.
    ///
    /// What it writes to its error stream is thrown away: it can hold the draft.
    fn command(&self, folder: &Path) -> Command {
        let mut command = Command::new(&self.program);
        command.current_dir(folder).env("PATH", &self.path).stderr(Stdio::null()).kill_on_drop(true);
        // Without this, Windows shows a terminal window for as long as the tool runs.
        #[cfg(windows)]
        command.creation_flags(0x0800_0000);
        command
    }
}

/// The reader's home folder.
fn home() -> Option<PathBuf> {
    env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).filter(|home| !home.is_empty()).map(PathBuf::from)
}

/// Where to look for a tool: the folders of `path`, then where installers usually put tools.
fn folders(path: Option<OsString>, home: Option<&Path>) -> Vec<PathBuf> {
    let mut folders: Vec<PathBuf> = path.iter().flat_map(env::split_paths).collect();
    if let Some(home) = home {
        let usual: &[&str] = if cfg!(windows) {
            &["AppData/Local/agy/bin", "AppData/Roaming/npm", ".local/bin"]
        } else {
            &[".local/bin", ".npm-global/bin", ".bun/bin", ".volta/bin"]
        };
        folders.extend(usual.iter().map(|folder| home.join(folder)));
    }
    if !cfg!(windows) {
        folders.extend(["/opt/homebrew/bin", "/usr/local/bin"].map(PathBuf::from));
    }
    // A relative folder would mean a different program in each place that Rivet starts from.
    folders.retain(|folder| folder.is_absolute());
    folders
}

/// The first program called `name` in `folders`.
fn find_in(folders: &[PathBuf], name: &str) -> Option<PathBuf> {
    let names: Vec<String> = if cfg!(windows) { vec![format!("{name}.exe"), format!("{name}.cmd")] } else { vec![name.to_owned()] };
    folders.iter().flat_map(|folder| names.iter().map(|name| folder.join(name))).find(|file| is_program(file))
}

/// Whether `file` exists and may be run.
#[cfg(unix)]
fn is_program(file: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    // Any of the three "execute" bits counts: the system has the last word when the file is run.
    file.metadata().is_ok_and(|about| about.is_file() && about.permissions().mode() & 0o111 != 0)
}

/// Whether `file` exists. Windows decides by its extension whether it may be run.
#[cfg(not(unix))]
fn is_program(file: &Path) -> bool {
    file.is_file()
}

/// An empty folder for a tool to run in, so that it finds no project to read. Dropping it deletes it.
fn empty_folder() -> Result<tempfile::TempDir, String> {
    tempfile::Builder::new()
        .prefix("rivet-refine-")
        .tempdir()
        .map_err(|_| "Rivet couldn't make a temporary folder. Check that your disk isn't full.".to_owned())
}

/// Writes `input` to a program and closes its input, which tells it that there is no more.
async fn feed(child: &mut Child, input: &str) -> io::Result<()> {
    // `take` moves the pipe out of `child`, so that it closes at the end of this function.
    let Some(mut stdin) = child.stdin.take() else { return Ok(()) };
    stdin.write_all(input.as_bytes()).await?;
    stdin.shutdown().await
}

// Codex

/// What to say when Codex doesn't give an answer.
const CODEX_FAILED: &str = "Codex couldn't refine the draft. Choose another model in Preferences, or run codex in a terminal to check your sign-in and your limits.";

/// The arguments for one answer from Codex: no tools, no settings or plugins, and nothing kept.
const CODEX_ARGS: &[&str] = &[
    "exec",
    "--ephemeral",
    "--ignore-user-config",
    "--ignore-rules",
    "--skip-git-repo-check",
    "--sandbox",
    "read-only",
    "--color",
    "never",
    "--disable",
    "hooks",
    "--disable",
    "plugins",
    "--disable",
    "apps",
    "--disable",
    "shell_tool",
];

/// Every argument for one answer from Codex with `choice`.
fn codex_args(choice: &Choice) -> Vec<String> {
    let mut args: Vec<String> = CODEX_ARGS.iter().map(|&arg| arg.to_owned()).collect();
    // With `=`, a name that starts with a dash can't be mistaken for another option.
    args.extend(choice.model.iter().map(|model| format!("--model={model}")));
    // Codex has no option of its own for the effort, so this sets the one setting.
    args.extend(choice.effort.iter().map(|effort| format!("--config=model_reasoning_effort={}", effort.slug())));
    // Reads the prompt from standard input.
    args.push("-".to_owned());
    args
}

/// Asks Codex through its documented non-interactive mode, which prints only the answer.
async fn ask_codex(choice: &Choice, prompt: String) -> Result<String, String> {
    let tool = Tool::find("codex").ok_or("Rivet can't find the Codex CLI. Install it, or choose another provider in Preferences.")?;
    let folder = empty_folder()?;
    let failed = |_| CODEX_FAILED.to_owned();
    let mut child =
        tool.command(folder.path()).args(codex_args(choice)).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().map_err(failed)?;
    let output = child.stdout.take().ok_or(CODEX_FAILED)?;
    let mut answer = String::new();
    // Writing and reading at once can't get stuck on a full pipe, as one after the other could.
    let mut output = output.take(MAX_OUTPUT);
    let (fed, read) = tokio::join!(feed(&mut child, &prompt), output.read_to_string(&mut answer));
    fed.and(read.map(drop)).map_err(failed)?;
    if child.wait().await.map_err(failed)?.success() { Ok(answer) } else { Err(CODEX_FAILED.to_owned()) }
}

/// Asks Codex itself whether someone is signed in.
async fn check_codex() -> Readiness {
    let Some(tool) = Tool::find("codex") else { return Readiness::NotInstalled };
    let status = tool.command(&env::temp_dir()).args(["login", "status"]).stdin(Stdio::null()).stdout(Stdio::null()).status();
    match tokio::time::timeout(CHECK_TIMEOUT, status).await {
        Ok(Ok(status)) if status.success() => Readiness::Ready,
        Ok(Ok(_)) => Readiness::SignedOut,
        Ok(Err(_)) | Err(_) => Readiness::Failed("Codex didn't answer. Run codex login status in a terminal to see why.".to_owned()),
    }
}

// Antigravity

/// What to say when Antigravity doesn't give an answer.
const ANTIGRAVITY_FAILED: &str = "Antigravity couldn't refine the draft. Choose another model in Preferences, or run agy in a terminal to check your sign-in and your limits.";

/// The arguments for one answer from Antigravity. It reads the prompt as an event on standard input.
const ANTIGRAVITY_ARGS: &[&str] =
    &["--input-format", "stream-json", "--output-format", "stream-json", "--sandbox", "--disable-slash-commands", "--print="];

/// Every argument for one answer from Antigravity with `choice`.
fn antigravity_args(choice: &Choice) -> Vec<String> {
    // With `=`, a name that starts with a dash can't be mistaken for another option.
    let model = choice.model.iter().map(|model| format!("--model={}", models::antigravity_id(model, choice.effort)));
    ANTIGRAVITY_ARGS.iter().map(|&arg| arg.to_owned()).chain(model).collect()
}

/// One line that Antigravity writes. Fields that Rivet doesn't use are left out, and ignored.
#[derive(Debug, Deserialize)]
struct AntigravityEvent {
    /// The conversation, on the first line.
    #[serde(default)]
    conversation_id: Option<Uuid>,
    /// Something that it did.
    #[serde(default)]
    step_update: Option<AntigravityStep>,
    /// How it ended, on the last line.
    #[serde(default)]
    result: Option<AntigravityResult>,
}

/// Something that Antigravity did.
#[derive(Debug, Deserialize)]
struct AntigravityStep {
    /// What kind of thing: `user_input` and `agent_response` are words, and the others are tools.
    step_type: String,
}

/// How Antigravity's turn ended.
#[derive(Debug, Deserialize)]
struct AntigravityResult {
    /// `SUCCESS` when there is an answer.
    status: String,
    /// The whole answer.
    #[serde(default)]
    response: String,
}

/// What to say when the conversation can't be noted. The draft hasn't been sent then.
const NOT_NOTED: &str = "Rivet couldn't write to its settings folder, so your draft wasn't sent. Check that your disk isn't full.";

/// Notes of the conversations that Rivet started and still has to delete.
///
/// Antigravity keeps every conversation on disk and has no option to turn that off, so a draft would
/// stay there. Rivet can quit or crash before it deletes one, and the note tells the next start.
struct Leftovers {
    /// Holds an empty file for each conversation, with its ID as the name. Separate files need no lock
    /// when several requests run at once.
    folder: PathBuf,
}

impl Leftovers {
    /// The notes beside the app's other saved files. `None` when the system doesn't say where home is.
    fn here() -> Option<Self> {
        saved::folder().map(|folder| Self { folder: folder.join("antigravity-leftovers") })
    }

    /// Notes that `conversation` has to be deleted.
    fn note(&self, conversation: Uuid) -> io::Result<()> {
        fs::create_dir_all(&self.folder)?;
        fs::write(self.folder.join(conversation.to_string()), [])
    }

    /// Removes the note about `conversation`.
    fn forget(&self, conversation: Uuid) {
        if let Err(error) = fs::remove_file(self.folder.join(conversation.to_string())) {
            tracing::warn!(%error, "couldn't remove the note about a deleted conversation");
        }
    }

    /// Every noted conversation, and when it was noted. Empty when there is no folder yet.
    fn all(&self) -> Vec<(Uuid, SystemTime)> {
        let Ok(files) = fs::read_dir(&self.folder) else { return Vec::new() };
        // `?` in this closure skips a file that can't be read or whose name isn't an ID.
        let noted = |file: io::Result<fs::DirEntry>| {
            let file = file.ok()?;
            Some((file.file_name().to_str()?.parse().ok()?, file.metadata().ok()?.modified().ok()?))
        };
        files.filter_map(noted).collect()
    }
}

/// Deletes the Antigravity conversations that an earlier run of Rivet couldn't. Call it once at the
/// start, in the background: it can wait for two minutes.
pub async fn clean_up() {
    let Some(leftovers) = Leftovers::here() else { return };
    clean_up_after(&leftovers, ANSWER_TIMEOUT + CHECK_TIMEOUT, || Tool::find("agy")).await;
}

/// Deletes each noted conversation once its note is `age` old. Until then the conversation can still be
/// in use, by another window or by a tool that outlived the last run.
async fn clean_up_after(leftovers: &Leftovers, age: Duration, find: impl Fn() -> Option<Tool>) {
    for (conversation, noted) in leftovers.all() {
        // `elapsed` fails when the clock was set back, and then the note counts as new.
        tokio::time::sleep(age.saturating_sub(noted.elapsed().unwrap_or_default())).await;
        let Some(tool) = find() else { return };
        delete_conversation(&tool, leftovers, conversation).await;
    }
}

/// Deletes `conversation` with Antigravity's own command, and then the note about it. The note stays
/// when that fails, so that the next start tries again.
async fn delete_conversation(tool: &Tool, leftovers: &Leftovers, conversation: Uuid) {
    let output = tool
        .command(&env::temp_dir())
        // The ID was read as a UUID, so it can't be mistaken for an option.
        .args(["conversations", "clean", "--yes", &conversation.to_string()])
        .stdin(Stdio::null())
        // This command gets no draft, so what it says is safe to read. It isn't logged all the same.
        .stderr(Stdio::piped())
        .output();
    let gone = match tokio::time::timeout(CHECK_TIMEOUT, output).await {
        // Somebody may have deleted it already, for example in Antigravity.
        Ok(Ok(output)) => output.status.success() || String::from_utf8_lossy(&output.stderr).contains("not found"),
        Ok(Err(_)) | Err(_) => false,
    };
    if gone {
        leftovers.forget(conversation);
    } else {
        tracing::warn!("couldn't delete a conversation that Antigravity kept; the next start tries again");
    }
}

/// Asks Antigravity through its documented headless mode, then deletes the conversation.
///
/// The conversation is deleted also after a failure, a timeout or `cancelled`. When Rivet quits first,
/// [`clean_up`] deletes it at the next start.
async fn ask_antigravity(
    tool: &Tool,
    leftovers: &Leftovers,
    choice: &Choice,
    prompt: &str,
    cancelled: oneshot::Receiver<()>,
) -> Result<String, String> {
    let folder = empty_folder()?;
    let mut child = tool
        .command(folder.path())
        .args(antigravity_args(choice))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|_| ANTIGRAVITY_FAILED.to_owned())?;
    let mut conversation = None;
    let answer = until(ANSWER_TIMEOUT, cancelled, talk_to_antigravity(&mut child, leftovers, prompt, &mut conversation)).await;
    // It has finished already after an answer, and then there is nothing to stop.
    let _ = child.kill().await;
    if let Some(conversation) = conversation {
        delete_conversation(tool, leftovers, conversation).await;
    }
    answer
}

/// Waits for the conversation's ID, notes it, and only then sends `prompt` and reads events until the
/// answer. So there is no moment when a draft is kept and Rivet doesn't know where.
///
/// Puts the ID in `conversation` as soon as it's known, so that the caller has it even when this is
/// dropped halfway.
async fn talk_to_antigravity(
    child: &mut Child,
    leftovers: &Leftovers,
    prompt: &str,
    conversation: &mut Option<Uuid>,
) -> Result<String, String> {
    let failed = || ANTIGRAVITY_FAILED.to_owned();
    let output = child.stdout.take().ok_or_else(failed)?;
    let mut lines = BufReader::new(output.take(MAX_OUTPUT)).lines();
    while let Some(line) = lines.next_line().await.map_err(|_| failed())? {
        let known = conversation.is_some();
        if let Some(answer) = read_antigravity(&line, conversation) {
            return answer;
        }
        if !known && let Some(id) = *conversation {
            leftovers.note(id).map_err(|_| NOT_NOTED.to_owned())?;
            let mut input = serde_json::json!({ "event": "user", "message": { "role": "user", "content": prompt } }).to_string();
            input.push('\n');
            feed(child, &input).await.map_err(|_| failed())?;
        }
    }
    Err(failed())
}

/// Reads one line from Antigravity, and puts the conversation's ID in `conversation` the first time.
/// `None` means that the answer is still to come.
fn read_antigravity(line: &str, conversation: &mut Option<Uuid>) -> Option<Result<String, String>> {
    // A newer version can add other lines, so one that can't be read isn't an error.
    let event: AntigravityEvent = serde_json::from_str(line).ok()?;
    *conversation = conversation.or(event.conversation_id);
    if let Some(step) = event.step_update
        && !matches!(step.step_type.as_str(), "user_input" | "agent_response")
    {
        return Some(Err("Antigravity tried to use a tool, so Rivet stopped it. Your draft wasn't changed.".to_owned()));
    }
    let result = event.result?;
    Some(if result.status == "SUCCESS" { Ok(result.response) } else { Err(ANTIGRAVITY_FAILED.to_owned()) })
}

#[cfg(test)]
mod tests {
    //! Unit tests for finding tools and reading what they write. None of them calls a provider.

    use super::*;

    /// Checks the lines of a normal answer: the conversation is noted, and the last line answers.
    #[test]
    fn antigravity_answers_on_its_last_line() {
        let id = "9f53a9f6-14bf-45c4-81a6-f6a7194a4927";
        let mut conversation = None;
        let quiet = [
            format!(r#"{{"event":"init","conversation_id":"{id}","init":{{"tools":["run_command"]}}}}"#),
            r#"{"event":"step_update","step_update":{"step_index":0,"state":"DONE","step_type":"user_input"}}"#.to_owned(),
            r#"{"event":"step_update","step_update":{"state":"ACTIVE","step_type":"agent_response","text_delta":"Hi"}}"#.to_owned(),
            r#"{"event":"something_new","detail":7}"#.to_owned(),
            "not json".to_owned(),
        ];
        for line in quiet {
            assert_eq!(read_antigravity(&line, &mut conversation), None, "{line}");
        }
        assert_eq!(conversation.map(|id| id.to_string()).as_deref(), Some(id));
        let last = r#"{"event":"result","result":{"status":"SUCCESS","response":"Hi there.\n"}}"#;
        assert_eq!(read_antigravity(last, &mut conversation), Some(Ok("Hi there.\n".to_owned())));
    }

    /// Checks that a tool call and a failure both end without an answer, and repeat nothing.
    #[test]
    fn antigravity_may_not_use_tools_and_its_errors_stay_private() {
        let tool = r#"{"event":"step_update","step_update":{"state":"ACTIVE","step_type":"run_command"}}"#;
        assert!(matches!(read_antigravity(tool, &mut None), Some(Err(reason)) if reason.contains("tool")));
        let failed = r#"{"event":"result","result":{"status":"ERROR","response":"","error":"my secret draft"}}"#;
        assert!(matches!(read_antigravity(failed, &mut None), Some(Err(reason)) if !reason.contains("secret")));
    }

    /// Checks that tools are found in the order of the folders, and only when they may be run.
    #[cfg(unix)]
    #[test]
    fn a_tool_is_the_first_file_that_may_be_run() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().unwrap();
        let (first, second) = (dir.path().join("first"), dir.path().join("second"));
        for (folder, mode) in [(&first, 0o644), (&second, 0o755)] {
            std::fs::create_dir(folder).unwrap();
            std::fs::write(folder.join("codex"), "").unwrap();
            std::fs::set_permissions(folder.join("codex"), std::fs::Permissions::from_mode(mode)).unwrap();
        }
        assert_eq!(find_in(&[first.clone(), second.clone()], "codex"), Some(second.join("codex")));
        assert_eq!(find_in(&[first], "codex"), None);
    }

    /// Checks that the usual folders follow `PATH`, and that relative ones are left out.
    #[cfg(unix)]
    #[test]
    fn tools_are_looked_for_in_absolute_folders_only() {
        let found = folders(Some("/usr/bin:bin:.".into()), Some(Path::new("/home/maya")));
        assert_eq!(found[..2], [PathBuf::from("/usr/bin"), PathBuf::from("/home/maya/.local/bin")]);
        assert!(found.iter().all(|folder| folder.is_absolute()));
    }

    /// The conversation that `tests/fake-agy.sh` starts and can delete.
    #[cfg(unix)]
    const KNOWN: Uuid = Uuid::from_u128(0x9f53_a9f6_14bf_45c4_81a6_f6a7_194a_4927);

    /// The stand-in for Antigravity, which writes to a `log` in `dir`, and the notes in `dir`.
    #[cfg(unix)]
    fn fake_agy(dir: &Path) -> (Tool, Leftovers) {
        let path = env::join_paths([dir, Path::new("/usr/bin"), Path::new("/bin")]).unwrap();
        let program = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fake-agy.sh");
        (Tool { program, path }, Leftovers { folder: dir.join("leftovers") })
    }

    /// Checks that the conversation is noted before the draft is sent, and deleted after the answer.
    #[cfg(unix)]
    #[tokio::test]
    async fn antigravity_keeps_no_conversation_after_an_answer() {
        let dir = tempfile::tempdir().unwrap();
        let (tool, leftovers) = fake_agy(dir.path());
        // `_cancel` lives until the end of the test. A plain `_` would drop it here, and stop the work.
        let (_cancel, cancelled) = oneshot::channel();
        assert_eq!(ask_antigravity(&tool, &leftovers, &Choice::default(), "hello", cancelled).await.as_deref(), Ok("Better."));
        assert!(leftovers.all().is_empty());
        let log = fs::read_to_string(dir.path().join("log")).unwrap();
        assert_eq!(log, format!("noted first\nconversations clean --yes {KNOWN}\n"));
    }

    /// Checks that a conversation is deleted by the next start when Rivet quits during a request.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_next_start_deletes_what_quitting_left() {
        let dir = tempfile::tempdir().unwrap();
        let (tool, leftovers) = fake_agy(dir.path());
        let (_cancel, cancelled) = oneshot::channel();
        let sent = async {
            while !dir.path().join("log").exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        // A value made inside `select!` would be gone before the request ends.
        let choice = Choice::default();
        // `select!` drops the request once the draft is on its way, as quitting does.
        tokio::select! {
            answer = ask_antigravity(&tool, &leftovers, &choice, "hang", cancelled) => panic!("{answer:?} came too early"),
            () = sent => {}
        }
        assert_eq!(leftovers.all().iter().map(|(id, _)| *id).collect::<Vec<_>>(), [KNOWN]);

        clean_up_after(&leftovers, Duration::ZERO, || Some(fake_agy(dir.path()).0)).await;
        assert!(leftovers.all().is_empty());
        assert!(fs::read_to_string(dir.path().join("log")).unwrap().ends_with(&format!("clean --yes {KNOWN}\n")));
    }

    /// Checks that a note goes when its conversation is gone already, and stays when deleting fails or
    /// the tool isn't there.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_note_stays_until_its_conversation_is_gone() {
        let dir = tempfile::tempdir().unwrap();
        let (_, leftovers) = fake_agy(dir.path());
        let (gone, stuck) = (Uuid::from_u128(7), Uuid::from_u128(u128::MAX));
        leftovers.note(gone).unwrap();
        leftovers.note(stuck).unwrap();
        fs::write(leftovers.folder.join("not-an-id"), "").unwrap();

        clean_up_after(&leftovers, Duration::ZERO, || None).await;
        assert_eq!(leftovers.all().len(), 2);
        clean_up_after(&leftovers, Duration::ZERO, || Some(fake_agy(dir.path()).0)).await;
        assert_eq!(leftovers.all().iter().map(|(id, _)| *id).collect::<Vec<_>>(), [stuck]);
    }

    /// Checks that each tool gets the chosen model and effort, and neither when nothing is chosen.
    #[test]
    fn the_tools_get_the_chosen_model_and_effort() {
        let chosen = Choice { model: Some("neon".into()), effort: Some(Effort::High) };
        let codex = codex_args(&chosen);
        assert_eq!(codex[codex.len() - 3..], ["--model=neon", "--config=model_reasoning_effort=high", "-"]);
        assert_eq!(antigravity_args(&chosen).last().map(String::as_str), Some("--model=neon-high"));

        let default = Choice::default();
        assert_eq!(codex_args(&default).len(), CODEX_ARGS.len() + 1);
        assert_eq!(antigravity_args(&default), ANTIGRAVITY_ARGS);
    }

    /// Checks that Claude gets the chosen model and effort, and only what that model accepts.
    #[test]
    fn claude_gets_only_what_the_model_accepts() {
        let body = |choice| serde_json::to_value(claude_request(choice, "Hi".into())).unwrap();
        let first = body(Provider::Claude.first_choice());
        assert_eq!((&first["model"], &first["output_config"]["effort"]), (&CLAUDE_MODEL.into(), &"low".into()));
        assert_eq!(first["fallbacks"], "default");

        let small = body(Choice { model: Some("claude-haiku-4-5".into()), effort: None });
        assert_eq!(small["model"], "claude-haiku-4-5");
        assert!(small.get("output_config").is_none() && small.get("fallbacks").is_none(), "{small}");
    }

    /// Checks that the efforts of a Claude model come from what Anthropic says about it.
    #[test]
    fn claude_efforts_are_the_supported_ones() {
        let info = |effort: serde_json::Value| -> ModelInfo {
            serde_json::from_value(serde_json::json!({
                "type": "model", "id": "claude-x", "display_name": "Claude X", "created_at": "2026-01-01T00:00:00Z",
                "capabilities": { "effort": effort },
            }))
            .unwrap()
        };
        let (yes, no) = (serde_json::json!({ "supported": true }), serde_json::json!({ "supported": false }));
        let some = info(serde_json::json!({ "supported": true, "low": yes, "medium": yes, "high": yes, "xhigh": null, "max": no }));
        assert_eq!(claude_model(&some).efforts, [Effort::Low, Effort::Medium, Effort::High]);
        assert_eq!(claude_model(&some).label, "Claude X");
        let none = info(serde_json::json!({ "supported": false, "low": no, "medium": no, "high": no, "xhigh": no, "max": no }));
        assert!(claude_model(&none).efforts.is_empty());
    }

    /// Checks that a dropped sender stops the work, which is how the app cancels.
    #[tokio::test]
    async fn dropping_the_sender_stops_the_work() {
        let (cancel, cancelled) = oneshot::channel();
        drop(cancel);
        let never = std::future::pending::<Result<(), String>>();
        assert!(until(Duration::from_secs(60), cancelled, never).await.is_err());
    }
}
