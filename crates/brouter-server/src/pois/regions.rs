//! Version-controlled Geofabrik region presets and extract URL resolution.
//!
//! Splitting Europe into bounded regional extracts keeps each individual `.osm.pbf` under ~4.5 GiB
//! (and pilot presets under ~500 MiB) so extraction fits inside bounded memory/disk profiles while
//! border deduplication and union polygon rasterization produce seamless cross-border coverage.

/// Default Geofabrik download base URL.
pub const DEFAULT_GEOFABRIK_BASE_URL: &str = "https://download.geofabrik.de";

/// A single Geofabrik extract specification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GeofabrikExtract {
    /// Canonical Geofabrik path without `-latest.osm.pbf` (e.g. `"europe/germany/hessen"`).
    pub path: String,
    /// Stable filesystem-safe source identifier (e.g. `"europe-germany-hessen"`).
    pub id: String,
}

impl GeofabrikExtract {
    pub fn from_path(raw: &str) -> Result<Self, String> {
        let trimmed = raw
            .trim()
            .trim_matches('/')
            .strip_suffix("-latest.osm.pbf")
            .unwrap_or_else(|| raw.trim().trim_matches('/'));
        if trimmed.is_empty()
            || trimmed.contains("..")
            || trimmed.contains('\\')
            || !trimmed
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_'))
        {
            return Err(format!("invalid Geofabrik extract path `{raw}`"));
        }
        let id = trimmed.replace('/', "-");
        Ok(Self {
            path: trimmed.to_owned(),
            id,
        })
    }

    pub fn pbf_url(&self, base_url: &str) -> String {
        format!("{}/{}-latest.osm.pbf", base_url.trim_end_matches('/'), self.path)
    }

    pub fn poly_url(&self, base_url: &str) -> String {
        format!("{}/{}.poly", base_url.trim_end_matches('/'), self.path)
    }

    pub fn md5_url(&self, base_url: &str) -> String {
        format!(
            "{}/{}-latest.osm.pbf.md5",
            base_url.trim_end_matches('/'),
            self.path
        )
    }
}

/// Resolves a named preset (`pilot`, `dach`, `central-europe`, `europe`) or an explicit Geofabrik
/// extract path (such as `europe/luxembourg` or `europe/germany/hessen`).
///
/// Germany is partitioned into its 16 federal states (each well under 1 GiB) so `pilot`, `dach`,
/// and `central-europe` all fit cleanly within an 8 GiB Cloud Run Job (`POI_MAX_PBF_MB=2048`).
pub fn resolve_region_preset(name: &str) -> Result<Vec<GeofabrikExtract>, String> {
    const GERMANY_STATES: &[&str] = &[
        "europe/germany/baden-wuerttemberg",
        "europe/germany/bayern",
        "europe/germany/berlin",
        "europe/germany/brandenburg",
        "europe/germany/bremen",
        "europe/germany/hamburg",
        "europe/germany/hessen",
        "europe/germany/mecklenburg-vorpommern",
        "europe/germany/niedersachsen",
        "europe/germany/nordrhein-westfalen",
        "europe/germany/rheinland-pfalz",
        "europe/germany/saarland",
        "europe/germany/sachsen",
        "europe/germany/sachsen-anhalt",
        "europe/germany/schleswig-holstein",
        "europe/germany/thueringen",
    ];

    let mut paths: Vec<&str> = Vec::new();
    match name.trim() {
        "pilot" => {
            paths.extend([
                "europe/luxembourg",
                "europe/germany/saarland",
                "europe/germany/hessen",
            ]);
        }
        "dach" => {
            paths.extend(GERMANY_STATES);
            paths.extend([
                "europe/austria",
                "europe/switzerland",
                "europe/liechtenstein",
            ]);
        }
        "central-europe" => {
            paths.extend(GERMANY_STATES);
            paths.extend([
                "europe/austria",
                "europe/switzerland",
                "europe/liechtenstein",
                "europe/netherlands",
                "europe/belgium",
                "europe/luxembourg",
                "europe/czech-republic",
                "europe/denmark",
                "europe/france/alsace",
                "europe/france/lorraine",
            ]);
        }
        "europe" => {
            paths.extend(GERMANY_STATES);
            paths.extend([
                "europe/albania",
                "europe/andorra",
                "europe/austria",
                "europe/belarus",
                "europe/belgium",
                "europe/bosnia-herzegovina",
                "europe/bulgaria",
                "europe/croatia",
                "europe/cyprus",
                "europe/czech-republic",
                "europe/denmark",
                "europe/estonia",
                "europe/faroe-islands",
                "europe/finland",
                "europe/france",
                "europe/great-britain",
                "europe/greece",
                "europe/hungary",
                "europe/iceland",
                "europe/ireland-and-northern-ireland",
                "europe/isle-of-man",
                "europe/italy",
                "europe/kosovo",
                "europe/latvia",
                "europe/liechtenstein",
                "europe/lithuania",
                "europe/luxembourg",
                "europe/macedonia",
                "europe/malta",
                "europe/moldova",
                "europe/monaco",
                "europe/montenegro",
                "europe/netherlands",
                "europe/norway",
                "europe/poland",
                "europe/portugal",
                "europe/romania",
                "europe/serbia",
                "europe/slovakia",
                "europe/slovenia",
                "europe/spain",
                "europe/sweden",
                "europe/switzerland",
                "europe/ukraine",
            ]);
        }
        other if other.contains('/') => {
            return Ok(vec![GeofabrikExtract::from_path(other)?]);
        }
        other => {
            return Err(format!(
                "unknown region preset `{other}` (expected: pilot, dach, central-europe, europe, or a Geofabrik path like europe/luxembourg)"
            ));
        }
    }

    paths
        .iter()
        .map(|p| GeofabrikExtract::from_path(p))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_named_presets_and_explicit_paths() {
        assert_eq!(resolve_region_preset("pilot").unwrap().len(), 3);
        assert_eq!(resolve_region_preset("dach").unwrap().len(), 19);
        assert!(resolve_region_preset("central-europe").unwrap().len() >= 25);
        assert!(resolve_region_preset("europe").unwrap().len() >= 55);
        let single = resolve_region_preset("europe/luxembourg").unwrap();
        assert_eq!(single[0].id, "europe-luxembourg");
        assert_eq!(
            single[0].pbf_url(DEFAULT_GEOFABRIK_BASE_URL),
            "https://download.geofabrik.de/europe/luxembourg-latest.osm.pbf"
        );
        assert!(resolve_region_preset("unknown-preset").is_err());
        assert!(GeofabrikExtract::from_path("../etc/passwd").is_err());
    }
}
