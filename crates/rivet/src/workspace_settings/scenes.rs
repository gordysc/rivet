//! Offline examples of the settings page. The credential preview contains only a mask.

use jiff::SignedDuration;
use rivet_core::admin::{AuditEntry, InviteInfo};
use rivet_core::compliance::{HoldTarget, LegalHold};
use rivet_core::scim::ScimTokenInfo;
use rivet_core::sso::{GetProviderOutput, SsoProvider};
use rivet_core::workspace::Role;
use rivet_core::{AuditLogId, Event, EventSeq, InviteId, LegalHoldId, ScimTokenId, SsoProviderId};
use rune::TextEdit;
use uuid::Uuid;

use super::{Provider, Reveal, Section, Settings};
use crate::app::App;

/// Selects an example by the suffix of its registered scene name.
pub(crate) fn show(app: &mut App, scene: &str) {
    let (Some(home), Some(account)) = (&mut app.home, &app.account) else { return };
    if scene == "admin" {
        let mut member = home.store.me().clone();
        member.role = Role::Admin;
        home.store.apply(EventSeq(1001), Event::MemberUpdated { member });
    }
    if matches!(scene, "data" | "release" | "channel-rule") {
        let channel = home.store.channels().find(|e| e.channel.name == "launch-mk2").map(|e| e.channel.clone());
        if let Some(mut channel) = channel {
            channel.retention = Some(rivet_core::compliance::RetentionPolicy::Days(30));
            home.store.apply(EventSeq(home.store.seq().0 + 1), Event::ChannelUpdated { channel });
        }
    }
    let ws = home.store.workspace();
    let me = home.store.me().id;
    let now = app.now;
    let mut p = Settings::new(home, Some("workspace".into()));
    let callback_url = Some("https://chat.northwind.example/auth/sso/callback".into());
    let domains = vec!["northwind.example".into()];
    p.general.domains = TextEdit::new("northwind.example");
    if scene != "admin" {
        p.provider = Some(Provider::new(GetProviderOutput {
            provider: Some(SsoProvider {
                id: SsoProviderId(Uuid::from_u128(5)),
                org_id: ws.org_id,
                org_slug: "northwind".into(),
                issuer_url: "https://id.northwind.example".into(),
                client_id: "northwind-desktop".into(),
                has_client_secret: true,
                domains: domains.clone(),
                auto_provision: true,
                default_workspace_id: Some(ws.id),
                required: false,
                callback_url: callback_url.clone(),
                created_at: now,
                updated_at: now,
            }),
            verified_domains: domains,
            callback_url,
        }));
    }
    p.section = match scene {
        "members" | "large" => Section::Members,
        "invites" | "empty" | "loading" | "error" => Section::Invites,
        "sign-in" | "secret" => Section::SignIn,
        "data" | "retention" | "admin" | "hold-form" | "hold-items" | "release" | "channel-rule" | "data-empty" | "data-loading"
        | "data-error" | "data-offline" => Section::Data,
        "audit" => Section::Audit,
        _ => Section::General,
    };
    match scene {
        "large" => {
            app.preferences.text_size = 150;
            app.preferences.density = crate::preferences::Density::Compact;
        }
        "loading" => p.busy = true,
        "error" => p.error = Some("Cannot load invites. Check your connection and try again.".into()),
        "invites" => {
            for (n, email, role) in
                [(1, Some("alex@northwind.example"), Role::Member), (2, None, Role::Member), (3, Some("kai@studio.example"), Role::Guest)]
            {
                p.invites.push(InviteInfo {
                    id: InviteId(Uuid::from_u128(n)),
                    created_by: me,
                    role,
                    email: email.map(str::to_owned),
                    uses: 0,
                    max_uses: Some(if email.is_some() { 1 } else { 12 }),
                    guest_channels: Vec::new(),
                    guest_expires_at: None,
                    expires_at: now.checked_add(SignedDuration::from_hours(168)).unwrap_or(now),
                    revoked_at: None,
                    created_at: now,
                });
            }
        }
        "sign-in" | "secret" => {
            p.tokens.push(ScimTokenInfo {
                id: ScimTokenId(Uuid::from_u128(7)),
                org_id: ws.org_id,
                name: "People directory".into(),
                created_by: account.id,
                created_at: now,
                expires_at: None,
                last_used_at: None,
                revoked_at: None,
            });
            if scene == "secret" {
                p.reveal = Some(Reveal { label: "SCIM token", value: None, focus: "token-new" });
            }
        }
        "audit" => {
            for (index, action) in [
                "workspace.settings_updated",
                "member.role_changed",
                "invite.created",
                "channel.retention_updated",
                "legal_hold.created",
                "unknown",
            ]
            .into_iter()
            .enumerate()
            {
                p.entries.push(AuditEntry {
                    id: AuditLogId(Uuid::from_u128(index as u128 + 1)),
                    actor: me,
                    action: action.into(),
                    target_kind: "workspace".into(),
                    target_id: Some(ws.id.0),
                    details: serde_json::Value::Null,
                    created_at: now.checked_sub(SignedDuration::from_mins(index as i64 * 17)).unwrap_or(now),
                });
            }
        }
        "retention" | "data" | "release" | "channel-rule" | "hold-form" | "hold-items" => {
            p.data.days = TextEdit::new("90");
            if let Some(channel) = home.store.channels().find(|e| e.channel.name == "launch-mk2") {
                if scene == "channel-rule" {
                    p.editor = Some(super::Editor::Channel);
                    p.data.channel = Some(channel.channel.id);
                    p.data.channel_days = TextEdit::new("30");
                }
                if scene == "hold-form" {
                    p.editor = Some(super::Editor::Hold(None));
                    p.data.name = TextEdit::new("Launch review");
                    p.data.reason = TextEdit::new("Keep design records for the review.");
                    p.data.target = Some(HoldTarget::Channel(channel.channel.id));
                    p.data.search = TextEdit::new("launch");
                    p.origin = "hold-new".into();
                }
                if scene == "hold-items" {
                    use rivet_core::compliance::{HoldItemsPage, PreservationReason, PreservedFile};
                    let hold = LegalHoldId(Uuid::from_u128(6));
                    p.editor = Some(super::Editor::Items(hold));
                    p.origin = format!("hold-items-{hold}");
                    p.items = Some(HoldItemsPage {
                        messages: vec![],
                        files: vec![PreservedFile {
                            id: rivet_core::PreservedFileId(Uuid::from_u128(13)),
                            file: rivet_core::FileId(Uuid::from_u128(14)),
                            message: None,
                            channel: Some(channel.channel.id),
                            author: Some(me),
                            uploaded_by: me,
                            name: "Launch plan.pdf".into(),
                            size: 76000,
                            media_type: "application/pdf".into(),
                            kind: rivet_core::file::FileKind::Pdf,
                            width: None,
                            height: None,
                            has_thumbnail: false,
                            file_created_at: now,
                            reason: PreservationReason::Deleted,
                            captured_at: now,
                        }],
                        next_file: None,
                        next_message: None,
                    });
                }
                p.holds.push(LegalHold {
                    id: LegalHoldId(Uuid::from_u128(6)),
                    name: "Launch review".into(),
                    reason: "Preserve the design decisions for the review.".into(),
                    target: HoldTarget::Channel(channel.channel.id),
                    created_by: me,
                    created_at: now,
                    updated_at: now,
                    released_at: None,
                    released_by: None,
                });
            }
        }
        _ => {}
    }
    if scene == "data-loading" {
        p.busy = true;
    }
    if scene == "data-error" {
        p.error = Some("Cannot load legal holds. Try again.".into());
    }
    if scene == "data-offline" {
        home.connection = crate::app::Connection::Offline;
    }
    app.workspace_settings = Some(p);
    if scene == "release" {
        app.ask_release(LegalHoldId(Uuid::from_u128(6)));
    }
    if scene == "retention" {
        app.ask_retention();
    }
}

/// Uses the same form and confirmation callbacks as the live workspace.
pub(crate) fn archive(app: &mut App, scene: &str) {
    use super::Editor;
    use rivet_core::compliance::{ExportProgress, ExportStatus, WorkspaceExport};
    use rivet_core::imports::{
        ImportCheck, ImportCheckCounts, ImportIssue, ImportIssueKind, ImportPhase, ImportProgress, ImportReport, ImportStatus,
        UnverifiedUserMatch, WorkspaceImport,
    };
    use rivet_core::{ExportId, ImportId};
    let (Some(p), Some(home)) = (&mut app.workspace_settings, &mut app.home) else { return };
    let now = app.now;
    let me = home.store.me().id;
    let Some((kind, state)) = scene.split_once('-') else { return };
    p.section = if kind == "imports" { Section::Imports } else { Section::Exports };
    match state {
        "upload" => {
            home.archive = Some(crate::actions::data::Transfer::example(home.store.me().role));
            p.busy = true;
            return;
        }
        "empty" => return,
        "loading" => {
            p.busy = true;
            return;
        }
        "offline" => {
            home.connection = crate::app::Connection::Offline;
            return;
        }
        "error" => {
            p.error = Some("Cannot load the archive history. Try again.".into());
            return;
        }
        _ => {}
    }
    if kind == "imports" {
        let id = ImportId(Uuid::from_u128(8));
        let status = match state {
            "running" => ImportStatus::Running,
            "stopped" => ImportStatus::Stopped,
            "report" => ImportStatus::Completed,
            _ => ImportStatus::Checked,
        };
        let check = ImportCheck {
            slack_team_id: "T0082".into(),
            counts: ImportCheckCounts {
                users: 36,
                bots: 2,
                public_channels: 12,
                private_channels: 4,
                dms: 23,
                messages: 8742,
                files_in_archive: 37,
                files_remote: 2,
                ..Default::default()
            },
            unverified_matches_total: 1,
            unverified_matches: vec![UnverifiedUserMatch {
                slack_id: "U041".into(),
                member_id: me,
                display_name: home.member_name(me).into(),
            }],
            ..Default::default()
        };
        let report = ImportReport {
            users_created: 36,
            bots_created: 2,
            channels_created: 39,
            messages_imported: 8742,
            files_imported: 37,
            files_failed: 2,
            issues: vec![ImportIssue {
                kind: ImportIssueKind::FileFailed,
                location: "launch-mk2".into(),
                reason: "Slack could not supply two linked files.".into(),
            }],
            ..Default::default()
        };
        p.archives.imports.push(WorkspaceImport {
            id,
            requested_by: me,
            status,
            archive_name: "northwind-slack.zip".into(),
            archive_size_bytes: 72600000,
            slack_team_id: check.slack_team_id.clone(),
            download_files: false,
            progress: ImportProgress {
                phase: ImportPhase::Messages,
                day_files_done: 84,
                day_files_total: 120,
                messages_imported: 6119,
                files_imported: 26,
                ..Default::default()
            },
            check: Some(check),
            report: (state == "report").then_some(report),
            failure_reason: None,
            created_at: now,
            updated_at: now,
            started_at: None,
            finished_at: None,
            stopped_by: None,
            stopped_at: None,
        });
        if matches!(state, "review" | "confirm" | "report" | "stopped") {
            p.editor = Some(Editor::Import(id));
            p.origin = format!("import-review-{id}");
        }
        if state == "confirm" {
            p.archives.skip = true;
            app.ask_import();
        }
    } else if matches!(state, "form" | "confirm") {
        p.editor = Some(Editor::Export);
        p.origin = "export-new".into();
        p.archives.export.include_files = true;
        p.archives.export.include_private = true;
        if state == "confirm" {
            app.ask_export();
        }
    } else {
        let ready = state == "finished";
        let job = WorkspaceExport {
            id: ExportId(Uuid::from_u128(9)),
            requested_by: me,
            status: if ready { ExportStatus::Ready } else { ExportStatus::Running },
            from: None,
            to: None,
            channels: vec![],
            include_private: false,
            include_files: true,
            include_held: false,
            snapshot_at: now,
            progress: ExportProgress {
                channels_done: if ready { 12 } else { 7 },
                channels_total: 12,
                messages_written: 5241,
                files_written: 35,
                bytes_written: 42000000,
            },
            size_bytes: ready.then_some(42000000),
            failure_reason: None,
            created_at: now,
            updated_at: now,
            started_at: Some(now),
            finished_at: ready.then_some(now),
            cancelled_by: None,
            cancelled_at: None,
            expires_at: ready.then(|| now.checked_add(SignedDuration::from_hours(48)).unwrap_or(now)),
        };
        if ready {
            p.archives.exports.push(WorkspaceExport {
                id: ExportId(Uuid::from_u128(10)),
                status: ExportStatus::Failed,
                failure_reason: Some("The ZIP exceeded the size limit. Choose fewer channels.".into()),
                expires_at: None,
                size_bytes: None,
                ..job.clone()
            });
        }
        p.archives.exports.push(job);
    }
}
