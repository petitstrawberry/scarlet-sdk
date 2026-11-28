//! Guest identities belong to the image, independently of the builder's UID.
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub(super) struct User {
    name: String,
    uid: u32,
    gid: Option<u32>,
    #[serde(default)]
    groups: Vec<u32>,
    password_hash_file: Option<PathBuf>,
}

#[derive(Default)]
pub(super) struct Accounts {
    homes: BTreeMap<PathBuf, (u32, u32)>,
    records: String,
}

impl Accounts {
    pub(super) fn prepare(
        users: &[User],
        console_root: bool,
        project: &Path,
        staging: &Path,
    ) -> Result<Self, String> {
        let mut accounts = Accounts::default();
        let mut uids = BTreeSet::new();
        for user in users {
            let name = &user.name;
            if name.is_empty()
                || name.len() > 32
                || !name.as_bytes()[0].is_ascii_lowercase()
                || !name.bytes().all(|b| {
                    b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_')
                })
            {
                return Err("invalid console account name".into());
            }
            let gid = user.gid.unwrap_or(user.uid);
            let root = name == "root";
            if (user.uid == 0) != root
                || (gid == 0) != root
                || user.uid == u32::MAX
                || gid == u32::MAX
                || user.groups.iter().any(|&id| id == 0 || id == u32::MAX)
            {
                return Err(format!("invalid UID or GID for {name}"));
            }
            let home = if root {
                PathBuf::from("root")
            } else {
                Path::new("home").join(name)
            };
            if !uids.insert(user.uid) || accounts.homes.insert(home, (user.uid, gid)).is_some() {
                return Err(format!("duplicate console account name or UID for {name}"));
            }
            let hash = match &user.password_hash_file {
                None => "!".into(),
                Some(path) => {
                    let hash = fs::read_to_string(project.join(path))
                        .map_err(|e| format!("cannot read password-hash-file for {name}: {e}"))?;
                    let hash = hash.trim_end_matches(['\r', '\n']);
                    if hash.len() != 60
                        || !(hash.starts_with("$2b$12$") || hash.starts_with("$2y$12$"))
                        || !hash[7..]
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'/'))
                    {
                        return Err(format!("expected one bcrypt cost-12 verifier for {name}"));
                    }
                    hash.to_owned()
                }
            };
            let groups = user
                .groups
                .iter()
                .map(u32::to_string)
                .collect::<Vec<_>>()
                .join(",");
            use std::fmt::Write as _;
            writeln!(
                &mut accounts.records,
                "{name}:{}:{gid}:{groups}:{hash}",
                user.uid
            )
            .unwrap();
        }
        if console_root && !uids.contains(&0) {
            accounts.homes.insert(PathBuf::from("root"), (0, 0));
            accounts.records.push_str("root:0:0::\n");
        }
        if accounts.records.len() > 65536 {
            return Err("console account database exceeds 64 KiB".into());
        }
        let db = staging.join("etc/scarlet-users");
        super::ensure_no_symlink_ancestors(staging, &db)?;
        if db.exists() {
            return Err("image users conflict with a layer providing /etc/scarlet-users".into());
        }
        for dir in [PathBuf::from("etc"), PathBuf::from("home")]
            .into_iter()
            .chain(accounts.homes.keys().cloned())
        {
            let path = staging.join(dir);
            super::ensure_no_symlink_ancestors(staging, &path)?;
            fs::create_dir_all(&path)
                .map_err(|e| format!("cannot stage {}: {e}", path.display()))?;
        }
        Ok(accounts)
    }

    /// Guest owner of a staged path: the account owning its home, else root.
    pub(super) fn owner(&self, path: &Path) -> (u32, u32) {
        path.ancestors()
            .find_map(|ancestor| self.homes.get(ancestor))
            .copied()
            .unwrap_or((0, 0))
    }

    /// Directory permissions the account database requires.
    pub(super) fn directory_mode(&self, path: &Path) -> Option<u32> {
        if self.homes.contains_key(path) {
            Some(0o700)
        } else if path == Path::new("etc") || path == Path::new("home") {
            Some(0o755)
        } else {
            None
        }
    }

    /// Contents of `/etc/scarlet-users`, written root-owned with mode 0600.
    pub(super) fn records(&self) -> &[u8] {
        self.records.as_bytes()
    }

    /// Give recorded layer metadata the same ownership and directory modes the
    /// guest tree stream writes, so the later debugfs pass keeps them.
    pub(super) fn apply_ownership(&self, metadata: &mut super::metadata::CompositionMetadata) {
        metadata.for_each_mut(|path, node| {
            // The account stream writes the guest tree without host identities;
            // keep inferred owners (copy layers, implied parents) root in the same way.
            if node.inferred {
                node.uid = 0;
                node.gid = 0;
            }
            if let Some((uid, gid)) = path
                .ancestors()
                .find_map(|ancestor| self.homes.get(ancestor))
            {
                node.uid = *uid;
                node.gid = *gid;
            }
            if let Some(mode) = self.directory_mode(path) {
                node.mode = (node.mode & !0o7777) | mode;
            }
        });
    }
}
