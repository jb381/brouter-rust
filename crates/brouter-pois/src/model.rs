//! Core POI domain types shared across PBF extraction, server indexing, MCP, and WASM UI.

use std::fmt;

use serde::{Deserialize, Serialize};

/// Curated OpenStreetMap POI categories tailored to cycling, bikepacking, and hiking.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PoiCategory {
    Bike,
    Water,
    FoodShop,
    Lodging,
    Cafe,
    Transport,
    Shelter,
}

impl PoiCategory {
    /// Canonical category order (determines classification precedence when an OSM object matches
    /// multiple categories).
    pub const ALL: [Self; 7] = [
        Self::Bike,
        Self::Water,
        Self::FoodShop,
        Self::Lodging,
        Self::Cafe,
        Self::Transport,
        Self::Shelter,
    ];

    pub const fn to_u8(self) -> u8 {
        match self {
            Self::Bike => 0,
            Self::Water => 1,
            Self::FoodShop => 2,
            Self::Lodging => 3,
            Self::Cafe => 4,
            Self::Transport => 5,
            Self::Shelter => 6,
        }
    }

    pub const fn from_u8(raw: u8) -> Option<Self> {
        match raw {
            0 => Some(Self::Bike),
            1 => Some(Self::Water),
            2 => Some(Self::FoodShop),
            3 => Some(Self::Lodging),
            4 => Some(Self::Cafe),
            5 => Some(Self::Transport),
            6 => Some(Self::Shelter),
            _ => None,
        }
    }

    pub const fn id(self) -> &'static str {
        match self {
            Self::Bike => "bike",
            Self::Water => "water",
            Self::FoodShop => "food_shop",
            Self::Lodging => "lodging",
            Self::Cafe => "cafe",
            Self::Transport => "transport",
            Self::Shelter => "shelter",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Bike => "Bike & repair",
            Self::Water => "Drinking water",
            Self::FoodShop => "Shops & bakeries",
            Self::Lodging => "Hotels & camp",
            Self::Cafe => "Cafés & food",
            Self::Transport => "Train stations",
            Self::Shelter => "Toilets & shelter",
        }
    }

    pub const fn short_label(self) -> &'static str {
        match self {
            Self::Bike => "Bike",
            Self::Water => "Water",
            Self::FoodShop => "Shop",
            Self::Lodging => "Stay",
            Self::Cafe => "Café",
            Self::Transport => "Rail",
            Self::Shelter => "Rest",
        }
    }
}

/// OpenStreetMap element primitive type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OsmElementType {
    Node,
    Way,
    Relation,
}

impl OsmElementType {
    pub const fn to_u8(self) -> u8 {
        match self {
            Self::Node => 0,
            Self::Way => 1,
            Self::Relation => 2,
        }
    }

    pub const fn from_u8(raw: u8) -> Option<Self> {
        match raw {
            0 => Some(Self::Node),
            1 => Some(Self::Way),
            2 => Some(Self::Relation),
            _ => None,
        }
    }

    pub fn parse_wire(raw: &str) -> Option<Self> {
        match raw {
            "N" | "n" | "node" => Some(Self::Node),
            "W" | "w" | "way" => Some(Self::Way),
            "R" | "r" | "relation" => Some(Self::Relation),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Node => "node",
            Self::Way => "way",
            Self::Relation => "relation",
        }
    }
}

/// Typed OpenStreetMap identifier (`node/123`, `way/456`, `relation/789`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct OsmId {
    pub el_type: OsmElementType,
    pub id: u64,
}

impl OsmId {
    pub const fn new(el_type: OsmElementType, id: u64) -> Self {
        Self { el_type, id }
    }

    pub fn key(self) -> String {
        format!("{}/{}", self.el_type.as_str(), self.id)
    }

    pub fn osm_url(self) -> String {
        format!("https://www.openstreetmap.org/{}/{}", self.el_type.as_str(), self.id)
    }

    pub fn parse_key(raw: &str) -> Option<Self> {
        let (kind, id_str) = raw.split_once('/')?;
        let el_type = OsmElementType::parse_wire(kind)?;
        let id = id_str.parse::<u64>().ok()?;
        Some(Self { el_type, id })
    }
}

impl fmt::Display for OsmId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.el_type.as_str(), self.id)
    }
}

/// Compact boolean attribute flags stored in persistent `.bpoi` records.
pub const POI_FLAG_PUMP: u16 = 1 << 0;
pub const POI_FLAG_REPAIR: u16 = 1 << 1;
pub const POI_FLAG_FREE: u16 = 1 << 2;

/// Persistent POI record stored in `.bpoi` tiles.
///
/// Notice that `name` stores the authentic OSM `name` / `brand` / `operator` value and is `None`
/// when absent — rendered fallback labels are synthesized at query/presentation time so UI wording
/// can evolve without re-indexing tiles.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PoiRecord {
    pub osm_id: OsmId,
    pub lon_micro: i32,
    pub lat_micro: i32,
    pub category: PoiCategory,
    pub flags: u16,
    pub name: Option<String>,
    pub detail: Option<String>,
    pub opening_hours: Option<String>,
    pub website: Option<String>,
    pub phone: Option<String>,
}

impl PoiRecord {
    #[inline]
    pub fn lon(&self) -> f64 {
        f64::from(self.lon_micro) / 1_000_000.0
    }

    #[inline]
    pub fn lat(&self) -> f64 {
        f64::from(self.lat_micro) / 1_000_000.0
    }

    /// Computes display name without mutating stored fields.
    pub fn display_name(&self) -> String {
        if let Some(name) = &self.name
            && !name.is_empty()
        {
            return name.clone();
        }
        if let Some(detail) = &self.detail
            && !detail.is_empty()
        {
            let mut out = detail.clone();
            if let Some(first) = out.get_mut(..1) {
                first.make_ascii_uppercase();
            }
            return out;
        }
        self.category.label().to_owned()
    }
}

/// Enriched OpenStreetMap Point of Interest returned by local index and live API queries.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OsmPoi {
    pub id: String,
    pub category: PoiCategory,
    pub name: String,
    pub lat: f64,
    pub lon: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opening_hours: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub website: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phone: Option<String>,
    pub osm_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route_dist_m: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub off_route_m: Option<f64>,
}

/// Geographic bounding box (`south < north`, `west < east`, finite WGS84 coordinates).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct MapBounds {
    pub south: f64,
    pub west: f64,
    pub north: f64,
    pub east: f64,
}

impl MapBounds {
    pub fn is_valid(&self) -> bool {
        self.south.is_finite()
            && self.west.is_finite()
            && self.north.is_finite()
            && self.east.is_finite()
            && (-90.0..=90.0).contains(&self.south)
            && (-90.0..=90.0).contains(&self.north)
            && (-180.0..=180.0).contains(&self.west)
            && (-180.0..=180.0).contains(&self.east)
            && self.south < self.north
            && self.west < self.east
    }

    pub fn area_deg_sq(&self) -> f64 {
        ((self.north - self.south).max(0.0)) * ((self.east - self.west).max(0.0))
    }

    pub fn contains(&self, lon: f64, lat: f64) -> bool {
        lat >= self.south && lat <= self.north && lon >= self.west && lon <= self.east
    }
}

/// Lightweight route vertex used for corridor searches and distance projection.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct RouteSample {
    pub lon: f64,
    pub lat: f64,
    pub cum_dist_m: f64,
}
