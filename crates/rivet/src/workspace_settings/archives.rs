//! Archive forms and live job history. Progress requests never replace a draft.

use jiff::civil::Date;
use rivet_core::account::Secret;
use rivet_core::compliance::{self, StartExport, WorkspaceExport};
use rivet_core::imports::{self, ImportStatus, WorkspaceImport};
use rivet_core::{ApiError, ErrorCode, ExportId, ImportId};
use rune::{FileDialogOptions, TextEdit, Tx};
use uuid::Uuid;

use super::{Editor, Section, Settings};
use crate::actions::ReadTarget;
use crate::actions::data::{self, DataRequest, TransferOutcome};
use crate::app::{App, Connection};

/// The history survives opening and closing individual job forms.
#[derive(Default)]
pub(crate) struct Archives {
    /// Newest uploads first.
    pub imports: Vec<WorkspaceImport>,
    /// Older imports start after this ID.
    pub next_import: Option<ImportId>,
    /// Exports visible to this role.
    pub exports: Vec<WorkspaceExport>,
    /// Older exports start after this ID.
    pub next_export: Option<ExportId>,
    /// Optional replacement for the detected Slack team.
    pub team: TextEdit,
    /// Request file bytes from Slack.
    pub remote: bool,
    /// Keep unverified matches separate.
    pub skip: bool,
    /// Clipboard credential for this editor only.
    pub token: Option<Secret>,
    /// Inclusive lower date bound in UTC.
    pub from: TextEdit,
    /// Inclusive upper date bound in UTC.
    pub to: TextEdit,
    /// Selected channels and flags. Dates are parsed on submission.
    pub export: StartExport,
    /// Explicit selection must never silently fall back to exporting everything.
    pub selected_only: bool,
    /// Channel name filter.
    pub search: TextEdit,
    /// Earliest next progress check in Unix seconds.
    poll_at: i64,
    /// Only one round of polling can be in flight at once.
    pending: usize,
    /// Distinguishes page visits, including visits to the same section.
    generation: Uuid,
}

impl Archives {
    /// Starts a visit with a unique generation so late progress replies from another visit are discarded.
    pub(super) fn new() -> Self {
        Self { generation: Uuid::new_v4(), ..Self::default() }
    }

    /// Forget credentials and form fields without disturbing progress or pagination.
    pub(super) fn reset_form(&mut self) {
        self.team = TextEdit::default();
        self.remote = false;
        self.skip = false;
        self.token = None;
        self.from = TextEdit::default();
        self.to = TextEdit::default();
        self.export = StartExport::default();
        self.selected_only = false;
        self.search = TextEdit::default();
    }
}

impl Settings {
    /// These sections require a live server for their mutations and contain sensitive history.
    pub(crate) fn is_data_section(&self) -> bool {
        matches!(self.section, Section::Imports | Section::Exports | Section::Data)
    }

    /// A role refusal can arrive before the gateway announces a demotion.
    pub(super) fn fail_data_request(&mut self, error: ApiError) {
        if self.is_data_section() && matches!(error.code, ErrorCode::Forbidden | ErrorCode::Unauthenticated) {
            self.refused = true;
            self.question = None;
            self.editor = None;
            self.items = None;
            self.data = super::Data::new(self.general.original.settings.message_retention);
            self.holds.clear();
            self.archives = Archives::new();
            self.request = Uuid::new_v4();
            self.busy = false;
        }
        self.error = Some(error.message);
    }
}

/// An empty date leaves that end of the archive open.
fn date(field: &TextEdit) -> Result<Option<Date>, &'static str> {
    let input = field.text.trim();
    if input.is_empty() {
        return Ok(None);
    }
    input.parse::<Date>().ok().filter(|d| d.to_string() == input).map(Some).ok_or("Enter a date as YYYY-MM-DD or leave the field blank.")
}

/// Updates the visible import row in place and clears temporary form fields.
fn apply_import_change(app: &mut App, job: WorkspaceImport) {
    let Some(p) = &mut app.workspace_settings else { return };
    if let Some(old) = p.archives.imports.iter_mut().find(|i| i.id == job.id) {
        *old = job;
    }
    p.archives.reset_form();
}

impl App {
    /// Adds imports without discarding older pages.
    pub(crate) fn load_imports(&mut self) {
        let Some(p) = &mut self.workspace_settings else { return };
        let after = p.archives.next_import;
        if after.is_none() {
            p.archives.generation = Uuid::new_v4();
        }
        self.data_call(imports::ListImports { after, limit: None }, |app, out| {
            let Some(p) = &mut app.workspace_settings else { return };
            p.archives.imports.extend(out.imports);
            p.archives.next_import = out.next;
        });
    }

    /// Adds the next page of exports visible to this member.
    pub(crate) fn load_exports(&mut self) {
        let Some(p) = &mut self.workspace_settings else { return };
        let after = p.archives.next_export;
        if after.is_none() {
            p.archives.generation = Uuid::new_v4();
        }
        self.data_call(compliance::ListExports { after, limit: None }, |app, out| {
            let Some(p) = &mut app.workspace_settings else { return };
            p.archives.exports.extend(out.exports);
            p.archives.next_export = out.next;
        });
    }

    /// Jobs send no progress events. Poll only active jobs on the visible page every two seconds.
    pub(crate) fn poll_archives(&mut self) {
        if self.home.as_ref().is_none_or(|h| h.connection != Connection::Online) {
            return;
        }
        let Some(p) = &mut self.workspace_settings else { return };
        if !matches!(p.section, Section::Imports | Section::Exports) {
            return;
        }
        let a = &mut p.archives;
        if p.refused || a.pending != 0 || self.now.as_second() < a.poll_at {
            return;
        }
        let imports: Vec<_> = a.imports.iter().filter(|i| i.status.is_active()).map(|i| i.id).collect();
        let exports: Vec<_> = a.exports.iter().filter(|e| e.status.is_active()).map(|e| e.id).collect();
        a.pending = imports.len() + exports.len();
        a.poll_at = self.now.as_second() + 2;
        for import in imports {
            self.progress_call(imports::GetImport { import }, |a, job| {
                if let Some(old) = a.imports.iter_mut().find(|i| i.id == job.id && i.updated_at <= job.updated_at && i.status.is_active()) {
                    *old = job;
                }
            });
        }
        for export in exports {
            self.progress_call(compliance::GetExport { export }, |a, job| {
                if let Some(old) = a.exports.iter_mut().find(|e| e.id == job.id && e.updated_at <= job.updated_at && e.status.is_active()) {
                    *old = job;
                }
            });
        }
    }

    /// Progress is independent of the foreground request. Discard stale replies after navigation.
    fn progress_call<M: DataRequest>(&mut self, method: M, apply: fn(&mut Archives, M::Output)) {
        let Some(p) = self.workspace_settings.as_ref().filter(|p| !p.refused) else { return };
        let generation = p.archives.generation;
        data::dispatch_request(self, method, ReadTarget::Action, move |app, result| {
            let Some(p) = app.workspace_settings.as_mut().filter(|p| p.archives.generation == generation) else { return };
            p.archives.pending = p.archives.pending.saturating_sub(1);
            match result {
                Ok(job) => apply(&mut p.archives, job),
                Err(error) => p.fail_data_request(error),
            }
        });
    }

    /// The native picker supplies a local path. The server receives only its final component.
    pub(crate) fn choose_import(&mut self, tx: &mut Tx) {
        let Some(id) = self.begin_settings() else { return };
        let options = FileDialogOptions {
            title: "Choose a Slack export".into(),
            filters: vec![("ZIP archives".into(), vec!["zip".into()])],
            ..Default::default()
        };
        tx.open_file(options, move |app: &mut App, result, _| {
            let Some(p) = app.current_settings(id) else { return };
            match result {
                Ok(Some(path)) => data::upload_zip(app, path, move |app, outcome| match outcome {
                    TransferOutcome::Done(job) => {
                        if let Some(p) = app.current_settings(id) {
                            p.busy = false;
                            let import = job.id;
                            p.archives.imports.insert(0, job);
                            app.check_import(import);
                        } else {
                            app.toast("ZIP uploaded. Open Slack imports to review it.");
                        }
                    }
                    TransferOutcome::Failed(error) => {
                        if let Some(p) = app.current_settings(id) {
                            p.busy = false;
                            p.fail_data_request(error);
                        } else {
                            app.toast_error("ZIP upload failed. Open Slack imports and try again.");
                        }
                    }
                    TransferOutcome::Cancelled => {
                        if let Some(p) = app.current_settings(id) {
                            p.busy = false;
                        }
                    }
                    TransferOutcome::Stale => {}
                }),
                Ok(None) => p.busy = false,
                Err(_) => {
                    p.busy = false;
                    p.error = Some("Cannot open the file picker. Try again.".into());
                }
            }
        });
    }

    /// The ZIP remains available for another check if the server cannot read it yet.
    pub(crate) fn check_import(&mut self, import: ImportId) {
        self.data_call(imports::CheckImport { import }, move |app, job| {
            let Some(p) = &mut app.workspace_settings else { return };
            if let Some(old) = p.archives.imports.iter_mut().find(|i| i.id == import) {
                *old = job;
            }
            p.origin = format!("import-review-{import}");
            p.editor = Some(Editor::Import(import));
        });
    }

    /// Avoid storing credentials in edit history or in an action.
    pub(crate) fn paste_slack_token(&mut self, tx: &mut Tx) {
        let Some(id) = self.begin_settings() else { return };
        tx.read_clipboard(move |app: &mut App, content, _| {
            let Some(p) = app.current_settings(id) else { return };
            p.busy = false;
            let token = content.text().trim();
            if token.is_empty() {
                p.error = Some("Copy the Slack token first.".into());
            } else {
                p.archives.token = Some(Secret::new(token));
            }
        });
    }

    /// Stops an active import through the shared action path and keeps the row in view.
    pub(crate) fn stop_import(&mut self, import: ImportId) {
        self.data_call(imports::StopImport { import }, apply_import_change);
    }

    /// Starts a checked import through the shared action path with an optional UI Slack token.
    fn start_import(&mut self, input: data::StartImport, slack_token: Option<Secret>) {
        let Some(id) = self.begin_settings() else { return };
        data::dispatch_start_import(self, input, slack_token, ReadTarget::Window, move |app, answer| {
            app.finish_data_call(id, answer, apply_import_change);
        });
    }

    /// Resumes an inactive import through the shared action path with an optional UI Slack token.
    fn continue_import(&mut self, input: data::ContinueImport, slack_token: Option<Secret>) {
        let Some(id) = self.begin_settings() else { return };
        data::dispatch_continue_import(self, input, slack_token, ReadTarget::Window, move |app, answer| {
            app.finish_data_call(id, answer, apply_import_change);
        });
    }

    /// Both paths ask before changing membership or adding history.
    pub(crate) fn ask_import(&mut self) {
        let Some(p) = &mut self.workspace_settings else { return };
        let Some(Editor::Import(import)) = p.editor else { return };
        let a = &p.archives;
        let Some(job) = a.imports.iter().find(|i| i.id == import) else { return };
        let name = job.archive_name.clone();
        let slack_token = a.token.clone();
        if matches!(job.status, ImportStatus::Stopped | ImportStatus::Failed) {
            p.ask(
                format!("Resume {name}?"),
                "Rivet continues from the saved position. It keeps existing changes and skips duplicates.",
                "Resume import",
                "import-start",
                move |app| app.continue_import(data::ContinueImport { import }, slack_token),
            );
        } else if job.status == ImportStatus::Checked
            && let Some(check) = &job.check
        {
            if check.unverified_matches_total > 0 && !a.skip {
                p.error = Some("Ask members to verify their email and check again, or keep unverified matches separate.".into());
                return;
            }
            let team = a.team.text.trim();
            let req = data::StartImport {
                import,
                download_files: a.remote,
                source_team: (!team.is_empty()).then(|| team.to_owned()),
                skip_unverified_matches: a.skip,
            };
            let detail = concat!(
                "Rivet adds people, memberships, conversations and files. ",
                "It merges public channels with matching names. Retention applies to original dates. ",
                "Stopping leaves imported data in place."
            );
            p.ask(format!("Import {name}?"), detail, "Start import", "import-start", move |app| app.start_import(req, slack_token));
        }
    }

    /// Shows the selected scope before the server snapshots it.
    pub(crate) fn ask_export(&mut self) {
        let (Some(home), Some(p)) = (&self.home, &mut self.workspace_settings) else { return };
        let a = &p.archives;
        let (from, to) = match (date(&a.from), date(&a.to)) {
            (Ok(from), Ok(to)) => (from, to),
            (Err(e), _) | (_, Err(e)) => {
                p.error = Some(e.into());
                return;
            }
        };
        if matches!((from,to),(Some(start),Some(end)) if end<start) {
            p.error = Some("Choose an end date on or after the start date.".into());
            return;
        }
        let req = StartExport { from, to, ..a.export.clone() };
        if a.selected_only && req.channels.is_empty() {
            p.error = Some("Choose at least one conversation.".into());
            return;
        }
        if req.channels.len() > compliance::MAX_EXPORT_CHANNELS {
            p.error = Some("Choose up to 500 conversations.".into());
            return;
        }
        if req
            .channels
            .iter()
            .any(|id| p.channel(home, *id).is_none_or(|c| !req.include_private && c.kind != rivet_core::channel::ChannelKind::Public))
        {
            p.error = Some("Review unavailable or private conversations. Remove them or change the scope.".into());
            return;
        }
        let scope = if !req.channels.is_empty() {
            format!("{} selected conversations", req.channels.len())
        } else if req.include_private {
            "all conversations".into()
        } else {
            "all public channels".into()
        };
        let mut detail = format!("Rivet creates a ZIP for {scope}.");
        if req.include_private {
            detail.push_str(" This can include private channels and direct messages.");
        }
        if req.include_held {
            detail.push_str(" This includes copies under legal hold, even after deletion.");
        }
        if req.include_files {
            detail.push_str(" The ZIP includes file contents.");
        }
        p.ask("Create workspace export?".into(), detail, "Create export", "export-start", move |app| app.save_data(req));
    }

    /// Saves the ZIP outside the workspace cache, even when the reader leaves this page.
    pub(crate) fn download_export(&mut self, export: ExportId) {
        let Some(id) = self.begin_settings() else { return };
        data::download_zip(self, export, move |app, outcome| match outcome {
            TransferOutcome::Done(path) => {
                if let Some(p) = app.current_settings(id) {
                    p.busy = false;
                    app.toast(format!("Saved to {path}"));
                } else {
                    app.toast("Export saved in Downloads.");
                }
            }
            TransferOutcome::Failed(error) => {
                if let Some(p) = app.current_settings(id) {
                    p.busy = false;
                    p.fail_data_request(error);
                } else {
                    app.toast_error("Export download failed. Open Exports and try again.");
                }
            }
            TransferOutcome::Cancelled => {
                if let Some(p) = app.current_settings(id) {
                    p.busy = false;
                }
            }
            TransferOutcome::Stale => {}
        });
    }
}
