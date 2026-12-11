//! Transparent address book
//!
//! - Every transparent receiver the wallet watches, per (account, scope) chain: reserved prefix + lookahead window
//! - Derivation + window placement = upstream `gap_limits` (chain cursors = only arithmetic here)

use std::collections::{BTreeMap, HashMap};
use std::hash::{Hash, Hasher};

use zcash_keys::address::{Address, TransparentReceiver};
use zcash_keys::keys::transparent::gap_limits::{
    AddressStore, GapAddressesError, GapLimits, ReconcileOutcome, generate_address_list,
    generate_gap_addresses,
};
use zcash_keys::keys::transparent::{NonHardenedChildIndex, TransparentKeyScope};
use zcash_keys::keys::{AddressGenerationError, UnifiedAddressRequest, UnifiedFullViewingKey};
use zcash_transparent::address::TransparentAddress;
use zip32::AccountId;

use super::{TransparentAddressId, TransparentScope, UnsupportedTransparentKeyScope};
use crate::wallet::KeyIdInterface as _;

type Entry = (TransparentAddressId, TransparentReceiver);

#[derive(Debug, thiserror::Error)]
pub enum BookError {
    #[error("no viewing key held for the account")]
    UnknownAccount,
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
    limits: GapLimits,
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
        limits: GapLimits,
        reserved: impl IntoIterator<Item = TransparentAddressId>,
    ) -> Result<Self, BookError> {
        let mut book = Self {
            keys: keys.into_iter().collect(),
            limits,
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

    #[must_use]
    pub fn limits(&self) -> GapLimits {
        self.limits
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

    /// Replaces the gap limits and widens every chain's lookahead window to them (a narrower limit drops nothing).
    pub fn set_limits(&mut self, limits: GapLimits) -> Result<NewlyWatched, BookError> {
        self.limits = limits;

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
                child_index(derived)?..child_index(reserved)?,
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
        let limits = self.limits;
        let mut window = Window {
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
struct Window<'a> {
    book: &'a mut TransparentAddressBook,
    newly_watched: Vec<Entry>,
}

impl AddressStore for Window<'_> {
    type Error = BookError;
    type AccountRef = AccountId;

    // dense chain: first gap = first index past the reserved prefix, whatever the limit
    fn find_gap_start(
        &self,
        account_ref: AccountId,
        key_scope: TransparentKeyScope,
        _gap_limit: u32,
    ) -> Result<Option<NonHardenedChildIndex>, BookError> {
        let scope = TransparentScope::try_from(key_scope)?;
        let chain = self
            .book
            .chains
            .get(&(account_ref, scope))
            .ok_or(BookError::UnknownAccount)?;

        Ok(NonHardenedChildIndex::from_index(chain.reserved))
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
