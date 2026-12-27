//! What the benchmarks transfer, and whether it arrived.

use std::{
    fs::{self, File},
    io::{self, Error, Read, Write},
    path::{Path, PathBuf},
};

use clap::ValueEnum;
use rand::{RngCore, SeedableRng, rngs::StdRng};

use crate::common::names;

pub const MIB: usize = 1024 * 1024;
const SMALL: usize = 16 * 1024;

#[derive(Clone, Copy, ValueEnum, Debug)]
pub enum Workload {
    Tiny,
    Large,
    Tree,
}

#[derive(Clone, Copy, Debug)]
pub enum Direction {
    Upload,
    Download,
}

impl Workload {
    pub fn prepare(self, dir: &Path, mib: u32, count: u32) -> io::Result<(PathBuf, u32, u64)> {
        let mut rng = StdRng::seed_from_u64(42);
        match self {
            Self::Tiny => {
                let path = dir.join("tiny");
                fs::write(&path, [1])?;
                Ok((path, 1, 1))
            }
            Self::Large => {
                let path = dir.join("large");
                let mut file = File::create(&path)?;
                let mut buf = vec![0; MIB];
                for _ in 0..mib {
                    rng.fill_bytes(&mut buf);
                    file.write_all(&buf)?;
                }
                Ok((path, 1, u64::from(mib) * MIB as u64))
            }
            Self::Tree => {
                let path = dir.join("tree");
                let mut buf = [0; SMALL];
                for i in 0..count {
                    let folder = path.join((i / 32).to_string());
                    if i % 32 == 0 {
                        fs::create_dir_all(&folder)?;
                    }
                    rng.fill_bytes(&mut buf);
                    fs::write(folder.join(i.to_string()), buf)?;
                }
                Ok((path, count, u64::from(count) * SMALL as u64))
            }
        }
    }

    /// What to compare besides seconds. The size hardly matters for a single byte.
    pub fn rate(self, files: u32, bytes: u64, seconds: f64) -> String {
        match self {
            Self::Tiny => String::new(),
            Self::Large => format!("{:8.2} MiB/s", bytes as f64 / MIB as f64 / seconds),
            Self::Tree => format!("{:8.1} files/s", f64::from(files) / seconds),
        }
    }
}

// Check even successful runs for skipped files, extra nesting and silent corruption.
// Keep memory bounded when benchmarking multi-GiB files.
pub fn verify(source: &Path, dest: &Path) -> io::Result<()> {
    let mismatch = || Error::other(format!("transfer mismatch at {}", dest.display()));
    let meta = dest.symlink_metadata()?;
    if source.is_dir() {
        let entries = names(source);
        if !meta.is_dir() || entries != names(dest) {
            return Err(mismatch());
        }
        for name in entries {
            verify(&source.join(&name), &dest.join(name))?;
        }
    } else {
        if !meta.is_file() || source.metadata()?.len() != meta.len() {
            return Err(mismatch());
        }
        let (mut a, mut b) = (File::open(source)?, File::open(dest)?);
        let (mut left, mut right) = ([0; 65536], [0; 65536]);
        loop {
            let n = a.read(&mut left)?;
            if n == 0 {
                break;
            }
            b.read_exact(&mut right[..n])?;
            if left[..n] != right[..n] {
                return Err(mismatch());
            }
        }
    }
    Ok(())
}

pub fn median(values: &mut [f64]) -> f64 {
    values.sort_by(f64::total_cmp);
    (values[(values.len() - 1) / 2] + values[values.len() / 2]) / 2.0
}
