//! Module for fetching ZEC prices.
//!
//! - USD only
//! - every request = one `NymClient::get`, one connection per source (routing policy: the caller's)

use futures::StreamExt as _;
use futures::stream::FuturesUnordered;
use zl_common::price::Price;
use zl_netutils::diag::chain_texts;
use zl_netutils::time::PRICE_RACE_RETRY_INTERVAL;
use zl_netutils::uplink::{HttpError, HttpLimits, NymClient};

/// Errors with price requests and parsing.
// TODO: remove unused when historical data is implemented
#[derive(Debug, thiserror::Error)]
pub enum PriceError {
    /// The HTTP request failed.
    #[error("price request failed")]
    RequestFailed(#[from] HttpError),
    /// The source answered with an HTTP error status.
    #[error("the price source answered {0}")]
    Status(http::StatusCode),
    /// The source's body is not UTF-8 text.
    #[error("the price source's body is not utf-8")]
    NotUtf8,
    /// The price source answered with fewer trades than requested, so the
    /// median position does not exist. A typed
    /// [`zl_netutils::diag::NetOpStage::PayloadDecode`]
    /// condition: the payload decoded but was structurally short.
    #[error("the price source returned {received} trades where {TRADES_REQUESTED} were requested")]
    InsufficientTrades {
        /// How many trades the response carried.
        received: usize,
    },
    /// Deserialization failed.
    #[error("deserialization failed. {0}")]
    DeserializationFailed(#[from] serde_json::Error),
    /// Parse error.
    #[error("parse error. {0}")]
    ParseError(#[from] std::num::ParseFloatError),
    /// Price list start time not set. Call `PriceList::set_start_time`.
    #[error("price list start time has not been set.")]
    PriceListNotInitialized,
    /// Invalid price.
    #[error("invalid price.")]
    InvalidPrice,
    /// The source answered in-band with its own error report instead of a
    /// price (Kraken's `error` array). The report carries the source's own
    /// words.
    #[error("the price source reported: {0}")]
    SourceReportedError(String),
    /// The body decoded as JSON but its structure was not the source's
    /// documented shape. Names the missing piece.
    #[error("the price source answered with an unexpected shape: missing {0}")]
    UnexpectedShape(&'static str),
    #[error(
        "the price is {age_seconds} seconds old, where at most {MAX_PRICE_AGE_SECONDS} are accepted"
    )]
    StalePrice { age_seconds: u32 },
}

const SECONDS_PER_MINUTE: u32 = 60;

const MAX_PRICE_AGE_MINUTES: u32 = 30;

const MAX_PRICE_AGE_SECONDS: u32 = MAX_PRICE_AGE_MINUTES * SECONDS_PER_MINUTE;

const TRADES_REQUESTED: usize = 11;

/// The median position in the sorted trades list.
const MEDIAN_INDEX: usize = TRADES_REQUESTED / 2;

/// The winning answer of the race: the price and the source
/// that answered first.
#[derive(Debug, Clone, Copy)]
pub struct RacedPrice {
    /// The first price to arrive.
    pub price: Price,
    /// The source that answered it.
    pub source: PriceSource,
}

/// Every source in the race failed. Each failure keeps its source's name
/// beside the typed error, and the rendered report carries every cause
/// chain, so a total outage is diagnosable per operator.
#[derive(Debug, thiserror::Error)]
#[error("every price source failed. {}", self.report())]
pub struct PriceRaceFailure {
    /// Each source's typed failure, in completion order.
    pub failures: Vec<(PriceSource, PriceError)>,
}

/// Separates a source's name from its rendered failure in a race report.
const RACE_LABEL_SEPARATOR: &str = ": ";

/// Separates one link of a rendered cause chain from the next in a race
/// report, which keeps every link on the one line.
const RACE_CHAIN_SEPARATOR: &str = ": ";

/// Separates one source's rendered failure from the next in a race report.
const RACE_SOURCE_SEPARATOR: &str = "; ";

impl PriceRaceFailure {
    /// One line per source: its name, its error, and the full cause chain.
    pub fn report(&self) -> String {
        self.failures
            .iter()
            .map(|(source, error)| {
                format!(
                    "{}{RACE_LABEL_SEPARATOR}{}",
                    source.name(),
                    chain_texts(error).join(RACE_CHAIN_SEPARATOR)
                )
            })
            .collect::<Vec<_>>()
            .join(RACE_SOURCE_SEPARATOR)
    }
}

/// Every [`RACED_SOURCES`] source at once over `access`, one connection each: first quote wins
///
/// - every source failed → raced again after [`PRICE_RACE_RETRY_INTERVAL`] while `limits.timeout`
///   lasts (each fetch bounded by what remains of it)
/// - every failure one no retry lifts (`fixed_refusal`) → returned at once
/// - `limits.timeout` spent → the last race's typed failures
///
/// ```compile_fail
/// # use zl_netutils::NetworkAccess;
/// # use zl_netutils::uplink::HttpLimits;
/// # async fn fetch(access: NetworkAccess, limits: HttpLimits) {
/// let _ = zingolib::price::race(&access, limits).await;
/// # }
/// ```
pub async fn race(nym: &NymClient, limits: HttpLimits) -> Result<RacedPrice, PriceRaceFailure> {
    let deadline = tokio::time::Instant::now() + limits.timeout;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let attempt = HttpLimits {
            timeout: remaining,
            max_headers: limits.max_headers,
            max_body: limits.max_body,
        };
        let failure = match race_once(nym, attempt).await {
            Ok(raced) => return Ok(raced),
            Err(failure) => failure,
        };
        if failure
            .failures
            .iter()
            .all(|(_, error)| fixed_refusal(error))
        {
            return Err(failure);
        }
        let retry_at = tokio::time::Instant::now() + PRICE_RACE_RETRY_INTERVAL;
        if retry_at >= deadline {
            return Err(failure);
        }
        tokio::time::sleep_until(retry_at).await;
    }
}

/// Refused before any request left (same call = same refusal), or a body over the caller's limit
fn fixed_refusal(error: &PriceError) -> bool {
    match error {
        PriceError::RequestFailed(
            HttpError::NotHttps
            | HttpError::SenderExposed
            | HttpError::ContentLengthMismatch { .. }
            | HttpError::HeadersTooLarge { .. }
            | HttpError::BodyTooLarge { .. },
        ) => true,
        PriceError::RequestFailed(
            HttpError::Unreached(_) | HttpError::Lost(_) | HttpError::Deadline(_),
        ) => false,
        PriceError::Status(_)
        | PriceError::NotUtf8
        | PriceError::InsufficientTrades { .. }
        | PriceError::DeserializationFailed(_)
        | PriceError::ParseError(_)
        | PriceError::PriceListNotInitialized
        | PriceError::InvalidPrice
        | PriceError::SourceReportedError(_)
        | PriceError::UnexpectedShape(_)
        | PriceError::StalePrice { .. } => false,
    }
}

async fn race_once(nym: &NymClient, limits: HttpLimits) -> Result<RacedPrice, PriceRaceFailure> {
    let mut running: FuturesUnordered<_> = RACED_SOURCES
        .iter()
        .map(|&source| async move { (source, get_source_price(source, nym, limits).await) })
        .collect();
    let mut failures = Vec::new();
    while let Some((source, outcome)) = running.next().await {
        match outcome {
            Ok(price) => return Ok(RacedPrice { price, source }),
            Err(error) => failures.push((source, error)),
        }
    }
    Err(PriceRaceFailure { failures })
}

/// Every price source a run races, so a caller that drives the race asks
/// the same operators in the same order.
pub const RACED_SOURCES: [PriceSource; 9] = [
    PriceSource::Kraken,
    PriceSource::Coinbase,
    PriceSource::Bitfinex,
    PriceSource::Okx,
    PriceSource::Mexc,
    PriceSource::Bitget,
    PriceSource::Poloniex,
    PriceSource::Htx,
    PriceSource::BinanceUs,
];

/// The public price sources, each an independent operator and failure
/// domain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PriceSource {
    /// Kraken's recent-trades endpoint, median of eleven trades.
    Kraken,
    /// Coinbase's spot-price endpoint, a single quote stamped at the fetch.
    Coinbase,
    /// Bitfinex's recent-trades endpoint, median of eleven trades.
    Bitfinex,
    /// OKX's recent-trades endpoint for the USDT pair, median of eleven
    /// trades.
    Okx,
    /// MEXC's recent-trades endpoint for the USDT pair, median of eleven
    /// trades.
    Mexc,
    Bitget,
    Poloniex,
    Htx,
    BinanceUs,
}

struct SourceSpec {
    name: &'static str,
    url: &'static str,
    parse: fn(&str) -> Result<Price, PriceError>,
}

impl PriceSource {
    fn spec(self) -> SourceSpec {
        match self {
            PriceSource::Kraken => SourceSpec {
                name: "kraken",
                url: "https://api.kraken.com/0/public/Trades?pair=ZECUSD&count=11",
                parse: parse_kraken_trades,
            },
            PriceSource::Coinbase => SourceSpec {
                name: "coinbase",
                url: "https://api.coinbase.com/v2/prices/ZEC-USD/spot",
                parse: parse_coinbase_spot,
            },
            PriceSource::Bitfinex => SourceSpec {
                name: "bitfinex",
                url: "https://api-pub.bitfinex.com/v2/trades/tZECUSD/hist?limit=11",
                parse: parse_bitfinex_trades,
            },
            PriceSource::Okx => SourceSpec {
                name: "okx",
                url: "https://www.okx.com/api/v5/market/trades?instId=ZEC-USDT&limit=11",
                parse: |body| parse_coded_envelope_trades(body, &OKX_ENVELOPE),
            },
            PriceSource::Mexc => SourceSpec {
                name: "mexc",
                url: "https://api.mexc.com/api/v3/trades?symbol=ZECUSDT&limit=11",
                parse: |body| parse_flat_trades(body, MILLIS_UNDER_TIME),
            },
            PriceSource::Bitget => SourceSpec {
                name: "bitget",
                url: "https://api.bitget.com/api/v2/spot/market/fills?symbol=ZECUSDT&limit=11",
                parse: |body| parse_coded_envelope_trades(body, &BITGET_ENVELOPE),
            },
            PriceSource::Poloniex => SourceSpec {
                name: "poloniex",
                url: "https://api.poloniex.com/markets/ZEC_USDT/trades?limit=11",
                parse: |body| parse_flat_trades(body, MILLIS_UNDER_TS),
            },
            PriceSource::Htx => SourceSpec {
                name: "htx",
                url: "https://api.huobi.pro/market/history/trade?symbol=zecusdt&size=11",
                parse: parse_htx_trades,
            },
            PriceSource::BinanceUs => SourceSpec {
                name: "binance-us",
                url: "https://api.binance.us/api/v3/trades?symbol=ZECUSD&limit=11",
                parse: |body| parse_flat_trades(body, MILLIS_UNDER_TIME),
            },
        }
    }

    pub fn name(self) -> &'static str {
        self.spec().name
    }

    pub fn url(self) -> &'static str {
        self.spec().url
    }

    fn parse(self, body: &str) -> Result<Price, PriceError> {
        (self.spec().parse)(body)
    }
}

const A_TRADES_PRICE: &str = "a trade's price";

const A_TRADES_TIMESTAMP: &str = "a trade's timestamp";

const MILLIS_PER_SECOND: u64 = 1000;

fn finite(price_usd: f32) -> Result<f32, PriceError> {
    if price_usd.is_finite() {
        Ok(price_usd)
    } else {
        Err(PriceError::InvalidPrice)
    }
}

fn price_from_text(value: &serde_json::Value, missing: &'static str) -> Result<f32, PriceError> {
    finite(
        value
            .as_str()
            .ok_or(PriceError::UnexpectedShape(missing))?
            .parse()?,
    )
}

fn price_from_number(value: &serde_json::Value) -> Result<f32, PriceError> {
    finite(
        value
            .as_f64()
            .ok_or(PriceError::UnexpectedShape(A_TRADES_PRICE))? as f32,
    )
}

fn seconds(millis: u64) -> u32 {
    (millis / MILLIS_PER_SECOND) as u32
}

fn seconds_from_millis(value: &serde_json::Value) -> Result<u32, PriceError> {
    value
        .as_u64()
        .map(seconds)
        .ok_or(PriceError::UnexpectedShape(A_TRADES_TIMESTAMP))
}

fn seconds_from_millis_text(value: &serde_json::Value) -> Result<u32, PriceError> {
    value
        .as_str()
        .ok_or(PriceError::UnexpectedShape(A_TRADES_TIMESTAMP))?
        .parse()
        .map(seconds)
        .map_err(|_| PriceError::UnexpectedShape("a numeric timestamp"))
}

fn priced_at(
    price_usd: Result<f32, PriceError>,
    time: Result<u32, PriceError>,
) -> Result<Price, PriceError> {
    Ok(Price {
        price_usd: price_usd?,
        time: time?,
    })
}

fn source_report(message: &serde_json::Value, unnamed: &'static str) -> PriceError {
    PriceError::SourceReportedError(message.as_str().unwrap_or(unnamed).to_string())
}

fn median_price(
    trades: impl Iterator<Item = Result<Price, PriceError>>,
) -> Result<Price, PriceError> {
    let mut trades = trades
        .take(TRADES_REQUESTED)
        .collect::<Result<Vec<Price>, PriceError>>()?;
    trades.sort_by(|a, b| a.price_usd.total_cmp(&b.price_usd));
    let received = trades.len();
    trades
        .get(MEDIAN_INDEX)
        .copied()
        .ok_or(PriceError::InsufficientTrades { received })
}

fn unix_seconds_now() -> u32 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|since| since.as_secs() as u32)
        .unwrap_or_default()
}

fn fresh(price: Price, now: u32) -> Result<Price, PriceError> {
    let age_seconds = now.saturating_sub(price.time);
    if age_seconds > MAX_PRICE_AGE_SECONDS {
        Err(PriceError::StalePrice { age_seconds })
    } else {
        Ok(price)
    }
}

fn parse_kraken_trades(body: &str) -> Result<Price, PriceError> {
    let envelope: serde_json::Value = serde_json::from_str(body)?;
    if let Some(reported) = envelope["error"].as_array()
        && !reported.is_empty()
    {
        return Err(PriceError::SourceReportedError(
            reported
                .iter()
                .filter_map(|entry| entry.as_str())
                .collect::<Vec<_>>()
                .join("; "),
        ));
    }
    let pairs = envelope["result"]
        .as_object()
        .ok_or(PriceError::UnexpectedShape("the result object"))?;
    // The trades live under the pair's name (`XZECZUSD`); `last` is the
    // pagination cursor beside it.
    let (_pair, entries) = pairs
        .iter()
        .find(|(key, _)| *key != "last")
        .ok_or(PriceError::UnexpectedShape("the traded pair"))?;
    let trades = entries
        .as_array()
        .ok_or(PriceError::UnexpectedShape("the trades array"))?;
    median_price(trades.iter().map(|entry| {
        let price_usd = price_from_text(&entry[0], A_TRADES_PRICE)?;
        let time = entry[2]
            .as_f64()
            .ok_or(PriceError::UnexpectedShape("a trade's time"))? as u32;
        Ok(Price { price_usd, time })
    }))
}

/// Coinbase's spot response: a single amount with no trades and no
/// timestamp, so the price is stamped at the fetch.
fn parse_coinbase_spot(body: &str) -> Result<Price, PriceError> {
    let envelope: serde_json::Value = serde_json::from_str(body)?;
    let price_usd = price_from_text(&envelope["data"]["amount"], "the spot amount")?;
    Ok(Price {
        price_usd,
        time: unix_seconds_now(),
    })
}

fn parse_bitfinex_trades(body: &str) -> Result<Price, PriceError> {
    let entries: Vec<serde_json::Value> = serde_json::from_str(body)?;
    median_price(
        entries
            .iter()
            .map(|entry| priced_at(price_from_number(&entry[3]), seconds_from_millis(&entry[1]))),
    )
}

struct CodedEnvelope {
    success_code: &'static str,
    price_key: &'static str,
    unnamed_error: &'static str,
}

const OKX_ENVELOPE: CodedEnvelope = CodedEnvelope {
    success_code: "0",
    price_key: "px",
    unnamed_error: "unnamed OKX error",
};

const BITGET_ENVELOPE: CodedEnvelope = CodedEnvelope {
    success_code: "00000",
    price_key: "price",
    unnamed_error: "unnamed Bitget error",
};

fn parse_coded_envelope_trades(body: &str, shape: &CodedEnvelope) -> Result<Price, PriceError> {
    let envelope: serde_json::Value = serde_json::from_str(body)?;
    if envelope["code"].as_str() != Some(shape.success_code) {
        return Err(source_report(&envelope["msg"], shape.unnamed_error));
    }
    let entries = envelope["data"]
        .as_array()
        .ok_or(PriceError::UnexpectedShape("the trades array"))?;
    median_price(entries.iter().map(|entry| {
        priced_at(
            price_from_text(&entry[shape.price_key], A_TRADES_PRICE),
            seconds_from_millis_text(&entry["ts"]),
        )
    }))
}

const MILLIS_UNDER_TIME: &str = "time";

const MILLIS_UNDER_TS: &str = "ts";

fn parse_flat_trades(body: &str, millis_key: &str) -> Result<Price, PriceError> {
    let entries: Vec<serde_json::Value> = serde_json::from_str(body)?;
    median_price(
        entries
            .iter()
            .map(|entry| keyed_trade(entry, text_price, millis_key)),
    )
}

fn text_price(value: &serde_json::Value) -> Result<f32, PriceError> {
    price_from_text(value, A_TRADES_PRICE)
}

fn keyed_trade(
    entry: &serde_json::Value,
    price: fn(&serde_json::Value) -> Result<f32, PriceError>,
    millis_key: &str,
) -> Result<Price, PriceError> {
    priced_at(
        price(&entry["price"]),
        seconds_from_millis(&entry[millis_key]),
    )
}

fn parse_htx_trades(body: &str) -> Result<Price, PriceError> {
    let envelope: serde_json::Value = serde_json::from_str(body)?;
    if envelope["status"].as_str() != Some("ok") {
        return Err(source_report(&envelope["err-msg"], "unnamed HTX error"));
    }
    let batches = envelope["data"]
        .as_array()
        .ok_or(PriceError::UnexpectedShape("the batches array"))?
        .iter()
        .map(|batch| {
            batch["data"]
                .as_array()
                .ok_or(PriceError::UnexpectedShape("a batch's trades array"))
        })
        .collect::<Result<Vec<_>, PriceError>>()?;
    median_price(
        batches
            .into_iter()
            .flatten()
            .map(|trade| keyed_trade(trade, price_from_number, MILLIS_UNDER_TS)),
    )
}

/// One source's price over `access`, within `limits`
pub async fn get_source_price(
    source: PriceSource,
    nym: &NymClient,
    limits: HttpLimits,
) -> Result<Price, PriceError> {
    let url = http::Uri::from_static(source.url());
    let response = nym.get(url, http::HeaderMap::new(), limits).await?;
    if !response.status.is_success() {
        return Err(PriceError::Status(response.status));
    }
    let body = std::str::from_utf8(&response.body).map_err(|_| PriceError::NotUtf8)?;
    fresh(source.parse(body)?, unix_seconds_now())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// HYPOTHESIS: the race report renders a source's two-link cause chain
    /// exactly as the one sanctioned chain walk joined by this module's
    /// separator does, so the report keeps no private copy of the walk.
    /// Falsified if the two renderings differ by a single byte.
    #[test]
    fn the_race_report_matches_the_sanctioned_walk() {
        let parse_failure = "not a price"
            .parse::<f32>()
            .expect_err("the text is not a float");
        let error = PriceError::ParseError(parse_failure);
        let expected = format!(
            "{}: {}",
            PriceSource::Kraken.name(),
            chain_texts(&error).join(": ")
        );
        let failure = PriceRaceFailure {
            failures: vec![(PriceSource::Kraken, error)],
        };

        assert_eq!(failure.report(), expected);
    }

    #[test]
    fn a_short_kraken_trades_list_is_a_typed_refusal() {
        let two = r#"{
            "error": [],
            "result": {
                "XZECZUSD": [
                    ["42.80","1.0",1700000001.1,"b","m","",1],
                    ["43.20","0.5",1700000002.2,"s","l","",2]
                ],
                "last": "1700000002200000000"
            }
        }"#;
        let error = PriceSource::Kraken
            .parse(two)
            .expect_err("two trades hold no median position");
        assert!(
            matches!(error, PriceError::InsufficientTrades { received: 2 }),
            "{error}"
        );
    }

    #[test]
    fn kraken_trades_parse_to_the_median_price() {
        let trades =
            eleven_rows(|price, second| format!(r#"["{price}","1.0",{second}.1,"b","m","",1]"#));
        let body = format!(
            r#"{{"error":[],"result":{{"XZECZUSD":[{}],"last":"1700000011200000000"}}}}"#,
            trades.join(",")
        );
        let median = PriceSource::Kraken
            .parse(&body)
            .expect("eleven finite trades parse");
        assert_eq!(median.price_usd, 43.00);
        assert_eq!(median.time, MEDIAN_SECOND);
    }

    #[test]
    fn a_kraken_in_band_error_is_a_typed_source_report() {
        let body = r#"{"error":["EQuery:Unknown asset pair"],"result":{}}"#;
        let error = parse_kraken_trades(body).expect_err("a reported error is never a price");
        assert!(
            matches!(&error, PriceError::SourceReportedError(report)
                if report.contains("EQuery:Unknown asset pair")),
            "the report must carry the source's own words: {error}"
        );
    }

    #[test]
    fn a_kraken_response_without_a_pair_is_a_typed_shape_refusal() {
        let body = r#"{"error":[],"result":{"last":"1700000011200000000"}}"#;
        let error = parse_kraken_trades(body).expect_err("no pair key, no trades");
        assert!(
            matches!(error, PriceError::UnexpectedShape(_)),
            "the refusal must name the missing shape: {error}"
        );
    }

    const ELEVEN_PRICES: [&str; 11] = [
        "42.80", "43.20", "42.90", "43.10", "43.00", "42.70", "43.30", "42.60", "43.40", "42.95",
        "43.05",
    ];

    const NEWEST_SECOND: u64 = 1_700_000_011;

    const MEDIAN_SECOND: u32 = 1_700_000_007;

    fn eleven_rows(row: impl Fn(&str, u64) -> String) -> Vec<String> {
        ELEVEN_PRICES
            .iter()
            .zip(0u64..)
            .map(|(price, age)| row(price, NEWEST_SECOND - age))
            .collect()
    }

    fn flat_body(row: impl Fn(&str, u64) -> String) -> String {
        format!("[{}]", eleven_rows(row).join(","))
    }

    #[test]
    fn poloniex_trades_parse_to_the_median_price() {
        let body = flat_body(|price, second| {
            format!(r#"{{"id":"1","price":"{price}","takerSide":"SELL","ts":{second}574}}"#)
        });
        let median = PriceSource::Poloniex
            .parse(&body)
            .expect("eleven finite trades parse");
        assert_eq!(median.price_usd, 43.00);
        assert_eq!(median.time, MEDIAN_SECOND);
    }

    #[test]
    fn a_poloniex_trade_without_a_timestamp_is_a_typed_shape_refusal() {
        let body = r#"[{"id":"1","price":"42.80","takerSide":"SELL"}]"#;
        let error = PriceSource::Poloniex
            .parse(body)
            .expect_err("a trade with no ts carries no time");
        assert!(
            matches!(error, PriceError::UnexpectedShape("a trade's timestamp")),
            "{error}"
        );
    }

    #[test]
    fn binance_us_trades_parse_to_the_median_price() {
        let body = flat_body(|price, second| {
            format!(r#"{{"id":1,"price":"{price}","qty":"1.0","time":{second}574}}"#)
        });
        let median = PriceSource::BinanceUs
            .parse(&body)
            .expect("eleven finite trades parse");
        assert_eq!(median.price_usd, 43.00);
        assert_eq!(median.time, MEDIAN_SECOND);
    }

    #[test]
    fn a_list_longer_than_requested_parses_to_the_median_of_its_first_eleven() {
        let mut rows = eleven_rows(|price, second| {
            format!(r#"{{"id":1,"price":"{price}","qty":"1.0","time":{second}574}}"#)
        });
        rows.extend(
            std::iter::repeat_n(
                r#"{"id":1,"price":"1.00","qty":"1.0","time":1700000000574}"#,
                TRADES_REQUESTED,
            )
            .map(str::to_string),
        );
        let median = PriceSource::BinanceUs
            .parse(&format!("[{}]", rows.join(",")))
            .expect("the first eleven trades are finite");
        assert_eq!(median.price_usd, 43.00);
        assert_eq!(median.time, MEDIAN_SECOND);
    }

    const A_PRICE: Price = Price {
        price_usd: 43.00,
        time: MEDIAN_SECOND,
    };

    #[test]
    fn a_price_at_the_maximum_age_is_accepted() {
        let accepted = fresh(A_PRICE, MEDIAN_SECOND + MAX_PRICE_AGE_SECONDS)
            .expect("the age equals the maximum and does not exceed it");
        assert_eq!(accepted.time, MEDIAN_SECOND);
    }

    #[test]
    fn a_price_one_second_past_the_maximum_age_is_a_typed_refusal() {
        let error = fresh(A_PRICE, MEDIAN_SECOND + MAX_PRICE_AGE_SECONDS + 1)
            .expect_err("the age exceeds the maximum by one second");
        assert!(
            matches!(error, PriceError::StalePrice { age_seconds } if age_seconds == MAX_PRICE_AGE_SECONDS + 1),
            "{error}"
        );
    }

    #[test]
    fn a_price_stamped_after_the_clock_is_accepted() {
        let accepted =
            fresh(A_PRICE, MEDIAN_SECOND - 1).expect("a time ahead of the clock has no age");
        assert_eq!(accepted.price_usd, 43.00);
    }

    #[test]
    fn the_maximum_price_age_is_thirty_minutes() {
        assert_eq!(MAX_PRICE_AGE_SECONDS, 1800);
    }

    fn htx_body(trades: &[String]) -> String {
        let batches: Vec<String> = trades
            .chunks(2)
            .map(|pair| format!(r#"{{"id":1,"ts":1,"data":[{}]}}"#, pair.join(",")))
            .collect();
        format!(r#"{{"status":"ok","data":[{}]}}"#, batches.join(","))
    }

    #[test]
    fn htx_batches_parse_to_the_median_of_the_newest_eleven_trades() {
        let mut trades =
            eleven_rows(|price, second| format!(r#"{{"price":{price},"ts":{second}574}}"#));
        trades.push(r#"{"price":1e39,"ts":1700000000574}"#.to_string());
        let median = PriceSource::Htx
            .parse(&htx_body(&trades))
            .expect("the newest eleven trades are finite and the twelfth is never read");
        assert_eq!(median.price_usd, 43.00);
        assert_eq!(median.time, MEDIAN_SECOND);
    }

    #[test]
    fn an_htx_error_status_is_a_typed_source_report() {
        let body =
            r#"{"status":"error","err-code":"invalid-parameter","err-msg":"invalid symbol"}"#;
        let error = PriceSource::Htx
            .parse(body)
            .expect_err("a reported error is never a price");
        assert!(
            matches!(&error, PriceError::SourceReportedError(report) if report == "invalid symbol"),
            "{error}"
        );
    }

    #[test]
    fn an_htx_batch_without_trades_is_a_typed_shape_refusal() {
        let body = r#"{"status":"ok","data":[{"id":1,"ts":1}]}"#;
        let error = PriceSource::Htx
            .parse(body)
            .expect_err("a batch with no data array carries no trades");
        assert!(
            matches!(error, PriceError::UnexpectedShape("a batch's trades array")),
            "{error}"
        );
    }

    #[test]
    fn bitget_fills_parse_to_the_median_price() {
        let fills = eleven_rows(|price, second| {
            format!(r#"{{"symbol":"ZECUSDT","side":"sell","price":"{price}","ts":"{second}574"}}"#)
        });
        let body = format!(
            r#"{{"code":"00000","msg":"success","requestTime":1700000012000,"data":[{}]}}"#,
            fills.join(",")
        );
        let median = PriceSource::Bitget
            .parse(&body)
            .expect("eleven finite trades parse");
        assert_eq!(median.price_usd, 43.00);
        assert_eq!(median.time, MEDIAN_SECOND);
    }

    #[test]
    fn a_bitget_error_code_is_a_typed_source_report() {
        let body = r#"{"code":"40034","msg":"Parameter does not exist","requestTime":1700000012000,"data":null}"#;
        let error = PriceSource::Bitget
            .parse(body)
            .expect_err("a reported error is never a price");
        assert!(
            matches!(&error, PriceError::SourceReportedError(report)
                if report == "Parameter does not exist"),
            "{error}"
        );
    }

    #[test]
    fn the_raced_sources_carry_distinct_names() {
        let names: std::collections::BTreeSet<&str> =
            RACED_SOURCES.iter().map(|source| source.name()).collect();
        assert_eq!(names.len(), RACED_SOURCES.len());
    }

    #[test]
    fn every_trades_url_ends_with_the_requested_count() {
        for source in RACED_SOURCES
            .into_iter()
            .filter(|source| *source != PriceSource::Coinbase)
        {
            let count = source
                .url()
                .rsplit_once('=')
                .map(|(_, count)| count.parse::<usize>());
            assert_eq!(count, Some(Ok(TRADES_REQUESTED)), "{}", source.name());
        }
    }
}
