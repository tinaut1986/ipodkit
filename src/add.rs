//! Adding tracks to an iPod nano 6G (iTunesCDB + SQLite databases + audio file).
//!
//! Both databases are kept consistent: the mhit's `dbid` is the `item` `pid`.
//! Whatever we do not know how to interpret is copied from an existing track of the same
//! kind (the template), with its statistics, artwork and gapless data reset. In an empty
//! library the template is a blank one (see [`crate::blank`]).

use crate::audio::{AudioKind, MediaKind, TrackInfo};
use crate::tree::{Body, Chunk};
use crate::writer::{DbFile, HashAbKey};
use crate::{cbk, fmt_err, Error, Ipod, Result};
use rusqlite::{params, Connection, OptionalExtension};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

pub(crate) const CF_EPOCH: i64 = 978_307_200; // 1970 → 2001
const LOCATION_TYPE_FILE: i64 = 0x4649_4C45; // 'FILE'

#[derive(Debug, Clone)]
pub struct AddedTrack {
    pub id: u32,
    pub pid: i64,
    /// Assigned artwork image and whether an existing one was reused.
    pub artwork: Option<(u32, bool)>,
    /// Path relative to `iPod_Control/Music`, e.g. `F03/QWER.mp3`.
    pub location: String,
}

pub(crate) fn now_unix() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() as i64
}

pub(crate) fn random_u64() -> u64 {
    let mut b = [0u8; 8];
    getrandom::getrandom(&mut b).expect("system random number generator");
    u64::from_le_bytes(b)
}

/// Simple sort key. iTunes uses its own collation; existing entries keep their
/// order and this only decides where the new one goes.
pub(crate) fn sort_key(s: &str) -> String {
    s.to_lowercase()
}

// ---------- tree helpers ----------

pub(crate) fn hu32(c: &Chunk, off: usize) -> u32 {
    c.header_u32(off).unwrap_or(0)
}
pub(crate) fn hu64(c: &Chunk, off: usize) -> u64 {
    c.header.get(off..off + 8).map(|b| u64::from_le_bytes(b.try_into().unwrap())).unwrap_or(0)
}
pub(crate) fn set_u8(c: &mut Chunk, off: usize, v: u8) {
    if off < c.header.len() {
        c.header[off] = v;
    }
}
fn set_u16(c: &mut Chunk, off: usize, v: u16) {
    if off + 2 <= c.header.len() {
        c.header[off..off + 2].copy_from_slice(&v.to_le_bytes());
    }
}
pub(crate) fn set_u32(c: &mut Chunk, off: usize, v: u32) {
    c.set_header_u32(off, v);
}
pub(crate) fn set_u64(c: &mut Chunk, off: usize, v: u64) {
    if off + 8 <= c.header.len() {
        c.header[off..off + 8].copy_from_slice(&v.to_le_bytes());
    }
}

pub(crate) fn mhod_type(c: &Chunk) -> u32 {
    hu32(c, 12)
}

/// Text mhod (UTF-16LE), with the same sub-header iTunes writes.
pub(crate) fn mhod_string(kind: u32, s: &str) -> Chunk {
    let utf16: Vec<u8> = s.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
    let mut header = vec![0u8; 24];
    header[..4].copy_from_slice(b"mhod");
    header[4..8].copy_from_slice(&24u32.to_le_bytes());
    header[12..16].copy_from_slice(&kind.to_le_bytes());
    let mut data = Vec::with_capacity(16 + utf16.len());
    data.extend_from_slice(&1u32.to_le_bytes()); // encoding: UTF-16
    data.extend_from_slice(&(utf16.len() as u32).to_le_bytes());
    data.extend_from_slice(&1u32.to_le_bytes());
    data.extend_from_slice(&0u32.to_le_bytes());
    data.extend_from_slice(&utf16);
    Chunk { tag: *b"mhod", header, body: Body::Leaf(data) }
}

pub(crate) fn mhod_text(c: &Chunk) -> Option<String> {
    let Body::Leaf(d) = &c.body else { return None };
    if d.len() < 16 {
        return None;
    }
    let len = u32::from_le_bytes(d[4..8].try_into().unwrap()) as usize;
    let bytes = d.get(16..16 + len)?;
    if u32::from_le_bytes(d[0..4].try_into().unwrap()) == 2 {
        return Some(String::from_utf8_lossy(bytes).into_owned());
    }
    let u: Vec<u16> = bytes.chunks_exact(2).map(|b| u16::from_le_bytes([b[0], b[1]])).collect();
    Some(String::from_utf16_lossy(&u))
}

pub(crate) fn child_text(c: &Chunk, kind: u32) -> Option<String> {
    c.children().iter().find(|m| &m.tag == b"mhod" && mhod_type(m) == kind).and_then(mhod_text)
}

/// List (mhlt/mhlp/…) of the first mhsd of the given type.
pub(crate) fn dataset_list(db: &mut DbFile, kind: u32) -> Option<&mut Vec<Chunk>> {
    let sd = db.datasets.iter_mut().find(|d| hu32(d, 12) == kind)?;
    let list = sd.children_mut()?.first_mut()?;
    list.children_mut()
}

// ---------- adding ----------

impl Ipod {
    /// Adds a track to this iPod (or iPod copy): copies the audio to
    /// `iPod_Control/Music/Fxx/` and updates iTunesCDB, the SQLite databases and the signatures.
    pub fn add_track(&self, audio: &Path, info: &TrackInfo, rnd: &[u8; 23]) -> Result<AddedTrack> {
        let uuid = self.hashab_uuid()?;
        let db_path = self.itunesdb_path()?;
        let mut db = DbFile::parse(&std::fs::read(&db_path)?)?;
        let size = std::fs::metadata(audio)?.len();
        if size > u32::MAX as u64 {
            return fmt_err("file too large");
        }
        let now = now_unix();

        // --- identifiers ---
        let mut max_id = 0u32;
        let mut pids_used = std::collections::HashSet::new();
        let mut max_mhip_pos = 0u32;
        for sd in &db.datasets {
            for list in sd.children() {
                for it in list.children() {
                    match &it.tag {
                        b"mhit" => {
                            max_id = max_id.max(hu32(it, 0x10)).max(hu32(it, 0x1F4));
                            pids_used.insert(hu64(it, 0x70));
                        }
                        b"mhia" | b"mhii" => {
                            max_id = max_id.max(hu32(it, 0x10));
                            pids_used.insert(hu64(it, 0x14));
                        }
                        b"mhyp" => {
                            for ip in it.children().iter().filter(|c| &c.tag == b"mhip") {
                                max_id = max_id.max(hu32(ip, 0x14));
                                for m in ip.children() {
                                    if mhod_type(m) == 100 {
                                        if let Body::Leaf(d) = &m.body {
                                            max_mhip_pos = max_mhip_pos.max(u32::from_le_bytes(d[0..4].try_into().unwrap()));
                                        }
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        let mut next_id = max_id + 1;
        let mut new_id = || {
            let v = next_id;
            next_id += 1;
            v
        };
        let new_pid = |used: &mut std::collections::HashSet<u64>| loop {
            let v = random_u64() & 0x7FFF_FFFF_FFFF_FFFF; // positive in SQLite
            if v != 0 && used.insert(v) {
                return v;
            }
        };

        let track_id = new_id();
        let track_id2 = new_id(); // field 0x1F4 (in iTunes: id + 1)
        let track_pid = new_pid(&mut pids_used);

        // --- template: a track of the same kind, preferably unplayed; if there is none of
        //     that kind, any audio track, fixing whatever depends on the kind; if there are no
        //     audio tracks, a blank one ---
        let marker = info.kind.marker();
        let (template, same_type) = {
            let tracks = dataset_list(&mut db, 1).ok_or_else(|| Error::Format("no track list".into()))?;
            let pick = |filter: &dyn Fn(&Chunk) -> bool| -> Option<Chunk> {
                let c: Vec<&Chunk> = tracks.iter().filter(|t| filter(t)).collect();
                c.iter().find(|t| hu32(t, 0x50) == 0).or(c.first()).map(|c| (*c).clone())
            };
            // ALAC and AAC share a marker: they are told apart by the description (mhod 6).
            let lossless = |t: &Chunk| child_text(t, 6).is_some_and(|s| s.contains("Lossless"));
            let alac = info.kind == AudioKind::Alac;
            match pick(&|t| hu32(t, 0x18) == marker && lossless(t) == alac) {
                Some(t) => (t, true),
                None => (pick(&|t| hu32(t, 0xD0) == 1).unwrap_or_else(crate::blank::track), false),
            }
        };
        let template_pid = hu64(&template, 0x70) as i64;
        // Kind description (mhod 6): the template's if it is the same kind; otherwise, in the
        // template's language (Spanish descriptions start with "Archivo"). A blank template has
        // none: the language is that of the descriptions the iPod already knows.
        let template_kind = template.children().iter().find(|m| mhod_type(m) == 6).cloned();
        let kind_name: Option<String> = if same_type {
            None
        } else {
            let spanish = match template_kind.as_ref().and_then(mhod_text) {
                Some(s) => s.starts_with("Archivo"),
                None => Connection::open(self.itlp_dir().join("Library.itdb"))?.query_row(
                    "SELECT EXISTS (SELECT 1 FROM location_kind_map WHERE kind LIKE 'Archivo%')",
                    [],
                    |r| r.get(0),
                )?,
            };
            Some(info.kind.kind_name(spanish).to_owned())
        };

        // --- artwork (if there is an image and the iPod has an ArtworkDB) ---
        let artdb_path = self.artwork_dir().join("ArtworkDB");
        // (modified ArtworkDB if the image is new, image id, original size)
        let mut artwork: Option<(Option<crate::artwork::ArtworkDb>, u32, u32)> = None;
        if let Some(src) = info.artwork.as_deref() {
            if artdb_path.exists() {
                let mut art = crate::artwork::ArtworkDb::parse(&std::fs::read(&artdb_path)?)?;
                // Artwork of other tracks in the same album: tried first.
                let album = info.album.as_deref().unwrap_or("");
                let prefer: Vec<u32> = db
                    .datasets
                    .iter()
                    .filter(|d| hu32(d, 12) == 1)
                    .flat_map(|d| d.children().iter().flat_map(|l| l.children()))
                    .filter(|t| !album.is_empty() && child_text(t, 3).as_deref() == Some(album))
                    .map(|t| hu32(t, 0x160))
                    .filter(|&id| id != 0)
                    .collect();
                artwork = Some(match art.find_existing(&self.artwork_dir(), src, &prefer)? {
                    Some(id) => (None, id, src.len() as u32),
                    None => {
                        let id = art.add_image(&self.artwork_dir(), track_pid, src)?;
                        (Some(art), id, src.len() as u32)
                    }
                });
            }
        }

        // --- audio file ---
        let location = self.copy_audio(audio, info.kind.extension())?;
        let ipod_path = format!(":iPod_Control:Music:{}", location.replace('/', ":"));

        // --- album (mhia) and album artist (mhii) ---
        let aa = find_or_create_album_artist(
            &mut db,
            info.album.as_deref().unwrap_or(""),
            info.effective_album_artist().unwrap_or(""),
            info.media_kind == MediaKind::Podcast,
            track_pid,
            &mut new_id,
            &mut || new_pid(&mut pids_used),
        )?;
        let (album_ref, artist_ref, album_is_new, artist_is_new) = (aa.album, aa.artist, aa.album_is_new, aa.artist_is_new);

        // --- mhit ---
        let mut t = template.clone();
        let mac_now = crate::itunesdb::unix_to_mac(now);
        let sample_count = info.duration_ms as u64 * info.sample_rate as u64 / 1000;
        for (off, v) in [
            (0x10, track_id),
            (0x14, 1),
            (0x18, marker),
            (0x20, mac_now),
            (0x24, size as u32),
            (0x28, info.duration_ms),
            (0x2C, info.track_number),
            (0x30, info.track_count),
            (0x34, info.year),
            (0x38, info.bitrate_kbps),
            (0x3C, info.sample_rate << 16),
            (0x40, 0),
            (0x44, 0),
            (0x48, 0),
            (0x4C, 0), // soundcheck
            (0x50, 0), // play count
            (0x54, 0),
            (0x58, 0), // last played
            (0x5C, info.disc_number),
            (0x60, info.disc_count),
            (0x64, 0),
            (0x68, mac_now), // date added
            (0x6C, 0),
            (0x78, 0), // checked / app rating / BPM
            (0x80, 0), // artwork size
            (0x88, (info.sample_rate as f32).to_bits()),
            (0x8C, 0),
            (0x98, 0),
            (0x9C, 0), // skips
            (0xA0, 0), // last skipped
            (0xB8, 0), // gapless: encoder delay
            (0xC4, 0),
            (0xC8, 0), // gapless: end padding
            (0xCC, 0),
            (0xD0, 1), // media type: audio
            (0xF8, 0),
            (0x100, 0),
            (0x104, 0),
            (0x120, album_ref.map(|a| a.0).unwrap_or(0)),
            (0x12C, size as u32),
            (0x160, 0), // artwork id
            (0x1E0, artist_ref.map(|a| a.0).unwrap_or(0)),
            (0x1F4, track_id2),
        ] {
            set_u32(&mut t, off, v);
        }
        set_u8(&mut t, 0x1E, 0); // compilation
        set_u8(&mut t, 0x1F, 0); // rating
        set_u16(&mut t, 0x7C, 0); // artwork count
        set_u8(&mut t, 0xA4, 2); // no artwork
        if !same_type || info.kind != AudioKind::Mp3 {
            // For an MP3 of the same kind, the template's 0x1C (VBR/CBR) is kept.
            let (b1, b2) = info.kind.type_bytes();
            set_u8(&mut t, 0x1C, b1);
            set_u8(&mut t, 0x1D, b2);
        }
        if let Some((_, art_id, src_len)) = &artwork {
            set_u16(&mut t, 0x7C, 1);
            set_u32(&mut t, 0x80, *src_len);
            set_u8(&mut t, 0xA4, 1);
            set_u32(&mut t, 0x160, *art_id);
        }
        set_media_kind_mhit(&mut t, info.media_kind);
        set_u64(&mut t, 0x70, track_pid);
        set_u64(&mut t, 0xA8, track_pid);
        set_u64(&mut t, 0xBC, sample_count);

        let filetype_mhod = match &kind_name {
            None => template_kind.clone(),
            Some(k) => Some(mhod_string(6, k)),
        };
        let mut mhods = vec![mhod_string(1, &info.title), mhod_string(2, &ipod_path)];
        let opt = |k: u32, v: &Option<String>, out: &mut Vec<Chunk>| {
            if let Some(s) = v.as_deref().filter(|s| !s.is_empty()) {
                out.push(mhod_string(k, s));
            }
        };
        opt(3, &info.album, &mut mhods);
        opt(4, &info.artist, &mut mhods);
        opt(5, &info.genre, &mut mhods);
        mhods.extend(filetype_mhod);
        opt(8, &info.comment, &mut mhods);
        opt(12, &info.composer, &mut mhods);
        opt(22, &info.effective_album_artist().map(str::to_owned), &mut mhods);
        t.body = Body::Children(mhods);
        dataset_list(&mut db, 1).unwrap().push(t);

        // --- item in the master playlist (mhsd 2 and 3) ---
        let mhip_id = new_id();
        for kind in [2, 3] {
            let Some(lists) = dataset_list(&mut db, kind) else { continue };
            let Some(master) = lists.iter_mut().find(|p| p.header.get(0x14) == Some(&1)) else { continue };
            let mut ip =
                master.children().iter().find(|c| &c.tag == b"mhip").cloned().unwrap_or_else(crate::blank::playlist_item);
            set_u32(&mut ip, 0x14, mhip_id);
            set_u32(&mut ip, 0x18, track_id);
            set_u32(&mut ip, 0x1C, mac_now);
            set_u64(&mut ip, 0x2C, track_pid);
            set_u64(&mut ip, 0x3C, random_u64());
            if let Some(ch) = ip.children_mut() {
                for m in ch.iter_mut().filter(|m| mhod_type(m) == 100) {
                    if let Body::Leaf(d) = &mut m.body {
                        d[0..4].copy_from_slice(&(max_mhip_pos + 1).to_le_bytes());
                    }
                }
            }
            master.children_mut().unwrap().push(ip);
        }

        // --- SQLite databases ---
        let ids = SqlIds {
            track_pid: track_pid as i64,
            template_pid,
            album_pid: album_ref.map(|a| a.1 as i64).unwrap_or(0),
            album_is_new,
            artist_pid: artist_ref.map(|a| a.1 as i64).unwrap_or(0),
            artist_is_new,
            artwork_id: artwork.as_ref().map(|a| a.1 as i64),
            kind_name: kind_name.clone(),
        };
        self.add_track_sqlite(info, &ids, &location, size as i64, now)?;
        if let Some((Some(art), _, _)) = &artwork {
            std::fs::write(&artdb_path, art.to_bytes())?;
        }

        // --- write iTunesCDB and signatures ---
        std::fs::write(&db_path, db.to_file(Some(HashAbKey { uuid: &uuid, rnd }))?)?;
        let itlp = self.itlp_dir();
        let loc = std::fs::read(itlp.join("Locations.itdb"))?;
        std::fs::write(itlp.join("Locations.itdb.cbk"), cbk::build_hashab(&loc, &uuid, rnd))?;

        let artwork = artwork.as_ref().map(|(db, id, _)| (*id, db.is_none()));
        Ok(AddedTrack { id: track_id, pid: track_pid as i64, artwork, location })
    }

    /// Copies the audio to the Fxx folder with the fewest files, under a free random name.
    fn copy_audio(&self, audio: &Path, ext: &str) -> Result<String> {
        let music = self.music_dir();
        std::fs::create_dir_all(&music)?;
        let mut dirs: Vec<(usize, String)> = std::fs::read_dir(&music)?
            .filter_map(|e| e.ok())
            .filter(|e| e.path().is_dir())
            .map(|e| {
                let n = std::fs::read_dir(e.path()).map(|r| r.count()).unwrap_or(0);
                (n, e.file_name().to_string_lossy().into_owned())
            })
            .filter(|(_, name)| name.len() == 3 && name.starts_with('F'))
            .collect();
        dirs.sort();
        let dir = match dirs.first() {
            Some((_, d)) => d.clone(),
            None => {
                std::fs::create_dir_all(music.join("F00"))?;
                "F00".into()
            }
        };
        for _ in 0..1000 {
            let r = random_u64();
            let name: String = (0..4).map(|i| (b'A' + ((r >> (i * 8)) % 26) as u8) as char).collect();
            let rel = format!("{dir}/{name}.{ext}");
            let dst = music.join(&dir).join(format!("{name}.{ext}"));
            if !dst.exists() {
                std::fs::copy(audio, &dst)?;
                self.note_added_audio(&dst);
                return Ok(rel);
            }
        }
        fmt_err("could not find a free file name")
    }

    fn add_track_sqlite(&self, info: &TrackInfo, ids: &SqlIds, location: &str, size: i64, now: i64) -> Result<()> {
        let itlp = self.itlp_dir();
        let cf_now = now - CF_EPOCH;

        // Locations.itdb
        let loc = Connection::open(itlp.join("Locations.itdb"))?;
        let kind_id: i64 = match &ids.kind_name {
            // Kind new to this iPod: its description goes in location_kind_map (Library.itdb).
            Some(name) => {
                let lib = Connection::open(itlp.join("Library.itdb"))?;
                let found: Option<i64> = lib
                    .query_row("SELECT id FROM location_kind_map WHERE kind = ?", [name], |r| r.get(0))
                    .optional()?;
                match found {
                    Some(id) => id,
                    None => {
                        let id: i64 = lib.query_row("SELECT COALESCE(MAX(id), 0) + 1 FROM location_kind_map", [], |r| r.get(0))?;
                        lib.execute("INSERT INTO location_kind_map (id, kind) VALUES (?, ?)", params![id, name])?;
                        id
                    }
                }
            }
            None => loc
                .query_row("SELECT kind_id FROM location WHERE item_pid = ?", [ids.template_pid], |r| r.get(0))
                .optional()?
                .unwrap_or(1),
        };
        loc.execute(
            "INSERT INTO location (item_pid, sub_id, base_location_id, location_type, location, extension, kind_id, date_created, file_size)
             VALUES (?, 0, 1, ?, ?, ?, ?, ?, ?)",
            params![ids.track_pid, LOCATION_TYPE_FILE, location, info.kind.marker() as i64, kind_id, cf_now, size],
        )?;
        drop(loc);

        // Dynamic.itdb
        let dynamic = Connection::open(itlp.join("Dynamic.itdb"))?;
        dynamic.execute("INSERT INTO item_stats (item_pid) VALUES (?)", [ids.track_pid])?;
        drop(dynamic);

        // Library.itdb
        let mut lib = Connection::open(itlp.join("Library.itdb"))?;
        let tx = lib.transaction()?;

        let title_order = order_for_item_title(&tx, &info.title)?;

        // Track artist (track_artist)
        let (track_artist_pid, artist_order) = match info.artist.as_deref().filter(|s| !s.is_empty()) {
            None => (0, 0),
            Some(name) => entity(&tx, &ENT_TRACK_ARTIST, name, |tx, pid, order| {
                tx.execute(
                    "INSERT INTO track_artist (pid, name, name_order, sort_name, has_songs, has_non_compilation_tracks, album_count)
                     VALUES (?, ?, ?, ?, 1, 1, 1)",
                    params![pid, name, order, name],
                )?;
                Ok(())
            })?,
        };

        // Album artist (artist) and album: the pids are set by the mhii and the mhia.
        let (album_order, album_artist_order) = sql_album_artist(
            &tx,
            info.album.as_deref().unwrap_or(""),
            info.effective_album_artist().unwrap_or(""),
            ids.album_pid,
            ids.album_is_new,
            ids.artist_pid,
            ids.artist_is_new,
            ids.track_pid,
        )?;

        // Composer
        let (composer_pid, composer_order) = match info.composer.as_deref().filter(|s| !s.is_empty()) {
            None => (0, 0),
            Some(name) => entity(&tx, &ENT_COMPOSER, name, |tx, pid, order| {
                tx.execute(
                    "INSERT INTO composer (pid, name, name_order, sort_name, has_music) VALUES (?, ?, ?, ?, 1)",
                    params![pid, name, order, name],
                )?;
                Ok(())
            })?,
        };

        // Genre (genre_map.genre_order is the position; item.genre_order = position × 100)
        let (genre_id, genre_order) = match info.genre.as_deref().filter(|s| !s.is_empty()) {
            None => (0, 0),
            Some(g) => genre(&tx, g)?,
        };

        let physical_order: i64 = tx.query_row("SELECT COALESCE(MAX(physical_order), -1) + 1 FROM item", [], |r| r.get(0))?;
        tx.execute(
            "INSERT INTO item (pid, media_kind, is_song, date_modified, year, is_compilation, total_time_ms,
                track_number, track_count, disc_number, disc_count, genre_id, category_id, album_pid, artist_pid, composer_pid,
                title, artist, album, album_artist, composer, sort_title, sort_artist, sort_album, sort_album_artist, sort_composer,
                title_order, artist_order, album_order, genre_order, composer_order, album_artist_order, series_name_order,
                comment, track_artist_pid, physical_order)
             VALUES (?, 1, 1, ?, ?, 0, ?, ?, ?, ?, ?, ?, 0, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 100, ?, ?, ?)",
            params![
                ids.track_pid,
                cf_now,
                info.year,
                info.duration_ms as f64,
                info.track_number,
                info.track_count,
                info.disc_number,
                info.disc_count,
                genre_id,
                ids.album_pid,
                ids.artist_pid,
                composer_pid,
                info.title,
                info.artist,
                info.album,
                info.effective_album_artist(),
                info.composer,
                info.title,
                info.artist,
                info.album,
                info.effective_album_artist(),
                info.composer,
                title_order,
                artist_order,
                album_order,
                genre_order * 100,
                composer_order,
                album_artist_order,
                info.comment,
                track_artist_pid,
                physical_order,
            ],
        )?;
        if info.media_kind != MediaKind::Music {
            set_media_kind_sql(&tx, ids.track_pid, info.media_kind)?;
        }

        let sample_count = info.duration_ms as i64 * info.sample_rate as i64 / 1000;
        tx.execute(
            "INSERT INTO avformat_info (item_pid, sub_id, audio_format, bit_rate, channels, sample_rate, duration,
                gapless_heuristic_info, gapless_encoding_delay, gapless_encoding_drain, gapless_last_frame_resynch,
                analysis_inhibit_flags, audio_fingerprint, volume_normalization_energy)
             VALUES (?, 0, ?, ?, 0, ?, ?, 0, 0, 0, 0, 0, 0, 0)",
            params![ids.track_pid, info.kind.avformat(), info.bitrate_kbps, info.sample_rate as f64, sample_count],
        )?;

        let master: i64 = tx.query_row("SELECT primary_container_pid FROM db_info", [], |r| r.get(0))?;
        let pos: i64 = tx.query_row(
            "SELECT COALESCE(MAX(physical_order), -1) + 1 FROM item_to_container WHERE container_pid = ?",
            [master],
            |r| r.get(0),
        )?;
        tx.execute(
            "INSERT INTO item_to_container (item_pid, container_pid, physical_order) VALUES (?, ?, ?)",
            params![ids.track_pid, master, pos],
        )?;
        // Artwork: status 1 with an image and 2 without, like iTunes (and like mhit 0xA4).
        tx.execute(
            "UPDATE item SET artwork_status = ?, artwork_cache_id = ? WHERE pid = ?",
            params![if ids.artwork_id.is_some() { 1 } else { 2 }, ids.artwork_id.unwrap_or(0), ids.track_pid],
        )?;
        tx.execute("UPDATE track_size_calc SET size = size + ? WHERE kind = 'audio'", [size])?;
        tx.commit()?;
        Ok(())
    }
}

/// Content kind in the mhit (per libgpod): 0xD0 kind, 0xA5 skip when shuffling,
/// 0xA6 remember position, 0xA7 podcast flags and 0xB2 "unplayed" (2, the blue podcast
/// bullet) or played (1). iTunes also writes 2 on unplayed songs, so 0xB2 is only
/// touched for podcasts.
pub(crate) fn set_media_kind_mhit(t: &mut Chunk, kind: MediaKind) {
    set_u32(t, 0xD0, kind.code());
    set_u8(t, 0xA5, kind.is_spoken() as u8);
    set_u8(t, 0xA6, kind.is_spoken() as u8);
    set_u8(t, 0xA7, (kind == MediaKind::Podcast) as u8);
    if kind == MediaKind::Podcast {
        set_u8(t, 0xB2, if hu32(t, 0x50) == 0 { 2 } else { 1 });
    }
}

/// Content kind in Library.itdb: `item` columns, the `podcast_info` row and the kinds
/// the master playlist contains.
pub(crate) fn set_media_kind_sql(tx: &Connection, pid: i64, kind: MediaKind) -> Result<()> {
    tx.execute(
        "UPDATE item SET media_kind = ?1, is_song = ?2, is_audio_book = ?3, is_podcast = ?4,
            remember_bookmark = ?5, exclude_from_shuffle = ?5 WHERE pid = ?6",
        params![
            kind.code(),
            kind == MediaKind::Music,
            kind == MediaKind::Audiobook,
            kind == MediaKind::Podcast,
            kind.is_spoken(),
            pid
        ],
    )?;
    if kind == MediaKind::Podcast {
        tx.execute("INSERT OR IGNORE INTO podcast_info (item_pid) VALUES (?)", [pid])?;
    } else {
        tx.execute("DELETE FROM podcast_info WHERE item_pid = ?", [pid])?;
    }
    tx.execute(
        "UPDATE container SET media_kinds = COALESCE(media_kinds, 0) | ? WHERE pid = (SELECT primary_container_pid FROM db_info)",
        [kind.code()],
    )?;
    Ok(())
}

/// Album (mhia) and album artist (mhii) of a track: (id, pid) of each and whether they are new.
pub(crate) struct AlbumArtist {
    pub album: Option<(u32, u64)>,
    pub artist: Option<(u32, u64)>,
    pub album_is_new: bool,
    pub artist_is_new: bool,
}

/// Looks up the album (by name and album artist) and the album artist in iTunesCDB, and
/// creates any that are missing by cloning the first one in their list (or a blank one). `track_pid` becomes
/// the artwork track of a new album (mhia 0x20).
///
/// Podcasts do not share albums with music: the iPod counts every track in a podcast's
/// album as an episode. An album only qualifies if its other tracks (not counting
/// `track_pid`) are, like this one, podcasts (`podcast`) or not.
#[allow(clippy::too_many_arguments)]
pub(crate) fn find_or_create_album_artist(
    db: &mut DbFile,
    album_name: &str,
    album_artist: &str,
    podcast: bool,
    track_pid: u64,
    new_id: &mut dyn FnMut() -> u32,
    new_pid: &mut dyn FnMut() -> u64,
) -> Result<AlbumArtist> {
    let podcast_code = MediaKind::Podcast.code();
    // Albums with tracks of the other kind.
    let mixed: std::collections::HashSet<u32> = dataset_list(db, 1)
        .map(|l| {
            l.iter()
                .filter(|t| hu64(t, 0x70) != track_pid && (hu32(t, 0xD0) == podcast_code) != podcast)
                .map(|t| hu32(t, 0x120))
                .collect()
        })
        .unwrap_or_default();
    let mut album = dataset_list(db, 4).and_then(|l| {
        l.iter()
            .find(|a| {
                child_text(a, 200).as_deref() == Some(album_name)
                    && child_text(a, 201).as_deref() == Some(album_artist)
                    && !mixed.contains(&hu32(a, 0x10))
            })
            .map(|a| (hu32(a, 0x10), hu64(a, 0x14)))
    });
    let mut artist = dataset_list(db, 8).and_then(|l| {
        l.iter().find(|a| child_text(a, 300).as_deref() == Some(album_artist)).map(|a| (hu32(a, 0x10), hu64(a, 0x14)))
    });
    let album_is_new = album.is_none() && !album_name.is_empty();
    let artist_is_new = artist.is_none() && !album_artist.is_empty();
    if album_is_new {
        let (id, pid) = (new_id(), new_pid());
        let albums = dataset_list(db, 4).ok_or_else(|| Error::Format("no album list".into()))?;
        let mut a = albums.first().cloned().unwrap_or_else(crate::blank::album);
        set_u32(&mut a, 0x10, id);
        set_u64(&mut a, 0x14, pid);
        set_u64(&mut a, 0x20, track_pid);
        a.body = Body::Children(vec![
            mhod_string(200, album_name),
            mhod_string(201, album_artist),
            mhod_string(202, album_artist),
        ]);
        albums.push(a);
        album = Some((id, pid));
    }
    if artist_is_new {
        let (id, pid) = (new_id(), new_pid());
        let artists = dataset_list(db, 8).ok_or_else(|| Error::Format("no artist list".into()))?;
        let mut a = artists.first().cloned().unwrap_or_else(crate::blank::artist);
        set_u32(&mut a, 0x10, id);
        set_u64(&mut a, 0x14, pid);
        a.body = Body::Children(vec![mhod_string(300, album_artist), mhod_string(301, album_artist)]);
        artists.push(a);
        artist = Some((id, pid));
    }
    Ok(AlbumArtist { album, artist, album_is_new, artist_is_new })
}

/// `artist` and `album` rows in Library.itdb for a track: creates new ones in their
/// position (shifting the ones after them) or adds the track to the existing album.
/// Returns (album_order, album_artist_order).
#[allow(clippy::too_many_arguments)]
pub(crate) fn sql_album_artist(
    tx: &Connection,
    album: &str,
    album_artist: &str,
    album_pid: i64,
    album_is_new: bool,
    artist_pid: i64,
    artist_is_new: bool,
    track_pid: i64,
) -> Result<(i64, i64)> {
    let album_artist_order = if album_artist.is_empty() {
        0
    } else if artist_is_new {
        let order = insert_position(tx, &ENT_ARTIST, album_artist)?;
        tx.execute(
            "INSERT INTO artist (pid, kind, name, name_order, sort_name, has_songs) VALUES (?, 2, ?, ?, ?, 1)",
            params![artist_pid, album_artist, order, album_artist],
        )?;
        order
    } else {
        tx.query_row("SELECT name_order FROM artist WHERE pid = ?", [artist_pid], |r| r.get(0))?
    };
    let album_order = if album.is_empty() {
        0
    } else if album_is_new {
        let order = insert_position(tx, &ENT_ALBUM, album)?;
        tx.execute(
            "INSERT INTO album (pid, kind, artwork_item_pid, artist_pid, name, name_order, has_songs, sort_order, artist_order, sort_name, artist_count_calc, item_count)
             VALUES (?, 2, ?, ?, ?, ?, 1, ?, ?, ?, 1, 1)",
            params![album_pid, track_pid, artist_pid, album, order, order, album_artist_order, album],
        )?;
        order
    } else {
        tx.execute("UPDATE album SET item_count = item_count + 1 WHERE pid = ?", [album_pid])?;
        tx.query_row("SELECT name_order FROM album WHERE pid = ?", [album_pid], |r| r.get(0))?
    };
    Ok((album_order, album_artist_order))
}

struct SqlIds {
    track_pid: i64,
    template_pid: i64,
    album_pid: i64,
    album_is_new: bool,
    artist_pid: i64,
    artist_is_new: bool,
    artwork_id: Option<i64>,
    /// Kind description if the template is of another kind (None: the template's).
    kind_name: Option<String>,
}

/// Entity with its own ordering: table, name column, sort key column, order column,
/// and the columns (e.g. in `item`) that mirror the same order.
pub(crate) struct Entity {
    table: &'static str,
    name_col: &'static str,
    key_col: &'static str,
    order_col: &'static str,
    mirrors: &'static [(&'static str, &'static str)],
}

pub(crate) const ENT_TRACK_ARTIST: Entity = Entity {
    table: "track_artist",
    name_col: "name",
    key_col: "sort_name",
    order_col: "name_order",
    mirrors: &[("item", "artist_order")],
};
pub(crate) const ENT_ARTIST: Entity = Entity {
    table: "artist",
    name_col: "name",
    key_col: "sort_name",
    order_col: "name_order",
    mirrors: &[("item", "album_artist_order"), ("album", "artist_order")],
};
pub(crate) const ENT_ALBUM: Entity = Entity {
    table: "album",
    name_col: "name",
    key_col: "sort_name",
    order_col: "name_order",
    mirrors: &[("item", "album_order"), ("album", "sort_order")],
};
pub(crate) const ENT_COMPOSER: Entity = Entity {
    table: "composer",
    name_col: "name",
    key_col: "sort_name",
    order_col: "name_order",
    mirrors: &[("item", "composer_order")],
};

/// Finds the entity by name or creates it (pid = max + 1). Returns (pid, order).
pub(crate) fn entity(
    tx: &Connection,
    e: &Entity,
    name: &str,
    insert: impl FnOnce(&Connection, i64, i64) -> rusqlite::Result<()>,
) -> Result<(i64, i64)> {
    let found: Option<(i64, i64)> = tx
        .query_row(
            &format!("SELECT pid, {} FROM {} WHERE {} = ?", e.order_col, e.table, e.name_col),
            [name],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    if let Some(f) = found {
        return Ok(f);
    }
    let order = insert_position(tx, e, name)?;
    let pid: i64 = tx.query_row(&format!("SELECT COALESCE(MAX(pid), 0) + 1 FROM {}", e.table), [], |r| r.get(0))?;
    insert(tx, pid, order)?;
    Ok((pid, order))
}

/// Computes the order of a new entity and shifts the ones after it by +100
/// (in its table and in the mirror columns), so the existing order is preserved.
fn insert_position(tx: &Connection, e: &Entity, key: &str) -> Result<i64> {
    let mut rows: Vec<(String, i64)> = tx
        .prepare(&format!(
            "SELECT COALESCE({k}, {n}, ''), {o} FROM {t} WHERE {o} IS NOT NULL AND {o} > 0 ORDER BY {o}",
            k = e.key_col,
            n = e.name_col,
            o = e.order_col,
            t = e.table
        ))?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    rows.sort_by_key(|r| r.1);
    let k = sort_key(key);
    let pos = rows.iter().find(|(name, _)| sort_key(name) > k).map(|r| r.1);
    match pos {
        None => Ok(rows.last().map(|r| r.1).unwrap_or(0) + 100),
        Some(p) => {
            tx.execute(&format!("UPDATE {t} SET {o} = {o} + 100 WHERE {o} >= ?", t = e.table, o = e.order_col), [p])?;
            for (t, c) in e.mirrors {
                tx.execute(&format!("UPDATE {t} SET {c} = {c} + 100 WHERE {c} >= ?"), [p])?;
            }
            Ok(p)
        }
    }
}

/// Title order: reuses that of an identical title; otherwise inserts and shifts.
pub(crate) fn order_for_item_title(tx: &Connection, title: &str) -> Result<i64> {
    let rows: Vec<(String, i64)> = tx
        .prepare("SELECT COALESCE(sort_title, title, ''), title_order FROM item WHERE title_order > 0 ORDER BY title_order")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let k = sort_key(title);
    if let Some((_, o)) = rows.iter().find(|(n, _)| sort_key(n) == k) {
        return Ok(*o);
    }
    match rows.iter().find(|(n, _)| sort_key(n) > k).map(|r| r.1) {
        None => Ok(rows.last().map(|r| r.1).unwrap_or(0) + 100),
        Some(p) => {
            tx.execute("UPDATE item SET title_order = title_order + 100 WHERE title_order >= ?", [p])?;
            Ok(p)
        }
    }
}

/// Finds or creates a genre. Returns (id, position).
pub(crate) fn genre(tx: &Connection, name: &str) -> Result<(i64, i64)> {
    if let Some(found) = tx
        .query_row("SELECT id, genre_order FROM genre_map WHERE genre = ?", [name], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?
    {
        return Ok(found);
    }
    let rows: Vec<(String, i64)> = tx
        .prepare("SELECT genre, genre_order FROM genre_map ORDER BY genre_order")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let k = sort_key(name);
    let pos = match rows.iter().find(|(g, _)| sort_key(g) > k).map(|r| r.1) {
        None => rows.last().map(|r| r.1).unwrap_or(0) + 1,
        Some(p) => {
            tx.execute("UPDATE genre_map SET genre_order = genre_order + 1 WHERE genre_order >= ?", [p])?;
            tx.execute("UPDATE item SET genre_order = genre_order + 100 WHERE genre_order >= ?", [p * 100])?;
            p
        }
    };
    let id: i64 = tx.query_row("SELECT COALESCE(MAX(id), 0) + 1 FROM genre_map", [], |r| r.get(0))?;
    tx.execute(
        "INSERT INTO genre_map (id, genre, genre_order, has_music, artist_count_calc, album_count_calc) VALUES (?, ?, ?, 1, 1, 1)",
        params![id, name, pos],
    )?;
    Ok((id, pos))
}
