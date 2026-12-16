use crate::store::CheckLifecycle;

pub(crate) fn lifecycle_refusal(lifecycle: CheckLifecycle) -> Option<&'static str> {
    match lifecycle {
        CheckLifecycle::Active => None,
        CheckLifecycle::Unavailable => Some(crate::signal_names::UNAVAILABLE),
        CheckLifecycle::Paused => Some(crate::signal_names::PAUSED),
    }
}
