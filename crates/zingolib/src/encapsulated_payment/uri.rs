//! The payment URI, `https://<host>/payment-links/open#v3=<payload>`. The
//! payload is unpadded base64url of a JSON array that holds the network,
//! the payment secret, the birthday, the amount, and up to four elements of
//! presentation data.

use std::ops::RangeInclusive;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use secrecy::{ExposeSecret, SecretVec};
use serde_json::Value;
use unicode_segmentation::UnicodeSegmentation;
use zcash_protocol::consensus::{BlockHeight, NetworkType, NetworkUpgrade, Parameters};
use zcash_protocol::value::Zatoshis;

use crate::config::ChainType;

/// The longest payment URI a consumer accepts, in bytes, after trimming.
pub const MAX_URI_BYTES: usize = 16_384;
/// The longest artwork identifier, in characters.
pub const MAX_ARTWORK_CHARS: usize = 64;
/// The longest message, in extended grapheme clusters.
pub const MAX_MESSAGE_GRAPHEMES: usize = 128;
/// The longest message, in bytes of UTF-8.
pub const MAX_MESSAGE_BYTES: usize = 512;
/// The byte lengths of BIP 39 entropy, for sentences of 12, 15, 18, 21 and
/// 24 words.
pub const ENTROPY_LENGTHS: [usize; 5] = [16, 20, 24, 28, 32];
/// The label of a payment whose URI carries none.
pub const DEFAULT_LABEL: &str = "Payment link";

const SCHEME: &str = "https://";
const PATH: &str = "/payment-links/open";
const VERSION_TAG: &str = "v3=";
const REQUIRED_ELEMENTS: usize = 4;
const MAX_ELEMENTS: usize = 8;
const MAINNET_NAME: &str = "main";
const TESTNET_NAME: &str = "test";
const REGTEST_NAME: &str = "regtest";
const FIAT_MINOR_UNITS: f64 = 100.0;
const GENESIS: BlockHeight = BlockHeight::from_u32(0);
const BIDI_FORMATTING: [RangeInclusive<char>; 4] = [
    '\u{061C}'..='\u{061C}',
    '\u{200E}'..='\u{200F}',
    '\u{202A}'..='\u{202E}',
    '\u{2066}'..='\u{2069}',
];

/// One position of the payload array, in wire order. Errors name the
/// element that failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Element {
    /// The network name: `main`, `test` or `regtest`.
    Network,
    /// The payment secret, as unpadded base64url.
    Entropy,
    /// The block height the scan for the funds starts from.
    Birthday,
    /// The zatoshi the claimant receives, as a decimal string.
    Amount,
    /// The identifier of the artwork shown with the payment.
    Artwork,
    /// The value in USD when the payment was created.
    Fiat,
    /// The personal message.
    Message,
    /// The label shown in place of [`DEFAULT_LABEL`].
    Label,
}

impl std::fmt::Display for Element {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let name = match self {
            Element::Network => "network",
            Element::Entropy => "entropy",
            Element::Birthday => "birthday",
            Element::Amount => "amount",
            Element::Artwork => "artwork",
            Element::Fiat => "fiat",
            Element::Message => "message",
            Element::Label => "label",
        };
        write!(f, "{name}")
    }
}

/// Why a payment URI was rejected, on decoding, on construction, or against
/// the wallet's chain.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum PaymentUriError {
    /// The URI exceeds [`MAX_URI_BYTES`].
    #[error("the payment URI is longer than {MAX_URI_BYTES} bytes")]
    TooLong,
    /// The scheme is something other than `https`.
    #[error("the payment URI scheme is not https")]
    Scheme,
    /// The host is empty, or holds a character outside letters, digits,
    /// `-` and `.`. User information and a port fail here.
    #[error("the payment URI host is empty, or it carries user information or a port")]
    Host,
    /// The URI has a query component.
    #[error("the payment URI carries a query component")]
    Query,
    /// The path differs from `/payment-links/open`.
    #[error("the payment URI path is not {PATH}")]
    Path,
    /// The fragment is absent, or its version tag is another one than `v3=`.
    /// The earlier `v1=` and `v2=` forms fail here.
    #[error("the payment URI fragment does not start with {VERSION_TAG}")]
    UnsupportedVersion,
    /// The payload has padding, a character outside the base64url
    /// alphabet, or nonzero trailing bits.
    #[error("the payment URI payload is not canonical unpadded base64url")]
    Base64,
    /// The payload decodes to something other than a JSON array.
    #[error("the payment URI payload is not a JSON array")]
    Json,
    /// The array has fewer than 4 or more than 8 elements. The value is the
    /// count found.
    #[error(
        "the payment URI payload has {0} elements, outside {REQUIRED_ELEMENTS} to {MAX_ELEMENTS}"
    )]
    ElementCount(usize),
    /// An element has the wrong JSON type, or a value outside its range.
    #[error("the payment URI element `{0}` has a wrong type or an out-of-range value")]
    Invalid(Element),
    /// The URI names a different network from the one the wallet is on.
    #[error("the payment URI is for the {uri:?} network and the wallet is on {wallet:?}")]
    WrongNetwork {
        uri: NetworkType,
        wallet: NetworkType,
    },
    /// The birthday is below NU6.3 activation, where the Ironwood pool
    /// that holds the funds begins.
    #[error("the payment URI birthday is before NU6.3 activation")]
    BirthdayBeforeIronwood,
}

/// What a wallet shows with a payment. It is a claim by whoever produced
/// the URI, readable by anyone who sees the URI, and it has no effect on
/// which funds are claimed or where they go.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Presentation {
    /// An identifier of 1 to [`MAX_ARTWORK_CHARS`] base64url characters. A
    /// wallet that does not know it shows a local fallback.
    pub artwork: Option<String>,
    /// The value in USD when the payment was created, finite and
    /// nonnegative. It is a historical display value, so no calculation
    /// uses it. [`PaymentUri::encode`] rounds it to two decimals.
    pub fiat: Option<f64>,
    /// A message of at most [`MAX_MESSAGE_GRAPHEMES`] grapheme clusters and
    /// [`MAX_MESSAGE_BYTES`] bytes. Show it through
    /// [`PaymentUri::display_message`].
    pub message: Option<String>,
    /// A label for the payment. Show it through
    /// [`PaymentUri::display_label`], which falls back to [`DEFAULT_LABEL`].
    pub label: Option<String>,
}

impl Presentation {
    /// Trims the strings and checks every limit, naming the first element
    /// that exceeds one.
    fn validated(self) -> Result<Self, PaymentUriError> {
        let artwork = self.artwork.map(trimmed);
        let message = self.message.map(trimmed);
        let artwork_fits = artwork.as_deref().is_none_or(|id| {
            (1..=MAX_ARTWORK_CHARS).contains(&id.len()) && id.bytes().all(is_base64url_byte)
        });
        let fiat_fits = self
            .fiat
            .is_none_or(|usd| usd.is_finite() && usd.is_sign_positive());
        let message_fits = message.as_deref().is_none_or(|text| {
            text.len() <= MAX_MESSAGE_BYTES && text.graphemes(true).count() <= MAX_MESSAGE_GRAPHEMES
        });
        [
            (artwork_fits, Element::Artwork),
            (fiat_fits, Element::Fiat),
            (message_fits, Element::Message),
        ]
        .into_iter()
        .find_map(|(fits, element)| (!fits).then_some(PaymentUriError::Invalid(element)))
        .map_or(
            Ok(Self {
                artwork,
                fiat: self.fiat,
                message,
                label: self.label.map(trimmed),
            }),
            Err,
        )
    }
}

/// A validated payment URI. Every value of this type satisfies the limits
/// of the format, whether it came from [`PaymentUri::decode`] or
/// [`PaymentUri::new`].
///
/// The entropy is a bearer secret: it derives every key of the payment
/// wallet. An encoded URI carries it in the clear, so treat the string from
/// [`PaymentUri::encode`] as a secret and keep it out of logs.
pub struct PaymentUri {
    host: String,
    network: NetworkType,
    entropy: SecretVec<u8>,
    birthday: BlockHeight,
    amount: Zatoshis,
    presentation: Presentation,
}

// The entropy is the spending secret of the payment, so Debug leaves it out.
impl std::fmt::Debug for PaymentUri {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PaymentUri")
            .field("host", &self.host)
            .field("network", &self.network)
            .field("birthday", &self.birthday)
            .field("amount", &self.amount)
            .field("presentation", &self.presentation)
            .finish_non_exhaustive()
    }
}

impl PaymentUri {
    /// Builds a payment from its parts, with the checks [`Self::decode`]
    /// applies. The host is lowercased. `birthday` and `amount` are
    /// positive, and `entropy` has one of [`ENTROPY_LENGTHS`].
    ///
    /// A minter generates `entropy` fresh for each payment from a
    /// cryptographically secure source, and uses the chain tip height at
    /// funding time as `birthday`.
    pub fn new(
        host: &str,
        network: NetworkType,
        entropy: SecretVec<u8>,
        birthday: BlockHeight,
        amount: Zatoshis,
        presentation: Presentation,
    ) -> Result<Self, PaymentUriError> {
        let host_fits = !host.is_empty()
            && host
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'.');
        if !host_fits {
            return Err(PaymentUriError::Host);
        }
        if !ENTROPY_LENGTHS.contains(&entropy.expose_secret().len()) {
            return Err(PaymentUriError::Invalid(Element::Entropy));
        }
        if birthday == GENESIS {
            return Err(PaymentUriError::Invalid(Element::Birthday));
        }
        if amount == Zatoshis::ZERO {
            return Err(PaymentUriError::Invalid(Element::Amount));
        }
        Ok(Self {
            host: host.to_ascii_lowercase(),
            network,
            entropy,
            birthday,
            amount,
            presentation: presentation.validated()?,
        })
    }

    /// Parses a payment URI, after trimming surrounding whitespace. The
    /// length limit applies before any other processing. The scheme and the
    /// host match case-insensitively, and any host is accepted.
    ///
    /// Decoding makes no network request and does not check the URI
    /// against a chain. Call [`Self::check_chain`] before using the
    /// payment.
    pub fn decode(uri: &str) -> Result<Self, PaymentUriError> {
        let uri = uri.trim();
        if uri.len() > MAX_URI_BYTES {
            return Err(PaymentUriError::TooLong);
        }
        let (scheme, rest) = uri
            .split_at_checked(SCHEME.len())
            .ok_or(PaymentUriError::Scheme)?;
        if !scheme.eq_ignore_ascii_case(SCHEME) {
            return Err(PaymentUriError::Scheme);
        }
        let (location, fragment) = rest
            .split_once('#')
            .ok_or(PaymentUriError::UnsupportedVersion)?;
        if location.contains('?') {
            return Err(PaymentUriError::Query);
        }
        let (host, path) = location
            .find('/')
            .map(|start| location.split_at(start))
            .ok_or(PaymentUriError::Path)?;
        if path != PATH {
            return Err(PaymentUriError::Path);
        }
        let payload = fragment
            .strip_prefix(VERSION_TAG)
            .ok_or(PaymentUriError::UnsupportedVersion)?;
        let json = URL_SAFE_NO_PAD
            .decode(payload)
            .map_err(|_| PaymentUriError::Base64)?;
        let Ok(Value::Array(elements)) = serde_json::from_slice(&json) else {
            return Err(PaymentUriError::Json);
        };
        if !(REQUIRED_ELEMENTS..=MAX_ELEMENTS).contains(&elements.len()) {
            return Err(PaymentUriError::ElementCount(elements.len()));
        }
        let mut elements = elements.into_iter();
        let mut next = || elements.next().unwrap_or(Value::Null);

        let network = required_text(next(), Element::Network)
            .and_then(|name| network_from_name(&name).ok_or(invalid(Element::Network)))?;
        let entropy = required_text(next(), Element::Entropy).and_then(|encoded| {
            URL_SAFE_NO_PAD
                .decode(encoded)
                .map(SecretVec::new)
                .map_err(|_| invalid(Element::Entropy))
        })?;
        let birthday = next()
            .as_u64()
            .and_then(|height| u32::try_from(height).ok())
            .map(BlockHeight::from_u32)
            .ok_or(invalid(Element::Birthday))?;
        let amount = required_text(next(), Element::Amount).and_then(|digits| {
            Some(digits)
                .filter(|digits| {
                    !digits.starts_with('0') && digits.bytes().all(|byte| byte.is_ascii_digit())
                })
                .and_then(|digits| digits.parse().ok())
                .and_then(|zatoshi| Zatoshis::from_u64(zatoshi).ok())
                .ok_or(invalid(Element::Amount))
        })?;
        let artwork = optional_text(next(), Element::Artwork)?;
        let fiat = match next() {
            Value::Null => None,
            number => Some(number.as_f64().ok_or(invalid(Element::Fiat))?),
        };
        let message = optional_text(next(), Element::Message)?;
        let label = optional_text(next(), Element::Label)?;

        Self::new(
            host,
            network,
            entropy,
            birthday,
            amount,
            Presentation {
                artwork,
                fiat,
                message,
                label,
            },
        )
    }

    /// Writes the `v3` URI. Trailing absent presentation elements are
    /// omitted, and an absent element before a present one becomes `null`.
    /// The result is a bearer secret.
    ///
    /// Fails with [`PaymentUriError::TooLong`] when the URI exceeds
    /// [`MAX_URI_BYTES`], which a long label can cause.
    pub fn encode(&self) -> Result<String, PaymentUriError> {
        let Presentation {
            artwork,
            fiat,
            message,
            label,
        } = &self.presentation;
        let text = |text: &Option<String>| text.as_deref().map_or(Value::Null, Value::from);
        let mut elements = vec![
            Value::from(network_name(self.network)),
            Value::from(URL_SAFE_NO_PAD.encode(self.entropy.expose_secret())),
            Value::from(u32::from(self.birthday)),
            Value::from(self.amount.into_u64().to_string()),
            text(artwork),
            fiat.map(|usd| (usd * FIAT_MINOR_UNITS).round() / FIAT_MINOR_UNITS)
                .map_or(Value::Null, Value::from),
            text(message),
            text(label),
        ];
        let kept = elements
            .iter()
            .rposition(|element| !element.is_null())
            .map_or(REQUIRED_ELEMENTS, |last| last + 1);
        elements.truncate(kept);
        let payload = URL_SAFE_NO_PAD.encode(Value::Array(elements).to_string());
        let host = &self.host;
        Some(format!("{SCHEME}{host}{PATH}#{VERSION_TAG}{payload}"))
            .filter(|uri| uri.len() <= MAX_URI_BYTES)
            .ok_or(PaymentUriError::TooLong)
    }

    /// Checks the payment against the chain the wallet is on: the network
    /// matches, and the birthday is at or after NU6.3 activation.
    pub fn check_chain(&self, chain: &ChainType) -> Result<(), PaymentUriError> {
        let wallet = chain.network_type();
        if wallet != self.network {
            return Err(PaymentUriError::WrongNetwork {
                uri: self.network,
                wallet,
            });
        }
        chain
            .activation_height(NetworkUpgrade::Nu6_3)
            .filter(|ironwood| self.birthday >= *ironwood)
            .map(|_| ())
            .ok_or(PaymentUriError::BirthdayBeforeIronwood)
    }

    /// Whether both URIs designate one payment: equal network, payment
    /// secret and birthday. The amount and the presentation data play no
    /// part, so a wallet treats the second URI as a duplicate.
    pub fn designates_same_payment(&self, other: &Self) -> bool {
        self.network == other.network
            && self.birthday == other.birthday
            && self.entropy.expose_secret() == other.entropy.expose_secret()
    }

    /// The host, in lowercase. A wallet never fetches it.
    pub fn host(&self) -> &str {
        &self.host
    }

    /// The network the payment is on.
    pub fn network(&self) -> NetworkType {
        self.network
    }

    /// The payment secret: BIP 39 entropy from which every key of the
    /// payment wallet derives.
    pub fn entropy(&self) -> &SecretVec<u8> {
        &self.entropy
    }

    /// The height the scan for the funds starts from. It is at or below
    /// the height of the block that holds the funding transaction.
    pub fn birthday(&self) -> BlockHeight {
        self.birthday
    }

    /// The value the claimant receives. A claim sends exactly this value.
    pub fn amount(&self) -> Zatoshis {
        self.amount
    }

    /// The presentation data as carried, trimmed. Use
    /// [`Self::display_message`] and [`Self::display_label`] for text that
    /// goes on screen.
    pub fn presentation(&self) -> &Presentation {
        &self.presentation
    }

    /// The message, made safe to show by [`display_text`].
    pub fn display_message(&self) -> Option<String> {
        self.presentation.message.as_deref().map(display_text)
    }

    /// The label, or [`DEFAULT_LABEL`] when the URI carries none, made
    /// safe to show by [`display_text`].
    pub fn display_label(&self) -> String {
        display_text(self.presentation.label.as_deref().unwrap_or(DEFAULT_LABEL))
    }
}

/// Removes control characters and bidirectional formatting characters, so
/// text from a URI cannot reorder or hide what the wallet shows around it.
pub fn display_text(text: &str) -> String {
    text.chars()
        .filter(|character| {
            !character.is_control()
                && !BIDI_FORMATTING
                    .iter()
                    .any(|formatting| formatting.contains(character))
        })
        .collect()
}

fn invalid(element: Element) -> PaymentUriError {
    PaymentUriError::Invalid(element)
}

fn trimmed(text: String) -> String {
    text.trim().to_owned()
}

fn is_base64url_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_'
}

fn required_text(element: Value, name: Element) -> Result<String, PaymentUriError> {
    optional_text(element, name)?.ok_or(invalid(name))
}

fn optional_text(element: Value, name: Element) -> Result<Option<String>, PaymentUriError> {
    match element {
        Value::Null => Ok(None),
        Value::String(text) => Ok(Some(trimmed(text))),
        _ => Err(invalid(name)),
    }
}

fn network_name(network: NetworkType) -> &'static str {
    match network {
        NetworkType::Main => MAINNET_NAME,
        NetworkType::Test => TESTNET_NAME,
        NetworkType::Regtest => REGTEST_NAME,
    }
}

fn network_from_name(name: &str) -> Option<NetworkType> {
    [NetworkType::Main, NetworkType::Test, NetworkType::Regtest]
        .into_iter()
        .find(|network| network_name(*network) == name)
}

#[cfg(test)]
mod tests;
