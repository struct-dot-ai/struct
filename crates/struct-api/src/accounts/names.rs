//! People by the names they gave when they joined, for views that name who saved something.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use async_trait::async_trait;

use super::AccountStore;
use crate::dashboards::Names;
use crate::store::StoreError;

/// Names people by their account: the name they gave, never their email address. Someone without
/// one, or removed since, is left out. Keys are not named here.
#[derive(Clone)]
pub struct AccountNames {
    store: Arc<dyn AccountStore>,
}

impl AccountNames {
    pub fn new(store: Arc<dyn AccountStore>) -> Self {
        Self { store }
    }
}

#[async_trait]
impl Names for AccountNames {
    async fn people(
        &self,
        user_ids: &BTreeSet<String>,
    ) -> Result<BTreeMap<String, String>, StoreError> {
        let mut names = BTreeMap::new();
        for id in user_ids {
            let name = self.store.user_by_id(id).await?.and_then(|user| user.name);
            if let Some(name) = name.filter(|name| !name.trim().is_empty()) {
                names.insert(id.clone(), name);
            }
        }
        Ok(names)
    }

    async fn keys(
        &self,
        _key_ids: &BTreeSet<String>,
    ) -> Result<BTreeMap<String, String>, StoreError> {
        Ok(BTreeMap::new())
    }
}
