#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeaderRefusal {
    NamesTheDevice,
    OwnedByTheUrl,
    OwnedByTheConnection,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("request header {name} refused: {reason:?}")]
pub struct HeaderRefused {
    pub name: http::HeaderName,
    pub reason: HeaderRefusal,
}

const DEVICE_NAMING_FRAGMENTS: [&str; 14] = [
    "client-ip",
    "clientip",
    "connecting-ip",
    "connection-ip",
    "external-address",
    "forwarded-for",
    "forwarded-ip",
    "originating-ip",
    "pseudo-ip",
    "real-ip",
    "remote-addr",
    "remote-ip",
    "socketip",
    "user-ip",
];

fn holds_a_device_naming_fragment(name: &str) -> bool {
    DEVICE_NAMING_FRAGMENTS
        .iter()
        .any(|fragment| name.contains(fragment))
}

pub fn refusal(name: &http::HeaderName) -> Option<HeaderRefusal> {
    match name.as_str().replace('_', "-").as_str() {
        "forwarded" | "via" | "x-forwarded" | "x-forwarded-server" => {
            Some(HeaderRefusal::NamesTheDevice)
        }
        name if holds_a_device_naming_fragment(name) => Some(HeaderRefusal::NamesTheDevice),
        "host" => Some(HeaderRefusal::OwnedByTheUrl),
        "connection"
        | "proxy-connection"
        | "keep-alive"
        | "proxy-authenticate"
        | "proxy-authorization"
        | "te"
        | "trailer"
        | "transfer-encoding"
        | "upgrade"
        | "content-length" => Some(HeaderRefusal::OwnedByTheConnection),
        _ => None,
    }
}

pub(super) fn hidden_from_debug(mut headers: http::HeaderMap) -> http::HeaderMap {
    headers
        .values_mut()
        .for_each(|value| value.set_sensitive(true));
    headers
}

pub(super) fn sealed(headers: http::HeaderMap) -> Result<http::HeaderMap, HeaderRefused> {
    let refused = headers.keys().find_map(|name| {
        refusal(name).map(|reason| HeaderRefused {
            name: name.clone(),
            reason,
        })
    });
    match refused {
        Some(refused) => Err(refused),
        None => Ok(hidden_from_debug(headers)),
    }
}

pub(super) fn size(headers: &http::HeaderMap) -> usize {
    headers
        .iter()
        .map(|(name, value)| name.as_str().len().saturating_add(value.len()))
        .fold(0, usize::saturating_add)
}

#[cfg(test)]
mod tests {
    use super::{HeaderRefusal, HeaderRefused, hidden_from_debug, refusal, sealed, size};

    #[test]
    fn the_size_of_a_header_block_is_the_bytes_of_its_names_and_values() {
        let mut headers = http::HeaderMap::new();
        assert_eq!(size(&headers), 0);
        headers.append("a", http::HeaderValue::from_static("12"));
        headers.append("a", http::HeaderValue::from_static("3"));
        headers.append("bc", http::HeaderValue::from_static(""));
        assert_eq!(size(&headers), 7);
    }

    const UNDERSCORE_SPELLINGS: [&str; 4] = [
        "x_forwarded_for",
        "x_real_ip",
        "x-forwarded_for",
        "true_client_ip",
    ];

    const UNLISTED_SPELLINGS: [&str; 17] = [
        "remote-ip",
        "x-original-remote-ip",
        "originating-ip",
        "x-user-ip",
        "x-external-address",
        "x-sucuri-clientip",
        "ali-cdn-real-ip",
        "x-original-real-ip",
        "x-forwarded-ip",
        "cf-pseudo-ipv4",
        "fly-client-ip",
        "x-azure-socketip",
        "x-vercel-forwarded-for",
        "x-nf-client-connection-ip",
        "do-connecting-ip",
        "incap-client-ip",
        "x-true-client-ip",
    ];

    const DEVICE_NAMING: [&str; 23] = [
        "x-azure-clientip",
        "x-proxyuser-ip",
        "wl-proxy-client-ip",
        "forwarded",
        "forwarded-for",
        "via",
        "x-forwarded",
        "x-forwarded-for",
        "x-forwarded-server",
        "x-original-forwarded-for",
        "x-real-ip",
        "x-client-ip",
        "client-ip",
        "x-cluster-client-ip",
        "x-originating-ip",
        "x-remote-ip",
        "x-remote-addr",
        "true-client-ip",
        "cf-connecting-ip",
        "cf-connecting-ipv6",
        "fastly-client-ip",
        "x-envoy-external-address",
        "x-appengine-user-ip",
    ];

    const CONNECTION_OWNED: [&str; 10] = [
        "connection",
        "proxy-connection",
        "keep-alive",
        "proxy-authenticate",
        "proxy-authorization",
        "te",
        "trailer",
        "transfer-encoding",
        "upgrade",
        "content-length",
    ];

    const CALLER_OWNED: [&str; 11] = [
        "x-client-id",
        "x-forwarded-host",
        "x-connection-id",
        "x-api-key",
        "authorization",
        "content-type",
        "accept",
        "user-agent",
        "cookie",
        "x-forwarded-proto",
        "x-request-id",
    ];

    fn reasons(names: &[&'static str]) -> Vec<Option<HeaderRefusal>> {
        names
            .iter()
            .map(|name| refusal(&http::HeaderName::from_static(name)))
            .collect()
    }

    fn one_header(name: &'static str, value: &'static str) -> http::HeaderMap {
        http::HeaderMap::from_iter([(
            http::HeaderName::from_static(name),
            http::HeaderValue::from_static(value),
        )])
    }

    #[test]
    fn every_device_naming_header_is_refused_as_naming_the_device() {
        assert_eq!(
            reasons(&DEVICE_NAMING),
            vec![Some(HeaderRefusal::NamesTheDevice); DEVICE_NAMING.len()]
        );
    }

    #[test]
    fn a_device_naming_header_is_refused_when_spelled_with_underscores() {
        assert_eq!(
            reasons(&UNDERSCORE_SPELLINGS),
            vec![Some(HeaderRefusal::NamesTheDevice); UNDERSCORE_SPELLINGS.len()]
        );
    }

    #[test]
    fn a_header_that_holds_a_device_naming_fragment_is_refused() {
        assert_eq!(
            reasons(&UNLISTED_SPELLINGS),
            vec![Some(HeaderRefusal::NamesTheDevice); UNLISTED_SPELLINGS.len()]
        );
    }

    const FRAGMENT_INSIDE_A_LONGER_WORD: [&str; 3] = [
        "x-user-ipfs-cid",
        "x-client-ipfs-gateway",
        "x-real-ip-country",
    ];

    #[test]
    fn a_fragment_inside_a_longer_word_is_refused() {
        assert_eq!(
            reasons(&FRAGMENT_INSIDE_A_LONGER_WORD),
            vec![Some(HeaderRefusal::NamesTheDevice); FRAGMENT_INSIDE_A_LONGER_WORD.len()]
        );
    }

    #[test]
    fn a_device_naming_header_is_refused_in_any_letter_case() {
        let name = http::HeaderName::from_bytes(b"X-Forwarded-For")
            .expect("the bytes are a valid header name, which the parser lowercases");
        assert_eq!(refusal(&name), Some(HeaderRefusal::NamesTheDevice));
    }

    #[test]
    fn the_host_header_is_refused_as_owned_by_the_url() {
        assert_eq!(reasons(&["host"]), vec![Some(HeaderRefusal::OwnedByTheUrl)]);
    }

    #[test]
    fn every_connection_header_is_refused_as_owned_by_the_connection() {
        assert_eq!(
            reasons(&CONNECTION_OWNED),
            vec![Some(HeaderRefusal::OwnedByTheConnection); CONNECTION_OWNED.len()]
        );
    }

    #[test]
    fn a_header_the_caller_owns_is_not_refused() {
        assert_eq!(reasons(&CALLER_OWNED), vec![None; CALLER_OWNED.len()]);
    }

    #[test]
    fn sealing_refuses_a_device_naming_header_among_permitted_ones() {
        let mut headers = one_header("x-api-key", "key");
        headers.insert(
            http::HeaderName::from_static("x-real-ip"),
            http::HeaderValue::from_static("203.0.113.7"),
        );
        assert_eq!(
            sealed(headers),
            Err(HeaderRefused {
                name: http::HeaderName::from_static("x-real-ip"),
                reason: HeaderRefusal::NamesTheDevice,
            })
        );
    }

    #[test]
    fn sealing_keeps_every_permitted_header_and_value() {
        let mut headers = one_header("x-api-key", "key");
        headers.append(
            http::HeaderName::from_static("accept"),
            http::HeaderValue::from_static("application/json"),
        );
        headers.append(
            http::HeaderName::from_static("accept"),
            http::HeaderValue::from_static("image/png"),
        );
        assert_eq!(sealed(headers.clone()), Ok(headers));
    }

    #[test]
    fn sealing_marks_every_value_sensitive() {
        let mut headers = one_header("x-api-key", "key");
        headers.append(
            http::HeaderName::from_static("accept"),
            http::HeaderValue::from_static("application/json"),
        );
        let sealed = sealed(headers).expect("neither header is on a refusal list");
        let sensitive: Vec<bool> = sealed
            .values()
            .map(http::HeaderValue::is_sensitive)
            .collect();
        assert_eq!(sensitive, vec![true; 2]);
    }

    #[test]
    fn a_hidden_value_does_not_change_the_debug_output() {
        let debug_of = |value: &'static str| {
            format!("{:?}", hidden_from_debug(one_header("x-api-key", value)))
        };
        assert_eq!(debug_of("first-secret"), debug_of("second-secret"));
    }
}
