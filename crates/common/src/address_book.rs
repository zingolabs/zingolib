//! Transparent address book
//!
//! - Every transparent receiver the wallet watches, per (account, scope) chain: reserved prefix + lookahead window
//! - Derivation + window placement = upstream `gap_limits` (chain cursors = only arithmetic here)

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::hash::{Hash, Hasher};
use std::num::NonZeroU32;

use zcash_keys::address::{Address, TransparentReceiver};
use zcash_keys::keys::transparent::gap_limits::{
    AddressStore, GapAddressesError, ReconcileOutcome, generate_address_list,
    generate_gap_addresses,
};
use zcash_keys::keys::transparent::window::Window;
use zcash_keys::keys::transparent::{NonHardenedChildIndex, TransparentKeyScope};
use zcash_keys::keys::{AddressGenerationError, UnifiedAddressRequest, UnifiedFullViewingKey};
use zcash_transparent::address::TransparentAddress;
use zip32::AccountId;

use crate::config::TransparentAddressDiscovery;
use crate::keys::transparent::{
    TransparentAddressId, TransparentScope, UnsupportedTransparentKeyScope,
};
use crate::wallet::KeyIdInterface as _;

type Entry = (TransparentAddressId, TransparentReceiver);

#[derive(Debug, thiserror::Error)]
pub enum BookError {
    #[error("no viewing key held for the account")]
    UnknownAccount,
    #[error("viewing key already held for the account")]
    AccountExists,
    #[error("transparent key scope outside external, internal and refund")]
    UnsupportedScope,
    #[error("transparent address derivation failed. {0}")]
    Derivation(AddressGenerationError),
    #[error("no transparent address index left in the chain")]
    IndexSpaceExhausted,
    #[error("derived transparent address does not extend its chain")]
    NonContiguous,
}

impl From<UnsupportedTransparentKeyScope> for BookError {
    fn from(_: UnsupportedTransparentKeyScope) -> Self {
        BookError::UnsupportedScope
    }
}

impl From<GapAddressesError<BookError>> for BookError {
    fn from(error: GapAddressesError<BookError>) -> Self {
        match error {
            GapAddressesError::Storage(error) => error,
            GapAddressesError::AddressGeneration(error) => BookError::Derivation(error),
            GapAddressesError::AccountUnknown => BookError::UnknownAccount,
        }
    }
}

/// Receivers that entered the watch set, not yet checked against blocks already scanned.
#[must_use = "newly watched receivers have not been checked against scanned blocks"]
#[derive(Debug, Default)]
pub struct NewlyWatched(Vec<Entry>);

impl NewlyWatched {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    fn append(&mut self, mut other: NewlyWatched) {
        self.0.append(&mut other.0);
    }
}

impl IntoIterator for NewlyWatched {
    type Item = Entry;
    type IntoIter = std::vec::IntoIter<Entry>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.into_iter()
    }
}

#[derive(Debug)]
pub struct Reserved {
    pub id: TransparentAddressId,
    pub receiver: TransparentReceiver,
    pub newly_watched: NewlyWatched,
}

// used <= reserved <= receivers.len() (counts of leading child indexes)
#[derive(Debug, Clone, Default)]
struct Chain {
    receivers: Vec<TransparentReceiver>,
    reserved: u32,
    used: u32,
}

// TODO: key `ids` by `TransparentReceiver` once upstream derives `Hash` for it (both variants already do)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ReceiverKey(TransparentReceiver);

impl Hash for ReceiverKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        match self.0 {
            TransparentReceiver::Legacy(address) => {
                0u8.hash(state);
                address.hash(state);
            }
            TransparentReceiver::PqP2sh(receiver) => {
                1u8.hash(state);
                receiver.hash(state);
            }
        }
    }
}

/// Watch set and reservation state of the wallet's transparent receivers.
// TODO: fill post-quantum chains once upstream exposes the receiver list on the viewing key (zcash/librustzcash#3556)
//
//     // in `store`, per chain index (`PqP2shReceivers::get` = upstream, list exported by the spending-key holder)
//     let receiver = match pq_receivers.get(position) {
//         Some(pq) => TransparentReceiver::PqP2sh(pq),
//         None => TransparentReceiver::Legacy(address),
//     };
//     chain.receivers.push(receiver);
//     self.ids.insert(ReceiverKey(receiver), id);
#[derive(Debug, Clone)]
pub struct TransparentAddressBook {
    keys: BTreeMap<AccountId, UnifiedFullViewingKey>,
    discovery: TransparentAddressDiscovery,
    chains: BTreeMap<(AccountId, TransparentScope), Chain>,
    ids: HashMap<ReceiverKey, TransparentAddressId>,
}

fn child_index(count: u32) -> Result<NonHardenedChildIndex, BookError> {
    NonHardenedChildIndex::from_index(count).ok_or(BookError::IndexSpaceExhausted)
}

fn count_through(index: NonHardenedChildIndex) -> Result<u32, BookError> {
    index
        .index()
        .checked_add(1)
        .ok_or(BookError::IndexSpaceExhausted)
}

impl TransparentAddressBook {
    /// Derives every chain's `reserved` prefix and lookahead window.
    pub fn new(
        keys: impl IntoIterator<Item = (AccountId, UnifiedFullViewingKey)>,
        discovery: TransparentAddressDiscovery,
        reserved: impl IntoIterator<Item = TransparentAddressId>,
    ) -> Result<Self, BookError> {
        let mut book = Self {
            keys: keys.into_iter().collect(),
            discovery,
            chains: BTreeMap::new(),
            ids: HashMap::new(),
        };
        let accounts: Vec<AccountId> = book.keys.keys().copied().collect();
        for account in accounts {
            for scope in TransparentScope::ALL {
                book.chains.insert((account, scope), Chain::default());
            }
        }
        for id in reserved {
            book.reserve_through(id)?;
        }
        let _all_new = book.fill_windows()?;

        Ok(book)
    }

    /// Starts every chain of `account` with nothing reserved and derives its lookahead windows.
    pub fn add_account(
        &mut self,
        account: AccountId,
        key: UnifiedFullViewingKey,
    ) -> Result<NewlyWatched, BookError> {
        if self.keys.contains_key(&account) {
            return Err(BookError::AccountExists);
        }
        self.keys.insert(account, key);
        let mut newly_watched = NewlyWatched::default();
        for scope in TransparentScope::ALL {
            self.chains.insert((account, scope), Chain::default());
            newly_watched.append(self.fill_window(account, scope)?);
        }

        Ok(newly_watched)
    }

    #[must_use]
    pub fn discovery(&self) -> &TransparentAddressDiscovery {
        &self.discovery
    }

    /// Receivers of the chain handed out or found in use (= child index the next reservation takes).
    pub fn reserved_count(
        &self,
        account: AccountId,
        scope: TransparentScope,
    ) -> Result<u32, BookError> {
        let chain = self
            .chains
            .get(&(account, scope))
            .ok_or(BookError::UnknownAccount)?;

        Ok(chain.reserved)
    }

    #[must_use]
    pub fn id_of(&self, receiver: &TransparentReceiver) -> Option<TransparentAddressId> {
        self.ids.get(&ReceiverKey(*receiver)).copied()
    }

    #[must_use]
    pub fn receiver(&self, id: TransparentAddressId) -> Option<TransparentReceiver> {
        let chain = self.chains.get(&(id.account_id(), id.scope()))?;
        let position = usize::try_from(id.address_index().index()).ok()?;

        chain.receivers.get(position).copied()
    }

    /// Reserved prefix + lookahead window of every chain, in (account, scope, index) order.
    pub fn watched(&self) -> impl Iterator<Item = Entry> + '_ {
        self.entries(|chain| chain.receivers.len())
    }

    /// Receivers handed out or found in use, in (account, scope, index) order.
    pub fn reserved(&self) -> impl Iterator<Item = Entry> + '_ {
        self.entries(|chain| usize::try_from(chain.reserved).unwrap_or(usize::MAX))
    }

    /// Reserved receivers of the chain above its highest used one.
    pub fn unused_reserved(
        &self,
        account: AccountId,
        scope: TransparentScope,
    ) -> Result<u32, BookError> {
        let chain = self
            .chains
            .get(&(account, scope))
            .ok_or(BookError::UnknownAccount)?;

        Ok(chain.reserved - chain.used)
    }

    /// Reserves the chain's next receiver and moves its lookahead window.
    pub fn reserve_next(
        &mut self,
        account: AccountId,
        scope: TransparentScope,
    ) -> Result<Reserved, BookError> {
        let next = self
            .chains
            .get(&(account, scope))
            .ok_or(BookError::UnknownAccount)?
            .reserved;
        let id = TransparentAddressId::new(account, scope, child_index(next)?);
        self.reserve_through(id)?;
        let receiver = self.receiver(id).ok_or(BookError::NonContiguous)?;
        let newly_watched = self.fill_window(account, scope)?;

        Ok(Reserved {
            id,
            receiver,
            newly_watched,
        })
    }

    /// Returns `id` and every receiver above it in its chain to the lookahead window (used receivers stay reserved).
    pub fn release_from(&mut self, id: TransparentAddressId) -> Result<(), BookError> {
        let chain = self
            .chains
            .get_mut(&(id.account_id(), id.scope()))
            .ok_or(BookError::UnknownAccount)?;
        chain.reserved = chain
            .reserved
            .min(id.address_index().index())
            .max(chain.used);

        Ok(())
    }

    /// Marks `id` and every receiver below it in its chain used, and moves the chain's lookahead window.
    pub fn record_use(&mut self, id: TransparentAddressId) -> Result<NewlyWatched, BookError> {
        let used = count_through(id.address_index())?;
        self.reserve_through(id)?;
        let chain = self
            .chains
            .get_mut(&(id.account_id(), id.scope()))
            .ok_or(BookError::UnknownAccount)?;
        chain.used = chain.used.max(used);

        self.fill_window(id.account_id(), id.scope())
    }

    /// Replaces the discovery config and widens every searched chain's lookahead window to it
    /// (a narrower limit or an unsearched scope drops nothing).
    pub fn set_discovery(
        &mut self,
        discovery: TransparentAddressDiscovery,
    ) -> Result<NewlyWatched, BookError> {
        self.discovery = discovery;

        self.fill_windows()
    }

    fn entries(
        &self,
        count: impl Fn(&Chain) -> usize + 'static,
    ) -> impl Iterator<Item = Entry> + '_ {
        self.chains
            .iter()
            .flat_map(move |(&(account, scope), chain)| {
                (0u32..)
                    .zip(chain.receivers.iter().take(count(chain)))
                    .filter_map(move |(index, receiver)| {
                        let index = NonHardenedChildIndex::from_index(index)?;
                        Some((TransparentAddressId::new(account, scope, index), *receiver))
                    })
            })
    }

    fn reserve_through(&mut self, id: TransparentAddressId) -> Result<(), BookError> {
        let (account, scope) = (id.account_id(), id.scope());
        let reserved = count_through(id.address_index())?;
        let derived = self
            .chains
            .get(&(account, scope))
            .ok_or(BookError::UnknownAccount)?
            .receivers
            .len();
        let derived = u32::try_from(derived).map_err(|_| BookError::IndexSpaceExhausted)?;
        if derived < reserved {
            let ufvk = self.keys.get(&account).ok_or(BookError::UnknownAccount)?;
            let list = generate_address_list(
                &ufvk.to_unified_incoming_viewing_key(),
                Some(ufvk),
                TransparentKeyScope::from(scope),
                UnifiedAddressRequest::TRANSPARENT_ONLY,
                // derived < reserved → reserved >= 1
                child_index(derived)?..=child_index(reserved - 1)?,
                true,
            )
            .map_err(BookError::Derivation)?;
            let _reserved_not_lookahead = self.store(account, scope, list)?;
        }
        let chain = self
            .chains
            .get_mut(&(account, scope))
            .ok_or(BookError::UnknownAccount)?;
        chain.reserved = chain.reserved.max(reserved);

        Ok(())
    }

    fn fill_windows(&mut self) -> Result<NewlyWatched, BookError> {
        let chains: Vec<(AccountId, TransparentScope)> = self.chains.keys().copied().collect();
        let mut newly_watched = NewlyWatched::default();
        for (account, scope) in chains {
            newly_watched.append(self.fill_window(account, scope)?);
        }

        Ok(newly_watched)
    }

    fn fill_window(
        &mut self,
        account: AccountId,
        scope: TransparentScope,
    ) -> Result<NewlyWatched, BookError> {
        let ufvk = self
            .keys
            .get(&account)
            .ok_or(BookError::UnknownAccount)?
            .clone();
        if !self.discovery.searches(scope) {
            return Ok(NewlyWatched::default());
        }
        let Some(limits) = self.discovery.gap_limits() else {
            return Ok(NewlyWatched::default());
        };
        let mut window = WindowStore {
            book: self,
            newly_watched: Vec::new(),
        };
        // require_key = false: account without transparent key = empty chain
        generate_gap_addresses(
            &mut window,
            &limits,
            account,
            &ufvk.to_unified_incoming_viewing_key(),
            Some(&ufvk),
            TransparentKeyScope::from(scope),
            UnifiedAddressRequest::TRANSPARENT_ONLY,
            false,
        )?;

        Ok(NewlyWatched(window.newly_watched))
    }

    fn store(
        &mut self,
        account: AccountId,
        scope: TransparentScope,
        list: Vec<(Address, TransparentAddress, NonHardenedChildIndex)>,
    ) -> Result<Vec<Entry>, BookError> {
        let chain = self
            .chains
            .get_mut(&(account, scope))
            .ok_or(BookError::UnknownAccount)?;
        let mut stored = Vec::new();
        for (_unified, address, index) in list {
            let position =
                usize::try_from(index.index()).map_err(|_| BookError::IndexSpaceExhausted)?;
            if position < chain.receivers.len() {
                continue;
            }
            if position > chain.receivers.len() {
                return Err(BookError::NonContiguous);
            }
            let id = TransparentAddressId::new(account, scope, index);
            let receiver = TransparentReceiver::Legacy(address);
            chain.receivers.push(receiver);
            self.ids.insert(ReceiverKey(receiver), id);
            stored.push((id, receiver));
        }

        Ok(stored)
    }
}

// upstream `AddressStore` kept off the public type (its storage methods bypass the chain cursors)
struct WindowStore<'a> {
    book: &'a mut TransparentAddressBook,
    newly_watched: Vec<Entry>,
}

impl AddressStore for WindowStore<'_> {
    type Error = BookError;
    type AccountRef = AccountId;

    // every reserved index counts as used (dense prefix → window starts right past it)
    fn watch_window(
        &self,
        account_ref: AccountId,
        key_scope: TransparentKeyScope,
        size: NonZeroU32,
    ) -> Result<Option<Window<NonHardenedChildIndex>>, BookError> {
        let scope = TransparentScope::try_from(key_scope)?;
        let chain = self
            .book
            .chains
            .get(&(account_ref, scope))
            .ok_or(BookError::UnknownAccount)?;
        let reserved: BTreeSet<NonHardenedChildIndex> = (0..chain.reserved)
            .filter_map(NonHardenedChildIndex::from_index)
            .collect();

        Ok(Window::compute(&reserved, size))
    }

    fn store_address_range(
        &mut self,
        account_id: AccountId,
        key_scope: TransparentKeyScope,
        list: Vec<(Address, TransparentAddress, NonHardenedChildIndex)>,
    ) -> Result<(), BookError> {
        let scope = TransparentScope::try_from(key_scope)?;
        let mut stored = self.book.store(account_id, scope, list)?;
        self.newly_watched.append(&mut stored);

        Ok(())
    }

    // book holds no transactions: `NewlyWatched` hands the re-check to the caller
    fn reconcile_stored_addresses(
        &mut self,
        _account_id: AccountId,
        _key_scope: TransparentKeyScope,
        _added: &[(Address, TransparentAddress, NonHardenedChildIndex)],
    ) -> Result<ReconcileOutcome, BookError> {
        Ok(ReconcileOutcome::Unchanged)
    }
}

#[cfg(test)]
mod tests {
    use zcash_keys::keys::UnifiedSpendingKey;
    use zcash_protocol::consensus::MAIN_NETWORK;

    use super::*;
    use crate::config::TransparentAddressDiscoveryScopes;
    use crate::keys::transparent::derive_address;

    const ACCOUNT: AccountId = AccountId::ZERO;

    // every test but the first watches the external chain only, so a list of child indexes names its receivers
    fn external_only(gap_limit: u8) -> TransparentAddressDiscovery {
        TransparentAddressDiscovery {
            gap_limit,
            scopes: TransparentAddressDiscoveryScopes {
                external: true,
                internal: false,
                refund: false,
            },
        }
    }

    fn child_indexes(entries: impl IntoIterator<Item = Entry>) -> Vec<u32> {
        entries
            .into_iter()
            .map(|(id, _)| id.address_index().index())
            .collect()
    }

    /// Receiver the book watches under an id = address the wallet derives (and signs for) under that id.
    #[test]
    fn every_watched_receiver_is_the_address_the_wallet_derives_for_its_id() {
        let ufvk = UnifiedSpendingKey::from_seed(&MAIN_NETWORK, &[7; 32], ACCOUNT)
            .unwrap()
            .to_unified_full_viewing_key();
        let every_scope_two_ahead = TransparentAddressDiscovery {
            gap_limit: 2,
            scopes: TransparentAddressDiscoveryScopes::recovery(),
        };
        let book =
            TransparentAddressBook::new([(ACCOUNT, ufvk.clone())], every_scope_two_ahead, [])
                .unwrap();

        let watched_ids: Vec<(TransparentScope, u32)> = book
            .watched()
            .map(|(id, _)| (id.scope(), id.address_index().index()))
            .collect();
        assert_eq!(
            watched_ids,
            [
                (TransparentScope::External, 0),
                (TransparentScope::External, 1),
                (TransparentScope::Internal, 0),
                (TransparentScope::Internal, 1),
                (TransparentScope::Refund, 0),
                (TransparentScope::Refund, 1),
            ]
        );

        let account_pubkey = ufvk.p2pkh().unwrap();
        for (id, receiver) in book.watched() {
            let wallet_derived =
                derive_address(account_pubkey, id.scope(), id.address_index()).unwrap();
            assert_eq!(
                receiver,
                TransparentReceiver::Legacy(wallet_derived),
                "{id:?}"
            );
            assert_eq!(book.id_of(&receiver), Some(id));
            assert_eq!(book.receiver(id), Some(receiver));
        }
    }

    /// Watch set = reserved receivers + the next `gap limit` receivers, after every change to either.
    #[test]
    fn window_is_always_gap_limit_receivers_past_the_reserved_ones() {
        let ufvk = UnifiedSpendingKey::from_seed(&MAIN_NETWORK, &[7; 32], ACCOUNT)
            .unwrap()
            .to_unified_full_viewing_key();
        let mut book =
            TransparentAddressBook::new([(ACCOUNT, ufvk)], external_only(3), []).unwrap();
        assert_eq!(child_indexes(book.reserved()), [] as [u32; 0]);
        assert_eq!(child_indexes(book.watched()), [0, 1, 2]);

        // wallet hands out an address
        let handed_out = book
            .reserve_next(ACCOUNT, TransparentScope::External)
            .unwrap();
        assert_eq!(handed_out.id.address_index().index(), 0);
        assert_eq!(child_indexes(handed_out.newly_watched), [3]);
        assert_eq!(child_indexes(book.reserved()), [0]);
        assert_eq!(child_indexes(book.watched()), [0, 1, 2, 3]);

        // chain pays a receiver inside the window
        let paid = TransparentAddressId::new(
            ACCOUNT,
            TransparentScope::External,
            NonHardenedChildIndex::from_index(2).unwrap(),
        );
        let newly_watched = book.record_use(paid).unwrap();
        assert_eq!(child_indexes(newly_watched), [4, 5]);
        assert_eq!(child_indexes(book.reserved()), [0, 1, 2]);
        assert_eq!(child_indexes(book.watched()), [0, 1, 2, 3, 4, 5]);

        // gap limit 3 → 5
        let newly_watched = book.set_discovery(external_only(5)).unwrap();
        assert_eq!(child_indexes(newly_watched), [6, 7]);
        assert_eq!(child_indexes(book.reserved()), [0, 1, 2]);
        assert_eq!(child_indexes(book.watched()), [0, 1, 2, 3, 4, 5, 6, 7]);

        // gap limit 5 → 1 (receiver once watched is never dropped)
        let newly_watched = book.set_discovery(external_only(1)).unwrap();
        assert_eq!(child_indexes(newly_watched), [] as [u32; 0]);
        assert_eq!(child_indexes(book.watched()), [0, 1, 2, 3, 4, 5, 6, 7]);
    }

    /// Release gives back handed-out receivers nothing paid, for the next reservation to reuse.
    /// Receiver at or below one paid on chain stays reserved.
    #[test]
    fn release_returns_unpaid_receivers_and_keeps_paid_ones() {
        let ufvk = UnifiedSpendingKey::from_seed(&MAIN_NETWORK, &[7; 32], ACCOUNT)
            .unwrap()
            .to_unified_full_viewing_key();
        let mut book =
            TransparentAddressBook::new([(ACCOUNT, ufvk)], external_only(3), []).unwrap();
        for expected_index in 0..4 {
            let handed_out = book
                .reserve_next(ACCOUNT, TransparentScope::External)
                .unwrap();
            assert_eq!(handed_out.id.address_index().index(), expected_index);
        }
        let paid = TransparentAddressId::new(
            ACCOUNT,
            TransparentScope::External,
            NonHardenedChildIndex::from_index(1).unwrap(),
        );
        let _window_already_past_index_1 = book.record_use(paid).unwrap();
        assert_eq!(child_indexes(book.reserved()), [0, 1, 2, 3]);
        assert_eq!(child_indexes(book.watched()), [0, 1, 2, 3, 4, 5, 6]);

        // asks for everything from index 0 back: paid 1 (and 0 below it) stay
        let first_released = TransparentAddressId::new(
            ACCOUNT,
            TransparentScope::External,
            NonHardenedChildIndex::ZERO,
        );
        book.release_from(first_released).unwrap();
        assert_eq!(child_indexes(book.reserved()), [0, 1]);
        assert_eq!(
            child_indexes(book.watched()),
            [0, 1, 2, 3, 4, 5, 6],
            "released receivers stay watched"
        );

        let handed_out_again = book
            .reserve_next(ACCOUNT, TransparentScope::External)
            .unwrap();
        assert_eq!(handed_out_again.id.address_index().index(), 2);
        assert_eq!(
            child_indexes(handed_out_again.newly_watched),
            [] as [u32; 0]
        );
    }

    /// Account joins with one full window and nothing reserved, joins once, and must join before use.
    #[test]
    fn account_is_added_once_and_unknown_accounts_are_refused() {
        let ufvk = UnifiedSpendingKey::from_seed(&MAIN_NETWORK, &[7; 32], ACCOUNT)
            .unwrap()
            .to_unified_full_viewing_key();
        let mut book = TransparentAddressBook::new([], external_only(3), []).unwrap();
        let external_zero = TransparentAddressId::new(
            ACCOUNT,
            TransparentScope::External,
            NonHardenedChildIndex::ZERO,
        );

        assert!(matches!(
            book.reserve_next(ACCOUNT, TransparentScope::External),
            Err(BookError::UnknownAccount)
        ));
        assert!(matches!(
            book.record_use(external_zero),
            Err(BookError::UnknownAccount)
        ));
        assert!(matches!(
            book.release_from(external_zero),
            Err(BookError::UnknownAccount)
        ));

        let newly_watched = book.add_account(ACCOUNT, ufvk.clone()).unwrap();
        assert_eq!(child_indexes(newly_watched), [0, 1, 2]);
        assert_eq!(child_indexes(book.reserved()), [] as [u32; 0]);
        assert_eq!(child_indexes(book.watched()), [0, 1, 2]);

        assert!(matches!(
            book.add_account(ACCOUNT, ufvk),
            Err(BookError::AccountExists)
        ));
    }
}
