//! SSD refresh, the window's «Обновление SSD» (PLAN §6в).
//!
//! Old data on an SSD can read slowly: its cells lose charge. The check
//! reads every file of a volume straight from the disk and times each piece,
//! changing nothing; a refresh (later) asks the file system to move the slow
//! files to new clusters. The work is done by the ssd-refresh library
//! (`vendor/ssd-refresh`); this crate decides which volumes are offered
//! ([`suitability`]), runs the check ([`scan`]) and draws where on the
//! volume it is and what it found ([`map`]), and how long it still takes
//! ([`estimate`]).

pub mod estimate;
pub mod map;
pub mod scan;
pub mod suitability;
