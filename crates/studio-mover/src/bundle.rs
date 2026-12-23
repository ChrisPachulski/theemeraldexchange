//! Where an export bundle's files come from.

use std::collections::BTreeMap;
use std::io::{self, Read};
use std::path::PathBuf;

/// A set of named files.
pub trait Bundle {
    /// File names, sorted.
    fn files(&self) -> io::Result<Vec<String>>;
    /// Open a file for streaming.
    fn open(&self, name: &str) -> io::Result<Box<dyn Read + '_>>;
}

/// A directory on disk (searched recursively).
pub struct DirBundle(pub PathBuf);

impl Bundle for DirBundle {
    fn files(&self) -> io::Result<Vec<String>> {
        let mut out = Vec::new();
        let mut stack = vec![(self.0.clone(), String::new())];
        while let Some((dir, prefix)) = stack.pop() {
            for entry in std::fs::read_dir(&dir)? {
                let entry = entry?;
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.starts_with('.') {
                    continue;
                }
                let rel = if prefix.is_empty() {
                    name.clone()
                } else {
                    format!("{prefix}/{name}")
                };
                let ft = entry.file_type()?;
                if ft.is_dir() {
                    stack.push((entry.path(), rel));
                } else if ft.is_file() {
                    out.push(rel);
                }
            }
        }
        out.sort();
        Ok(out)
    }

    fn open(&self, name: &str) -> io::Result<Box<dyn Read + '_>> {
        Ok(Box::new(std::fs::File::open(self.0.join(name))?))
    }
}

/// Files held in memory (tests and the self-check).
#[derive(Default, Clone)]
pub struct MemBundle(pub BTreeMap<String, Vec<u8>>);

impl Bundle for MemBundle {
    fn files(&self) -> io::Result<Vec<String>> {
        Ok(self.0.keys().cloned().collect())
    }

    fn open(&self, name: &str) -> io::Result<Box<dyn Read + '_>> {
        match self.0.get(name) {
            Some(b) => Ok(Box::new(&b[..])),
            None => Err(io::Error::new(io::ErrorKind::NotFound, name.to_string())),
        }
    }
}

impl MemBundle {
    /// Write the files into a directory.
    pub fn write_to(&self, dir: &std::path::Path) -> io::Result<()> {
        for (name, bytes) in &self.0 {
            let p = dir.join(name);
            if let Some(parent) = p.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(p, bytes)?;
        }
        Ok(())
    }
}
