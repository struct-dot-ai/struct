pub mod check;
pub mod diff;
pub mod model;
pub mod probe;
pub mod routes;
pub mod service;
pub mod text;

pub use service::{
    DashboardCaller, DashboardError, Dashboards, DashboardsConfig, InstallationNames, Names,
    Wording, ADMIN_USER_ID,
};
