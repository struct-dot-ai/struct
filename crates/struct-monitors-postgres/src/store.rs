use crate::catalog::{Argument, Catalog, Statement};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Slot {
    Key,
    Owner,
    Monitor,
    Token,
    Id,
    Firing,
    Action,
    Status,
    Attempts,
    Receivers,
    Interval,
    Due,
    Evaluated,
    Horizon,
    Delay,
    CheckAt,
}

pub struct Plan<'a> {
    statement: &'a Statement,
    slots: &'static [(usize, Slot)],
}

impl<'a> Plan<'a> {
    pub fn statement(&self) -> &'a Statement {
        self.statement
    }

    pub fn bind<'b>(
        &self,
        mut supply: impl FnMut(Slot) -> Result<Argument<'b>, String>,
    ) -> Result<Vec<Argument<'b>>, String> {
        let mut callers = Vec::with_capacity(self.slots.len());
        for &(position, slot) in self.slots {
            callers.push((position, supply(slot)?));
        }
        self.statement.bind(&callers)
    }
}

pub fn plan<'a>(catalog: &'a Catalog, name: &str) -> Result<Plan<'a>, &'static str> {
    use Slot::*;
    let slots: &'static [(usize, Slot)] = match name {
        "write_guard_lock" => &[(1, Key)],
        "fence" => &[(1, Owner), (2, Monitor), (3, Token)],
        "insert_delivery" => &[
            (1, Id),
            (2, Monitor),
            (3, Firing),
            (4, Action),
            (5, Status),
            (6, Attempts),
            (7, Owner),
        ],
        "insert_delivery_repeat" => &[
            (1, Id),
            (2, Owner),
            (3, Monitor),
            (4, Firing),
            (5, Action),
            (6, Status),
            (7, Attempts),
        ],
        "insert_delivery_repeat_receivers" => &[
            (1, Id),
            (2, Owner),
            (3, Monitor),
            (4, Firing),
            (5, Action),
            (6, Status),
            (7, Attempts),
            (10, Receivers),
        ],
        "insert_delivery_repeat_interval" => &[
            (1, Id),
            (2, Owner),
            (3, Monitor),
            (4, Firing),
            (5, Action),
            (6, Status),
            (7, Attempts),
            (10, Receivers),
            (17, Interval),
        ],
        "release" => &[(4, Monitor), (5, Token)],
        "write_back_completed" | "write_back_completed_retry" => {
            &[(1, Due), (11, Evaluated), (16, Monitor), (17, Token)]
        }
        "write_back_completed_horizon" | "write_back_completed_retry_horizon" => &[
            (1, Due),
            (15, Horizon),
            (17, Evaluated),
            (22, Monitor),
            (23, Token),
        ],
        "write_back_skipped" => &[(1, Due), (15, Monitor), (16, Token)],
        "write_back_horizon_skipped_horizon" => {
            &[(1, Due), (15, Horizon), (22, Monitor), (23, Token)]
        }
        "write_back_retry_scheduled" => &[
            (1, Due),
            (8, Delay),
            (9, CheckAt),
            (14, Monitor),
            (15, Token),
        ],
        "write_back_lifecycle_refused" => &[(1, Due), (13, Monitor), (14, Token)],
        "write_back_dropped" => &[(5, Monitor), (6, Token)],
        "page_unattempted_or_sending" => &[(1, Firing)],
        _ => return Err("missing store statement"),
    };
    let statement = catalog
        .store_entries()
        .iter()
        .find(|s| s.name() == name)
        .ok_or("missing store statement")?;
    Ok(Plan { statement, slots })
}

pub(crate) fn check_samples(catalog: &Catalog) -> Result<(), String> {
    use Slot::*;
    for statement in catalog.store_entries() {
        let plan = plan(catalog, statement.name())?;
        plan.bind(|slot| {
            Ok(match slot {
                Attempts | Receivers | Interval | Delay | Horizon => Argument::Int4(2),
                Due | Evaluated | CheckAt => Argument::UnixMicros(1_790_000_000_000_000),
                Token => Argument::Text("00000000-0000-4000-8000-000000000001"),
                Owner => Argument::Text("record-owner"),
                Key | Monitor | Id | Firing | Action | Status => Argument::Text("sample"),
            })
        })?;
    }
    Ok(())
}
