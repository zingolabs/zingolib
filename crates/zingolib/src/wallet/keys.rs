//! [`crate::wallet::LightWallet`] methods associated with keys and address derivation.

use std::collections::BTreeSet;

use pepper_sync::{
    keys::{
        decode_address,
        transparent::{self, TransparentAddressId, TransparentScope},
    },
    wallet::{KeyIdInterface, OutputInterface, TransparentCoin},
};
use unified::{ReceiverSelection, UnifiedAddressId, UnifiedKeyStore};
use zcash_keys::address::{Address, UnifiedAddress};
use zcash_transparent::address::TransparentAddress;
use zcash_transparent::keys::NonHardenedChildIndex;
use zip32::DiversifierIndex;

use super::{
    LightWallet,
    error::{KeyError, RefundAddressFundingError, ReserveRefundAddressError},
};
use crate::data::receivers::Receiver;

/// The value a send pays a reserved refund address to put it on chain. It
/// clears the 54 zatoshi dust threshold of a P2PKH output, under which a node
/// refuses to relay the transaction. A TEX or OP_RETURN deshield pays its
/// refund address at least the fee of the transaction that spends it, so a
/// coin of this value is always a funding.
pub const REFUND_ADDRESS_FUNDING: zcash_protocol::value::Zatoshis =
    zcash_protocol::value::Zatoshis::const_from_u64(100);

pub mod unified;

/// The transparent address a wallet stores encoded, decoded for `network`.
///
/// The wallet keeps its transparent addresses as strings. Panics when the
/// string is not a transparent address of `network`, which the wallet load
/// has already checked.
pub fn transparent_address_from_encoded(
    network: zcash_protocol::consensus::NetworkType,
    encoded: &str,
) -> Result<TransparentAddress, zcash_address::ParseError> {
    let address = zcash_address::ZcashAddress::try_from_encoded(encoded)?
        .convert_if_network::<Address>(network)
        .expect("incorrect network should be checked on wallet load");
    match address {
        Address::Transparent(address) => Ok(address),
        _ => panic!("a stored transparent address decodes to a transparent address"),
    }
}

pub enum WalletAddressRef {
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
        let latest_address = self
            .transparent_addresses
            .iter()
            .filter(|(address_id, _)| {
                address_id.scope() == TransparentScope::External
                    && address_id.account_id() == account_id
            })
            .max_by_key(|(address_id, _)| address_id.address_index());
        if enforce_no_gap
            && let Some((_, address)) = latest_address
            && !self
                .wallet_outputs::<TransparentCoin>()
                .iter()
                .any(|&output| output.address() == address.as_str())
        {
            return Err(KeyError::GapError);
        }

        let address_index =
            latest_address.map_or(Ok(NonHardenedChildIndex::ZERO), |(address_index, _)| {
                address_index
                    .address_index()
                    .next()
                    .ok_or(KeyError::InvalidNonHardenedChildIndex)
            })?;
        let address_id =
            TransparentAddressId::new(account_id, TransparentScope::External, address_index);
        let external_address = self
            .unified_key_store
            .get(&account_id)
            .ok_or(KeyError::NoAccountKeys)?
            .generate_transparent_address(address_id.address_index(), address_id.scope())?;
        self.transparent_addresses.insert(
            address_id,
            transparent::encode_address(&self.chain_type, external_address),
        );
        self.save_required = true;

        Ok((address_id, external_address))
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
        let first_index = self
            .transparent_addresses
            .keys()
            .filter(|&address_id| {
                address_id.scope() == TransparentScope::Refund
                    && address_id.account_id() == account_id
            })
            .map(|&address_id| address_id.address_index())
            .max()
            .map_or(Ok(NonHardenedChildIndex::ZERO), |address_index| {
                address_index
                    .next()
                    .ok_or(KeyError::InvalidNonHardenedChildIndex)
            })?
            .index() as usize;

        (first_index..(first_index + n))
            .map(|address_index| {
                let address_id = TransparentAddressId::new(
                    account_id,
                    TransparentScope::Refund,
                    NonHardenedChildIndex::from_index(address_index as u32)
                        .ok_or(KeyError::InvalidNonHardenedChildIndex)?,
                );
                let refund_address = self
                    .unified_key_store
                    .get(&account_id)
                    .ok_or(KeyError::NoAccountKeys)?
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
        let refund_addresses = self.derive_refund_addresses(n, account_id)?;
        for (address_id, refund_address) in &refund_addresses {
            self.transparent_addresses.insert(
                *address_id,
                transparent::encode_address(&self.chain_type, *refund_address),
            );
        }
        self.save_required = true;

        Ok(refund_addresses)
    }

    /// Reserves the next refund address of `account_id` for a counterparty to
    /// hold, as a swap order names one to its provider.
    ///
    /// Such an address stays unfunded until its order's deposit funds it or
    /// the provider pays it. A wallet restored from its seed stops looking
    /// for refund addresses after a run of unfunded ones as long as the gap
    /// limit of transparent address discovery, so the reservation is refused
    /// with [`ReserveRefundAddressError::UnfundedRun`] when the newest
    /// reserved addresses already make such a run. A send of
    /// [`Self::refund_address_funding`] for the address the error names ends
    /// the run. A gap limit of zero lifts the refusal.
    pub fn reserve_refund_address(
        &mut self,
        account_id: zip32::AccountId,
    ) -> Result<(TransparentAddressId, TransparentAddress), ReserveRefundAddressError> {
        let gap_limit = self
            .wallet_settings
            .sync_config
            .transparent_address_discovery
            .gap_limit;
        if let Some(unfunded_address) = self.unfunded_refund_run(account_id, gap_limit) {
            return Err(ReserveRefundAddressError::UnfundedRun {
                gap_limit,
                unfunded_address,
            });
        }

        Ok(self
            .generate_refund_addresses(1, account_id)?
            .into_iter()
            .next()
            .expect("a request for one address yields one address"))
    }

    /// The newest reserved refund address of `account_id`, when it and the
    /// reserved refund addresses before it make a run of `length` unfunded
    /// addresses. An address is funded once a transaction that has not
    /// failed pays it a coin.
    fn unfunded_refund_run(&self, account_id: zip32::AccountId, length: u8) -> Option<String> {
        let funded: BTreeSet<&str> = self
            .wallet_transactions
            .values()
            .filter(|transaction| !transaction.status().is_failed())
            .flat_map(|transaction| transaction.transparent_coins())
            .map(|coin| coin.address())
            .collect();
        let newest: Vec<&String> = self
            .transparent_addresses
            .iter()
            .rev()
            .filter(|(address_id, _)| {
                address_id.scope() == TransparentScope::Refund
                    && address_id.account_id() == account_id
            })
            .map(|(_, address)| address)
            .take(usize::from(length))
            .collect();

        (length > 0
            && newest.len() == usize::from(length)
            && newest
                .iter()
                .all(|address| !funded.contains(address.as_str())))
        .then(|| newest[0].clone())
    }

    /// The payment that funds `refund_address`, a reserved refund-scope
    /// address of `account_id`, with [`REFUND_ADDRESS_FUNDING`].
    ///
    /// A swap provider is told a refund address when an order is placed, and
    /// the order's deposit pays some other address. Adding this payment to
    /// the deposit's receivers puts the refund address on chain, where
    /// transparent address discovery finds it in a wallet restored from its
    /// seed. A request made of this payment alone funds the address in a
    /// transaction of its own.
    pub fn refund_address_funding(
        &self,
        refund_address: &str,
        account_id: zip32::AccountId,
    ) -> Result<Receiver, RefundAddressFundingError> {
        let reserved = self
            .transparent_addresses
            .iter()
            .any(|(address_id, encoded_address)| {
                address_id.scope() == TransparentScope::Refund
                    && address_id.account_id() == account_id
                    && encoded_address == refund_address
            });
        if !reserved {
            return Err(RefundAddressFundingError::Unreserved(
                refund_address.to_string(),
            ));
        }

        Ok(Receiver::new(
            zcash_address::ZcashAddress::try_from_encoded(refund_address)?,
            REFUND_ADDRESS_FUNDING,
            None,
        ))
    }

    /// Returns a [`crate::wallet::keys::WalletAddressRef`] if the `encoded_address` is in the wallet's address lists.
    ///
    /// Does not detect internal sapling and orchard addresses.
    pub fn is_wallet_address(
        &self,
        encoded_address: &str,
    ) -> Result<Option<WalletAddressRef>, KeyError> {
        Ok(match decode_address(&self.chain_type, encoded_address)? {
            zcash_keys::address::Address::Unified(address) => {
                let orchard = address
                    .orchard()
                    .and_then(|address| self.is_orchard_address_in_unified_addresses(address));
                let sapling = address
                    .sapling()
                    .and_then(|address| self.is_sapling_address_in_unified_addresses(address));
                let transparent = address
                    .transparent()
                    .and_then(|address| self.is_transparent_wallet_address(address))
                    .filter(|address_id| address_id.scope() == TransparentScope::External);

                if let Some((unified_address_id, _unified_address)) = orchard {
                    // a unified address index will not be assigned if the orchard and sapling receivers have different
                    // unified address ids
                    let address_index = sapling.as_ref().map_or(
                        Some(unified_address_id.address_index),
                        |(id, _address)| {
                            if *id == unified_address_id {
                                Some(unified_address_id.address_index)
                            } else {
                                None
                            }
                        },
                    );
                    Some(WalletAddressRef::Unified {
                        account_id: unified_address_id.account_id,
                        address_index,
                        has_orchard: true,
                        has_sapling: sapling.is_some(),
                        has_transparent: transparent.is_some(),
                        encoded_address: encoded_address.to_string(),
                    })
                } else if let Some((unified_address_id, _unified_address)) = sapling {
                    Some(WalletAddressRef::Unified {
                        account_id: unified_address_id.account_id,
                        address_index: Some(unified_address_id.address_index),
                        has_orchard: false,
                        has_sapling: true,
                        has_transparent: transparent.is_some(),
                        encoded_address: encoded_address.to_string(),
                    })
                } else {
                    None
                }
            }
            zcash_keys::address::Address::Sapling(address) => {
                self.is_sapling_address_in_unified_addresses(&address).map(
                    |(unified_address_id, unified_address)| WalletAddressRef::Unified {
                        account_id: unified_address_id.account_id,
                        address_index: Some(unified_address_id.address_index),
                        has_orchard: unified_address.has_orchard(),
                        has_sapling: true,
                        has_transparent: unified_address.has_transparent(),
                        encoded_address: encoded_address.to_string(),
                    },
                )
            }
            zcash_keys::address::Address::Transparent(address) => self
                .is_transparent_wallet_address(&address)
                .map(|address_id| WalletAddressRef::Transparent {
                    account_id: address_id.account_id(),
                    scope: address_id.scope(),
                    address_index: address_id.address_index(),
                    encoded_address: encoded_address.to_string(),
                }),
            zcash_keys::address::Address::Tex(hash) => self
                .is_transparent_wallet_address(&TransparentAddress::PublicKeyHash(hash))
                .map(|address_id| WalletAddressRef::Transparent {
                    account_id: address_id.account_id(),
                    scope: address_id.scope(),
                    address_index: address_id.address_index(),
                    encoded_address: encoded_address.to_string(),
                }),
        })
    }

    /// Returns a [`crate::wallet::keys::WalletAddressRef`] if the `encoded_address` was derived by the wallet's keys.
    ///
    /// This method is computationally expensive.
    ///
    /// Fails to detect internal sapling addresses.
    /// <https://github.com/zcash/sapling-crypto/issues/160>
    pub fn is_address_derived_by_keys(
        &self,
        encoded_address: &str,
    ) -> Result<Option<WalletAddressRef>, KeyError> {
        Ok(match decode_address(&self.chain_type, encoded_address)? {
            zcash_keys::address::Address::Unified(address) => {
                let orchard = address
                    .orchard()
                    .and_then(|address| self.is_orchard_address_derived_from_fvks(address));
                let sapling = address
                    .sapling()
                    .and_then(|address| self.is_sapling_address_derived_from_fvks(address));
                let transparent = address
                    .transparent()
                    .and_then(|address| self.is_transparent_wallet_address(address))
                    .filter(|address_id| address_id.scope() == TransparentScope::External);

                if let Some((account_id, scope, orchard_diversifier_index)) = orchard {
                    if scope == zip32::Scope::External {
                        // a unified address index will not be assigned if it does not match the address in the wallet
                        let address_index = u32::try_from(orchard_diversifier_index).ok().and_then(
                            |address_index| {
                                self.unified_addresses()
                                    .get(&UnifiedAddressId {
                                        account_id,
                                        address_index,
                                    })
                                    .and_then(|unified_address| {
                                        if *unified_address == *address {
                                            Some(address_index)
                                        } else {
                                            None
                                        }
                                    })
                            },
                        );
                        Some(WalletAddressRef::Unified {
                            account_id,
                            address_index,
                            has_orchard: true,
                            has_sapling: sapling.is_some(),
                            has_transparent: transparent.is_some(),
                            encoded_address: encoded_address.to_string(),
                        })
                    } else if scope == zip32::Scope::Internal {
                        Some(WalletAddressRef::OrchardInternal {
                            account_id,
                            diversifier_index: orchard_diversifier_index,
                            encoded_address: encoded_address.to_string(),
                        })
                    } else {
                        unreachable!("Only external and internal scopes exist!");
                    }
                } else if let Some((account_id, diversifier_index)) = sapling {
                    // a unified address index will not be assigned if it does not match the address in the wallet
                    let address_index = Some(
                        self.unified_key_store
                            .get(&account_id)
                            .expect("key must exist in this scope")
                            .determine_nth_valid_sapling_diversifier(diversifier_index)
                            .expect("key must exist in this scope")
                            - 1,
                    )
                    .and_then(|address_index| {
                        self.unified_addresses()
                            .get(&UnifiedAddressId {
                                account_id,
                                address_index,
                            })
                            .and_then(|unified_address| {
                                if *unified_address == *address {
                                    Some(address_index)
                                } else {
                                    None
                                }
                            })
                    });

                    Some(WalletAddressRef::Unified {
                        account_id,
                        address_index,
                        has_orchard: false,
                        has_sapling: true,
                        has_transparent: transparent.is_some(),
                        encoded_address: encoded_address.to_string(),
                    })
                } else {
                    None
                }
            }
            zcash_keys::address::Address::Sapling(address) => {
                self.is_sapling_address_derived_from_fvks(&address).map(
                    |(account_id, diversifier_index)| WalletAddressRef::SaplingExternal {
                        account_id,
                        diversifier_index,
                        encoded_address: encoded_address.to_string(),
                    },
                )
            }
            zcash_keys::address::Address::Transparent(address) => self
                .is_transparent_wallet_address(&address)
                .map(|address_id| WalletAddressRef::Transparent {
                    account_id: address_id.account_id(),
                    scope: address_id.scope(),
                    address_index: address_id.address_index(),
                    encoded_address: encoded_address.to_string(),
                }),
            zcash_keys::address::Address::Tex(_) => None,
        })
    }

    /// Returns the address identifier if the given `address` is one of the wallet's derived addresses.
    #[must_use]
    pub fn is_transparent_wallet_address(
        &self,
        address: &TransparentAddress,
    ) -> Option<TransparentAddressId> {
        let encoded_address = transparent::encode_address(&self.chain_type, *address);

        self.transparent_addresses
            .iter()
            .find(|(_, wallet_address)| **wallet_address == encoded_address)
            .map(|(address_id, _)| *address_id)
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
            .filter(|id| id.scope() == TransparentScope::Refund)
            .max_by_key(|id| id.address_index())
            .map(|id| id.address_index())
    }

    /// Releases the highest refund addresses of each account that only failed
    /// transactions paid, the reservations a failed TEX or OP_RETURN send
    /// made. A coin of [`REFUND_ADDRESS_FUNDING`] is passed over: it funds an
    /// address reserved before its transaction, which a swap provider still
    /// holds as the refund address of an order.
    pub(crate) fn truncate_failed_refund_addresses(&mut self) {
        let accounts: BTreeSet<zip32::AccountId> = self
            .transparent_addresses()
            .keys()
            .filter(|id| id.scope() == TransparentScope::Refund)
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
                    id.scope() == TransparentScope::Refund && id.account_id() == account_id
                })
                .max_by_key(|(id, _)| id.address_index())
                .map(|(id, address)| (*id, address.clone()))
            else {
                return;
            };
            let mut paid = false;
            let mut live = false;
            for transaction in self.wallet_transactions.values() {
                if transaction.transparent_coins().iter().any(|coin| {
                    coin.address() == address && coin.value() != REFUND_ADDRESS_FUNDING.into_u64()
                }) {
                    paid = true;
                    live |= !transaction.status().is_failed();
                }
            }
            if !paid || live {
                return;
            }
            self.transparent_addresses_mut().remove(&id);
        }
    }

    /// Removes any refund address in the wallet above the given index.
    ///
    /// If `index_opt` is `None`, remove all refund addresses.
    pub(crate) fn truncate_refund_addresses(&mut self, index_opt: Option<NonHardenedChildIndex>) {
        if let Some(current_highest_index) = self.highest_refund_address_index()
            && index_opt.is_none_or(|index| current_highest_index > index)
        {
            self.transparent_addresses_mut().retain(|id, _| {
                if let Some(index) = index_opt {
                    !(id.scope() == TransparentScope::Refund && id.address_index() > index)
                } else {
                    id.scope() != TransparentScope::Refund
                }
            });
        }
    }
}

#[cfg(any(test, feature = "testutils"))]
mod test {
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
                PoolType::Transparent => {
                    self.transparent_addresses.values().next().unwrap().clone()
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use bip0039::Mnemonic;
    use pepper_sync::keys::transparent::{self, TransparentAddressId, TransparentScope};
    use zcash_transparent::keys::NonHardenedChildIndex;
    use zingo_common_components::protocol::ActivationHeights;
    use zingo_test_vectors::seeds;

    use crate::config::ChainType;
    use crate::wallet::LightWallet;
    use crate::wallet::keys::unified::{ReceiverSelection, UnifiedAddressId};

    fn regtest_wallet(mnemonic_phrase: &str) -> LightWallet {
        crate::testutils::synthetic_wallet::SyntheticWalletBuilder::new(mnemonic_phrase).build()
    }

    /// Migrated from libtonode `fast::ensure_taddrs_from_old_seeds_work`.
    #[test]
    fn taddrs_from_old_seeds_stay_stable() {
        let wallet = regtest_wallet(seeds::HOSPITAL_MUSEUM_SEED);
        // The first taddr generated on commit 9e71a14eb424631372fd08503b1bd83ea763c7fb
        assert_eq!(
            wallet.transparent_addresses().values().next().unwrap(),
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
        let network = ChainType::Regtest(ActivationHeights::default());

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
            transparent::encode_address(&network, new_taddress),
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
                TransparentScope::Refund,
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
}
