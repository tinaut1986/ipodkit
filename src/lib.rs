//! ipodkit: manage the music library of an iPod nano 6G without iTunes.
//!
//! It reads and writes:
//! - `iPod_Control/Device/SysInfoExtended` (model, serial number, FireWireGUID…)
//! - `iPod_Control/iTunes/iTunesDB` or `iTunesCDB` (binary database, compressed or not)
//! - `iPod_Control/iTunes/iTunes Library.itlp/*.itdb` (SQLite databases used since the nano 5G)
//! - `iPod_Control/Artwork` (ArtworkDB and the .ithmb cover files)
//! - the hashAB signatures of `Locations.itdb.cbk` and of the iTunesCDB header
//!
//! Start with [`Ipod::open`]. Every write is signed; group several writes with
//! [`Ipod::batch`] so the database is written once and nothing changes if one fails.

pub mod add;
pub mod artwork;
pub mod audio;
pub mod batch;
mod blank;
pub mod cbk;
pub mod check;
pub mod device;
pub mod hashab;
pub mod itunesdb;
pub mod library;
pub mod localtime;
pub mod edit;
pub mod ffi;
pub mod playlist;
pub mod remove;
pub mod volume;
pub mod smart;
pub mod smarttext;
pub mod stats;
pub mod sysinfo;
pub mod tree;
pub mod writer;

mod bytes;

pub use device::Ipod;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("I/O: {0}")]
    Io(#[from] std::io::Error),
    #[error("plist: {0}")]
    Plist(#[from] plist::Error),
    #[error("SQLite: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("invalid format: {0}")]
    Format(String),
    #[error("not found: {0}")]
    NotFound(String),
    /// Problem with the drive (eject, mount…).
    #[error("{0}")]
    Device(String),
}

pub type Result<T> = std::result::Result<T, Error>;

pub(crate) fn fmt_err<T>(msg: impl Into<String>) -> Result<T> {
    Err(Error::Format(msg.into()))
}
