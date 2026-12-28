//! Typed JSON message protocol between the main UI thread (`brouter-ui`) and the
//! dedicated routing Web Worker (`brouter-worker`).
//!
//! `.rd5` tile payloads are NOT serialized into JSON; instead they are transferred zero-copy
//! alongside `WorkerRequest::InsertRd5` via `postMessage(..., [arrayBuffer])`.

#![cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]

use std::collections::HashMap;

use brouter_core::OutputFormat;
use serde::{Deserialize, Serialize};

use crate::api::{ComputedRoute, NogoCircle, NogoPolygon, SegmentInfo, WaypointPt};

/// Minimal wire representation of a pinned POI for lazy route export inside the worker.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExportPoi {
    pub name: String,
    pub lon: f64,
    pub lat: f64,
}

/// Wire enum mirroring [`brouter_core::OutputFormat`] for worker export RPCs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ExportFormatWire {
    Gpx,
    GeoJson,
    Kml,
    Csv,
}

impl From<OutputFormat> for ExportFormatWire {
    fn from(fmt: OutputFormat) -> Self {
        match fmt {
            OutputFormat::Gpx => Self::Gpx,
            OutputFormat::GeoJson => Self::GeoJson,
            OutputFormat::Kml => Self::Kml,
            OutputFormat::Csv => Self::Csv,
        }
    }
}

impl From<ExportFormatWire> for OutputFormat {
    fn from(fmt: ExportFormatWire) -> Self {
        match fmt {
            ExportFormatWire::Gpx => Self::Gpx,
            ExportFormatWire::GeoJson => Self::GeoJson,
            ExportFormatWire::Kml => Self::Kml,
            ExportFormatWire::Csv => Self::Csv,
        }
    }
}

/// Control messages sent from the main UI thread to the dedicated WASM routing worker.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum WorkerRequest {
    /// Sent with a companion transferable `ArrayBuffer` containing raw `.rd5` bytes.
    /// `upload_epoch` lets the worker reject stale uploads superseded by a later clear.
    InsertRd5 {
        id: u64,
        filename: String,
        upload_epoch: u64,
    },
    /// Removes a single `.rd5` tile by name (with or without `.rd5` suffix).
    RemoveSegment { id: u64, name: String },
    /// Clears all `.rd5` tiles and retained export tracks from worker memory.
    /// `upload_epoch` advances the worker's clear watermark so older transfers are dropped.
    ClearSegments { id: u64, upload_epoch: u64 },
    /// Lists currently installed `.rd5` tiles in worker memory.
    ListSegments { id: u64 },
    /// Computes a local route or roundtrip directly into [`ComputedRoute`] (no GeoJSON round-trip).
    Route {
        id: u64,
        waypoints: Vec<WaypointPt>,
        nogos: Vec<NogoCircle>,
        nogo_polygons: Vec<NogoPolygon>,
        profile_source: String,
        overrides: HashMap<String, String>,
        alternative_idx: u8,
        roundtrip: Option<(f64, f64, usize)>,
    },
    /// Lazily formats a previously computed route track into GPX/GeoJSON/KML/CSV.
    Export {
        id: u64,
        export_id: u64,
        format: ExportFormatWire,
        pois: Vec<ExportPoi>,
        include_gpx_turns: bool,
    },
}

/// Metadata returned when a `.rd5` tile has been validated and stored in worker memory.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InsertRd5Reply {
    pub info: SegmentInfo,
    pub total_bytes: u64,
    pub memory_warning: Option<String>,
    pub segments: Vec<SegmentInfo>,
}

/// Computed route payload returned by the worker without GeoJSON string round-tripping.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RouteReply {
    pub route: ComputedRoute,
    pub export_id: u64,
    pub loop_waypoints: Option<Vec<WaypointPt>>,
}

/// Responses sent from the dedicated WASM routing worker back to the main UI thread.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum WorkerResponse {
    Ready,
    InitError {
        error: String,
    },
    InsertRd5 {
        id: u64,
        result: Result<InsertRd5Reply, String>,
    },
    Segments {
        id: u64,
        segments: Vec<SegmentInfo>,
        total_bytes: u64,
    },
    Route {
        id: u64,
        result: Result<RouteReply, String>,
    },
    Export {
        id: u64,
        result: Result<String, String>,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_loader_init_error_json_deserializes() {
        let raw = r#"{"type":"InitError","error":"wasm instantiate failed"}"#;
        let parsed: WorkerResponse = serde_json::from_str(raw).expect("parse InitError");
        match parsed {
            WorkerResponse::InitError { error } => assert_eq!(error, "wasm instantiate failed"),
            other => panic!("unexpected variant: {other:?}"),
        }
    }

    #[test]
    fn worker_request_and_response_round_trip() {
        let req = WorkerRequest::Export {
            id: 42,
            export_id: 7,
            format: ExportFormatWire::from(OutputFormat::Gpx),
            pois: vec![ExportPoi {
                name: "Water".into(),
                lon: 8.7,
                lat: 50.1,
            }],
            include_gpx_turns: true,
        };
        let json = serde_json::to_string(&req).expect("serialize request");
        let back: WorkerRequest = serde_json::from_str(&json).expect("deserialize request");
        match back {
            WorkerRequest::Export {
                id,
                export_id,
                format,
                pois,
                include_gpx_turns,
            } => {
                assert_eq!(id, 42);
                assert_eq!(export_id, 7);
                assert_eq!(OutputFormat::from(format), OutputFormat::Gpx);
                assert_eq!(pois.len(), 1);
                assert!(include_gpx_turns);
            }
            other => panic!("unexpected variant: {other:?}"),
        }
    }
}
