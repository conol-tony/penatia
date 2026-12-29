//! Pure domain logic, wire types, view calculations, and port traits for
//! Penatia Insights.
//!
//! No I/O, no SQL, no HTTP, no sample data, and no `f64` for money.

pub mod activity;
pub mod csv_dbs;
pub mod dates;
pub mod digest;
pub mod money;
pub(crate) mod pairing;
pub mod personal;
pub mod ports;
pub mod rules;
pub mod shares;
pub mod status;
pub mod subscriptions;
pub mod types;
pub mod wealth;
pub mod work;
