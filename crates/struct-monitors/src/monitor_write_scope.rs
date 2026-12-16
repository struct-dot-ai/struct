//! Track the write fence, delivery rows and committed page and all-clear logs for one check. The
//! first refusal immediately blocks later writes. [`owed_missing`] detects commits missing a
//! required delivery row.

use crate::model::{
    Firing, TransitionResult, DELIVERY_ACTION_FIRING, DELIVERY_ACTION_RESOLVED, STATE_FIRING,
    STATE_UNHEALTHY,
};
use crate::store::{Fence, FenceRefusal, Owed, PagePending};

/// `pages(firing)`: receivers are paged about it, so its close is an all-clear.
pub fn pages(firing: &Firing) -> bool {
    firing.state == STATE_FIRING || firing.state == STATE_UNHEALTHY
}

/// `opened_page(firing)`: inserting it opens a page.
pub fn opened_page(firing: &Firing) -> bool {
    pages(firing) && firing.ended_at.is_none()
}

/// `CommittedTransition`: a page or all-clear one of the check's transactions committed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommittedTransition {
    pub firing_id: String,
    pub action: String,
    pub delivery_id: Option<String>,
}

/// `EvaluatorCheckWrites`.
#[derive(Clone, Debug, PartialEq)]
pub struct CheckWrites {
    pub fence: Fence,
    /// Rows written in the transitions' own transactions, handed over after the write-back.
    pub delivery_ids: Vec<String>,
    /// The commit lines, in commit order.
    pub committed: Vec<CommittedTransition>,
    /// The pages and all-clears that committed owing a delivery row they didn't write, in commit order
    /// ([`owed_missing`]; never a delivery id).
    pub owed_missing: Vec<CommittedTransition>,
    /// The first refusal: every later write is refused without asking.
    pub refusal: Option<FenceRefusal>,
    pub fenced_writes: u32,
    /// When ([`crate::host::Host::monotonic`]) the check first gave up a write
    /// phase's try to wait for a page ([`crate::store::MonitorStore::page_pending`]).
    pub page_wait_began: Option<f64>,
    /// The check waits for no more pages: its bound passed
    /// ([`crate::host::Host::page_wait_until`]), its lease was found lost, or the process ended the wait
    /// ([`crate::host::Host::page_wait_cut`]). It commits its recoveries without waiting again.
    pub page_wait_over: bool,
    /// The page the check last read unattempted or being sent, named in its line
    /// if the bound comes before the store can say more.
    pub page_last_seen: Option<PagePending>,
    /// Until when ([`crate::host::Host::monotonic`]) the check's page reads past
    /// the wait's bound may run: one second from the first
    /// ([`crate::monitor_evaluation_service::PAST_BOUND_PAGE_READ_SECONDS`]), shared by every
    /// recovering group's.
    pub page_reads_past_bound_until: Option<f64>,
    /// The closes a try given up for a page had already committed, counted when it
    /// was given up. The next try finds those firings closed and makes no transition of them, so they
    /// are kept here and put among the transitions of the try that completes.
    pub carried: Vec<TransitionResult>,
}

impl CheckWrites {
    pub fn new(fence: Fence) -> CheckWrites {
        CheckWrites {
            fence,
            delivery_ids: Vec::new(),
            committed: Vec::new(),
            owed_missing: Vec::new(),
            refusal: None,
            fenced_writes: 0,
            page_wait_began: None,
            page_wait_over: false,
            page_last_seen: None,
            page_reads_past_bound_until: None,
            carried: Vec::new(),
        }
    }

    /// After a writer committed: keep its rows and its commit lines (`owe_delivery`), and the row it
    /// owed but didn't write, if any ([`owed_missing`]; `row_owed` is the store's
    /// [`crate::store::Committed::row_owed`]).
    pub fn settle(&mut self, firing_id: &str, owed: &Owed, row_owed: bool, written: &[String]) {
        self.fenced_writes += 1;
        self.delivery_ids.extend(written.iter().cloned());
        self.committed
            .extend(commit_lines(firing_id, owed, written));
        if let Some(action) = owed_missing(owed, row_owed, written) {
            self.owed_missing.push(CommittedTransition {
                firing_id: firing_id.to_string(),
                action: action.to_string(),
                delivery_id: None,
            });
        }
    }
}

/// The commit lines one committed transaction makes: one per row it wrote, or the transition's own
/// line with `delivery=none` when it is a page or all-clear and wrote no row.
pub fn commit_lines(firing_id: &str, owed: &Owed, written: &[String]) -> Vec<CommittedTransition> {
    let (action, transition) = match owed {
        Owed::Nothing => return Vec::new(),
        Owed::Page { .. } => (DELIVERY_ACTION_FIRING, Some(DELIVERY_ACTION_FIRING)),
        Owed::Resolution { all_clear, .. } => (
            DELIVERY_ACTION_RESOLVED,
            all_clear.then_some(DELIVERY_ACTION_RESOLVED),
        ),
        Owed::AllClearLine => (DELIVERY_ACTION_RESOLVED, Some(DELIVERY_ACTION_RESOLVED)),
    };
    if !written.is_empty() {
        return written
            .iter()
            .map(|id| CommittedTransition {
                firing_id: firing_id.to_string(),
                action: action.to_string(),
                delivery_id: Some(id.clone()),
            })
            .collect();
    }
    transition
        .map(|t| CommittedTransition {
            firing_id: firing_id.to_string(),
            action: t.to_string(),
            delivery_id: None,
        })
        .into_iter()
        .collect()
}

/// Return the action of a required delivery row missing from a committed transaction. A row is
/// due for an unsilenced page with an ID or a close whose
/// all-clear the store's query found owed in its transaction (`row_owed`: a receiver was paged for the
/// firing, or a page of it is still queued). The row commits with its transition, and each of these is
/// the first offer of its row: the transaction inserted the firing, flipped it from pending or closed it
/// while open, which commits once, so `uq_monitor_delivery_firing_action` holds no row to refuse it
/// with. A commit that writes no row on purpose is never this (a silenced page, an all-clear nobody was
/// paged for, a close that owes only its line), and the last write-back's offers aren't judged: each
/// is a re-offer that the unique index, or a repeat's gate, may rightly turn into nothing
/// (`offered_deliveries`).
pub fn owed_missing(owed: &Owed, row_owed: bool, written: &[String]) -> Option<&'static str> {
    if !written.is_empty() {
        return None;
    }
    match owed {
        Owed::Page {
            delivery_id: Some(_),
        } => Some(DELIVERY_ACTION_FIRING),
        Owed::Resolution { .. } if row_owed => Some(DELIVERY_ACTION_RESOLVED),
        Owed::Page { delivery_id: None }
        | Owed::Resolution { .. }
        | Owed::AllClearLine
        | Owed::Nothing => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_page_owing_no_row_still_has_its_line_and_a_written_row_one_line() {
        let silenced = Owed::Page { delivery_id: None };
        assert_eq!(
            commit_lines("f1", &silenced, &[]),
            vec![CommittedTransition {
                firing_id: "f1".into(),
                action: DELIVERY_ACTION_FIRING.into(),
                delivery_id: None
            }]
        );
        let owed = Owed::Resolution {
            delivery_id: "d1".into(),
            all_clear: false,
        };
        assert_eq!(commit_lines("f1", &owed, &["d1".into()]).len(), 1);
        // A pending firing's close: nothing.
        assert!(commit_lines("f1", &owed, &[]).is_empty());
        assert_eq!(commit_lines("f1", &Owed::AllClearLine, &[]).len(), 1);
        assert!(commit_lines("f1", &Owed::Nothing, &[]).is_empty());
    }

    #[test]
    fn only_a_row_owed_and_not_written_trips_the_tripwire() {
        let page = Owed::Page {
            delivery_id: Some("d1".into()),
        };
        // The check minted the page's id: owed, whatever the store says.
        assert_eq!(
            owed_missing(&page, false, &[]),
            Some(DELIVERY_ACTION_FIRING)
        );
        assert_eq!(owed_missing(&page, true, &["d1".into()]), None);
        // A silenced page owes no row.
        let silenced = Owed::Page { delivery_id: None };
        assert_eq!(owed_missing(&silenced, false, &[]), None);
        let close = Owed::Resolution {
            delivery_id: "d2".into(),
            all_clear: true,
        };
        // The close's own query found the all-clear owed, and its insert came back empty.
        assert_eq!(
            owed_missing(&close, true, &[]),
            Some(DELIVERY_ACTION_RESOLVED)
        );
        // An all-clear nobody was paged for.
        assert_eq!(owed_missing(&close, false, &[]), None);
        assert_eq!(owed_missing(&close, true, &["d2".into()]), None);
        assert_eq!(owed_missing(&Owed::AllClearLine, false, &[]), None);
        assert_eq!(owed_missing(&Owed::Nothing, false, &[]), None);

        let mut writes = CheckWrites::new(Fence {
            monitor_id: "m1".into(),
            token: "tok".into(),
            pipeline: "evaluator_rust".into(),
        });
        writes.settle("f1", &page, true, &[]);
        writes.settle("f2", &close, false, &[]);
        writes.settle("f3", &silenced, false, &[]);
        assert_eq!(
            writes.owed_missing,
            vec![CommittedTransition {
                firing_id: "f1".into(),
                action: DELIVERY_ACTION_FIRING.into(),
                delivery_id: None
            }]
        );
        // Each still has its commit line, saying delivery=none.
        assert_eq!(writes.committed.len(), 3);
        assert!(writes.committed.iter().all(|t| t.delivery_id.is_none()));
    }
}
