//! Module for fetching ZEC prices.
//!
//! - USD only
//! - every request = one `NymClient::get`, one connection per source (routing policy: the caller's)

use futures::StreamExt as _;
use futures::stream::FuturesUnordered;
use serde::Deserialize;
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
}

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
        | PriceError::UnexpectedShape(_) => false,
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
pub const RACED_SOURCES: [PriceSource; 11] = [
    PriceSource::Kraken,
    PriceSource::CoinGecko,
    PriceSource::Coinbase,
    PriceSource::Bitfinex,
    PriceSource::Okx,
    PriceSource::Mexc,
    PriceSource::Bitget,
    PriceSource::CoinbaseExchange,
    PriceSource::Poloniex,
    PriceSource::Htx,
    PriceSource::BinanceUs,
];

const KRAKEN_ZECUSD_URL: &str = "https://api.kraken.com/0/public/Trades?pair=ZECUSD&count=11";

/// CoinGecko's simple-price endpoint for ZEC in USD. An aggregator spot
/// value with its update time; there are no trades to take a median of.
const COINGECKO_ZECUSD_URL: &str = "https://api.coingecko.com/api/v3/simple/price?ids=zcash&vs_currencies=usd&include_last_updated_at=true";

/// Coinbase's spot-price endpoint for the ZEC/USD pair, a single quote
/// carrying no trades and no timestamp.
const COINBASE_ZECUSD_URL: &str = "https://api.coinbase.com/v2/prices/ZEC-USD/spot";

/// Bitfinex's public recent-trades endpoint for the ZEC/USD pair,
/// requesting [`TRADES_REQUESTED`] trades so the median contract transfers.
const BITFINEX_ZECUSD_URL: &str = "https://api-pub.bitfinex.com/v2/trades/tZECUSD/hist?limit=11";

/// OKX's public recent-trades endpoint for the ZEC/USDT pair — the
/// dollar-pegged stablecoin quote standing in for USD — requesting
/// [`TRADES_REQUESTED`] trades.
const OKX_ZECUSDT_URL: &str = "https://www.okx.com/api/v5/market/trades?instId=ZEC-USDT&limit=11";

/// MEXC's public recent-trades endpoint for the ZEC/USDT pair,
/// requesting [`TRADES_REQUESTED`] trades.
const MEXC_ZECUSDT_URL: &str = "https://api.mexc.com/api/v3/trades?symbol=ZECUSDT&limit=11";

const BITGET_ZECUSDT_URL: &str =
    "https://api.bitget.com/api/v2/spot/market/fills?symbol=ZECUSDT&limit=11";

const COINBASE_EXCHANGE_ZECUSD_URL: &str =
    "https://api.exchange.coinbase.com/products/ZEC-USD/trades?limit=11";

const POLONIEX_ZECUSDT_URL: &str = "https://api.poloniex.com/markets/ZEC_USDT/trades?limit=11";

const HTX_ZECUSDT_URL: &str = "https://api.huobi.pro/market/history/trade?symbol=zecusdt&size=11";

const BINANCE_US_ZECUSD_URL: &str = "https://api.binance.us/api/v3/trades?symbol=ZECUSD&limit=11";

/// The public price sources, each an independent operator and failure
/// domain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PriceSource {
    /// Kraken's recent-trades endpoint, median of eleven trades.
    Kraken,
    /// CoinGecko's simple-price endpoint, an aggregator's spot value.
    CoinGecko,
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
    CoinbaseExchange,
    Poloniex,
    Htx,
    BinanceUs,
}

impl PriceSource {
    /// The stable lowercase name carried in payloads and reports.
    pub fn name(self) -> &'static str {
        match self {
            PriceSource::Kraken => "kraken",
            PriceSource::CoinGecko => "coingecko",
            PriceSource::Coinbase => "coinbase",
            PriceSource::Bitfinex => "bitfinex",
            PriceSource::Okx => "okx",
            PriceSource::Mexc => "mexc",
            PriceSource::Bitget => "bitget",
            PriceSource::CoinbaseExchange => "coinbase-exchange",
            PriceSource::Poloniex => "poloniex",
            PriceSource::Htx => "htx",
            PriceSource::BinanceUs => "binance-us",
        }
    }

    /// The https endpoint this source answers at.
    pub fn url(self) -> &'static str {
        match self {
            PriceSource::Kraken => KRAKEN_ZECUSD_URL,
            PriceSource::CoinGecko => COINGECKO_ZECUSD_URL,
            PriceSource::Coinbase => COINBASE_ZECUSD_URL,
            PriceSource::Bitfinex => BITFINEX_ZECUSD_URL,
            PriceSource::Okx => OKX_ZECUSDT_URL,
            PriceSource::Mexc => MEXC_ZECUSDT_URL,
            PriceSource::Bitget => BITGET_ZECUSDT_URL,
            PriceSource::CoinbaseExchange => COINBASE_EXCHANGE_ZECUSD_URL,
            PriceSource::Poloniex => POLONIEX_ZECUSDT_URL,
            PriceSource::Htx => HTX_ZECUSDT_URL,
            PriceSource::BinanceUs => BINANCE_US_ZECUSD_URL,
        }
    }

    /// The source's parser, a pure function over the response text except
    /// Coinbase's, whose timeless spot quote is stamped at the fetch.
    fn parse(self, body: &str) -> Result<Price, PriceError> {
        match self {
            PriceSource::Kraken => parse_kraken_trades(body),
            PriceSource::CoinGecko => parse_coingecko_simple(body),
            PriceSource::Coinbase => parse_coinbase_spot(body),
            PriceSource::Bitfinex => parse_bitfinex_trades(body),
            PriceSource::Okx => parse_coded_envelope_trades(body, &OKX_ENVELOPE),
            PriceSource::Mexc => parse_flat_trades(body, &MILLIS_UNDER_TIME),
            PriceSource::Bitget => parse_coded_envelope_trades(body, &BITGET_ENVELOPE),
            PriceSource::CoinbaseExchange => parse_flat_trades(body, &RFC3339_UNDER_TIME),
            PriceSource::Poloniex => parse_flat_trades(body, &MILLIS_UNDER_TS),
            PriceSource::Htx => parse_htx_trades(body),
            PriceSource::BinanceUs => parse_flat_trades(body, &MILLIS_UNDER_TIME),
        }
    }
}

/// The median of a sorted trades list, guarded so a structurally short
/// response is a typed refusal, never an index panic.
fn median_price(mut trades: Vec<Price>) -> Result<Price, PriceError> {
    trades.sort_by(|a, b| {
        a.price_usd
            .partial_cmp(&b.price_usd)
            .expect("trades are checked to be finite and comparable")
    });
    let received = trades.len();
    trades
        .get(MEDIAN_INDEX)
        .copied()
        .ok_or(PriceError::InsufficientTrades { received })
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
        .ok_or(PriceError::UnexpectedShape("the trades array"))?
        .iter()
        .map(|entry| {
            let price_usd: f32 = entry
                .get(0)
                .and_then(|price| price.as_str())
                .ok_or(PriceError::UnexpectedShape("a trade's price"))?
                .parse()?;
            if !price_usd.is_finite() {
                return Err(PriceError::InvalidPrice);
            }
            let time = entry
                .get(2)
                .and_then(|time| time.as_f64())
                .ok_or(PriceError::UnexpectedShape("a trade's time"))?
                as u32;
            Ok(Price { price_usd, time })
        })
        .collect::<Result<Vec<Price>, PriceError>>()?;
    median_price(trades)
}

#[derive(Debug, Deserialize)]
struct CoinGeckoZecQuote {
    usd: f64,
    last_updated_at: u32,
}

#[derive(Debug, Deserialize)]
struct CoinGeckoSimplePrice {
    zcash: CoinGeckoZecQuote,
}

fn parse_coingecko_simple(body: &str) -> Result<Price, PriceError> {
    let quote: CoinGeckoSimplePrice = serde_json::from_str(body)?;
    let price_usd = quote.zcash.usd as f32;
    if !price_usd.is_finite() {
        return Err(PriceError::InvalidPrice);
    }
    Ok(Price {
        price_usd,
        time: quote.zcash.last_updated_at,
    })
}

/// Coinbase's spot response: a single amount with no trades and no
/// timestamp, so the price is stamped at the fetch.
fn parse_coinbase_spot(body: &str) -> Result<Price, PriceError> {
    let envelope: serde_json::Value = serde_json::from_str(body)?;
    let price_usd: f32 = envelope["data"]["amount"]
        .as_str()
        .ok_or(PriceError::UnexpectedShape("the spot amount"))?
        .parse()?;
    if !price_usd.is_finite() {
        return Err(PriceError::InvalidPrice);
    }
    let time = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|since| since.as_secs() as u32)
        .unwrap_or_default();
    Ok(Price { price_usd, time })
}

/// Bitfinex's trades response: an array of `[id, millis, amount, price]`
/// rows, reduced to the median.
fn parse_bitfinex_trades(body: &str) -> Result<Price, PriceError> {
    let entries: Vec<serde_json::Value> = serde_json::from_str(body)?;
    let trades = entries
        .iter()
        .map(|entry| {
            let price_usd = entry
                .get(3)
                .and_then(serde_json::Value::as_f64)
                .ok_or(PriceError::UnexpectedShape("a trade's price"))?
                as f32;
            if !price_usd.is_finite() {
                return Err(PriceError::InvalidPrice);
            }
            let millis = entry
                .get(1)
                .and_then(serde_json::Value::as_u64)
                .ok_or(PriceError::UnexpectedShape("a trade's timestamp"))?;
            Ok(Price {
                price_usd,
                time: (millis / 1000) as u32,
            })
        })
        .collect::<Result<Vec<Price>, PriceError>>()?;
    median_price(trades)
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
        return Err(PriceError::SourceReportedError(
            envelope["msg"]
                .as_str()
                .unwrap_or(shape.unnamed_error)
                .to_string(),
        ));
    }
    let trades = envelope["data"]
        .as_array()
        .ok_or(PriceError::UnexpectedShape("the trades array"))?
        .iter()
        .map(|entry| {
            let price_usd: f32 = entry[shape.price_key]
                .as_str()
                .ok_or(PriceError::UnexpectedShape("a trade's price"))?
                .parse()?;
            if !price_usd.is_finite() {
                return Err(PriceError::InvalidPrice);
            }
            let millis: u64 = entry["ts"]
                .as_str()
                .ok_or(PriceError::UnexpectedShape("a trade's timestamp"))?
                .parse()
                .map_err(|_| PriceError::UnexpectedShape("a numeric timestamp"))?;
            Ok(Price {
                price_usd,
                time: (millis / 1000) as u32,
            })
        })
        .collect::<Result<Vec<Price>, PriceError>>()?;
    median_price(trades)
}

enum TradeTime {
    Millis(&'static str),
    Rfc3339(&'static str),
}

const MILLIS_UNDER_TIME: TradeTime = TradeTime::Millis("time");

const MILLIS_UNDER_TS: TradeTime = TradeTime::Millis("ts");

const RFC3339_UNDER_TIME: TradeTime = TradeTime::Rfc3339("time");

impl TradeTime {
    fn seconds(&self, entry: &serde_json::Value) -> Result<u32, PriceError> {
        match self {
            TradeTime::Millis(key) => {
                let millis = entry[*key]
                    .as_u64()
                    .ok_or(PriceError::UnexpectedShape("a trade's timestamp"))?;
                Ok((millis / 1000) as u32)
            }
            TradeTime::Rfc3339(key) => {
                let text = entry[*key]
                    .as_str()
                    .ok_or(PriceError::UnexpectedShape("a trade's timestamp"))?;
                let seconds = chrono::DateTime::parse_from_rfc3339(text)
                    .map_err(|_| PriceError::UnexpectedShape("an RFC 3339 timestamp"))?
                    .timestamp();
                u32::try_from(seconds)
                    .map_err(|_| PriceError::UnexpectedShape("a timestamp in the u32 range"))
            }
        }
    }
}

fn parse_flat_trades(body: &str, time: &TradeTime) -> Result<Price, PriceError> {
    let entries: Vec<serde_json::Value> = serde_json::from_str(body)?;
    let trades = entries
        .iter()
        .map(|entry| {
            let price_usd: f32 = entry["price"]
                .as_str()
                .ok_or(PriceError::UnexpectedShape("a trade's price"))?
                .parse()?;
            if !price_usd.is_finite() {
                return Err(PriceError::InvalidPrice);
            }
            Ok(Price {
                price_usd,
                time: time.seconds(entry)?,
            })
        })
        .collect::<Result<Vec<Price>, PriceError>>()?;
    median_price(trades)
}

fn parse_htx_trades(body: &str) -> Result<Price, PriceError> {
    let envelope: serde_json::Value = serde_json::from_str(body)?;
    if envelope["status"].as_str() != Some("ok") {
        return Err(PriceError::SourceReportedError(
            envelope["err-msg"]
                .as_str()
                .unwrap_or("unnamed HTX error")
                .to_string(),
        ));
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
    let trades = batches
        .into_iter()
        .flatten()
        .take(TRADES_REQUESTED)
        .map(|trade| {
            let price_usd = trade["price"]
                .as_f64()
                .ok_or(PriceError::UnexpectedShape("a trade's price"))?
                as f32;
            if !price_usd.is_finite() {
                return Err(PriceError::InvalidPrice);
            }
            Ok(Price {
                price_usd,
                time: MILLIS_UNDER_TS.seconds(trade)?,
            })
        })
        .collect::<Result<Vec<Price>, PriceError>>()?;
    median_price(trades)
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
    source.parse(body)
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

    const KRAKEN_ELEVEN_TRADES: &str = r#"{
        "error": [],
        "result": {
            "XZECZUSD": [
                ["42.80","1.0",1700000001.1,"b","m","",1],
                ["43.20","0.5",1700000002.2,"s","l","",2],
                ["42.90","2.0",1700000003.3,"b","m","",3],
                ["43.10","1.1",1700000004.4,"s","m","",4],
                ["43.00","0.7",1700000005.5,"b","l","",5],
                ["42.70","0.2",1700000006.6,"s","m","",6],
                ["43.30","1.4",1700000007.7,"b","m","",7],
                ["42.60","0.9",1700000008.8,"s","l","",8],
                ["43.40","0.3",1700000009.9,"b","m","",9],
                ["42.95","1.8",1700000010.1,"s","m","",10],
                ["43.05","0.6",1700000011.2,"b","l","",11]
            ],
            "last": "1700000011200000000"
        }
    }"#;

    #[test]
    fn kraken_trades_parse_to_the_median_price() {
        let median = parse_kraken_trades(KRAKEN_ELEVEN_TRADES).expect("eleven finite trades parse");
        assert_eq!(median.price_usd, 43.00);
        assert_eq!(median.time, 1700000005);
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
    fn coinbase_exchange_trades_parse_to_the_median_price() {
        let body = flat_body(|price, second| {
            let time = chrono::DateTime::from_timestamp(second as i64, 835_852_000)
                .expect("the fixture second is inside the range chrono represents")
                .to_rfc3339_opts(chrono::SecondsFormat::Micros, true);
            format!(r#"{{"trade_id":1,"side":"sell","price":"{price}","time":"{time}"}}"#)
        });
        let median = PriceSource::CoinbaseExchange
            .parse(&body)
            .expect("eleven finite trades parse");
        assert_eq!(median.price_usd, 43.00);
        assert_eq!(median.time, MEDIAN_SECOND);
    }

    #[test]
    fn a_coinbase_exchange_time_that_is_no_date_is_a_typed_shape_refusal() {
        let body = r#"[{"trade_id":1,"side":"sell","price":"42.80","time":"yesterday"}]"#;
        let error = PriceSource::CoinbaseExchange
            .parse(body)
            .expect_err("a time that is no date carries no time");
        assert!(
            matches!(error, PriceError::UnexpectedShape("an RFC 3339 timestamp")),
            "{error}"
        );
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

    const BITGET_ELEVEN_FILLS: &str = r#"{
        "code": "00000",
        "msg": "success",
        "requestTime": 1700000012000,
        "data": [
            {"symbol":"ZECUSDT","tradeId":"11","side":"sell","price":"42.80","size":"1.0","ts":"1700000011574"},
            {"symbol":"ZECUSDT","tradeId":"10","side":"buy","price":"43.20","size":"0.5","ts":"1700000010574"},
            {"symbol":"ZECUSDT","tradeId":"9","side":"sell","price":"42.90","size":"2.0","ts":"1700000009574"},
            {"symbol":"ZECUSDT","tradeId":"8","side":"buy","price":"43.10","size":"1.1","ts":"1700000008574"},
            {"symbol":"ZECUSDT","tradeId":"7","side":"sell","price":"43.00","size":"0.7","ts":"1700000007574"},
            {"symbol":"ZECUSDT","tradeId":"6","side":"buy","price":"42.70","size":"0.2","ts":"1700000006574"},
            {"symbol":"ZECUSDT","tradeId":"5","side":"sell","price":"43.30","size":"1.4","ts":"1700000005574"},
            {"symbol":"ZECUSDT","tradeId":"4","side":"buy","price":"42.60","size":"0.9","ts":"1700000004574"},
            {"symbol":"ZECUSDT","tradeId":"3","side":"sell","price":"43.40","size":"0.3","ts":"1700000003574"},
            {"symbol":"ZECUSDT","tradeId":"2","side":"buy","price":"42.95","size":"1.8","ts":"1700000002574"},
            {"symbol":"ZECUSDT","tradeId":"1","side":"sell","price":"43.05","size":"0.6","ts":"1700000001574"}
        ]
    }"#;

    #[test]
    fn bitget_fills_parse_to_the_median_price() {
        let median = PriceSource::Bitget
            .parse(BITGET_ELEVEN_FILLS)
            .expect("eleven finite trades parse");
        assert_eq!(median.price_usd, 43.00);
        assert_eq!(median.time, 1700000007);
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
    fn the_race_holds_eleven_sources_under_distinct_names() {
        let names: std::collections::BTreeSet<&str> =
            RACED_SOURCES.iter().map(|source| source.name()).collect();
        assert_eq!(names.len(), 11);
    }

    #[test]
    fn coingecko_simple_price_parses_with_its_update_time() {
        let body = r#"{"zcash":{"usd":41.37,"last_updated_at":1700000123}}"#;
        let spot = parse_coingecko_simple(body).expect("a spot quote parses");
        assert_eq!(spot.price_usd, 41.37);
        assert_eq!(spot.time, 1700000123);
    }

    #[test]
    fn a_non_finite_coingecko_price_is_a_typed_refusal() {
        let body = r#"{"zcash":{"usd":1e39,"last_updated_at":1700000123}}"#;
        let error = parse_coingecko_simple(body).expect_err("an overflowed float is no price");
        assert!(
            matches!(error, PriceError::InvalidPrice),
            "the refusal must be the typed invalid-price arm: {error}"
        );
    }
}
