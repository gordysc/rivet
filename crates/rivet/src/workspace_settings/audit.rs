//! Owner-only audit history. Filters apply to loaded pages. CSV export includes all pages.

use std::io::Write;
use std::path::PathBuf;

use rivet_core::AuditLogId;
use rivet_core::admin::{ExportAuditCsv, ListAuditLog};
use rune::{FileDialogOptions, TextEdit, Tx};
use tempfile::NamedTempFile;
use uuid::Uuid;

use crate::app::App;

/// Local audit filters. The API accepts only a cursor and a page size.
#[derive(Default)]
pub(crate) struct Filters {
    /// Part of the actor's name.
    pub who: TextEdit,
    /// An action code or part of its description.
    pub what: TextEdit,
    /// Local calendar date or prefix.
    pub when: TextEdit,
}

impl App {
    /// Requests older entries, preserving existing rows and their cursor on failure.
    pub fn load_audit(&mut self) {
        let Some(p) = &self.workspace_settings else { return };
        if p.section != super::Section::Audit || (!p.entries.is_empty() && p.next_audit.is_none()) {
            return;
        }
        self.settings_call(ListAuditLog { after: p.next_audit, limit: None }, |app, out| {
            if let Some(page) = &mut app.workspace_settings {
                page.entries.extend(out.entries);
                page.next_audit = out.next;
            }
        });
    }

    /// Requests a destination before transferring any data.
    pub(crate) fn export_audit(&mut self, tx: &mut Tx) {
        let Some(id) = self.begin_settings() else { return };
        let opts = FileDialogOptions {
            title: "Save the full audit log".into(),
            file_name: Some("audit.csv".into()),
            add_to_recent: false,
            filters: vec![("CSV".into(), vec!["csv".into()])],
            ..Default::default()
        };
        tx.save_file(opts, move |app: &mut App, result, _| {
            let Some(page) = app.current_settings(id) else { return };
            match result {
                Ok(Some(path)) => app.export_batch(id, path, None, None),
                Ok(None) => page.busy = false,
                Err(_) => app.export_failed(id),
            }
        });
    }

    /// Streams the server's escaped CSV into a temporary file beside the destination.
    /// A dropped callback deletes the partial export and leaves any existing destination intact.
    fn export_batch(&mut self, id: Uuid, path: PathBuf, after: Option<AuditLogId>, file: Option<NamedTempFile>) {
        self.backend.call(ExportAuditCsv { after, limit: None }, move |app, result| {
            let Some(page) = app.current_settings(id) else { return };
            let out = match result {
                Ok(out) => out,
                Err(e) => {
                    page.busy = false;
                    page.error = Some(e.message);
                    return;
                }
            };
            let target = path.clone();
            app.backend.background(
                move || {
                    let mut file = match file {
                        Some(f) => f,
                        None => NamedTempFile::new_in(target.parent()?).ok()?,
                    };
                    let csv = if after.is_none() { &out.csv } else { out.csv.split_once('\n')?.1 };
                    file.write_all(csv.as_bytes()).ok()?;
                    Some(file)
                },
                move |app, file| {
                    if app.current_settings(id).is_none() {
                        return;
                    }
                    let Some(file) = file else {
                        app.export_failed(id);
                        return;
                    };
                    if let Some(next) = out.next {
                        app.export_batch(id, path, Some(next), Some(file));
                    } else {
                        app.backend.background(
                            move || file.persist(path).is_ok(),
                            move |app, ok| {
                                let Some(p) = app.current_settings(id) else { return };
                                p.busy = false;
                                if ok {
                                    app.toast("Audit log saved.");
                                } else {
                                    app.export_failed(id)
                                }
                            },
                        );
                    }
                },
            );
        });
    }

    /// Keeps paths and audit contents out of error messages.
    fn export_failed(&mut self, id: Uuid) {
        if let Some(p) = self.current_settings(id) {
            p.busy = false;
            p.error = Some("Cannot save the audit log. Choose another location.".into());
        }
    }
}
