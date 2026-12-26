//! What the encoding of an address tells a sender about its recipient.

use std::fmt;
use std::str::FromStr;

use json::{JsonValue, object};
use zcash_address::unified::{self, Container as _, Revision};
use zcash_address::{ConversionError, TryFromAddress, ZcashAddress};
use zcash_keys::address::{Address, TransparentReceiver, UnifiedAddress};
use zcash_protocol::consensus::NetworkType;
use zcash_transparent::address::TransparentAddress;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum TransparentReceiverKind {
    P2pkh,
    P2sh,
    PqP2sh,
}

impl fmt::Display for TransparentReceiverKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::P2pkh => "p2pkh",
            Self::P2sh => "p2sh",
            Self::PqP2sh => "pq_p2sh",
        })
    }
}

impl From<&TransparentReceiver> for TransparentReceiverKind {
    fn from(receiver: &TransparentReceiver) -> Self {
        match receiver {
            TransparentReceiver::Legacy(TransparentAddress::PublicKeyHash(_)) => Self::P2pkh,
            TransparentReceiver::Legacy(TransparentAddress::ScriptHash(_)) => Self::P2sh,
            TransparentReceiver::PqP2sh(_) => Self::PqP2sh,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ParsedUnifiedAddress {
    pub revision: Revision,
    pub sapling: bool,
    pub transparent: Option<TransparentReceiverKind>,
    pub unknown_receivers: Vec<u32>,
    pub expiry_height: Option<u32>,
    pub expiry_time: Option<u64>,
    pub orchard_only_ua: Option<String>,
}

impl ParsedUnifiedAddress {
    fn of(ua: &UnifiedAddress, revision: Revision, chain: NetworkType) -> Self {
        Self {
            revision,
            sapling: ua.has_sapling(),
            transparent: ua.transparent().map(Into::into),
            unknown_receivers: ua.unknown().iter().map(|(typecode, _)| *typecode).collect(),
            expiry_height: ua.expiry_height().map(u32::from),
            expiry_time: ua.expiry_time(),
            orchard_only_ua: ua
                .orchard()
                .and_then(|orchard| {
                    UnifiedAddress::from_receivers(Some(*orchard), None, None, None, None)
                })
                .map(|orchard_only| orchard_only.to_zcash_address(chain).to_string()),
        }
    }

    pub fn has_orchard(&self) -> bool {
        self.orchard_only_ua.is_some()
    }

    pub fn receivers_available(&self) -> Vec<&'static str> {
        [
            (self.sapling, "sapling"),
            (self.transparent.is_some(), "transparent"),
            (self.has_orchard(), "orchard"),
        ]
        .into_iter()
        .filter_map(|(held, pool)| held.then_some(pool))
        .collect()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ParsedAddressKind {
    Sapling,
    P2pkh,
    P2sh,
    Tex,
    Unified(ParsedUnifiedAddress),
}

impl ParsedAddressKind {
    fn name(&self) -> &'static str {
        match self {
            Self::Sapling => "sapling",
            Self::P2pkh | Self::P2sh => "transparent",
            Self::Tex => "tex",
            Self::Unified(_) => "unified",
        }
    }

    pub fn transparent_receiver(&self) -> Option<TransparentReceiverKind> {
        match self {
            Self::Sapling => None,
            Self::P2pkh | Self::Tex => Some(TransparentReceiverKind::P2pkh),
            Self::P2sh => Some(TransparentReceiverKind::P2sh),
            Self::Unified(unified) => unified.transparent,
        }
    }

    pub fn can_receive_memo(&self) -> bool {
        match self {
            Self::Sapling => true,
            Self::P2pkh | Self::P2sh | Self::Tex => false,
            Self::Unified(unified) => unified.has_orchard() || unified.sapling,
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ParseAddressError {
    #[error("the address encoding is malformed: {0}")]
    Encoding(#[from] zcash_address::ParseError),
    #[error("the address is unsupported: {0}")]
    Unsupported(ConversionError<&'static str>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ParsedAddress {
    pub chain: NetworkType,
    pub kind: ParsedAddressKind,
}

impl FromStr for ParsedAddress {
    type Err = ParseAddressError;

    fn from_str(encoded: &str) -> Result<Self, Self::Err> {
        encoded
            .parse::<ZcashAddress>()?
            .convert()
            .map_err(ParseAddressError::Unsupported)
    }
}

macro_rules! key_hash_kinds {
    ($($method:ident => $kind:ident,)*) => {$(
        fn $method(chain: NetworkType, _: [u8; 20]) -> Result<Self, ConversionError<Self::Error>> {
            Ok(Self { chain, kind: ParsedAddressKind::$kind })
        }
    )*};
}

impl TryFromAddress for ParsedAddress {
    type Error = &'static str;

    fn try_from_sapling(
        chain: NetworkType,
        data: [u8; 43],
    ) -> Result<Self, ConversionError<Self::Error>> {
        let kind = ParsedAddressKind::Sapling;
        Address::try_from_sapling(chain, data).map(|_| Self { chain, kind })
    }

    fn try_from_unified(
        chain: NetworkType,
        container: unified::Address,
    ) -> Result<Self, ConversionError<Self::Error>> {
        let revision = container.revision();
        let ua = UnifiedAddress::try_from(container)?;
        let kind = ParsedAddressKind::Unified(ParsedUnifiedAddress::of(&ua, revision, chain));
        Ok(Self { chain, kind })
    }

    key_hash_kinds! {
        try_from_transparent_p2pkh => P2pkh,
        try_from_transparent_p2sh => P2sh,
        try_from_tex => Tex,
    }
}

impl From<&ParsedAddress> for JsonValue {
    fn from(parsed: &ParsedAddress) -> Self {
        let mut json = object! {
            "status" => "success",
            "chain_name" => match parsed.chain {
                NetworkType::Main => "main",
                NetworkType::Test => "test",
                NetworkType::Regtest => "regtest",
            },
            "address_kind" => parsed.kind.name(),
            "can_receive_memo" => parsed.kind.can_receive_memo(),
        };
        if let Some(transparent_receiver) = parsed.kind.transparent_receiver() {
            json["transparent_receiver"] = transparent_receiver.to_string().into();
        }
        if let ParsedAddressKind::Unified(unified) = &parsed.kind {
            json["revision"] = format!("r{}", unified.revision.number()).into();
            json["receivers_available"] = unified.receivers_available().into();
            json["unknown_receivers"] = unified.unknown_receivers.as_slice().into();
            json["expiry_height"] = unified.expiry_height.into();
            json["expiry_time"] = unified.expiry_time.into();
            if let Some(orchard_only_ua) = &unified.orchard_only_ua {
                json["shielded_only_ua"] = orchard_only_ua.as_str().into();
            }
        }
        json
    }
}

pub fn parse_address_json(encoded: &str) -> JsonValue {
    match encoded.parse::<ParsedAddress>() {
        Ok(parsed) => JsonValue::from(&parsed),
        Err(_) => object! {
            "status" => "Invalid address",
            "chain_name" => JsonValue::Null,
            "address_kind" => JsonValue::Null,
        },
    }
}

#[cfg(test)]
mod tests {
    use sapling_crypto::PaymentAddress;
    use zcash_address::ToAddress as _;
    use zcash_address::unified::Revision::{R0, R2};
    use zcash_address::unified::{Encoding as _, PqP2shReceiver, PqScheme, Receiver, Uitem};
    use zcash_keys::keys::UnifiedSpendingKey;
    use zcash_protocol::consensus::{BlockHeight, Parameters as _};
    use zip32::{AccountId, Scope};

    use super::*;
    use crate::config::ChainType;

    // Orchard, Sapling, transparent receiver, revision, expiry height, expiry time.
    type UnifiedCase = (
        bool,
        bool,
        Option<TransparentReceiver>,
        Revision,
        Option<u32>,
        Option<u64>,
    );

    const SEED: [u8; 32] = [0; 32];
    const KEY_HASH: [u8; 20] = [1; 20];
    const SPROUT_RECEIVER: [u8; 64] = [2; 64];
    const UNKNOWN_TYPECODE: u32 = 0xBF;
    const UNKNOWN_RECEIVER: [u8; 8] = [3; 8];
    const EXPIRY_HEIGHT: Option<u32> = Some(1);
    const EXPIRY_TIME: Option<u64> = Some(1);
    const CHAINS: [ChainType; 3] = [
        ChainType::Mainnet,
        ChainType::Testnet,
        ChainType::DEFAULT_REGTEST,
    ];
    const P2PKH: Option<TransparentReceiver> = Some(TransparentReceiver::Legacy(
        TransparentAddress::PublicKeyHash(KEY_HASH),
    ));
    const P2SH: Option<TransparentReceiver> = Some(TransparentReceiver::Legacy(
        TransparentAddress::ScriptHash(KEY_HASH),
    ));
    const ORCHARD_ONLY: UnifiedCase = (true, false, None, R0, None, None);

    fn pq_p2sh() -> Option<TransparentReceiver> {
        let receiver = PqP2shReceiver::from_parts(PqScheme::BONSAI, [7; 32]);
        Some(TransparentReceiver::PqP2sh(receiver))
    }

    fn shielded_receivers() -> (orchard::Address, PaymentAddress) {
        let ufvk = UnifiedSpendingKey::from_seed(&ChainType::Mainnet, &SEED, AccountId::ZERO)
            .expect("the seed is 32 bytes and account zero derives")
            .to_unified_full_viewing_key();
        (
            ufvk.orchard()
                .expect("the orchard feature is on")
                .address_at(0u32, Scope::External),
            ufvk.sapling()
                .expect("the sapling feature is on")
                .default_address()
                .1,
        )
    }

    fn address(case: &UnifiedCase) -> UnifiedAddress {
        let &(orchard, sapling, transparent, _, expiry_height, expiry_time) = case;
        let (orchard_receiver, sapling_receiver) = shielded_receivers();
        let orchard = orchard.then_some(orchard_receiver);
        let expiry_height = expiry_height.map(BlockHeight::from_u32);
        match transparent {
            Some(TransparentReceiver::PqP2sh(pq)) => {
                UnifiedAddress::from_pq_p2sh_receiver(orchard, pq, expiry_height, expiry_time)
            }
            legacy => UnifiedAddress::from_receivers(
                orchard,
                sapling.then_some(sapling_receiver),
                legacy
                    .as_ref()
                    .and_then(TransparentReceiver::legacy)
                    .copied(),
                expiry_height,
                expiry_time,
            )
            .expect("every case holds a receiver"),
        }
    }

    fn parsed(case: &UnifiedCase, chain: &ChainType) -> ParsedAddress {
        let &(orchard, sapling, transparent, revision, expiry_height, expiry_time) = case;
        ParsedAddress {
            chain: chain.network_type(),
            kind: ParsedAddressKind::Unified(ParsedUnifiedAddress {
                revision,
                sapling,
                transparent: transparent.as_ref().map(Into::into),
                unknown_receivers: vec![],
                expiry_height,
                expiry_time,
                orchard_only_ua: orchard.then(|| address(&ORCHARD_ONLY).encode(chain)),
            }),
        }
    }

    #[test]
    fn a_unified_address_reports_its_revision_receivers_and_expiry() {
        let cases = [
            ORCHARD_ONLY,
            (true, true, None, R0, None, None),
            (true, false, P2PKH, R0, None, None),
            (true, true, P2PKH, R0, None, None),
            (false, true, None, R0, None, None),
            (false, true, P2PKH, R0, None, None),
            (true, false, None, R2, None, None),
            (false, false, P2PKH, R2, None, None),
            (false, false, P2SH, R2, None, None),
            (false, false, pq_p2sh(), R2, None, None),
            (true, false, P2PKH, R2, None, None),
            (true, false, pq_p2sh(), R2, None, None),
            (true, false, None, R2, EXPIRY_HEIGHT, EXPIRY_TIME),
        ];
        for chain in &CHAINS {
            for case in &cases {
                let encoded = address(case)
                    .encode_revision(chain, case.3)
                    .expect("the case names a revision that encodes its receivers");
                let decoded = encoded
                    .parse::<ParsedAddress>()
                    .expect("the address decodes");
                assert_eq!(decoded, parsed(case, chain), "{encoded}");
            }
        }
    }

    #[test]
    fn a_receiver_of_an_unknown_typecode_is_reported() {
        let (orchard, _) = shielded_receivers();
        for chain in &CHAINS {
            let encoded = unified::Address::try_from_items(
                R0,
                vec![
                    Uitem::Data(Receiver::Orchard(orchard.to_raw_address_bytes())),
                    Uitem::Data(Receiver::Unknown {
                        typecode: UNKNOWN_TYPECODE,
                        data: UNKNOWN_RECEIVER.to_vec(),
                    }),
                ],
            )
            .expect("an Orchard receiver and an unknown receiver make a Revision 0 address")
            .encode(&chain.network_type());
            let decoded = encoded
                .parse::<ParsedAddress>()
                .expect("the address decodes");
            let ParsedAddressKind::Unified(unified) = decoded.kind else {
                panic!("a unified encoding parses as unified")
            };
            assert_eq!(unified.unknown_receivers, [UNKNOWN_TYPECODE]);
        }
    }

    #[test]
    fn a_standalone_address_reports_its_kind_transparent_receiver_and_memo() {
        let (_, sapling) = shielded_receivers();
        let p2pkh = Address::from(TransparentAddress::PublicKeyHash(KEY_HASH));
        let p2sh = Address::from(TransparentAddress::ScriptHash(KEY_HASH));
        for chain in &CHAINS {
            for (address, kind, transparent_receiver, can_receive_memo) in [
                (&Address::from(sapling), "sapling", JsonValue::Null, true),
                (&p2pkh, "transparent", "p2pkh".into(), false),
                (&p2sh, "transparent", "p2sh".into(), false),
                (&Address::Tex(KEY_HASH), "tex", "p2pkh".into(), false),
            ] {
                let encoded = address.encode(chain);
                let json = parse_address_json(&encoded);
                assert_eq!(json["status"], "success", "{encoded}");
                assert_eq!(json["address_kind"], kind, "{encoded}");
                assert_eq!(json["transparent_receiver"], transparent_receiver);
                assert_eq!(json["can_receive_memo"], can_receive_memo);
            }
        }
    }

    #[test]
    fn a_sprout_address_and_a_string_that_is_no_address_are_invalid() {
        let sprout = ZcashAddress::from_sprout(NetworkType::Main, SPROUT_RECEIVER).to_string();
        let unsupported = sprout.parse::<ParsedAddress>();
        assert!(matches!(
            unsupported,
            Err(ParseAddressError::Unsupported(_))
        ));
        let malformed = "no address".parse::<ParsedAddress>();
        assert!(matches!(malformed, Err(ParseAddressError::Encoding(_))));
        for encoded in [sprout.as_str(), "no address"] {
            assert_eq!(parse_address_json(encoded)["status"], "Invalid address");
        }
    }

    #[test]
    fn the_json_of_a_post_quantum_address_holds_every_field() {
        let chain = ChainType::Mainnet;
        let encoded = address(&(true, false, pq_p2sh(), R2, EXPIRY_HEIGHT, None)).encode(&chain);
        assert_eq!(
            parse_address_json(&encoded),
            object! {
                "status" => "success",
                "chain_name" => "main",
                "address_kind" => "unified",
                "can_receive_memo" => true,
                "transparent_receiver" => "pq_p2sh",
                "revision" => "r2",
                "receivers_available" => vec!["transparent", "orchard"],
                "unknown_receivers" => Vec::<u32>::new(),
                "expiry_height" => EXPIRY_HEIGHT,
                "expiry_time" => JsonValue::Null,
                "shielded_only_ua" => address(&ORCHARD_ONLY).encode(&chain),
            }
        );
    }
}
