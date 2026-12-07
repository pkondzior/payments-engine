//! Streaming CSV payments engine library.
//!
//! # Example
//!
//! ```
//! use std::io::Cursor;
//!
//! let input = "type,client,tx,amount\ndeposit,1,1,10.0\nwithdrawal,1,2,2.5\n";
//! let mut output = Vec::new();
//! let mut diagnostics = Vec::new();
//!
//! let summary = payments_engine::process(Cursor::new(input), &mut output, &mut diagnostics)
//!     .expect("valid CSV batch succeeds");
//!
//! assert_eq!(summary.applied, 2);
//! assert_eq!(summary.declined, 0);
//! assert_eq!(
//!     String::from_utf8(output).expect("report is UTF-8"),
//!     "client,available,held,total,locked\n1,7.5000,0.0000,7.5000,false\n"
//! );
//! ```

pub mod ledger;
pub mod money;
mod stream;

pub use stream::BatchError;
pub use stream::CommandReader;
pub use stream::RowDecline;
pub use stream::RowEvent;
pub use stream::RunSummary;
pub use stream::process;
pub use stream::write_report;
