//! Minimal crates.io dump reader for the crates search index.
//!
//! The index only needs a handful of columns from `crate_downloads.csv`,
//! `versions.csv`, and `crates.csv`. Rows are deserialized by header name and
//! unknown columns are ignored, so newly published dump fields such as
//! `versions.linecounts` do not break the daily build.

use std::collections::HashMap;
use std::fs::File;
use std::io::Read;
use std::path::Path;

use chrono::NaiveDateTime;
use csv::ReaderBuilder;
use flate2::read::GzDecoder;
use semver::Version;
use serde::Deserialize;
use tar::Archive;

#[derive(Debug, Clone)]
pub struct CrateDownload {
    pub crate_id: u32,
    pub downloads: u64,
}

#[derive(Debug, Clone)]
pub struct LatestVersion {
    pub num: Version,
    pub created_at: NaiveDateTime,
}

#[derive(Debug, Clone)]
pub struct CrateRow {
    pub id: u32,
    pub name: String,
    pub description: String,
}

#[derive(Debug, Default)]
pub struct IndexTables {
    pub crate_downloads: Vec<CrateDownload>,
    pub latest_versions: HashMap<u32, LatestVersion>,
    pub crates: Vec<CrateRow>,
}

#[derive(Deserialize)]
struct DownloadRecord {
    crate_id: u32,
    downloads: u64,
}

#[derive(Deserialize)]
struct VersionRecord {
    crate_id: u32,
    #[serde(deserialize_with = "de_version")]
    num: Version,
    #[serde(deserialize_with = "de_datetime")]
    created_at: NaiveDateTime,
}

#[derive(Deserialize)]
struct CrateRecord {
    id: u32,
    name: String,
    #[serde(default)]
    description: String,
}

pub fn load_index_tables(path: impl AsRef<Path>) -> crate::Result<IndexTables> {
    let file = File::open(path.as_ref())?;
    let decoder = GzDecoder::new(file);
    let mut archive = Archive::new(decoder);
    let mut tables = IndexTables::default();
    let mut seen_downloads = false;
    let mut seen_versions = false;
    let mut seen_crates = false;

    for entry in archive.entries()? {
        let entry = entry?;
        let entry_path = entry.path()?;
        let Some(file_name) = entry_path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };

        match file_name {
            "crate_downloads.csv" => {
                tables.crate_downloads = read_downloads(entry)?;
                seen_downloads = true;
            }
            "versions.csv" => {
                tables.latest_versions = read_latest_versions(entry)?;
                seen_versions = true;
            }
            "crates.csv" => {
                tables.crates = read_crates(entry)?;
                seen_crates = true;
            }
            _ => {}
        }

        if seen_downloads && seen_versions && seen_crates {
            break;
        }
    }

    if !seen_downloads {
        return Err("db dump is missing crate_downloads.csv".into());
    }
    if !seen_versions {
        return Err("db dump is missing versions.csv".into());
    }
    if !seen_crates {
        return Err("db dump is missing crates.csv".into());
    }

    Ok(tables)
}

fn csv_reader(input: impl Read) -> csv::Reader<impl Read> {
    ReaderBuilder::new().flexible(true).from_reader(input)
}

fn read_downloads(input: impl Read) -> crate::Result<Vec<CrateDownload>> {
    let mut reader = csv_reader(input);
    let mut rows = Vec::new();
    for record in reader.deserialize() {
        let row: DownloadRecord = record?;
        rows.push(CrateDownload {
            crate_id: row.crate_id,
            downloads: row.downloads,
        });
    }
    Ok(rows)
}

fn read_latest_versions(input: impl Read) -> crate::Result<HashMap<u32, LatestVersion>> {
    let mut reader = csv_reader(input);
    let mut latest: HashMap<u32, LatestVersion> = HashMap::new();
    for record in reader.deserialize() {
        let row: VersionRecord = record?;
        match latest.get(&row.crate_id) {
            Some(existing) if existing.created_at >= row.created_at => {}
            _ => {
                latest.insert(
                    row.crate_id,
                    LatestVersion {
                        num: row.num,
                        created_at: row.created_at,
                    },
                );
            }
        }
    }
    Ok(latest)
}

fn read_crates(input: impl Read) -> crate::Result<Vec<CrateRow>> {
    let mut reader = csv_reader(input);
    let mut rows = Vec::new();
    for record in reader.deserialize() {
        let row: CrateRecord = record?;
        rows.push(CrateRow {
            id: row.id,
            name: row.name,
            description: row.description,
        });
    }
    Ok(rows)
}

fn de_datetime<'de, D>(deserializer: D) -> Result<NaiveDateTime, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = String::deserialize(deserializer)?;
    parse_created_at(&value).map_err(serde::de::Error::custom)
}

fn parse_created_at(value: &str) -> Result<NaiveDateTime, String> {
    let value = value.strip_suffix("+00").unwrap_or(value);
    NaiveDateTime::parse_from_str(value, "%Y-%m-%d %H:%M:%S%.f")
        .or_else(|_| NaiveDateTime::parse_from_str(value, "%Y-%m-%d %H:%M:%S"))
        .map_err(|err| format!("invalid crates.io timestamp `{value}`: {err}"))
}

fn de_version<'de, D>(deserializer: D) -> Result<Version, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = String::deserialize(deserializer)?;
    parse_version(&value).map_err(serde::de::Error::custom)
}

fn parse_version(value: &str) -> Result<Version, String> {
    match value.parse() {
        Ok(version) => Ok(version),
        Err(err) => compat_version(value).ok_or_else(|| format!("{err}: {value}")),
    }
}

fn compat_version(value: &str) -> Option<Version> {
    let normalized = match value {
        "0.0.1-001" => "0.0.1-1",
        "0.3.0-alpha.01" => "0.3.0-alpha.1",
        "0.4.0-alpha.00" => "0.4.0-alpha.0",
        "0.4.0-alpha.01" => "0.4.0-alpha.1",
        _ => return None,
    };
    normalized.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::write::GzEncoder;
    use flate2::Compression;
    use tar::{Builder, Header};

    fn write_dump(files: &[(&str, &str)]) -> tempfile_path::TempPath {
        let path = tempfile_path::TempPath::new();
        let file = File::create(&path.0).unwrap();
        let encoder = GzEncoder::new(file, Compression::default());
        let mut builder = Builder::new(encoder);
        for (name, contents) in files {
            let mut header = Header::new_gnu();
            header.set_size(contents.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder
                .append_data(&mut header, *name, contents.as_bytes())
                .unwrap();
        }
        let encoder = builder.into_inner().unwrap();
        encoder.finish().unwrap();
        path
    }

    // Tiny helper so tests do not need an extra tempfile crate.
    mod tempfile_path {
        use std::path::PathBuf;
        use std::sync::atomic::{AtomicU64, Ordering};

        static COUNTER: AtomicU64 = AtomicU64::new(0);

        pub struct TempPath(pub PathBuf);

        impl TempPath {
            pub fn new() -> Self {
                let id = COUNTER.fetch_add(1, Ordering::Relaxed);
                let path = std::env::temp_dir().join(format!(
                    "query-rs-crates-dump-{}-{id}.tar.gz",
                    std::process::id()
                ));
                Self(path)
            }
        }

        impl Drop for TempPath {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
            }
        }
    }

    #[test]
    fn ignores_unknown_versions_columns_including_linecounts() {
        let dump = write_dump(&[
            (
                "2026-12-23-020025/data/crate_downloads.csv",
                "crate_id,downloads,future_downloads_col\n1,42,ignored\n",
            ),
            (
                "2026-12-23-020025/data/versions.csv",
                "crate_id,num,created_at,linecounts,trustpub_data,notable_files\n\
                 1,1.0.0,2026-01-01 00:00:00.123456+00,\"{\"\"total_code_lines\"\":10}\",{},{}\n\
                 1,1.1.0,2026-02-01 00:00:00+00,\"{\"\"total_code_lines\"\":12}\",{},{}\n",
            ),
            (
                "2026-12-23-020025/data/crates.csv",
                "id,name,description,trustpub_only,future_crate_col\n\
                 1,demo,A demo crate,f,ignored\n",
            ),
        ]);

        let tables = load_index_tables(&dump.0).unwrap();
        assert_eq!(tables.crate_downloads.len(), 1);
        assert_eq!(tables.crate_downloads[0].downloads, 42);
        assert_eq!(tables.crates[0].name, "demo");
        assert_eq!(
            tables.latest_versions.get(&1).unwrap().num,
            Version::parse("1.1.0").unwrap()
        );
    }

    #[test]
    fn parses_legacy_crate_versions() {
        assert_eq!(
            parse_version("0.0.1-001").unwrap(),
            Version::parse("0.0.1-1").unwrap()
        );
    }
}
