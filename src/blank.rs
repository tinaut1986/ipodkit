//! Blank iTunesCDB entries, for when the library has nothing left to copy from.
//!
//! New tracks, albums, artists and playlist items are normally cloned from an existing one,
//! which keeps whatever iTunes wrote in the fields we do not interpret. In an empty library
//! there is nothing to clone, so these provide the same headers with the values a nano 6G
//! database has in those fields. The caller fills in everything else.

use crate::add::{set_u32, set_u8};
use crate::tree::{Body, Chunk};

fn chunk(tag: &[u8; 4], header_len: usize, fields: &[(usize, u32)]) -> Chunk {
    let mut header = vec![0u8; header_len];
    header[..4].copy_from_slice(tag);
    header[4..8].copy_from_slice(&(header_len as u32).to_le_bytes());
    let mut c = Chunk { tag: *tag, header, body: Body::Children(Vec::new()) };
    for &(off, v) in fields {
        set_u32(&mut c, off, v);
    }
    c
}

/// Track (mhit), unplayed and without artwork.
pub(crate) fn track() -> Chunk {
    let mut t = chunk(
        b"mhit",
        0x270,
        &[(0x14, 1), (0x7C, 0xFFFF_0000), (0x90, 0x0C), (0xD0, 1), (0x134, 0x0303_8080), (0x138, 0x8080), (0x168, 1), (0x20C, 2)],
    );
    set_u8(&mut t, 0xB2, 2); // unplayed
    t
}

/// Album (mhia).
pub(crate) fn album() -> Chunk {
    chunk(b"mhia", 0x58, &[(0x1C, 2)])
}

/// Album artist (mhii).
pub(crate) fn artist() -> Chunk {
    chunk(b"mhii", 0x50, &[(0x1C, 2)])
}

/// Playlist item (mhip) with its position (mhod 100).
pub(crate) fn playlist_item() -> Chunk {
    let mut position = chunk(b"mhod", 0x18, &[(0x0C, 100)]);
    position.body = Body::Leaf(vec![0; 20]);
    let mut ip = chunk(b"mhip", 0x4C, &[]);
    ip.body = Body::Children(vec![position]);
    ip
}
