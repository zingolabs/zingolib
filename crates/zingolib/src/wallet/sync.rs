//! Trait implementations for interfacing [`crate::wallet::LightWallet`] with [`pepper_sync`] sync engine.

use std::collections::{BTreeMap, HashMap};

use zl_common::address_book::TransparentAddressBook;

use pepper_sync::wallet::{
    NullifierMap, OutputId, ScanTarget, ShardTrees, SyncState, WalletBlock,
    traits::{
        SyncBlocks, SyncNullifiers, SyncOutPoints, SyncShardTrees, SyncTransactions, SyncWallet,
    },
};
use zcash_keys::{address::UnifiedAddress, keys::UnifiedFullViewingKey};
use zcash_protocol::consensus::BlockHeight;
use zip32::{AccountId, DiversifierIndex};

use super::{LightWallet, error::WalletError, keys::unified::UnifiedAddressId};

/// The address stored at an index with a discovered receiver filled in, keeping
/// its other shielded receiver and its expiry metadata. The wallet issues no
/// address with a transparent receiver, so none is carried.
fn with_discovered_receiver(
    stored: Option<&UnifiedAddress>,
    orchard: Option<orchard::Address>,
    sapling: Option<sapling_crypto::PaymentAddress>,
) -> UnifiedAddress {
    let (stored_orchard, stored_sapling, expiry_height, expiry_time) = match stored {
        Some(address) => (
            address.orchard().copied(),
            address.sapling().cloned(),
            address.expiry_height(),
            address.expiry_time(),
        ),
        None => (None, None, None, None),
    };
    UnifiedAddress::from_receivers(
        orchard.or(stored_orchard),
        sapling.or(stored_sapling),
        None,
        expiry_height,
        expiry_time,
    )
    .expect("a discovered receiver is a shielded receiver")
}

impl SyncWallet for LightWallet {
    type Error = WalletError;

    fn get_birthday(&self) -> Result<BlockHeight, Self::Error> {
        Ok(self.birthday())
    }

    fn get_sync_state(&self) -> Result<&SyncState, Self::Error> {
        Ok(&self.sync_state)
    }

    fn get_sync_state_mut(&mut self) -> Result<&mut SyncState, Self::Error> {
        Ok(&mut self.sync_state)
    }

    fn get_unified_full_viewing_keys(
        &self,
    ) -> Result<HashMap<AccountId, UnifiedFullViewingKey>, Self::Error> {
        self.unified_key_store
            .iter()
            .map(|(account_id, key)| Ok((*account_id, UnifiedFullViewingKey::try_from(key)?)))
            .collect()
    }

    // The unified address index for a given account is equal to the orchard diversifier index used to derive the orchard address.
    fn add_orchard_address(
        &mut self,
        account_id: zip32::AccountId,
        address: orchard::Address,
        diversifier_index: DiversifierIndex,
    ) -> Result<(), Self::Error> {
        let Ok(address_index) = u32::try_from(diversifier_index) else {
            return Ok(());
        };
        let address_id = UnifiedAddressId {
            account_id,
            address_index,
        };
        let stored = self.unified_addresses.get(&address_id);
        if stored.is_some_and(|wallet_address| wallet_address.orchard() == Some(&address)) {
            return Ok(());
        }
        self.unified_addresses.insert(
            address_id,
            with_discovered_receiver(stored, Some(address), None),
        );

        Ok(())
    }

    // The unified address index for a given account is equal to the (n-1)th valid sapling diversifier incrementing
    // from a diversifier index of 0.
    // For example, if the sapling address is associated with the 10th valid diversifier, this address will be added
    // to the unified address of index 9.
    // Unified address discovery for sapling addresses is limited to the 16-bit index space (0..=65535)
    // as very high indexes become computationally expensive.
    fn add_sapling_address(
        &mut self,
        account_id: zip32::AccountId,
        address: sapling_crypto::PaymentAddress,
        diversifier_index: DiversifierIndex,
    ) -> Result<(), Self::Error> {
        const SAPLING_DIVERSIFIER_INDEX_LIMIT: u128 = 2u128.pow(16);
        if u128::from(diversifier_index) >= SAPLING_DIVERSIFIER_INDEX_LIMIT {
            return Ok(());
        }

        let address_index = self.sapling_unified_address_index(account_id, diversifier_index)?;
        let address_id = UnifiedAddressId {
            account_id,
            address_index,
        };
        let stored = self.unified_addresses.get(&address_id);
        if stored.is_some_and(|wallet_address| wallet_address.sapling() == Some(&address)) {
            return Ok(());
        }
        self.unified_addresses.insert(
            address_id,
            with_discovered_receiver(stored, None, Some(address)),
        );

        Ok(())
    }

    fn get_transparent_address_book(&self) -> Result<&TransparentAddressBook, Self::Error> {
        Ok(&self.transparent_book)
    }

    fn get_transparent_address_book_mut(
        &mut self,
    ) -> Result<&mut TransparentAddressBook, Self::Error> {
        Ok(&mut self.transparent_book)
    }

    fn set_save_flag(&mut self) -> Result<(), Self::Error> {
        self.save_required = true;
        Ok(())
    }

    fn wallet_data_truncated(&mut self, truncate_height: BlockHeight) -> Result<(), Self::Error> {
        if let Some(migration) = self.migration.as_mut() {
            migration.state.truncate_to_height(truncate_height);
        }
        Ok(())
    }
}

impl SyncBlocks for LightWallet {
    fn get_wallet_block(&self, block_height: BlockHeight) -> Result<WalletBlock, Self::Error> {
        self.wallet_blocks
            .get(&block_height)
            .cloned()
            .ok_or(WalletError::BlockNotFound(block_height))
    }

    fn get_wallet_blocks_mut(
        &mut self,
    ) -> Result<&mut BTreeMap<BlockHeight, WalletBlock>, Self::Error> {
        Ok(&mut self.wallet_blocks)
    }
}

impl SyncTransactions for LightWallet {
    fn get_wallet_transactions(
        &self,
    ) -> Result<
        &HashMap<zcash_primitives::transaction::TxId, pepper_sync::wallet::TransactionRecord>,
        Self::Error,
    > {
        Ok(&self.wallet_transactions)
    }

    fn get_wallet_transactions_mut(
        &mut self,
    ) -> Result<
        &mut HashMap<zcash_primitives::transaction::TxId, pepper_sync::wallet::TransactionRecord>,
        Self::Error,
    > {
        Ok(&mut self.wallet_transactions)
    }
}

impl SyncNullifiers for LightWallet {
    fn get_nullifiers(&self) -> Result<&NullifierMap, Self::Error> {
        Ok(&self.nullifier_map)
    }

    fn get_nullifiers_mut(&mut self) -> Result<&mut NullifierMap, Self::Error> {
        Ok(&mut self.nullifier_map)
    }
}

impl SyncOutPoints for LightWallet {
    fn get_outpoints(&self) -> Result<&BTreeMap<OutputId, ScanTarget>, Self::Error> {
        Ok(&self.outpoint_map)
    }

    fn get_outpoints_mut(&mut self) -> Result<&mut BTreeMap<OutputId, ScanTarget>, Self::Error> {
        Ok(&mut self.outpoint_map)
    }
}

impl SyncShardTrees for LightWallet {
    fn get_shard_trees(&self) -> Result<&ShardTrees, Self::Error> {
        Ok(&self.shard_trees)
    }

    fn get_shard_trees_mut(&mut self) -> Result<&mut ShardTrees, Self::Error> {
        Ok(&mut self.shard_trees)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutils::test_vectors::seeds;
    use crate::{
        config::{ChainType, WalletConfig},
        mocks::default_zaddr,
        testutils::default_test_wallet_settings,
        wallet::LightWallet,
    };
    use sapling_crypto::zip32::DiversifiableFullViewingKey;
    use zip32::DiversifierIndex;

    fn test_wallet() -> LightWallet {
        LightWallet::new(
            ChainType::Mainnet,
            WalletConfig::MnemonicPhrase {
                mnemonic_phrase: seeds::HOSPITAL_MUSEUM_SEED.to_string(),
                no_of_accounts: 1.try_into().unwrap(),
                birthday: 419200,
                wallet_settings: default_test_wallet_settings(),
            },
        )
        .unwrap()
    }

    /// Index 65 536 (`2u128.pow(16)`, the exclusive upper bound of the 16-bit index space) must
    /// early-return `Ok(())` without inserting an address.
    #[test]
    fn add_sapling_address_at_limit_early_returns() {
        let mut wallet = test_wallet();
        let (_, _, addr) = default_zaddr();
        let account_id = zip32::AccountId::try_from(0).unwrap();

        let at_limit = DiversifierIndex::from(65536u32);
        let before = wallet.unified_addresses().len();
        let result = SyncWallet::add_sapling_address(&mut wallet, account_id, addr, at_limit);

        assert!(result.is_ok());
        assert_eq!(
            wallet.unified_addresses().len(),
            before,
            "early return must not insert an address"
        );
    }

    /// A receiver discovered at an index joins the address stored there without
    /// displacing its other receiver or the expiry it was issued with.
    #[test]
    fn a_discovered_receiver_keeps_the_stored_expiry() {
        let (_, _, sapling) = default_zaddr();
        let spending_key = orchard::keys::SpendingKey::from_bytes([0; 32]).unwrap();
        let orchard = orchard::keys::FullViewingKey::from(&spending_key)
            .address_at(0u32, zip32::Scope::External);
        let stored = UnifiedAddress::from_receivers(
            Some(orchard),
            None,
            None,
            Some(BlockHeight::from_u32(3_000_000)),
            Some(1_900_000_000),
        )
        .unwrap();

        let merged = with_discovered_receiver(Some(&stored), None, Some(sapling));

        assert_eq!(merged.orchard(), Some(&orchard));
        assert_eq!(merged.sapling(), Some(&sapling));
        assert_eq!(merged.expiry_height(), stored.expiry_height());
        assert_eq!(merged.expiry_time(), stored.expiry_time());
    }

    /// An index below the 16-bit limit must pass the guard and insert the sapling address into
    /// `unified_addresses`, not silently discard it.
    #[test]
    fn add_sapling_address_below_limit_proceeds_past_guard() {
        let mut wallet = test_wallet();
        let (_, _, addr) = default_zaddr();
        let account_id = zip32::AccountId::try_from(0).unwrap();

        let fvk = DiversifiableFullViewingKey::try_from(
            wallet.unified_key_store.get(&account_id).unwrap(),
        )
        .unwrap();
        let (first_valid_diversifier, _) = fvk.find_address(DiversifierIndex::new()).unwrap();

        let result =
            SyncWallet::add_sapling_address(&mut wallet, account_id, addr, first_valid_diversifier);
        assert!(result.is_ok());
        assert!(
            wallet
                .unified_addresses()
                .values()
                .any(|ua| ua.sapling() == Some(&addr)),
            "sapling address must appear in unified_addresses after proceeding past the guard"
        );
    }
}
