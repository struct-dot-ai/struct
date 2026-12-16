//! Admission for bindings the installer stages, including retired aliases still needed by
//! delivery. Standalone native events have their own layout and encoding allowances.
#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::sync::Arc;

pub type BindingKey = (u64, String, String);

pub const BINDING_LIMITS: (usize, usize) = (10_000, 64 * 1024 * 1024);

#[derive(Default)]
pub struct BindingBudget {
    aliases: HashMap<BindingKey, Arc<ArtifactCharge>>,
    bindings: usize,
    bytes: usize,
    #[cfg(feature = "adapter-test-surface")]
    test_limits: Option<(usize, usize)>,
}

struct ArtifactCharge {
    bytes: usize,
}

impl BindingBudget {
    /// An unchanged binding may share its artifact charge, but always takes an alias.
    pub fn reserve(
        &mut self,
        key: BindingKey,
        reuse: Option<&BindingKey>,
        bytes: usize,
        limits: (usize, usize),
    ) -> bool {
        if self.aliases.contains_key(&key) {
            return true;
        }
        #[cfg(feature = "adapter-test-surface")]
        let limits = self.test_limits.unwrap_or(limits);
        let (max_bindings, max_bytes) = limits;
        if self.aliases.len() >= max_bindings.saturating_mul(2) {
            return false;
        }
        let charge = match reuse.and_then(|key| self.aliases.get(key)).cloned() {
            Some(charge) => charge,
            None => {
                let total = self.bytes.saturating_add(bytes);
                if self.bindings >= max_bindings || total > max_bytes {
                    return false;
                }
                self.bindings = self.bindings.saturating_add(1);
                self.bytes = total;
                Arc::new(ArtifactCharge { bytes })
            }
        };
        self.aliases.insert(key, charge);
        true
    }

    #[cfg(feature = "adapter-test-surface")]
    pub fn set_test_limits(&mut self, limits: (usize, usize)) {
        self.test_limits = Some(limits);
    }

    pub fn release(&mut self, key: &BindingKey) {
        if let Some(charge) = self.aliases.remove(key) {
            if Arc::strong_count(&charge) == 1 {
                self.bindings = self.bindings.saturating_sub(1);
                self.bytes = self.bytes.saturating_sub(charge.bytes);
            }
        }
    }

    pub fn usage(&self) -> (usize, usize, usize) {
        (self.bindings, self.bytes, self.aliases.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_charges_survive_retired_aliases_and_keep_the_alias_limit() {
        let mut budget = BindingBudget::default();
        let key = |generation| (generation, "obs".to_owned(), "member".to_owned());
        let limits = (1, 128);
        assert!(budget.reserve(key(1), None, 128, limits));
        assert!(budget.reserve(key(2), Some(&key(1)), 128, limits));
        assert_eq!(budget.usage(), (1, 128, 2));
        assert!(!budget.reserve(key(3), Some(&key(2)), 128, limits));
        budget.release(&key(1));
        assert_eq!(budget.usage(), (1, 128, 1));
        assert!(!budget.reserve(key(3), None, 1, limits));
        assert!(budget.reserve(key(3), Some(&key(2)), 128, limits));
        budget.release(&key(2));
        budget.release(&key(3));
        assert_eq!(budget.usage(), (0, 0, 0));
        assert!(!budget.reserve(key(4), None, 129, limits));
        assert!(budget.reserve(key(4), None, 64, limits));
    }
}
