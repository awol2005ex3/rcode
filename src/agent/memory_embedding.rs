//! Semantic embeddings for memory retrieval — an internal component of the
//! memory capability (not a general-purpose RAG module).
//!
//! Talks to an OpenAI-compatible `POST /embeddings` endpoint (e.g. Gitee AI /
//! 模力方舟 serving Qwen3-VL-Embedding-8B) to turn a memory's text and the
//! user's query into dense vectors, then ranks memories by cosine similarity.
//!
//! Failure policy: every step degrades gracefully. If the model is disabled,
//! the API key is missing, the network fails, or the response shape is
//! unexpected, the caller falls back to the lexical keyword scorer. A missing
//! or mismatched vector is never treated as a hard error — recall must stay
//! usable offline.
//!
//! Multi-model + variable-length aware: each stored vector records the model
//! id and dimension that produced it, so vectors from two different backends
//! (which often have different lengths) are never compared against each other.

use serde_json::{Value, json};

use crate::protocol::{EmbeddingConfig, EmbeddingModelConfig};

/// A thin, config-driven embedding client. One instance lives for the length
/// of a memory operation; the reqwest client is built lazily from the active
/// model's base URL and proxy settings.
pub struct EmbeddingClient {
    http: reqwest::Client,
}

impl EmbeddingClient {
    /// Build a client. `proxy_url` / `https_proxy` are the user's global
    /// proxy settings (same semantics as the chat client): empty falls back to
    /// reqwest's environment default.
    pub fn new(proxy_url: &str, https_proxy: &str) -> Result<Self, String> {
        let mut builder = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(30));
        let http_proxy = proxy_url.trim().to_string();
        let https = if https_proxy.trim().is_empty() {
            http_proxy.clone()
        } else {
            https_proxy.trim().to_string()
        };
        if !https.is_empty() {
            builder = builder.proxy(
                reqwest::Proxy::all(&https).map_err(|e| e.to_string())?,
            );
        } else if !http_proxy.is_empty() {
            builder = builder.proxy(
                reqwest::Proxy::http(&http_proxy).map_err(|e| e.to_string())?,
            );
        }
        let http = builder.build().map_err(|e| e.to_string())?;
        Ok(Self { http })
    }

    /// True when embeddings are usable right now: enabled, a model is active,
    /// and it has an API key. Used to short-circuit to the lexical fallback
    /// without any network call.
    pub fn usable(cfg: &EmbeddingConfig) -> bool {
        cfg.enabled && cfg.active().is_some_and(|m| !m.api_key.trim().is_empty())
    }

    /// Embed one piece of text with the active model. On success returns the
    /// vector plus the model id and its (possibly freshly-learned) dimension.
    /// Any failure returns a short reason string for the caller to log and then
    /// fall back to lexical scoring.
    pub async fn embed_text(
        &self,
        cfg: &EmbeddingConfig,
        text: &str,
    ) -> Result<(Vec<f32>, String, usize), String> {
        let model = cfg
            .active()
            .ok_or_else(|| "未配置 embedding 模型".to_string())?;
        let vec = self.embed_with_model(model, text).await?;
        let dim = vec.len();
        if dim == 0 {
            return Err("embedding 返回空向量".into());
        }
        Ok((vec, model.id.clone(), dim))
    }

    async fn embed_with_model(
        &self,
        model: &EmbeddingModelConfig,
        text: &str,
    ) -> Result<Vec<f32>, String> {
        let base = model.base_url.trim().trim_end_matches('/');
        if base.is_empty() {
            return Err("embedding 模型 base_url 为空".into());
        }
        let url = format!("{base}/embeddings");
        let body = json!({
            "model": model.model,
            "input": [{ "text": text }],
        });
        let resp = self
            .http
            .post(&url)
            .bearer_auth(model.api_key.trim())
            .json(&body)
            .send()
            .await
            .map_err(|e| format!("embedding 请求失败: {e}"))?;
        let status = resp.status();
        if !status.is_success() {
            let txt = resp.text().await.unwrap_or_default();
            return Err(format!("embedding HTTP {status}: {txt}"));
        }
        let v: Value = resp.json().await.map_err(|e| format!("解析 embedding 响应失败: {e}"))?;
        parse_embedding(&v, model.dimensions)
    }
}

/// Extract the first vector from an OpenAI-compatible `/embeddings` response
/// (`{"data":[{"embedding":[...]}]}`). If `expected` is set and disagrees with
/// the response length, the response wins and we record its actual length.
fn parse_embedding(v: &Value, expected: Option<usize>) -> Result<Vec<f32>, String> {
    let arr = v
        .get("data")
        .and_then(|d| d.as_array())
        .and_then(|d| d.first())
        .and_then(|d| d.get("embedding"))
        .and_then(|e| e.as_array())
        .ok_or_else(|| "embedding 响应缺少 data[0].embedding".to_string())?;
    let vec: Vec<f32> = arr
        .iter()
        .map(|x| x.as_f64().unwrap_or(0.0) as f32)
        .collect();
    if let Some(exp) = expected {
        if exp != vec.len() {
            return Err(format!(
                "embedding 维度不匹配: 期望 {exp}, 实际 {}",
                vec.len()
            ));
        }
    }
    if vec.is_empty() {
        return Err("embedding 向量为空".into());
    }
    Ok(vec)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::cosine_similarity;

    #[test]
    fn cosine_identical_is_one() {
        let a = vec![1.0, 0.0, 0.0];
        assert!((cosine_similarity(&a, &a).unwrap() - 1.0).abs() < 1e-6);
    }

    #[test]
    fn cosine_orthogonal_is_zero() {
        let s = cosine_similarity(&[1.0, 0.0], &[0.0, 1.0]).unwrap();
        assert!(s.abs() < 1e-6);
    }

    #[test]
    fn cosine_opposite_is_minus_one() {
        let s = cosine_similarity(&[1.0, 2.0], &[-1.0, -2.0]).unwrap();
        assert!((s + 1.0).abs() < 1e-6);
    }

    #[test]
    fn cosine_mismatched_length_is_none() {
        assert!(cosine_similarity(&[1.0, 2.0, 3.0], &[1.0, 2.0]).is_none());
    }

    #[test]
    fn cosine_zero_vector_is_zero() {
        let s = cosine_similarity(&[0.0, 0.0], &[1.0, 2.0]).unwrap();
        assert!(s.abs() < 1e-9);
    }

    #[test]
    fn parse_embedding_reads_openai_shape() {
        let v = json!({"data":[{"embedding":[0.1,0.2,0.3]}]});
        let got = parse_embedding(&v, None).unwrap();
        assert_eq!(got.len(), 3);
        assert!((got[2] - 0.3).abs() < 1e-6);
    }

    #[test]
    fn parse_embedding_rejects_missing_data() {
        assert!(parse_embedding(&json!({"data":[]}), None).is_err());
        assert!(parse_embedding(&json!({}), None).is_err());
    }

    #[test]
    fn parse_embedding_rejects_wrong_dimension() {
        let v = json!({"data":[{"embedding":[1.0,2.0]}]});
        assert!(parse_embedding(&v, Some(3)).is_err());
    }

    #[test]
    fn usable_requires_enabled_and_key() {
        let mut cfg = EmbeddingConfig::default();
        // Default has no api key -> not usable.
        assert!(!EmbeddingClient::usable(&cfg));
        cfg.models[0].api_key = "sk-x".into();
        assert!(EmbeddingClient::usable(&cfg));
        cfg.enabled = false;
        assert!(!EmbeddingClient::usable(&cfg));
    }
}
