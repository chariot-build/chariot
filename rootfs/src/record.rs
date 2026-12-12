use std::{collections::BTreeSet, fs::read_to_string, io::ErrorKind, path::Path};

use chariot_util::fs::{FileSystemError, atomic_write};
use serde::{Deserialize, Serialize};
use thiserror::Error;

mod hash_hex {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(hash: &Option<u128>, serializer: S) -> Result<S::Ok, S::Error> {
        match hash {
            None => serializer.serialize_none(),
            Some(hash) => serializer.serialize_str(&format!("{hash:x}")),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<u128>, D::Error> {
        Option::<String>::deserialize(deserializer)?
            .map(|hash| u128::from_str_radix(&hash, 16).map_err(serde::de::Error::custom))
            .transpose()
    }
}

#[derive(Error, Debug)]
pub enum PkgSetRecordError {
    #[error(transparent)]
    FileSystem(#[from] FileSystemError),

    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

#[derive(Eq, PartialEq, Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum PkgSetState {
    Uninitialized,
    Installed,
    Deduplicated,
}

#[derive(Deserialize, Serialize)]
pub struct PkgSetRecord {
    pub state: PkgSetState,
    pub packages: BTreeSet<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,

    #[serde(default, skip_serializing_if = "Option::is_none", with = "hash_hex")]
    pub base: Option<u128>,
}

pub fn read_record(path: &Path) -> Result<Option<PkgSetRecord>, PkgSetRecordError> {
    match read_to_string(path) {
        Ok(data) => Ok(serde_json::from_str::<PkgSetRecord>(&data).ok()),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(err) => Err(PkgSetRecordError::FileSystem(FileSystemError::ReadFile {
            path: path.to_path_buf(),
            source: err,
        })),
    }
}

pub fn write_record(path: &Path, record: &PkgSetRecord) -> Result<(), PkgSetRecordError> {
    atomic_write(path, serde_json::to_string(record)?)?;
    Ok(())
}
