//! Core module, containing `crate::wallet::LightWallet` with methods for all wallet functionality.

use std::collections::{BTreeMap, HashMap};
use zcash_keys::encoding::AddressCodec;
use zcash_transparent::address::TransparentAddress;

use bip0039::Mnemonic;

use pepper_sync::sync::MAX_REORG_ALLOWANCE;
use zcash_keys::address::UnifiedAddress;
use zcash_keys::keys::UnifiedFullViewingKey;
use zcash_keys::keys::transparent::NonHardenedChildIndex;
use zcash_primitives::transaction::TxId;
use zcash_protocol::consensus::BlockHeight;

use zl_netutils::lightwallet_protocol::StandardFee;

use pepper_sync::keys::transparent::TransparentScope;
use pepper_sync::wallet::{KeyIdInterface, PoolActivation, ScanTarget, ShardTrees};
use pepper_sync::{
    keys::transparent::TransparentAddressId,
    wallet::{NullifierMap, OutputId, SyncState, TransactionRecord, WalletBlock},
};
use secrecy::SecretVec;
use zcash_keys::keys::transparent::pq::SeedPqSigner;
use zcash_protocol::consensus::Parameters;
use zl_common::address_book::{BookError, PqKey, TransparentAddressBook, derive_pq_key};
use zl_common::price::PriceList;

use crate::config::{ChainType, WalletConfig};
use crate::data::proposal::ZingoProposal;
use error::{KeyError, WalletError};
use keys::unified::{UnifiedAddressId, UnifiedKeyStore};

pub mod error;
pub mod expiry;
pub mod traits;
pub mod utils;

// these mods contain pieces of the impl LightWallet
pub mod balance;
pub mod disk;
pub mod fees;
mod fit_search;
pub mod invariants;
pub mod keys;
pub mod locks;
pub mod migration;
pub(crate) mod note_selection;
pub mod output;
mod post_quantum_spend;
pub mod propose;
pub mod sapling_params;
pub mod send;
pub(crate) mod spend_evidence;
pub mod summary;
pub mod sync;
pub mod transaction;
pub mod transparent;
mod zcb_traits;

pub use pepper_sync::config::{
    GapLimit, InvalidGapLimit, PerformanceLevel, SyncConfig, TransparentAddressDiscovery,
    TransparentAddressDiscoveryScopes,
};
pub use zl_file_format::{RecoveryInfo, WalletSettings};

/// Book of every account that holds a viewing key, with `reserved` handed out and the settings' lookahead windows.
/// Post-quantum receivers derive from `mnemonic`'s seed (wallet without one = no post-quantum hd_keychain).
pub(crate) fn transparent_book_of(
    chain_type: ChainType,
    mnemonic: Option<&Mnemonic>,
    unified_key_store: &BTreeMap<zip32::AccountId, UnifiedKeyStore>,
    wallet_settings: &WalletSettings,
    reserved: impl IntoIterator<Item = TransparentAddressId>,
) -> Result<TransparentAddressBook, BookError> {
    let viewing_keys: Vec<(zip32::AccountId, UnifiedFullViewingKey)> = unified_key_store
        .iter()
        .filter_map(|(account_id, unified_key)| {
            Some((
                *account_id,
                UnifiedFullViewingKey::try_from(unified_key).ok()?,
            ))
        })
        .collect();
    let mut pq_keys = Vec::new();
    for (account_id, _viewing_key) in &viewing_keys {
        if let Some(pq_key) = post_quantum_key_of(chain_type, mnemonic, *account_id)? {
            pq_keys.push((*account_id, pq_key));
        }
    }
    let discovery = wallet_settings
        .sync_config
        .transparent_address_discovery
        .clone();

    TransparentAddressBook::new(viewing_keys, pq_keys, discovery, reserved)
}

/// ZIP 333 key of `account_id`'s post-quantum receiver (`None` = wallet without its seed).
/// Signer over the seed lives for this call alone.
fn post_quantum_key_of(
    chain_type: ChainType,
    mnemonic: Option<&Mnemonic>,
    account_id: zip32::AccountId,
) -> Result<Option<PqKey>, BookError> {
    let Some(mnemonic) = mnemonic else {
        return Ok(None);
    };
    // same ZIP 32 seed the account spending keys derive from
    let seed = SecretVec::new(mnemonic.to_seed("").to_vec());
    let signer = SeedPqSigner::new(seed).map_err(BookError::PostQuantumDerivation)?;
    let pq_key = derive_pq_key(&signer, chain_type.network_type(), account_id)
        .map_err(BookError::PostQuantumDerivation)?;

    Ok(Some(pq_key))
}

/// Base data required to construct a new [`crate::wallet::LightWallet`].
pub(crate) struct WalletBase {
    pub(crate) unified_key_store: BTreeMap<zip32::AccountId, UnifiedKeyStore>,
    pub(crate) mnemonic: Option<Mnemonic>,
    pub(crate) birthday: BlockHeight,
    pub(crate) wallet_settings: WalletSettings,
}

/// In-memory wallet data struct
///
/// The `mnemonic` can be `None` in the case of a wallet created directly from UFVKs or USKs.
///
/// As no relevant transactions related to this wallet will exist below the wallet's birthday, sync will start from
/// `birthday` block height.
///
/// When wallet state is changed due to sync, send or creating addresses, `save_required` will be set to `true`
/// automatically. See [`crate::lightclient::LightClient::save_task`] and related methods to persist the wallet.
#[derive(Debug)]
pub struct LightWallet {
    /// Current wallet version.
    current_version: u64,
    /// Wallet version that was read from on wallet load.
    read_version: u64,
    /// Blockchain network type
    chain_type: ChainType,
    /// The seed for the wallet, stored as a zip339 Mnemonic, and the account index.
    mnemonic: Option<Mnemonic>,
    /// The block height at which the wallet was created.
    birthday: BlockHeight,
    /// - Process-lifetime state, never written to the wallet file.
    birthday_adjusted_from: Option<BlockHeight>,
    /// Unified key store
    pub unified_key_store: BTreeMap<zip32::AccountId, UnifiedKeyStore>,
    /// `Unified_addresses`
    unified_addresses: BTreeMap<UnifiedAddressId, UnifiedAddress>,
    transparent_book: TransparentAddressBook,
    /// Wallet blocks
    pub wallet_blocks: BTreeMap<BlockHeight, WalletBlock>,
    /// Wallet transactions
    pub wallet_transactions: HashMap<TxId, TransactionRecord>,
    /// Nullifier map
    pub nullifier_map: NullifierMap,
    /// Outpoint map
    pub outpoint_map: BTreeMap<OutputId, ScanTarget>,
    /// Shard trees
    pub shard_trees: ShardTrees,
    /// Sync state
    pub sync_state: SyncState,
    /// Wallet settings
    ///
    /// Altering the sync config will not automatically restart sync which is needed for the changes to take effect.
    /// It is recommended to rescan after altering the transparent address discovery settings as scanned ranges will
    /// have been scanned with the previous configuration.
    pub wallet_settings: WalletSettings,
    /// The current and historical daily price of zec.
    pub price_list: PriceList,
    /// Orchard→Ironwood migration state, present while a migration is
    /// planned or in flight. Wallet-file-local by design: restore-from-seed
    /// starts fresh.
    pub migration: Option<migration::MigrationState>,
    /// Send proposal
    send_proposal: Option<ZingoProposal>,
    offered_note_cap: Option<usize>,
    /// The connected indexer's `GetStandardFee` report, fetched once at
    /// first contact and read back by [`Self::effective_fee_rule`].
    /// Process-lifetime state beside the proposal locks, never written to
    /// the wallet file, so an event can carry it (zingolabs/zingolib#2820).
    standard_fee: Option<fees::StandardFeeSummary>,
    /// Advisory output locks reserving an in-flight proposal's inputs. Process
    /// -lifetime state beside `send_proposal`, never written to the wallet file.
    output_locks: locks::OutputLocks,
    /// Boolean for tracking whether the wallet state has changed since last save.
    pub(crate) save_required: bool,
}

impl LightWallet {
    /// Create a new in-memory wallet from [`crate::config::WalletConfig`].
    ///
    /// # Error
    ///
    /// An error will be returned if the wallet config is of `Read` variant as the wallet has already been created.
    /// If is the responsbility of the struct that owns the [`crate::wallet::LightWallet`] to use the
    /// `LightWallet::read` method instead.
    #[allow(clippy::result_large_err)]
    pub fn new(chain_type: ChainType, wallet_config: WalletConfig) -> Result<Self, WalletError> {
        let wallet_base = wallet_config.resolve(chain_type)?;
        Self::from_base(chain_type, wallet_base)
    }

    /// Construct a wallet from [`crate::wallet::WalletBase`], resolved from a [`crate::config::WalletConfig`].
    #[allow(clippy::result_large_err)]
    pub(crate) fn from_base(
        chain_type: ChainType,
        wallet_base: WalletBase,
    ) -> Result<Self, WalletError> {
        let WalletBase {
            unified_key_store,
            mnemonic,
            birthday,
            wallet_settings,
        } = wallet_base;

        let unified_key = unified_key_store
            .get(&zip32::AccountId::ZERO)
            .expect("account 0 must exist");
        let mut unified_addresses = BTreeMap::new();
        if let Some(receivers) = unified_key.default_receivers() {
            let unified_address_id = UnifiedAddressId {
                account_id: zip32::AccountId::ZERO,
                address_index: 0,
            };
            let first_unified_address = unified_key
                .generate_unified_address(unified_address_id.address_index, receivers)?;
            unified_addresses.insert(unified_address_id, first_unified_address.clone());
        }

        let first_transparent_address_id = TransparentAddressId::new(
            zip32::AccountId::ZERO,
            TransparentScope::External,
            NonHardenedChildIndex::ZERO,
        );
        let holds_transparent_key = unified_key.holds_transparent_key();
        let transparent_book = transparent_book_of(
            chain_type,
            mnemonic.as_ref(),
            &unified_key_store,
            &wallet_settings,
            holds_transparent_key.then_some(first_transparent_address_id),
        )
        .map_err(KeyError::TransparentAddressBook)?;

        let mut wallet = Self {
            current_version: LightWallet::serialized_version(),
            read_version: LightWallet::serialized_version(),
            chain_type,
            mnemonic,
            birthday: BlockHeight::from_u32(birthday.into()),
            birthday_adjusted_from: None,
            unified_key_store,
            unified_addresses,
            transparent_book,
            wallet_blocks: BTreeMap::new(),
            wallet_transactions: HashMap::new(),
            nullifier_map: NullifierMap::new(),
            outpoint_map: BTreeMap::new(),
            shard_trees: ShardTrees::new(),
            sync_state: SyncState::new(),
            wallet_settings,
            price_list: PriceList::new(),
            migration: None,
            save_required: true,
            send_proposal: None,
            offered_note_cap: None,
            standard_fee: None,
            output_locks: locks::OutputLocks::default(),
        };
        wallet.raise_birthday_to_sapling_activation();
        Ok(wallet)
    }

    /// - Raises `birthday` to the chain's Sapling activation height and keeps the given height in `birthday_adjusted_from`.
    /// - Sets `save_required` when it raises.
    fn raise_birthday_to_sapling_activation(&mut self) {
        let Some(sapling_activation) =
            PoolActivation::of(&self.chain_type, zcash_protocol::ShieldedPool::Sapling)
        else {
            return;
        };
        let sapling_activation_height = sapling_activation.height();
        if self.birthday < sapling_activation_height {
            self.birthday_adjusted_from = Some(self.birthday);
            self.birthday = sapling_activation_height;
            self.save_required = true;
        }
    }

    /// Returns current wallet version.
    #[must_use]
    pub fn current_version(&self) -> u64 {
        self.current_version
    }

    /// Returns wallet version that was read from on wallet load.
    #[must_use]
    pub fn read_version(&self) -> u64 {
        self.read_version
    }

    /// Returns wallet birthday height.
    #[must_use]
    pub fn birthday(&self) -> BlockHeight {
        self.birthday
    }

    #[must_use]
    pub fn birthday_adjusted_from(&self) -> Option<BlockHeight> {
        self.birthday_adjusted_from
    }

    /// Returns chain type wallet is connected to.
    #[must_use]
    pub fn chain_type(&self) -> ChainType {
        self.chain_type
    }

    /// Caches the connected indexer's `GetStandardFee` report, `None` for a
    /// fetch that failed (an old backend answers `Unimplemented`). Each
    /// connect overwrites the previous indexer's report.
    pub(crate) fn record_standard_fee(&mut self, fetched: Option<StandardFee>) {
        self.standard_fee = fetched.map(fees::StandardFeeSummary::from);
    }

    /// Returns the cached `GetStandardFee` report of the indexer this
    /// session last connected to.
    #[must_use]
    pub(crate) fn standard_fee(&self) -> Option<fees::StandardFeeSummary> {
        self.standard_fee
    }

    /// The fee rule every proposal, shield, OP_RETURN send, and migration
    /// prices with: ZIP 317 with the marginal fee raised to the node's
    /// reported standard fee, under the revision in force at the expected
    /// mining height. The single production definition; see
    /// [`fees::effective_fee_rule`].
    pub(crate) fn effective_fee_rule(
        &self,
    ) -> zcash_primitives::transaction::fees::zip317::FeeRule {
        fees::effective_fee_rule(
            self.standard_fee,
            &self.chain_type,
            self.sync_state.last_known_chain_height(),
        )
    }

    /// Returns the wallet's mnemonic for internal operations.
    #[must_use]
    pub(crate) fn mnemonic(&self) -> Option<&Mnemonic> {
        self.mnemonic.as_ref()
    }

    /// Returns the wallet's mnemonic phrase.
    #[must_use]
    pub fn mnemonic_phrase(&self) -> Option<String> {
        self.mnemonic().map(|m| m.phrase().to_string())
    }

    /// Returns unified addresses.
    #[must_use]
    pub fn unified_addresses(&self) -> &BTreeMap<UnifiedAddressId, UnifiedAddress> {
        &self.unified_addresses
    }

    /// Returns unified addresses in a JSON array.
    #[must_use]
    pub fn unified_addresses_json(&self) -> json::JsonValue {
        json::JsonValue::Array(
            self.unified_addresses
                .iter()
                .map(|(id, unified_address)| {
                    json::object! {
                        "account" => u32::from(id.account_id),
                        "address_index" => id.address_index,
                        "has_orchard" => unified_address.has_orchard(),
                        "has_sapling" => unified_address.has_sapling(),
                        "has_transparent" => unified_address.has_transparent(),
                        "encoded_address" => unified_address.encode(&self.chain_type),
                    }
                })
                .collect::<Vec<_>>(),
        )
    }

    /// Watch set and reservation state of the wallet's transparent receivers.
    #[must_use]
    pub fn transparent_address_book(&self) -> &TransparentAddressBook {
        &self.transparent_book
    }

    /// Returns the transparent addresses handed out or found in use (lookahead window left out).
    #[must_use]
    pub fn transparent_addresses(&self) -> BTreeMap<TransparentAddressId, TransparentAddress> {
        self.transparent_book
            .reserved()
            .filter_map(|(address_id, receiver)| Some((address_id, *receiver.legacy()?)))
            .collect()
    }

    /// Returns transparent addresses in a JSON array.
    #[must_use]
    pub fn transparent_addresses_json(&self) -> json::JsonValue {
        json::JsonValue::Array(
            self.transparent_addresses()
                .iter()
                .map(|(id, transparent_address)| {
                    json::object! {
                        "account" => u32::from(id.account_id()),
                        "address_index" => id.address_index().index(),
                        "scope" => id.scope().to_string(),
                        "encoded_address" => transparent_address.encode(&self.chain_type),
                    }
                })
                .collect::<Vec<_>>(),
        )
    }

    /// Clears the proposal in the `send_proposal` field.
    pub fn clear_proposal(&mut self) {
        self.send_proposal = None;
    }

    /// Marks the wallet as having unsaved changes, scheduling the next [`crate::lightclient::LightClient::save_task`] tick to persist it.
    pub fn mark_dirty(&mut self) {
        self.save_required = true;
    }

    #[must_use]
    pub fn recovery_info(&self) -> Option<RecoveryInfo> {
        Some(RecoveryInfo {
            seed_phrase: self.mnemonic_phrase()?,
            birthday: self.birthday.into(),
            no_of_accounts: self.unified_key_store.len() as u32,
            birthday_adjusted_from: self.birthday_adjusted_from.map(u64::from),
        })
    }

    #[allow(clippy::result_large_err)]
    pub fn create_new_account(&mut self) -> Result<(), WalletError> {
        let last_account = self.unified_key_store.keys().copied().max();
        let account_id = last_account.map_or(Ok(zip32::AccountId::ZERO), |last_account| {
            last_account
                .next()
                .ok_or(WalletError::AccountCreationFailed)
        })?;
        let unified_key = UnifiedKeyStore::new_from_mnemonic(
            self.chain_type(),
            self.mnemonic().ok_or(WalletError::MnemonicNotFound)?,
            account_id,
        )?;
        let ufvk = UnifiedFullViewingKey::try_from(&unified_key)?;
        let pq_key = post_quantum_key_of(self.chain_type(), self.mnemonic(), account_id)
            .map_err(KeyError::TransparentAddressBook)?;
        // window of a new account: nothing reserved, searched by the next sync's address discovery
        let _searched_by_next_discovery = self
            .transparent_book
            .add_account(account_id, ufvk, pq_key)
            .map_err(KeyError::TransparentAddressBook)?;
        self.unified_key_store.insert(account_id, unified_key);
        self.save_required = true;

        Ok(())
    }

    /// If the wallet state has changed since last save, serializes the wallet and returns the wallet bytes.
    /// Returns `Ok(None)` if the wallet state has not changed and save is not required.
    /// Returns error if serialization fails.
    ///
    /// Intended to be called from a save task which calls `save` in a loop, awaiting the wallet lock and checking
    /// `self.save_required` status, writing the returned wallet bytes to persistance.
    /// `save_required` field must be manually set back to false after wallet data has been successfully persisted to disk.
    pub fn save(&mut self) -> std::io::Result<Option<Vec<u8>>> {
        if self.save_required {
            let chain_type = self.chain_type;
            let mut wallet_bytes: Vec<u8> = vec![];
            self.write(&mut wallet_bytes, &chain_type)?;

            Ok(Some(wallet_bytes))
        } else {
            Ok(None)
        }
    }

    /// Prunes historical prices to days containing transactions in the wallet.
    ///
    /// Avoids pruning above fully scanned height.
    // TODO: under development
    pub fn prune_price_list(&mut self) {
        let Some(fully_scanned_height) = self.sync_state.fully_scanned_height() else {
            return;
        };
        let transaction_times = self
            .wallet_transactions
            .values()
            .filter(|transaction| {
                transaction
                    .status()
                    .get_confirmed_height()
                    .is_some_and(|height| height <= fully_scanned_height)
            })
            .map(pepper_sync::wallet::TransactionRecord::datetime)
            .collect();

        let prune_below = self
            .wallet_blocks
            .get(&fully_scanned_height)
            .expect("fully scanned height should always be on a scan range boundary")
            .time();
        self.price_list.prune(transaction_times, prune_below);
    }

    /// Clears all wallet data obtained from the block chain including the sync state.
    ///
    /// Adds scan targets to the new sync state to prioritise scanning relevant parts of the chain on rescan.
    /// Addresses are not cleared.
    ///
    /// Calling this function while the wallet is syncing will cause sync errors and require an additional clear while
    /// sync is stopped to recover.
    pub fn clear_all(&mut self) {
        let chain_height_opt = self.sync_state.last_known_chain_height();
        self.sync_state = SyncState::new();
        if let Some(chain_height) = chain_height_opt {
            pepper_sync::add_scan_targets(
                &mut self.sync_state,
                &self
                    .wallet_transactions
                    .values()
                    .filter(|transaction| {
                        transaction
                            .status()
                            .is_confirmed_before(&(chain_height - MAX_REORG_ALLOWANCE))
                    })
                    .filter_map(|transaction| {
                        transaction
                            .status()
                            .get_confirmed_height()
                            .map(|height| ScanTarget::new(height, Some(transaction.txid())))
                    })
                    .collect::<Vec<_>>(),
            );
        }

        self.wallet_blocks.clear();
        self.wallet_transactions.clear();
        self.nullifier_map.clear();
        self.outpoint_map.clear();
        self.shard_trees = ShardTrees::new();
        self.price_list = PriceList::new();

        self.save_required = true;
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;

    use crate::testutils::test_vectors::seeds;
    use incrementalmerkletree::frontier::CommitmentTree;
    use orchard::tree::MerkleHashOrchard;
    use zcash_protocol::consensus::BlockHeight;

    use zcash_keys::address::TransparentReceiver;

    use super::LightWallet;
    use crate::config::{ChainType, WalletConfig};
    use crate::testutils::default_test_wallet_settings;

    const MAINNET_SAPLING_ACTIVATION: u32 = 419_200;

    fn mainnet_wallet(birthday: u32) -> LightWallet {
        LightWallet::new(
            ChainType::Mainnet,
            WalletConfig::MnemonicPhrase {
                mnemonic_phrase: seeds::HOSPITAL_MUSEUM_SEED.to_string(),
                no_of_accounts: NonZeroU32::try_from(1).expect("hard-coded non-zero integer"),
                birthday,
                wallet_settings: default_test_wallet_settings(),
            },
        )
        .expect("a known seed on mainnet constructs a wallet")
    }

    #[test]
    fn a_mainnet_wallet_has_one_post_quantum_address_and_watches_its_receiver() {
        let wallet = mainnet_wallet(MAINNET_SAPLING_ACTIVATION);

        let (address_id, address) = wallet
            .post_quantum_address(zip32::AccountId::ZERO)
            .expect("a seeded mainnet wallet holds a post-quantum address");
        let receiver = *address
            .pq_p2sh()
            .expect("a post-quantum address holds a post-quantum receiver");

        // mainnet transparent-only unified address, the same on every call and for a second wallet of the seed
        let encoded = address.encode(&ChainType::Mainnet);
        assert!(encoded.starts_with("tu1"), "{encoded}");
        assert_eq!(
            wallet.post_quantum_address(zip32::AccountId::ZERO).ok(),
            Some((address_id, address.clone()))
        );
        assert_eq!(
            mainnet_wallet(MAINNET_SAPLING_ACTIVATION)
                .post_quantum_address(zip32::AccountId::ZERO)
                .ok(),
            Some((address_id, address))
        );
        // sync searches the receivers the book watches
        assert!(
            wallet
                .transparent_book
                .watched()
                .any(|(id, watched)| id == address_id
                    && watched == TransparentReceiver::PqP2sh(receiver))
        );
    }

    #[test]
    fn restore_below_sapling_activation_starts_at_activation() {
        let wallet = mainnet_wallet(0);
        assert_eq!(
            wallet.birthday(),
            BlockHeight::from_u32(MAINNET_SAPLING_ACTIVATION)
        );
        assert_eq!(
            wallet.birthday_adjusted_from(),
            Some(BlockHeight::from_u32(0))
        );
    }

    #[test]
    fn restore_at_sapling_activation_reports_no_adjustment() {
        let wallet = mainnet_wallet(MAINNET_SAPLING_ACTIVATION);
        assert_eq!(
            wallet.birthday(),
            BlockHeight::from_u32(MAINNET_SAPLING_ACTIVATION)
        );
        assert_eq!(wallet.birthday_adjusted_from(), None);
    }

    #[test]
    fn read_raises_a_stored_birthday_below_sapling_activation() {
        let mut written = mainnet_wallet(MAINNET_SAPLING_ACTIVATION);
        written.birthday = BlockHeight::from_u32(1_000);
        let mut bytes = Vec::new();
        written
            .write(&mut bytes, &ChainType::Mainnet)
            .expect("a wallet writes into a vec");

        let read = LightWallet::read(bytes.as_slice(), ChainType::Mainnet)
            .expect("the bytes this version wrote read back");

        assert_eq!(
            read.birthday(),
            BlockHeight::from_u32(MAINNET_SAPLING_ACTIVATION)
        );
        assert_eq!(
            read.birthday_adjusted_from(),
            Some(BlockHeight::from_u32(1_000))
        );
        assert!(read.save_required);
    }

    // TODO: move to relevant mod
    #[test]
    fn anchor_from_tree_works() {
        // These commitment values copied from zcash/orchard, and were originally derived from the bundle
        // data that was generated for testing commitment tree construction in zcash/zcash here.
        // https://github.com/zcash/zcash/blob/ecec1f9769a5e37eb3f7fd89a4fcfb35bc28eed7/src/test/data/merkle_roots_orchard.h

        let commitments = [
            [
                0x68, 0x13, 0x5c, 0xf4, 0x99, 0x33, 0x22, 0x90, 0x99, 0xa4, 0x4e, 0xc9, 0x9a, 0x75,
                0xe1, 0xe1, 0xcb, 0x46, 0x40, 0xf9, 0xb5, 0xbd, 0xec, 0x6b, 0x32, 0x23, 0x85, 0x6f,
                0xea, 0x16, 0x39, 0x0a,
            ],
            [
                0x78, 0x31, 0x50, 0x08, 0xfb, 0x29, 0x98, 0xb4, 0x30, 0xa5, 0x73, 0x1d, 0x67, 0x26,
                0x20, 0x7d, 0xc0, 0xf0, 0xec, 0x81, 0xea, 0x64, 0xaf, 0x5c, 0xf6, 0x12, 0x95, 0x69,
                0x01, 0xe7, 0x2f, 0x0e,
            ],
            [
                0xee, 0x94, 0x88, 0x05, 0x3a, 0x30, 0xc5, 0x96, 0xb4, 0x30, 0x14, 0x10, 0x5d, 0x34,
                0x77, 0xe6, 0xf5, 0x78, 0xc8, 0x92, 0x40, 0xd1, 0xd1, 0xee, 0x17, 0x43, 0xb7, 0x7b,
                0xb6, 0xad, 0xc4, 0x0a,
            ],
            [
                0x9d, 0xdc, 0xe7, 0xf0, 0x65, 0x01, 0xf3, 0x63, 0x76, 0x8c, 0x5b, 0xca, 0x3f, 0x26,
                0x46, 0x60, 0x83, 0x4d, 0x4d, 0xf4, 0x46, 0xd1, 0x3e, 0xfc, 0xd7, 0xc6, 0xf1, 0x7b,
                0x16, 0x7a, 0xac, 0x1a,
            ],
            [
                0xbd, 0x86, 0x16, 0x81, 0x1c, 0x6f, 0x5f, 0x76, 0x9e, 0xa4, 0x53, 0x9b, 0xba, 0xff,
                0x0f, 0x19, 0x8a, 0x6c, 0xdf, 0x3b, 0x28, 0x0d, 0xd4, 0x99, 0x26, 0x16, 0x3b, 0xd5,
                0x3f, 0x53, 0xa1, 0x21,
            ],
        ];
        let mut orchard_tree: CommitmentTree<MerkleHashOrchard, 32> = CommitmentTree::empty();
        for commitment in commitments {
            orchard_tree
                .append(MerkleHashOrchard::from_bytes(&commitment).unwrap())
                .unwrap();
        }
        // This value was produced by the Python test vector generation code implemented here:
        // https://github.com/zcash-hackworks/zcash-test-vectors/blob/f4d756410c8f2456f5d84cedf6dac6eb8c068eed/orchard_merkle_tree.py
        let anchor = [
            0xc8, 0x75, 0xbe, 0x2d, 0x60, 0x87, 0x3f, 0x8b, 0xcd, 0xeb, 0x91, 0x28, 0x2e, 0x64,
            0x2e, 0x0c, 0xc6, 0x5f, 0xf7, 0xd0, 0x64, 0x2d, 0x13, 0x7b, 0x28, 0xcf, 0x28, 0xcc,
            0x9c, 0x52, 0x7f, 0x0e,
        ];
        let anchor = orchard::Anchor::from(MerkleHashOrchard::from_bytes(&anchor).unwrap());
        assert_eq!(orchard::Anchor::from(orchard_tree.root()), anchor);
    }
}

#[cfg(test)]
mod shardtree_boundary {
    use pepper_sync::shardtree_ext::{DOWNSTREAM_BOUNDARY_PATH, assert_raw_boolean_calls_confined};

    #[test]
    fn raw_boolean_calls_route_through_the_wrapper() {
        assert_raw_boolean_calls_confined(
            &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
            None,
            DOWNSTREAM_BOUNDARY_PATH,
        );
    }
}
