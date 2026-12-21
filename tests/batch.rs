//! Batches on a copy of the real database (testdata/, not in git).

use ipodkit::audio::TrackInfo;
use ipodkit::check::RepairOptions;
use ipodkit::edit::TrackEdit;
use ipodkit::ffi::*;
use ipodkit::smart::{NumField, NumOp, Rule, SmartRules};
use ipodkit::{hashab, Ipod};
use rusqlite::Connection;
use std::collections::BTreeMap;
use std::ffi::CString;
use std::path::{Path, PathBuf};
use std::ptr;
use std::time::Instant;

const RND: &[u8; 23] = &hashab::LIBGPOD_RND;

struct Fixture {
    ipod: Ipod,
    dir: PathBuf,
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn mp3() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/audio/sleep_away.mp3")
}

fn fixture(name: &str) -> Option<Fixture> {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/nano6g");
    if !src.join("iPod_Control/Artwork/ArtworkDB").exists() || !mp3().exists() {
        return None;
    }
    let dir = std::env::temp_dir().join(format!("ipodkit-batch-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let ipod = Ipod::open(src).unwrap().rewrite_copy(&dir, RND).unwrap();
    // Fake audio for the existing tracks (the copy has no music).
    for t in ipod.database().unwrap().tracks {
        let p = audio_path(&ipod, t.ipod_path().unwrap());
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, b"audio").unwrap();
    }
    Some(Fixture { ipod, dir })
}

fn audio_path(ipod: &Ipod, ipod_path: &str) -> PathBuf {
    let mut p = ipod.root.clone();
    p.extend(ipod_path.split(':').filter(|c| !c.is_empty()));
    p
}

/// Database contents (iTunes and Artwork) for comparison.
fn base(ipod: &Ipod) -> BTreeMap<PathBuf, Vec<u8>> {
    fn walk(base: &Path, d: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
        for e in std::fs::read_dir(d).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                walk(base, &p, out);
            } else {
                out.insert(p.strip_prefix(base).unwrap().to_path_buf(), std::fs::read(&p).unwrap());
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(&ipod.control_dir(), &ipod.itunes_dir(), &mut out);
    walk(&ipod.control_dir(), &ipod.artwork_dir(), &mut out);
    out
}

fn music_files(ipod: &Ipod) -> usize {
    std::fs::read_dir(ipod.control_dir().join("Music"))
        .unwrap()
        .map(|d| std::fs::read_dir(d.unwrap().path()).unwrap().count())
        .sum()
}

fn info(title: &str) -> TrackInfo {
    let mut i = TrackInfo::from_file(&mp3()).unwrap();
    i.title = title.into();
    i
}

fn check(ipod: &Ipod) {
    let v = ipod.verify_hashab().unwrap();
    assert!(v.cbk_ok && v.itunesdb_ok, "{v:?}");
    let c = Connection::open(ipod.itlp_dir().join("Library.itdb")).unwrap();
    let n: i64 = c.query_row("SELECT COUNT(*) FROM item", [], |r| r.get(0)).unwrap();
    assert_eq!(n as usize, ipod.database().unwrap().tracks.len());
    let ok: String = c.query_row("PRAGMA integrity_check", [], |r| r.get(0)).unwrap();
    assert_eq!(ok, "ok");
}

#[test]
fn commit_writes_everything_at_once() {
    let Some(f) = fixture("commit") else { return };
    let ipod = &f.ipod;
    let n0 = ipod.database().unwrap().tracks.len();
    let victim = ipod.database().unwrap().tracks[3].clone();
    let victim_audio = audio_path(ipod, victim.ipod_path().unwrap());
    let base0 = base(ipod);
    let music0 = music_files(ipod);

    let t = Instant::now();
    let b = ipod.batch().unwrap();
    let mut added = Vec::new();
    for i in 0..10 {
        added.push(b.add_track(&mp3(), &info(&format!("Batch {i}")), RND).unwrap());
    }
    b.edit_track(added[0].pid as u64, &TrackEdit { album: Some(Some("Batch album".into())), ..Default::default() }, RND)
        .unwrap();
    let pl = b.create_playlist("Batch playlist", RND).unwrap();
    let ids: Vec<u64> = added.iter().map(|a| a.pid as u64).collect();
    assert_eq!(b.add_to_playlist(pl, &ids, RND).unwrap(), 10);
    b.remove_track(victim.dbid, RND).unwrap();

    // Before the commit the iPod is unchanged except for the new audio; the removed one is still there.
    assert_eq!(base(ipod), base0);
    assert_eq!(ipod.database().unwrap().tracks.len(), n0);
    assert_eq!(music_files(ipod), music0 + 10);
    assert!(victim_audio.exists());
    assert_eq!(b.database().unwrap().tracks.len(), n0 + 10 - 1);
    let work = b.work_dir().to_path_buf();

    let s = b.commit().unwrap();
    let batch_time = t.elapsed();
    assert!(!work.exists());
    assert_eq!(s.audio_deleted, 1);
    assert!(s.written.iter().any(|p| p.ends_with("iTunesCDB")));
    assert!(s.written.last().unwrap().ends_with("iTunesCDB"), "{:?}", s.written);
    assert!(!victim_audio.exists());
    assert_eq!(music_files(ipod), music0 + 10 - 1);
    let db = ipod.database().unwrap();
    assert_eq!(db.tracks.len(), n0 + 9);
    assert!(db.tracks.iter().all(|t| t.dbid != victim.dbid));
    assert_eq!(ipod.track_tags(added[0].pid as u64).unwrap().album.as_deref(), Some("Batch album"));
    let p = ipod.playlists().unwrap().into_iter().find(|p| p.id == pl).unwrap();
    assert_eq!(p.tracks, ids);
    check(ipod);

    // The same without a batch, for comparison.
    let t = Instant::now();
    for i in 0..10 {
        ipod.add_track(&mp3(), &info(&format!("No batch {i}")), RND).unwrap();
    }
    eprintln!("10 tracks: batched {batch_time:?} (includes edit, playlist and removal), unbatched {:?}", t.elapsed());
    check(ipod);
}

#[test]
fn abort_or_drop_leaves_the_ipod_unchanged() {
    let Some(f) = fixture("abort") else { return };
    let ipod = &f.ipod;
    let base0 = base(ipod);
    let music0 = music_files(ipod);
    let victim = ipod.database().unwrap().tracks[0].clone();
    let victim_audio = audio_path(ipod, victim.ipod_path().unwrap());

    let b = ipod.batch().unwrap();
    b.add_track(&mp3(), &info("Aborted 1"), RND).unwrap();
    b.add_track(&mp3(), &info("Aborted 2"), RND).unwrap();
    b.remove_track(victim.dbid, RND).unwrap();
    b.create_playlist("Aborted", RND).unwrap();
    assert_eq!(music_files(ipod), music0 + 2);
    let work = b.work_dir().to_path_buf();
    b.abort().unwrap();
    assert!(!work.exists());
    assert_eq!(base(ipod), base0);
    assert_eq!(music_files(ipod), music0);
    assert!(victim_audio.exists());

    // Dropping it without committing is the same as aborting.
    {
        let b = ipod.batch().unwrap();
        b.add_track(&mp3(), &info("Dropped"), RND).unwrap();
        assert_eq!(music_files(ipod), music0 + 1);
    }
    assert_eq!(base(ipod), base0);
    assert_eq!(music_files(ipod), music0);

    // Empty batch: writes nothing.
    let s = ipod.batch().unwrap().commit().unwrap();
    assert!(s.written.is_empty() && s.removed.is_empty() && s.audio_deleted == 0);
    assert_eq!(base(ipod), base0);

    // Batches cannot be nested.
    let b = ipod.batch().unwrap();
    assert!(b.batch().is_err());
}

#[test]
fn add_and_remove_in_the_same_batch() {
    let Some(f) = fixture("same") else { return };
    let ipod = &f.ipod;
    let music0 = music_files(ipod);
    let n0 = ipod.database().unwrap().tracks.len();
    let b = ipod.batch().unwrap();
    let a = b.add_track(&mp3(), &info("Ephemeral"), RND).unwrap();
    assert_eq!(music_files(ipod), music0 + 1);
    b.remove_track(a.pid as u64, RND).unwrap();
    assert_eq!(music_files(ipod), music0, "audio of a track added and removed in the batch is deleted right away");
    let s = b.commit().unwrap();
    assert_eq!(s.audio_deleted, 0);
    assert_eq!(ipod.database().unwrap().tracks.len(), n0);
    check(ipod);
}

#[test]
fn batch_from_c() {
    let Some(f) = fixture("c") else { return };
    let n0 = f.ipod.database().unwrap().tracks.len();
    let base0 = base(&f.ipod);
    unsafe {
        let mut h = ptr::null_mut();
        let root = CString::new(f.dir.to_str().unwrap()).unwrap();
        assert_eq!(ipodkit_open(root.as_ptr(), &mut h), IPODKIT_OK);
        let path = CString::new(mp3().to_str().unwrap()).unwrap();

        // Aborted.
        let mut b = ptr::null_mut();
        assert_eq!(ipodkit_batch_begin(h, &mut b), IPODKIT_OK);
        let w = ipodkit_batch_ipod(b);
        assert!(!w.is_null() && w != h as *const _);
        assert_eq!(ipodkit_add_track(w, path.as_ptr(), ptr::null(), ptr::null(), ptr::null_mut()), IPODKIT_OK);
        assert_eq!(ipodkit_batch_abort(b), IPODKIT_OK);
        assert_eq!(base(&f.ipod), base0);

        // Committed.
        assert_eq!(ipodkit_batch_begin(h, &mut b), IPODKIT_OK);
        let w = ipodkit_batch_ipod(b);
        for _ in 0..3 {
            assert_eq!(ipodkit_add_track(w, path.as_ptr(), ptr::null(), ptr::null(), ptr::null_mut()), IPODKIT_OK);
        }
        let mut wb = ptr::null_mut();
        assert_eq!(ipodkit_batch_begin(w, &mut wb), IPODKIT_ERR_FORMAT);
        assert_eq!(ipodkit_batch_commit(b), IPODKIT_OK);
        assert_eq!(f.ipod.database().unwrap().tracks.len(), n0 + 3);
        assert_eq!(ipodkit_batch_commit(ptr::null_mut()), IPODKIT_ERR_ARGUMENT);
        assert_eq!(ipodkit_batch_abort(ptr::null_mut()), IPODKIT_OK);
        assert!(ipodkit_batch_ipod(ptr::null()).is_null());
        ipodkit_close(h);
    }
    check(&f.ipod);
}

#[test]
fn empties_the_library_and_fills_it_again() {
    let Some(f) = fixture("empty") else { return };
    let ipod = &f.ipod;
    // The test database has unused covers: without them, no cover is left either.
    ipod.repair(&RepairOptions::default(), RND).unwrap();
    let list = ipod.create_playlist("Regular", RND).unwrap();
    let rules = SmartRules { rules: vec![Rule::Number { field: NumField::Year, op: NumOp::GreaterThan, value: 1900 }], ..Default::default() };
    let smart = ipod.create_smart_playlist("Smart", &rules, RND).unwrap();
    assert!(!ipod.find_playlist("Smart").unwrap().tracks.is_empty());

    // Remove every track, with a smart playlist to refresh.
    let b = ipod.batch().unwrap();
    for t in ipod.database().unwrap().tracks {
        b.remove_track(t.dbid, RND).unwrap();
    }
    assert_eq!(b.refresh_smart_playlists(RND).unwrap(), vec![(smart, 0)]);
    b.commit().unwrap();
    assert!(ipod.database().unwrap().tracks.is_empty());
    assert_eq!(music_files(ipod), 0);
    assert_eq!(ipod.smart_rules(smart).unwrap(), rules);
    assert!(ipod.playlists().unwrap().iter().all(|p| p.tracks.is_empty()));
    check(ipod);
    assert_eq!(ipod.check().unwrap(), vec![]);

    // Add the first tracks again, of every kind.
    let b = ipod.batch().unwrap();
    let mut pids = Vec::new();
    for (i, file) in ["sleep_away.m4a", "sleep_away.mp3", "sleep_away_alac.m4a"].into_iter().enumerate() {
        let path = mp3().with_file_name(file);
        let mut info = TrackInfo::from_file(&path).unwrap();
        info.title = format!("Track {i}");
        info.year = 2004;
        pids.push(b.add_track(&path, &info, RND).unwrap().pid as u64);
    }
    b.add_to_playlist(list, &pids[..1], RND).unwrap();
    assert_eq!(b.refresh_smart_playlists(RND).unwrap(), vec![(smart, 3)]);
    b.commit().unwrap();
    let db = ipod.database().unwrap();
    assert_eq!(db.tracks.len(), 3);
    assert_eq!((db.albums.len(), db.artists.len()), (1, 1));
    let lists = ipod.playlists().unwrap();
    assert_eq!(lists.iter().find(|p| p.is_master).unwrap().tracks, pids);
    assert_eq!(ipod.find_playlist("Regular").unwrap().tracks, pids[..1]);
    assert_eq!(ipod.find_playlist("Smart").unwrap().tracks, pids);
    for &p in &pids {
        assert!(ipod.track_artwork(p, 0).unwrap().is_some());
    }
    check(ipod);
    assert_eq!(ipod.check().unwrap(), vec![]);
}
