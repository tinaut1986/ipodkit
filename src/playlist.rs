//! Regular (non-smart) playlists of an iPod nano 6G.
//!
//! Each playlist lives in two places with the same id:
//! - iTunesCDB: an mhyp in mhsd 2/3 (whichever exist), with an mhod 1 (name), the
//!   settings mhods 100/102 (copied from the master playlist, as libgpod does) and one
//!   mhip per song;
//! - Library.itdb: a `container` row (pid = mhyp id) and its songs in
//!   `item_to_container`, with `physical_order` numbered consecutively from 0.
//!
//! The master playlist cannot be modified. Smart playlists (see [`crate::smart`]) can be
//! renamed and deleted, but their songs are decided by their rules.

use crate::add::{
    dataset_list, hu32, hu64, mhod_string, mhod_type, now_unix, random_u64, set_u32, set_u64, set_u8, sort_key, CF_EPOCH,
};
use crate::tree::{Body, Chunk};
use crate::writer::{DbFile, HashAbKey};
use crate::{fmt_err, Error, Ipod, Result};
use rusqlite::{params, Connection, Transaction};
use std::collections::{HashMap, HashSet};

/// A playlist as the user sees it.
#[derive(Debug, Clone)]
pub struct PlaylistSummary {
    pub id: u64,
    pub name: String,
    pub is_master: bool,
    pub is_smart: bool,
    /// Songs in the playlist, in order, by dbid (= `item.pid`).
    pub tracks: Vec<u64>,
}

/// mhsds where regular playlists live.
pub(crate) const PLAYLIST_SETS: [u32; 2] = [2, 3];
/// "Manual" sort order (the playlist's own order).
pub(crate) const SORT_MANUAL: u32 = 1;

fn is_master(p: &Chunk) -> bool {
    p.header.get(0x14).is_some_and(|&b| b != 0)
}

pub(crate) fn is_smart(p: &Chunk) -> bool {
    p.children().iter().any(|c| &c.tag == b"mhod" && matches!(mhod_type(c), 50 | 51))
}

/// Highest object id (mhit/mhia/mhii/mhip) and highest mhip position, to number new ones.
pub(crate) fn scan_ids(db: &DbFile) -> (u32, u32) {
    let (mut max_id, mut max_pos) = (0u32, 0u32);
    for sd in &db.datasets {
        for list in sd.children() {
            for it in list.children() {
                match &it.tag {
                    b"mhit" => max_id = max_id.max(hu32(it, 0x10)).max(hu32(it, 0x1F4)),
                    b"mhia" | b"mhii" => max_id = max_id.max(hu32(it, 0x10)),
                    b"mhyp" => {
                        for ip in it.children().iter().filter(|c| &c.tag == b"mhip") {
                            max_id = max_id.max(hu32(ip, 0x14));
                            for m in ip.children().iter().filter(|m| mhod_type(m) == 100) {
                                if let Body::Leaf(d) = &m.body {
                                    if d.len() >= 4 {
                                        max_pos = max_pos.max(u32::from_le_bytes(d[0..4].try_into().unwrap()));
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
    (max_id, max_pos)
}

/// Builds mhips (playlist entries) for songs, with new ids and positions.
pub(crate) struct MhipMaker {
    template: Chunk,
    track_ids: HashMap<u64, u32>,
    next_id: u32,
    next_pos: u32,
    mac: u32,
}

impl MhipMaker {
    pub(crate) fn new(db: &DbFile, mac: u32) -> Result<Self> {
        // dbid -> mhit id
        let track_ids: HashMap<u64, u32> = db
            .datasets
            .iter()
            .filter(|d| d.header_u32(12) == Some(1))
            .flat_map(|d| d.children().iter().flat_map(|l| l.children()))
            .map(|t| (hu64(t, 0x70), hu32(t, 0x10)))
            .collect();
        // mhip template: one from the master playlist (blank if it has no songs).
        let template = db
            .datasets
            .iter()
            .filter(|d| PLAYLIST_SETS.contains(&d.header_u32(12).unwrap_or(0)))
            .flat_map(|d| d.children().iter().flat_map(|l| l.children()))
            .filter(|p| is_master(p))
            .find_map(|p| p.children().iter().find(|c| &c.tag == b"mhip").cloned())
            .unwrap_or_else(crate::blank::playlist_item);
        let (next_id, next_pos) = scan_ids(db);
        Ok(MhipMaker { template, track_ids, next_id, next_pos, mac })
    }

    /// mhit id of a song.
    pub(crate) fn track_id(&self, dbid: u64) -> Result<u32> {
        self.track_ids.get(&dbid).copied().ok_or_else(|| Error::NotFound(format!("song with dbid {dbid:#x}")))
    }

    pub(crate) fn make(&mut self, dbid: u64) -> Result<Chunk> {
        let tid = self.track_id(dbid)?;
        self.next_id += 1;
        self.next_pos += 1;
        let mut ip = self.template.clone();
        set_u32(&mut ip, 0x14, self.next_id);
        set_u32(&mut ip, 0x18, tid);
        set_u32(&mut ip, 0x1C, self.mac);
        set_u64(&mut ip, 0x2C, dbid);
        set_u64(&mut ip, 0x3C, random_u64());
        let pos = self.next_pos;
        for m in ip.children_mut().into_iter().flatten().filter(|m| mhod_type(m) == 100) {
            if let Body::Leaf(data) = &mut m.body {
                data[0..4].copy_from_slice(&pos.to_le_bytes());
            }
        }
        Ok(ip)
    }
}

/// Copies (one per mhsd 2/3) of a regular playlist; fails if it does not exist or cannot be modified.
fn user_lists(db: &mut DbFile, id: u64) -> Result<Vec<&mut Chunk>> {
    let lists = any_lists(db, id)?;
    if lists.iter().any(|p| is_smart(p)) {
        return fmt_err("this is a smart playlist: its songs are decided by its rules");
    }
    Ok(lists)
}

/// Copies (one per mhsd 2/3) of a regular or smart playlist; fails if it does not exist or is the master.
pub(crate) fn any_lists(db: &mut DbFile, id: u64) -> Result<Vec<&mut Chunk>> {
    let mut found = Vec::new();
    for sd in db.datasets.iter_mut().filter(|d| PLAYLIST_SETS.contains(&d.header_u32(12).unwrap_or(0))) {
        for l in sd.children_mut().into_iter().flatten() {
            for p in l.children_mut().into_iter().flatten().filter(|p| &p.tag == b"mhyp" && hu64(p, 0x1C) == id) {
                found.push(p);
            }
        }
    }
    if found.is_empty() {
        return Err(Error::NotFound(format!("playlist {id:#x}")));
    }
    if found.iter().any(|p| is_master(p)) {
        return fmt_err("the master playlist cannot be modified");
    }
    Ok(found)
}

/// Current date in both formats: (Mac 1904 for iTunesCDB, Core Foundation 2001 for SQLite).
pub(crate) fn now_dates() -> (u32, i64) {
    let now = now_unix();
    (crate::itunesdb::unix_to_mac(now), now - CF_EPOCH)
}

impl Ipod {
    /// Every playlist: master, regular and smart.
    pub fn playlists(&self) -> Result<Vec<PlaylistSummary>> {
        let db = self.database()?;
        let dbid: HashMap<u32, u64> = db.tracks.iter().map(|t| (t.id, t.dbid)).collect();
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for p in db.playlists.iter().chain(&db.podcast_playlists).chain(&db.smart_playlists) {
            if !seen.insert(p.id) {
                continue; // the same playlist in mhsd 2 and 3
            }
            out.push(PlaylistSummary {
                id: p.id,
                name: p.name.clone().unwrap_or_default(),
                is_master: p.is_master,
                is_smart: p.is_smart,
                tracks: p.track_ids.iter().filter_map(|i| dbid.get(i).copied()).collect(),
            });
        }
        Ok(out)
    }

    /// Finds a playlist by id (decimal or 0x…) or by exact name (case-insensitive).
    pub fn find_playlist(&self, query: &str) -> Result<PlaylistSummary> {
        let all = self.playlists()?;
        let q = query.trim();
        let as_id = q
            .strip_prefix("0x")
            .map(|h| u64::from_str_radix(h, 16).ok())
            .unwrap_or_else(|| q.parse::<u64>().ok().or_else(|| q.parse::<i64>().ok().map(|v| v as u64)));
        if let Some(id) = as_id {
            if let Some(p) = all.iter().find(|p| p.id == id) {
                return Ok(p.clone());
            }
        }
        let matches: Vec<&PlaylistSummary> = all.iter().filter(|p| p.name.to_lowercase() == q.to_lowercase()).collect();
        match matches.len() {
            0 => Err(Error::NotFound(format!("playlist '{q}'"))),
            1 => Ok(matches[0].clone()),
            n => fmt_err(format!("there are {n} playlists named '{q}': give its id")),
        }
    }

    /// Creates an empty playlist and returns its id.
    pub fn create_playlist(&self, name: &str, rnd: &[u8; 23]) -> Result<u64> {
        self.create_list(name, Vec::new(), &[], rnd)
    }

    /// Creates a playlist with extra mhods (e.g. the rules of a smart playlist) and songs.
    pub(crate) fn create_list(&self, name: &str, extra: Vec<Chunk>, dbids: &[u64], rnd: &[u8; 23]) -> Result<u64> {
        let name = check_name(name)?;
        let mut db = self.read_db()?;
        let (mac, cf) = now_dates();
        let mut mhips = Vec::new();
        if !dbids.is_empty() {
            let mut maker = MhipMaker::new(&db, mac)?;
            for &d in dbids {
                mhips.push(maker.make(d)?);
            }
        }

        let mut used: HashSet<u64> = HashSet::new();
        for sd in &db.datasets {
            for l in sd.children() {
                for p in l.children().iter().filter(|p| &p.tag == b"mhyp") {
                    used.insert(hu64(p, 0x1C));
                }
            }
        }
        let id = loop {
            let v = random_u64() & 0x7FFF_FFFF_FFFF_FFFF; // positive in SQLite
            if v != 0 && !used.contains(&v) {
                break v;
            }
        };

        let mut created = 0;
        for kind in PLAYLIST_SETS {
            let Some(lists) = dataset_list(&mut db, kind) else { continue };
            let Some(master) = lists.iter().find(|p| is_master(p)) else { continue };
            let mut p = Chunk { tag: *b"mhyp", header: master.header.clone(), body: Body::Children(Vec::new()) };
            set_u8(&mut p, 0x14, 0); // not the master
            set_u32(&mut p, 0x18, mac); // created
            set_u64(&mut p, 0x1C, id);
            set_u32(&mut p, 0x2C, SORT_MANUAL);
            set_u32(&mut p, 0x50, 0); // no special kind
            set_u32(&mut p, 0x58, mac); // modified
            let mut ch = vec![mhod_string(1, name)];
            ch.extend(master.children().iter().filter(|c| &c.tag == b"mhod" && matches!(mhod_type(c), 100 | 102)).cloned());
            ch.extend(extra.iter().cloned());
            ch.extend(mhips.iter().cloned());
            p.body = Body::Children(ch);
            lists.push(p);
            created += 1;
        }
        if created == 0 {
            return fmt_err("master playlist not found in iTunesCDB");
        }

        self.with_library(|tx| {
            tx.execute(
                "INSERT INTO container (pid, distinguished_kind, date_created, date_modified, name, name_order, parent_pid,
                    media_kinds, workout_template_id, is_hidden, smart_is_folder, smart_is_dynamic, smart_is_filtered,
                    smart_is_genius, smart_enabled_only, smart_is_limited, smart_limit_kind, smart_limit_order,
                    smart_evaluation_order, smart_limit_value, smart_reverse_limit_order)
                 VALUES (?, 0, ?, ?, ?, 0, 0, 1, 0, 0, 0, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL)",
                params![id as i64, cf, cf, name],
            )?;
            for (pos, &d) in dbids.iter().enumerate() {
                tx.execute(
                    "INSERT INTO item_to_container (item_pid, container_pid, physical_order) VALUES (?, ?, ?)",
                    params![d as i64, id as i64, pos as i64],
                )?;
            }
            renumber_names(tx)
        })?;
        // Playback settings: iTunes adds one row per playlist and the iPod hides playlists without one.
        self.dynamic()?.execute(
            "INSERT OR REPLACE INTO container_ui (container_pid, play_order, is_reversed, album_field_order, repeat_mode,
                shuffle_items, has_been_shuffled)
             VALUES (?, ?, 0, 1, 0, 0, 0)",
            params![id as i64, SORT_MANUAL],
        )?;
        self.write_db(&db, rnd)?;
        Ok(id)
    }

    /// Renames a playlist.
    pub fn rename_playlist(&self, id: u64, name: &str, rnd: &[u8; 23]) -> Result<()> {
        let name = check_name(name)?;
        let mut db = self.read_db()?;
        let (mac, cf) = now_dates();
        for p in any_lists(&mut db, id)? {
            set_u32(p, 0x58, mac);
            let ch = p.children_mut().unwrap();
            match ch.iter_mut().find(|c| &c.tag == b"mhod" && mhod_type(c) == 1) {
                Some(m) => *m = mhod_string(1, name),
                None => ch.insert(0, mhod_string(1, name)),
            }
        }
        self.with_library(|tx| {
            tx.execute("UPDATE container SET name = ?, date_modified = ? WHERE pid = ?", params![name, cf, id as i64])?;
            renumber_names(tx)
        })?;
        self.write_db(&db, rnd)
    }

    /// Deletes a playlist (its songs stay on the iPod).
    pub fn delete_playlist(&self, id: u64, rnd: &[u8; 23]) -> Result<()> {
        let mut db = self.read_db()?;
        any_lists(&mut db, id)?; // checks that it exists and can be deleted
        for kind in PLAYLIST_SETS {
            if let Some(lists) = dataset_list(&mut db, kind) {
                lists.retain(|p| !(&p.tag == b"mhyp" && hu64(p, 0x1C) == id));
            }
        }
        self.with_library(|tx| {
            tx.execute("DELETE FROM item_to_container WHERE container_pid = ?", [id as i64])?;
            tx.execute("DELETE FROM container_seed WHERE container_pid = ?", [id as i64])?;
            tx.execute("DELETE FROM container WHERE pid = ?", [id as i64])?;
            renumber_names(tx)
        })?;
        self.dynamic()?.execute("DELETE FROM container_ui WHERE container_pid = ?", [id as i64])?;
        self.write_db(&db, rnd)
    }

    /// Appends songs (by dbid) to a playlist. Songs already in it are skipped.
    /// Returns how many were added.
    pub fn add_to_playlist(&self, id: u64, dbids: &[u64], rnd: &[u8; 23]) -> Result<usize> {
        let mut db = self.read_db()?;
        let (mac, cf) = now_dates();
        let mut maker = MhipMaker::new(&db, mac)?;
        for &d in dbids {
            maker.track_id(d)?;
        }

        let lists = user_lists(&mut db, id)?;
        let present: HashSet<u32> =
            lists[0].children().iter().filter(|c| &c.tag == b"mhip").map(|c| hu32(c, 0x18)).collect();
        let mut new_dbids = Vec::new();
        let mut mhips = Vec::new();
        for &d in dbids {
            if present.contains(&maker.track_id(d)?) || new_dbids.contains(&d) {
                continue;
            }
            mhips.push(maker.make(d)?);
            new_dbids.push(d);
        }
        if new_dbids.is_empty() {
            return Ok(0);
        }
        for p in lists {
            set_u32(p, 0x58, mac);
            p.children_mut().unwrap().extend(mhips.iter().cloned());
        }

        self.with_library(|tx| {
            let mut pos: i64 = tx.query_row(
                "SELECT COALESCE(MAX(physical_order), -1) + 1 FROM item_to_container WHERE container_pid = ?",
                [id as i64],
                |r| r.get(0),
            )?;
            for &d in &new_dbids {
                tx.execute(
                    "INSERT INTO item_to_container (item_pid, container_pid, physical_order) VALUES (?, ?, ?)",
                    params![d as i64, id as i64, pos],
                )?;
                pos += 1;
            }
            tx.execute("UPDATE container SET date_modified = ? WHERE pid = ?", params![cf, id as i64])?;
            Ok(())
        })?;
        self.write_db(&db, rnd)?;
        Ok(new_dbids.len())
    }

    /// Removes songs (by dbid) from a playlist; does not delete them from the iPod. Returns how many were removed.
    pub fn remove_from_playlist(&self, id: u64, dbids: &[u64], rnd: &[u8; 23]) -> Result<usize> {
        let mut db = self.read_db()?;
        let (mac, cf) = now_dates();
        let remove: HashSet<u64> = dbids.iter().copied().collect();
        let mut removed = 0;
        for (i, p) in user_lists(&mut db, id)?.into_iter().enumerate() {
            let ch = p.children_mut().unwrap();
            let n = ch.len();
            ch.retain(|c| !(&c.tag == b"mhip" && remove.contains(&hu64(c, 0x2C))));
            if i == 0 {
                removed = n - ch.len();
            }
            set_u32(p, 0x58, mac);
        }
        if removed == 0 {
            return Ok(0);
        }
        self.with_library(|tx| {
            for &d in &remove {
                tx.execute("DELETE FROM item_to_container WHERE container_pid = ? AND item_pid = ?", params![id as i64, d as i64])?;
            }
            renumber_items(tx, id as i64)?;
            tx.execute("UPDATE container SET date_modified = ? WHERE pid = ?", params![cf, id as i64])?;
            Ok(())
        })?;
        self.write_db(&db, rnd)?;
        Ok(removed)
    }

    pub(crate) fn read_db(&self) -> Result<DbFile> {
        DbFile::parse(&std::fs::read(self.itunesdb_path()?)?)
    }

    pub(crate) fn write_db(&self, db: &DbFile, rnd: &[u8; 23]) -> Result<()> {
        let uuid = self.hashab_uuid()?;
        std::fs::write(self.itunesdb_path()?, db.to_file(Some(HashAbKey { uuid: &uuid, rnd }))?)?;
        Ok(())
    }

    fn dynamic(&self) -> Result<Connection> {
        Ok(Connection::open(self.itlp_dir().join("Dynamic.itdb"))?)
    }

    pub(crate) fn with_library(&self, f: impl FnOnce(&Transaction) -> Result<()>) -> Result<()> {
        let mut lib = Connection::open(self.itlp_dir().join("Library.itdb"))?;
        let tx = lib.transaction()?;
        f(&tx)?;
        tx.commit()?;
        Ok(())
    }
}

fn check_name(name: &str) -> Result<&str> {
    let n = name.trim();
    if n.is_empty() {
        return fmt_err("the playlist name cannot be empty");
    }
    Ok(n)
}

/// `container.name_order`: the master playlist first (100) and the rest by name (200, 300…), as iTunes does.
fn renumber_names(tx: &Transaction) -> Result<()> {
    let master: i64 = tx.query_row("SELECT primary_container_pid FROM db_info", [], |r| r.get(0))?;
    let mut rows: Vec<(i64, String)> = tx
        .prepare("SELECT pid, COALESCE(name, '') FROM container WHERE pid != ?")?
        .query_map([master], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    rows.sort_by(|a, b| sort_key(&a.1).cmp(&sort_key(&b.1)).then(a.0.cmp(&b.0)));
    tx.execute("UPDATE container SET name_order = 100 WHERE pid = ?", [master])?;
    for (i, (pid, _)) in rows.iter().enumerate() {
        tx.execute("UPDATE container SET name_order = ? WHERE pid = ?", params![(i as i64 + 2) * 100, pid])?;
    }
    Ok(())
}

/// Renumbers `item_to_container.physical_order` consecutively from 0, keeping the order.
pub(crate) fn renumber_items(tx: &Transaction, container: i64) -> Result<()> {
    let rows: Vec<i64> = tx
        .prepare("SELECT rowid FROM item_to_container WHERE container_pid = ? ORDER BY physical_order, rowid")?
        .query_map([container], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for (i, rowid) in rows.iter().enumerate() {
        tx.execute("UPDATE item_to_container SET physical_order = ? WHERE rowid = ?", params![i as i64, rowid])?;
    }
    Ok(())
}
