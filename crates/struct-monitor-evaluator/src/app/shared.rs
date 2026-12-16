pub(crate) use self::assembly::LoopInputs;
pub use self::assembly::MonitorEvaluator;
pub use self::driver::RefreshDriver;
pub use self::entry::Readiness;
pub use self::shutdown::QUICK_DRAIN_SECONDS;
pub use self::supervision::EXIT_LOOP_DIED;
/// The evaluator can't run safely in this process.
pub const EXIT_STARTUP_REFUSED: u8 = 3;

/// Resolves on SIGTERM (a deploy or a scale-in) or SIGINT.
pub async fn shutdown_signal() {
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        () = terminate => {}
    }
}

mod assembly;
mod check_driver;
mod driver;
mod entry;
mod shutdown;
mod supervision;
