//! A query document's range anchored to a deployment:
//! `[deployed at - before, deployed at + after)` around one of the recorded deployments its run
//! reads, cut at the evaluation time.
//!
//! The deployment is looked up by the caller (a query run asks for it with a step of its own); this
//! module decides the window from the answer, with Python's texts for every refusal.

use crate::compile::spans::Span;
use crate::contract::{DeploymentRef, QueryDoc};
use crate::errors::{ConditionError, Fail};
use crate::json::{object, Json};
use crate::paging::{cursor_moved, paged_query, Anchor};
use crate::pyfmt::str_repr;
use crate::scope::Words;
use crate::time::Timestamp;

/// `deployment_range.UNAVAILABLE`: the refusal of a deployment range where no lookup is passed.
pub fn unavailable() -> ConditionError {
    ConditionError::new(
        "range.deployment: a range anchored to a deployment is resolved only for a query run through query_struct_telemetry or probe_condition (the REST API, the CLI and MCP)",
        "use `last`, or `start` and `end`, here",
    )
}

/// `deployment_range.DEPLOYMENTS_UNAVAILABLE`.
pub const DEPLOYMENTS_UNAVAILABLE: &str = "deployments unavailable: ";

/// A recorded deployment, as the lookup answers it (`interfaces.RangeDeployment`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RangeDeployment {
    pub id: String,
    /// `owner/name`.
    pub repository: String,
    pub environment: String,
    pub sha: String,
    pub status: String,
    pub deployed_at: Timestamp,
}

/// `deployment_range.AnchoredRange`: what a deployment range resolved to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AnchoredRange {
    pub deployment: RangeDeployment,
    pub start: Timestamp,
    pub end: Timestamp,
    /// The evaluation time ended the range.
    pub clamped: bool,
    pub note: Option<String>,
}

impl AnchoredRange {
    /// `AnchoredRange.span`: `[start, end)`.
    pub fn span(&self) -> Span {
        Span::absolute(self.start, self.end)
    }

    /// `AnchoredRange.anchor`: what a cursor of this range carries.
    pub fn anchor(&self) -> Anchor {
        Anchor {
            id: self.deployment.id.clone(),
            deployed_at: self.deployment.deployed_at,
        }
    }

    /// `AnchoredRange.as_json`: the answer's `range`.
    pub fn as_json(&self) -> Json {
        let d = &self.deployment;
        let mut items: Vec<(&str, Json)> = vec![
            ("start", Json::Str(self.start.iso_us())),
            ("end", Json::Str(self.end.iso_us())),
            (
                "deployment",
                object(vec![
                    ("id", Json::Str(d.id.clone())),
                    ("repository", Json::Str(d.repository.clone())),
                    ("environment", Json::Str(d.environment.clone())),
                    ("sha", Json::Str(d.sha.clone())),
                    ("status", Json::Str(d.status.clone())),
                    ("deployedAt", Json::Str(d.deployed_at.iso_us())),
                ]),
            ),
            ("clamped", Json::Bool(self.clamped)),
        ];
        if let Some(note) = &self.note {
            items.push(("note", Json::Str(note.clone())));
        }
        object(items)
    }
}

/// `deployment_range.not_found`: the one answer for a deployment the data's place doesn't have, in
/// `words`.
pub fn not_found(r: &DeploymentRef, words: &Words) -> ConditionError {
    if let Some(id) = &r.id {
        return ConditionError::new(
            format!(
                "range.deployment: no deployment {} in this {}",
                str_repr(id),
                words.place
            ),
            "use the id of one of its deployments (list_deployments; `struct deploys list`; GET /api/deployments)",
        );
    }
    let nth = r.nth.unwrap_or(1);
    let which = if nth == 1 {
        "no successful deployment".to_string()
    } else {
        format!("fewer than {nth} successful deployments")
    };
    ConditionError::new(
        format!(
            "range.deployment: this {} has {which} of {} to {}",
            words.place,
            r.repository.as_deref().unwrap_or("None"),
            r.environment.as_deref().unwrap_or("None")
        ),
        format!(
            "check the repository (owner/name) and the environment, as recorded, with list_deployments (`struct deploys list --status success`){}",
            if nth == 1 { "" } else { ", or use a smaller `nth`" }
        ),
    )
}

/// What `anchor_range` asks the lookup for: the document's reference, or a cursor's deployment by id.
pub fn lookup_ask(doc: &QueryDoc, pinned: Option<&Anchor>) -> Option<DeploymentRef> {
    let reference = doc.range.deployment.as_ref()?;
    Some(match pinned {
        Some(a) => DeploymentRef {
            id: Some(a.id.clone()),
            repository: None,
            environment: None,
            nth: None,
        },
        None => reference.clone(),
    })
}

/// `datetime.isoformat()` of an aware UTC time: `2026-10-28T10:05:00+00:00`, `.ffffff` when needed.
fn isoformat(t: Timestamp) -> String {
    t.isoformat()
}

/// `deployment_range.anchor_range` after the lookup answered `found` (None: no such deployment) for a
/// document whose range names a deployment, at `t`, with the cursor's anchor `pinned`; texts in
/// `words`.
pub fn anchor_found(
    doc: &QueryDoc,
    t: Timestamp,
    found: Option<RangeDeployment>,
    pinned: Option<&Anchor>,
    words: &Words,
) -> Result<AnchoredRange, Fail> {
    let range = &doc.range;
    let Some(reference) = &range.deployment else {
        return Err(Fail::Refused(crate::errors::Refusal::invalid(
            "the range names no deployment",
        )));
    };
    let name = paged_query(doc).map(|q| q.name.clone()).unwrap_or_default();
    let found = match (found, pinned) {
        (None, Some(p)) => {
            return Err(ConditionError::new(
                format!(
                    "range.deployment: the cursor on query {} reads deployment {}, which isn't one of this {}'s",
                    str_repr(&name),
                    str_repr(&p.id),
                    words.place
                ),
                "remove `cursor` to read from the first row",
            )
            .into())
        }
        (None, None) => return Err(not_found(reference, words).into()),
        (Some(found), _) => found,
    };
    let deployed_at = found.deployed_at;
    if pinned.is_some_and(|p| p.deployed_at != deployed_at) {
        return Err(cursor_moved(&name).into());
    }
    let before = range.before.as_ref().map_or(0, |d| d.seconds());
    let after = range.after.as_ref().map_or(0, |d| d.seconds());
    let at = deployed_at.min(t);
    let readable_from = Timestamp::from_unix_micros(0);
    let start = at.minus_seconds(before);
    let end = at.minus_seconds(-after).map(|e| e.min(t));
    let (Some(start), Some(end)) = (start, end) else {
        return Err(too_early(&found, deployed_at).into());
    };
    if readable_from.is_some_and(|r| start < r) {
        return Err(too_early(&found, deployed_at).into());
    }
    let after_text = range.after.as_ref().map_or("None", |d| d.text());
    let note = if deployed_at > t {
        Some(format!(
            "deployment {} is stamped {}, after the evaluation time {}, so the range is anchored at the evaluation time",
            found.id,
            deployed_at.iso_us(),
            t.iso_us()
        ))
    } else if at.minus_seconds(-after).is_some_and(|e| e > t) {
        Some(format!(
            "`after` ({after_text}) from the deployment at {} reaches past the evaluation time, so the range ends at {}",
            deployed_at.iso_us(),
            t.iso_us()
        ))
    } else {
        None
    };
    if end <= start {
        return Err(ConditionError::new(
            format!(
                "range.after: deployment {} at {} is not before the evaluation time {}, so the time after it holds nothing to read yet",
                found.id,
                deployed_at.iso_us(),
                t.iso_us()
            ),
            "read `before` it, or run the document again later",
        )
        .into());
    }
    Ok(AnchoredRange {
        clamped: note.is_some(),
        note,
        deployment: found,
        start,
        end,
    })
}

fn too_early(found: &RangeDeployment, deployed_at: Timestamp) -> ConditionError {
    ConditionError::new(
        format!(
            "range.deployment: deployment {} is stamped {}, so the time around it is before any time Struct can read",
            found.id,
            isoformat(deployed_at)
        ),
        "check the deployment's recorded time with list_deployments, or use `start` and `end`",
    )
}

/// `QueryFailed` of a lookup that raised `class`, in `words`.
pub fn lookup_failed(class: &str, words: &Words) -> Fail {
    Fail::QueryFailed(format!(
        "{DEPLOYMENTS_UNAVAILABLE}the {}'s deployments couldn't be read ({class}); try again",
        words.place
    ))
}
