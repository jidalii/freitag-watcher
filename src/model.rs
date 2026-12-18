//! Domain types shared by the scraper, the database and the dashboard.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::{fmt, str::FromStr};

/// One one-off bag as the store lists it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Product {
    pub sku: String,
    /// Model number, e.g. `F14`.
    pub model: String,
    /// Model name, e.g. `DEXTER`.
    pub name: String,
    /// Colour description, e.g. `tomatenrot / altrosa`.
    pub color: String,
    /// Sub-category, e.g. `Messenger`.
    pub category: Option<String>,
    pub price: Option<Price>,
    pub url: Option<String>,
    pub image: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Price {
    /// Amount in minor units: cents, or whole yen.
    pub minor: i64,
    pub digits: u8,
    pub currency: Currency3,
}

/// ISO 4217 currency code, stored inline.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Currency3([u8; 3]);

impl Currency3 {
    pub fn as_str(&self) -> &str {
        std::str::from_utf8(&self.0).unwrap_or("???")
    }
}

impl TryFrom<String> for Currency3 {
    type Error = String;
    fn try_from(value: String) -> Result<Self, String> {
        value.parse()
    }
}

impl FromStr for Currency3 {
    type Err = String;
    fn from_str(value: &str) -> Result<Self, String> {
        let bytes: [u8; 3] = value
            .as_bytes()
            .try_into()
            .map_err(|_| format!("bad currency code {value:?}"))?;
        if bytes.iter().all(u8::is_ascii_uppercase) {
            Ok(Self(bytes))
        } else {
            Err(format!("bad currency code {value:?}"))
        }
    }
}

impl From<Currency3> for String {
    fn from(value: Currency3) -> Self {
        value.as_str().to_owned()
    }
}

impl fmt::Display for Price {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let digits = usize::from(self.digits.min(6));
        let value = self.minor as f64 / 10_f64.powi(digits as i32);
        write!(f, "{} {:.*}", self.currency.as_str(), digits, value)
    }
}

impl Product {
    pub fn price_text(&self) -> String {
        self.price
            .map_or_else(|| "price unavailable".to_owned(), |p| p.to_string())
    }

    pub fn title(&self) -> String {
        format!("{} {}", self.model, self.name)
    }

    pub fn report(&self) {
        println!(
            "  {} | {} | {}",
            self.title(),
            self.color,
            self.price_text()
        );
        println!("  SKU: {}", self.sku);
        if let Some(url) = &self.url {
            println!("  {url}");
        }
    }
}

/// Where a bag stands, as of the last scan that looked at it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Available,
    /// The store still knows the bag but it can't be bought.
    SoldOut,
    /// The store no longer knows the bag at all.
    Delisted,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Available => "available",
            Self::SoldOut => "sold_out",
            Self::Delisted => "delisted",
        }
    }
}

impl FromStr for Status {
    type Err = String;
    fn from_str(value: &str) -> Result<Self, String> {
        match value {
            "available" => Ok(Self::Available),
            "sold_out" | "sold-out" => Ok(Self::SoldOut),
            "delisted" => Ok(Self::Delisted),
            other => Err(format!("unknown status {other:?}")),
        }
    }
}

/// Something that happened to a bag.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventKind {
    /// First seen in stock after its model's baseline.
    New,
    /// Back in stock after being sold out or delisted.
    Restocked,
    SoldOut,
    Delisted,
}

impl EventKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::New => "new",
            Self::Restocked => "restocked",
            Self::SoldOut => "sold_out",
            Self::Delisted => "delisted",
        }
    }
}

impl FromStr for EventKind {
    type Err = String;
    fn from_str(value: &str) -> Result<Self, String> {
        match value {
            "new" => Ok(Self::New),
            "restocked" => Ok(Self::Restocked),
            "sold_out" => Ok(Self::SoldOut),
            "delisted" => Ok(Self::Delisted),
            other => Err(format!("unknown event {other:?}")),
        }
    }
}

impl From<Status> for EventKind {
    fn from(status: Status) -> Self {
        match status {
            Status::Available => Self::Restocked,
            Status::SoldOut => Self::SoldOut,
            Status::Delisted => Self::Delisted,
        }
    }
}

/// A product with its tracking history, as stored.
#[derive(Clone, Debug, Serialize)]
pub struct Tracked {
    #[serde(flatten)]
    pub product: Product,
    pub status: Status,
    /// True for bags already in stock when the model was first scanned:
    /// their arrival time is unknown, so they never count as new.
    pub baseline: bool,
    pub first_seen: DateTime<Utc>,
    pub last_seen: DateTime<Utc>,
    pub status_changed_at: DateTime<Utc>,
}

/// An entry in the activity feed.
#[derive(Clone, Debug, Serialize)]
pub struct Event {
    pub id: i64,
    pub kind: EventKind,
    pub at: DateTime<Utc>,
    #[serde(flatten)]
    pub product: Product,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prices_format_with_their_own_decimals() {
        let usd = Price {
            minor: 37000,
            digits: 2,
            currency: "USD".parse().unwrap(),
        };
        let jpy = Price {
            minor: 47700,
            digits: 0,
            currency: "JPY".parse().unwrap(),
        };
        assert_eq!(usd.to_string(), "USD 370.00");
        assert_eq!(jpy.to_string(), "JPY 47700");
        assert!("usd".parse::<Currency3>().is_err());
    }

    #[test]
    fn status_and_events_round_trip() {
        for status in [Status::Available, Status::SoldOut, Status::Delisted] {
            assert_eq!(status.as_str().parse::<Status>().unwrap(), status);
        }
        for kind in [
            EventKind::New,
            EventKind::Restocked,
            EventKind::SoldOut,
            EventKind::Delisted,
        ] {
            assert_eq!(kind.as_str().parse::<EventKind>().unwrap(), kind);
        }
    }
}
