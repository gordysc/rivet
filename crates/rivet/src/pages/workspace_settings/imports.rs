//! Owner-only Slack ZIP review, resumable jobs and safe reports.

use rivet_core::imports::{
    ClashResolution, DeleteImport, ImportCheck, ImportIssue, ImportPhase, ImportReport, ImportStatus, StopImport, WorkspaceImport,
};
use rune::{El, Tx};
use rune_kit::Kit;

use super::archives::{bar, option, when};
use super::{caption, field, line, note, stack};
use crate::app::{App, Home};
use crate::attach::format_bytes;
use crate::ui::{settings, widgets};
use crate::workspace_settings::{Editor, Section, Settings};

/// Keep history visible between runs so owners can choose an older ZIP.
pub(super) fn view(app: &App, home: &Home, p: &Settings, k: &Kit) -> El {
    if let Some(Editor::Import(id)) = p.editor
        && let Some(job) = p.archives.imports.iter().find(|i| i.id == id)
    {
        return details(home, p, k, job);
    }
    let mut body = stack().child(note(k, "Choose a Slack export ZIP. Rivet checks the archive before you decide what to import.")).child(
        line()
            .child(widgets::primary(k, "Choose ZIP", App::choose_import).key("import-choose"))
            .child(widgets::quiet(k, "Refresh", |app: &mut App| app.select_settings(Section::Imports)).key("imports-refresh")),
    );
    if p.archives.imports.is_empty() {
        if !p.busy && p.error.is_none() && home.connection != crate::app::Connection::Offline {
            body = body.child(note(k, "No imports yet.").key("imports-empty"));
        }
        return body;
    }
    body =
        body.child(caption(k, "Import history")).child(settings::card_list(k, p.archives.imports.iter().map(|job| row(app, home, k, job))));
    if p.archives.next_import.is_some() {
        body = body.child(widgets::secondary(k, "Older imports", App::load_imports).key("imports-more"));
    }
    body
}

/// Each row exposes only valid transitions for the current server status.
fn row(app: &App, home: &Home, k: &Kit, job: &WorkspaceImport) -> El {
    let import = job.id;
    let (status, action) = match job.status {
        ImportStatus::Uploaded => ("Uploaded", "Check ZIP"),
        ImportStatus::Checked => ("Checked", "Review import"),
        ImportStatus::Running => ("Importing", "View progress"),
        ImportStatus::Pending => ("Queued", "View progress"),
        ImportStatus::Stopped => ("Stopped", "Review and resume"),
        ImportStatus::Failed => ("Failed", "Review and resume"),
        ImportStatus::Completed => ("Finished", "View report"),
    };
    let mut row = stack()
        .key(format!("import-{import}"))
        .padding(14.0)
        .gap(7.0)
        .child(caption(k, &format!("{status} · {}", job.archive_name)))
        .child(note(
            k,
            &format!("{} · {} · {}", home.member_name(job.requested_by), when(app, job.created_at), format_bytes(job.archive_size_bytes)),
        ));
    if let Some(reason) = &job.failure_reason {
        row = row.child(widgets::problem(k, reason).key(format!("import-failure-{import}")));
    }
    if job.status.is_active() {
        row = row.child(progress(k, job));
    } else if let Some(report) = &job.report {
        row = row.child(
            note(
                k,
                &format!(
                    "{} messages added · {} skipped · {} files failed",
                    report.messages_imported, report.messages_skipped, report.files_failed
                ),
            )
            .key(format!("summary-{import}")),
        );
    }
    let check = job.status == ImportStatus::Uploaded;
    let mut actions = line().child(
        widgets::secondary(k, action, move |app: &mut App, tx: &mut Tx| {
            if check {
                app.check_import(import);
            } else if let Some(p) = &mut app.workspace_settings {
                p.edit(Editor::Import(import), format!("import-review-{import}"), tx);
            }
        })
        .key(format!("import-review-{import}")),
    );
    if job.status.is_active() {
        actions = actions.child(stop(k, job));
    } else {
        if job.status == ImportStatus::Completed {
            actions = actions.child(widgets::quiet(k, "Run again with ZIP", App::choose_import).key(format!("import-again-{import}")));
        }
        let name = job.archive_name.clone();
        actions = actions.child(
            widgets::quiet(k, "Delete", move |app: &mut App| {
                if let Some(p) = &mut app.workspace_settings {
                    p.ask(
                        format!("Delete {name}?"),
                        "Rivet deletes the ZIP and its report. Imported data and duplicate checks stay in place. You cannot undo this.",
                        "Delete import",
                        format!("import-delete-{import}"),
                        move |app| app.save_settings(DeleteImport { import }),
                    );
                }
            })
            .key(format!("import-delete-{import}"))
            .label(format!("Delete import {}", job.archive_name)),
        );
    }
    row.child(actions)
}

/// Stopping commits all work up to the saved position.
fn stop(k: &Kit, job: &WorkspaceImport) -> El {
    let import = job.id;
    widgets::secondary(k, "Stop import", move |app: &mut App| app.change_import(StopImport { import })).key(format!("import-stop-{import}"))
}

/// Each stage has its own unit. Pinning and finishing have no known total.
fn progress(k: &Kit, job: &WorkspaceImport) -> El {
    let p = job.progress;
    let (label, done, total) = match p.phase {
        ImportPhase::Users => ("People", p.users_done, p.users_total),
        ImportPhase::Channels => ("Conversations", p.channels_done, p.channels_total),
        ImportPhase::Messages => ("Daily message files", p.day_files_done, p.day_files_total),
        ImportPhase::Pins => ("Adding pins", p.pins_imported, 0),
        ImportPhase::Finalize => ("Finishing", 0, 0),
    };
    let stage = if total > 0 { format!("{label} · {done} of {total}") } else { label.to_owned() };
    stack()
        .key(format!("progress-{}", job.id))
        .gap(6.0)
        .child(caption(k, &stage))
        .child(bar(k, &stage, done, total).key(format!("stage-{}", job.id)))
        .child(note(
            k,
            &format!(
                "{} messages added · {} skipped · {} files added · {} failed",
                p.messages_imported, p.messages_skipped, p.files_imported, p.files_failed
            ),
        ))
}

/// Review and resume share one editor. Only a new run can change matching rules.
fn details(home: &Home, p: &Settings, k: &Kit, job: &WorkspaceImport) -> El {
    let import = job.id;
    let mut body = stack().child(caption(k, &job.archive_name));
    if job.status.is_active() {
        return body.child(progress(k, job)).child(stop(k, job));
    }
    if let Some(reason) = &job.failure_reason {
        body = body.child(widgets::problem(k, reason).key("import-failure"));
    }
    if let Some(report) = &job.report {
        body = body.child(result(k, report));
    }
    if job.status == ImportStatus::Completed {
        let help = "Choose the same ZIP or a newer one from the same Slack team. Rivet skips duplicates and keeps local changes.";
        return body.child(note(k, help)).child(widgets::secondary(k, "Choose ZIP to run again", App::choose_import).key("import-repeat"));
    }
    let resume = matches!(job.status, ImportStatus::Stopped | ImportStatus::Failed);
    if resume {
        body = body
            .child(caption(k, "Saved position"))
            .child(progress(k, job))
            .child(note(k, "Resume from this point to finish the import. Rivet skips items already imported."));
    } else if let Some(check) = &job.check {
        let matching = "Rivet links verified emails and creates profiles without sign-in access for new people. It sends no invitations.";
        let channels = "Rivet imports all conversations. Public channels with the same name merge. Private channels stay separate.";
        body = body
            .child(review(home, k, check))
            .child(note(k, matching))
            .child(note(k, channels))
            .child(field(k, &p.archives.team, "Slack team ID", "Use the detected team", |p| &mut p.archives.team))
            .child(note(k, "Rivet skips duplicates. Only override the ID if detection failed. Changing it can create duplicates."));
        if check.unverified_matches_total > 0 {
            body = body
                .child(
                    note(k, "Ask these members to verify their email and check again, or create separate profiles.").key("match-warning"),
                )
                .child(option(k, "import-skip", "Keep unverified matches separate", p.archives.skip, |p| p.archives.skip ^= true));
        }
        body = body.child(option(k, "import-remote", "Download linked files from Slack", p.archives.remote, |p| {
            p.archives.remote ^= true;
            if !p.archives.remote {
                p.archives.token = None;
            }
        }));
    }
    let remote = if resume { job.download_files } else { p.archives.remote };
    if remote {
        body = body
            .child(note(k, "Paste a Slack token for restricted files. Rivet stores it encrypted on the server.").key("token-help"))
            .child(
                widgets::secondary(
                    k,
                    if p.archives.token.is_some() { "Replace Slack token" } else { "Paste Slack token" },
                    App::paste_slack_token,
                )
                .key("import-token"),
            );
        if p.archives.token.is_some() {
            body = body.child(
                widgets::quiet(k, "Clear token", |app: &mut App| {
                    if let Some(p) = &mut app.workspace_settings {
                        p.archives.token = None;
                    }
                })
                .key("import-clear"),
            );
        }
    }
    let mut buttons =
        line().child(widgets::primary(k, if resume { "Resume import" } else { "Start import" }, App::ask_import).key("import-start"));
    if !resume {
        buttons = buttons.child(widgets::secondary(k, "Check again", move |app: &mut App| app.check_import(import)).key("import-recheck"));
    }
    body.child(buttons)
}

/// The server limits the number of names it returns. Show the full counts above them.
fn review(home: &Home, k: &Kit, check: &ImportCheck) -> El {
    let c = check.counts;
    let mut body = stack()
        .key("import-check")
        .gap(6.0)
        .child(caption(k, &format!("Slack team · {}", if check.slack_team_id.is_empty() { "Unknown" } else { &check.slack_team_id })))
        .child(note(k, &format!("{} people · {} deactivated · {} bots · {} messages", c.users, c.deleted_users, c.bots, c.messages)))
        .child(note(
            k,
            &format!(
                "{} public channels · {} private · {} direct chats · {} group chats",
                c.public_channels, c.private_channels, c.dms, c.mpims
            ),
        ))
        .child(note(k, &format!("{} files in the ZIP · {} linked files", c.files_in_archive, c.files_remote)))
        .child(caption(
            k,
            &format!(
                "{} verified matches · {} unverified · {} channel conflicts",
                check.matched_users_total, check.unverified_matches_total, check.channel_clashes_total
            ),
        ));
    for user in &check.matched_users {
        body = body
            .child(note(k, &format!("{} → {}", user.email, home.member_name(user.member_id))).key(format!("matched-{}", user.slack_id)));
    }
    for user in &check.unverified_matches {
        body = body.child(note(k, &format!("Unverified · {}", user.display_name)).key(format!("unverified-{}", user.slack_id)));
    }
    for c in &check.channel_clashes {
        let change = match c.resolution {
            ClashResolution::Merge => "merges into",
            ClashResolution::Rename => "becomes",
        };
        body = body.child(note(k, &format!("#{} {change} #{}", c.slack_name, c.resolved_name)).key(format!("clash-{}", c.slack_id)));
    }
    for (index, item) in check.not_imported.iter().enumerate() {
        body = body.child(note(k, &format!("Excluded · {item}")).key(format!("excluded-{index}")));
    }
    body.child(issues(k, &check.issues, check.issues_truncated))
}

/// The report contains counts and safe diagnostics only.
fn result(k: &Kit, r: &ImportReport) -> El {
    stack()
        .key("import-report")
        .gap(7.0)
        .child(caption(k, "Import results"))
        .child(note(k, &format!("{} people linked · {} new profiles · {} new bots", r.users_matched, r.users_created, r.bots_created)))
        .child(note(
            k,
            &format!("{} conversations created · {} merged · {} renamed", r.channels_created, r.channels_merged, r.channels_renamed),
        ))
        .child(note(
            k,
            &format!(
                "{} messages added · {} skipped · {} replies without a parent",
                r.messages_imported, r.messages_skipped, r.orphan_replies
            ),
        ))
        .child(note(k, &format!("{} files added · {} skipped · {} failed", r.files_imported, r.files_skipped, r.files_failed)))
        .child(note(
            k,
            &format!(
                "{} reactions added · {} skipped · {} pins added · {} skipped",
                r.reactions_imported, r.reactions_skipped, r.pins_imported, r.pins_skipped
            ),
        ))
        .child(note(k, &format!("{} archive entries skipped", r.entries_skipped)))
        .child(issues(k, &r.issues, r.issues_truncated))
}

/// Explanations come from the server's safe report, never from an archive entry body.
fn issues(k: &Kit, issues: &[ImportIssue], extra: u64) -> El {
    let mut body = stack().key("import-issues").gap(5.0);
    if !issues.is_empty() {
        body = body.child(caption(k, "Problems to review"));
    }
    for (index, issue) in issues.iter().enumerate() {
        body = body.child(note(k, &format!("{} · {}", issue.location, issue.reason)).key(format!("issue-{index}")));
    }
    if extra > 0 {
        body = body.child(note(k, &format!("{extra} more problems are outside the report limit.")).key("issues-extra"));
    }
    body
}
