//! [`crate::wallet::LightWallet`] methods associated with keys and address derivation.

use std::collections::BTreeSet;

use pepper_sync::{
    keys::transparent::{self, TransparentAddressId, TransparentScope},
    wallet::{KeyIdInterface, OutputInterface, TransparentOutput},
};
use unified::{ReceiverSelection, UnifiedAddressId, UnifiedKeyStore};
use zcash_address::ZcashAddress;
use zcash_keys::address::{Address, TransparentReceiver, UnifiedAddress};
use zcash_keys::keys::transparent::NonHardenedChildIndex;
use zcash_transparent::address::TransparentAddress;
use zip32::DiversifierIndex;
use zl_common::address_book::BookError;

use super::{LightWallet, error::KeyError};

pub mod unified;

#[derive(Debug, Clone, PartialEq, Eq)]

pub enum AddressOwnership {
    Unified {
        account_id: zip32::AccountId,
        address_index: Option<u32>,
        has_orchard: bool,
        has_sapling: bool,
        has_transparent: bool,
        encoded_address: String,
    },
    OrchardInternal {
        account_id: zip32::AccountId,
        diversifier_index: DiversifierIndex,
        encoded_address: String,
    },
    SaplingExternal {
        account_id: zip32::AccountId,
        diversifier_index: DiversifierIndex,
        encoded_address: String,
    },
    Transparent {
        account_id: zip32::AccountId,
        scope: TransparentScope,
        address_index: NonHardenedChildIndex,
        encoded_address: String,
    },
}

impl AddressOwnership {
    #[must_use]
    pub fn to_json(&self) -> json::JsonValue {
        Self::json(Some(self))
    }
    #[must_use]
    pub fn json(ownership: Option<&Self>) -> json::JsonValue {
        let mut report = json::object! { "is_wallet_address" => ownership.is_some() };
        if let Some(ownership) = ownership {
            for (key, field) in ownership.derivation_json().entries_mut() {
                report[key] = field.take();
            }
        }
        report
    }
    fn derivation_json(&self) -> json::JsonValue {
        match self {
            Self::Unified {
                account_id,
                address_index,
                has_orchard,
                has_sapling,
                has_transparent,
                encoded_address,
            } => json::object! {
                "address_type" => "unified",
                "address_index" => *address_index,
                "account_id" => u32::from(*account_id),
                "has_orchard" => *has_orchard,
                "has_sapling" => *has_sapling,
                "has_transparent" => *has_transparent,
                "encoded_address" => encoded_address.as_str(),
            },
            Self::OrchardInternal {
                account_id,
                diversifier_index,
                encoded_address,
            } => json::object! {
                "address_type" => "orchard_internal",
                "account_id" => u32::from(*account_id),
                "diversifier_index" => u128::from(*diversifier_index).to_string(),
                "encoded_address" => encoded_address.as_str(),
            },
            Self::SaplingExternal {
                account_id,
                diversifier_index,
                encoded_address,
            } => json::object! {
                "address_type" => "sapling",
                "account_id" => u32::from(*account_id),
                "diversifier_index" => u128::from(*diversifier_index).to_string(),
                "encoded_address" => encoded_address.as_str(),
            },
            Self::Transparent {
                account_id,
                scope,
                address_index,
                encoded_address,
            } => json::object! {
                "address_type" => "transparent",
                "account_id" => u32::from(*account_id),
                "scope" => scope.to_string(),
                "address_index" => address_index.index(),
                "encoded_address" => encoded_address.as_str(),
            },
        }
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WalletKind {
    Mnemonic,
    SpendingKey,
    ViewingKey {
        transparent: bool,
        sapling: bool,
        orchard: bool,
    },
    NoKeys,
}

impl LightWallet {
    pub fn kind(&self) -> Result<WalletKind, KeyError> {
        if self.mnemonic_phrase().is_some() {
            return Ok(WalletKind::Mnemonic);
        }
        let kind = match self
            .unified_key_store
            .get(&zip32::AccountId::ZERO)
            .ok_or(KeyError::NoAccountKeys)?
        {
            UnifiedKeyStore::Spend(_) => WalletKind::SpendingKey,
            UnifiedKeyStore::View(ufvk) => WalletKind::ViewingKey {
                transparent: ufvk.p2pkh().is_some(),
                sapling: ufvk.sapling().is_some(),
                orchard: ufvk.orchard().is_some(),
            },
            UnifiedKeyStore::Empty => WalletKind::NoKeys,
        };
        Ok(kind)
    }

    /// Returns a new unified address for the given `receivers` and `account_id`, adding this new unified address to
    /// the wallet.
    pub fn generate_unified_address(
        &mut self,
        receivers: ReceiverSelection,
        account_id: zip32::AccountId,
    ) -> Result<(UnifiedAddressId, UnifiedAddress), KeyError> {
        let address_id = UnifiedAddressId {
            account_id,
            address_index: self
                .unified_addresses
                .keys()
                .filter(|&address_id| address_id.account_id == account_id)
                .map(|&address_id| address_id.address_index)
                .max()
                .map_or(0, |address_id| address_id + 1),
        };
        let unified_address = self
            .unified_key_store
            .get(&account_id)
            .ok_or(KeyError::NoAccountKeys)?
            .generate_unified_address(address_id.address_index, receivers)?;
        self.unified_addresses
            .insert(address_id, unified_address.clone());
        self.save_required = true;

        Ok((address_id, unified_address))
    }

    /// Generates a new transparent address of `external` scope for the given `account_id`.
    /// The new address is added to the wallet and returned.
    ///
    /// If `enforced_no_gap` is `true`, an error is returned if the latest transparent address has not received funds.
    pub fn generate_transparent_address(
        &mut self,
        account_id: zip32::AccountId,
        enforce_no_gap: bool,
    ) -> Result<(TransparentAddressId, TransparentAddress), KeyError> {
        if !self.unified_key_store.contains_key(&account_id) {
            return Err(KeyError::NoAccountKeys);
        }
        if enforce_no_gap {
            self.require_latest_external_receiver_paid(account_id)?;
        }

        let reserved = self
            .transparent_book
            .reserve_next(account_id, TransparentScope::External)?;
        // receivers that entered the window: searched by the next sync's address discovery
        let _searched_by_next_discovery = reserved.newly_watched;
        let external_address = *reserved
            .receiver
            .legacy()
            .ok_or(KeyError::PostQuantumReceiverUnsupported)?;
        self.save_required = true;

        Ok((reserved.id, external_address))
    }

    // wallet outputs, not the book's used count (payment in an unconfirmed transaction lifts the gap error)
    fn require_latest_external_receiver_paid(
        &self,
        account_id: zip32::AccountId,
    ) -> Result<(), KeyError> {
        let scope = TransparentScope::External;
        let reserved_count = self.transparent_book.reserved_count(account_id, scope)?;
        let Some(latest_index) = reserved_count.checked_sub(1) else {
            return Ok(());
        };
        let latest_id = TransparentAddressId::new(
            account_id,
            scope,
            NonHardenedChildIndex::from_index(latest_index)
                .ok_or(KeyError::InvalidNonHardenedChildIndex)?,
        );
        let latest_is_paid = self
            .wallet_outputs::<TransparentOutput>()
            .iter()
            .any(|output| output.key_id() == latest_id);

        latest_is_paid.then_some(()).ok_or(KeyError::GapError)
    }

    /// Account's one post-quantum address: unified address holding the receiver of ZIP 333 key index 0 alone.
    /// Same address on every call (ZIP 333 "Initial restrictions": no key index other than 0).
    pub fn post_quantum_address(
        &self,
        account_id: zip32::AccountId,
    ) -> Result<(TransparentAddressId, UnifiedAddress), KeyError> {
        if !self.unified_key_store.contains_key(&account_id) {
            return Err(KeyError::NoAccountKeys);
        }
        let (address_id, receiver) = self.transparent_book.post_quantum_receiver(account_id)?;
        let TransparentReceiver::PqP2sh(receiver) = receiver else {
            return Err(KeyError::TransparentAddressBook(
                BookError::UnsupportedScope,
            ));
        };
        // no Orchard receiver (ZIP 333 allows one only if the wallet showed it in no other address)
        let address = UnifiedAddress::from_pq_p2sh_receiver(None, receiver, None, None);

        Ok((address_id, address))
    }

    /// Derives, without reserving, the next `n` refund-scope (ephemeral)
    /// transparent addresses for the given `account_id`. Pure: the wallet
    /// is not modified, so an abandoned proposal leaves no trace and its
    /// indexes are reused. Reservation — insertion into the wallet's
    /// address book — happens only when a transaction bearing the address
    /// comes into existence (ADR 0010).
    ///
    /// Public so a caller can name the address a coming proposal will spend
    /// through to a counterparty that wants it before the transaction exists.
    /// A swap provider that reads the refund destination off the deposit's
    /// origin is the case this serves. Every call answers with the same
    /// indexes until an apply reserves them, so a quote the user walks away
    /// from leaves the gap limit where it was. A proposal applied in between
    /// claims those indexes, and the next call answers with the ones after.
    pub fn derive_refund_addresses(
        &self,
        n: usize,
        account_id: zip32::AccountId,
    ) -> Result<Vec<(TransparentAddressId, TransparentAddress)>, KeyError> {
        let unified_key = self
            .unified_key_store
            .get(&account_id)
            .ok_or(KeyError::NoAccountKeys)?;
        // derived from the key, not read from the book (`n` may reach past the lookahead window)
        let first_index =
            self.transparent_book
                .reserved_count(account_id, TransparentScope::SingleUse)? as usize;

        (first_index..(first_index + n))
            .map(|address_index| {
                let address_id = TransparentAddressId::new(
                    account_id,
                    TransparentScope::SingleUse,
                    NonHardenedChildIndex::from_index(address_index as u32)
                        .ok_or(KeyError::InvalidNonHardenedChildIndex)?,
                );
                let refund_address = unified_key
                    .generate_transparent_address(address_id.address_index(), address_id.scope())?;

                Ok((address_id, refund_address))
            })
            .collect()
    }

    /// Generates 'n' new transparent addresses of `refund` (ephemeral) scope for the given `account_id`.
    /// The new addresses are added to the wallet and returned.
    pub fn generate_refund_addresses(
        &mut self,
        n: usize,
        account_id: zip32::AccountId,
    ) -> Result<Vec<(TransparentAddressId, TransparentAddress)>, KeyError> {
        if !self.unified_key_store.contains_key(&account_id) {
            return Err(KeyError::NoAccountKeys);
        }
        let mut refund_addresses = Vec::with_capacity(n);
        for _ in 0..n {
            let reserved = self
                .transparent_book
                .reserve_next(account_id, TransparentScope::SingleUse)?;
            // receivers that entered the window: searched by the next sync's address discovery
            let _searched_by_next_discovery = reserved.newly_watched;
            let refund_address = *reserved
                .receiver
                .legacy()
                .ok_or(KeyError::PostQuantumReceiverUnsupported)?;
            refund_addresses.push((reserved.id, refund_address));
        }
        self.save_required = true;

        Ok(refund_addresses)
    }

    #[cfg(feature = "perspective")]
    pub(crate) fn holds_address(&self, address: &Address) -> bool {
        match address {
            Address::Unified(unified) => {
                let holds_orchard = unified.orchard().is_some_and(|orchard| {
                    self.is_orchard_address_in_unified_addresses(orchard)
                        .is_some()
                });
                let holds_sapling = unified.sapling().is_some_and(|sapling| {
                    self.is_sapling_address_in_unified_addresses(sapling)
                        .is_some()
                });
                holds_orchard || holds_sapling
            }
            Address::Sapling(sapling) => self
                .is_sapling_address_in_unified_addresses(sapling)
                .is_some(),
            Address::Transparent(transparent) => {
                self.is_transparent_wallet_address(transparent).is_some()
            }
            Address::Tex(hash) => self
                .is_transparent_wallet_address(&TransparentAddress::PublicKeyHash(*hash))
                .is_some(),
        }
    } // sapling detection = external scope only (https://github.com/zcash/sapling-crypto/issues/160)
    pub fn address_ownership(
        &self,
        address: &ZcashAddress,
    ) -> Result<Option<AddressOwnership>, KeyError> {
        let decoded = Address::try_from_zcash_address(&self.chain_type, address.clone())
            .map_err(KeyError::AddressConversion)?;
        Ok(match decoded {
            Address::Unified(unified) => self.unified_ownership(&unified, address)?,
            Address::Sapling(sapling) => self.is_sapling_address_derived_from_fvks(&sapling).map(
                |(account_id, diversifier_index)| AddressOwnership::SaplingExternal {
                    account_id,
                    diversifier_index,
                    encoded_address: address.to_string(),
                },
            ),
            Address::Transparent(transparent) => self
                .is_transparent_wallet_address(&transparent)
                .map(|address_id| AddressOwnership::Transparent {
                    account_id: address_id.account_id(),
                    scope: address_id.scope(),
                    address_index: address_id.address_index(),
                    encoded_address: address.to_string(),
                }),
            Address::Tex(hash) => self
                .is_transparent_wallet_address(&TransparentAddress::PublicKeyHash(hash))
                .map(|address_id| AddressOwnership::Transparent {
                    account_id: address_id.account_id(),
                    scope: address_id.scope(),
                    address_index: address_id.address_index(),
                    encoded_address: address.to_string(),
                }),
        })
    }

    fn unified_ownership(
        &self,
        unified: &UnifiedAddress,
        address: &ZcashAddress,
    ) -> Result<Option<AddressOwnership>, KeyError> {
        let orchard = unified
            .orchard()
            .and_then(|orchard| self.is_orchard_address_derived_from_fvks(orchard));
        let sapling = unified
            .sapling()
            .and_then(|sapling| self.is_sapling_address_derived_from_fvks(sapling));
        let (account_id, derived_index) = match (orchard, sapling) {
            (Some((account_id, zip32::Scope::Internal, diversifier_index)), _) => {
                return Ok(Some(AddressOwnership::OrchardInternal {
                    account_id,
                    diversifier_index,
                    encoded_address: address.to_string(),
                }));
            }
            (Some((account_id, zip32::Scope::External, diversifier_index)), _) => {
                (account_id, u32::try_from(diversifier_index).ok())
            }
            (None, Some((account_id, diversifier_index))) => (
                account_id,
                Some(self.sapling_unified_address_index(account_id, diversifier_index)?),
            ),
            // no shielded receiver: address of a post-quantum receiver alone (ZIP 273 allows no legacy one here)
            (None, None) => {
                let Some(receiver) = unified.transparent() else {
                    return Ok(None);
                };
                let Some(address_id) = self.transparent_wallet_receiver_id(receiver) else {
                    return Ok(None);
                };

                return Ok(Some(AddressOwnership::Transparent {
                    account_id: address_id.account_id(),
                    scope: address_id.scope(),
                    address_index: address_id.address_index(),
                    encoded_address: address.to_string(),
                }));
            }
        };
        Ok(Some(AddressOwnership::Unified {
            account_id,
            // index only when wallet stores this exact unified address under it
            address_index: derived_index.filter(|&address_index| {
                self.unified_addresses.get(&UnifiedAddressId {
                    account_id,
                    address_index,
                }) == Some(unified)
            }),
            has_orchard: orchard.is_some(),
            has_sapling: sapling.is_some(),
            has_transparent: unified
                .transparent()
                .and_then(|receiver| self.transparent_wallet_receiver_id(receiver))
                .is_some_and(|address_id| {
                    address_id.scope().purpose() == transparent::Purpose::External
                }),
            encoded_address: address.to_string(),
        }))
    }
    /// - Panics on sapling diversifier index overflow
    pub(crate) fn sapling_unified_address_index(
        &self,
        account_id: zip32::AccountId,
        diversifier_index: DiversifierIndex,
    ) -> Result<u32, KeyError> {
        const FIRST_ORDINAL: u32 = 1;
        let ordinal = self
            .unified_key_store
            .get(&account_id)
            .ok_or(KeyError::NoAccountKeys)?
            .determine_nth_valid_sapling_diversifier(diversifier_index)?;
        Ok(ordinal - FIRST_ORDINAL)
    }

    /// Returns the address identifier if the given `address` was handed out by the wallet or found in use
    /// (lookahead window left out).
    #[must_use]
    pub fn is_transparent_wallet_address(
        &self,
        address: &TransparentAddress,
    ) -> Option<TransparentAddressId> {
        self.transparent_wallet_receiver_id(&TransparentReceiver::Legacy(*address))
    }

    /// As [`Self::is_transparent_wallet_address`], for a legacy or post-quantum receiver.
    #[must_use]
    pub fn transparent_wallet_receiver_id(
        &self,
        receiver: &TransparentReceiver,
    ) -> Option<TransparentAddressId> {
        let address_id = self.transparent_book.id_of(receiver)?;
        // post-quantum receiver = key index 0, the account's address from the start (never reserved first)
        if address_id.scope() == TransparentScope::PQExternal {
            return Some(address_id);
        }
        let reserved_count = self
            .transparent_book
            .reserved_count(address_id.account_id(), address_id.scope())
            .ok()?;

        (address_id.address_index().index() < reserved_count).then_some(address_id)
    }

    /// Returns the account id and diversifier index if the given `address` is derived from the wallet's sapling FVKs. External scope only.
    ///
    /// This method is computationally expensive.
    #[must_use]
    pub fn is_sapling_address_derived_from_fvks(
        &self,
        address: &sapling_crypto::PaymentAddress,
    ) -> Option<(zip32::AccountId, DiversifierIndex)> {
        for (account_id, unified_key) in &self.unified_key_store {
            if let Some((diversifier_index, _)) =
                sapling_crypto::zip32::DiversifiableFullViewingKey::try_from(unified_key)
                    .ok()
                    .and_then(|fvk| fvk.decrypt_diversifier(address))
            {
                return Some((*account_id, diversifier_index));
            }
        }

        None
    }

    /// Returns the account id, scope and diversifier index if the given `address` is derived from the wallet's orchard FVKs.
    ///
    /// This method is computationally expensive.
    #[must_use]
    pub fn is_orchard_address_derived_from_fvks(
        &self,
        address: &orchard::Address,
    ) -> Option<(zip32::AccountId, zip32::Scope, DiversifierIndex)> {
        for (account_id, unified_key) in &self.unified_key_store {
            let Ok(fvk) = orchard::keys::FullViewingKey::try_from(unified_key) else {
                continue;
            };
            for scope in [zip32::Scope::External, zip32::Scope::Internal] {
                if let Some(diversifier_index) = fvk.to_ivk(scope).diversifier_index(address) {
                    return Some((*account_id, scope, diversifier_index));
                }
            }
        }

        None
    }

    /// Returns the unified address and id if `address` matches an sapling receiver in the wallet's unified address list.
    #[must_use]
    pub fn is_sapling_address_in_unified_addresses(
        &self,
        address: &sapling_crypto::PaymentAddress,
    ) -> Option<(UnifiedAddressId, UnifiedAddress)> {
        self.unified_addresses
            .iter()
            .find(|(_, unified_address)| unified_address.sapling() == Some(address))
            .map(|(id, address)| (*id, address.clone()))
    }

    /// Returns the unified address and id if `address` matches an orchard receiver in the wallet's unified address list.
    #[must_use]
    pub fn is_orchard_address_in_unified_addresses(
        &self,
        address: &orchard::Address,
    ) -> Option<(UnifiedAddressId, UnifiedAddress)> {
        self.unified_addresses
            .iter()
            .find(|(_, unified_address)| unified_address.orchard() == Some(address))
            .map(|(id, address)| (*id, address.clone()))
    }

    pub(crate) fn highest_refund_address_index(&self) -> Option<NonHardenedChildIndex> {
        self.transparent_addresses()
            .keys()
            .filter(|id| id.scope() == TransparentScope::SingleUse)
            .max_by_key(|id| id.address_index())
            .map(|id| id.address_index())
    }

    pub(crate) fn truncate_failed_refund_addresses(&mut self) {
        let accounts: BTreeSet<zip32::AccountId> = self
            .transparent_addresses()
            .keys()
            .filter(|id| id.scope() == TransparentScope::SingleUse)
            .map(|id| id.account_id())
            .collect();
        for account_id in accounts {
            self.truncate_failed_refund_addresses_for_account(account_id);
        }
    }

    fn truncate_failed_refund_addresses_for_account(&mut self, account_id: zip32::AccountId) {
        loop {
            let Some((id, address)) = self
                .transparent_addresses()
                .iter()
                .filter(|(id, _)| {
                    id.scope() == TransparentScope::SingleUse && id.account_id() == account_id
                })
                .max_by_key(|(id, _)| id.address_index())
                .map(|(id, address)| (*id, *address))
            else {
                return;
            };
            let mut paid = false;
            let mut live = false;
            for transaction in self.wallet_transactions.values() {
                if transaction
                    .transparent_outputs()
                    .iter()
                    .any(|transparent_output| transparent_output.address() == Some(address))
                {
                    paid = true;
                    live |= !transaction.status().is_failed();
                }
            }
            if !paid || live {
                return;
            }
            self.transparent_book
                .release_from(id)
                .expect("an id listed by the book belongs to one of its hd_keychains");
            let still_reserved = self.is_transparent_wallet_address(&address).is_some();
            // confirmed use pins the receiver: nothing further to release
            if still_reserved {
                return;
            }
        }
    }

    /// Returns any refund address above the given index to the lookahead window, in every account.
    /// Refund addresses found in use on chain stay.
    ///
    /// If `index_opt` is `None`, every refund address not found in use is returned.
    pub(crate) fn truncate_refund_addresses(&mut self, index_opt: Option<NonHardenedChildIndex>) {
        let first_released_index = match index_opt {
            Some(index) => index.next(),
            None => Some(NonHardenedChildIndex::ZERO),
        };
        // `index_opt` = highest non-hardened index: nothing above it to release
        let Some(first_released_index) = first_released_index else {
            return;
        };
        let accounts: Vec<zip32::AccountId> = self.unified_key_store.keys().copied().collect();
        for account_id in accounts {
            let first_released = TransparentAddressId::new(
                account_id,
                TransparentScope::SingleUse,
                first_released_index,
            );
            match self.transparent_book.release_from(first_released) {
                Ok(()) => {}
                // account without a viewing key: no hd_keychain in the book
                Err(BookError::UnknownAccount) => {}
                Err(error) => {
                    unreachable!("`release_from` fails for an unknown account only: {error}")
                }
            }
        }
    }
}

#[cfg(any(test, feature = "testutils"))]
mod test {
    use zcash_keys::encoding::AddressCodec;
    use zcash_protocol::PoolType;

    use crate::wallet::LightWallet;

    use super::unified::UnifiedAddressId;

    impl LightWallet {
        /// Returns an encoded address for a given `pool`.
        ///
        /// Zingolib test framework generates a second UA with a sapling only receiver for use when `pool` is set to sapling.
        // TODO: add asserts to verify UA receivers
        #[must_use]
        pub fn get_address(&self, pool: PoolType) -> String {
            match pool {
                // The ironwood receiver of a unified address is its orchard
                // receiver.
                PoolType::IRONWOOD | PoolType::ORCHARD => self
                    .unified_addresses()
                    .get(&UnifiedAddressId {
                        address_index: 0,
                        account_id: zip32::AccountId::ZERO,
                    })
                    .unwrap()
                    .encode(&self.chain_type),
                PoolType::SAPLING => self
                    .unified_addresses()
                    .get(&UnifiedAddressId {
                        address_index: 1,
                        account_id: zip32::AccountId::ZERO,
                    })
                    .unwrap()
                    .encode(&self.chain_type),
                PoolType::Transparent => self
                    .transparent_addresses()
                    .values()
                    .next()
                    .unwrap()
                    .encode(&self.chain_type),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::testutils::test_vectors::seeds;
    use bip0039::Mnemonic;
    use pepper_sync::keys::transparent::{TransparentAddressId, TransparentScope};
    use zcash_keys::encoding::AddressCodec;
    use zcash_keys::keys::transparent::NonHardenedChildIndex;

    use crate::config::ChainType;
    use crate::wallet::LightWallet;
    use crate::wallet::keys::AddressOwnership;
    use crate::wallet::keys::unified::{ReceiverSelection, UnifiedAddressId};
    use zcash_keys::address::UnifiedAddress;
    use zip32::DiversifierIndex;

    fn regtest_wallet(mnemonic_phrase: &str) -> LightWallet {
        crate::testutils::synthetic_wallet::SyntheticWalletBuilder::new(mnemonic_phrase).build()
    }

    #[test]
    fn address_ownership_json_renders_each_case_and_the_unowned_answer() {
        let cases = [
            (None, r#"{"is_wallet_address":false}"#),
            (
                Some(AddressOwnership::Unified {
                    account_id: zip32::AccountId::ZERO,
                    address_index: Some(3),
                    has_orchard: true,
                    has_sapling: false,
                    has_transparent: true,
                    encoded_address: "u1stored".to_string(),
                }),
                r#"{"is_wallet_address":true,"address_type":"unified","address_index":3,"account_id":0,"has_orchard":true,"has_sapling":false,"has_transparent":true,"encoded_address":"u1stored"}"#,
            ),
            (
                Some(AddressOwnership::Unified {
                    account_id: zip32::AccountId::ZERO,
                    address_index: None,
                    has_orchard: false,
                    has_sapling: true,
                    has_transparent: false,
                    encoded_address: "u1unstored".to_string(),
                }),
                r#"{"is_wallet_address":true,"address_type":"unified","address_index":null,"account_id":0,"has_orchard":false,"has_sapling":true,"has_transparent":false,"encoded_address":"u1unstored"}"#,
            ),
            (
                Some(AddressOwnership::OrchardInternal {
                    account_id: zip32::AccountId::ZERO,
                    diversifier_index: DiversifierIndex::from(7u32),
                    encoded_address: "u1change".to_string(),
                }),
                r#"{"is_wallet_address":true,"address_type":"orchard_internal","account_id":0,"diversifier_index":"7","encoded_address":"u1change"}"#,
            ),
            (
                Some(AddressOwnership::SaplingExternal {
                    account_id: zip32::AccountId::ZERO,
                    diversifier_index: DiversifierIndex::from(11u32),
                    encoded_address: "zs1sapling".to_string(),
                }),
                r#"{"is_wallet_address":true,"address_type":"sapling","account_id":0,"diversifier_index":"11","encoded_address":"zs1sapling"}"#,
            ),
            (
                Some(AddressOwnership::Transparent {
                    account_id: zip32::AccountId::ZERO,
                    scope: TransparentScope::SingleUse,
                    address_index: NonHardenedChildIndex::from_index(5)
                        .expect("5 lies below the hardened range"),
                    encoded_address: "t1refund".to_string(),
                }),
                r#"{"is_wallet_address":true,"address_type":"transparent","account_id":0,"scope":"refund","address_index":5,"encoded_address":"t1refund"}"#,
            ),
        ];
        for (ownership, expected) in cases {
            assert_eq!(
                AddressOwnership::json(ownership.as_ref()).dump(),
                expected,
                "{ownership:?}"
            );
        }
        let sapling = AddressOwnership::SaplingExternal {
            account_id: zip32::AccountId::ZERO,
            diversifier_index: DiversifierIndex::from(11u32),
            encoded_address: "zs1sapling".to_string(),
        };
        assert_eq!(
            sapling.to_json(),
            AddressOwnership::json(Some(&sapling)),
            "to_json = the owned rendering"
        );
    }
    /// Migrated from libtonode `fast::ensure_taddrs_from_old_seeds_work`.
    #[test]
    fn taddrs_from_old_seeds_stay_stable() {
        let wallet = regtest_wallet(seeds::HOSPITAL_MUSEUM_SEED);
        // The first taddr generated on commit 9e71a14eb424631372fd08503b1bd83ea763c7fb
        assert_eq!(
            wallet
                .transparent_addresses()
                .values()
                .next()
                .unwrap()
                .encode(&wallet.chain_type()),
            "tmFLszfkjgim4zoUMAXpuohnFBAKy99rr2i"
        );
    }

    /// Migrated from libtonode `fast::address_generation_deterministic_and_coherent`.
    #[test]
    fn address_generation_deterministic_and_coherent() {
        let seed_phrase = Mnemonic::<bip0039::English>::from_entropy([1; 32])
            .unwrap()
            .to_string();
        let mut wallet = regtest_wallet(&seed_phrase);
        let network = ChainType::DEFAULT_REGTEST;

        // The scenario ClientBuilder::build_client generates an extra
        // sapling-only address right after construction; reproduce it so the
        // vector-pinned indices (2, 3) and their diversified derivations
        // match the original integration test exactly.
        wallet
            .generate_unified_address(ReceiverSelection::sapling_only(), zip32::AccountId::ZERO)
            .unwrap();

        let (new_address_id, new_address) = wallet
            .generate_unified_address(ReceiverSelection::all_shielded(), zip32::AccountId::ZERO)
            .unwrap();
        assert_eq!(
            new_address_id,
            UnifiedAddressId {
                account_id: zip32::AccountId::ZERO,
                address_index: 2
            }
        );
        assert!(new_address.has_orchard());
        assert!(new_address.has_sapling());
        assert!(!new_address.has_transparent());
        assert_eq!(
            new_address.encode(&network),
            "\
uregtest1ds3zxwluuzmcwvdxh4wf8xsger96c5yyzqhwzwu7vt85crj4jyf7nsn258rn89g68lvelsjhkqywz8w70wxdg2cmnul4zadukwu2ywezgjwt36\
f06qvre5qdlkqp5fksyy9j5dm0fdwxwptkk04gzt84r5qv0wfdlx250n0gdcdd6e00"
        );

        let (sapling_address_id, sapling_address) = wallet
            .generate_unified_address(ReceiverSelection::sapling_only(), zip32::AccountId::ZERO)
            .unwrap();
        assert_eq!(
            sapling_address_id,
            UnifiedAddressId {
                account_id: zip32::AccountId::ZERO,
                address_index: 3
            }
        );
        assert!(!sapling_address.has_orchard());
        assert!(sapling_address.has_sapling());
        assert!(!sapling_address.has_transparent());
        assert_eq!(
            sapling_address.encode(&network),
            "\
uregtest1n22mmna853578fakgx6z6adn24ey5r7wfye8ulhscqc9hvm0rf5czxjuz9te0zzc8j93y35gzw53tdmgz6dtfvlnfmjwl2a84cx5m3fq"
        );

        let (taddress_id, new_taddress) = wallet
            .generate_transparent_address(zip32::AccountId::ZERO, false)
            .unwrap();
        assert_eq!(
            taddress_id,
            TransparentAddressId::new(
                zip32::AccountId::ZERO,
                TransparentScope::External,
                NonHardenedChildIndex::from_index(1).unwrap()
            )
        );
        assert_eq!(
            new_taddress.encode(&network),
            "\
tmQuMoTTjU3GFfTjrhPiBYihbTVfYmPk5Gr"
        );
    }

    /// The property ADR 0010 bought by moving reservation to apply time, and
    /// the one an external caller now depends on: the address it names to a
    /// counterparty is the address the next proposal spends through, however
    /// many times it asks in between.
    #[test]
    fn deriving_a_refund_address_answers_with_the_same_index_until_apply() {
        let wallet = regtest_wallet(seeds::HOSPITAL_MUSEUM_SEED);

        let first = wallet
            .derive_refund_addresses(1, zip32::AccountId::ZERO)
            .unwrap();
        let again = wallet
            .derive_refund_addresses(1, zip32::AccountId::ZERO)
            .unwrap();

        assert_eq!(first, again);
        assert_eq!(
            first[0].0,
            TransparentAddressId::new(
                zip32::AccountId::ZERO,
                TransparentScope::SingleUse,
                NonHardenedChildIndex::ZERO
            )
        );
    }

    /// Reserving is what moves the index on, so a caller that reserves before
    /// naming an address to a counterparty names one the proposal will not
    /// use. That was the bug this method was made public to retire.
    #[test]
    fn reserving_a_refund_address_moves_the_next_derivation_on() {
        let mut wallet = regtest_wallet(seeds::HOSPITAL_MUSEUM_SEED);

        let reserved = wallet
            .generate_refund_addresses(1, zip32::AccountId::ZERO)
            .unwrap();
        let next = wallet
            .derive_refund_addresses(1, zip32::AccountId::ZERO)
            .unwrap();

        assert_eq!(
            reserved[0].0.address_index(),
            NonHardenedChildIndex::ZERO,
            "the first reservation takes index zero"
        );
        assert_eq!(
            next[0].0.address_index(),
            NonHardenedChildIndex::from_index(1).unwrap(),
            "a reserved index is spent, so the next derivation moves past it"
        );
    }

    #[test]
    fn the_post_quantum_address_is_recognised_and_is_the_same_on_every_call() {
        let wallet = regtest_wallet(seeds::HOSPITAL_MUSEUM_SEED);

        let (address_id, address) = wallet.post_quantum_address(zip32::AccountId::ZERO).unwrap();
        assert_eq!(
            address_id,
            TransparentAddressId::new(
                zip32::AccountId::ZERO,
                TransparentScope::PQExternal,
                NonHardenedChildIndex::ZERO,
            )
        );

        // address a payer is given: text → parsed address → ownership
        let encoded_address = address.encode(&wallet.chain_type);
        assert!(
            encoded_address.starts_with("turegtest1"),
            "{encoded_address}"
        );
        let parsed_address = encoded_address.parse().unwrap();
        assert_eq!(
            wallet.address_ownership(&parsed_address).unwrap(),
            Some(AddressOwnership::Transparent {
                account_id: zip32::AccountId::ZERO,
                scope: TransparentScope::PQExternal,
                address_index: NonHardenedChildIndex::ZERO,
                encoded_address,
            })
        );

        let (second_id, second_address) = wallet
            .post_quantum_address(zip32::AccountId::ZERO)
            .expect("a seeded regtest wallet holds its post-quantum receiver");
        assert_eq!(second_id, address_id);
        assert_eq!(second_address, address);
    }

    fn shielded_address(wallet: &mut LightWallet, receivers: ReceiverSelection) -> UnifiedAddress {
        let (_address_id, address) = wallet
            .generate_unified_address(receivers, zip32::AccountId::ZERO)
            .expect("a seeded wallet derives shielded receivers for account zero");
        address
    }

    fn reported_owners(
        mine: &LightWallet,
        shielded: &mut LightWallet,
    ) -> [(&'static str, Option<AddressOwnership>); 3] {
        let orchard = shielded_address(shielded, ReceiverSelection::orchard_only());
        let sapling = shielded_address(shielded, ReceiverSelection::sapling_only());
        let my_legacy_address = mine.transparent_addresses().into_values().next();
        let (_address_id, my_post_quantum_address) = mine
            .post_quantum_address(zip32::AccountId::ZERO)
            .expect("a seeded regtest wallet holds its post-quantum receiver");
        let my_post_quantum_receiver = *my_post_quantum_address
            .pq_p2sh()
            .expect("a post-quantum address holds a post-quantum receiver");

        [
            (
                "orchard + my legacy receiver",
                UnifiedAddress::from_receivers(
                    orchard.orchard().copied(),
                    None,
                    my_legacy_address,
                    None,
                    None,
                )
                .expect("an address with an orchard receiver is valid"),
            ),
            (
                "sapling + my legacy receiver",
                UnifiedAddress::from_receivers(
                    None,
                    sapling.sapling().copied(),
                    my_legacy_address,
                    None,
                    None,
                )
                .expect("an address with a sapling receiver is valid"),
            ),
            (
                "orchard + my post-quantum receiver",
                UnifiedAddress::from_pq_p2sh_receiver(
                    orchard.orchard().copied(),
                    my_post_quantum_receiver,
                    None,
                    None,
                ),
            ),
        ]
        .map(|(receivers, address)| {
            let address = address
                .encode(&mine.chain_type)
                .parse()
                .expect("an encoded unified address parses");
            let ownership = mine
                .address_ownership(&address)
                .expect("the wallet decodes an address of its own chain");
            (receivers, ownership)
        })
    }

    #[test]
    fn an_address_with_a_strangers_shielded_receiver_is_not_mine() {
        let mine = regtest_wallet(seeds::HOSPITAL_MUSEUM_SEED);
        let mut stranger = regtest_wallet(seeds::ABANDON_ART_SEED);

        let reported_as_mine: Vec<_> = reported_owners(&mine, &mut stranger)
            .into_iter()
            .filter(|(_receivers, ownership)| ownership.is_some())
            .collect();

        assert_eq!(reported_as_mine, []);
    }

    #[test]
    fn an_address_with_my_shielded_receiver_is_mine() {
        let mine = regtest_wallet(seeds::HOSPITAL_MUSEUM_SEED);
        let mut mine_again = regtest_wallet(seeds::HOSPITAL_MUSEUM_SEED);

        for (receivers, ownership) in reported_owners(&mine, &mut mine_again) {
            assert!(
                matches!(
                    ownership,
                    Some(AddressOwnership::Unified {
                        has_transparent: true,
                        ..
                    })
                ),
                "{receivers}: {ownership:?}"
            );
        }
    }
}
