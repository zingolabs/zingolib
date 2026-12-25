pub(super) fn hidden_from_debug(mut headers: http::HeaderMap) -> http::HeaderMap {
    headers
        .values_mut()
        .for_each(|value| value.set_sensitive(true));
    headers
}

pub(super) fn size(headers: &http::HeaderMap) -> usize {
    headers
        .iter()
        .map(|(name, value)| name.as_str().len().saturating_add(value.len()))
        .fold(0, usize::saturating_add)
}

#[cfg(test)]
mod tests {
    use super::{hidden_from_debug, size};

    #[test]
    fn the_size_of_a_header_block_is_the_bytes_of_its_names_and_values() {
        let mut headers = http::HeaderMap::new();
        assert_eq!(size(&headers), 0);
        headers.append("a", http::HeaderValue::from_static("12"));
        headers.append("a", http::HeaderValue::from_static("3"));
        headers.append("bc", http::HeaderValue::from_static(""));
        assert_eq!(size(&headers), 7);
    }

    fn one_header(name: &'static str, value: &'static str) -> http::HeaderMap {
        http::HeaderMap::from_iter([(
            http::HeaderName::from_static(name),
            http::HeaderValue::from_static(value),
        )])
    }

    #[test]
    fn hiding_keeps_every_header_and_value() {
        let mut headers = one_header("x-api-key", "key");
        headers.append(
            http::HeaderName::from_static("accept"),
            http::HeaderValue::from_static("application/json"),
        );
        headers.append(
            http::HeaderName::from_static("accept"),
            http::HeaderValue::from_static("image/png"),
        );
        assert_eq!(hidden_from_debug(headers.clone()), headers);
    }

    #[test]
    fn hiding_marks_every_value_sensitive() {
        let mut headers = one_header("x-api-key", "key");
        headers.append(
            http::HeaderName::from_static("accept"),
            http::HeaderValue::from_static("application/json"),
        );
        let sensitive: Vec<bool> = hidden_from_debug(headers)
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
