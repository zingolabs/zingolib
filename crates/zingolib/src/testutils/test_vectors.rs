//! Seeds, addresses and a txid that tests share.

/// Mnemonic phrases of test wallets.
pub mod seeds {
    /// Entropy of all zeros (seed of the regtest faucet).
    pub const ABANDON_ART_SEED: &str = "abandon abandon abandon abandon abandon abandon abandon abandon \
     abandon abandon abandon abandon abandon abandon abandon abandon \
     abandon abandon abandon abandon abandon abandon abandon art";
    pub const HOSPITAL_MUSEUM_SEED: &str = "hospital museum valve antique skate museum \
     unfold vocal weird milk scale social vessel identify \
     crowd hospital control album rib bulb path oven civil tank";
    pub const CHIMNEY_BETTER_SEED: &str = "chimney better bulb horror rebuild whisper improve intact letter giraffe brave rib appear bulk aim burst snap salt hill sad merge tennis phrase raise";
    pub const DARKSIDE_SEED: &str = "still champion voice habit trend flight survey between bitter process artefact blind carbon truly provide dizzy crush flush breeze blouse charge solid fish spread";

    #[test]
    fn the_abandon_art_seed_is_the_phrase_of_all_zero_entropy() {
        let phrase = bip0039::Mnemonic::<bip0039::English>::from_entropy([0; 32])
            .expect("32 bytes is a valid entropy length")
            .to_string();

        assert_eq!(ABANDON_ART_SEED, phrase);
    }
}

/// Regtest Orchard-only unified address of [`seeds::ABANDON_ART_SEED`].
pub const REG_O_ADDR_FROM_ABANDONART: &str = "uregtest1zkuzfv5m3yhv2j4fmvq5rjurkxenxyq8r7h4daun2zkznrjaa8ra8asgdm8wwgwjvlwwrxx7347r8w0ee6dqyw4rufw4wg9djwcr6frzkezmdw6dud3wsm99eany5r8wgsctlxquu009nzd6hsme2tcsk0v3sgjvxa70er7h27z5epr67p5q767s2z5gt88paru56mxpm6pwz0cu35m";

/// Regtest transparent address no test wallet owns (from `zcash-cli getnewaddress`).
pub const EXT_TADDR: &str = "tmJTBtMwPU96XteSiP89xDz1WARNgRddEHq";

pub const TEST_TXID: &str = "d5eaac5563f8bc1a0406588e05953977ad768d02f1cf8449e9d7d9cc8de3801c";
