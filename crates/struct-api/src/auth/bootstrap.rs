//! First start: the administrator key and the ingest key signing secret.
//!
//! **The administrator key** is the first sign-in. The operator gets it one of two ways:
//!
//! - **Written to a file** (the default). At first start the server makes a key, writes it to a
//!   file that only the server's user can read, and stores its hash. The file is created new, so
//!   an existing one is never overwritten. The log says where the file is and never shows the key.
//!   The operator reads it once, keeps it in a secret store, and deletes the file. Anyone who can
//!   read the data directory the file sits in could already write their own key into the store,
//!   so the file adds no new way in while it lasts.
//! - **Given by the operator.** The operator makes a key (`ak-` and 43 base64url characters) and
//!   hands it over, for example as a mounted secret file. The server stores its hash; if another
//!   administrator key was stored, the given one replaces it, which is also how to rotate it.
//!
//! When the store already holds an administrator key, nothing is made or written. When several
//! copies of the server start at once against one store, one key is stored between them.
//!
//! **The signing secret** signs every new ingest key. It is made at first start and kept in the
//! store, unless the operator configures one (for example to share it with an ingest process
//! that cannot read the store).

use std::fmt;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

use crate::auth::keys::{self, KeyKind};
use crate::auth::signing::SigningSecret;
use crate::store::{KeyRecord, KeyStore, StoreError};
use crate::time::Clock;

/// The key id of a signing secret made at first start.
pub const FIRST_SIGNING_KEY_ID: &str = "k1";

/// Where the administrator key comes from at first start. Its `Debug` never shows a given key.
#[derive(Clone)]
pub enum AdminKeySource {
    /// Make one when none is stored, and write it to this file.
    WriteTo(PathBuf),
    /// Use this key, given by the operator.
    Given(String),
}

impl fmt::Debug for AdminKeySource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AdminKeySource::WriteTo(file) => f.debug_tuple("WriteTo").field(file).finish(),
            AdminKeySource::Given(_) => f.write_str("Given(..)"),
        }
    }
}

/// What first start did about the administrator key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdminKeyOutcome {
    /// The store held one; nothing changed.
    AlreadyStored,
    /// A new key was made, stored, and written to this file.
    Created { file: PathBuf },
    /// The store held none, and this file held a key from an earlier start; it was stored.
    TakenFromFile { file: PathBuf },
    /// Another copy of the server stored a key first; this one wrote nothing.
    StoredByAnotherServer,
    /// The given key is now the administrator key; `replaced` when another one was stored.
    Given { replaced: bool },
}

/// First start could not finish. The server must not start without an administrator key.
#[derive(Debug)]
pub enum BootstrapError {
    Store(StoreError),
    File {
        file: PathBuf,
        error: std::io::Error,
    },
    NotAnAdminKey(String),
}

impl fmt::Display for BootstrapError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BootstrapError::Store(error) => write!(f, "{error}"),
            BootstrapError::File { file, error } => write!(f, "{}: {error}", file.display()),
            BootstrapError::NotAnAdminKey(source) => write!(
                f,
                "{source} does not hold an administrator key (ak- and 43 base64url characters); \
                 move it away to have a new key made"
            ),
        }
    }
}

impl std::error::Error for BootstrapError {}

impl From<StoreError> for BootstrapError {
    fn from(error: StoreError) -> Self {
        BootstrapError::Store(error)
    }
}

fn admin_record(key: &str, clock: &dyn Clock) -> KeyRecord {
    let now = clock.now();
    KeyRecord {
        id: uuid::Uuid::new_v4().to_string(),
        kind: KeyKind::Admin,
        name: "Administrator key".into(),
        description: None,
        prefix: keys::display_prefix(key),
        key_hash: keys::key_hash(key),
        scopes: Vec::new(),
        signing_key_id: None,
        reads_granted_pairs_only: false,
        observation_reads_all: false,
        issued_as_ingest: false,
        expires_at: None,
        created_by: "first-start".into(),
        created_at: now,
        updated_at: now,
    }
}

/// Make sure the store holds an administrator key, from `source`.
pub async fn ensure_admin_key(
    store: &dyn KeyStore,
    clock: &dyn Clock,
    source: AdminKeySource,
) -> Result<AdminKeyOutcome, BootstrapError> {
    match source {
        AdminKeySource::Given(key) => {
            let key = key.trim();
            if !keys::is_admin_key_shape(key) {
                return Err(BootstrapError::NotAnAdminKey(
                    "the given administrator key".into(),
                ));
            }
            let record = admin_record(key, clock);
            match store.admin_key().await? {
                Some(stored) if stored.key_hash == record.key_hash => {
                    Ok(AdminKeyOutcome::AlreadyStored)
                }
                Some(_) => {
                    store.replace_admin_key(record).await?;
                    tracing::info!(
                        "the administrator key was replaced by the one given in configuration"
                    );
                    Ok(AdminKeyOutcome::Given { replaced: true })
                }
                None => {
                    if !store.insert_admin_key_if_none(record.clone()).await? {
                        // Another copy stored one first; the given key still wins.
                        store.replace_admin_key(record).await?;
                    }
                    tracing::info!("the administrator key given in configuration is stored");
                    Ok(AdminKeyOutcome::Given { replaced: false })
                }
            }
        }
        AdminKeySource::WriteTo(file) => {
            if store.admin_key().await?.is_some() {
                return Ok(AdminKeyOutcome::AlreadyStored);
            }
            let key = keys::new_admin_key();
            match create_owner_only(&file, &key) {
                Ok(()) => {}
                Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                    return take_from_file(store, clock, file).await
                }
                Err(error) => return Err(BootstrapError::File { file, error }),
            }
            // On a store error the file stays: if the key was stored after all, it is the stored
            // key; if not, the next start finds the file and stores its key.
            let stored_here = store
                .insert_admin_key_if_none(admin_record(&key, clock))
                .await?;
            // Another start stored a key first. One sharing this file may have read it and stored
            // this very key; then the file holds the stored key and must stay.
            let ours = stored_here || holds_stored_key(store, &key).await?;
            if ours {
                tracing::info!(
                    file = %file.display(),
                    "administrator key created: read it from this file, keep it in a secret store, then delete the file"
                );
                Ok(AdminKeyOutcome::Created { file })
            } else {
                // The key in the file was never stored: remove it, so it cannot mislead.
                let _ = std::fs::remove_file(&file);
                Ok(AdminKeyOutcome::StoredByAnotherServer)
            }
        }
    }
}

async fn take_from_file(
    store: &dyn KeyStore,
    clock: &dyn Clock,
    file: PathBuf,
) -> Result<AdminKeyOutcome, BootstrapError> {
    let text = std::fs::read_to_string(&file).map_err(|error| BootstrapError::File {
        file: file.clone(),
        error,
    })?;
    let key = text.trim();
    if !keys::is_admin_key_shape(key) {
        return Err(BootstrapError::NotAnAdminKey(file.display().to_string()));
    }
    if store
        .insert_admin_key_if_none(admin_record(key, clock))
        .await?
    {
        tracing::info!(file = %file.display(), "the administrator key in this file is stored");
        Ok(AdminKeyOutcome::TakenFromFile { file })
    } else if holds_stored_key(store, key).await? {
        // The start that wrote the file stored its key first.
        Ok(AdminKeyOutcome::AlreadyStored)
    } else {
        tracing::warn!(file = %file.display(), "this file does not hold the stored administrator key");
        Ok(AdminKeyOutcome::StoredByAnotherServer)
    }
}

/// Whether `key` is the administrator key the store holds.
async fn holds_stored_key(store: &dyn KeyStore, key: &str) -> Result<bool, BootstrapError> {
    let hash = keys::key_hash(key);
    Ok(store
        .admin_key()
        .await?
        .is_some_and(|stored| stored.key_hash == hash))
}

/// Write `key` to a new file only its owner can read. An existing file is never touched, and the
/// file appears whole: the key is written to a temporary file beside it, which is then linked to
/// the name (`link` fails if the name exists), so another start never reads half a key.
fn create_owner_only(file: &Path, key: &str) -> std::io::Result<()> {
    let name = file
        .file_name()
        .map_or_else(|| "admin-key".into(), |n| n.to_string_lossy());
    let temporary = file.with_file_name(format!(".{name}.{}.tmp", uuid::Uuid::new_v4()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let written = options.open(&temporary).and_then(|mut handle| {
        handle.write_all(format!("{key}\n").as_bytes())?;
        handle.sync_all()
    });
    let linked = written.and_then(|()| std::fs::hard_link(&temporary, file));
    let _ = std::fs::remove_file(&temporary);
    linked
}

/// Make a new administrator key and replace the stored one with it; the old key stops working at
/// once. Returns the new key, for an operator's command to show once.
pub async fn rotate_admin_key(
    store: &dyn KeyStore,
    clock: &dyn Clock,
) -> Result<String, BootstrapError> {
    let key = keys::new_admin_key();
    store.replace_admin_key(admin_record(&key, clock)).await?;
    tracing::info!("the administrator key was replaced");
    Ok(key)
}

/// The secret new ingest keys are signed with: the configured one, else the stored one, else a new
/// one made and stored now.
pub async fn ensure_signing_secret(
    store: &dyn KeyStore,
    configured: Option<SigningSecret>,
) -> Result<SigningSecret, BootstrapError> {
    if let Some(secret) = configured {
        return Ok(secret);
    }
    if let Some(secret) = store.signing_secret().await? {
        return Ok(secret);
    }
    let made = SigningSecret::generate(FIRST_SIGNING_KEY_ID)
        .map_err(|e| BootstrapError::Store(StoreError(e)))?;
    if store.insert_signing_secret_if_none(made.clone()).await? {
        tracing::info!(key_id = %made.key_id, "ingest key signing secret created");
        return Ok(made);
    }
    store
        .signing_secret()
        .await?
        .ok_or_else(|| BootstrapError::Store(StoreError("the signing secret vanished".into())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::MemoryStore;
    use crate::time::SystemClock;

    /// A directory of its own for one test, removed when the test ends.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("struct-api-{}-{name}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn file(&self) -> PathBuf {
            self.0.join("admin-key")
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test]
    async fn first_start_writes_a_key_that_signs_in_and_stores_only_its_hash() {
        let store = MemoryStore::new();
        let scratch = Scratch::new("first");
        let file = scratch.file();
        let outcome = ensure_admin_key(&store, &SystemClock, AdminKeySource::WriteTo(file.clone()))
            .await
            .unwrap();
        assert_eq!(outcome, AdminKeyOutcome::Created { file: file.clone() });
        let key = std::fs::read_to_string(&file).unwrap().trim().to_owned();
        assert!(keys::is_admin_key_shape(&key));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&file).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        let stored = store.admin_key().await.unwrap().unwrap();
        assert_eq!(stored.key_hash, keys::key_hash(&key));
        assert!(!format!("{stored:?}").contains(&key));

        // A second start changes nothing and writes nothing.
        std::fs::remove_file(&file).unwrap();
        let again = ensure_admin_key(&store, &SystemClock, AdminKeySource::WriteTo(file.clone()))
            .await
            .unwrap();
        assert_eq!(again, AdminKeyOutcome::AlreadyStored);
        assert!(!file.exists());
        // Only the key file was ever there: the temporary file it was written to is gone.
        assert_eq!(std::fs::read_dir(&scratch.0).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn a_key_file_from_an_earlier_start_is_taken_when_the_store_holds_none() {
        let scratch = Scratch::new("earlier");
        let file = scratch.file();
        let key = keys::new_admin_key();
        std::fs::write(&file, format!("{key}\n")).unwrap();
        let store = MemoryStore::new();
        let outcome = ensure_admin_key(&store, &SystemClock, AdminKeySource::WriteTo(file.clone()))
            .await
            .unwrap();
        assert_eq!(
            outcome,
            AdminKeyOutcome::TakenFromFile { file: file.clone() }
        );
        assert_eq!(
            store.admin_key().await.unwrap().unwrap().key_hash,
            keys::key_hash(&key)
        );

        std::fs::write(&file, "not a key").unwrap();
        let error = ensure_admin_key(
            &MemoryStore::new(),
            &SystemClock,
            AdminKeySource::WriteTo(file),
        )
        .await;
        assert!(matches!(error, Err(BootstrapError::NotAnAdminKey(_))));
    }

    #[tokio::test]
    async fn a_given_key_is_stored_and_replaces_another() {
        let store = MemoryStore::new();
        let first = keys::new_admin_key();
        let outcome = ensure_admin_key(&store, &SystemClock, AdminKeySource::Given(first.clone()))
            .await
            .unwrap();
        assert_eq!(outcome, AdminKeyOutcome::Given { replaced: false });
        let again = ensure_admin_key(&store, &SystemClock, AdminKeySource::Given(first))
            .await
            .unwrap();
        assert_eq!(again, AdminKeyOutcome::AlreadyStored);
        let second = keys::new_admin_key();
        let outcome = ensure_admin_key(&store, &SystemClock, AdminKeySource::Given(second.clone()))
            .await
            .unwrap();
        assert_eq!(outcome, AdminKeyOutcome::Given { replaced: true });
        assert_eq!(
            store.admin_key().await.unwrap().unwrap().key_hash,
            keys::key_hash(&second)
        );
        assert_eq!(store.keys().len(), 1);
        let bad = ensure_admin_key(
            &store,
            &SystemClock,
            AdminKeySource::Given("sk-nope".into()),
        )
        .await;
        assert!(matches!(bad, Err(BootstrapError::NotAnAdminKey(_))));
        let shown = format!("{:?}", AdminKeySource::Given(second.clone()));
        assert!(!shown.contains(&second), "{shown}");
    }

    #[tokio::test]
    async fn the_signing_secret_is_made_once_and_kept() {
        let store = MemoryStore::new();
        let made = ensure_signing_secret(&store, None).await.unwrap();
        assert_eq!(made.key_id, FIRST_SIGNING_KEY_ID);
        assert_eq!(ensure_signing_secret(&store, None).await.unwrap(), made);
        let configured = SigningSecret::generate("k7").unwrap();
        assert_eq!(
            ensure_signing_secret(&store, Some(configured.clone()))
                .await
                .unwrap(),
            configured
        );
    }

    #[tokio::test]
    async fn a_store_that_cannot_be_read_stops_first_start() {
        let store = MemoryStore::new();
        store.set_unavailable(true);
        let scratch = Scratch::new("down");
        let file = scratch.file();
        let error =
            ensure_admin_key(&store, &SystemClock, AdminKeySource::WriteTo(file.clone())).await;
        assert!(matches!(error, Err(BootstrapError::Store(_))));
        assert!(!file.exists());
    }
}
