#![forbid(unsafe_code)]
macro_rules! check {
    ($expr:expr) => {
        match $expr {
            Ok(value) => value,
            Err(reason) => return crate::models::refused(reason),
        }
    };
}
pub mod ledger;
pub mod limits;
pub mod models;
pub mod scheduler;
pub mod settings;
pub mod tokens;
pub mod transitions;
