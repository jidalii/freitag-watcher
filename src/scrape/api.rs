//! Wire format of the store's product API, and conversion to [`Product`].
//!
//! The storefront's own "Load more" button calls this public endpoint; the
//! fields below are the subset the watcher needs. Unknown fields are ignored.

use serde::Deserialize;
use std::collections::BTreeSet;

use crate::model::{Price, Product};

/// The storefront that product links point to.
pub const STORE: &str = "https://freitag.ch";

#[derive(Debug, Deserialize)]
pub struct QueryResponse {
    pub total: Option<u64>,
    #[serde(default)]
    pub items: Vec<ApiProduct>,
}

#[derive(Debug, Deserialize)]
pub struct ApiProduct {
    pub name: Option<String>,
    #[serde(rename = "_url")]
    pub url: Option<String>,
    #[serde(default)]
    pub categories: Vec<Category>,
    #[serde(default)]
    pub variants: Vec<Variant>,
}

#[derive(Debug, Deserialize)]
pub struct Category {
    pub name: Option<String>,
    pub depth: Option<u32>,
}

#[derive(Debug, Deserialize)]
pub struct Variant {
    pub sku: String,
    #[serde(rename = "isOnStock")]
    pub is_on_stock: Option<bool>,
    #[serde(default)]
    pub images: Vec<Option<String>>,
    pub price: Option<ApiPrice>,
    #[serde(default)]
    pub attributes: Attributes,
}

#[derive(Debug, Deserialize)]
pub struct ApiPrice {
    #[serde(rename = "centAmount")]
    pub cent_amount: i64,
    #[serde(rename = "fractionDigits")]
    pub fraction_digits: u8,
    #[serde(rename = "currencyCode")]
    pub currency_code: String,
}

#[derive(Debug, Default, Deserialize)]
pub struct Attributes {
    pub model: Option<String>,
    #[serde(rename = "model-name")]
    pub model_name: Option<String>,
    pub char1: Option<String>,
    #[serde(rename = "ai-main-color-1")]
    pub color1: Option<String>,
    #[serde(rename = "ai-main-color-2")]
    pub color2: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct Availability {
    pub sku: String,
    pub available: bool,
}

#[derive(Debug, Deserialize, serde::Serialize)]
pub struct ModelInfo {
    pub model: String,
    #[serde(rename = "modelName")]
    pub name: Option<String>,
    pub subcategory: Option<serde_json::Value>,
}

impl ModelInfo {
    pub fn subcategory_en(&self) -> &str {
        self.subcategory
            .as_ref()
            .and_then(|value| value["en"].as_str())
            .unwrap_or("")
    }
}

impl QueryResponse {
    /// In-stock bags in this page, for the storefront `locale` (e.g. `en_US`).
    pub fn in_stock(&self, locale: &str) -> Vec<Product> {
        self.items
            .iter()
            .flat_map(|item| {
                item.variants
                    .iter()
                    .filter(|variant| variant.is_on_stock == Some(true))
                    .map(move |variant| to_product(item, variant, locale))
            })
            .collect()
    }
}

fn to_product(item: &ApiProduct, variant: &Variant, locale: &str) -> Product {
    let attrs = &variant.attributes;
    let model = attrs
        .model
        .clone()
        .unwrap_or_else(|| model_from_sku(&variant.sku));
    let name = attrs
        .model_name
        .clone()
        .or_else(|| item.name.clone())
        .unwrap_or_else(|| "Unknown".to_owned());
    Product {
        sku: variant.sku.clone(),
        model: model.to_ascii_uppercase(),
        name,
        color: display_color(attrs),
        category: item
            .categories
            .iter()
            .filter(|c| c.name.is_some())
            .max_by_key(|c| c.depth.unwrap_or(0))
            .and_then(|c| c.name.clone()),
        price: variant.price.as_ref().and_then(|price| {
            Some(Price {
                minor: price.cent_amount,
                digits: price.fraction_digits,
                currency: price.currency_code.parse().ok()?,
            })
        }),
        url: item
            .url
            .as_deref()
            .and_then(|path| product_url(path, locale)),
        image: variant
            .images
            .iter()
            .flatten()
            .find(|url| url.starts_with("https://"))
            .cloned(),
    }
}

/// Absolute link into the regional store; only same-site relative paths are accepted.
fn product_url(path: &str, locale: &str) -> Option<String> {
    if path.starts_with("/products/") {
        Some(format!("{STORE}/{locale}{path}"))
    } else if path.starts_with(&format!("/{locale}/products/")) {
        Some(format!("{STORE}{path}"))
    } else {
        None
    }
}

/// `F14_000004341929` → `F14`; `F14-PP_7640…` → `F14-PP`.
fn model_from_sku(sku: &str) -> String {
    sku.split('_').next().unwrap_or(sku).to_owned()
}

/// Colour names without their numeric codes: `230 tomatenrot` → `tomatenrot`.
fn display_color(attrs: &Attributes) -> String {
    let colors: BTreeSet<&str> = [&attrs.char1, &attrs.color1, &attrs.color2]
        .into_iter()
        .flatten()
        .map(|value| {
            value
                .trim()
                .trim_start_matches(|c: char| c.is_ascii_digit())
                .trim()
        })
        .filter(|value| !value.is_empty() && !value.eq_ignore_ascii_case("undefined"))
        .collect();
    if colors.is_empty() {
        "unknown".to_owned()
    } else {
        colors.into_iter().collect::<Vec<_>>().join(" / ")
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use serde_json::json;

    /// A trimmed copy of a real API answer: one bag in stock, one sold out.
    pub fn fixture() -> serde_json::Value {
        json!({
            "total": 2, "count": 2, "nextCursor": null,
            "items": [
                {"id": "a", "name": "DEXTER", "_url": "/products/f14-dexter?v=000004341929",
                 "categories": [{"name": "Bags", "depth": 0}, {"name": "Messenger", "depth": 1}],
                 "variants": [{"id": "1", "sku": "F14_000004341929", "isOnStock": true,
                    "images": [null, "https://frtg-product-images.s3.amazonaws.com/000004341929_1.png"],
                    "price": {"centAmount": 37000, "fractionDigits": 2, "currencyCode": "USD"},
                    "attributes": {"model": "F14", "model-name": "DEXTER", "char1": "230 tomatenrot",
                        "ai-main-color-1": "230 tomatenrot", "ai-main-color-2": "UNDEFINED",
                        "ranking": {"key": "silver", "label": "Silver"}}}]},
                {"id": "b", "name": "DEXTER", "_url": "/products/f14-dexter?v=000004343255",
                 "variants": [{"sku": "F14_000004343255",
                    "attributes": {"model": "F14"}}]}
            ]
        })
    }

    #[test]
    fn keeps_in_stock_bags_only() {
        let response: QueryResponse = serde_json::from_value(fixture()).unwrap();
        assert_eq!(response.total, Some(2));
        let products = response.in_stock("en_US");
        assert_eq!(products.len(), 1);
        let bag = &products[0];
        assert_eq!(bag.sku, "F14_000004341929");
        assert_eq!(bag.title(), "F14 DEXTER");
        assert_eq!(bag.color, "tomatenrot");
        assert_eq!(bag.category.as_deref(), Some("Messenger"));
        assert_eq!(bag.price_text(), "USD 370.00");
        assert_eq!(
            bag.url.as_deref(),
            Some("https://freitag.ch/en_US/products/f14-dexter?v=000004341929")
        );
        assert_eq!(
            bag.image.as_deref(),
            Some("https://frtg-product-images.s3.amazonaws.com/000004341929_1.png")
        );
    }

    #[test]
    fn links_only_point_into_the_store() {
        assert_eq!(
            product_url("/products/x?v=1", "en_CN").as_deref(),
            Some("https://freitag.ch/en_CN/products/x?v=1")
        );
        assert_eq!(
            product_url("/en_CN/products/x", "en_CN").as_deref(),
            Some("https://freitag.ch/en_CN/products/x")
        );
        assert_eq!(product_url("//evil.example/products", "en_US"), None);
        assert_eq!(product_url("https://evil.example", "en_US"), None);
    }

    #[test]
    fn model_falls_back_to_the_sku() {
        assert_eq!(model_from_sku("F14-PP_7640306956552"), "F14-PP");
        assert_eq!(model_from_sku("F14_000004341929"), "F14");
    }
}
