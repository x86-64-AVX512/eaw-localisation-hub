//! External OpenAI-compatible proofreading providers (DeepSeek, Kimi) (`proofreading-provider.mjs`).

use std::sync::{Arc, Mutex};
use std::time::Duration;

use eaw_core::ai_localisation::ProofreadingProvider as CoreProvider;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use url::Url;
use zeroize::Zeroizing;

use super::AI_LOCALISATION_INSTRUCTIONS;

const MAX_RESPONSE_BYTES: usize = 512 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderStatus {
    pub signed_in: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TokenUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cached_input_tokens: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct GenerationOutput {
    pub text: String,
    pub usage: Option<TokenUsage>,
    pub context_window: Option<u64>,
}

#[derive(Clone)]
pub struct ProofreadingProvider {
    provider: CoreProvider,
    base_url: String,
    reasoning_effort: &'static str,
    model: &'static str,
    api_key: Arc<Mutex<Zeroizing<String>>>,
    client: reqwest::Client,
}

impl ProofreadingProvider {
    pub fn new(provider: CoreProvider, base_url_override: Option<String>) -> Self {
        let (default_url, reasoning_effort) = match provider {
            CoreProvider::Deepseek => ("https://api.deepseek.com/", "none"),
            CoreProvider::Kimi => ("https://api.moonshot.ai/v1/", "low"),
            CoreProvider::Codex => ("https://api.openai.com/v1/", "low"),
        };
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("reqwest client build");
        Self {
            provider,
            base_url: base_url_override.unwrap_or_else(|| default_url.to_owned()),
            reasoning_effort,
            model: provider.model_id(),
            api_key: Arc::new(Mutex::new(Zeroizing::new(String::new()))),
            client,
        }
    }

    pub fn id(&self) -> CoreProvider {
        self.provider
    }

    pub fn status(&self) -> ProviderStatus {
        let signed_in = self.api_key.lock().map(|k| !k.is_empty()).unwrap_or(false);
        ProviderStatus { signed_in }
    }

    fn check_status(status: u16) -> Result<(), String> {
        if status == 401 || status == 403 {
            return Err("Провайдер ИИ отклонил API-ключ. Проверьте ключ и права доступа.".into());
        }
        if status == 402 {
            return Err("Провайдер ИИ требует пополнить баланс API.".into());
        }
        if status == 429 {
            return Err("Достигнут лимит API провайдера. Повторите запрос позже.".into());
        }
        if !(200..300).contains(&status) {
            return Err(format!("Провайдер ИИ вернул ошибку HTTP {status}."));
        }
        Ok(())
    }

    async fn request(
        &self,
        route: &str,
        api_key: &str,
        body: Option<Value>,
    ) -> Result<(u16, Option<Value>), String> {
        let base = Url::parse(&self.base_url).map_err(|_| "Некорректный URL провайдера ИИ.")?;
        let url = base
            .join(route)
            .map_err(|_| "Некорректный путь запроса провайдера ИИ.")?;
        let timeout = Duration::from_secs(if body.is_some() { 60 } else { 10 });
        let deadline = tokio::time::Instant::now() + timeout;
        let mut req = if body.is_some() {
            self.client.post(url)
        } else {
            self.client.get(url)
        };
        req = req
            .header(reqwest::header::AUTHORIZATION, format!("Bearer {api_key}"))
            .header(reqwest::header::CONTENT_TYPE, "application/json");
        if let Some(payload) = body {
            req = req.json(&payload);
        }

        let mut resp = tokio::time::timeout_at(deadline, req.send())
            .await
            .map_err(|_| "Провайдер ИИ не ответил вовремя.".to_owned())?
            .map_err(|_| "Не удалось подключиться к провайдеру ИИ.".to_owned())?;

        let status = resp.status().as_u16();
        if !resp.status().is_success() {
            return Ok((status, None));
        }

        let mut bytes = Vec::new();
        while let Some(chunk) = tokio::time::timeout_at(deadline, resp.chunk())
            .await
            .map_err(|_| "Провайдер ИИ не ответил вовремя.".to_owned())?
            .map_err(|_| "Не удалось подключиться к провайдеру ИИ.".to_owned())?
        {
            if bytes.len().saturating_add(chunk.len()) > MAX_RESPONSE_BYTES {
                return Err("Ответ провайдера ИИ слишком большой.".into());
            }
            bytes.extend_from_slice(&chunk);
        }
        let parsed: Value = serde_json::from_slice(&bytes)
            .map_err(|_| "Провайдер ИИ вернул некорректный ответ.".to_owned())?;
        Ok((status, Some(parsed)))
    }

    pub async fn set_key(&self, key: Option<&str>) -> Result<ProviderStatus, String> {
        let Some(raw) = key else {
            if let Ok(mut guard) = self.api_key.lock() {
                *guard = Zeroizing::new(String::new());
            }
            return Ok(self.status());
        };
        let trimmed = raw.trim();
        if trimmed.is_empty()
            || trimmed.len() > 512
            || !trimmed.bytes().all(|b| (0x21..=0x7E).contains(&b))
        {
            return Err("Введите действительный API-ключ.".into());
        }
        let (status, data) = self.request("models", trimmed, None).await?;
        Self::check_status(status)?;
        let has_model = data
            .as_ref()
            .and_then(|v| v.get("data"))
            .and_then(Value::as_array)
            .is_some_and(|arr| {
                arr.iter()
                    .any(|item| item.get("id").and_then(Value::as_str) == Some(self.model))
            });
        if !has_model {
            return Err("Выбранная модель недоступна для этого API-ключа.".into());
        }
        if let Ok(mut guard) = self.api_key.lock() {
            *guard = Zeroizing::new(trimmed.to_owned());
        }
        Ok(self.status())
    }

    pub async fn generate(&self, input: &str) -> Result<GenerationOutput, String> {
        let key = {
            let guard = self
                .api_key
                .lock()
                .map_err(|_| "Состояние провайдера ИИ недоступно.".to_owned())?;
            if guard.is_empty() {
                return Err("Добавьте API-ключ выбранного провайдера в окне проверки.".into());
            }
            Zeroizing::new(guard.as_str().to_owned())
        };

        let system_prompt = format!(
            "{AI_LOCALISATION_INSTRUCTIONS}\nReturn this JSON object: {{\"suggestions\":[{{\"key\":\"K\",\"text\":\"Corrected value\",\"reason\":\"Short explanation\"}}]}}. If no correction is needed, return {{\"suggestions\":[]}}."
        );
        let body = json!({
            "model": self.model,
            "reasoning_effort": self.reasoning_effort,
            "max_tokens": 8192,
            "response_format": { "type": "json_object" },
            "messages": [
                { "role": "system", "content": system_prompt },
                { "role": "user", "content": input }
            ]
        });

        let (status, data) = self.request("chat/completions", &key, Some(body)).await?;
        Self::check_status(status)?;
        let Some(data) = data else {
            return Err("Провайдер ИИ вернул некорректный ответ.".into());
        };
        let choice = data
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|a| a.first());
        let finish_reason = choice
            .and_then(|c| c.get("finish_reason"))
            .and_then(Value::as_str);
        if finish_reason == Some("length") {
            return Err("Ответ модели обрезан. Выберите меньший фрагмент.".into());
        }
        let content = choice
            .and_then(|c| c.get("message"))
            .and_then(|m| m.get("content"))
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty());
        if finish_reason != Some("stop") || content.is_none() {
            return Err("Провайдер ИИ вернул некорректный ответ.".into());
        }

        let usage = data.get("usage").map(|u| TokenUsage {
            input_tokens: u.get("prompt_tokens").and_then(Value::as_u64).unwrap_or(0),
            output_tokens: u
                .get("completion_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            cached_input_tokens: u
                .get("prompt_tokens_details")
                .and_then(|d| d.get("cached_tokens"))
                .and_then(Value::as_u64)
                .or_else(|| u.get("prompt_cache_hit_tokens").and_then(Value::as_u64)),
        });

        Ok(GenerationOutput {
            text: content.unwrap().to_owned(),
            usage,
            context_window: None,
        })
    }
}
