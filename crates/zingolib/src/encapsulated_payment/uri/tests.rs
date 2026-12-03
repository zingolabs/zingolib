use super::*;

const VECTOR_URI: &str = "https://claim.zingo.alt/payment-links/open#v3=WyJtYWluIiwiQUFBQUFBQUFBQUFBQUFBQUFBQUFBQSIsMzQ4MzE0MSwiMTAwMDAwMCIsImtuaWdodE1hZ2ljIiwxMS4xNywiSXQncyBhIGdyZWF0IGRheSB0byBzaGllbGQgeW91ciBaRUMg8J-boe-4jyJd";
const VECTOR_HOST: &str = "claim.zingo.alt";
const VECTOR_ENTROPY: [u8; 16] = [0; 16];
const VECTOR_BIRTHDAY: u32 = 3_483_141;
const VECTOR_AMOUNT: u64 = 1_000_000;
const VECTOR_MESSAGE: &str = "It's a great day to shield your ZEC 🛡️";
const VECTOR_URI_CHARS: usize = 202;
const PLAIN_URI_CHARS: usize = 114;
const PREFIX: &str = "https://claim.zingo.alt/payment-links/open#v3=";
const PLAIN_PAYLOAD: &str = r#"["main","AAAAAAAAAAAAAAAAAAAAAA",3483141,"1000000"]"#;

fn uri_of(json: &str) -> String {
    format!("{PREFIX}{}", URL_SAFE_NO_PAD.encode(json))
}

fn plain_uri(presentation: Presentation) -> Result<PaymentUri, PaymentUriError> {
    PaymentUri::new(
        VECTOR_HOST,
        NetworkType::Main,
        SecretVec::new(VECTOR_ENTROPY.to_vec()),
        BlockHeight::from_u32(VECTOR_BIRTHDAY),
        Zatoshis::const_from_u64(VECTOR_AMOUNT),
        presentation,
    )
}

fn rejection(json: &str) -> Option<PaymentUriError> {
    PaymentUri::decode(&uri_of(json)).err()
}

#[test]
fn the_draft_vector_decodes() {
    let payment = PaymentUri::decode(VECTOR_URI).expect("the draft publishes this URI as valid");
    assert_eq!(payment.host(), VECTOR_HOST);
    assert_eq!(payment.network(), NetworkType::Main);
    assert_eq!(payment.entropy().expose_secret(), &VECTOR_ENTROPY);
    assert_eq!(payment.birthday(), BlockHeight::from_u32(VECTOR_BIRTHDAY));
    assert_eq!(payment.amount(), Zatoshis::const_from_u64(VECTOR_AMOUNT));
    assert_eq!(
        payment.presentation(),
        &Presentation {
            artwork: Some("knightMagic".to_owned()),
            fiat: Some(11.17),
            message: Some(VECTOR_MESSAGE.to_owned()),
            label: None,
        }
    );
    assert_eq!(payment.display_label(), DEFAULT_LABEL);
}

#[test]
fn the_draft_vector_encodes_to_the_published_uri() {
    let uri = PaymentUri::decode(VECTOR_URI)
        .and_then(|payment| payment.encode())
        .expect("the draft publishes this URI as valid");
    assert_eq!(uri, VECTOR_URI);
    assert_eq!(uri.len(), VECTOR_URI_CHARS);
}

#[test]
fn a_uri_with_no_presentation_omits_trailing_nulls() {
    let uri = plain_uri(Presentation::default())
        .and_then(|payment| payment.encode())
        .expect("the required elements of the draft vector are valid");
    assert_eq!(uri, uri_of(PLAIN_PAYLOAD));
    assert_eq!(uri.len(), PLAIN_URI_CHARS);
}

#[test]
fn a_later_element_keeps_null_placeholders() {
    let uri = plain_uri(Presentation {
        label: Some("Birthday".to_owned()),
        ..Presentation::default()
    })
    .and_then(|payment| payment.encode())
    .expect("a label is valid presentation data");
    assert_eq!(
        uri,
        uri_of(r#"["main","AAAAAAAAAAAAAAAAAAAAAA",3483141,"1000000",null,null,null,"Birthday"]"#)
    );
}

#[test]
fn the_encoder_rounds_fiat_to_two_decimals() {
    let uri = plain_uri(Presentation {
        fiat: Some(11.168),
        ..Presentation::default()
    })
    .and_then(|payment| payment.encode())
    .expect("a positive fiat value is valid presentation data");
    assert_eq!(
        uri,
        uri_of(r#"["main","AAAAAAAAAAAAAAAAAAAAAA",3483141,"1000000",null,11.17]"#)
    );
}

#[test]
fn the_decoder_trims_and_ignores_scheme_and_host_case() {
    let uri = format!(
        "  HTTPS://CLAIM.Zingo.Alt/payment-links/open#v3={}\n",
        URL_SAFE_NO_PAD.encode(
            r#" [ " main " , "AAAAAAAAAAAAAAAAAAAAAA" , 3483141 , "1000000" , null , null , " hi " ] "#
        )
    );
    let payment = PaymentUri::decode(&uri).expect("whitespace and case differences are accepted");
    assert_eq!(payment.host(), VECTOR_HOST);
    assert_eq!(payment.display_message().as_deref(), Some("hi"));
}

#[test]
fn the_decoder_rejects_malformed_uris() {
    let payload = URL_SAFE_NO_PAD.encode(PLAIN_PAYLOAD);
    let cases = [
        (
            format!("http://{VECTOR_HOST}{PATH}#v3={payload}"),
            PaymentUriError::Scheme,
        ),
        (
            format!("https://user@{VECTOR_HOST}{PATH}#v3={payload}"),
            PaymentUriError::Host,
        ),
        (
            format!("https://{VECTOR_HOST}:443{PATH}#v3={payload}"),
            PaymentUriError::Host,
        ),
        (
            format!("https://{PATH}#v3={payload}"),
            PaymentUriError::Host,
        ),
        (
            format!("https://{VECTOR_HOST}{PATH}?a=b#v3={payload}"),
            PaymentUriError::Query,
        ),
        (
            format!("https://{VECTOR_HOST}/payment-links/Open#v3={payload}"),
            PaymentUriError::Path,
        ),
        (
            format!("https://{VECTOR_HOST}#v3={payload}"),
            PaymentUriError::Path,
        ),
        (
            format!("https://{VECTOR_HOST}{PATH}"),
            PaymentUriError::UnsupportedVersion,
        ),
        (
            format!("https://{VECTOR_HOST}{PATH}#v2={payload}"),
            PaymentUriError::UnsupportedVersion,
        ),
        (
            format!("https://{VECTOR_HOST}{PATH}#v3={payload}="),
            PaymentUriError::Base64,
        ),
        (
            format!("https://{VECTOR_HOST}{PATH}#v3={payload}+"),
            PaymentUriError::Base64,
        ),
        // `W10` is `[]`. `W11` differs only in the two trailing bits.
        (
            format!("https://{VECTOR_HOST}{PATH}#v3=W11"),
            PaymentUriError::Base64,
        ),
        (
            format!(
                "https://{VECTOR_HOST}{PATH}#v3={}",
                "A".repeat(MAX_URI_BYTES)
            ),
            PaymentUriError::TooLong,
        ),
    ];
    for (uri, expected) in cases {
        assert_eq!(PaymentUri::decode(&uri).err(), Some(expected), "{uri}");
    }
}

#[test]
fn the_decoder_rejects_invalid_payloads() {
    let invalid = |element| Some(PaymentUriError::Invalid(element));
    let cases = [
        (r#"{"network":"main"}"#, Some(PaymentUriError::Json)),
        ("[", Some(PaymentUriError::Json)),
        (
            r#"["main","AAAAAAAAAAAAAAAAAAAAAA",3483141]"#,
            Some(PaymentUriError::ElementCount(3)),
        ),
        (
            r#"["main","AAAAAAAAAAAAAAAAAAAAAA",3483141,"1",null,null,null,null,null]"#,
            Some(PaymentUriError::ElementCount(9)),
        ),
        (
            r#"["mainnet","AAAAAAAAAAAAAAAAAAAAAA",3483141,"1"]"#,
            invalid(Element::Network),
        ),
        (
            r#"[null,"AAAAAAAAAAAAAAAAAAAAAA",3483141,"1"]"#,
            invalid(Element::Network),
        ),
        (
            r#"["main","AAAAAAAAAAAAAAAAAAAA",3483141,"1"]"#,
            invalid(Element::Entropy),
        ),
        (
            r#"["main","AAAAAAAAAAAAAAAAAAAAAA==",3483141,"1"]"#,
            invalid(Element::Entropy),
        ),
        (
            r#"["main","AAAAAAAAAAAAAAAAAAAAAA",0,"1"]"#,
            invalid(Element::Birthday),
        ),
        (
            r#"["main","AAAAAAAAAAAAAAAAAAAAAA",4294967296,"1"]"#,
            invalid(Element::Birthday),
        ),
        (
            r#"["main","AAAAAAAAAAAAAAAAAAAAAA",3483141.5,"1"]"#,
            invalid(Element::Birthday),
        ),
        (
            r#"["main","AAAAAAAAAAAAAAAAAAAAAA","3483141","1"]"#,
            invalid(Element::Birthday),
        ),
        (
            r#"["main","AAAAAAAAAAAAAAAAAAAAAA",3483141,1]"#,
            invalid(Element::Amount),
        ),
        (
            r#"["main","AAAAAAAAAAAAAAAAAAAAAA",3483141,"0"]"#,
            invalid(Element::Amount),
        ),
        (
            r#"["main","AAAAAAAAAAAAAAAAAAAAAA",3483141,"01"]"#,
            invalid(Element::Amount),
        ),
        (
            r#"["main","AAAAAAAAAAAAAAAAAAAAAA",3483141,"+1"]"#,
            invalid(Element::Amount),
        ),
        (
            r#"["main","AAAAAAAAAAAAAAAAAAAAAA",3483141,"1e3"]"#,
            invalid(Element::Amount),
        ),
        (
            r#"["main","AAAAAAAAAAAAAAAAAAAAAA",3483141,"2100000000000001"]"#,
            invalid(Element::Amount),
        ),
        (
            r#"["main","AAAAAAAAAAAAAAAAAAAAAA",3483141,"1",""]"#,
            invalid(Element::Artwork),
        ),
        (
            r#"["main","AAAAAAAAAAAAAAAAAAAAAA",3483141,"1","knight magic"]"#,
            invalid(Element::Artwork),
        ),
        (
            r#"["main","AAAAAAAAAAAAAAAAAAAAAA",3483141,"1",null,-0.01]"#,
            invalid(Element::Fiat),
        ),
        (
            r#"["main","AAAAAAAAAAAAAAAAAAAAAA",3483141,"1",null,"11.17"]"#,
            invalid(Element::Fiat),
        ),
        (
            r#"["main","AAAAAAAAAAAAAAAAAAAAAA",3483141,"1",null,null,7]"#,
            invalid(Element::Message),
        ),
        (
            r#"["main","AAAAAAAAAAAAAAAAAAAAAA",3483141,"1",null,null,null,false]"#,
            invalid(Element::Label),
        ),
    ];
    for (json, expected) in cases {
        assert_eq!(rejection(json), expected, "{json}");
    }
}

#[test]
fn the_message_limits_count_graphemes_and_bytes() {
    let with_message = |message: String| {
        plain_uri(Presentation {
            message: Some(message),
            ..Presentation::default()
        })
        .err()
    };
    let invalid = Some(PaymentUriError::Invalid(Element::Message));
    assert_eq!(with_message("a".repeat(MAX_MESSAGE_GRAPHEMES)), None);
    assert_eq!(with_message("a".repeat(MAX_MESSAGE_GRAPHEMES + 1)), invalid);
    // The shield emoji is one grapheme of 7 bytes, so 74 of them stay under
    // the grapheme limit and pass the byte limit.
    let shield = "🛡️";
    let over_bytes = MAX_MESSAGE_BYTES / shield.len() + 1;
    assert!(over_bytes <= MAX_MESSAGE_GRAPHEMES);
    assert_eq!(with_message(shield.repeat(over_bytes - 1)), None);
    assert_eq!(with_message(shield.repeat(over_bytes)), invalid);
}

#[test]
fn the_constructor_validates_what_the_decoder_validates() {
    let entropy = |length: usize| SecretVec::new(vec![0; length]);
    let new = |host, entropy, birthday, amount| {
        PaymentUri::new(
            host,
            NetworkType::Main,
            entropy,
            BlockHeight::from_u32(birthday),
            Zatoshis::const_from_u64(amount),
            Presentation::default(),
        )
        .err()
    };
    let valid = ENTROPY_LENGTHS[0];
    assert_eq!(new(VECTOR_HOST, entropy(valid), VECTOR_BIRTHDAY, 1), None);
    assert_eq!(
        new("a/b", entropy(valid), VECTOR_BIRTHDAY, 1),
        Some(PaymentUriError::Host)
    );
    assert_eq!(
        new(VECTOR_HOST, entropy(valid + 1), VECTOR_BIRTHDAY, 1),
        Some(PaymentUriError::Invalid(Element::Entropy))
    );
    assert_eq!(
        new(VECTOR_HOST, entropy(valid), 0, 1),
        Some(PaymentUriError::Invalid(Element::Birthday))
    );
    assert_eq!(
        new(VECTOR_HOST, entropy(valid), VECTOR_BIRTHDAY, 0),
        Some(PaymentUriError::Invalid(Element::Amount))
    );
}

#[test]
fn every_entropy_length_round_trips() {
    for length in ENTROPY_LENGTHS {
        let entropy: Vec<u8> = (0..length).map(|byte| byte as u8).collect();
        let decoded = PaymentUri::new(
            VECTOR_HOST,
            NetworkType::Regtest,
            SecretVec::new(entropy.clone()),
            BlockHeight::from_u32(VECTOR_BIRTHDAY),
            Zatoshis::const_from_u64(VECTOR_AMOUNT),
            Presentation::default(),
        )
        .and_then(|payment| payment.encode())
        .and_then(|uri| PaymentUri::decode(&uri))
        .expect("an encoded URI is a valid URI");
        assert_eq!(decoded.entropy().expose_secret(), &entropy);
        assert_eq!(decoded.network(), NetworkType::Regtest);
    }
}

#[test]
fn display_text_removes_control_and_bidi_formatting_characters() {
    assert_eq!(
        display_text("a\u{0000}b\nc\u{202E}d\u{2066}e\u{200F}f\u{061C}g"),
        "abcdefg"
    );
    assert_eq!(display_text(VECTOR_MESSAGE), VECTOR_MESSAGE);
}

#[test]
fn check_chain_rejects_another_network_and_a_birthday_before_ironwood() {
    let payment = PaymentUri::decode(VECTOR_URI).expect("the draft publishes this URI as valid");
    assert_eq!(payment.check_chain(&ChainType::Mainnet), Ok(()));
    assert_eq!(
        payment.check_chain(&ChainType::Testnet),
        Err(PaymentUriError::WrongNetwork {
            uri: NetworkType::Main,
            wallet: NetworkType::Test,
        })
    );
    let ironwood = ChainType::Mainnet
        .activation_height(NetworkUpgrade::Nu6_3)
        .expect("zcash_protocol defines NU6.3 on Mainnet");
    let early = PaymentUri::new(
        VECTOR_HOST,
        NetworkType::Main,
        SecretVec::new(VECTOR_ENTROPY.to_vec()),
        ironwood - 1,
        Zatoshis::const_from_u64(VECTOR_AMOUNT),
        Presentation::default(),
    )
    .expect("the height before NU6.3 is a valid height");
    assert_eq!(
        early.check_chain(&ChainType::Mainnet),
        Err(PaymentUriError::BirthdayBeforeIronwood)
    );
}

#[test]
fn same_payment_compares_network_secret_and_birthday() {
    let vector = PaymentUri::decode(VECTOR_URI).expect("the draft publishes this URI as valid");
    let plain = plain_uri(Presentation::default())
        .expect("the required elements of the draft vector are valid");
    assert!(vector.designates_same_payment(&plain));
    let later = PaymentUri::new(
        VECTOR_HOST,
        NetworkType::Main,
        SecretVec::new(VECTOR_ENTROPY.to_vec()),
        BlockHeight::from_u32(VECTOR_BIRTHDAY + 1),
        Zatoshis::const_from_u64(VECTOR_AMOUNT),
        Presentation::default(),
    )
    .expect("the next height is a valid birthday");
    assert!(!vector.designates_same_payment(&later));
}

#[test]
fn debug_output_leaves_the_entropy_out() {
    let entropy = vec![0xAB; ENTROPY_LENGTHS[0]];
    let payment = PaymentUri::new(
        VECTOR_HOST,
        NetworkType::Main,
        SecretVec::new(entropy),
        BlockHeight::from_u32(VECTOR_BIRTHDAY),
        Zatoshis::const_from_u64(VECTOR_AMOUNT),
        Presentation::default(),
    )
    .expect("sixteen bytes are a valid payment secret");
    let debug = format!("{payment:?}");
    assert!(!debug.contains("171") && !debug.to_lowercase().contains("ab,"));
    assert!(!debug.contains("entropy"));
}
