use http::HeaderMap;
use serde::Deserialize;
use serde::Serialize;

pub const X_CCR_CACHE_ECONOMICS_HEADER: &str = "x-ccr-cache-economics";

/// Live provider cache-economics snapshot emitted by `ccr-rust` in `x-ccr-cache-economics`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CacheEconomicsSnapshot {
    #[serde(default)]
    pub tier: Option<String>,
    #[serde(default)]
    pub provider: Option<String>,
    pub alpha: f64,
    pub beta: f64,
    #[serde(default)]
    pub effort_in_cache_key: bool,
    #[serde(default)]
    pub effective_max_prompt_tokens: Option<u64>,
    #[serde(default)]
    pub interval_remaining_pct: Option<f64>,
    #[serde(default)]
    pub weekly_remaining_pct: Option<f64>,
}

impl CacheEconomicsSnapshot {
    /// Returns whether `alpha` and `beta` satisfy the provider cache-economics invariants.
    pub fn is_valid(&self) -> bool {
        self.alpha.is_finite()
            && self.alpha >= 1e-6
            && self.alpha <= 1.0
            && self.beta.is_finite()
            && (0.0..=10.0).contains(&self.beta)
            && self.beta >= self.alpha
    }
}

/// Parses and validates an optional `x-ccr-cache-economics` HTTP response header.
///
/// Missing, non-UTF-8, malformed, or out-of-range headers are ignored quietly (`tracing::debug!`).
pub fn parse_cache_economics_header(headers: &HeaderMap) -> Option<CacheEconomicsSnapshot> {
    let raw = headers.get(X_CCR_CACHE_ECONOMICS_HEADER)?;
    let raw_str = match raw.to_str() {
        Ok(s) => s,
        Err(err) => {
            tracing::debug!(error = %err, "ignoring non-UTF-8 x-ccr-cache-economics header");
            return None;
        }
    };
    let snapshot: CacheEconomicsSnapshot = match serde_json::from_str(raw_str) {
        Ok(snapshot) => snapshot,
        Err(err) => {
            tracing::debug!(error = %err, "ignoring malformed x-ccr-cache-economics header");
            return None;
        }
    };
    if !snapshot.is_valid() {
        tracing::debug!(
            alpha = snapshot.alpha,
            beta = snapshot.beta,
            "ignoring out-of-range x-ccr-cache-economics header"
        );
        return None;
    }
    Some(snapshot)
}

#[cfg(test)]
mod tests {
    use super::*;
    use http::HeaderValue;
    use pretty_assertions::assert_eq;

    #[test]
    fn parses_full_ccr_cache_economics_header() {
        let mut headers = HeaderMap::new();
        headers.insert(
            X_CCR_CACHE_ECONOMICS_HEADER,
            HeaderValue::from_static(
                r#"{"tier":"zai,glm-5.4","provider":"zai","alpha":0.1,"beta":1.0,"effort_in_cache_key":true,"effective_max_prompt_tokens":135000,"interval_remaining_pct":58.0,"weekly_remaining_pct":89.0}"#,
            ),
        );

        let parsed = parse_cache_economics_header(&headers).expect("valid header");
        assert_eq!(
            parsed,
            CacheEconomicsSnapshot {
                tier: Some("zai,glm-5.4".to_string()),
                provider: Some("zai".to_string()),
                alpha: 0.1,
                beta: 1.0,
                effort_in_cache_key: true,
                effective_max_prompt_tokens: Some(135_000),
                interval_remaining_pct: Some(58.0),
                weekly_remaining_pct: Some(89.0),
            }
        );
    }

    #[test]
    fn parses_minimal_header_and_ignores_unknown_fields() {
        let mut headers = HeaderMap::new();
        headers.insert(
            X_CCR_CACHE_ECONOMICS_HEADER,
            HeaderValue::from_static(r#"{"alpha":0.25,"beta":1.25,"future_field":"ignored"}"#),
        );

        let parsed = parse_cache_economics_header(&headers).expect("valid minimal header");
        assert_eq!(
            parsed,
            CacheEconomicsSnapshot {
                tier: None,
                provider: None,
                alpha: 0.25,
                beta: 1.25,
                effort_in_cache_key: false,
                effective_max_prompt_tokens: None,
                interval_remaining_pct: None,
                weekly_remaining_pct: None,
            }
        );
    }

    #[test]
    fn rejects_missing_malformed_or_out_of_range_headers() {
        let empty = HeaderMap::new();
        assert_eq!(parse_cache_economics_header(&empty), None);

        for invalid in [
            "not-json",
            r#"{"alpha":0.0,"beta":1.0}"#,
            r#"{"alpha":5e-324,"beta":1.0}"#,
            r#"{"alpha":5e-7,"beta":1.0}"#,
            r#"{"alpha":-0.1,"beta":1.0}"#,
            r#"{"alpha":1.5,"beta":2.0}"#,
            r#"{"alpha":0.5,"beta":0.2}"#,
            r#"{"alpha":0.5,"beta":10.1}"#,
            r#"{"beta":1.0}"#,
            r#"{"alpha":0.1}"#,
        ] {
            let mut headers = HeaderMap::new();
            headers.insert(
                X_CCR_CACHE_ECONOMICS_HEADER,
                HeaderValue::from_str(invalid).expect("valid header value"),
            );
            assert_eq!(
                parse_cache_economics_header(&headers),
                None,
                "expected None for {invalid}"
            );
        }
    }
}
