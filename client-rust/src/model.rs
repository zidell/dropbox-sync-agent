use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct LocalEntry {
    pub path: String,
    #[serde(rename = "type")]
    pub entry_type: String,
    pub size: i64,
    pub modified_unix_ns: i64,
}

impl LocalEntry {
    pub fn is_directory(&self) -> bool {
        self.entry_type == "directory"
    }

    pub fn content_equal(&self, other: &Self) -> bool {
        self.entry_type == other.entry_type
            && (self.is_directory()
                || (self.size == other.size && self.modified_unix_ns == other.modified_unix_ns))
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Hash {
    pub algorithm: String,
    pub value: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RemoteEntry {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub path: String,
    #[serde(rename = "type")]
    pub entry_type: String,
    pub size: i64,
    pub modified_ms: i64,
    pub hash: Option<Hash>,
    #[serde(default)]
    pub revision: String,
}

impl RemoteEntry {
    pub fn is_directory(&self) -> bool {
        self.entry_type == "directory"
    }

    pub fn content_equal(&self, other: &Self) -> bool {
        self.entry_type == other.entry_type
            && self.size == other.size
            && self.modified_ms == other.modified_ms
            && self.revision == other.revision
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Event {
    pub kind: String,
    pub path: String,
    pub entry: Option<RemoteEntry>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PendingLocal {
    pub kind: String,
    pub path: String,
    pub before: Option<LocalEntry>,
    pub entry: Option<LocalEntry>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LocalChangeKind {
    Upsert,
    Mkdir,
    Delete,
    Rmdir,
}

impl LocalChangeKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Upsert => "upsert",
            Self::Mkdir => "mkdir",
            Self::Delete => "delete",
            Self::Rmdir => "rmdir",
        }
    }

    pub fn rank(&self) -> u8 {
        match self {
            Self::Delete => 0,
            Self::Rmdir => 1,
            Self::Mkdir => 2,
            Self::Upsert => 3,
        }
    }
}

#[derive(Clone, Debug)]
pub struct LocalChange {
    pub kind: LocalChangeKind,
    pub path: String,
    pub before: Option<LocalEntry>,
    pub entry: Option<LocalEntry>,
}
