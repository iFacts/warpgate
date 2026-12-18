//! In-browser SQL client for SQL Server targets: the browser sends query text over a
//! WebSocket, Warpgate runs it on the target and sends back the result sets.

pub mod api;
mod manager;
mod protocol;
mod session;

pub use manager::WebSqlClientManager;
