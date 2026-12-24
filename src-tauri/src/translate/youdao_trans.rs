//! 有道翻译驱动。
//!
//! 端点：`https://dict.youdao.com/webtranslate`（动态密钥 + AES 解密）。
//!
//! 特点（2026-12 实测）：
//! - **无需 key**、**国内直连**（强制不走代理，保证翻墙配置坏掉时仍可用）
//! - 单词与整句都能翻
//! - 有道已废弃固定 sign 密钥，先请求 `/webtranslate/key` 换取动态
//!   `secretKey/aesKey/aesIv`，用 `secretKey` 签名后再翻译，响应做 AES-128-CBC 解密

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use aes::Aes128;
use async_trait::async_trait;
use cbc::Decryptor;
use cbc::cipher::{BlockDecryptMut, KeyIvInit, block_padding::Pkcs7};
use md5::{Digest, Md5};
use serde_json::Value;

use super::driver::{Driver, EngineInfo};
use super::error::TranslateError;
use super::model::{Segment, TranslateResult};

pub const ID: &str = "youdaoTrans";
const KEY_ENDPOINT: &str = "https://dict.youdao.com/webtranslate/key";
const ENDPOINT: &str = "https://dict.youdao.com/webtranslate";
const REFERER: &str = "https://fanyi.youdao.com/";

const CLIENT: &str = "fanyideskweb";
const PRODUCT: &str = "webfanyi";
const POINT_PARAM: &str = "client,mysticTime,product";
const KEYID: &str = "webfanyi-key-getter-2025";
/// 换取 secretKey 用的签名密钥，取自有道网页端 JS。
const KEY_GETTER_SECRET: &str = "yU5nT5dK3eZ1pI4j";
/// 有道校验 Cookie，缺少时接口返回 code 50（网络验证失败）。
const COOKIE: &str = "OUTFOX_SEARCH_USER_ID=-198948307@211.83.126.235; OUTFOX_SEARCH_USER_ID_NCOO=976405377.6815147";

pub const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 \
                              (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

/// 内部语言代码 → 有道语言代码。`None` 表示有道不支持该语言。
pub fn to_youdao_lang(code: &str) -> Option<&'static str> {
    Some(match code {
        "auto" => "auto",
        "en" => "en",
        "zh-CN" | "zh" => "zh-CHS",
        "zh-TW" => "zh-CHT",
        "ja" => "ja",
        "ko" => "ko",
        "fr" => "fr",
        "de" => "de",
        "ru" => "ru",
        "es" => "es",
        "pt" => "pt",
        "it" => "it",
        "ar" => "ar",
        "th" => "th",
        "vi" => "vi",
        "nl" => "nl",
        "pl" => "pl",
        "tr" => "tr",
        _ => return None,
    })
}

/// 有道语言代码 → 内部代码。
fn from_youdao_lang(code: &str) -> String {
    match code {
        "zh-CHS" | "zh" => "zh-CN".into(),
        "zh-CHT" => "zh-TW".into(),
        other => other.to_ascii_lowercase(),
    }
}

/// webtranslate 不返回词典数据，只能按形状判断是不是「单词」。
///
/// 前端用它决定要不要自动朗读、要不要展开词条视图，所以宁缺勿滥：
/// 带空格（短语以上）或带句读标点的一律当句子。
fn looks_like_word(text: &str) -> bool {
    const PUNCT: [char; 13] = [
        '。', '，', '、', '；', '：', '！', '？', '.', ',', ';', ':', '!', '?',
    ];
    let t = text.trim();
    !t.is_empty()
        && t.chars().count() <= 32
        && !t.chars().any(char::is_whitespace)
        && !t.contains(PUNCT)
}

/// 响应里的 `type`（旧接口是 `l`）形如 `en2zh-CHS`，左半是识别出的源语言。
/// 若接口直接返回了明确的 `from`，优先采用。
fn response_source_lang(body: &Value) -> String {
    let explicit = body
        .get("from")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && *s != "auto");
    explicit
        .or_else(|| {
            body.get("type")
                .or_else(|| body.get("l"))
                .and_then(Value::as_str)
                .and_then(|t| t.split_once('2').map(|(from, _)| from))
                .filter(|s| !s.is_empty())
        })
        .map(from_youdao_lang)
        .unwrap_or_else(|| "auto".into())
}

fn now_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

fn md5_hex(input: &str) -> String {
    format!("{:x}", Md5::digest(input.as_bytes()))
}

/// 对 `/webtranslate/key` 与 `/webtranslate` 的请求签名。
fn sign(key: &str, mystic_time: u128) -> String {
    md5_hex(&format!(
        "client={CLIENT}&mysticTime={mystic_time}&product={PRODUCT}&key={key}"
    ))
}

/// 签名请求共有的参数（不包含 keyid / i / from / to 等业务字段）。
fn common_params(key: &str, mystic_time: u128) -> Vec<(String, String)> {
    vec![
        ("sign".to_string(), sign(key, mystic_time)),
        ("client".to_string(), CLIENT.to_string()),
        ("product".to_string(), PRODUCT.to_string()),
        ("appVersion".to_string(), "12.0.0".to_string()),
        ("vendor".to_string(), "web".to_string()),
        ("pointParam".to_string(), POINT_PARAM.to_string()),
        ("mysticTime".to_string(), mystic_time.to_string()),
        ("keyfrom".to_string(), "fanyi.web".to_string()),
        ("mid".to_string(), "1".to_string()),
        ("screen".to_string(), "1".to_string()),
        ("model".to_string(), "1".to_string()),
        ("network".to_string(), "wifi".to_string()),
        ("abtest".to_string(), "0".to_string()),
        ("yduuid".to_string(), "abcdefg".to_string()),
    ]
}

/// 有道返回 URL-safe base64 密文，解密前先转标准 base64，再做 AES-128-CBC 解密。
/// key / iv 分别是 `md5(aesKey)` / `md5(aesIv)` 的 16 字节摘要。
fn decrypt(ciphertext: &str, aes_key: &str, aes_iv: &str) -> Result<String, TranslateError> {
    use base64::Engine as _;
    let base64 = ciphertext.replace('-', "+").replace('_', "/");
    let data = base64::engine::general_purpose::STANDARD
        .decode(base64)
        .map_err(|_| TranslateError::Parse("翻译结果解码失败".into()))?;
    let key = Md5::digest(aes_key.as_bytes());
    let iv = Md5::digest(aes_iv.as_bytes());
    let cipher = Decryptor::<Aes128>::new_from_slices(&key, &iv)
        .map_err(|_| TranslateError::Parse("翻译密钥无效".into()))?;
    let mut buf = data;
    let plain = cipher
        .decrypt_padded_mut::<Pkcs7>(&mut buf)
        .map_err(|_| TranslateError::Parse("翻译结果解密失败".into()))?;
    String::from_utf8(plain.to_vec())
        .map_err(|_| TranslateError::Parse("翻译结果不是有效文本".into()))
}

fn error_message(code: i64) -> String {
    match code {
        2 => "翻译失败，请重试".into(),
        10 | 20 => "翻译内容过长".into(),
        30 => "翻译引擎繁忙，请稍后重试".into(),
        40 => "暂不支持该语种".into(),
        50 => "网络验证失败，请稍后重试".into(),
        other => format!("有道翻译返回错误（{other}）"),
    }
}

/// 解密后的 JSON 可能仍携带业务错误码，或根本没有译文。
fn validate_response(body: &Value) -> Result<(), TranslateError> {
    let code = body.get("code").and_then(Value::as_i64).unwrap_or(0);
    if code != 0 {
        return Err(TranslateError::Parse(error_message(code)));
    }
    let has_translation = body
        .get("translateResult")
        .and_then(Value::as_array)
        .is_some_and(|paras| {
            paras.iter().any(|p| {
                p.as_array().is_some_and(|items| {
                    items.iter().any(|i| {
                        i.get("tgt")
                            .and_then(Value::as_str)
                            .is_some_and(|s| !s.trim().is_empty())
                    })
                })
            })
        });
    if !has_translation {
        return Err(TranslateError::Parse(
            "有道翻译暂未返回译文，请稍后重试".into(),
        ));
    }
    Ok(())
}

/// 建一个直连（不走代理）的 HTTP 客户端。
pub fn direct_client(timeout_secs: u64) -> Result<reqwest::Client, TranslateError> {
    Ok(reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(timeout_secs))
        .user_agent(USER_AGENT)
        .build()?)
}

/// `/webtranslate/key` 返回的动态密钥。key 约 3 分钟有效，每次翻译重新获取。
struct KeyInfo {
    secret_key: String,
    aes_key: String,
    aes_iv: String,
}

pub struct YoudaoTransClient {
    http: reqwest::Client,
}

impl YoudaoTransClient {
    pub fn new() -> Result<Self, TranslateError> {
        Ok(Self {
            http: direct_client(20)?,
        })
    }

    async fn fetch_key(&self) -> Result<KeyInfo, TranslateError> {
        let mystic_time = now_millis();
        let mut params = vec![("keyid".to_string(), KEYID.to_string())];
        params.extend(common_params(KEY_GETTER_SECRET, mystic_time));

        let resp = self
            .http
            .get(KEY_ENDPOINT)
            .query(&params)
            .header("Cookie", COOKIE)
            .header("Referer", REFERER)
            .send()
            .await?;
        let status = resp.status().as_u16();
        if status != 200 {
            return Err(TranslateError::Status { status });
        }
        let body: Value = resp.json().await?;
        if body.get("code").and_then(Value::as_i64) != Some(0) {
            let msg = body
                .get("msg")
                .and_then(Value::as_str)
                .unwrap_or("获取翻译密钥失败");
            return Err(TranslateError::Parse(msg.to_string()));
        }
        let data = body
            .get("data")
            .ok_or_else(|| TranslateError::Parse("获取翻译密钥失败".into()))?;
        let field = |name: &str| {
            data.get(name)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .ok_or_else(|| TranslateError::Parse("翻译密钥字段缺失".into()))
        };
        Ok(KeyInfo {
            secret_key: field("secretKey")?,
            aes_key: field("aesKey")?,
            aes_iv: field("aesIv")?,
        })
    }

    /// 只取解密后的原始 JSON，供词典驱动做整句兜底。
    pub async fn raw(&self, text: &str, from: &str, to: &str) -> Result<Value, TranslateError> {
        let from = to_youdao_lang(from)
            .ok_or_else(|| TranslateError::Invalid(format!("有道翻译不支持源语言 {from}")))?;
        let to = to_youdao_lang(to)
            .ok_or_else(|| TranslateError::Invalid(format!("有道翻译不支持目标语言 {to}")))?;

        let key = self.fetch_key().await?;
        let mystic_time = now_millis();
        let mut form = vec![
            ("i".to_string(), text.to_string()),
            ("from".to_string(), from.to_string()),
            ("to".to_string(), to.to_string()),
            ("useTerm".to_string(), "false".to_string()),
            ("dictResult".to_string(), "true".to_string()),
            ("keyid".to_string(), "webfanyi".to_string()),
            ("noCheckPrivate".to_string(), "false".to_string()),
        ];
        form.extend(common_params(&key.secret_key, mystic_time));

        let resp = self
            .http
            .post(ENDPOINT)
            .header("Cookie", COOKIE)
            .header("Referer", REFERER)
            .form(&form)
            .send()
            .await?;
        let status = resp.status().as_u16();
        if status != 200 {
            return Err(TranslateError::Status { status });
        }
        let ciphertext = resp.text().await?;
        let plain = decrypt(&ciphertext, &key.aes_key, &key.aes_iv)?;
        let body: Value = serde_json::from_str(&plain)
            .map_err(|_| TranslateError::Parse("翻译结果解析失败".into()))?;
        validate_response(&body)?;
        Ok(body)
    }

    /// 从解密后的 webtranslate 响应里抽出译文。
    pub fn extract(body: &Value, query: &str, to: &str) -> TranslateResult {
        let paragraphs: Vec<String> = body
            .get("translateResult")
            .and_then(Value::as_array)
            .map(|paras| {
                paras
                    .iter()
                    .map(|p| {
                        p.as_array()
                            .map(|items| {
                                items
                                    .iter()
                                    .filter_map(|i| i.get("tgt").and_then(Value::as_str))
                                    .collect::<String>()
                            })
                            .unwrap_or_default()
                    })
                    .collect()
            })
            .unwrap_or_default();

        let translation = paragraphs.join("\n");
        let source_lang = response_source_lang(body);

        let segments = paragraphs
            .iter()
            .map(|p| Segment {
                text: p.clone(),
                source: String::new(),
            })
            .collect::<Vec<_>>();
        let segments = if segments.is_empty() {
            vec![Segment {
                text: translation.clone(),
                source: query.to_string(),
            }]
        } else {
            segments
        };

        TranslateResult {
            query: query.to_string(),
            source_lang,
            target_lang: to.to_string(),
            engine: ID.to_string(),
            translation,
            segments,
            romanization: None,
            phonetic: None,
            phonetic_uk: None,
            speak_url: None,
            target_speak_url: None,
            dictionary: Vec::new(),
            alternatives: Vec::new(),
            suggestions: Vec::new(),
            synonyms: Vec::new(),
            definitions: Vec::new(),
            examples: Vec::new(),
            phrases: Vec::new(),
            related: Vec::new(),
            sections: Vec::new(),
            is_word: looks_like_word(query),
            cached: false,
            elapsed_ms: 0,
        }
    }
}

pub struct YoudaoTransDriver {
    client: YoudaoTransClient,
}

impl YoudaoTransDriver {
    pub const ID: &'static str = ID;

    pub fn new() -> Result<Self, TranslateError> {
        Ok(Self {
            client: YoudaoTransClient::new()?,
        })
    }
}

#[async_trait]
impl Driver for YoudaoTransDriver {
    fn info(&self) -> EngineInfo {
        EngineInfo {
            id: ID.into(),
            name: "有道翻译".into(),
            note: "国内直连；有道系自动分流：单词查词典，句段直接用翻译".into(),
            needs_proxy: false,
            supports_sentence: true,
            supports_dictionary: false,
            supports_audio: false,
        }
    }

    async fn translate(
        &self,
        text: &str,
        from: &str,
        to: &str,
    ) -> Result<TranslateResult, TranslateError> {
        if text.trim().is_empty() {
            return Err(TranslateError::Empty);
        }
        let started = Instant::now();
        let body = self.client.raw(text, from, to).await?;
        let mut result = YoudaoTransClient::extract(&body, text, to);
        result.elapsed_ms = started.elapsed().as_millis() as u64;
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn rejects_error_codes_and_empty_results_before_caching() {
        for body in [
            json!({}),
            json!({"code": 0, "translateResult": []}),
            json!({"code": 0, "translateResult": [[{"tgt": "  "}]]}),
        ] {
            assert!(validate_response(&body).is_err(), "{body}");
        }
        for code in [2, 10, 20, 30, 40, 50] {
            let body = json!({"code": code, "translateResult": [[{"tgt": "should not pass"}]]});
            let err = validate_response(&body).unwrap_err().to_string();
            assert!(!err.is_empty(), "{code}");
        }
        assert!(
            validate_response(&json!({"code": 0, "translateResult": [[{"tgt": "有效译文"}]]}))
                .is_ok()
        );
        assert!(validate_response(&json!({"code": 0, "translateResult": [[{"tgt": "  "}]]})).is_err());
    }

    #[test]
    fn maps_language_codes() {
        assert_eq!(to_youdao_lang("zh-CN"), Some("zh-CHS"));
        assert_eq!(to_youdao_lang("auto"), Some("auto"));
        assert_eq!(to_youdao_lang("en"), Some("en"));
        assert_eq!(to_youdao_lang("kl"), None);
        assert_eq!(from_youdao_lang("zh-CHS"), "zh-CN");
        assert_eq!(from_youdao_lang("zh-CHT"), "zh-TW");
        assert_eq!(from_youdao_lang("en"), "en");
    }

    #[test]
    fn sign_is_an_md5_of_the_expected_string() {
        let expected = "client=fanyideskweb&mysticTime=42&product=webfanyi&key=sekrit";
        assert_eq!(sign("sekrit", 42), md5_hex(expected));
        assert_eq!(sign("sekrit", 42).len(), 32);
    }

    #[test]
    fn decrypt_round_trips_url_safe_base64() {
        use aes::cipher::BlockEncryptMut;
        use base64::Engine as _;
        use cbc::Encryptor;
        use cbc::cipher::KeyIvInit;

        let plaintext = "{\"code\":0,\"translateResult\":[[{\"tgt\":\"你好\"}]]}";
        let key = Md5::digest(b"some aes key");
        let iv = Md5::digest(b"some aes iv");
        let cipher = Encryptor::<Aes128>::new_from_slices(&key, &iv).unwrap();
        let padded_len = (plaintext.len() / 16 + 1) * 16;
        let mut buf = vec![0u8; padded_len];
        buf[..plaintext.len()].copy_from_slice(plaintext.as_bytes());
        let ct = cipher
            .encrypt_padded_mut::<Pkcs7>(&mut buf, plaintext.len())
            .unwrap();
        // 有道返回 URL-safe base64
        let b64 = base64::engine::general_purpose::URL_SAFE.encode(ct);
        assert_eq!(decrypt(&b64, "some aes key", "some aes iv").unwrap(), plaintext);
    }

    #[test]
    fn resolves_source_language_from_type_or_from() {
        assert_eq!(
            response_source_lang(&json!({"type": "en2zh-CHS"})),
            "en",
            "webtranslate 响应用 type 字段"
        );
        assert_eq!(
            response_source_lang(&json!({"l": "zh-CHS2en"})),
            "zh-CN",
            "兼容旧接口的 l 字段"
        );
        assert_eq!(
            response_source_lang(&json!({"from": "ja", "type": "en2zh-CHS"})),
            "ja",
            "明确的 from 字段优先"
        );
        assert_eq!(
            response_source_lang(&json!({"from": "auto", "type": "en2zh-CHS"})),
            "en",
            "from 为 auto 时退回 type"
        );
        assert_eq!(response_source_lang(&json!({})), "auto");
    }

    #[test]
    fn extracts_paragraphs_and_source_language() {
        let body = json!({
            "code": 0,
            "translateResult": [[{"src": "coercion", "tgt": "强迫"}]],
            "type": "en2zh-CHS"
        });
        let r = YoudaoTransClient::extract(&body, "coercion", "zh-CN");
        assert_eq!(r.translation, "强迫");
        assert_eq!(r.source_lang, "en");
        assert_eq!(r.engine, "youdaoTrans");
        assert_eq!(r.speak_url, None);
        assert_eq!(r.target_speak_url, None);
        assert_eq!(r.segments.len(), 1);
        assert!(r.is_word, "单个词应标记为单词，前端据此自动朗读");
    }

    #[test]
    fn word_shape_heuristic() {
        assert!(looks_like_word("coercion"));
        assert!(looks_like_word("  get  "));
        assert!(looks_like_word("强迫"));

        assert!(!looks_like_word("hello world"), "带空格按句子处理");
        assert!(
            !looks_like_word("今天天气不错，我们出去走走吧。"),
            "带句读按句子处理"
        );
        assert!(!looks_like_word("What time is it?"));
        assert!(!looks_like_word(""));
        assert!(!looks_like_word(&"a".repeat(33)), "超长一律按句子处理");
    }

    #[test]
    fn multi_paragraph_translation_keeps_lines() {
        let body = json!({
            "code": 0,
            "translateResult": [
                [{"src": "one", "tgt": "第一段。"}],
                [{"src": "two", "tgt": "第二段。"}]
            ],
            "type": "en2zh-CHS"
        });
        let r = YoudaoTransClient::extract(&body, "one\ntwo", "zh-CN");
        assert_eq!(r.translation, "第一段。\n第二段。");
        assert_eq!(r.segments.len(), 2);
    }
}
