use std::future::Future;

use crate::backoff::DependencyBackoff;

pub trait RefreshDriver: Send + Sync + 'static {
    fn refresh_once(
        &self,
        backoff: &mut DependencyBackoff,
        interval: f64,
    ) -> impl Future<Output = f64> + Send;
    fn ready_names(&self) -> String;
}
