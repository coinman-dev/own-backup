//! SSD refresh, the window's «Обновление SSD» (PLAN §6в).
//!
//! Old data on an SSD can read slowly: its cells lose charge. The check
//! reads the files of a volume straight from the disk and times them piece by
//! piece, changing nothing; a refresh asks the file system to move the slow
//! files to new clusters, or writes them anew where they lie ([`refresh`]). The work is done by the ssd-refresh library
//! (`vendor/ssd-refresh`); this crate decides which volumes are offered
//! ([`suitability`]), runs the check ([`scan`]) and draws where on the
//! volume it is and what it found ([`map`]), and how long it still takes
//! ([`estimate`]), and whether refreshed files stay fast ([`since`]).

#[cfg(target_os = "linux")]
pub mod btrfs;
#[cfg(target_os = "linux")]
mod btrfs_refresh;
pub mod estimate;
#[cfg(target_os = "linux")]
mod in_place;
#[cfg(windows)]
mod in_place_win;
#[cfg(target_os = "linux")]
pub mod linux;
pub mod map;
pub mod refresh;
#[cfg(any(windows, target_os = "linux"))]
mod rewrite;
#[cfg(any(windows, target_os = "linux"))]
mod run_log;
pub mod scan;
pub mod since;
pub mod suitability;
