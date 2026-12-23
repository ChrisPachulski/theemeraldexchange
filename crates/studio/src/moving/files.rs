//! The files of an uploaded export.
//!
//! What a customer uploads is stored under names the server makes up; the
//! names inside a zip (or in the request) are labels in the database and never
//! part of a path, so there is no path to escape from. A zip is unpacked with
//! hard limits on entries and on the bytes that actually come out, whatever
//! its headers claim.

use crate::db::MoveFile;
use crate::ids::new_id;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use studio_mover::Bundle;

pub const MAX_FILES: usize = 5_000;
/// A JSON page is read whole; Vimeo's hold a hundred objects.
const MAX_JSON: u64 = 32 * 1024 * 1024;
const MAX_NAME: usize = 200;
/// The index of a zip is read whole too.
const MAX_ZIP_INDEX: u32 = 16 * 1024 * 1024;

#[derive(Debug)]
pub enum BadFile {
    /// One of our own words, for the `field` of the answer.
    Refused(&'static str),
    TooLarge,
    Io(io::Error),
}

impl From<io::Error> for BadFile {
    fn from(e: io::Error) -> Self {
        BadFile::Io(e)
    }
}

/// A name as a label: one line, no empty or dot segments, bounded.
pub fn label(raw: &str) -> Option<String> {
    let clean: Vec<String> = raw
        .replace('\\', "/")
        .split('/')
        .map(|p| p.chars().filter(|c| !c.is_control()).collect::<String>())
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty() && p != "." && p != "..")
        .collect();
    let name = clean.join("/");
    (!name.is_empty() && name.chars().count() <= MAX_NAME).then_some(name)
}

/// Bookkeeping a Mac leaves in every folder and zip.
fn is_clutter(name: &str) -> bool {
    name.split('/')
        .any(|p| p == "__MACOSX" || p.starts_with("._") || p == ".DS_Store")
}

pub fn is_zip(path: &Path) -> io::Result<bool> {
    let mut b = [0u8; 4];
    let mut f = std::fs::File::open(path)?;
    let n = f.read(&mut b)?;
    Ok(n == 4 && (b == *b"PK\x03\x04" || b == *b"PK\x05\x06"))
}

/// Copy at most `max` bytes into a new blob.
fn store(dir: &Path, name: String, mut from: impl Read, max: u64) -> Result<MoveFile, BadFile> {
    let json = name.to_ascii_lowercase().ends_with(".json");
    let max = if json { max.min(MAX_JSON) } else { max };
    let blob = new_id("f");
    let path = dir.join(&blob);
    let mut out = std::fs::File::create(&path)?;
    let mut hash = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    let mut bytes = 0u64;
    let r = loop {
        let n = match from.read(&mut buf) {
            Ok(0) => break Ok(()),
            Ok(n) => n,
            Err(e) => break Err(BadFile::Io(e)),
        };
        bytes += n as u64;
        if bytes > max {
            break Err(BadFile::TooLarge);
        }
        hash.update(&buf[..n]);
        if let Err(e) = out.write_all(&buf[..n]) {
            break Err(BadFile::Io(e));
        }
    };
    if let Err(e) = r {
        let _ = std::fs::remove_file(&path);
        return Err(e);
    }
    Ok(MoveFile {
        name,
        blob,
        bytes: bytes as i64,
        sha256: hex(&hash.finalize()),
    })
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Store one uploaded file, or everything in it if it is a zip, in `dir`.
/// Nothing is left behind on an error.
pub fn take(dir: &Path, name: &str, upload: &Path, max: u64) -> Result<Vec<MoveFile>, BadFile> {
    std::fs::create_dir_all(dir)?;
    if !is_zip(upload)? {
        let name = label(name).ok_or(BadFile::Refused("name"))?;
        let f = std::fs::File::open(upload)?;
        return Ok(vec![store(dir, name, f, max)?]);
    }
    let mut files = Vec::new();
    match unpack(dir, upload, max, &mut files) {
        Ok(()) => Ok(files),
        Err(e) => {
            for f in &files {
                let _ = std::fs::remove_file(dir.join(&f.blob));
            }
            Err(e)
        }
    }
}

/// How many entries a zip says it has, read without building its index.
fn zip_entries(f: &mut std::fs::File) -> Result<usize, BadFile> {
    let len = f.seek(SeekFrom::End(0))?;
    let tail = len.min(22 + 65_535);
    f.seek(SeekFrom::End(-(tail as i64)))?;
    let mut b = Vec::new();
    f.read_to_end(&mut b)?;
    f.seek(SeekFrom::Start(0))?;
    let bad = BadFile::Refused("zip");
    let at = (0..b.len().saturating_sub(21))
        .rev()
        .find(|i| {
            b[*i..].starts_with(b"PK\x05\x06")
                && usize::from(u16::from_le_bytes([b[i + 20], b[i + 21]])) == b.len() - i - 22
        })
        .ok_or(bad)?;
    let entries = u16::from_le_bytes([b[at + 10], b[at + 11]]);
    let index = u32::from_le_bytes([b[at + 12], b[at + 13], b[at + 14], b[at + 15]]);
    // 0xFFFF: more than fit, the real number is elsewhere.
    if entries == u16::MAX || usize::from(entries) > MAX_FILES || index > MAX_ZIP_INDEX {
        return Err(BadFile::Refused("zip_entries"));
    }
    Ok(entries.into())
}

fn unpack(dir: &Path, zip: &Path, max: u64, out: &mut Vec<MoveFile>) -> Result<(), BadFile> {
    let mut f = std::fs::File::open(zip)?;
    let said = zip_entries(&mut f)?;
    let bad = |_| BadFile::Refused("zip");
    let mut z = zip::ZipArchive::new(io::BufReader::new(f)).map_err(bad)?;
    // Two entries of one name would silently become one.
    if z.len() != said {
        return Err(BadFile::Refused("zip_same_name"));
    }
    let mut names = std::collections::HashSet::new();
    let mut left = max;
    for i in 0..z.len() {
        let raw = z.by_index_raw(i).map_err(bad)?;
        if raw.encrypted() {
            return Err(BadFile::Refused("zip_password"));
        }
        if raw.is_symlink() {
            return Err(BadFile::Refused("zip_link"));
        }
        if raw.is_dir() {
            continue;
        }
        let name = raw.name().map_err(bad)?.into_owned();
        drop(raw);
        let name = label(&name).ok_or(BadFile::Refused("zip_name"))?;
        if is_clutter(&name) {
            continue;
        }
        if !names.insert(name.clone()) {
            return Err(BadFile::Refused("zip_same_name"));
        }
        let entry = z.by_index(i).map_err(bad)?;
        let file = store(dir, name, entry, left).map_err(|e| match e {
            // A broken entry, not a broken disk.
            BadFile::Io(e) if e.kind() != io::ErrorKind::StorageFull => BadFile::Refused("zip"),
            e => e,
        })?;
        left -= file.bytes as u64;
        out.push(file);
    }
    Ok(())
}

/// Stored files as the mover reads them.
pub struct StoredBundle {
    dir: PathBuf,
    files: BTreeMap<String, String>,
}

impl StoredBundle {
    /// Fails if a file is not, byte for byte, the one that was uploaded.
    pub fn open(dir: PathBuf, files: &[MoveFile]) -> io::Result<Self> {
        for f in files {
            let mut hash = Sha256::new();
            io::copy(&mut std::fs::File::open(dir.join(&f.blob))?, &mut hash)?;
            if hex(&hash.finalize()) != f.sha256 {
                return Err(io::Error::other("a stored export file has changed"));
            }
        }
        Ok(StoredBundle {
            dir,
            files: files
                .iter()
                .map(|f| (f.name.clone(), f.blob.clone()))
                .collect(),
        })
    }
}

impl Bundle for StoredBundle {
    fn files(&self) -> io::Result<Vec<String>> {
        Ok(self.files.keys().cloned().collect())
    }
    fn open(&self, name: &str) -> io::Result<Box<dyn Read + '_>> {
        let blob = self.files.get(name).ok_or(io::ErrorKind::NotFound)?;
        Ok(Box::new(std::fs::File::open(self.dir.join(blob))?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zip::write::SimpleFileOptions;

    fn zipped(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut w = zip::ZipWriter::new(io::Cursor::new(Vec::new()));
        for (name, body) in entries {
            w.start_file(*name, SimpleFileOptions::default()).unwrap();
            w.write_all(body).unwrap();
        }
        w.finish().unwrap().into_inner()
    }

    fn try_zip(bytes: &[u8], max: u64) -> (Result<Vec<MoveFile>, BadFile>, usize) {
        let t = tempfile::tempdir().unwrap();
        let up = t.path().join("up");
        std::fs::write(&up, bytes).unwrap();
        let dir = t.path().join("a/b/in");
        let r = take(&dir, "x.zip", &up, max);
        // Whatever the names were, everything is directly inside `in`.
        let inside = std::fs::read_dir(&dir).unwrap().count();
        let beside: Vec<_> = walk(t.path())
            .into_iter()
            .filter(|p| !p.starts_with(&dir) && *p != up)
            .collect();
        assert!(beside.is_empty(), "written outside: {beside:?}");
        (r, inside)
    }

    fn walk(d: &Path) -> Vec<PathBuf> {
        let mut out = Vec::new();
        for e in std::fs::read_dir(d).unwrap().flatten() {
            if e.path().is_dir() {
                out.extend(walk(&e.path()));
            } else {
                out.push(e.path());
            }
        }
        out
    }

    #[test]
    fn names_in_a_zip_are_only_labels() {
        let (r, n) = try_zip(
            &zipped(&[
                ("../../../etc/cron.d/evil.csv", b"a"),
                ("/abs/customers.csv", b"b"),
                ("..\\win.csv", b"c"),
                ("export/videos.json", b"{}"),
                ("__MACOSX/._customers.csv", b"junk"),
            ]),
            1000,
        );
        let mut names: Vec<_> = r.unwrap().into_iter().map(|f| f.name).collect();
        names.sort();
        assert_eq!(
            names,
            [
                "abs/customers.csv",
                "etc/cron.d/evil.csv",
                "export/videos.json",
                "win.csv"
            ]
        );
        assert_eq!(n, 4);
    }

    #[test]
    fn a_zip_bomb_stops_at_the_limit() {
        let bomb = zipped(&[("a.csv", b"ok"), ("b.csv", &vec![0u8; 50_000_000])]);
        assert!(bomb.len() < 100_000);
        let (r, n) = try_zip(&bomb, 1_000_000);
        assert!(matches!(r, Err(BadFile::TooLarge)), "{r:?}");
        assert_eq!(n, 0, "nothing is left behind");
        // Sizes in the headers are not believed.
        let mut lying = bomb.clone();
        let real = 50_000_000u32.to_le_bytes();
        while let Some(i) = lying.windows(4).position(|w| w == real) {
            lying[i..i + 4].copy_from_slice(&10u32.to_le_bytes());
        }
        let (r, n) = try_zip(&lying, 1_000_000);
        assert!(r.is_err() && n == 0, "{r:?}");
    }

    #[test]
    fn too_many_entries_links_and_repeats_are_refused() {
        let many: Vec<String> = (0..MAX_FILES + 1).map(|i| format!("{i}.csv")).collect();
        let many: Vec<(&str, &[u8])> = many.iter().map(|n| (n.as_str(), &b""[..])).collect();
        let (r, n) = try_zip(&zipped(&many), 1000);
        assert!(matches!(r, Err(BadFile::Refused("zip_entries"))) && n == 0);

        let mut w = zip::ZipWriter::new(io::Cursor::new(Vec::new()));
        w.add_symlink("customers.csv", "/etc/passwd", SimpleFileOptions::default())
            .unwrap();
        let (r, n) = try_zip(&w.finish().unwrap().into_inner(), 1000);
        assert!(matches!(r, Err(BadFile::Refused("zip_link"))) && n == 0);

        // "a.csv" and "./a.csv" are one file to whoever made the zip.
        let (r, n) = try_zip(&zipped(&[("a.csv", b"1"), ("./a.csv", b"2")]), 1000);
        assert!(matches!(r, Err(BadFile::Refused("zip_same_name"))) && n == 0);
        // The very same name twice: made by renaming in the bytes.
        let mut twice = zipped(&[("a.csv", b"1"), ("b.csv", b"2")]);
        while let Some(i) = twice.windows(5).position(|w| w == b"b.csv") {
            twice[i] = b'a';
        }
        let (r, n) = try_zip(&twice, 1000);
        assert!(r.is_err() && n == 0, "{r:?}");

        for junk in [
            &b"PK\x03\x04"[..],
            b"PK\x05\x06",
            b"PK\x03\x04 nonsense nonsense nonsense",
        ] {
            let (r, n) = try_zip(junk, 1000);
            assert!(matches!(r, Err(BadFile::Refused("zip"))) && n == 0);
        }
    }

    #[test]
    fn a_changed_file_is_noticed() {
        let t = tempfile::tempdir().unwrap();
        let up = t.path().join("up");
        std::fs::write(&up, "hello").unwrap();
        let dir = t.path().join("in");
        let f = take(&dir, "customers.csv", &up, 10).unwrap();
        assert!(StoredBundle::open(dir.clone(), &f).is_ok());
        std::fs::write(dir.join(&f[0].blob), "hallo").unwrap();
        assert!(StoredBundle::open(dir, &f).is_err());
        assert!(label("../..").is_none() && label("").is_none());
        assert!(label(&"x".repeat(201)).is_none());
    }
}
