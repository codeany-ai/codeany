//! Our other apps, shown in Settings → More from Us.
//!
//! Uses a built-in list immediately (and offline), refreshes from the shared
//! CDN feed when reachable, and caches trimmed square app icons under
//! `~/.codeany/product-icons/` so icons with transparent padding match
//! edge-to-edge ones.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    time::Duration,
};

use serde::{Deserialize, Serialize};
use serde_json::Value;

const PRODUCTS_FEED_URL: &str = "https://cdn.codeany.ai/products.json";
const ICON_SIZE: u32 = 128;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProductSummary {
    pub en: String,
    pub zh: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Product {
    pub id: String,
    pub name: String,
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    pub summary: ProductSummary,
}

impl Product {
    pub fn localized_summary(&self) -> &str {
        match crate::i18n::current() {
            crate::i18n::Language::ZhCn | crate::i18n::Language::ZhTw => &self.summary.zh,
            _ => &self.summary.en,
        }
    }
}

pub fn built_in_products() -> Vec<Product> {
    vec![
        Product {
            id: "autojev".into(),
            name: "AutoJev".into(),
            url: "https://autojev.ai".into(),
            icon: Some("https://cdn.snapok.app/products/autojev.png".into()),
            summary: ProductSummary {
                en: "A local model gateway for AI agents: route Codex, Claude Code, and more to the right model.".into(),
                zh: "AI 智能体的本地模型网关：一个入口接入 Codex、Claude Code 等，自动路由到合适的模型。".into(),
            },
        },
        Product {
            id: "douchat".into(),
            name: "Douchat".into(),
            url: "https://douchat.ai".into(),
            icon: Some("https://cdn.snapok.app/products/douchat.png".into()),
            summary: ProductSummary {
                en: "A desktop workspace where AI agents work alone or together in group chats.".into(),
                zh: "让 AI 智能体单独工作、也能在群聊里协作的桌面工作区。".into(),
            },
        },
        Product {
            id: "fastclaw".into(),
            name: "FastClaw".into(),
            url: "https://fastclaw.ai".into(),
            icon: Some("https://cdn.snapok.app/products/fastclaw.png".into()),
            summary: ProductSummary {
                en: "An agent factory: create AI agents and run them on the web, by API, or in chat apps.".into(),
                zh: "智能体工厂：创建自己的 AI 智能体，接入网页、API 和聊天应用。".into(),
            },
        },
        Product {
            id: "shipany".into(),
            name: "ShipAny".into(),
            url: "https://shipany.ai".into(),
            icon: Some("https://shipany.ai/logo.png".into()),
            summary: ProductSummary {
                en: "An agent-native framework with auth, billing, i18n, and templates to ship AI products in hours.".into(),
                zh: "Agent-Native 开发框架：内置鉴权、支付、多语言与官方模板，几小时内上线 AI 产品。".into(),
            },
        },
        Product {
            id: "snapok".into(),
            name: "Snapok".into(),
            url: "https://snapok.app".into(),
            icon: Some("https://snapok.app/logo.png".into()),
            summary: ProductSummary {
                en: "A free, native macOS screenshot tool: capture, annotate, and frame, and ask Snapok Agent to redact, mark up, or translate.".into(),
                zh: "免费开源的 Mac 截图工具：长截图、标注、加背景，还能让 Snapok Agent 帮你打码、圈注和翻译。".into(),
            },
        },
        Product {
            id: "spotcat".into(),
            name: "Spotcat".into(),
            url: "https://spotcat.ai".into(),
            icon: Some("https://cdn.snapok.app/products/spotcat.png".into()),
            summary: ProductSummary {
                en: "A fast, native macOS launcher for apps, files, the web, extensions, and AI.".into(),
                zh: "快速的原生 macOS 启动器：⌥Space 打开应用、文件、网页、扩展和 AI。".into(),
            },
        },
        Product {
            id: "termany".into(),
            name: "Termany".into(),
            url: "https://termany.sh".into(),
            icon: Some("https://cdn.snapok.app/products/termany.png".into()),
            summary: ProductSummary {
                en: "The agent-native terminal: run many coding agents in one window.".into(),
                zh: "为智能体打造的终端：一个窗口同时运行多个编程智能体。".into(),
            },
        },
    ]
}

fn is_http_url(value: &str) -> bool {
    value.starts_with("https://") || value.starts_with("http://")
}

fn safe_id(id: &str) -> bool {
    !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

/// Parse either `{"products":[...]}` (CDN feed) or `{"data":{"products":[...]}}`
/// (API feed), dropping CodeAny itself and any malformed entries.
pub fn parse_products(payload: &Value) -> Option<Vec<Product>> {
    let list = payload
        .get("products")
        .or_else(|| payload.get("data").and_then(|d| d.get("products")))
        .and_then(Value::as_array)?;
    let products: Vec<Product> = list
        .iter()
        .filter_map(|item| {
            let id = item.get("id")?.as_str()?.trim();
            if !safe_id(id) || id.eq_ignore_ascii_case("codeany") {
                return None;
            }
            let name = item.get("name")?.as_str()?.trim();
            let url = item.get("url")?.as_str()?.trim();
            if name.is_empty() || !is_http_url(url) {
                return None;
            }
            let summary = item.get("summary")?;
            let en = summary.get("en")?.as_str()?.trim();
            let zh = summary.get("zh")?.as_str()?.trim();
            if en.is_empty() || zh.is_empty() {
                return None;
            }
            let icon = item
                .get("icon")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| is_http_url(s))
                .map(ToOwned::to_owned);
            Some(Product {
                id: id.to_string(),
                name: name.to_string(),
                url: url.to_string(),
                icon,
                summary: ProductSummary {
                    en: en.to_string(),
                    zh: zh.to_string(),
                },
            })
        })
        .collect();
    if products.is_empty() {
        None
    } else {
        Some(products)
    }
}

/// Tag the outbound product link with `utm_source`, preserving any existing query.
pub fn product_link(product: &Product, source: &str) -> String {
    let Ok(mut url) = url::Url::parse(&product.url) else {
        return product.url.clone();
    };
    let existing: Vec<(String, String)> = url
        .query_pairs()
        .filter(|(k, _)| k != "utm_source")
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    {
        let mut pairs = url.query_pairs_mut();
        pairs.clear();
        for (k, v) in existing {
            pairs.append_pair(&k, &v);
        }
        pairs.append_pair("utm_source", source);
    }
    url.to_string()
}

fn cache_file() -> PathBuf {
    crate::paths::home().join("products.json")
}

fn icon_cache_dir() -> PathBuf {
    crate::paths::home().join("product-icons")
}

pub fn cached_icon_path(id: &str) -> Option<PathBuf> {
    if !safe_id(id) {
        return None;
    }
    let path = icon_cache_dir().join(format!("{id}.png"));
    path.is_file().then_some(path)
}

/// Immediate local snapshot: last cached feed if valid, else the built-in list.
pub fn load_cached_or_builtin() -> Vec<Product> {
    std::fs::read(cache_file())
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .and_then(|value| parse_products(&value))
        .unwrap_or_else(built_in_products)
}

/// Local icon paths already cached on disk for these products.
pub fn cached_icons(products: &[Product]) -> HashMap<String, PathBuf> {
    products
        .iter()
        .filter_map(|p| cached_icon_path(&p.id).map(|path| (p.id.clone(), path)))
        .collect()
}

/// Trim transparent margins around a PNG/WebP/JPEG icon and resize into a
/// centered square PNG so every app icon displays at uniform visual weight.
fn trim_icon_png(bytes: &[u8]) -> Option<Vec<u8>> {
    use image::{ImageFormat, RgbaImage, imageops};
    let rgba = image::load_from_memory(bytes).ok()?.to_rgba8();
    let (width, height) = rgba.dimensions();
    if width == 0 || height == 0 {
        return None;
    }
    let mut min_x = width;
    let mut min_y = height;
    let mut max_x = 0u32;
    let mut max_y = 0u32;
    let mut found = false;
    for (x, y, px) in rgba.enumerate_pixels() {
        if px[3] <= 8 {
            continue;
        }
        found = true;
        min_x = min_x.min(x);
        min_y = min_y.min(y);
        max_x = max_x.max(x);
        max_y = max_y.max(y);
    }
    if !found {
        return None;
    }
    let side = (max_x - min_x + 1).max(max_y - min_y + 1).min(width).min(height);
    let left = ((min_x + max_x + 1).saturating_sub(side) / 2).min(width - side);
    let top = ((min_y + max_y + 1).saturating_sub(side) / 2).min(height - side);
    let cropped = imageops::crop_imm(&rgba, left, top, side, side).to_image();
    let resized: RgbaImage = imageops::resize(&cropped, ICON_SIZE, ICON_SIZE, imageops::FilterType::Lanczos3);
    let mut out = std::io::Cursor::new(Vec::new());
    resized.write_to(&mut out, ImageFormat::Png).ok()?;
    Some(out.into_inner())
}

fn write_icon_file(path: &Path, png: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("png.tmp");
    std::fs::write(&tmp, png)?;
    std::fs::rename(&tmp, path)
}

/// Fetch the latest remote feed (if available) and download/cache any missing
/// product icons. Runs on the tokio runtime off the UI thread.
pub async fn refresh() -> (Vec<Product>, HashMap<String, PathBuf>) {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(8))
        .build()
        .ok();

    let mut products = load_cached_or_builtin();
    if let Some(client) = &client {
        if let Ok(resp) = client.get(PRODUCTS_FEED_URL).send().await
            && resp.status().is_success()
            && let Ok(payload) = resp.json::<Value>().await
            && let Some(parsed) = parse_products(&payload)
        {
            if let Ok(bytes) = serde_json::to_vec(&payload) {
                let path = cache_file();
                if let Some(parent) = path.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                let _ = std::fs::write(path, bytes);
            }
            products = parsed;
        }
    }

    let mut icons = cached_icons(&products);
    if let Some(client) = &client {
        for product in &products {
            if icons.contains_key(&product.id) {
                continue;
            }
            let Some(url) = product.icon.as_deref() else {
                continue;
            };
            let Ok(resp) = client.get(url).send().await else {
                continue;
            };
            if !resp.status().is_success() {
                continue;
            }
            let Ok(bytes) = resp.bytes().await else {
                continue;
            };
            let dest = icon_cache_dir().join(format!("{}.png", product.id));
            let trimmed = tokio::task::spawn_blocking(move || trim_icon_png(&bytes))
                .await
                .ok()
                .flatten();
            if let Some(png) = trimmed
                && write_icon_file(&dest, &png).is_ok()
            {
                icons.insert(product.id.clone(), dest);
            }
        }
    }
    (products, icons)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_cdn_and_api_feeds_and_excludes_codeany() {
        let cdn = json!({
            "products": [
                {
                    "id": "codeany",
                    "name": "CodeAny",
                    "url": "https://codeany.ai",
                    "icon": "https://cdn.codeany.ai/logo.png",
                    "summary": { "en": "Self", "zh": "自身" }
                },
                {
                    "id": "termany",
                    "name": "Termany",
                    "url": "https://termany.sh",
                    "icon": "javascript:alert(1)",
                    "summary": { "en": "Terminal", "zh": "终端" }
                }
            ]
        });
        let parsed = parse_products(&cdn).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].id, "termany");
        assert_eq!(parsed[0].icon, None);

        let api = json!({
            "data": {
                "products": [
                    {
                        "id": "snapok",
                        "name": "Snapok",
                        "url": "https://snapok.app",
                        "icon": "https://snapok.app/logo.png",
                        "summary": { "en": "Screenshot", "zh": "截图" }
                    }
                ]
            }
        });
        let parsed_api = parse_products(&api).unwrap();
        assert_eq!(parsed_api.len(), 1);
        assert_eq!(parsed_api[0].icon.as_deref(), Some("https://snapok.app/logo.png"));
    }

    #[test]
    fn product_link_sets_utm_source_without_dropping_query() {
        let p = Product {
            id: "termany".into(),
            name: "Termany".into(),
            url: "https://termany.sh/?ref=x".into(),
            icon: None,
            summary: ProductSummary { en: "e".into(), zh: "z".into() },
        };
        assert_eq!(
            product_link(&p, "codeany-desktop"),
            "https://termany.sh/?ref=x&utm_source=codeany-desktop"
        );
    }

    #[test]
    fn trim_icon_png_crops_transparent_margin_to_square() {
        let mut img = image::RgbaImage::from_pixel(64, 64, image::Rgba([0, 0, 0, 0]));
        for y in 16..48 {
            for x in 16..48 {
                img.put_pixel(x, y, image::Rgba([255, 80, 40, 255]));
            }
        }
        let mut raw = std::io::Cursor::new(Vec::new());
        img.write_to(&mut raw, image::ImageFormat::Png).unwrap();
        let trimmed = trim_icon_png(&raw.into_inner()).unwrap();
        let decoded = image::load_from_memory(&trimmed).unwrap().to_rgba8();
        assert_eq!(decoded.dimensions(), (ICON_SIZE, ICON_SIZE));
        // Corner pixel should now be opaque because the transparent margin was cropped.
        assert_eq!(decoded.get_pixel(0, 0)[3], 255);
    }
}
