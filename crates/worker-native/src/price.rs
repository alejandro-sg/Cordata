//! Ollama Cloud list prices, so an Ollama step's tokens count as dollars against the run's cap and in `review`.
//!
//! USD per million tokens (input, cached input, output) from <https://ollama.com/pricing>, fetched 2026-12-07. Off-peak
//! rates (half, on two DeepSeek models) are not applied: a cap should not undercount. Re-fetch before changing a row.
//! Local Ollama (`ollama::…`) costs nothing and is not priced here.

/// (model, input, cached input, output), USD per million tokens.
const PRICES: &[(&str, f64, f64, f64)] = &[
    ("deepseek-v4.1-flash", 0.30, 0.006, 1.20),
    ("glm-5.3-flash", 0.15, 0.03, 0.50),
    ("minimax-m3.1-flash", 0.15, 0.015, 0.60),
    ("kimi-k3", 3.00, 0.30, 15.00),
    ("gpt-oss:120b", 0.15, 0.014, 0.60),
    ("glm-5.3", 1.40, 0.26, 4.40),
    ("kimi-k2.7-code", 0.95, 0.19, 4.00),
    ("deepseek-v4-pro", 1.32, 0.044, 3.96),
];

/// The prices for `model`, or `None` when it has no row. A dated tag (`deepseek-v4-pro:0813`) falls back to the
/// model's own row; a size tag that has its own row (`gpt-oss:120b`) matches exactly first.
pub fn rates(model: &str) -> Option<(f64, f64, f64)> {
    let find = |name: &str| PRICES.iter().find(|p| p.0 == name).map(|p| (p.1, p.2, p.3));
    find(model).or_else(|| model.split_once(':').and_then(|(base, _)| find(base)))
}

/// What one request cost in USD. `input` is the whole prompt, `cached` the part of it read from the cache.
pub fn cost(model: &str, input: u64, cached: u64, output: u64) -> Option<f64> {
    let (inp, cache, out) = rates(model)?;
    let fresh = input.saturating_sub(cached) as f64;
    Some((fresh * inp + cached.min(input) as f64 * cache + output as f64 * out) / 1e6)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_is_priced_by_fresh_cached_and_output_tokens() {
        // 1M fresh in, 1M cached, 1M out on deepseek-v4.1-flash: 0.30 + 0.006 + 1.20.
        let usd = cost("deepseek-v4.1-flash", 2_000_000, 1_000_000, 1_000_000).unwrap();
        assert!((usd - 1.506).abs() < 1e-9, "{usd}");
        assert_eq!(cost("glm-5.3-flash", 0, 0, 0), Some(0.0));
    }

    #[test]
    fn tags_fall_back_to_the_model_and_unknown_models_have_no_price() {
        assert_eq!(rates("deepseek-v4-pro:0813"), rates("deepseek-v4-pro"));
        assert_eq!(rates("gpt-oss:120b"), Some((0.15, 0.014, 0.60)));
        assert_eq!(rates("gpt-oss:20b"), None, "a size without its own row is not priced as another size");
        assert_eq!(cost("no-such-model", 10, 0, 10), None);
    }
}
