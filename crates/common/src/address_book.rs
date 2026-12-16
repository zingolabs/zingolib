//! Transparent address book
//!
//! - Every transparent receiver the wallet watches, per (account, scope) hd_keychain: reserved prefix + lookahead window
//! - BIP 44 scopes: derivation + window placement = upstream `gap_limits` (hd_keychain cursors = only arithmetic here)
//! - `TransparentScope::PQExternal`: ZIP 333 key per index from the seed, ZIP 333 window in place of a gap limit

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::hash::{Hash, Hasher};
use std::num::NonZeroU32;
use std::ops::Range;
use std::sync::Arc;

use secrecy::SecretVec;
use zcash_keys::address::{Address, TransparentReceiver};
use zcash_keys::keys::transparent::gap_limits::{
    AddressStore, GapAddressesError, GapLimits, ReconcileOutcome, generate_address_list,
    generate_gap_addresses,
};
use zcash_keys::keys::transparent::pq::{
    PqDerivationError, PqKeyIndex, PqKeyOrigin, SeedPqSigner, pq_receiver,
};
use zcash_keys::keys::transparent::window::Window;
use zcash_keys::keys::transparent::{NonHardenedChildIndex, TransparentKeyScope};
use zcash_keys::keys::{AddressGenerationError, UnifiedAddressRequest, UnifiedFullViewingKey};
use zcash_protocol::consensus::NetworkType;
use zcash_transparent::address::TransparentAddress;
use zcash_transparent::bundle::pq::Scheme;
use zcash_transparent::bundle::pq::bonsai::{KeyMode, PublicKey};
use zip32::AccountId;

use crate::config::TransparentAddressDiscovery;
use crate::keys::transparent::{
    DerivationScheme, TransparentAddressId, TransparentScope, UnsupportedTransparentKeyScope,
};
use crate::wallet::KeyIdInterface;

type Entry = (TransparentAddressId, TransparentReceiver);

const PQ_WINDOWS_WATCHED: u32 = 10;

/// ZIP 333 window size of the external post-quantum scope (upstream default)
fn pq_window() -> u32 {
    GapLimits::default().pq_external().get()
}

fn pq_receivers_watched_ahead() -> Option<u32> {
    PQ_WINDOWS_WATCHED.checked_mul(pq_window())
}

fn pq_batch_end(settled: u32) -> Option<u32> {
    let batch = pq_receivers_watched_ahead()?;

    settled
        .checked_div(batch)?
        .checked_add(1)?
        .checked_mul(batch)
}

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
    #[error("no transparent address index left in the hd_keychain")]
    IndexSpaceExhausted,
    #[error("derived transparent address does not extend its hd_keychain")]
    NonContiguous,
    #[error("no seed held to derive post-quantum keys from")]
    NoPostQuantumKeySource,
    #[error("post-quantum key derivation failed. {0}")]
    PostQuantumDerivation(PqDerivationError),
    #[error("no new post-quantum receiver until a payment to an issued one settles")]
    PostQuantumWindowFull,
    #[error("issued post-quantum key index cannot be released")]
    PostQuantumIssued,
}

/// Seed-backed source of an account's ZIP 333 public keys.
#[derive(Debug, Clone)]
pub struct PqKeySource {
    network: NetworkType,
    signer: Arc<SeedPqSigner>,
}

impl PqKeySource {
    pub fn new(network: NetworkType, seed: SecretVec<u8>) -> Result<Self, PqDerivationError> {
        let signer = SeedPqSigner::new(seed)?;

        Ok(Self {
            network,
            signer: Arc::new(signer),
        })
    }

    /// ZIP 333 origin of the key behind `account`'s post-quantum receiver `index`.
    /// - scope = external, scheme = Bonsai (only values ZIP 333 lets a signer derive)
    /// - mode = regular (ZIP 333 default; one mode for every key of an account)
    fn origin(
        &self,
        account: AccountId,
        scope: zip32::Scope,
        index: NonHardenedChildIndex,
    ) -> Option<PqKeyOrigin> {
        let key_index = PqKeyIndex::from_u32(index.index())?;

        Some(PqKeyOrigin::zip333(
            self.network,
            account,
            scope,
            key_index,
            Scheme::BONSAI,
            KeyMode::Regular,
        ))
    }

    fn derive(
        &self,
        account: AccountId,
        scope: TransparentScope,
        indexes: Range<u32>,
    ) -> Result<Vec<DerivedPqReceiver>, BookError> {
        let DerivationScheme::Zip333(zip333_scope) = scope.scheme() else {
            return Err(BookError::UnsupportedScope);
        };

        indexes
            .map(|index| {
                let index = child_index(index)?;
                let origin = self
                    .origin(account, zip333_scope, index)
                    .ok_or(BookError::IndexSpaceExhausted)?;
                let public_key = self
                    .signer
                    .public_key(&origin)
                    .map_err(BookError::PostQuantumDerivation)?;

                Ok(DerivedPqReceiver {
                    id: TransparentAddressId::new(account, scope, index),
                    receiver: TransparentReceiver::PqP2sh(pq_receiver(&public_key)),
                    public_key,
                })
            })
            .collect()
    }
}

#[derive(Debug)]
struct DerivedPqReceiver {
    id: TransparentAddressId,
    receiver: TransparentReceiver,
    public_key: PublicKey,
}

#[must_use = "the receivers ahead are not watched until they are derived and stored"]
#[derive(Debug)]
pub struct PqWindowsAhead {
    source: PqKeySource,
    scope: TransparentScope,
    missing: Vec<(AccountId, Range<u32>)>,
}

impl PqWindowsAhead {
    pub fn derive(self) -> Result<DerivedPqReceivers, BookError> {
        let mut derived = Vec::new();
        for (account, indexes) in self.missing {
            derived.append(&mut self.source.derive(account, self.scope, indexes)?);
        }

        Ok(DerivedPqReceivers(derived))
    }
}

#[must_use = "derived receivers are not watched until the address book stores them"]
#[derive(Debug)]
pub struct DerivedPqReceivers(Vec<DerivedPqReceiver>);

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
struct HDKeyChain {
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

/// Receiver → id lookup over a set of the book's entries (what a scan matches outputs against).
#[derive(Debug, Clone, Default)]
pub struct ReceiverIds(HashMap<ReceiverKey, TransparentAddressId>);

impl ReceiverIds {
    #[must_use]
    pub fn get(&self, receiver: &TransparentReceiver) -> Option<TransparentAddressId> {
        self.0.get(&ReceiverKey(*receiver)).copied()
    }

    fn insert(&mut self, receiver: TransparentReceiver, id: TransparentAddressId) {
        self.0.insert(ReceiverKey(receiver), id);
    }
}

impl FromIterator<Entry> for ReceiverIds {
    fn from_iter<I: IntoIterator<Item = Entry>>(entries: I) -> Self {
        let mut ids = ReceiverIds::default();
        for (id, receiver) in entries {
            ids.insert(receiver, id);
        }

        ids
    }
}

/// Watch set and reservation state of the wallet's transparent receivers.
#[derive(Debug, Clone)]
pub struct TransparentAddressBook {
    keys: BTreeMap<AccountId, UnifiedFullViewingKey>,
    pq_key_source: Option<PqKeySource>,
    discovery: TransparentAddressDiscovery,
    hd_keychains: BTreeMap<(AccountId, TransparentScope), HDKeyChain>,
    ids: ReceiverIds,
    pq_public_keys: BTreeMap<TransparentAddressId, PublicKey>,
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
    /// Derives every hd_keychain's `reserved` prefix and lookahead window.
    /// `pq_key_source` = `None` for a wallet without its seed or on Mainnet: post-quantum hd_keychains stay empty.
    pub fn new(
        keys: impl IntoIterator<Item = (AccountId, UnifiedFullViewingKey)>,
        pq_key_source: Option<PqKeySource>,
        discovery: TransparentAddressDiscovery,
        reserved: impl IntoIterator<Item = TransparentAddressId>,
    ) -> Result<Self, BookError> {
        let mut book = Self {
            keys: keys.into_iter().collect(),
            pq_key_source,
            discovery,
            hd_keychains: BTreeMap::new(),
            ids: ReceiverIds::default(),
            pq_public_keys: BTreeMap::new(),
        };
        let accounts: Vec<AccountId> = book.keys.keys().copied().collect();
        for account in accounts {
            for scope in TransparentScope::ALL {
                book.hd_keychains
                    .insert((account, scope), HDKeyChain::default());
            }
        }
        for id in reserved {
            book.reserve_through(id)?;
        }
        let _all_new = book.fill_windows()?;

        Ok(book)
    }

    /// Starts every hd_keychain of `account` with nothing reserved and derives its lookahead windows.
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
            self.hd_keychains
                .insert((account, scope), HDKeyChain::default());
            newly_watched.append(self.fill_window(account, scope)?);
        }

        Ok(newly_watched)
    }

    /// Receivers of the hd_keychain handed out or found in use (= child index the next reservation takes).
    pub fn reserved_count(
        &self,
        account: AccountId,
        scope: TransparentScope,
    ) -> Result<u32, BookError> {
        let hd_keychain = self
            .hd_keychains
            .get(&(account, scope))
            .ok_or(BookError::UnknownAccount)?;

        Ok(hd_keychain.reserved)
    }

    #[must_use]
    pub fn id_of(&self, receiver: &TransparentReceiver) -> Option<TransparentAddressId> {
        self.ids.get(receiver)
    }

    /// ZIP 333 origin and public key behind a post-quantum receiver (what a signer registers to spend from it).
    #[must_use]
    pub fn pq_signing_key(&self, id: TransparentAddressId) -> Option<(PqKeyOrigin, PublicKey)> {
        let public_key = *self.pq_public_keys.get(&id)?;
        let DerivationScheme::Zip333(zip333_scope) = id.scope().scheme() else {
            return None;
        };
        let origin = self.pq_key_source.as_ref()?.origin(
            id.account_id(),
            zip333_scope,
            id.address_index(),
        )?;

        Some((origin, public_key))
    }

    #[must_use]
    pub fn receiver(&self, id: TransparentAddressId) -> Option<TransparentReceiver> {
        let hd_keychain = self.hd_keychains.get(&(id.account_id(), id.scope()))?;
        let position = usize::try_from(id.address_index().index()).ok()?;

        hd_keychain.receivers.get(position).copied()
    }

    /// Reserved prefix + lookahead window of every hd_keychain, in (account, scope, index) order.
    pub fn watched(&self) -> impl Iterator<Item = Entry> + '_ {
        self.entries(|hd_keychain| hd_keychain.receivers.len())
    }

    /// Receivers handed out or found in use, in (account, scope, index) order.
    pub fn reserved(&self) -> impl Iterator<Item = Entry> + '_ {
        self.entries(|hd_keychain| usize::try_from(hd_keychain.reserved).unwrap_or(usize::MAX))
    }

    /// Reserved receivers of the hd_keychain above its highest used one.
    pub fn unused_reserved(
        &self,
        account: AccountId,
        scope: TransparentScope,
    ) -> Result<u32, BookError> {
        let hd_keychain = self
            .hd_keychains
            .get(&(account, scope))
            .ok_or(BookError::UnknownAccount)?;

        Ok(hd_keychain.reserved - hd_keychain.used)
    }

    /// Reserves the hd_keychain's next receiver and moves its lookahead window.
    /// Post-quantum hd_keychain: refused at the ZIP 333 window end (`PostQuantumWindowFull`).
    pub fn reserve_next(
        &mut self,
        account: AccountId,
        scope: TransparentScope,
    ) -> Result<Reserved, BookError> {
        let hd_keychain = self
            .hd_keychains
            .get(&(account, scope))
            .ok_or(BookError::UnknownAccount)?;
        let next = hd_keychain.reserved;
        if matches!(scope.scheme(), DerivationScheme::Zip333(_)) {
            if self.pq_key_source.is_none() {
                return Err(BookError::NoPostQuantumKeySource);
            }
            let window_end = hd_keychain
                .used
                .checked_add(pq_window())
                .ok_or(BookError::IndexSpaceExhausted)?;
            if next >= window_end {
                return Err(BookError::PostQuantumWindowFull);
            }
        }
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

    /// Returns `id` and every receiver above it in its hd_keychain to the lookahead window (used receivers stay reserved).
    pub fn release_from(&mut self, id: TransparentAddressId) -> Result<(), BookError> {
        // ZIP 333: record of an issued key index survives
        if matches!(id.scope().scheme(), DerivationScheme::Zip333(_)) {
            return Err(BookError::PostQuantumIssued);
        }
        let hd_keychain = self
            .hd_keychains
            .get_mut(&(id.account_id(), id.scope()))
            .ok_or(BookError::UnknownAccount)?;
        hd_keychain.reserved = hd_keychain
            .reserved
            .min(id.address_index().index())
            .max(hd_keychain.used);

        Ok(())
    }

    /// Marks `id` and every receiver below it in its hd_keychain used, and moves the hd_keychain's lookahead window.
    /// Post-quantum hd_keychain: marks `id` issued only (its window moves at `record_settled`).
    pub fn record_use(&mut self, id: TransparentAddressId) -> Result<NewlyWatched, BookError> {
        let used = count_through(id.address_index())?;
        self.reserve_through(id)?;
        if matches!(id.scope().scheme(), DerivationScheme::Zip333(_)) {
            return Ok(NewlyWatched::default());
        }
        let hd_keychain = self
            .hd_keychains
            .get_mut(&(id.account_id(), id.scope()))
            .ok_or(BookError::UnknownAccount)?;
        hd_keychain.used = hd_keychain.used.max(used);

        self.fill_window(id.account_id(), id.scope())
    }

    /// Moves a post-quantum hd_keychain's ZIP 333 window past `id`, paid with `SETTLEMENT_DEPTH` confirmations.
    /// BIP 44 hd_keychains: nothing to do (their window moved at `record_use`).
    pub fn record_settled(&mut self, id: TransparentAddressId) -> Result<NewlyWatched, BookError> {
        if matches!(id.scope().scheme(), DerivationScheme::Bip44(_)) {
            return Ok(NewlyWatched::default());
        }
        let settled = count_through(id.address_index())?;
        self.reserve_through(id)?;
        let hd_keychain = self
            .hd_keychains
            .get_mut(&(id.account_id(), id.scope()))
            .ok_or(BookError::UnknownAccount)?;
        hd_keychain.used = hd_keychain.used.max(settled);

        self.fill_window(id.account_id(), id.scope())
    }

    pub fn pq_windows_ahead(&self) -> Result<Option<PqWindowsAhead>, BookError> {
        let Some(source) = &self.pq_key_source else {
            return Ok(None);
        };
        let scope = TransparentScope::PQExternal;
        let mut missing = Vec::new();
        for account in self.keys.keys().copied() {
            let hd_keychain = self
                .hd_keychains
                .get(&(account, scope))
                .ok_or(BookError::UnknownAccount)?;
            let derived = u32::try_from(hd_keychain.receivers.len())
                .map_err(|_| BookError::IndexSpaceExhausted)?;
            let watched_end = pq_receivers_watched_ahead()
                .and_then(|ahead| hd_keychain.used.checked_add(ahead))
                .ok_or(BookError::IndexSpaceExhausted)?;
            if derived < watched_end {
                missing.push((account, derived..watched_end));
            }
        }
        if missing.is_empty() {
            return Ok(None);
        }

        Ok(Some(PqWindowsAhead {
            source: source.clone(),
            scope,
            missing,
        }))
    }

    /// - Adds each derived receiver that extends its hd_keychain to the watch set.
    pub fn watch_derived(&mut self, derived: DerivedPqReceivers) -> Result<(), BookError> {
        let _watched_by_the_next_scan_task = self.store_pq_receivers(derived.0)?;

        Ok(())
    }

    #[must_use]
    pub fn settling_opens_a_pq_batch(&self, id: TransparentAddressId) -> bool {
        id.scope() == TransparentScope::PQExternal
            && self
                .hd_keychains
                .get(&(id.account_id(), id.scope()))
                .is_some_and(|hd_keychain| {
                    count_through(id.address_index()).is_ok_and(|settled| {
                        pq_batch_end(settled.max(hd_keychain.used)) > pq_batch_end(hd_keychain.used)
                    })
                })
    }

    /// Replaces the discovery config and widens every searched hd_keychain's lookahead window to it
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
        count: impl Fn(&HDKeyChain) -> usize + 'static,
    ) -> impl Iterator<Item = Entry> + '_ {
        self.hd_keychains
            .iter()
            .flat_map(move |(&(account, scope), hd_keychain)| {
                (0u32..)
                    .zip(hd_keychain.receivers.iter().take(count(hd_keychain)))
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
            .hd_keychains
            .get(&(account, scope))
            .ok_or(BookError::UnknownAccount)?
            .receivers
            .len();
        let derived = u32::try_from(derived).map_err(|_| BookError::IndexSpaceExhausted)?;
        match scope.scheme() {
            _ if derived >= reserved => {}
            DerivationScheme::Zip333(_) => {
                let _reserved_not_window =
                    self.derive_pq_receivers(account, scope, derived..reserved)?;
            }
            DerivationScheme::Bip44(key_scope) => {
                let ufvk = self.keys.get(&account).ok_or(BookError::UnknownAccount)?;
                let list = generate_address_list(
                    &ufvk.to_unified_incoming_viewing_key(),
                    Some(ufvk),
                    key_scope,
                    UnifiedAddressRequest::TRANSPARENT_ONLY,
                    // derived < reserved → reserved >= 1
                    child_index(derived)?..=child_index(reserved - 1)?,
                    true,
                )
                .map_err(BookError::Derivation)?;
                let _reserved_not_lookahead = self.store(account, scope, list)?;
            }
        }
        let hd_keychain = self
            .hd_keychains
            .get_mut(&(account, scope))
            .ok_or(BookError::UnknownAccount)?;
        hd_keychain.reserved = hd_keychain.reserved.max(reserved);

        Ok(())
    }

    fn fill_windows(&mut self) -> Result<NewlyWatched, BookError> {
        let hd_keychains: Vec<(AccountId, TransparentScope)> =
            self.hd_keychains.keys().copied().collect();
        let mut newly_watched = NewlyWatched::default();
        for (account, scope) in hd_keychains {
            newly_watched.append(self.fill_window(account, scope)?);
        }

        Ok(newly_watched)
    }

    fn derive_pq_receivers(
        &mut self,
        account: AccountId,
        scope: TransparentScope,
        indexes: Range<u32>,
    ) -> Result<Vec<Entry>, BookError> {
        let derived = self
            .pq_key_source
            .as_ref()
            .ok_or(BookError::NoPostQuantumKeySource)?
            .derive(account, scope, indexes)?;

        self.store_pq_receivers(derived)
    }

    fn store_pq_receivers(
        &mut self,
        derived: Vec<DerivedPqReceiver>,
    ) -> Result<Vec<Entry>, BookError> {
        let mut stored = Vec::new();
        for DerivedPqReceiver {
            id,
            receiver,
            public_key,
        } in derived
        {
            let position = usize::try_from(id.address_index().index())
                .map_err(|_| BookError::IndexSpaceExhausted)?;
            let hd_keychain = self
                .hd_keychains
                .get_mut(&(id.account_id(), id.scope()))
                .ok_or(BookError::UnknownAccount)?;
            if position < hd_keychain.receivers.len() {
                continue;
            }
            if position > hd_keychain.receivers.len() {
                return Err(BookError::NonContiguous);
            }
            hd_keychain.receivers.push(receiver);
            self.ids.insert(receiver, id);
            self.pq_public_keys.insert(id, public_key);
            stored.push((id, receiver));
        }

        Ok(stored)
    }

    /// Derives the post-quantum hd_keychain of `account` up to its ZIP 333 window end.
    /// start = one past the highest settled index (wallet finds no payment at or past its window end)
    fn fill_pq_window(
        &mut self,
        account: AccountId,
        scope: TransparentScope,
    ) -> Result<NewlyWatched, BookError> {
        if self.pq_key_source.is_none() {
            return Ok(NewlyWatched::default());
        }
        let hd_keychain = self
            .hd_keychains
            .get(&(account, scope))
            .ok_or(BookError::UnknownAccount)?;
        let derived = u32::try_from(hd_keychain.receivers.len())
            .map_err(|_| BookError::IndexSpaceExhausted)?;
        let window_end = hd_keychain
            .used
            .checked_add(pq_window())
            .ok_or(BookError::IndexSpaceExhausted)?;
        let newly_watched = self.derive_pq_receivers(account, scope, derived..window_end)?;

        Ok(NewlyWatched(newly_watched))
    }

    fn fill_window(
        &mut self,
        account: AccountId,
        scope: TransparentScope,
    ) -> Result<NewlyWatched, BookError> {
        let key_scope = match scope.scheme() {
            DerivationScheme::Bip44(key_scope) => key_scope,
            DerivationScheme::Zip333(zip32::Scope::External) => {
                return self.fill_pq_window(account, scope);
            }
            DerivationScheme::Zip333(zip32::Scope::Internal) => {
                return Ok(NewlyWatched::default());
            }
        };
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
        // require_key = false: account without transparent key = empty hd_keychain
        generate_gap_addresses(
            &mut window,
            &limits,
            account,
            &ufvk.to_unified_incoming_viewing_key(),
            Some(&ufvk),
            key_scope,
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
        let hd_keychain = self
            .hd_keychains
            .get_mut(&(account, scope))
            .ok_or(BookError::UnknownAccount)?;
        let mut stored = Vec::new();
        for (_unified, address, index) in list {
            let position =
                usize::try_from(index.index()).map_err(|_| BookError::IndexSpaceExhausted)?;
            if position < hd_keychain.receivers.len() {
                continue;
            }
            if position > hd_keychain.receivers.len() {
                return Err(BookError::NonContiguous);
            }
            let id = TransparentAddressId::new(account, scope, index);
            let receiver = TransparentReceiver::Legacy(address);
            hd_keychain.receivers.push(receiver);
            self.ids.insert(receiver, id);
            stored.push((id, receiver));
        }

        Ok(stored)
    }
}

// upstream `AddressStore` kept off the public type (its storage methods bypass the hd_keychain cursors)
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
        let hd_keychain = self
            .book
            .hd_keychains
            .get(&(account_ref, scope))
            .ok_or(BookError::UnknownAccount)?;
        let reserved: BTreeSet<NonHardenedChildIndex> = (0..hd_keychain.reserved)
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
    use zcash_address::unified::PqP2shReceiver;
    use zcash_keys::keys::UnifiedSpendingKey;
    use zcash_protocol::consensus::{MAIN_NETWORK, TEST_NETWORK};

    use super::*;
    use crate::config::TransparentAddressDiscoveryScopes;
    use crate::keys::transparent::derive_address;

    const ACCOUNT: AccountId = AccountId::ZERO;

    // every test but the first watches the external hd_keychain only, so a list of child indexes names its receivers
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
            TransparentAddressBook::new([(ACCOUNT, ufvk.clone())], None, every_scope_two_ahead, [])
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
                (TransparentScope::SingleUse, 0),
                (TransparentScope::SingleUse, 1),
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
            TransparentAddressBook::new([(ACCOUNT, ufvk)], None, external_only(3), []).unwrap();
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
            TransparentAddressBook::new([(ACCOUNT, ufvk)], None, external_only(3), []).unwrap();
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
        let mut book = TransparentAddressBook::new([], None, external_only(3), []).unwrap();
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

    /// Post-quantum receiver 0 = ZIP 333 receiver of the key at
    /// (Testnet, account 0, external scope, key index 0, Bonsai, regular mode).
    #[test]
    fn post_quantum_receiver_is_the_zip_333_receiver_of_its_key_index() {
        let ufvk = UnifiedSpendingKey::from_seed(&TEST_NETWORK, &[7; 32], ACCOUNT)
            .unwrap()
            .to_unified_full_viewing_key();
        let key_source = PqKeySource::new(NetworkType::Test, SecretVec::new(vec![7; 32])).unwrap();
        let book =
            TransparentAddressBook::new([(ACCOUNT, ufvk)], Some(key_source), external_only(0), [])
                .unwrap();
        let post_quantum_zero = TransparentAddressId::new(
            ACCOUNT,
            TransparentScope::PQExternal,
            NonHardenedChildIndex::ZERO,
        );

        // public key = upstream's known answer for that origin and the seed [7; 32]
        let (origin, public_key) = book.pq_signing_key(post_quantum_zero).unwrap();
        assert_eq!(
            hex::encode(public_key.as_bytes()),
            "ef3e3559baaf7d7f467a4d469b909641e26581520fd3c34698adb77e588eead54f7ebba53fcbe063"
        );
        let zip_333_origin = PqKeyOrigin::zip333(
            NetworkType::Test,
            ACCOUNT,
            zip32::Scope::External,
            PqKeyIndex::ZERO,
            Scheme::BONSAI,
            KeyMode::Regular,
        );
        assert_eq!(origin, zip_333_origin);

        // ZIP 273 single-key body = push of the 40 byte key, then OP_CHECKPQSIG
        let mut single_key_body = vec![0x28];
        single_key_body.extend_from_slice(public_key.as_bytes());
        single_key_body.push(0xba);
        // ZIP 273 format 0 commitment
        let commitment = blake2b_simd::Params::new()
            .hash_length(32)
            .personal(b"ZcashIP273Script")
            .hash(&single_key_body);
        // ZIP 333 receiver data = scheme byte (1 = Bonsai), then the commitment
        let mut receiver_data = [0u8; 33];
        receiver_data[0] = 1;
        receiver_data[1..].copy_from_slice(commitment.as_bytes());
        let zip_333_receiver =
            TransparentReceiver::PqP2sh(PqP2shReceiver::from_bytes(receiver_data));

        assert_eq!(book.receiver(post_quantum_zero), Some(zip_333_receiver));
        assert_eq!(book.id_of(&zip_333_receiver), Some(post_quantum_zero));
    }

    /// ZIP 333 window (W = 1): one key index past the settled ones is watched and may be issued.
    /// Payment that has not settled moves nothing.
    #[test]
    fn post_quantum_window_moves_only_when_a_payment_settles() {
        let ufvk = UnifiedSpendingKey::from_seed(&TEST_NETWORK, &[7; 32], ACCOUNT)
            .unwrap()
            .to_unified_full_viewing_key();
        let key_source = PqKeySource::new(NetworkType::Test, SecretVec::new(vec![7; 32])).unwrap();
        let mut book =
            TransparentAddressBook::new([(ACCOUNT, ufvk)], Some(key_source), external_only(0), [])
                .unwrap();
        let post_quantum_zero = TransparentAddressId::new(
            ACCOUNT,
            TransparentScope::PQExternal,
            NonHardenedChildIndex::ZERO,
        );
        assert_eq!(child_indexes(book.reserved()), [] as [u32; 0]);
        assert_eq!(child_indexes(book.watched()), [0]);

        // wallet issues the only key index in the window
        let issued = book
            .reserve_next(ACCOUNT, TransparentScope::PQExternal)
            .unwrap();
        assert_eq!(issued.id, post_quantum_zero);
        assert_eq!(child_indexes(book.reserved()), [0]);
        assert_eq!(child_indexes(book.watched()), [0]);
        assert!(matches!(
            book.reserve_next(ACCOUNT, TransparentScope::PQExternal),
            Err(BookError::PostQuantumWindowFull)
        ));

        // payment to index 0 is mined, not yet settled
        let newly_watched = book.record_use(post_quantum_zero).unwrap();
        assert_eq!(child_indexes(newly_watched), [] as [u32; 0]);
        assert_eq!(child_indexes(book.watched()), [0]);
        assert!(matches!(
            book.reserve_next(ACCOUNT, TransparentScope::PQExternal),
            Err(BookError::PostQuantumWindowFull)
        ));

        // payment to index 0 settles
        let newly_watched = book.record_settled(post_quantum_zero).unwrap();
        assert_eq!(child_indexes(newly_watched), [1]);
        assert_eq!(child_indexes(book.reserved()), [0]);
        assert_eq!(child_indexes(book.watched()), [0, 1]);
        let issued = book
            .reserve_next(ACCOUNT, TransparentScope::PQExternal)
            .unwrap();
        assert_eq!(issued.id.address_index().index(), 1);

        // issued key index is never given back
        assert!(matches!(
            book.release_from(post_quantum_zero),
            Err(BookError::PostQuantumIssued)
        ));
        assert_eq!(child_indexes(book.reserved()), [0, 1]);
    }

    fn watch_pq_windows_ahead(book: &mut TransparentAddressBook) -> Result<(), BookError> {
        let Some(windows_ahead) = book.pq_windows_ahead()? else {
            return Ok(());
        };

        book.watch_derived(windows_ahead.derive()?)
    }

    #[test]
    fn receivers_derived_apart_from_the_book_extend_a_book_that_grew_meanwhile() {
        let ufvk = UnifiedSpendingKey::from_seed(&TEST_NETWORK, &[7; 32], ACCOUNT)
            .expect("a 32-byte seed derives the spending key of account zero")
            .to_unified_full_viewing_key();
        let key_source = PqKeySource::new(NetworkType::Test, SecretVec::new(vec![7; 32]))
            .expect("a 32-byte seed is a valid key source");
        let mut book =
            TransparentAddressBook::new([(ACCOUNT, ufvk)], Some(key_source), external_only(0), [])
                .expect("a viewing key derived from a valid seed derives its receivers");
        let watched_ahead = PQ_WINDOWS_WATCHED * pq_window();

        let derived = book
            .pq_windows_ahead()
            .expect("the index space holds the windows after index zero")
            .expect("a new book watches one window")
            .derive()
            .expect("the key source derives each index of the plan");
        let settled_meanwhile = book
            .record_settled(TransparentAddressId::new(
                ACCOUNT,
                TransparentScope::PQExternal,
                NonHardenedChildIndex::ZERO,
            ))
            .expect("the book holds the post-quantum receivers of account zero");
        assert_eq!(child_indexes(settled_meanwhile), [1]);
        book.watch_derived(derived)
            .expect("the derived receivers start at or below the end of the hd_keychain");

        assert!(
            child_indexes(book.watched())
                .into_iter()
                .eq(0..watched_ahead)
        );
        watch_pq_windows_ahead(&mut book)
            .expect("the index space holds the windows after index one");
        assert!(
            child_indexes(book.watched())
                .into_iter()
                .eq(0..=watched_ahead)
        );
        assert!(
            book.pq_windows_ahead()
                .expect("the index space holds the windows after index one")
                .is_none()
        );
    }

    #[test]
    fn every_batch_is_watched_whole_while_it_is_open() {
        let watched_ahead = PQ_WINDOWS_WATCHED * pq_window();
        for settled in 0..=2 * watched_ahead {
            let batch_end = pq_batch_end(settled)
                .expect("a few settled receivers leave room for the batch after them");
            assert!(settled < batch_end && batch_end <= settled + watched_ahead);
        }
    }

    #[test]
    fn receivers_watched_ahead_are_not_issued() {
        let ufvk = UnifiedSpendingKey::from_seed(&TEST_NETWORK, &[7; 32], ACCOUNT)
            .expect("a 32-byte seed derives the spending key of account zero")
            .to_unified_full_viewing_key();
        let key_source = PqKeySource::new(NetworkType::Test, SecretVec::new(vec![7; 32]))
            .expect("a 32-byte seed is a valid key source");
        let mut book =
            TransparentAddressBook::new([(ACCOUNT, ufvk)], Some(key_source), external_only(0), [])
                .expect("a viewing key derived from a valid seed derives its receivers");
        let post_quantum_zero = TransparentAddressId::new(
            ACCOUNT,
            TransparentScope::PQExternal,
            NonHardenedChildIndex::ZERO,
        );
        let watched_ahead = PQ_WINDOWS_WATCHED * pq_window();

        watch_pq_windows_ahead(&mut book)
            .expect("the index space holds the windows after index zero");
        assert!(
            child_indexes(book.watched())
                .into_iter()
                .eq(0..watched_ahead)
        );
        book.reserve_next(ACCOUNT, TransparentScope::PQExternal)
            .expect("index zero is inside the first window");
        assert!(matches!(
            book.reserve_next(ACCOUNT, TransparentScope::PQExternal),
            Err(BookError::PostQuantumWindowFull)
        ));

        let _already_watched = book
            .record_settled(post_quantum_zero)
            .expect("the book holds the post-quantum receivers of account zero");
        watch_pq_windows_ahead(&mut book)
            .expect("the index space holds the windows after index one");
        assert!(
            child_indexes(book.watched())
                .into_iter()
                .eq(0..=watched_ahead)
        );
    }

    #[test]
    fn post_quantum_keys_need_a_seed() {
        let ufvk = UnifiedSpendingKey::from_seed(&TEST_NETWORK, &[7; 32], ACCOUNT)
            .unwrap()
            .to_unified_full_viewing_key();

        let mut seedless_book =
            TransparentAddressBook::new([(ACCOUNT, ufvk)], None, external_only(0), [])
                .expect("a viewing key derived from a valid seed derives its receivers");
        assert_eq!(child_indexes(seedless_book.watched()), [] as [u32; 0]);
        assert!(matches!(
            seedless_book.reserve_next(ACCOUNT, TransparentScope::PQExternal),
            Err(BookError::NoPostQuantumKeySource)
        ));
    }
}
