use pepper_sync::keys::transparent::TransparentAddressId;
use zip32::{AccountId, DiversifierIndex, Scope};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OwnedReceivers {
    pub orchard: Option<(AccountId, Scope, DiversifierIndex)>,
    pub sapling: Option<(AccountId, DiversifierIndex)>,
    pub transparent: Option<TransparentAddressId>,
}

impl OwnedReceivers {
    fn count(&self) -> usize {
        [
            self.orchard.is_some(),
            self.sapling.is_some(),
            self.transparent.is_some(),
        ]
        .into_iter()
        .filter(|&owned| owned)
        .count()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnifiedAddressOwnership {
    Mine(OwnedReceivers),
    Mixed(OwnedReceivers),
    NotMine,
}

impl UnifiedAddressOwnership {
    pub(super) fn of(receivers_held: usize, owned: OwnedReceivers) -> Self {
        match owned.count() {
            0 => Self::NotMine,
            owned_count if owned_count == receivers_held => Self::Mine(owned),
            _ => Self::Mixed(owned),
        }
    }
}

#[cfg(test)]
mod tests {
    use zcash_address::ZcashAddress;
    use zcash_address::unified::{self, Container, Encoding};
    use zcash_keys::address::UnifiedAddress;
    use zcash_keys::keys::transparent::{AccountPubKey, NonHardenedChildIndex};
    use zcash_protocol::consensus::Parameters;
    use zcash_transparent::address::TransparentAddress;
    use zip32::AccountId;
    use zl_common::keys::transparent::{TransparentScope, derive_address};

    use crate::config::ChainType;
    use crate::testutils::synthetic_wallet::SyntheticWalletBuilder;
    use crate::testutils::test_vectors::seeds;
    use crate::wallet::LightWallet;
    use crate::wallet::keys::AddressOwnership;
    use crate::wallet::keys::unified::ReceiverSelection;

    const CHAIN: ChainType = ChainType::DEFAULT_REGTEST;
    const MY_OTHER_ACCOUNT: AccountId = AccountId::const_from_u32(1);

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Owner {
        Nobody,
        Me,
        MyOtherAccount,
        OtherWallet,
    }

    const OWNERS: [Owner; 4] = [
        Owner::Nobody,
        Owner::Me,
        Owner::MyOtherAccount,
        Owner::OtherWallet,
    ];

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    struct Blend {
        orchard: Owner,
        sapling: Owner,
        transparent: Owner,
    }

    impl Blend {
        fn every() -> impl Iterator<Item = Self> {
            OWNERS.into_iter().flat_map(|orchard| {
                OWNERS.into_iter().flat_map(move |sapling| {
                    OWNERS.into_iter().map(move |transparent| Self {
                        orchard,
                        sapling,
                        transparent,
                    })
                })
            })
        }

        fn holds(self, owner: Owner) -> bool {
            [self.orchard, self.sapling, self.transparent].contains(&owner)
        }

        fn holds_a_shielded_receiver(self) -> bool {
            self.orchard != Owner::Nobody || self.sapling != Owner::Nobody
        }
    }

    struct Receivers {
        shielded: UnifiedAddress,
        transparent: TransparentAddress,
    }

    struct Cast {
        wallet: LightWallet,
        mine: Receivers,
        my_other: Receivers,
        other_wallets: Receivers,
    }

    fn receivers_of(wallet: &mut LightWallet, account: AccountId) -> Receivers {
        let (_address_id, shielded) = wallet
            .generate_unified_address(ReceiverSelection::all_shielded(), account)
            .expect("a seeded wallet derives shielded receivers for its accounts");
        let (_address_id, transparent) = wallet
            .generate_transparent_address(account, false)
            .expect("a seeded wallet derives transparent receivers for its accounts");
        Receivers {
            shielded,
            transparent,
        }
    }

    impl Cast {
        fn new() -> Self {
            let mut wallet = SyntheticWalletBuilder::new(seeds::HOSPITAL_MUSEUM_SEED).build();
            wallet
                .create_new_account()
                .expect("a seeded wallet derives a second account");
            let mut other_wallet = SyntheticWalletBuilder::new(seeds::ABANDON_ART_SEED).build();

            Self {
                mine: receivers_of(&mut wallet, AccountId::ZERO),
                my_other: receivers_of(&mut wallet, MY_OTHER_ACCOUNT),
                other_wallets: receivers_of(&mut other_wallet, AccountId::ZERO),
                wallet,
            }
        }

        fn receivers(&self, owner: Owner) -> Option<&Receivers> {
            match owner {
                Owner::Nobody => None,
                Owner::Me => Some(&self.mine),
                Owner::MyOtherAccount => Some(&self.my_other),
                Owner::OtherWallet => Some(&self.other_wallets),
            }
        }

        fn address(&self, blend: Blend) -> Option<UnifiedAddress> {
            UnifiedAddress::from_receivers(
                self.receivers(blend.orchard)
                    .and_then(|receivers| receivers.shielded.orchard().copied()),
                self.receivers(blend.sapling)
                    .and_then(|receivers| receivers.shielded.sapling().copied()),
                self.receivers(blend.transparent)
                    .map(|receivers| receivers.transparent),
                None,
                None,
            )
        }

        fn ownership(&self, encoded: &str) -> Option<AddressOwnership> {
            let address = ZcashAddress::try_from_encoded(encoded)
                .expect("the tests encode the addresses they check");
            self.wallet
                .address_ownership(&address)
                .expect("the wallet decodes an address of its own chain")
        }

        fn blends_reported_as_mine(&self, chosen: impl Fn(Blend) -> bool) -> Vec<Blend> {
            Blend::every()
                .filter(|&blend| chosen(blend))
                .filter(|&blend| {
                    self.address(blend)
                        .is_some_and(|address| self.ownership(&address.encode(&CHAIN)).is_some())
                })
                .collect()
        }

        fn possible_blends(&self, chosen: impl Fn(Blend) -> bool) -> Vec<Blend> {
            Blend::every()
                .filter(|&blend| chosen(blend) && self.address(blend).is_some())
                .collect()
        }
    }

    #[test]
    fn another_wallets_orchard_receiver_beside_my_sapling_receiver_is_not_mine() {
        let two_wallets = Blend {
            orchard: Owner::OtherWallet,
            sapling: Owner::Me,
            transparent: Owner::Nobody,
        };

        assert_eq!(
            Cast::new().blends_reported_as_mine(|blend| blend == two_wallets),
            []
        );
    }

    #[test]
    fn no_blend_with_another_wallets_receiver_is_mine() {
        let cast = Cast::new();
        // all blends of three receivers, less those that name only the other three owners
        const BLENDS_WITH_ANOTHER_WALLET: usize = OWNERS.len().pow(3) - (OWNERS.len() - 1).pow(3);
        assert_eq!(
            cast.possible_blends(|blend| blend.holds(Owner::OtherWallet))
                .len(),
            BLENDS_WITH_ANOTHER_WALLET
        );

        assert_eq!(
            cast.blends_reported_as_mine(|blend| blend.holds(Owner::OtherWallet)),
            []
        );
    }

    #[test]
    fn every_shielded_blend_of_my_receivers_alone_is_mine() {
        let cast = Cast::new();
        let of_my_receivers =
            |blend: Blend| !blend.holds(Owner::OtherWallet) && blend.holds_a_shielded_receiver();

        assert_eq!(
            cast.blends_reported_as_mine(of_my_receivers),
            cast.possible_blends(of_my_receivers)
        );
    }

    #[test]
    fn my_transparent_receiver_alone_in_a_unified_address_is_mine() {
        let cast = Cast::new();
        let of_my_transparent_receiver = |blend: Blend| {
            !blend.holds(Owner::OtherWallet)
                && !blend.holds_a_shielded_receiver()
                && blend.transparent != Owner::Nobody
        };

        assert_eq!(
            cast.blends_reported_as_mine(of_my_transparent_receiver),
            cast.possible_blends(of_my_transparent_receiver)
        );
    }

    #[test]
    fn another_wallets_receiver_beside_my_change_receiver_is_not_mine() {
        let cast = Cast::new();
        let my_change_receiver = orchard::keys::FullViewingKey::try_from(
            &cast.wallet.unified_key_store[&AccountId::ZERO],
        )
        .expect("a seeded wallet holds an orchard key")
        .address_at(0u32, orchard::keys::Scope::Internal);
        let beside = |sapling| {
            UnifiedAddress::from_receivers(Some(my_change_receiver), sapling, None, None, None)
                .expect("an address with an orchard receiver is valid")
                .encode(&CHAIN)
        };

        assert!(matches!(
            cast.ownership(&beside(None)),
            Some(AddressOwnership::OrchardInternal { .. })
        ));
        assert_eq!(
            cast.ownership(&beside(cast.other_wallets.shielded.sapling().copied())),
            None
        );
    }

    #[test]
    fn a_receiver_of_an_unknown_kind_beside_my_receivers_is_not_mine() {
        const UNKNOWN_TYPECODE: u32 = 0xfff0;
        let cast = Cast::new();
        let encoded = cast.mine.shielded.encode(&CHAIN);
        let (network, revision, known) =
            unified::Address::decode(&encoded).expect("the wallet encodes a valid unified address");
        let mut items = known.items_as_parsed().to_vec();
        items.push(unified::Uitem::Data(unified::Receiver::Unknown {
            typecode: UNKNOWN_TYPECODE,
            data: vec![7; 32],
        }));
        let blended = unified::Address::try_from_items(revision, items)
            .expect("a unified address can hold a receiver of an unknown kind")
            .encode(&network);

        assert_eq!(network, CHAIN.network_type());
        assert!(cast.ownership(&encoded).is_some());
        assert_eq!(cast.ownership(&blended), None);
    }

    // another app with the same seed pairs the receivers of one index, past the gap limit of this wallet
    #[test]
    fn my_transparent_receiver_past_the_gap_limit_is_mine_beside_my_shielded_receiver_of_its_index()
    {
        const INDEX: u32 = 500;
        let cast = Cast::new();
        let key = &cast.wallet.unified_key_store[&AccountId::ZERO];
        let orchard = key
            .generate_unified_address(INDEX, ReceiverSelection::orchard_only())
            .expect("a seeded wallet derives an orchard receiver at any index")
            .orchard()
            .copied();
        let transparent_at = |index| {
            derive_address(
                &AccountPubKey::try_from(key).expect("a seeded wallet holds a transparent key"),
                TransparentScope::External,
                NonHardenedChildIndex::from_index(index)
                    .expect("the tests name indexes below the hardened range"),
            )
            .expect("an account key derives its external receivers")
        };
        let paired_with = |transparent| {
            UnifiedAddress::from_receivers(orchard, None, Some(transparent), None, None)
                .expect("an address with an orchard receiver is valid")
                .encode(&CHAIN)
        };

        assert!(
            cast.ownership(&paired_with(transparent_at(INDEX)))
                .is_some()
        );
        assert_eq!(
            cast.ownership(&paired_with(cast.other_wallets.transparent)),
            None
        );
    }
}
