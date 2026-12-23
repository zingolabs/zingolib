//! Assembles offline wallets with fabricated, spendable-and-proposable
//! funds, with no network, no chain, and no fixture files.
//!
//! Proposal creation gates on: a known chain height (fully scanned scan
//! ranges), anchor checkpoints in BOTH shard-tree stores, and notes that
//! are confirmed at or below the anchor carrying a position, a nullifier,
//! and no spend. This builder fabricates exactly those invariants.
//!
//! Beyond proposing, the wallets can BUILD transactions offline
//! (`LightWallet::calculate_transactions`, the build-without-transmit
//! seam of the protection audit's gap remediation plan): each fabricated
//! note is addressed to the wallet's own keys and its commitment is
//! appended to the corresponding shard tree at the note's claimed
//! position, so witness computation and spend proving work without a
//! chain. Sapling proving parameters are embedded in the crate.
//!
//! Example wallet fixture files cannot serve this purpose: they
//! deserialize with keys and tree frontiers but no confirmed transaction
//! state (the root cause of the historically-ignored offline propose
//! test).

use incrementalmerkletree::{Position, Retention};
use orchard::tree::MerkleHashOrchard;
use orchard::value::NoteValue;
use shardtree::store::{Checkpoint, ShardStore as _};
use zcash_keys::keys::UnifiedSpendingKey;

use pepper_sync::sync::{ScanPriority, ScanRange};
use pepper_sync::wallet::{
    IronwoodNote, OnChainTransparentOutput, OrchardNote, OutputId, OutputInterface as _,
    SaplingNote, SyncState, TransactionRecord, TransparentOutput,
};
use zcash_primitives::transaction::TxId;
#[cfg(test)]
use zcash_protocol::PoolType;
use zcash_protocol::consensus::BlockHeight;
use zcash_protocol::local_consensus::LocalNetwork;
use zcash_protocol::memo::Memo;
use zcash_protocol::value::Zatoshis;
use zcash_transparent::bundle::TxOut;
use zl_common::engine::TransparentOutputOps;
use zl_common::status::ConfirmationStatus;

use crate::config::{ChainType, WalletConfig};
use crate::mocks::SaplingCryptoNoteBuilder;
use crate::mocks::nullifier::{OrchardNullifierBuilder, SaplingNullifierBuilder};
use crate::mocks::orchard_note::OrchardCryptoNoteBuilder;
use crate::testutils::default_test_wallet_settings;
use crate::wallet::LightWallet;
#[cfg(test)]
use crate::wallet::keys::unified::ReceiverSelection;
#[cfg(test)]
use zcash_address::ZcashAddress;
#[cfg(test)]
use zcash_keys::keys::transparent::pq;

/// Builds an offline [`LightWallet`] whose fabricated orchard funds pass
/// every spendability gate, so `propose_send` (and balance/summary logic)
/// work without a network.
pub struct SyntheticWalletBuilder {
    mnemonic: String,
    tip: u32,
    activation_heights: LocalNetwork,
    ironwood_note_values: Vec<u64>,
    orchard_note_values: Vec<u64>,
    sapling_note_values: Vec<u64>,
    transparent_output_values: Vec<u64>,
}

const IRONWOOD_TXID_FAMILY: u8 = 0x01;
const ORCHARD_TXID_FAMILY: u8 = 0x40;
const SAPLING_TXID_FAMILY: u8 = 0x80;
const TRANSPARENT_TXID_FAMILY: u8 = 0xC0;

fn fabricated_txid(family: u8, index: usize) -> TxId {
    let mut bytes = [family; 32];
    for (byte, digit) in bytes.iter_mut().rev().zip(index.to_le_bytes()) {
        *byte = digit;
    }
    TxId::from_bytes(bytes)
}

impl SyntheticWalletBuilder {
    /// A regtest wallet for `mnemonic` with birthday 1. The chain is
    /// considered fully scanned through [`Self::tip`] (default 20). The
    /// schedule defers NU7, so the suite prices at the revision 1 standard
    /// its pinned fee literals were derived under; the wallet carries no
    /// backend report and would otherwise price at the reduced standard.
    pub fn new(mnemonic: &str) -> Self {
        Self {
            mnemonic: mnemonic.to_string(),
            tip: 20,
            activation_heights: ChainType::DEFAULT_REGTEST_NETWORK,
            ironwood_note_values: Vec::new(),
            orchard_note_values: Vec::new(),
            sapling_note_values: Vec::new(),
            transparent_output_values: Vec::new(),
        }
    }

    /// Sets the fully-scanned chain tip. Notes are confirmed at heights
    /// 2, 3, … so the tip must exceed the number of notes by at least 2.
    pub fn tip(mut self, tip: u32) -> Self {
        self.tip = tip;
        self
    }

    /// Overrides the regtest activation-height schedule (default: every
    /// expressible upgrade active at height 1). The gap-4 boundary cells
    /// use this to position an activation just above the synced tip.
    pub fn activation_heights(mut self, heights: LocalNetwork) -> Self {
        self.activation_heights = heights;
        self
    }

    /// Adds a confirmed, unspent, spendable orchard note of `value`.
    pub fn ironwood_note(mut self, value: u64) -> Self {
        self.ironwood_note_values.push(value);
        self
    }

    /// Adds a confirmed, unspent, spendable orchard note of `value`.
    pub fn orchard_note(mut self, value: u64) -> Self {
        self.orchard_note_values.push(value);
        self
    }

    /// Adds a confirmed, unspent, spendable sapling note of `value`.
    pub fn sapling_note(mut self, value: u64) -> Self {
        self.sapling_note_values.push(value);
        self
    }

    /// Adds a confirmed, unspent transparent output of `value`, received on
    /// the wallet's own first transparent address.
    pub fn transparent_output(mut self, value: u64) -> Self {
        self.transparent_output_values.push(value);
        self
    }

    /// Assembles the wallet.
    pub fn build(&self) -> LightWallet {
        assert!(
            self.tip as usize
                > self.ironwood_note_values.len()
                    + self.orchard_note_values.len()
                    + self.sapling_note_values.len()
                    + self.transparent_output_values.len()
                    + 1,
            "tip must exceed the highest note confirmation height"
        );
        let mut wallet = LightWallet::new(
            ChainType::Regtest(self.activation_heights),
            WalletConfig::MnemonicPhrase {
                mnemonic_phrase: self.mnemonic.clone(),
                no_of_accounts: 1.try_into().expect("hard-coded non-zero"),
                birthday: 1,
                wallet_settings: default_test_wallet_settings(),
            },
        )
        .expect("synthetic wallet construction from mnemonic succeeds");

        // Chain fully scanned from birthday through the tip.
        wallet.sync_state = SyncState::new_for_test(vec![ScanRange::from_parts(
            BlockHeight::from_u32(1)..BlockHeight::from_u32(self.tip + 1),
            ScanPriority::Scanned,
        )]);

        // Notes must be addressed to the wallet's own keys: proposing
        // never checks ownership, but the spend builders refuse (orchard)
        // or mis-prove (sapling) notes whose recipient the spending key
        // does not derive.
        let unified_spending_key: UnifiedSpendingKey = wallet
            .unified_key_store
            .get(&zip32::AccountId::ZERO)
            .expect("a fresh mnemonic wallet carries account zero")
            .try_into()
            .expect("mnemonic wallets carry spend capability");
        let unified_full_viewing_key = unified_spending_key.to_unified_full_viewing_key();

        let mut nullifiers = OrchardNullifierBuilder::new();
        let orchard_recipient = unified_full_viewing_key
            .orchard()
            .expect("unified key carries an orchard fvk")
            .address_at(0u32, zip32::Scope::External);

        for (index, value) in self.ironwood_note_values.iter().enumerate() {
            let txid = fabricated_txid(IRONWOOD_TXID_FAMILY, index);
            let crypto_note = OrchardCryptoNoteBuilder::default()
                .recipient(orchard_recipient)
                .value(NoteValue::from_raw(*value))
                .build();
            // Give the note's claimed position a real leaf, so witness
            // computation (and thus transaction building) works offline.
            wallet
                .shard_trees
                .ironwood
                .append(
                    MerkleHashOrchard::from_cmx(&crypto_note.commitment().into()),
                    Retention::Marked,
                )
                .expect("appending to the in-memory orchard tree succeeds");
            let note = IronwoodNote::new_for_test(
                OutputId::new(txid, 0),
                zip32::AccountId::ZERO,
                zip32::Scope::External,
                crypto_note,
                Memo::Empty,
                Some(Position::from(index as u64)),
            )
            .with_nullifier_for_test(nullifiers.assign_unique_nullifier().build());
            wallet.wallet_transactions.insert(
                txid,
                TransactionRecord::new_for_test_with_ironwood_notes(
                    txid,
                    ConfirmationStatus::Confirmed(BlockHeight::from_u32(
                        2 + u32::try_from(index).unwrap(),
                    )),
                    vec![note],
                    vec![],
                ),
            );
        }
        let mut note_count = self.ironwood_note_values.len();
        for (index, value) in self.orchard_note_values.iter().enumerate() {
            let txid = fabricated_txid(ORCHARD_TXID_FAMILY, index);
            let crypto_note = OrchardCryptoNoteBuilder::default()
                .recipient(orchard_recipient)
                .value(NoteValue::from_raw(*value))
                .note_version(orchard::NoteVersion::V2)
                .build();
            // Give the note's claimed position a real leaf, so witness
            // computation (and thus transaction building) works offline.
            wallet
                .shard_trees
                .orchard
                .append(
                    MerkleHashOrchard::from_cmx(&crypto_note.commitment().into()),
                    Retention::Marked,
                )
                .expect("appending to the in-memory orchard tree succeeds");
            let note = OrchardNote::new_for_test(
                OutputId::new(txid, 0),
                zip32::AccountId::ZERO,
                zip32::Scope::External,
                crypto_note,
                Memo::Empty,
                Some(Position::from(index as u64)),
            )
            .with_nullifier_for_test(nullifiers.assign_unique_nullifier().build());
            wallet.wallet_transactions.insert(
                txid,
                TransactionRecord::new_for_test_with_orchard_notes(
                    txid,
                    ConfirmationStatus::Confirmed(BlockHeight::from_u32(
                        2 + u32::try_from(note_count + index).unwrap(),
                    )),
                    vec![note],
                    vec![],
                ),
            );
        }

        let mut sapling_nullifiers = SaplingNullifierBuilder::new();
        note_count += self.orchard_note_values.len();
        let sapling_recipient = unified_full_viewing_key
            .sapling()
            .expect("unified key carries a sapling dfvk")
            .default_address()
            .1;
        for (index, value) in self.sapling_note_values.iter().enumerate() {
            let txid = fabricated_txid(SAPLING_TXID_FAMILY, index);
            let mut crypto_note = SaplingCryptoNoteBuilder::default();
            crypto_note
                .recipient(sapling_recipient)
                .value(sapling_crypto::value::NoteValue::from_raw(*value));
            let crypto_note = crypto_note.build();
            wallet
                .shard_trees
                .sapling
                .append(
                    sapling_crypto::Node::from_cmu(&crypto_note.cmu()),
                    Retention::Marked,
                )
                .expect("appending to the in-memory sapling tree succeeds");
            let note = SaplingNote::new_for_test(
                OutputId::new(txid, 0),
                zip32::AccountId::ZERO,
                zip32::Scope::External,
                crypto_note,
                Memo::Empty,
                Some(Position::from(index as u64)),
            )
            .with_nullifier_for_test(sapling_nullifiers.assign_unique_nullifier().build());
            wallet.wallet_transactions.insert(
                txid,
                TransactionRecord::new_for_test(
                    txid,
                    ConfirmationStatus::Confirmed(BlockHeight::from_u32(
                        2 + u32::try_from(note_count + index).unwrap(),
                    )),
                )
                .with_sapling_notes_for_test(vec![note]),
            );
        }

        // The anchor is capped by the sapling tree's newest checkpoint,
        // and note selection requires a checkpoint at the anchor in BOTH
        // stores. Each checkpoint must cover the leaves appended above,
        // or witnesses would come out empty at the anchor.
        let tip = BlockHeight::from_u32(self.tip);
        let checkpoint_covering = |leaf_count: usize| {
            if leaf_count == 0 {
                Checkpoint::tree_empty()
            } else {
                Checkpoint::at_position(Position::from(leaf_count as u64 - 1))
            }
        };
        wallet
            .shard_trees
            .sapling
            .store_mut()
            .add_checkpoint(tip, checkpoint_covering(self.sapling_note_values.len()))
            .expect("infallible on the memory store");
        wallet
            .shard_trees
            .orchard
            .store_mut()
            .add_checkpoint(tip, checkpoint_covering(self.orchard_note_values.len()))
            .expect("infallible on the memory store");
        wallet
            .shard_trees
            .ironwood
            .store_mut()
            .add_checkpoint(tip, checkpoint_covering(self.ironwood_note_values.len()))
            .expect("infallible on the memory store");

        let shielded_note_count = self.ironwood_note_values.len()
            + self.orchard_note_values.len()
            + self.sapling_note_values.len();
        for (index, value) in self.transparent_output_values.iter().enumerate() {
            let txid = fabricated_txid(TRANSPARENT_TXID_FAMILY, index);
            let (key_id, address) = wallet
                .transparent_addresses()
                .iter()
                .next()
                .map(|(key_id, address)| (*key_id, *address))
                .expect("a fresh wallet carries one transparent address");
            let transparent_output = TransparentOutput::from_parts(
                OutputId::new(txid, 0),
                key_id,
                OnChainTransparentOutput::Legacy(TxOut::new(
                    Zatoshis::from_u64(*value)
                        .expect("transparent output values are valid zatoshis"),
                    address.script().into(),
                )),
            );
            wallet.wallet_transactions.insert(
                txid,
                TransactionRecord::new_for_test(
                    txid,
                    ConfirmationStatus::Confirmed(BlockHeight::from_u32(
                        2 + u32::try_from(shielded_note_count + index).unwrap(),
                    )),
                )
                .with_transparent_outputs_for_test(vec![transparent_output]),
            );
        }

        wallet
    }
}

#[cfg(test)]
pub(crate) const FRAGMENTED_NOTE_VALUE: u64 = 1_000_000;

#[cfg(test)]
pub(crate) fn fragmented_orchard_wallet(note_count: u32) -> LightWallet {
    (0..note_count)
        .fold(
            SyntheticWalletBuilder::new(
                crate::testutils::test_vectors::seeds::HOSPITAL_MUSEUM_SEED,
            )
            .tip(note_count + 2),
            |builder, _| builder.orchard_note(FRAGMENTED_NOTE_VALUE),
        )
        .build()
}

#[cfg(test)]
const STRANGER_SEED: &str = crate::testutils::test_vectors::seeds::ABANDON_ART_SEED;

#[cfg(test)]
fn stranger_wallet() -> LightWallet {
    SyntheticWalletBuilder::new(STRANGER_SEED).build()
}

#[cfg(test)]
pub(crate) fn external_address(pool: PoolType) -> String {
    use zcash_keys::encoding::AddressCodec;
    let mut stranger = stranger_wallet();
    let selection = match pool {
        PoolType::ORCHARD | PoolType::IRONWOOD => ReceiverSelection::orchard_only(),
        PoolType::SAPLING => ReceiverSelection::sapling_only(),
        PoolType::Transparent => {
            return stranger
                .transparent_addresses()
                .values()
                .next()
                .expect(
                    "a seed-built synthetic wallet derives account zero's first transparent address",
                )
                .encode(&stranger.chain_type());
        }
    };
    let (_, unified_address) = stranger
        .generate_unified_address(selection, zip32::AccountId::ZERO)
        .expect("a seed-built synthetic wallet holds account zero's shielded keys");
    unified_address.encode(&stranger.chain_type())
}

#[cfg(test)]
pub(crate) fn external_zcash_address(pool: PoolType) -> ZcashAddress {
    ZcashAddress::try_from_encoded(&external_address(pool))
        .expect("an address the stranger wallet just encoded parses")
}

#[cfg(test)]
pub(crate) fn external_transparent_pubkey_hash() -> [u8; 20] {
    use zcash_transparent::address::TransparentAddress;

    let stranger = stranger_wallet();
    let Some(TransparentAddress::PublicKeyHash(taddr_bytes)) =
        stranger.transparent_addresses().into_values().next()
    else {
        panic!("a wallet-generated first taddr is p2pkh")
    };
    taddr_bytes
}

#[cfg(test)]
pub(crate) fn external_tex_address() -> String {
    crate::testutils::interpret_taddr_as_tex_addr(
        external_transparent_pubkey_hash(),
        &stranger_wallet().chain_type(),
    )
}

/// - Inserts into `wallet` a transaction confirmed at `height` that pays `value` to the post-quantum
///   address of account zero.
/// - Panics when the wallet's chain has no NU8 activation height.
#[cfg(test)]
pub(crate) fn inject_confirmed_post_quantum_output(
    wallet: &mut LightWallet,
    height: BlockHeight,
    value: Zatoshis,
) -> OutputId {
    let (address_id, address) = wallet
        .post_quantum_address(zip32::AccountId::ZERO)
        .expect("a seeded wallet on an NU8 chain has a post-quantum address");
    let receiver = address
        .pq_p2sh()
        .expect("a post-quantum address holds a post-quantum receiver");
    // above the txid ranges of the builder
    let txid = TxId::from_bytes([0xF0; 32]);
    let output_id = OutputId::new(txid, 0);
    let output = TransparentOutput::from_parts(
        output_id,
        address_id,
        OnChainTransparentOutput::PostQuantum(pq::receiver_output(receiver, value)),
    );
    wallet.wallet_transactions.insert(
        txid,
        TransactionRecord::new_for_test(txid, ConfirmationStatus::Confirmed(height))
            .with_transparent_outputs_for_test(vec![output]),
    );
    output_id
}

/// - Sets the spending transaction of every orchard note of `wallet` that `selects` accepts to `spending_txid`.
pub fn mark_orchard_notes_spent(
    wallet: &mut LightWallet,
    spending_txid: TxId,
    selects: impl Fn(&OrchardNote) -> bool,
) {
    for transaction in wallet.wallet_transactions.values_mut() {
        for note in transaction.orchard_notes_mut() {
            if selects(note) {
                note.set_spending_transaction(Some(spending_txid));
            }
        }
    }
}

/// Injects `count` confirmed, unspent legacy-Orchard (V2) notes of `value`
/// zatoshis into an already-synced wallet, replacing the orchard anchor
/// checkpoint at `tip` so it covers the appended leaves.
///
/// The builder above fabricates whole wallets and assigns fabricated
/// nullifiers, which proposing never checks. This sibling serves tests that
/// drive pepper-sync's spend bookkeeping on a mock net: each nullifier is
/// derived from the wallet's own orchard key, so a transaction that later
/// spends one of these notes is matched by nullifier and the note is marked
/// spent.
pub fn inject_confirmed_orchard_notes(wallet: &mut LightWallet, count: u32, value: u64, tip: u32) {
    let orchard_fvk: orchard::keys::FullViewingKey = wallet
        .unified_key_store
        .get(&zip32::AccountId::ZERO)
        .expect("account zero exists")
        .try_into()
        .expect("mnemonic wallets carry an orchard key");
    let recipient = orchard_fvk.address_at(0u32, zip32::Scope::External);

    for index in 0..count {
        // The same txid range the builder uses for orchard notes, clear of
        // its ironwood (1..) and sapling (0x80..) ranges.
        let txid = TxId::from_bytes([0x40 + u8::try_from(index).expect("small note corpus"); 32]);
        let crypto_note = OrchardCryptoNoteBuilder::default()
            .recipient(recipient)
            .value(NoteValue::from_raw(value))
            .note_version(orchard::NoteVersion::V2)
            .build();
        wallet
            .shard_trees
            .orchard
            .append(
                MerkleHashOrchard::from_cmx(&crypto_note.commitment().into()),
                Retention::Marked,
            )
            .expect("appending to the in-memory orchard tree succeeds");
        let nullifier = crypto_note.nullifier(&orchard_fvk);
        let note = OrchardNote::new_for_test(
            OutputId::new(txid, 0),
            zip32::AccountId::ZERO,
            zip32::Scope::External,
            crypto_note,
            Memo::Empty,
            Some(Position::from(u64::from(index))),
        )
        .with_nullifier_for_test(nullifier);
        wallet.wallet_transactions.insert(
            txid,
            TransactionRecord::new_for_test_with_orchard_notes(
                txid,
                ConfirmationStatus::Confirmed(BlockHeight::from_u32(2 + index)),
                vec![note],
                vec![],
            ),
        );
    }

    // The synced checkpoint at the tip predates the appended leaves; replace
    // it so the anchor covers them.
    let tip = BlockHeight::from_u32(tip);
    wallet
        .shard_trees
        .orchard
        .store_mut()
        .remove_checkpoint(&tip)
        .expect("infallible on the memory store");
    wallet
        .shard_trees
        .orchard
        .store_mut()
        .add_checkpoint(
            tip,
            Checkpoint::at_position(Position::from(u64::from(count) - 1)),
        )
        .expect("infallible on the memory store");
}
