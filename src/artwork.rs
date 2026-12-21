//! Cover art: `iPod_Control/Artwork/ArtworkDB` + `F<format>_<n>.ithmb` files.
//!
//! ```text
//! mhfd                         header (0x1C: next free image id)
//! ├─ mhsd 1 → mhli → mhii*     images: id (0x10), track dbid (0x14), original size + 1 (0x30)
//! │                 └─ mhod 2 → mhni   one per format: format (0x10), offset in the .ithmb (0x14),
//! │                                    size (0x18), height (0x20), width (0x22) + mhod 3 with the file
//! ├─ mhsd 2 → mhla             (photo albums; empty on a music nano)
//! └─ mhsd 3 → mhlf → mhif*     formats: id (0x10), bytes per image (0x14)
//! ```
//! Images are stored as little-endian RGB565, one after another in each `.ithmb`.

use crate::tree::{Body, Chunk};
use crate::{fmt_err, Error, Result};
use image::imageops::FilterType;
use image::RgbImage;
use std::io::Write;
use std::path::{Path, PathBuf};

/// Maximum distance (mean per channel, 0–255) for two covers to be considered the same.
pub const MATCH_THRESHOLD: f64 = 20.0;

/// An iPod image format.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Format {
    pub id: u32,
    pub width: u32,
    pub height: u32,
    pub image_size: u32,
    /// Name of the .ithmb as listed in ArtworkDB (e.g. `F1073_1.ithmb`).
    pub file: String,
}

#[derive(Debug, Clone)]
pub struct ArtworkDb {
    pub header: Vec<u8>,
    pub datasets: Vec<Chunk>,
}

fn u32_at(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes(b[off..off + 4].try_into().unwrap())
}
fn u16_at(b: &[u8], off: usize) -> u16 {
    u16::from_le_bytes(b[off..off + 2].try_into().unwrap())
}

/// Data of the mhni inside a type-2 mhod (the mhni lives in the mhod's data).
fn mhni_of(m: &Chunk) -> Option<&[u8]> {
    match &m.body {
        Body::Leaf(d) if m.header_u32(12) == Some(2) && d.len() >= 0x2C && &d[..4] == b"mhni" => Some(d),
        _ => None,
    }
}

/// File name from the mhod 3 inside the mhni (`:F1073_1.ithmb`).
fn mhni_file(d: &[u8]) -> Option<String> {
    let hlen = u32_at(d, 4) as usize;
    let m = d.get(hlen..)?;
    if m.len() < 36 || &m[..4] != b"mhod" || u32_at(m, 12) != 3 {
        return None;
    }
    let len = u32_at(m, 24) as usize;
    let enc = u32_at(m, 28);
    let bytes = m.get(36..36 + len)?;
    let s = if enc == 2 {
        let u: Vec<u16> = bytes.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        String::from_utf16_lossy(&u)
    } else {
        String::from_utf8_lossy(bytes).into_owned()
    };
    Some(s.trim_start_matches(':').replace(':', "/"))
}

impl ArtworkDb {
    pub fn parse(file: &[u8]) -> Result<Self> {
        if file.len() < 12 || &file[..4] != b"mhfd" {
            return fmt_err("ArtworkDB does not start with 'mhfd'");
        }
        let hlen = u32_at(file, 4) as usize;
        let total = u32_at(file, 8) as usize;
        if total != file.len() || hlen > total {
            return fmt_err("inconsistent ArtworkDB size");
        }
        Ok(Self { header: file[..hlen].to_vec(), datasets: Chunk::parse_all(&file[hlen..])? })
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = self.header.clone();
        for d in &self.datasets {
            d.write(&mut out);
        }
        let n = self.datasets.len() as u32;
        out[0x14..0x18].copy_from_slice(&n.to_le_bytes());
        let total = out.len() as u32;
        out[8..12].copy_from_slice(&total.to_le_bytes());
        out
    }

    fn list(&self, kind: u32) -> Option<&[Chunk]> {
        let sd = self.datasets.iter().find(|d| d.header_u32(12) == Some(kind))?;
        Some(sd.children().first()?.children())
    }

    fn list_mut(&mut self, kind: u32) -> Option<&mut Vec<Chunk>> {
        let sd = self.datasets.iter_mut().find(|d| d.header_u32(12) == Some(kind))?;
        sd.children_mut()?.first_mut()?.children_mut()
    }

    /// Images (mhii).
    pub fn images(&self) -> &[Chunk] {
        self.list(1).unwrap_or(&[])
    }

    pub fn next_id(&self) -> u32 {
        u32_at(&self.header, 0x1C)
    }

    /// Formats, with their dimensions and file taken from an existing image.
    pub fn formats(&self) -> Result<Vec<Format>> {
        // Emptying a library removes every mhii from ArtworkDB. Fall back to a
        // numeric nano 6G template so the first new cover can recreate storage.
        let sample = match self.images().first() {
            Some(image) => image.clone(),
            None => Chunk::parse(include_bytes!("../assets/nano6_artwork_mhii_template.bin"), 0)?.0,
        };
        let mut out = Vec::new();
        for mhif in self.list(3).unwrap_or(&[]) {
            let id = mhif.header_u32(0x10).unwrap_or(0);
            let image_size = mhif.header_u32(0x14).unwrap_or(0);
            let ni = sample
                .children()
                .iter()
                .filter_map(mhni_of)
                .find(|d| u32_at(d, 0x10) == id)
                .ok_or_else(|| Error::Format(format!("format {id} has no reference mhni")))?;
            let (height, width) = (u16_at(ni, 0x20) as u32, u16_at(ni, 0x22) as u32);
            if width * height * 2 != image_size {
                return fmt_err(format!("format {id}: {width}x{height} does not match {image_size} bytes (not RGB565?)"));
            }
            let file = mhni_file(ni).ok_or_else(|| Error::Format(format!("format {id} has no file name")))?;
            out.push(Format { id, width, height, image_size, file });
        }
        Ok(out)
    }

    /// Adds an image for track `dbid`. `source` is the original image (JPEG/PNG).
    /// Writes the .ithmb files in `artwork_dir` and returns the image id.
    /// Does not save ArtworkDB: call `to_bytes` and write it afterwards.
    pub fn add_image(&mut self, artwork_dir: &Path, dbid: u64, source: &[u8]) -> Result<u32> {
        let img = image::load_from_memory(source).map_err(|e| Error::Format(format!("invalid image: {e}")))?;
        let formats = self.formats()?;
        let id = self.next_id();
        let mut mhii = match self.images().first() {
            Some(image) => image.clone(),
            None => Chunk::parse(include_bytes!("../assets/nano6_artwork_mhii_template.bin"), 0)?.0,
        };

        // Write each size at the end of its .ithmb.
        let mut offsets = Vec::new();
        for f in &formats {
            let px = render_rgb565(&img, f.width, f.height);
            let path = ithmb_path(artwork_dir, &f.file);
            let offset = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            if offset % f.image_size as u64 != 0 {
                return fmt_err(format!("{} size is not a multiple of {}", path.display(), f.image_size));
            }
            let mut file = std::fs::OpenOptions::new().create(true).append(true).open(&path)?;
            file.write_all(&px)?;
            offsets.push((f.id, offset as u32));
        }

        mhii.set_header_u32(0x10, id);
        if mhii.header.len() >= 0x1C {
            mhii.header[0x14..0x1C].copy_from_slice(&dbid.to_le_bytes());
        }
        mhii.set_header_u32(0x30, source.len() as u32 + 1);
        for m in mhii.children_mut().into_iter().flatten() {
            let fmt = mhni_of(m).map(|d| u32_at(d, 0x10));
            if let (Some(fmt), Body::Leaf(d)) = (fmt, &mut m.body) {
                if let Some((_, off)) = offsets.iter().find(|(f, _)| *f == fmt) {
                    d[0x14..0x18].copy_from_slice(&off.to_le_bytes());
                }
            }
        }
        self.list_mut(1).ok_or_else(|| Error::Format("ArtworkDB has no image list".into()))?.push(mhii);
        self.header[0x1C..0x20].copy_from_slice(&(id + 1).to_le_bytes());
        Ok(id)
    }

    /// Looks for an already stored image that is the same as `source`, as iTunes does so
    /// that tracks share a cover:
    /// 1. same original size (iTunes stores it in mhii 0x30 as size + 1);
    /// 2. visual confirmation on the smallest format, with some tolerance because iTunes scales
    ///    images with a different algorithm (same cover ≈ 10, different ≳ 36 in real tests).
    ///
    /// `prefer`: ids tried first (e.g. those of other tracks from the same album).
    pub fn find_existing(&self, artwork_dir: &Path, source: &[u8], prefer: &[u32]) -> Result<Option<u32>> {
        let size_tag = source.len() as u32 + 1;
        let mut candidates: Vec<u32> = self
            .images()
            .iter()
            .filter(|m| m.header_u32(0x30) == Some(size_tag))
            .filter_map(|m| m.header_u32(0x10))
            .collect();
        if candidates.is_empty() {
            return Ok(None);
        }
        candidates.sort_by_key(|id| !prefer.contains(id));

        let formats = self.formats()?;
        let small = formats.iter().min_by_key(|f| f.image_size).ok_or_else(|| Error::Format("no formats".into()))?;
        let img = image::load_from_memory(source).map_err(|e| Error::Format(format!("invalid image: {e}")))?;
        let ours = render_rgb565(&img, small.width, small.height);
        for id in candidates {
            let (_, _, px) = self.read_image(artwork_dir, id, small.id)?;
            if rgb565_distance(&ours, &px) < MATCH_THRESHOLD {
                return Ok(Some(id));
            }
        }
        Ok(None)
    }

    /// Changes an image's reference track (dbid, mhii 0x14).
    pub fn set_image_owner(&mut self, id: u32, dbid: u64) {
        if let Some(m) = self.list_mut(1).and_then(|l| l.iter_mut().find(|m| m.header_u32(0x10) == Some(id))) {
            if m.header.len() >= 0x1C {
                m.header[0x14..0x1C].copy_from_slice(&dbid.to_le_bytes());
            }
        }
    }

    /// An image's reference track (dbid).
    pub fn image_owner(&self, id: u32) -> Option<u64> {
        let m = self.images().iter().find(|m| m.header_u32(0x10) == Some(id))?;
        Some(u64::from_le_bytes(m.header.get(0x14..0x1C)?.try_into().ok()?))
    }

    /// Removes an image and compacts the .ithmb files: each file is rewritten with only the
    /// remaining images, in the same order, and their offsets are updated.
    /// Does not save ArtworkDB: call `to_bytes` and write it afterwards.
    pub fn remove_image(&mut self, artwork_dir: &Path, id: u32) -> Result<()> {
        let list = self.list_mut(1).ok_or_else(|| Error::Format("ArtworkDB has no image list".into()))?;
        let pos = list
            .iter()
            .position(|m| m.header_u32(0x10) == Some(id))
            .ok_or_else(|| Error::NotFound(format!("image {id}")))?;
        let removed = list.remove(pos);

        // Affected files: those of the removed image and of all remaining ones.
        let mut files: Vec<String> = removed.children().iter().filter_map(mhni_of).filter_map(mhni_file).collect();
        let mut old: std::collections::HashMap<String, Vec<u8>> = std::collections::HashMap::new();
        let mut new: std::collections::HashMap<String, Vec<u8>> = std::collections::HashMap::new();
        for m in list.iter() {
            files.extend(m.children().iter().filter_map(mhni_of).filter_map(mhni_file));
        }
        files.sort();
        files.dedup();
        for f in &files {
            old.insert(f.clone(), std::fs::read(ithmb_path(artwork_dir, f)).unwrap_or_default());
            new.insert(f.clone(), Vec::new());
        }

        for m in list.iter_mut() {
            for c in m.children_mut().into_iter().flatten() {
                let Some(file) = mhni_of(c).and_then(mhni_file) else { continue };
                let Body::Leaf(d) = &mut c.body else { continue };
                let (off, size) = (u32_at(d, 0x14) as usize, u32_at(d, 0x18) as usize);
                let src = old[&file]
                    .get(off..off + size)
                    .ok_or_else(|| Error::Format(format!("image {} outside {file}", u32_at(d, 0x10))))?;
                let dst = new.get_mut(&file).unwrap();
                d[0x14..0x18].copy_from_slice(&(dst.len() as u32).to_le_bytes());
                dst.extend_from_slice(src);
            }
        }

        // Atomic write of each file: temp file + rename.
        for (f, data) in &new {
            let path = ithmb_path(artwork_dir, f);
            let tmp = path.with_extension("ithmb.tmp");
            std::fs::write(&tmp, data)?;
            std::fs::rename(&tmp, &path)?;
        }
        Ok(())
    }

    /// Reads an already stored image (for checks): (width, height, RGB565 pixels).
    pub fn read_image(&self, artwork_dir: &Path, id: u32, format: u32) -> Result<(u32, u32, Vec<u8>)> {
        let mhii = self
            .images()
            .iter()
            .find(|m| m.header_u32(0x10) == Some(id))
            .ok_or_else(|| Error::NotFound(format!("image {id}")))?;
        let ni = mhii
            .children()
            .iter()
            .filter_map(mhni_of)
            .find(|d| u32_at(d, 0x10) == format)
            .ok_or_else(|| Error::NotFound(format!("format {format} of image {id}")))?;
        let (off, size) = (u32_at(ni, 0x14) as usize, u32_at(ni, 0x18) as usize);
        let (h, w) = (u16_at(ni, 0x20) as u32, u16_at(ni, 0x22) as u32);
        let file = std::fs::read(ithmb_path(artwork_dir, &mhni_file(ni).unwrap_or_default()))?;
        let px = file.get(off..off + size).ok_or_else(|| Error::Format("image outside the .ithmb".into()))?;
        Ok((w, h, px.to_vec()))
    }
}

/// Mean per-channel difference (0–255) between two RGB565 images of the same size.
pub fn rgb565_distance(a: &[u8], b: &[u8]) -> f64 {
    if a.len() != b.len() || a.is_empty() {
        return f64::MAX;
    }
    let ch = |v: u16| [((v >> 11) * 255 / 31) as i32, (((v >> 5) & 63) * 255 / 63) as i32, ((v & 31) * 255 / 31) as i32];
    let mut sum = 0u64;
    for (x, y) in a.chunks_exact(2).zip(b.chunks_exact(2)) {
        let (p, q) = (ch(u16::from_le_bytes([x[0], x[1]])), ch(u16::from_le_bytes([y[0], y[1]])));
        sum += (0..3).map(|i| (p[i] - q[i]).unsigned_abs() as u64).sum::<u64>();
    }
    sum as f64 / (a.len() / 2 * 3) as f64
}

fn ithmb_path(dir: &Path, file: &str) -> PathBuf {
    dir.join(file)
}

/// Scales the image to fill `w`×`h` (cropping the center if it is not square)
/// and converts it to little-endian RGB565.
pub fn render_rgb565(img: &image::DynamicImage, w: u32, h: u32) -> Vec<u8> {
    let rgb: RgbImage = if img.width() == w && img.height() == h {
        img.to_rgb8()
    } else {
        img.resize_to_fill(w, h, FilterType::Lanczos3).to_rgb8()
    };
    let mut out = Vec::with_capacity((w * h * 2) as usize);
    for p in rgb.pixels() {
        let [r, g, b] = p.0;
        let v: u16 = ((r as u16 >> 3) << 11) | ((g as u16 >> 2) << 5) | (b as u16 >> 3);
        out.extend_from_slice(&v.to_le_bytes());
    }
    out
}

/// Converts little-endian RGB565 to an RGB image (for checks or previews).
pub fn rgb565_to_image(w: u32, h: u32, px: &[u8]) -> RgbImage {
    RgbImage::from_fn(w, h, |x, y| {
        let i = ((y * w + x) * 2) as usize;
        let v = u16::from_le_bytes([px[i], px[i + 1]]);
        let (r, g, b) = (v >> 11, (v >> 5) & 63, v & 31);
        image::Rgb([(r * 255 / 31) as u8, (g * 255 / 63) as u8, (b * 255 / 31) as u8])
    })
}

/// A track's cover, ready to display.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cover {
    /// Image id in ArtworkDB.
    pub image_id: u32,
    pub width: u32,
    pub height: u32,
    /// 8-bit-per-channel RGB pixels, row by row (`width * height * 3` bytes).
    pub rgb: Vec<u8>,
}

impl Cover {
    /// Encodes the cover as PNG.
    pub fn to_png(&self) -> Result<Vec<u8>> {
        let img = RgbImage::from_raw(self.width, self.height, self.rgb.clone())
            .ok_or_else(|| Error::Format("inconsistent cover size".into()))?;
        let mut out = Vec::new();
        img.write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
            .map_err(|e| Error::Format(format!("cannot encode as PNG: {e}")))?;
        Ok(out)
    }
}

impl crate::Ipod {
    /// Cover of track `dbid`, or `None` if it has none. The iPod stores each cover in
    /// several sizes: the smallest one at least `min_size` pixels wide is chosen
    /// (with 0, or if none is big enough, the largest).
    pub fn track_artwork(&self, dbid: u64, min_size: u32) -> Result<Option<Cover>> {
        let track = self
            .database()?
            .tracks
            .into_iter()
            .find(|t| t.dbid == dbid)
            .ok_or_else(|| Error::NotFound(format!("track with dbid {dbid:#x}")))?;
        if track.artwork_id == 0 {
            return Ok(None);
        }
        let path = self.artwork_dir().join("ArtworkDB");
        if !path.exists() {
            return Ok(None);
        }
        let art = ArtworkDb::parse(&std::fs::read(&path)?)?;
        let image_id = track.artwork_id;
        let mhii = art
            .images()
            .iter()
            .find(|m| m.header_u32(0x10) == Some(image_id))
            .ok_or_else(|| Error::Format(format!("the track points to image {image_id}, which is not in ArtworkDB")))?;
        // Formats this image has, with their width.
        let mut sizes: Vec<(u32, u32)> = mhii
            .children()
            .iter()
            .filter_map(mhni_of)
            .map(|d| (u16_at(d, 0x22) as u32, u32_at(d, 0x10)))
            .collect();
        sizes.sort();
        let &(_, format) = sizes
            .iter()
            .find(|(w, _)| min_size > 0 && *w >= min_size)
            .or(sizes.last())
            .ok_or_else(|| Error::Format(format!("image {image_id} has no sizes")))?;
        let (width, height, px) = art.read_image(&self.artwork_dir(), image_id, format)?;
        let rgb = rgb565_to_image(width, height, &px).into_raw();
        Ok(Some(Cover { image_id, width, height, rgb }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn empty_artworkdb() -> ArtworkDb {
        let template = Chunk::parse(include_bytes!("../assets/nano6_artwork_mhii_template.bin"), 0).unwrap().0;
        let formats = template
            .children()
            .iter()
            .filter_map(mhni_of)
            .map(|data| {
                let id = u32_at(data, 0x10);
                let size = u16_at(data, 0x20) as u32 * u16_at(data, 0x22) as u32 * 2;
                let mut header = vec![0u8; 0x18];
                header[0..4].copy_from_slice(b"mhif");
                header[4..8].copy_from_slice(&0x18u32.to_le_bytes());
                header[8..12].copy_from_slice(&0x18u32.to_le_bytes());
                header[0x10..0x14].copy_from_slice(&id.to_le_bytes());
                header[0x14..0x18].copy_from_slice(&size.to_le_bytes());
                Chunk { tag: *b"mhif", header, body: Body::Leaf(Vec::new()) }
            })
            .collect();

        let mut mhli_header = vec![0u8; 0x0c];
        mhli_header[0..4].copy_from_slice(b"mhli");
        mhli_header[4..8].copy_from_slice(&0x0cu32.to_le_bytes());
        let mhli = Chunk { tag: *b"mhli", header: mhli_header, body: Body::List(Vec::new()) };

        let mut mhlf_header = vec![0u8; 0x0c];
        mhlf_header[0..4].copy_from_slice(b"mhlf");
        mhlf_header[4..8].copy_from_slice(&0x0cu32.to_le_bytes());
        let mhlf = Chunk { tag: *b"mhlf", header: mhlf_header, body: Body::List(formats) };

        let dataset = |kind: u32, list: Chunk| {
            let mut header = vec![0u8; 0x14];
            header[0..4].copy_from_slice(b"mhsd");
            header[4..8].copy_from_slice(&0x14u32.to_le_bytes());
            header[12..16].copy_from_slice(&kind.to_le_bytes());
            Chunk { tag: *b"mhsd", header, body: Body::Children(vec![list]) }
        };

        let mut header = vec![0u8; 0x20];
        header[0..4].copy_from_slice(b"mhfd");
        header[4..8].copy_from_slice(&0x20u32.to_le_bytes());
        header[0x1c..0x20].copy_from_slice(&1u32.to_le_bytes());
        ArtworkDb { header, datasets: vec![dataset(1, mhli), dataset(3, mhlf)] }
    }

    #[test]
    fn add_image_bootstraps_empty_artworkdb() {
        let mut art = empty_artworkdb();
        assert!(art.images().is_empty());
        assert!(!art.formats().unwrap().is_empty());

        let source_image = image::DynamicImage::ImageRgb8(RgbImage::from_pixel(64, 64, image::Rgb([30, 120, 220])));
        let mut jpeg = Vec::new();
        source_image
            .write_to(&mut std::io::Cursor::new(&mut jpeg), image::ImageFormat::Jpeg)
            .unwrap();

        let nonce = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("ipodkit-artwork-{}-{nonce}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        let id = art.add_image(&dir, 0x1234, &jpeg).unwrap();
        assert_eq!(id, 1);
        assert_eq!(art.images().len(), 1);

        let saved = ArtworkDb::parse(&art.to_bytes()).unwrap();
        assert_eq!(saved.images().len(), 1);
        let saved_formats = saved.formats().unwrap();
        assert!(!saved_formats.is_empty());
        for format in saved_formats {
            let bytes = std::fs::metadata(dir.join(format.file)).unwrap().len();
            assert_eq!(bytes, format.image_size as u64);
        }

        let image = saved.images()[0].clone();
        let format = image.children().iter().filter_map(mhni_of).next().unwrap();
        let (width, height, pixels) = saved.read_image(&dir, id, u32_at(format, 0x10)).unwrap();
        assert_eq!(pixels.len(), (width * height * 2) as usize);

        std::fs::remove_dir_all(dir).unwrap();
    }
}
