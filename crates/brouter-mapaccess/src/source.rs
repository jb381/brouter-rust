//! Abstract `.rd5` segment storage (`SegmentSource` & `SegmentReader`) with
//! native filesystem and WASM-compatible in-memory implementations.

use std::collections::HashMap;
use std::sync::Arc;

#[cfg(feature = "serde")]
use serde::{Deserialize, Serialize};

use crate::error::{MapAccessError, Result};
use crate::osm_file::OsmFile;
use crate::physical_file::PhysicalFile;

/// Geographic bounds of an installed 5°×5° `.rd5` segment file.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct SegmentBounds {
    pub name: String,
    pub lon_min: i32,
    pub lat_min: i32,
    pub lon_max: i32,
    pub lat_max: i32,
    pub size_bytes: u64,
}

/// Computes the canonical base filename (e.g. `"E5_N50"`, `"W10_S5"`) for an
/// offset integer degree `(lon_degree, lat_degree)` where `lon_degree = ilon / 1_000_000`.
pub fn segment_base_name(lon_degree: i32, lat_degree: i32) -> String {
    let lon_mod5 = lon_degree.rem_euclid(5);
    let lat_mod5 = lat_degree.rem_euclid(5);
    let lon = lon_degree - 180 - lon_mod5;
    let lat = lat_degree - 90 - lat_mod5;
    let slon = if lon < 0 {
        format!("W{}", -lon)
    } else {
        format!("E{lon}")
    };
    let slat = if lat < 0 {
        format!("S{}", -lat)
    } else {
        format!("N{lat}")
    };
    format!("{slon}_{slat}")
}

/// Parses a segment filename like `"E5_N50.rd5"` or `"W10_S5"` into `(lon_min, lat_min)`.
pub fn parse_segment_name(name: &str) -> Option<(i32, i32)> {
    let base = name.strip_suffix(".rd5").unwrap_or(name);
    let (lon_part, lat_part) = base.split_once('_')?;
    let lon = if let Some(rest) = lon_part.strip_prefix('E') {
        rest.parse::<i32>().ok()?
    } else {
        let rest = lon_part.strip_prefix('W')?;
        -rest.parse::<i32>().ok()?
    };
    let lat = if let Some(rest) = lat_part.strip_prefix('N') {
        rest.parse::<i32>().ok()?
    } else {
        let rest = lat_part.strip_prefix('S')?;
        -rest.parse::<i32>().ok()?
    };
    Some((lon, lat))
}

/// Random-access reader over a single `.rd5` segment file.
pub trait SegmentReader: Send + Sync + std::fmt::Debug {
    fn name(&self) -> &str;
    fn len(&self) -> u64;
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> Result<()>;
}

/// Provider of `.rd5` routing segment files (native disk, in-memory, or HTTP/WASM).
pub trait SegmentSource: Send + Sync + std::fmt::Debug {
    fn open_segment(&self, base_name: &str) -> Result<Option<Arc<dyn SegmentReader>>>;
    fn list_segments(&self) -> Vec<SegmentBounds>;

    /// Opens and parses a 5°×5° `PhysicalFile`. Implementations may cache parsed
    /// headers across routing requests.
    fn open_physical_file(
        &self,
        base_name: &str,
        expected_lookup_version: Option<i16>,
    ) -> Result<Option<Arc<PhysicalFile>>> {
        match self.open_segment(base_name)? {
            Some(reader) => Ok(Some(Arc::new(PhysicalFile::open(
                reader,
                expected_lookup_version,
            )?))),
            None => Ok(None),
        }
    }

    /// Opens and parses a 1°×1° `OsmFile` sub-index. Implementations may cache
    /// immutable `OsmFile` handles across routing requests.
    fn open_osm_file(
        &self,
        lon_degree: i32,
        lat_degree: i32,
        expected_lookup_version: Option<i16>,
    ) -> Result<Option<Arc<OsmFile>>> {
        let base = segment_base_name(lon_degree, lat_degree);
        match self.open_physical_file(&base, expected_lookup_version)? {
            Some(pf) => Ok(Some(Arc::new(OsmFile::open(&pf, lon_degree, lat_degree)?))),
            None => Ok(None),
        }
    }
}

/// In-memory `.rd5` segment reader (zero I/O, works on native & `wasm32`).
#[derive(Debug, Clone)]
pub struct MemorySegmentReader {
    name: String,
    data: Arc<[u8]>,
}

impl MemorySegmentReader {
    pub fn new(name: impl Into<String>, data: impl Into<Arc<[u8]>>) -> Self {
        Self {
            name: name.into(),
            data: data.into(),
        }
    }
}

impl SegmentReader for MemorySegmentReader {
    fn name(&self) -> &str {
        &self.name
    }

    fn len(&self) -> u64 {
        self.data.len() as u64
    }

    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        let start = usize::try_from(offset).map_err(|_| MapAccessError::CorruptFile {
            file: self.name.clone(),
            detail: format!("offset overflow: {offset}"),
        })?;
        let end = start.checked_add(buf.len()).ok_or_else(|| MapAccessError::CorruptFile {
            file: self.name.clone(),
            detail: "read length overflow".into(),
        })?;
        if end > self.data.len() {
            return Err(MapAccessError::CorruptFile {
                file: self.name.clone(),
                detail: format!(
                    "read past EOF: offset={start} len={} file_len={}",
                    buf.len(),
                    self.data.len()
                ),
            });
        }
        buf.copy_from_slice(&self.data[start..end]);
        Ok(())
    }
}

/// In-memory map of `.rd5` segments keyed by base name (`"E5_N50"`).
#[derive(Debug, Default, Clone)]
pub struct MemorySegmentSource {
    segments: HashMap<String, Arc<[u8]>>,
}

impl MemorySegmentSource {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&mut self, name: impl AsRef<str>, data: impl Into<Arc<[u8]>>) {
        let base = name
            .as_ref()
            .strip_suffix(".rd5")
            .unwrap_or(name.as_ref())
            .to_owned();
        if !base.is_empty() {
            self.segments.insert(base, data.into());
        }
    }
}

impl SegmentSource for MemorySegmentSource {
    fn open_segment(&self, base_name: &str) -> Result<Option<Arc<dyn SegmentReader>>> {
        Ok(self.segments.get(base_name).map(|data| {
            Arc::new(MemorySegmentReader::new(
                format!("{base_name}.rd5"),
                Arc::clone(data),
            )) as Arc<dyn SegmentReader>
        }))
    }

    fn list_segments(&self) -> Vec<SegmentBounds> {
        let mut out = Vec::new();
        for (base, data) in &self.segments {
            if let Some((lon_min, lat_min)) = parse_segment_name(base) {
                out.push(SegmentBounds {
                    name: format!("{base}.rd5"),
                    lon_min,
                    lat_min,
                    lon_max: lon_min + 5,
                    lat_max: lat_min + 5,
                    size_bytes: data.len() as u64,
                });
            }
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        out
    }
}

#[cfg(not(target_arch = "wasm32"))]
mod native {
    use super::*;
    use std::fs::File;
    use std::path::{Path, PathBuf};
    use std::sync::RwLock;
    use std::time::SystemTime;

    #[cfg(unix)]
    use std::os::unix::fs::FileExt;

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct FileStamp {
        path: PathBuf,
        len: u64,
        modified: Option<SystemTime>,
    }

    #[derive(Debug, Default)]
    struct HeaderCache {
        physical: HashMap<String, (FileStamp, Arc<PhysicalFile>)>,
        osm: HashMap<(i32, i32), (FileStamp, Arc<OsmFile>)>,
    }

    #[derive(Debug)]
    pub struct FileSegmentReader {
        name: String,
        file: File,
        len: u64,
    }

    impl FileSegmentReader {
        pub fn open(path: &Path) -> Result<Self> {
            let file = File::open(path)?;
            let len = file.metadata()?.len();
            let name = path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("unknown.rd5")
                .to_owned();
            Ok(Self { name, file, len })
        }
    }

    impl SegmentReader for FileSegmentReader {
        fn name(&self) -> &str {
            &self.name
        }

        fn len(&self) -> u64 {
            self.len
        }

        #[cfg(unix)]
        fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
            self.file.read_exact_at(buf, offset)?;
            Ok(())
        }

        #[cfg(not(unix))]
        fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
            use std::io::{Read, Seek, SeekFrom};
            let mut f = self.file.try_clone()?;
            f.seek(SeekFrom::Start(offset))?;
            f.read_exact(buf)?;
            Ok(())
        }
    }

    /// Native filesystem `.rd5` segment source supporting primary + optional secondary directory
    /// with metadata-validated cross-request caching of parsed `.rd5` headers and 1°×1° sub-indices.
    #[derive(Debug, Clone)]
    pub struct FileSegmentSource {
        primary_dir: PathBuf,
        secondary_dir: Option<PathBuf>,
        cache: Arc<RwLock<HeaderCache>>,
    }

    impl FileSegmentSource {
        pub fn new(primary_dir: impl Into<PathBuf>) -> Self {
            Self {
                primary_dir: primary_dir.into(),
                secondary_dir: None,
                cache: Arc::new(RwLock::new(HeaderCache::default())),
            }
        }

        pub fn with_secondary(mut self, secondary_dir: impl Into<PathBuf>) -> Self {
            self.secondary_dir = Some(secondary_dir.into());
            self
        }

        pub fn primary_dir(&self) -> &Path {
            &self.primary_dir
        }

        fn resolve_stamp(&self, base_name: &str) -> Option<FileStamp> {
            let filename = format!("{base_name}.rd5");
            let candidates = std::iter::once(self.primary_dir.join(&filename))
                .chain(self.secondary_dir.iter().map(|d| d.join(&filename)));
            for path in candidates {
                if let Ok(meta) = std::fs::metadata(&path)
                    && meta.is_file()
                {
                    return Some(FileStamp {
                        path,
                        len: meta.len(),
                        modified: meta.modified().ok(),
                    });
                }
            }
            None
        }

        fn load_physical_cached(
            &self,
            base_name: &str,
            stamp: &FileStamp,
            expected_lookup_version: Option<i16>,
        ) -> Result<Arc<PhysicalFile>> {
            if let Ok(guard) = self.cache.read()
                && let Some((cached_stamp, pf)) = guard.physical.get(base_name)
                && cached_stamp == stamp
            {
                if let Some(expected) = expected_lookup_version
                    && expected != -1
                    && pf.lookup_version != expected
                {
                    return Err(MapAccessError::LookupVersionMismatch {
                        file: pf.reader.name().to_owned(),
                        expected,
                        found: pf.lookup_version,
                    });
                }
                return Ok(Arc::clone(pf));
            }
            let reader: Arc<dyn SegmentReader> = Arc::new(FileSegmentReader::open(&stamp.path)?);
            let pf = Arc::new(PhysicalFile::open(reader, expected_lookup_version)?);
            if let Ok(mut guard) = self.cache.write() {
                guard
                    .physical
                    .insert(base_name.to_owned(), (stamp.clone(), Arc::clone(&pf)));
            }
            Ok(pf)
        }
    }

    impl SegmentSource for FileSegmentSource {
        fn open_segment(&self, base_name: &str) -> Result<Option<Arc<dyn SegmentReader>>> {
            let Some(stamp) = self.resolve_stamp(base_name) else {
                return Ok(None);
            };
            Ok(Some(Arc::new(FileSegmentReader::open(&stamp.path)?)))
        }

        fn open_physical_file(
            &self,
            base_name: &str,
            expected_lookup_version: Option<i16>,
        ) -> Result<Option<Arc<PhysicalFile>>> {
            let Some(stamp) = self.resolve_stamp(base_name) else {
                return Ok(None);
            };
            Ok(Some(self.load_physical_cached(
                base_name,
                &stamp,
                expected_lookup_version,
            )?))
        }

        fn open_osm_file(
            &self,
            lon_degree: i32,
            lat_degree: i32,
            expected_lookup_version: Option<i16>,
        ) -> Result<Option<Arc<OsmFile>>> {
            let base = segment_base_name(lon_degree, lat_degree);
            let Some(stamp) = self.resolve_stamp(&base) else {
                return Ok(None);
            };
            let key = (lon_degree, lat_degree);
            if let Ok(guard) = self.cache.read()
                && let Some((cached_stamp, osmf)) = guard.osm.get(&key)
                && cached_stamp == &stamp
            {
                // Still validate lookup_version if requested
                if let Some(expected) = expected_lookup_version
                    && expected != -1
                    && let Some((_, pf)) = guard.physical.get(&base)
                    && pf.lookup_version != expected
                {
                    return Err(MapAccessError::LookupVersionMismatch {
                        file: pf.reader.name().to_owned(),
                        expected,
                        found: pf.lookup_version,
                    });
                }
                return Ok(Some(Arc::clone(osmf)));
            }
            let pf = self.load_physical_cached(&base, &stamp, expected_lookup_version)?;
            let osmf = Arc::new(OsmFile::open(&pf, lon_degree, lat_degree)?);
            if let Ok(mut guard) = self.cache.write() {
                guard.osm.insert(key, (stamp, Arc::clone(&osmf)));
            }
            Ok(Some(osmf))
        }

        fn list_segments(&self) -> Vec<SegmentBounds> {
            let mut map: HashMap<String, SegmentBounds> = HashMap::new();
            let dirs = self
                .secondary_dir
                .iter()
                .chain(std::iter::once(&self.primary_dir));
            for dir in dirs {
                let Ok(entries) = std::fs::read_dir(dir) else {
                    continue;
                };
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path.extension().and_then(|e| e.to_str()) != Some("rd5") {
                        continue;
                    }
                    let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
                        continue;
                    };
                    if let Some((lon_min, lat_min)) = parse_segment_name(name) {
                        let size_bytes = entry.metadata().map(|m| m.len()).unwrap_or(0);
                        map.insert(
                            name.to_owned(),
                            SegmentBounds {
                                name: name.to_owned(),
                                lon_min,
                                lat_min,
                                lon_max: lon_min + 5,
                                lat_max: lat_min + 5,
                                size_bytes,
                            },
                        );
                    }
                }
            }
            let mut out: Vec<SegmentBounds> = map.into_values().collect();
            out.sort_by(|a, b| a.name.cmp(&b.name));
            out
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub use native::FileSegmentSource;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn segment_name_round_trip() {
        assert_eq!(segment_base_name(188, 140), "E5_N50");
        assert_eq!(segment_base_name(188, 139), "E5_N45");
        assert_eq!(segment_base_name(179, 89), "W5_S5");
        assert_eq!(parse_segment_name("E5_N50.rd5"), Some((5, 50)));
        assert_eq!(parse_segment_name("W10_S5.rd5"), Some((-10, -5)));
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn file_segment_source_caches_and_reuses_arc_handles() {
        let seg_dir = std::path::PathBuf::from("../../segments-full");
        if !seg_dir.join("E5_N50.rd5").is_file() {
            return;
        }
        let src = FileSegmentSource::new(&seg_dir);
        let a = src.open_osm_file(188, 140, None).unwrap().expect("E5_N50 present");
        let b = src.open_osm_file(188, 140, None).unwrap().expect("E5_N50 cached");
        assert!(Arc::ptr_eq(&a, &b), "second call should reuse cached Arc<OsmFile>");
    }
}
