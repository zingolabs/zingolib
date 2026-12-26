use std::cell::OnceCell;
use std::collections::BTreeMap;

use zcash_keys::keys::UnifiedFullViewingKey;
use zip32::{AccountId, DiversifierIndex, Scope};

use super::unified::UnifiedKeyStore;

#[cfg(test)]
thread_local! {
    pub(in crate::wallet) static DERIVATIONS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

fn full_viewing_key(unified_key: &UnifiedKeyStore) -> Option<UnifiedFullViewingKey> {
    #[cfg(test)]
    DERIVATIONS.with(|derivations| derivations.set(derivations.get() + 1));

    UnifiedFullViewingKey::try_from(unified_key).ok()
}

pub(crate) struct ViewingKeys<'wallet> {
    pub(super) unified_keys: &'wallet BTreeMap<AccountId, UnifiedKeyStore>,
    pub(super) derived: OnceCell<BTreeMap<AccountId, UnifiedFullViewingKey>>,
}

impl ViewingKeys<'_> {
    fn derived(&self) -> &BTreeMap<AccountId, UnifiedFullViewingKey> {
        self.derived.get_or_init(|| {
            self.unified_keys
                .iter()
                .filter_map(|(&account_id, unified_key)| {
                    Some((account_id, full_viewing_key(unified_key)?))
                })
                .collect()
        })
    }

    pub(super) fn of_account(&self, account_id: AccountId) -> Option<&UnifiedFullViewingKey> {
        self.derived().get(&account_id)
    }

    pub(crate) fn sapling_index(
        &self,
        address: &sapling_crypto::PaymentAddress,
    ) -> Option<(AccountId, DiversifierIndex)> {
        self.derived().iter().find_map(|(&account_id, key)| {
            let (diversifier_index, _scope) = key.sapling()?.decrypt_diversifier(address)?;
            Some((account_id, diversifier_index))
        })
    }

    pub(crate) fn orchard_index(
        &self,
        address: &orchard::Address,
    ) -> Option<(AccountId, Scope, DiversifierIndex)> {
        self.derived().iter().find_map(|(&account_id, key)| {
            let key = key.orchard()?;
            [Scope::External, Scope::Internal]
                .into_iter()
                .find_map(|scope| {
                    let diversifier_index = key.to_ivk(scope).diversifier_index(address)?;
                    Some((account_id, scope, diversifier_index))
                })
        })
    }
}
