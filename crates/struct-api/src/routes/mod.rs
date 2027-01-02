//! The handlers this server has built, and its own routes.
//!
//! Every first-release and later route of the contract is answered: by its handler when it is in
//! [`built`], otherwise by `not_built_yet` after the same key check. An `elsewhere` route returns
//! 404 `not_available` before reading its body or signing in. Register new handlers in [`built`].

mod health;
mod keys;
mod me;
mod metric_scrape;
mod monitors;
pub(crate) mod monitors_body;
mod monitors_checks;
mod monitors_condition;
mod monitors_fields;
mod monitors_firing_detail;
mod monitors_history;
mod monitors_kind;
pub(crate) mod monitors_receivers;
mod monitors_review;
mod monitors_search;
mod monitors_view;
pub(crate) mod notification_group_test;
mod notification_groups;
pub(crate) mod observations;
mod observations_previews;
mod observations_reads;
mod observations_runtime;
mod slos;
mod slos_alerts;
mod slos_budget;
mod slos_burn;
mod slos_ownership;
mod slos_reads;
mod synthetic_monitors;
mod telemetry;
mod telemetry_catalog;
mod telemetry_query;

pub mod monitor_evaluations;

use crate::dashboards::routes::handlers as dashboards;

pub(crate) use monitors_condition::goldens as condition_goldens;
pub(crate) use monitors_condition::{card_summary, resolve_no_data_behavior};
pub use monitors_history::{band_evidence, chart_series, group_chart_series};
pub use telemetry_query::answer_dashboard_read;

use std::sync::OnceLock;

use http::Method;

use crate::auth::Scope;
use crate::contract::Credential;
use crate::server::Handler;

/// What a built handler says about itself; the tests check it against the contract.
#[derive(Debug, Clone, Copy)]
pub struct Declares {
    pub credential: Credential,
    /// The shape of the JSON body it takes.
    pub body: Option<&'static str>,
    /// The shape of each answer it gives that is not an error, by status.
    pub responses: &'static [(u16, &'static str)],
}

/// A route of the contract this server has built.
pub struct Built {
    pub method: Method,
    /// The route's path, without the base path.
    pub path: &'static str,
    pub handler: Handler,
    pub declares: Declares,
}

/// Every built route of the contract.
pub fn built() -> &'static [Built] {
    static BUILT: OnceLock<Vec<Built>> = OnceLock::new();
    BUILT.get_or_init(|| {
        let admin = |body, responses| Declares {
            credential: Credential::Admin,
            body,
            responses,
        };
        let scoped = |scope, body, responses| Declares {
            credential: Credential::Scope(scope),
            body,
            responses,
        };
        let publish = |body, responses| scoped(Scope::ObservationsPublish, body, responses);
        let read_dashboards = |responses| scoped(Scope::DashboardsRead, None, responses);
        let write_dashboards = |body, responses| scoped(Scope::DashboardsWrite, body, responses);
        let saved: &[(u16, &str)] = &[(200, "DashboardSaveResult")];
        let mut built = vec![
            Built {
                method: Method::POST,
                path: "/ingest-keys/",
                handler: keys::create_ingest_key,
                declares: admin(
                    Some("CreateIngestKeyRequest"),
                    &[(200, "IngestKeyWithSecret")],
                ),
            },
            Built {
                method: Method::GET,
                path: "/ingest-keys/",
                handler: keys::list_ingest_keys,
                declares: admin(None, &[(200, "PaginatedResponse_IngestKey_")]),
            },
            Built {
                method: Method::DELETE,
                path: "/ingest-keys/{key_id}",
                handler: keys::revoke_ingest_key,
                declares: admin(None, &[(200, "RevokeKeyResponse")]),
            },
            Built {
                method: Method::POST,
                path: "/ingest-keys/{key_id}/observation-grants",
                handler: keys::add_ingest_key_grant,
                declares: admin(
                    Some("ObservationReadPair"),
                    &[(200, "ObservationReadGrant")],
                ),
            },
            Built {
                method: Method::DELETE,
                path: "/ingest-keys/{key_id}/observation-grants/{grant_id}",
                handler: keys::remove_ingest_key_grant,
                declares: admin(None, &[(200, "RevokeKeyResponse")]),
            },
            Built {
                method: Method::POST,
                path: "/api-keys/",
                handler: keys::create_api_key,
                declares: admin(Some("CreateApiKeyRequest"), &[(200, "ApiKeyWithSecret")]),
            },
            Built {
                method: Method::GET,
                path: "/api-keys/",
                handler: keys::list_api_keys,
                declares: admin(None, &[(200, "PaginatedResponse_ApiKey_")]),
            },
            Built {
                method: Method::DELETE,
                path: "/api-keys/{key_id}",
                handler: keys::revoke_api_key,
                declares: admin(None, &[(200, "RevokeKeyResponse")]),
            },
            Built {
                method: Method::POST,
                path: "/api-keys/{key_id}/observation-grants",
                handler: keys::add_api_key_grant,
                declares: admin(
                    Some("ObservationReadPair"),
                    &[(200, "ObservationReadGrant")],
                ),
            },
            Built {
                method: Method::DELETE,
                path: "/api-keys/{key_id}/observation-grants/{grant_id}",
                handler: keys::remove_api_key_grant,
                declares: admin(None, &[(200, "RevokeKeyResponse")]),
            },
            Built {
                method: Method::POST,
                path: "/observations/validate",
                handler: observations::validate_document,
                declares: publish(
                    Some("ValidateSilDocumentRequest"),
                    &[(200, "ValidateSilDocumentResponse")],
                ),
            },
            Built {
                method: Method::POST,
                path: "/observations/drafts",
                handler: observations::create_draft,
                declares: publish(
                    Some("CreateObservationDraftRequest"),
                    &[(201, "ObservationDraft")],
                ),
            },
            Built {
                method: Method::GET,
                path: "/observations/drafts/{draft_id}",
                handler: observations::get_draft,
                declares: publish(None, &[(200, "ObservationDraft")]),
            },
            Built {
                method: Method::GET,
                path: "/observations/drafts/{draft_id}/diff",
                handler: observations::get_draft_diff,
                declares: publish(None, &[(200, "ObservationDraftDiff")]),
            },
            Built {
                method: Method::GET,
                path: "/observations/drafts/{draft_id}/diff/observations",
                handler: observations::get_draft_diff_detail,
                declares: publish(None, &[(200, "ObservationDraftDiffDetail")]),
            },
            Built {
                method: Method::GET,
                path: "/observations/guide",
                handler: observations::get_guide,
                declares: publish(None, &[(200, "ObservationGuideResponse")]),
            },
            Built {
                method: Method::GET,
                path: "/observations/history",
                handler: observations::list_history,
                declares: publish(None, &[(200, "ObservationHistoryPage")]),
            },
            Built {
                method: Method::GET,
                path: "/observations/scopes",
                handler: observations::list_scopes,
                declares: publish(None, &[(200, "ObservationScopeList")]),
            },
            Built {
                method: Method::GET,
                path: "/observations/scopes/{scope_id}",
                handler: observations::get_scope,
                declares: publish(None, &[(200, "ObservationScope")]),
            },
            Built {
                method: Method::PUT,
                path: "/observations/scopes/{scope_id}/archive",
                handler: observations::archive_scope,
                declares: admin(
                    Some("ArchiveObservationScopeRequest"),
                    &[(200, "ObservationScope")],
                ),
            },
            Built {
                method: Method::GET,
                path: "/observations/scopes/{scope_id}/observations",
                handler: observations::list_observations,
                declares: publish(None, &[(200, "ObservationPage")]),
            },
            Built {
                method: Method::GET,
                path: "/observations/scopes/{scope_id}/observations/{observation_id}",
                handler: observations::get_observation,
                declares: publish(None, &[(200, "ObservationDetail")]),
            },
            Built {
                method: Method::GET,
                path: "/observations/definitions",
                handler: observations::get_definitions,
                declares: publish(None, &[(200, "ObservationDefinitionList")]),
            },
            Built {
                method: Method::POST,
                path: "/observations/drafts/{draft_id}/publish",
                handler: observations::publish_draft,
                declares: publish(None, &[(200, "ObservationPublication")]),
            },
            Built {
                method: Method::GET,
                path: "/observations/scopes/{scope_id}/publications/{revision}",
                handler: observations::get_publication,
                declares: publish(None, &[(200, "ObservationPublicationStatus")]),
            },
            Built {
                method: Method::POST,
                path: "/observations/drafts/{draft_id}/preview",
                handler: observations_previews::start_preview,
                declares: publish(
                    Some("StartObservationPreviewRequest"),
                    &[(200, "ObservationPreview")],
                ),
            },
            Built {
                method: Method::GET,
                path: "/observations/previews",
                handler: observations_previews::list_previews,
                declares: publish(None, &[(200, "ObservationPreviewList")]),
            },
            Built {
                method: Method::POST,
                path: "/observations/previews/{preview_id}/stop",
                handler: observations_previews::stop_preview,
                declares: publish(None, &[(200, "StoppedObservationPreview")]),
            },
            Built {
                method: Method::GET,
                path: "/observations/previews/{preview_id}",
                handler: observations_previews::get_preview,
                declares: publish(None, &[(200, "ObservationPreviewStatus")]),
            },
            Built {
                method: Method::GET,
                path: "/observations/scopes/{scope_id}/verify",
                handler: observations_reads::verify_observation_scope,
                declares: publish(None, &[(200, "ObservationScopeVerificationResponse")]),
            },
            Built {
                method: Method::GET,
                path: "/observations",
                handler: observations_reads::list_all_observations,
                declares: publish(None, &[(200, "ObservationListPage")]),
            },
            Built {
                method: Method::GET,
                path: "/observations/runtime/config",
                handler: observations_runtime::runtime_config,
                declares: Declares {
                    credential: Credential::ConfigReader,
                    body: None,
                    responses: &[],
                },
            },
            Built {
                method: Method::GET,
                path: "/observations/runtime/artifacts/{artifact_id}",
                handler: observations_runtime::runtime_artifact,
                declares: Declares {
                    credential: Credential::ConfigReader,
                    body: None,
                    responses: &[],
                },
            },
            Built {
                method: Method::GET,
                path: "/monitors/",
                handler: monitors::list_monitors,
                declares: scoped(Scope::MonitorsRead, None, &[(200, "MonitorListResponse")]),
            },
            Built {
                method: Method::GET,
                path: "/monitors/firings",
                handler: monitors::list_all_firings,
                declares: scoped(Scope::MonitorsRead, None, &[(200, "MonitorFiringPage")]),
            },
            Built {
                method: Method::GET,
                path: "/monitors/firings/summary",
                handler: monitors::summarize_all_firings,
                declares: scoped(Scope::MonitorsRead, None, &[(200, "MonitorFiringSummary")]),
            },
            Built {
                method: Method::POST,
                path: "/monitors/",
                handler: monitors::create_monitor,
                declares: scoped(
                    Scope::MonitorsWrite,
                    Some("MonitorCreate"),
                    &[(201, "Monitor")],
                ),
            },
            Built {
                method: Method::GET,
                path: "/monitors/templates",
                handler: monitors::list_templates,
                declares: scoped(
                    Scope::MonitorsRead,
                    None,
                    &[(200, "MonitorTemplatesResponse")],
                ),
            },
            Built {
                method: Method::GET,
                path: "/monitors/presets",
                handler: monitors::list_presets,
                declares: admin(None, &[(200, "MonitorPresetsResponse")]),
            },
            Built {
                method: Method::POST,
                path: "/monitors/presets/expand",
                handler: monitors::expand_preset,
                declares: admin(
                    Some("MonitorPresetExpandRequest"),
                    &[(200, "ConditionSourceConfig")],
                ),
            },
            Built {
                method: Method::POST,
                path: "/monitors/preview",
                handler: monitors_history::preview_monitor,
                declares: scoped(
                    Scope::MonitorsRead,
                    Some("MonitorPreviewRequest"),
                    &[(200, "MonitorPreviewResult")],
                ),
            },
            Built {
                method: Method::GET,
                path: "/monitors/{monitor_id}/timeseries",
                handler: monitors_history::monitor_timeseries,
                declares: scoped(
                    Scope::MonitorsRead,
                    None,
                    &[(200, "MonitorTimeseriesResult")],
                ),
            },
            Built {
                method: Method::GET,
                path: "/monitors/{monitor_id}",
                handler: monitors::get_monitor,
                declares: scoped(Scope::MonitorsRead, None, &[(200, "Monitor")]),
            },
            Built {
                method: Method::PUT,
                path: "/monitors/{monitor_id}",
                handler: monitors::update_monitor,
                declares: scoped(
                    Scope::MonitorsWrite,
                    Some("MonitorUpdate"),
                    &[(200, "Monitor")],
                ),
            },
            Built {
                method: Method::DELETE,
                path: "/monitors/{monitor_id}",
                handler: monitors::delete_monitor,
                declares: admin(None, &[]),
            },
            Built {
                method: Method::POST,
                path: "/monitors/{monitor_id}/silence",
                handler: monitors::silence_monitor,
                declares: admin(Some("SilenceMonitorRequest"), &[(200, "MonitorSilence")]),
            },
            Built {
                method: Method::DELETE,
                path: "/monitors/{monitor_id}/silence",
                handler: monitors::unsilence_monitor,
                declares: admin(None, &[]),
            },
            Built {
                method: Method::POST,
                path: "/monitors/{monitor_id}/firings/{firing_id}/resolve",
                handler: monitors::resolve_firing,
                declares: admin(Some("ResolveFiringRequest"), &[(200, "MonitorFiring")]),
            },
            Built {
                method: Method::POST,
                path: "/monitors/{monitor_id}/firings/{firing_id}/redispatch",
                handler: monitors::redispatch_firing,
                declares: admin(Some("RedispatchFiringRequest"), &[(200, "MonitorFiring")]),
            },
            Built {
                method: Method::GET,
                path: "/monitors/{monitor_id}/firings",
                handler: monitors::list_monitor_firings,
                declares: scoped(
                    Scope::MonitorsRead,
                    None,
                    &[(200, "MonitorFiringsListResponse")],
                ),
            },
            Built {
                method: Method::GET,
                path: "/monitors/{monitor_id}/firings/{firing_id}",
                handler: monitors_firing_detail::get_firing,
                declares: scoped(Scope::MonitorsRead, None, &[(200, "MonitorFiringDetail")]),
            },
            Built {
                method: Method::GET,
                path: "/notification-groups/",
                handler: notification_groups::list_groups,
                declares: admin(None, &[(200, "NotificationGroupListResponse")]),
            },
            Built {
                method: Method::POST,
                path: "/notification-groups/",
                handler: notification_groups::create_group,
                declares: admin(
                    Some("NotificationGroupCreate"),
                    &[(201, "NotificationGroup")],
                ),
            },
            Built {
                method: Method::GET,
                path: "/notification-groups/{group_id}",
                handler: notification_groups::get_group,
                declares: admin(None, &[(200, "NotificationGroup")]),
            },
            Built {
                method: Method::GET,
                path: "/notification-groups/{group_id}/monitors",
                handler: notification_groups::list_group_monitors,
                declares: admin(None, &[(200, "NotificationGroupMonitors")]),
            },
            Built {
                method: Method::PATCH,
                path: "/notification-groups/{group_id}",
                handler: notification_groups::update_group,
                declares: admin(
                    Some("NotificationGroupUpdate"),
                    &[(200, "NotificationGroup")],
                ),
            },
            Built {
                method: Method::DELETE,
                path: "/notification-groups/{group_id}",
                handler: notification_groups::delete_group,
                declares: admin(None, &[]),
            },
            Built {
                method: Method::POST,
                path: "/notification-groups/{group_id}/move-and-delete",
                handler: notification_groups::move_and_delete_group,
                declares: admin(
                    Some("NotificationGroupMoveAndDelete"),
                    &[(200, "NotificationGroupMoveAndDeleteResult")],
                ),
            },
            Built {
                method: Method::POST,
                path: "/notification-groups/{group_id}/test",
                handler: notification_group_test::test_group,
                declares: admin(None, &[(200, "NotificationGroupTestResponse")]),
            },
            Built {
                method: Method::GET,
                path: "/telemetry/services",
                handler: telemetry::list_services,
                declares: scoped(
                    Scope::TelemetryRead,
                    None,
                    &[(200, "TelemetryServicesResponse")],
                ),
            },
            Built {
                method: Method::POST,
                path: "/telemetry/query",
                handler: telemetry_query::query_telemetry,
                declares: scoped(
                    Scope::TelemetryRead,
                    Some("TelemetryQueryRequest"),
                    &[(200, "TelemetryQueryResponse")],
                ),
            },
            Built {
                method: Method::GET,
                path: "/telemetry/describe",
                handler: telemetry_catalog::describe_telemetry,
                declares: scoped(
                    Scope::TelemetryRead,
                    None,
                    &[(200, "TelemetryDescribeResponse")],
                ),
            },
            Built {
                method: Method::POST,
                path: "/telemetry/metric-labels",
                handler: telemetry_catalog::read_metric_labels,
                declares: scoped(
                    Scope::TelemetryRead,
                    Some("TelemetryMetricLabelsRequest"),
                    &[(200, "TelemetryMetricLabelsResponse")],
                ),
            },
            Built {
                method: Method::GET,
                path: "/telemetry/guide",
                handler: telemetry::get_guide,
                declares: scoped(
                    Scope::TelemetryRead,
                    None,
                    &[(200, "TelemetryGuideResponse")],
                ),
            },
            Built {
                method: Method::GET,
                path: "/telemetry/sessions/filter-options",
                handler: telemetry::get_session_filter_options,
                declares: admin(None, &[(200, "TelemetryFilterOptionsResponse")]),
            },
            Built {
                method: Method::GET,
                path: "/me",
                handler: me::get_me,
                declares: Declares {
                    credential: Credential::AnyKey,
                    body: None,
                    responses: &[(200, "MeResponse")],
                },
            },
            Built {
                method: Method::POST,
                path: LATEST_EVALUATIONS,
                handler: monitor_evaluations::query_latest,
                declares: Declares {
                    credential: Credential::Scope(Scope::MonitorsRead),
                    body: Some("MonitorEvaluationQuery"),
                    responses: &[(200, "MonitorEvaluationQueryResult")],
                },
            },
            Built {
                method: Method::GET,
                path: "/dashboards",
                handler: dashboards::list,
                declares: read_dashboards(&[(200, "DashboardList")]),
            },
            Built {
                method: Method::POST,
                path: "/dashboards",
                handler: dashboards::create,
                declares: write_dashboards(
                    Some("CreateDashboardRequest"),
                    &[(201, "DashboardSaveResult"), (200, "DashboardSaveResult")],
                ),
            },
            Built {
                method: Method::GET,
                path: "/dashboards/{dashboard_id}",
                handler: dashboards::get,
                declares: read_dashboards(&[(200, "DashboardDetail")]),
            },
            Built {
                method: Method::PUT,
                path: "/dashboards/{dashboard_id}",
                handler: dashboards::update,
                declares: write_dashboards(Some("UpdateDashboardRequest"), saved),
            },
            Built {
                method: Method::PUT,
                path: "/dashboards/{dashboard_id}/panels/{panel_id}",
                handler: dashboards::update_panel,
                declares: write_dashboards(Some("UpdateDashboardPanelRequest"), saved),
            },
            Built {
                method: Method::GET,
                path: "/dashboards/{dashboard_id}/versions",
                handler: dashboards::versions,
                declares: read_dashboards(&[(200, "DashboardVersionList")]),
            },
            Built {
                method: Method::GET,
                path: "/dashboards/{dashboard_id}/versions/{version}",
                handler: dashboards::get_version,
                declares: read_dashboards(&[(200, "DashboardDetail")]),
            },
            Built {
                method: Method::GET,
                path: "/dashboards/{dashboard_id}/diff",
                handler: dashboards::diff,
                declares: read_dashboards(&[(200, "DashboardDiff")]),
            },
            Built {
                method: Method::POST,
                path: "/dashboards/{dashboard_id}/versions/{version}/restore",
                handler: dashboards::restore_version,
                declares: write_dashboards(Some("RestoreDashboardVersionRequest"), saved),
            },
            Built {
                method: Method::PUT,
                path: "/dashboards/{dashboard_id}/visibility",
                handler: dashboards::set_visibility,
                declares: admin(
                    Some("UpdateDashboardVisibilityRequest"),
                    &[(200, "DashboardDetail")],
                ),
            },
            Built {
                method: Method::DELETE,
                path: "/dashboards/{dashboard_id}",
                handler: dashboards::delete,
                declares: admin(None, &[(200, "DashboardSummary")]),
            },
            Built {
                method: Method::POST,
                path: "/dashboards/{dashboard_id}/restore",
                handler: dashboards::restore,
                declares: admin(None, &[(200, "DashboardSummary")]),
            },
            Built {
                method: Method::GET,
                path: "/dashboard-home",
                handler: dashboards::get_home,
                declares: admin(None, &[(200, "DashboardHome")]),
            },
            Built {
                method: Method::PUT,
                path: "/dashboard-home",
                handler: dashboards::set_home,
                declares: admin(Some("SetDashboardHomeRequest"), &[(200, "DashboardHome")]),
            },
            Built {
                method: Method::GET,
                path: "/dashboard-folders",
                handler: dashboards::list_folders,
                declares: admin(None, &[(200, "DashboardFolderList")]),
            },
            Built {
                method: Method::GET,
                path: DASHBOARD_SCHEMA,
                handler: dashboards::get_schema,
                declares: read_dashboards(&[(200, "DashboardSchemaResponse")]),
            },
        ];
        built.extend(slos::routes());
        built.extend(account_routes());
        built.extend(metric_scrape::routes());
        built.extend(synthetic_monitors::routes());
        built.extend(saved_query_routes());
        built
    })
}

/// Explore's saved queries ([`crate::saved_queries`]): a signed-in person's only.
fn saved_query_routes() -> Vec<Built> {
    use crate::saved_queries::routes::handlers as saved;
    let person = |body, responses| Declares {
        credential: Credential::Person,
        body,
        responses,
    };
    vec![
        Built {
            method: Method::GET,
            path: "/explore/saved-queries",
            handler: saved::list,
            declares: person(None, &[(200, "SavedQueryList")]),
        },
        Built {
            method: Method::POST,
            path: "/explore/saved-queries",
            handler: saved::create,
            declares: person(Some("SavedQueryCreate"), &[(201, "SavedQuery")]),
        },
        Built {
            method: Method::PATCH,
            path: "/explore/saved-queries/{query_id}",
            handler: saved::update,
            declares: person(Some("SavedQueryUpdate"), &[(200, "SavedQuery")]),
        },
        Built {
            method: Method::DELETE,
            path: "/explore/saved-queries/{query_id}",
            handler: saved::delete,
            declares: person(None, &[]),
        },
    ]
}

/// The routes of accounts ([`crate::accounts`]). Their validation errors never repeat the input.
fn account_routes() -> Vec<Built> {
    use crate::accounts::device;
    use crate::accounts::routes as accounts;
    let declares = |credential, body, responses| Declares {
        credential,
        body,
        responses,
    };
    vec![
        Built {
            method: Method::GET,
            path: "/auth/state",
            handler: |ctx| accounts::input_free(accounts::get_state(ctx)),
            declares: declares(Credential::None, None, &[(200, "AuthState")]),
        },
        Built {
            method: Method::POST,
            path: "/auth/setup",
            handler: |ctx| accounts::input_free(accounts::setup(ctx)),
            declares: declares(
                Credential::Admin,
                Some("SetupRequest"),
                &[(201, "SessionResponse")],
            ),
        },
        Built {
            method: Method::POST,
            path: "/auth/sign-in",
            handler: |ctx| accounts::input_free(accounts::sign_in(ctx)),
            declares: declares(
                Credential::None,
                Some("SignInRequest"),
                &[(200, "SessionResponse")],
            ),
        },
        Built {
            method: Method::POST,
            path: "/auth/sign-out",
            handler: |ctx| accounts::input_free(accounts::sign_out(ctx)),
            declares: declares(Credential::Person, None, &[(200, "SignOutResponse")]),
        },
        Built {
            method: Method::GET,
            path: "/auth/session",
            handler: |ctx| accounts::input_free(accounts::get_session(ctx)),
            declares: declares(Credential::Person, None, &[(200, "SessionResponse")]),
        },
        Built {
            method: Method::POST,
            path: "/auth/password",
            handler: |ctx| accounts::input_free(accounts::change_password(ctx)),
            declares: declares(
                Credential::Person,
                Some("ChangePasswordRequest"),
                &[(200, "ChangePasswordResponse")],
            ),
        },
        Built {
            method: Method::POST,
            path: "/auth/links/accept",
            handler: |ctx| accounts::input_free(accounts::accept_link(ctx)),
            declares: declares(
                Credential::None,
                Some("AcceptLinkRequest"),
                &[(200, "SessionResponse")],
            ),
        },
        Built {
            method: Method::GET,
            path: "/members",
            handler: accounts::list_members,
            declares: declares(
                Credential::PersonOrAdmin,
                None,
                &[(200, "WorkspaceMemberList")],
            ),
        },
        Built {
            method: Method::POST,
            path: "/members/invitations",
            handler: accounts::invite,
            declares: declares(
                Credential::Admin,
                Some("InviteMemberRequest"),
                &[(201, "MemberInvitation")],
            ),
        },
        Built {
            method: Method::GET,
            path: "/members/invitations",
            handler: accounts::list_invitations,
            declares: declares(Credential::Admin, None, &[(200, "MemberInvitationList")]),
        },
        Built {
            method: Method::DELETE,
            path: "/members/invitations/{invitation_id}",
            handler: accounts::revoke_invitation,
            declares: declares(Credential::Admin, None, &[(200, "MemberInvitation")]),
        },
        Built {
            method: Method::PATCH,
            path: "/members/{user_id}",
            handler: accounts::set_role,
            declares: declares(
                Credential::Admin,
                Some("UpdateMemberRoleRequest"),
                &[(200, "WorkspaceMember")],
            ),
        },
        Built {
            method: Method::DELETE,
            path: "/members/{user_id}",
            handler: accounts::remove_member,
            declares: declares(Credential::Admin, None, &[(200, "RemovedMember")]),
        },
        Built {
            method: Method::POST,
            path: "/members/{user_id}/password-reset",
            handler: accounts::password_reset,
            declares: declares(Credential::Admin, None, &[(201, "MemberInvitation")]),
        },
        Built {
            method: Method::POST,
            path: "/oauth/device/authorize",
            handler: device::authorize,
            declares: declares(Credential::None, None, &[(200, "DeviceAuthorization")]),
        },
        Built {
            method: Method::POST,
            path: "/oauth/token",
            handler: device::token,
            declares: declares(Credential::None, None, &[(200, "DeviceTokenResponse")]),
        },
        Built {
            method: Method::POST,
            path: "/oauth/device/verify",
            handler: |ctx| accounts::input_free(device::verify(ctx)),
            declares: declares(
                Credential::Person,
                Some("DeviceVerificationRequest"),
                &[(200, "DeviceVerification")],
            ),
        },
        Built {
            method: Method::POST,
            path: "/oauth/device/approve",
            handler: |ctx| accounts::input_free(device::approve(ctx)),
            declares: declares(
                Credential::Person,
                Some("DeviceApprovalRequest"),
                &[(200, "DeviceApprovalResult")],
            ),
        },
    ]
}

/// The server's own routes, tried before the contract's: none takes a key.
pub(crate) fn own() -> Vec<(Method, &'static str, Handler)> {
    vec![
        (Method::GET, "/", health::banner),
        (Method::GET, "/api", health::banner),
        (Method::GET, "/healthz", health::live),
        (Method::GET, "/readyz", health::ready),
        (Method::GET, "/api/openapi.json", health::openapi),
        (
            Method::GET,
            "/.well-known/oauth-authorization-server",
            crate::accounts::device::metadata,
        ),
    ]
}

/// The latest-evaluation read's path.
const LATEST_EVALUATIONS: &str = "/monitors/evaluations/latest/query";
/// The dashboard schema's path.
const DASHBOARD_SCHEMA: &str = "/dashboard-schema";

/// The largest body a route reads, where it is smaller than the server's.
pub(crate) fn body_limit(path: &str) -> Option<usize> {
    (path == LATEST_EVALUATIONS).then_some(monitor_evaluations::MAX_REQUEST_BYTES)
}

/// A header a route puts on every answer, its refusals of the key included.
pub(crate) fn route_header(
    method: &Method,
    template: &str,
) -> Option<(http::HeaderName, http::HeaderValue)> {
    let private = match template.strip_prefix("/api")? {
        LATEST_EVALUATIONS => *method == Method::POST,
        DASHBOARD_SCHEMA => true,
        _ => false,
    };
    private.then(monitor_evaluations::cache_header)
}

/// The answer to a body that is not JSON: on a route whose body carries secrets, without the
/// input, as the hosted API answers there.
pub(crate) fn body_error(path: &str, error: crate::error::ApiError) -> axum::response::Response {
    use axum::response::IntoResponse;
    // The Observation routes and the routes that take a password never repeat the input.
    if observations::input_free_validation(path) || crate::accounts::routes::takes_secrets(path) {
        return crate::observations::request::input_free_error(error);
    }
    if path == LATEST_EVALUATIONS {
        return monitor_evaluations::body_error(error);
    }
    // A synthetic monitor's body can hold a header's value.
    if synthetic_monitors::input_free_validation(path) {
        if let crate::error::Detail::Validation(issues) = &error.detail {
            return crate::error::json_response(
                error.status,
                &monitors_receivers::input_free(issues, &[], &[]),
            );
        }
    }
    let known = notification_groups::takes_secrets(path).or_else(|| monitors::takes_secrets(path));
    match (&error.detail, known) {
        (crate::error::Detail::Validation(issues), Some(known)) => crate::error::json_response(
            error.status,
            &monitors_receivers::input_free(issues, &known, &[]),
        ),
        _ => error.into_response(),
    }
}

/// The scope list of an API key request, for validation messages: every scope this server knows.
pub(crate) fn scope_names() -> Vec<&'static str> {
    Scope::names()
}
