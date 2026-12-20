//! Archive transfer progress, export history and conversation selection.

use rivet_core::channel::ChannelKind;
use rivet_core::compliance::{CancelExport, DeleteExport, ExportStatus, WorkspaceExport};
use rivet_core::workspace::Role;
use rune::{El, Tx};
use rune_kit::{Checkbox, Kit, Progress};

use super::{caption, choice, data, field, line, note, stack};
use crate::actions::data::Transfer;
use crate::app::{App, Home};
use crate::attach::format_bytes;
use crate::ui::{settings, time, widgets};
use crate::workspace_settings::{Editor, Settings};

/// Independent options expose their checked state to keyboard and screen reader users.
pub(super) fn option(k: &Kit, key: &'static str, label: &'static str, checked: bool, toggle: fn(&mut Settings)) -> El {
    Checkbox::new(checked)
        .label(label)
        .wrap()
        .on_toggle(move |app: &mut App| {
            if let Some(p) = &mut app.workspace_settings {
                toggle(p);
            }
        })
        .build(k)
        .key(key)
}

/// A labelled bar with an indeterminate phase while the worker counts the source.
pub(super) fn bar(k: &Kit, label: &str, done: u64, total: u64) -> El {
    let fraction = (total > 0).then(|| (done as f32 / total as f32).min(1.0));
    Progress::new(fraction)
        .height(5.0)
        .color(crate::theme::tokens(k).copper)
        .track_color(k.c.layer_03)
        .build(k)
        .label(label.to_owned())
        .key("job-progress")
}

/// Keep Cancel outside the busy form so it remains usable while the request runs.
pub(super) fn transfer(k: &Kit, transfer: &Transfer) -> El {
    let (done, total) = *transfer.progress.borrow();
    let verb = if transfer.export.is_some() { "Downloading" } else { "Uploading" };
    let label =
        if total == 0 { format!("{verb} ZIP…") } else { format!("{verb} ZIP · {} of {}", format_bytes(done), format_bytes(total)) };
    stack().key("archive-transfer").child(bar(k, &label, done, total)).child(
        line().child(caption(k, &label)).child(
            widgets::secondary(k, "Cancel transfer", |app: &mut App| {
                let _ = crate::actions::data::dispatch_cancel_transfer(app);
            })
            .key("archive-cancel"),
        ),
    )
}

/// Shows local date and time together so two requests on the same day are distinguishable.
pub(super) fn when(app: &App, at: jiff::Timestamp) -> String {
    format!("{} at {}", time::date_long(at, &app.zone), time::clock(at, &app.zone))
}

/// The request editor and history share one tab.
pub(super) fn exports(app: &App, home: &Home, p: &Settings, k: &Kit) -> El {
    if p.editor == Some(Editor::Export) {
        return form(home, p, k);
    }
    let mut body = stack().child(note(k, "Save conversations as a Slack-compatible ZIP. Download it before it expires.")).child(
        line()
            .child(
                widgets::primary(k, "New export", |app: &mut App, tx: &mut Tx| {
                    if let Some(p) = &mut app.workspace_settings {
                        p.edit(Editor::Export, "export-new", tx);
                    }
                })
                .key("export-new"),
            )
            .child(
                widgets::quiet(k, "Refresh", |app: &mut App| app.select_settings(crate::workspace_settings::Section::Exports))
                    .key("exports-refresh"),
            ),
    );
    if p.archives.exports.is_empty() {
        if !p.busy && p.error.is_none() && home.connection != crate::app::Connection::Offline {
            body = body.child(note(k, "No exports yet.").key("exports-empty"));
        }
        return body;
    }
    body = body
        .child(caption(k, "Export history"))
        .child(settings::card_list(k, p.archives.exports.iter().map(|job| export_row(app, home, k, job))));
    if p.archives.next_export.is_some() {
        body = body.child(widgets::secondary(k, "Older exports", App::load_exports).key("exports-more"));
    }
    body
}

/// Only a completed, unexpired ZIP offers a download.
fn export_row(app: &App, home: &Home, k: &Kit, job: &WorkspaceExport) -> El {
    let export = job.id;
    let expired = job.expires_at.is_some_and(|at| at <= app.now);
    let status = match job.status {
        ExportStatus::Running => "Preparing ZIP",
        ExportStatus::Pending => "Queued",
        ExportStatus::Ready if expired => "Expired",
        ExportStatus::Ready => "Ready",
        ExportStatus::Expired => "Expired",
        ExportStatus::Failed => "Failed",
        ExportStatus::Cancelled => "Cancelled",
    };
    let scope = if !job.channels.is_empty() {
        format!("{} selected", job.channels.len())
    } else if job.include_private {
        "All conversations".into()
    } else {
        "Public channels".into()
    };
    let mut summary = vec![scope];
    if job.include_files {
        summary.push("File contents".into());
    }
    if job.include_held {
        summary.push("Held copies".into());
    }
    if let Some(date) = job.from {
        summary.push(format!("From {date}"));
    }
    if let Some(date) = job.to {
        summary.push(format!("Through {date}"));
    }
    let mut row = stack()
        .key(format!("export-{export}"))
        .padding(14.0)
        .gap(7.0)
        .child(caption(k, &format!("{status} · {}", summary.join(" · "))))
        .child(note(k, &format!("Requested by {} · {}", home.member_name(job.requested_by), when(app, job.created_at))));
    let progress = job.progress;
    if job.status.is_active() {
        row = row.child(
            bar(k, "Conversations exported", progress.channels_done, progress.channels_total).key(format!("export-progress-{export}")),
        );
    }
    row = row.child(note(
        k,
        &format!(
            "{} of {} conversations · {} messages · {} files · {}",
            progress.channels_done,
            progress.channels_total,
            progress.messages_written,
            progress.files_written,
            format_bytes(job.size_bytes.unwrap_or(progress.bytes_written))
        ),
    ));
    if let Some(reason) = &job.failure_reason {
        row = row.child(widgets::problem(k, reason).key(format!("export-failure-{export}")));
    }
    if let Some(at) = job.expires_at {
        row = row.child(
            note(k, &format!("{} {}", if expired { "Expired" } else { "Expires" }, when(app, at))).key(format!("export-expiry-{export}")),
        );
    }
    let mut buttons = line();
    if job.status.is_active() {
        buttons = buttons.child(
            widgets::secondary(k, "Cancel export", move |app: &mut App| {
                if let Some(p) = &mut app.workspace_settings {
                    p.ask(
                        "Cancel this export?".into(),
                        "Rivet discards the unfinished ZIP. You can request another export.",
                        "Cancel export",
                        format!("export-cancel-{export}"),
                        move |app| app.save_data(CancelExport { export }),
                    );
                }
            })
            .key(format!("export-cancel-{export}")),
        );
    } else {
        if job.status == ExportStatus::Ready && !expired {
            buttons = buttons.child(
                widgets::secondary(k, "Download ZIP", move |app: &mut App| app.download_export(export))
                    .key(format!("export-download-{export}")),
            );
        }
        let requested = when(app, job.created_at);
        let detail = format!(
            "Rivet deletes the record and server ZIP requested on {requested}. Downloaded copies stay on disk. You cannot undo this."
        );
        buttons = buttons.child(
            widgets::quiet(k, "Delete", move |app: &mut App| {
                if let Some(p) = &mut app.workspace_settings {
                    p.ask("Delete export?".into(), detail.clone(), "Delete export", format!("export-delete-{export}"), move |app| {
                        app.save_data(DeleteExport { export })
                    });
                }
            })
            .key(format!("export-delete-{export}"))
            .label(format!("Delete export from {requested}")),
        );
    }
    row.child(buttons)
}

/// An explicit selection must contain at least one conversation.
fn form(home: &Home, p: &Settings, k: &Kit) -> El {
    let a = &p.archives;
    let req = &a.export;
    let mut body = stack()
        .child(caption(k, "New export"))
        .child(note(k, "Dates include both days in UTC. Leave them blank for all dates."))
        .child(field(k, &a.from, "Start date", "YYYY-MM-DD", |p| &mut p.archives.from))
        .child(field(k, &a.to, "End date", "YYYY-MM-DD", |p| &mut p.archives.to))
        .child(caption(k, "Include in the ZIP"))
        .child(option(k, "export-files", "File contents as well as file details", req.include_files, |p| {
            p.archives.export.include_files ^= true
        }));
    if p.role == Role::Owner {
        body = body
            .child(option(k, "export-private", "Private channels and direct messages", req.include_private, |p| {
                p.archives.export.include_private ^= true
            }))
            .child(option(k, "export-held", "Deleted and edited copies under legal hold", req.include_held, |p| {
                p.archives.export.include_held ^= true
            }));
    }
    body = body.child(caption(k, "Conversations")).child(
        line()
            .child(choice(
                k,
                "export-all",
                if req.include_private { "All conversations" } else { "All public channels" },
                !a.selected_only,
                |p| {
                    p.archives.selected_only = false;
                    p.archives.export.channels.clear();
                },
            ))
            .child(choice(k, "export-some", "Choose conversations", a.selected_only, |p| p.archives.selected_only = true)),
    );
    if a.selected_only {
        let query = a.search.text.trim().to_lowercase();
        let mut channels = data::channels(home, p, "");
        if req.include_private {
            channels.extend(home.store.channels().map(|e| &e.channel).filter(|c| c.kind.is_direct()));
        }
        let mut options: Vec<_> = channels
            .into_iter()
            .filter(|c| req.include_private || c.kind == ChannelKind::Public)
            .map(|c| (c.id, if c.kind.is_direct() { home.channel_title(c) } else { format!("#{}", c.name) }))
            .filter(|(_, name)| name.to_lowercase().contains(&query))
            .collect();
        options.sort_by_key(|(id, name)| (name.to_lowercase(), *id));
        let selected = &req.channels;
        body = body.child(field(k, &a.search, "Find conversations", "Filter by name", |p| &mut p.archives.search));
        for id in selected.iter().copied() {
            let label = p.channel(home, id).map_or_else(|| "Unavailable conversation".into(), |c| home.channel_title(c));
            body = body.child(
                widgets::quiet(k, &format!("Remove {label}"), move |app: &mut App| {
                    if let Some(p) = &mut app.workspace_settings {
                        p.archives.export.channels.retain(|c| *c != id);
                    }
                })
                .key(format!("export-remove-{id}")),
            );
        }
        body = body
            .child(line().key("export-options").children(options.into_iter().map(|(id, name)| {
                choice(k, format!("export-select-{id}"), &name, selected.contains(&id), move |p| {
                    let channels = &mut p.archives.export.channels;
                    if channels.contains(&id) {
                        channels.retain(|c| *c != id);
                    } else {
                        channels.push(id);
                    }
                })
            })))
            .children(data::browse(p, k));
    }
    body.child(widgets::primary(k, "Create export", App::ask_export).key("export-start"))
}
